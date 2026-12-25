//! IndexedDB as Chromium keeps it in LevelDB (`content/browser/indexed_db/
//! indexed_db_leveldb_coding.cc`, `docs/leveldb_coding_scheme.md`): the key prefix, the names of
//! databases and object stores, the records of an object store, and each value unwrapped from
//! Blink's envelope (`idb_value_wrapping.cc`) down to its V8 payload.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::leveldb::{Keys, Snapshot};
use crate::{snappy, varint};

/// The comparator name IndexedDB gives its LevelDB. Another name: the folder is not an IndexedDB.
const COMPARATOR: &str = "idb_cmp1";

/// Index ids within an object store's keys.
const RECORDS: u64 = 1;
const BLOB_ENTRIES: u64 = 3;

/// The type byte after the prefix of a database name key, in the global metadata, and of an object
/// store metadata key, in the metadata of a database.
const DATABASE_NAME: u8 = 201;
const STORE_METADATA: u8 = 50;

/// The (database id, object store id, index id) every key starts with: one byte holding each id's
/// length in bytes minus one (3, 3 and 2 bits, from the high bits), then the ids little-endian.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct Prefix {
    db: u64,
    store: u64,
    index: u64,
}

impl Prefix {
    /// The prefix at the start of `key` and its length in bytes.
    fn parse(key: &[u8]) -> Option<(Prefix, usize)> {
        let lengths = *key.first()?;
        let mut pos = 1;
        let mut id = |length: u8| {
            let bytes = key.get(pos..pos + usize::from(length))?;
            pos += bytes.len();
            Some(little_endian(bytes))
        };
        let prefix = Prefix {
            db: id((lengths >> 5) + 1)?,
            store: id((lengths >> 2 & 7) + 1)?,
            index: id((lengths & 3) + 1)?,
        };
        Some((prefix, pos))
    }

    /// The bytes Chromium writes for this prefix: each id in the fewest bytes that hold it, so that
    /// the keys of one index of one store share these bytes.
    fn encode(self) -> Vec<u8> {
        let mut bytes = vec![0];
        for (id, shift) in [(self.db, 5), (self.store, 2), (self.index, 0)] {
            let length = (8 - id.leading_zeros() as usize / 8).max(1);
            bytes[0] |= ((length - 1) as u8) << shift;
            bytes.extend_from_slice(&id.to_le_bytes()[..length]);
        }
        bytes
    }
}

/// Whether a read of the cache keeps a key: metadata (index 0) of every database, and the records
/// (1) and blob entry lists (3) of `stores`. Exists entries (2) and index entries (30 and up)
/// repeat what records hold.
pub(crate) fn kept(key: &[u8], stores: &BTreeSet<StoreId>) -> bool {
    match Prefix::parse(key) {
        Some((Prefix { index: 0, .. }, _)) => true,
        Some((
            Prefix {
                db,
                store,
                index: RECORDS | BLOB_ENTRIES,
            },
            _,
        )) => stores.contains(&StoreId { db, store }),
        _ => false,
    }
}

/// An object store; with `store` 0 the metadata of database `db`; with both 0 the global metadata.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct StoreId {
    pub(crate) db: u64,
    pub(crate) store: u64,
}

impl StoreId {
    pub(crate) const GLOBAL: StoreId = StoreId { db: 0, store: 0 };

    pub(crate) fn metadata(db: u64) -> StoreId {
        StoreId { db, store: 0 }
    }

    /// The prefix of the keys of this store under the index id `index`.
    fn prefix(self, index: u64) -> Prefix {
        Prefix {
            db: self.db,
            store: self.store,
            index,
        }
    }
}

/// The stores whose records a damaged section may hide.
#[derive(Debug, PartialEq)]
pub(crate) enum Scope {
    /// A log record that does not read, or a bound that is not an IndexedDB key.
    Everywhere,
    /// Every store whose keys lie between these prefixes, both included.
    Span(Prefix, Prefix),
    /// One store, or the metadata a `StoreId` with store 0 names.
    Store(StoreId),
}

impl Scope {
    /// The scope of a damaged key range. The comparator orders keys by their prefix first, as
    /// numbers, so a range covers every store whose prefix lies between those of its first and its
    /// last key. A finer scope would need the comparator's order within a store, which nothing else
    /// here needs.
    pub(crate) fn of(keys: Option<&Keys>) -> Scope {
        let span =
            keys.and_then(|(first, last)| Some((Prefix::parse(first)?.0, Prefix::parse(last)?.0)));
        match span {
            Some((first, last)) => Scope::Span(first, last),
            None => Scope::Everywhere,
        }
    }

    /// Whether the scope covers any of `stores`: for a span, whether some key with the prefix of a
    /// store, of any index, lies within it.
    pub(crate) fn touches(&self, stores: &[StoreId]) -> bool {
        stores.iter().any(|id| match self {
            Scope::Everywhere => true,
            Scope::Span(first, last) => {
                (first.db, first.store) <= (id.db, id.store)
                    && (id.db, id.store) <= (last.db, last.store)
            }
            Scope::Store(store) => store == id,
        })
    }
}

/// The databases of one snapshot and the means to read their records.
pub(crate) struct Idb<'s> {
    snapshot: &'s Snapshot,
    blobs: PathBuf,
    databases: Vec<Database>,
    /// Metadata whose value does not decode, scoped to the metadata it belongs to, with the reason.
    pub(crate) damaged: Vec<(Scope, String)>,
}

pub(crate) struct Database {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) stores: Vec<Store>,
}

pub(crate) struct Store {
    pub(crate) id: StoreId,
    pub(crate) name: String,
}

impl<'s> Idb<'s> {
    /// The databases the global metadata names, and their object stores. `blobs` is the folder of
    /// the values that were moved to files, `….indexeddb.blob`.
    ///
    /// A database name is a key of the global metadata (prefix 0, 0, 0) with type byte 201, the
    /// origin and the name each as a varint length in UTF-16 units and UTF-16BE; its value is the
    /// database id, little-endian in the fewest bytes that hold it. An object store name is a key of
    /// the database's metadata (prefix db, 0, 0) with type byte 50, the store id as a varint and the
    /// metadata type 0; its value is the name in UTF-16BE. Fails when the snapshot's comparator is
    /// not IndexedDB's.
    pub(crate) fn open(snapshot: &'s Snapshot, blobs: &Path) -> Result<Idb<'s>, String> {
        if snapshot.comparator() != COMPARATOR {
            return Err(format!(
                "not an IndexedDB: its LevelDB has the comparator {:?}, not {COMPARATOR:?}",
                snapshot.comparator()
            ));
        }
        let mut idb = Idb {
            snapshot,
            blobs: blobs.to_owned(),
            databases: Vec::new(),
            damaged: Vec::new(),
        };
        let names = [&StoreId::GLOBAL.prefix(0).encode()[..], &[DATABASE_NAME]].concat();
        for entry in snapshot.live(&names) {
            let mut key = &entry.key[names.len()..];
            let name = text(&mut key).and_then(|_origin| utf16(text(&mut key)?));
            let id = (1..=8)
                .contains(&entry.value.len())
                .then(|| little_endian(entry.value));
            match name.zip(id).filter(|_| key.is_empty()) {
                Some((name, id)) => idb.databases.push(Database {
                    id,
                    name,
                    stores: Vec::new(),
                }),
                None => idb.damaged.push((
                    Scope::Store(StoreId::GLOBAL),
                    "a database name that does not decode".to_owned(),
                )),
            }
        }
        for database in &mut idb.databases {
            let metadata = StoreId::metadata(database.id);
            let stores = [&metadata.prefix(0).encode()[..], &[STORE_METADATA]].concat();
            for entry in snapshot.live(&stores) {
                let mut key = &entry.key[stores.len()..];
                let id = number(&mut key).map(|store| StoreId {
                    db: database.id,
                    store,
                });
                let store = match (id, key) {
                    (Some(id), [0]) => utf16(entry.value).map(|name| Store { id, name }),
                    // The key path, the key generator and the other metadata of a store.
                    (Some(_), [_]) => continue,
                    _ => None,
                };
                match store {
                    Some(store) => database.stores.push(store),
                    None => idb.damaged.push((
                        Scope::Store(metadata),
                        "an object store name that does not decode".to_owned(),
                    )),
                }
            }
        }
        Ok(idb)
    }

    pub(crate) fn databases(&self) -> &[Database] {
        &self.databases
    }

    /// The present records of `store`, in the byte order of their keys, each with its sequence and
    /// its V8 payload.
    pub(crate) fn records(&self, store: StoreId) -> impl Iterator<Item = Stored<'s>> {
        let prefix = store.prefix(RECORDS).encode();
        self.snapshot.live(&prefix).map(move |entry| Stored {
            sequence: entry.sequence,
            payload: self.payload(store, &entry.key[prefix.len()..], entry.value),
        })
    }

    /// The V8 payload of a record value. The value is a version varint, then Blink's envelope:
    /// - `FF 11 01`, size, index (varints): the value was moved to the blob file of entry `index` of
    ///   the record's blob entry list, a whole envelope of `size` bytes;
    /// - `FF 11 02`: the rest is Snappy of a whole envelope;
    /// - `FF <version>`, from version 21 followed by `FE`, a trailer offset (8 bytes BE) and size
    ///   (4 bytes BE); then the payload, which starts `FF <V8 version>` and runs to the trailer
    ///   offset, counted from the envelope's `FF`, or to the end when offset and size are 0.
    ///
    /// An envelope inside a blob file or a Snappy stream is unwrapped the same way, to a depth of 4.
    fn payload(
        &self,
        store: StoreId,
        key: &[u8],
        value: &'s [u8],
    ) -> Result<Cow<'s, [u8]>, Unreadable> {
        let envelope = |reason: &str| Unreadable::Envelope(reason.to_owned());
        let (_, version) = varint(value).ok_or_else(|| envelope("a value without a version"))?;
        let mut bytes = Cow::Borrowed(&value[version..]);
        for _ in 0..4 {
            let (version, length) = bytes
                .strip_prefix(&[0xFF])
                .and_then(varint)
                .ok_or_else(|| envelope("a value that does not start with a version tag"))?;
            let mut start = 1 + length;
            if version != 17 {
                let mut end = bytes.len();
                if version >= 21 {
                    let trailer = bytes
                        .get(start..start + 13)
                        .filter(|trailer| trailer[0] == 0xFE)
                        .ok_or_else(|| envelope("a value without its trailer offset"))?;
                    start += 13;
                    let offset = u64::from_be_bytes(trailer[1..9].try_into().unwrap());
                    let size = u32::from_be_bytes(trailer[9..].try_into().unwrap());
                    if (offset, size) != (0, 0) {
                        end = usize::try_from(offset)
                            .ok()
                            .zip(bytes.len().checked_sub(size as usize))
                            .and_then(|(offset, last)| {
                                (start..=last).contains(&offset).then_some(offset)
                            })
                            .ok_or_else(|| envelope("a trailer outside its value"))?;
                    }
                }
                return Ok(match bytes {
                    Cow::Borrowed(bytes) => Cow::Borrowed(&bytes[start..end]),
                    Cow::Owned(bytes) => Cow::Owned(bytes[start..end].to_vec()),
                });
            }
            start += 1;
            bytes = match bytes.get(start - 1) {
                Some(1) => {
                    let mut wrapped = &bytes[start..];
                    let size = number(&mut wrapped);
                    let (size, index) = size
                        .zip(number(&mut wrapped))
                        .ok_or_else(|| envelope("a blob reference that ends early"))?;
                    let list = self
                        .snapshot
                        .get(&[&store.prefix(BLOB_ENTRIES).encode(), key].concat())
                        .ok_or_else(|| {
                            Unreadable::Blob("a record without its blob entry list".to_owned())
                        })?;
                    let number = blob_number(list.value, index).map_err(Unreadable::Blob)?;
                    let name = blob_name(store.db, number);
                    let blob = match fs::read(self.blobs.join(&name)) {
                        Ok(blob) => blob,
                        Err(error) if error.kind() == ErrorKind::NotFound => {
                            return Err(Unreadable::Gone(format!("blob {name}")));
                        }
                        Err(error) => {
                            return Err(Unreadable::Blob(format!("blob {name}: {error}")));
                        }
                    };
                    if blob.len() as u64 != size {
                        return Err(Unreadable::Blob(format!(
                            "blob {name}: {} bytes where its record says {size}",
                            blob.len()
                        )));
                    }
                    Cow::Owned(blob)
                }
                Some(2) => Cow::Owned(
                    snappy(&bytes[start..])
                        .map_err(|error| Unreadable::Envelope(format!("Snappy: {error}")))?,
                ),
                _ => {
                    return Err(envelope(
                        "a value that needs a processing this reader does not know",
                    ));
                }
            };
        }
        Err(envelope("a value wrapped more than four times"))
    }
}

/// The file of a blob below the blob folder:
/// `<database id, hex>/<second lowest byte of the number, 2 hex digits>/<number, hex>`.
/// Reasons name a blob by this, never by the folder the user wrote.
fn blob_name(db: u64, number: u64) -> String {
    format!("{db:x}/{:02x}/{number:x}", (number & 0xff00) >> 8)
}

/// An integer of up to eight bytes, the lowest first.
fn little_endian(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .rev()
        .fold(0, |number, byte| number << 8 | u64::from(*byte))
}

/// A varint at the front of `bytes`, which then start after it.
fn number(bytes: &mut &[u8]) -> Option<u64> {
    let (number, length) = varint(bytes)?;
    *bytes = &bytes[length..];
    Some(number)
}

/// A string with its length at the front of `bytes`, which then start after it: a varint length in
/// UTF-16 units, then the units big-endian, which are returned.
fn text<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = usize::try_from(number(bytes)?).ok()?.checked_mul(2)?;
    let (text, rest) = bytes.split_at_checked(length)?;
    *bytes = rest;
    Some(text)
}

/// UTF-16BE as a string; None when it is not UTF-16.
fn utf16(bytes: &[u8]) -> Option<String> {
    let (units, odd) = bytes.as_chunks::<2>();
    let units: Vec<u16> = units.iter().map(|unit| u16::from_be_bytes(*unit)).collect();
    String::from_utf16(&units).ok().filter(|_| odd.is_empty())
}

/// The blob number of entry `index` of a blob entry list (the value under index 3 and the record's
/// key). Per entry a kind byte: 0 blob (number, MIME type, size), 1 file (the same, a file name, a
/// modification time), 2 file system handle (a token of varint length); numbers are varints, strings
/// a varint length in UTF-16 units and UTF-16BE. Only kinds 0 and 1 have a file.
fn blob_number(list: &[u8], index: u64) -> Result<u64, String> {
    let mut rest = list;
    let mut number_of_entry = None;
    for _ in 0..=index {
        let (&kind, entry) = rest
            .split_first()
            .ok_or("a blob entry list without the entry of its record")?;
        rest = entry;
        let whole = match kind {
            0 | 1 => (|| {
                number_of_entry = Some(number(&mut rest)?);
                text(&mut rest)?;
                number(&mut rest)?;
                if kind == 1 {
                    text(&mut rest)?;
                    number(&mut rest)?;
                }
                Some(())
            })(),
            2 => (|| {
                number_of_entry = None;
                let token = usize::try_from(number(&mut rest)?).ok()?;
                rest = rest.get(token..)?;
                Some(())
            })(),
            _ => return Err(format!("a blob entry of the unknown kind {kind}")),
        };
        whole.ok_or("a blob entry that ends early")?;
    }
    number_of_entry
        .ok_or_else(|| "a blob entry that is a file system handle, not a file".to_owned())
}

/// One record of an object store.
pub(crate) struct Stored<'s> {
    pub(crate) sequence: u64,
    /// Borrowed from the snapshot, or owned when Blink compressed the value or moved it to a blob.
    pub(crate) payload: Result<Cow<'s, [u8]>, Unreadable>,
}

#[derive(Debug)]
pub(crate) enum Unreadable {
    /// The envelope does not parse, or Snappy does not decompress it.
    Envelope(String),
    /// No blob entry list, no such entry, or a blob file that does not read or is not of the size
    /// the value states.
    Blob(String),
    /// The blob file, named here, is gone. Blob files are not part of the LevelDB version: the
    /// writer deletes the blob of a value it replaced, also after the snapshot was pinned, so the
    /// caller reads again.
    Gone(String),
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde::Deserialize;

    use super::*;
    use crate::leveldb::tests::{copy, flip, golden, holding};
    use crate::leveldb::{self, Section};
    use crate::{mutations, v8};

    // The names `tests/golden/dataset.js` gives its databases.
    const ACCOUNT_A: &str =
        "11111111-1111-4111-8111-111111111111:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const ACCOUNT_B: &str =
        "22222222-2222-4222-8222-222222222222:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const FILLER: &str = "filler:synthetic";

    fn database(manager: &str, account: &str, locale: &str) -> String {
        format!("Teams:{manager}:react-web-client:{account}:{locale}")
    }

    fn chains_of_a() -> String {
        database("replychain-manager", ACCOUNT_A, "en-us")
    }

    // The conversation ids of the dataset.
    const ONE_ON_ONE: &str =
        "19:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa_dddddddd-dddd-4ddd-8ddd-dddddddddddd@thread.v2";
    const MEETING: &str = "19:meeting_synthetic0001@thread.v2";
    const CHANNEL: &str = "19:channel_synthetic0001@thread.v2";

    fn blobs(leveldb: &Path) -> PathBuf {
        leveldb.with_extension("blob")
    }

    /// The folder `leveldb` read with every key kept.
    fn read_all(leveldb: &Path) -> Snapshot {
        leveldb::tests::read(leveldb, |_| true, &mut || {}).unwrap()
    }

    fn store(idb: &Idb, database: &str, store: &str) -> StoreId {
        let database = idb
            .databases()
            .iter()
            .find(|found| found.name == database)
            .unwrap();
        database
            .stores
            .iter()
            .find(|found| found.name == store)
            .unwrap()
            .id
    }

    /// A reply chain as the dataset's `chain` makes it, with the fields of a message that the tests
    /// compare.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Chain {
        conversation_id: String,
        reply_chain_id: String,
        message_map: BTreeMap<String, Message>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Message {
        version: String,
        original_arrival_time: Time,
        im_display_name: String,
        content: String,
    }

    #[derive(Deserialize, Debug, PartialEq)]
    #[serde(untagged)]
    enum Time {
        Text(String),
        Millis(f64),
    }

    /// The record of the first account's `replychains` store with the reply chain `id`, with its
    /// sequence and whether its payload was borrowed from the snapshot.
    fn chain(idb: &Idb, id: &str) -> Option<(Chain, u64, bool)> {
        let mut found = idb
            .records(store(idb, &chains_of_a(), "replychains"))
            .filter_map(|stored| {
                let payload = stored.payload.unwrap();
                let chain: Chain = v8::from_slice(&payload).unwrap();
                (chain.reply_chain_id == id).then_some((
                    chain,
                    stored.sequence,
                    matches!(payload, Cow::Borrowed(_)),
                ))
            });
        let chain = found.next();
        assert!(found.next().is_none());
        chain
    }

    /// The one message of the reply chain `id`, which is the message's id as well.
    fn message(idb: &Idb, id: &str) -> Message {
        let (mut chain, _, _) = chain(idb, id).unwrap();
        assert_eq!(chain.message_map.len(), 1);
        chain.message_map.remove(id).unwrap()
    }

    /// `noise` of the dataset: text that Snappy cannot shrink.
    fn noise(length: usize, seed: u32) -> String {
        let mut state = seed;
        let mut out = String::new();
        while out.len() < length {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let mut digits = Vec::new();
            let mut number = state;
            while number > 0 {
                digits.push(char::from_digit(number % 36, 36).unwrap());
                number /= 36;
            }
            out.extend(digits.iter().rev());
        }
        out.truncate(length);
        out
    }

    #[test]
    fn the_databases_and_their_stores_are_those_the_generator_opened() {
        let snapshot = read_all(&golden());
        let idb = Idb::open(&snapshot, &blobs(&golden())).unwrap();
        let found: BTreeMap<&str, Vec<&str>> = idb
            .databases()
            .iter()
            .map(|database| {
                (
                    &*database.name,
                    database.stores.iter().map(|store| &*store.name).collect(),
                )
            })
            .collect();
        // The databases of the dataset's passes, each with the stores `gen.html` creates in it.
        let chains = vec!["replychains", "replychains-2"];
        let expected = BTreeMap::from([
            (
                database("conversation-manager", ACCOUNT_A, "en-us"),
                vec!["conversations"],
            ),
            (
                database("conversation-manager", ACCOUNT_A, "ko-kr"),
                vec!["conversations"],
            ),
            (
                database("conversation-manager", ACCOUNT_B, "en-us"),
                vec!["conversations"],
            ),
            (database("profiles", ACCOUNT_A, "en-us"), vec!["profiles"]),
            (
                database("replychain-manager", ACCOUNT_A, "en-us"),
                chains.clone(),
            ),
            (
                database("replychain-manager", ACCOUNT_A, "ko-kr"),
                chains.clone(),
            ),
            (database("replychain-manager", ACCOUNT_B, "en-us"), chains),
            (FILLER.to_owned(), vec!["filler"]),
        ]);
        let expected: BTreeMap<&str, Vec<&str>> = expected
            .iter()
            .map(|(name, stores)| (&**name, stores.clone()))
            .collect();
        assert_eq!(found, expected);
        assert!(idb.damaged.is_empty());
    }

    #[test]
    fn a_store_holds_the_records_that_were_put_and_neither_replaced_nor_deleted() {
        let snapshot = read_all(&golden());
        let idb = Idb::open(&snapshot, &blobs(&golden())).unwrap();
        // Per store the dataset's puts, less those of a key put before, less its deletions.
        let expected = [
            (
                database("conversation-manager", ACCOUNT_A, "en-us"),
                "conversations",
                4,
            ),
            (
                database("conversation-manager", ACCOUNT_A, "ko-kr"),
                "conversations",
                4,
            ),
            (
                database("conversation-manager", ACCOUNT_B, "en-us"),
                "conversations",
                1,
            ),
            (database("profiles", ACCOUNT_A, "en-us"), "profiles", 3),
            // 21 puts, 3 of them of a reply chain put in pass 1, and 1 deletion.
            (chains_of_a(), "replychains", 17),
            (chains_of_a(), "replychains-2", 1),
            (
                database("replychain-manager", ACCOUNT_A, "ko-kr"),
                "replychains",
                2,
            ),
            (
                database("replychain-manager", ACCOUNT_A, "ko-kr"),
                "replychains-2",
                0,
            ),
            (
                database("replychain-manager", ACCOUNT_B, "en-us"),
                "replychains",
                1,
            ),
            (
                database("replychain-manager", ACCOUNT_B, "en-us"),
                "replychains-2",
                0,
            ),
            (FILLER.to_owned(), "filler", 3000),
        ];
        for (database, name, records) in expected {
            let payloads: Vec<_> = idb
                .records(store(&idb, &database, name))
                .map(|stored| stored.payload)
                .collect();
            assert_eq!(payloads.len(), records, "{database} {name}");
            assert!(payloads.iter().all(Result::is_ok), "{database} {name}");
        }
    }

    #[test]
    fn a_record_of_each_pass_decodes_and_a_replaced_one_shows_its_last_value() {
        let snapshot = read_all(&golden());
        let idb = Idb::open(&snapshot, &blobs(&golden())).unwrap();
        // The log begins with the sequence of its first batch, after the 7 bytes of a record header.
        let log = fs::read(golden().join("000006.log")).unwrap();
        let log_begins = u64::from_le_bytes(log[7..15].try_into().unwrap());

        // `plain`, put in pass 1: the tables hold it.
        let (plain, in_table, _) = chain(&idb, "1790000000001").unwrap();
        assert_eq!(plain.conversation_id, ONE_ON_ONE);
        assert_eq!(plain.message_map["1790000000001"].content, "Lunch at noon?");
        assert_eq!(
            plain.message_map["1790000000001"].im_display_name,
            "Dana Example"
        );
        assert!(in_table < log_begins);

        // `late`, put in pass 4: the log holds it.
        let (late, in_log, _) = chain(&idb, "1790000000006").unwrap();
        assert_eq!(
            late.message_map["1790000000006"].content,
            "<p>Written in the last pass</p>"
        );
        assert!(in_log >= log_begins);

        // `toEdit` of pass 1, which pass 3 put again as `edited`.
        let (edited, replaced, _) = chain(&idb, "1790000100003").unwrap();
        assert_eq!(edited.conversation_id, MEETING);
        assert_eq!(
            edited.message_map["1790000100003"].content,
            "<p>The final version is ready</p>"
        );
        assert_eq!(edited.message_map["1790000100003"].version, "1790000900000");
        assert!(replaced >= log_begins);

        // `toDelete` of pass 1, put again as `deleted` with an empty text.
        assert_eq!(message(&idb, "1790000100004").content, "");

        // The chain of `post`, put in pass 1 with two messages and in pass 3 with three.
        let (post, _, _) = chain(&idb, "1790000200001").unwrap();
        assert_eq!(post.conversation_id, CHANNEL);
        let messages: Vec<&str> = post.message_map.keys().map(|id| &**id).collect();
        assert_eq!(
            messages,
            ["1790000200001", "1790000200002", "1790000200003"]
        );
        assert_eq!(
            post.message_map["1790000200003"].content,
            "<p>일정 확인했습니다</p>"
        );

        // `purged`, put in pass 1 and deleted in pass 3.
        assert!(chain(&idb, "1790000300001").is_none());
    }

    #[test]
    fn two_byte_text_and_a_time_that_is_a_number_decode() {
        let snapshot = read_all(&golden());
        let idb = Idb::open(&snapshot, &blobs(&golden())).unwrap();
        // `korean` and `numericTime` of the dataset.
        let korean = message(&idb, "1790000100001");
        assert_eq!(korean.content, "<p>회의 자료 공유합니다</p>");
        assert_eq!(korean.im_display_name, "김하늘");
        assert_eq!(
            korean.original_arrival_time,
            Time::Text("2026-09-21T03:00:00.000Z".to_owned())
        );
        let numeric = message(&idb, "1790000100002");
        assert_eq!(numeric.original_arrival_time, Time::Millis(1790000100002.0));
    }

    #[test]
    fn a_value_in_each_envelope_decodes_to_the_text_that_was_put() {
        // The first characters of the dataset's `noise(70000, 0x2545f491)`, from Node.
        assert_eq!(noise(27, 0x2545_f491), "1qgw7ju12qgip7rzofjgwox21vc");
        let snapshot = read_all(&golden());
        let idb = Idb::open(&snapshot, &blobs(&golden())).unwrap();

        // `medium`: 9,507 characters, as they are in the record.
        let (medium, _, borrowed) = chain(&idb, "1790000000004").unwrap();
        let text = format!(
            "<p>{}</p>",
            "A medium paragraph of synthetic text. ".repeat(250)
        );
        assert_eq!(medium.message_map["1790000000004"].content, text);
        assert!(borrowed);

        // `large`: 180,007 two-byte characters, which Blink compressed (`FF 11 02`).
        let (large, _, borrowed) = chain(&idb, "1790000000005").unwrap();
        let text = format!(
            "<p>{}</p>",
            "큰 본문을 가진 합성 메시지입니다. ".repeat(9000)
        );
        assert_eq!(large.message_map["1790000000005"].content, text);
        assert!(!borrowed);

        // `huge`: 70,000 characters of noise, which Blink moved to a blob file (`FF 11 01`).
        let (huge, _, borrowed) = chain(&idb, "1790000000007").unwrap();
        let text = format!("<p>{}</p>", noise(70000, 0x2545_f491));
        assert_eq!(huge.message_map["1790000000007"].content, text);
        assert!(!borrowed);

        // `wideInTable` and `wideInLog`: 40,000 characters of noise each, more than a table block
        // and more than a log block hold.
        let text = format!("<p>{}</p>", noise(40000, 0x123_4567));
        assert_eq!(message(&idb, "1790000000008").content, text);
        let text = format!("<p>{}</p>", noise(40000, 0x765_4321));
        assert_eq!(message(&idb, "1790000000009").content, text);
    }

    #[test]
    fn a_blob_file_that_is_gone_makes_its_record_gone_and_no_other() {
        let (_dir, leveldb) = copy();
        // The one blob file of the cache: the value of `huge`.
        let blob = blobs(&leveldb).join("5").join("00").join("2");
        fs::remove_file(&blob).unwrap();
        let snapshot = read_all(&leveldb);
        let idb = Idb::open(&snapshot, &blobs(&leveldb)).unwrap();
        let unreadable: Vec<Unreadable> = idb
            .records(store(&idb, &chains_of_a(), "replychains"))
            .filter_map(|stored| stored.payload.err())
            .collect();
        let [Unreadable::Gone(file)] = &unreadable[..] else {
            panic!("{unreadable:?}");
        };
        // The `huge` message of the dataset: database 5, blob 2.
        assert_eq!(file, "blob 5/00/2");
    }

    #[test]
    fn a_blob_file_of_another_size_is_a_damaged_blob_reference() {
        let (_dir, leveldb) = copy();
        let blob = blobs(&leveldb).join("5").join("00").join("2");
        let whole = fs::read(&blob).unwrap();
        fs::write(&blob, &whole[..whole.len() - 1]).unwrap();
        let snapshot = read_all(&leveldb);
        let idb = Idb::open(&snapshot, &blobs(&leveldb)).unwrap();
        let unreadable: Vec<Unreadable> = idb
            .records(store(&idb, &chains_of_a(), "replychains"))
            .filter_map(|stored| stored.payload.err())
            .collect();
        assert!(
            matches!(&unreadable[..], [Unreadable::Blob(_)]),
            "{unreadable:?}"
        );
    }

    #[test]
    fn damage_in_a_table_is_scoped_to_the_stores_its_keys_span() {
        let (_dir, leveldb) = copy();
        let table = leveldb.join("000005.ldb");
        // The middle of the table of pass 2 lies in the filler records.
        flip(&table, fs::read(&table).unwrap().len() / 2);
        let snapshot = read_all(&leveldb);
        let idb = Idb::open(&snapshot, &blobs(&leveldb)).unwrap();
        let filler = store(&idb, FILLER, "filler");
        let chains = store(&idb, &chains_of_a(), "replychains");
        let [damage] = snapshot.damage() else {
            panic!("{:?}", snapshot.damage());
        };
        assert_eq!(damage.section, Section::Block);
        let scope = Scope::of(damage.keys.as_ref());
        assert!(scope.touches(&[chains, filler]));
        assert!(!scope.touches(&[chains, StoreId::GLOBAL, StoreId::metadata(filler.db)]));

        // The whole table, from the global metadata to the exists entries of the filler store.
        fs::write(&table, b"cut short").unwrap();
        let snapshot = read_all(&leveldb);
        let [damage] = snapshot.damage() else {
            panic!("{:?}", snapshot.damage());
        };
        assert_eq!(damage.section, Section::Table);
        let scope = Scope::of(damage.keys.as_ref());
        for id in [
            StoreId::GLOBAL,
            chains,
            StoreId::metadata(chains.db),
            filler,
        ] {
            assert!(scope.touches(&[id]), "{id:?}");
        }
        assert!(!scope.touches(&[StoreId {
            db: filler.db,
            store: filler.store + 1
        }]));
        assert!(!scope.touches(&[StoreId::metadata(filler.db + 1)]));
    }

    #[test]
    fn damage_without_keys_is_everywhere_and_a_store_is_itself() {
        let anywhere = [StoreId::GLOBAL, StoreId { db: 300, store: 7 }];
        assert_eq!(Scope::of(None), Scope::Everywhere);
        assert!(anywhere.iter().all(|id| Scope::Everywhere.touches(&[*id])));
        assert!(!Scope::Everywhere.touches(&[]));
        // A bound that is no IndexedDB key: its prefix asks for more bytes than it has.
        let keys: Keys = (Box::from([0xFF, 1]), Box::from([0, 5, 1, 1]));
        assert_eq!(Scope::of(Some(&keys)), Scope::Everywhere);
        let store = Scope::Store(StoreId { db: 5, store: 1 });
        assert!(store.touches(&[StoreId::GLOBAL, StoreId { db: 5, store: 1 }]));
        assert!(!store.touches(&[
            StoreId::GLOBAL,
            StoreId::metadata(5),
            StoreId { db: 5, store: 2 }
        ]));
    }

    #[test]
    fn metadata_and_the_records_and_blob_entry_lists_of_the_stores_read_are_kept() {
        let read = BTreeSet::from([StoreId { db: 5, store: 1 }]);
        // The index id is the last of the prefix: 0 metadata, 1 records, 2 exists entries, 3 blob
        // entry lists, 30 and up indexes.
        for (index, is_kept) in [
            (0, true),
            (1, true),
            (2, false),
            (3, true),
            (30, false),
            (31, false),
        ] {
            assert_eq!(
                kept(&[0, 5, 1, index, 1, 2, 3], &read),
                is_kept,
                "index {index}"
            );
            // Store 2 of the database, which is not read.
            assert_eq!(
                kept(&[0, 5, 2, index, 1, 2, 3], &read),
                index == 0,
                "index {index}"
            );
        }
        // The metadata of the database and the global metadata.
        assert!(kept(&[0, 5, 0, 0, 50], &BTreeSet::new()));
        assert!(kept(&[0, 0, 0, 0, 201], &BTreeSet::new()));
        assert!(!kept(&[0, 5, 1, 1, 1, 2, 3], &BTreeSet::new()));
        assert!(!kept(&[], &read));
        assert!(!kept(&[0, 5], &read));
    }

    /// A string with its length as the metadata keys hold it.
    fn with_length(text: &str) -> Vec<u8> {
        let units: Vec<u16> = text.encode_utf16().collect();
        assert!(units.len() < 128);
        let mut bytes = vec![units.len() as u8];
        bytes.extend(units.iter().flat_map(|unit| unit.to_be_bytes()));
        bytes
    }

    #[test]
    fn ids_of_more_than_one_byte_are_read_as_chromium_writes_them() {
        // Database 300 and object store 200. The prefix byte holds the lengths of the ids less one:
        // two bytes for the database id, in the three high bits. The value of a database name is
        // the id little-endian, 2C 01, where a varint would read 44. The store id in a metadata
        // key is a varint: C8 01.
        let name = [
            &[0, 0, 0, 0, 201][..],
            &with_length("https_example.com_0@1"),
            &with_length("합성 🙂"),
        ]
        .concat();
        let store_name = [0b0010_0000, 0x2C, 0x01, 0, 0, 50, 0xC8, 0x01, 0];
        let store_key_path = [0b0010_0000, 0x2C, 0x01, 0, 0, 50, 0xC8, 0x01, 1];
        let record = [0b0010_0000, 0x2C, 0x01, 200, 1, 1, 1, 0, b'k'];
        // A value: its version, then an envelope of Blink version 20, which has no trailer offset.
        let value = [&[5, 0xFF, 20][..], b"\xff\x0fT"].concat();
        let snapshot = holding(
            "idb_cmp1",
            &[
                (&name, &[0x2C, 0x01]),
                (&store_name, &with_length("저장소")[1..]),
                (&store_key_path, b"not a name"),
                (&record, &value),
            ],
        );
        let idb = Idb::open(&snapshot, Path::new("no blobs")).unwrap();
        let [database] = idb.databases() else {
            panic!("{}", idb.databases().len());
        };
        assert_eq!((database.id, &*database.name), (300, "합성 🙂"));
        let [store] = &database.stores[..] else {
            panic!("{}", database.stores.len());
        };
        assert_eq!(
            (store.id, &*store.name),
            (
                StoreId {
                    db: 300,
                    store: 200
                },
                "저장소"
            )
        );
        let payloads: Vec<_> = idb
            .records(store.id)
            .map(|stored| stored.payload.unwrap())
            .collect();
        assert_eq!(payloads, [&b"\xff\x0fT"[..]]);
        assert!(idb.damaged.is_empty());
    }

    #[test]
    fn metadata_that_does_not_decode_is_damage_of_that_metadata() {
        let name = [
            &[0, 0, 0, 0, 201][..],
            &with_length("origin"),
            &with_length("first"),
        ]
        .concat();
        // A name that ends inside a UTF-16 unit, and a store name that is half a surrogate pair.
        let cut_name = [
            &[0, 0, 0, 0, 201][..],
            &with_length("origin"),
            &[9, 0, b'x'],
        ]
        .concat();
        let store_name = [0, 7, 0, 0, 50, 1, 0];
        let snapshot = holding(
            "idb_cmp1",
            &[
                (&name, &[7]),
                (&cut_name, &[8]),
                (&store_name, &[0xD8, 0x00]),
            ],
        );
        let idb = Idb::open(&snapshot, Path::new("no blobs")).unwrap();
        assert_eq!(idb.databases().len(), 1);
        assert!(idb.databases()[0].stores.is_empty());
        let scopes: Vec<&Scope> = idb.damaged.iter().map(|(scope, _)| scope).collect();
        assert_eq!(
            scopes,
            [
                &Scope::Store(StoreId::GLOBAL),
                &Scope::Store(StoreId::metadata(7))
            ]
        );
    }

    #[test]
    fn a_trailer_ends_the_payload_and_an_envelope_that_is_not_one_is_unreadable() {
        let record = |value: &[u8]| {
            let name = [
                &[0, 0, 0, 0, 201][..],
                &with_length("origin"),
                &with_length("name"),
            ]
            .concat();
            let snapshot = holding(
                "idb_cmp1",
                &[
                    (&name, &[7]),
                    (&[0, 7, 0, 0, 50, 1, 0], &[0, b's']),
                    (&[0, 7, 1, 1, 1, 0, b'k'], value),
                ],
            );
            let idb = Idb::open(&snapshot, Path::new("no blobs")).unwrap();
            let mut records = idb.records(StoreId { db: 7, store: 1 });
            records.next().unwrap().payload.map(Cow::into_owned)
        };
        // Blink version 21: `FE`, the offset of the trailer from the envelope's start, its size.
        let trailer = |offset: u64, size: u32| {
            [
                &[1, 0xFF, 21, 0xFE][..],
                &offset.to_be_bytes(),
                &size.to_be_bytes(),
            ]
            .concat()
        };
        assert_eq!(
            record(&[&trailer(0, 0)[..], b"\xff\x10T"].concat()).unwrap(),
            b"\xff\x10T"
        );
        assert_eq!(
            record(&[&trailer(18, 2)[..], b"\xff\x10T\xa0\x00"].concat()).unwrap(),
            b"\xff\x10T"
        );
        for value in [
            &b""[..],
            b"\x01",
            b"\x01\x00\x15",
            b"\x01\xff\x15\xff\x10T",
            &[&trailer(19, 2)[..], b"\xff\x10T\xa0\x00"].concat(),
            &[&trailer(3, 2)[..], b"\xff\x10T\xa0\x00"].concat(),
            b"\x01\xff\x11",
            b"\x01\xff\x11\x03",
            b"\x01\xff\x11\x02not snappy",
            b"\x01\xff\x11\x01\x05",
        ] {
            assert!(
                matches!(record(value), Err(Unreadable::Envelope(_))),
                "{value:?}"
            );
        }
        // A blob reference without the blob entry list of its record.
        assert!(matches!(
            record(b"\x01\xff\x11\x01\x05\x00"),
            Err(Unreadable::Blob(_))
        ));
        // Snappy that gives 21 bytes for each of its own reads; one that declares 1 MiB for its 7
        // is refused by its declared length.
        let envelope = [&b"\xff\x10\xff\x0f\"\x80\x80\x04"[..], &[b'a'; 1 << 16]].concat();
        let packed = snap::raw::Encoder::new().compress_vec(&envelope).unwrap();
        assert!(packed.len() * 21 < envelope.len(), "{}", packed.len());
        let unpacked = record(&[&b"\x01\xff\x11\x02"[..], &packed].concat()).unwrap();
        assert_eq!(unpacked, envelope[2..]);
        let declared = record(b"\x01\xff\x11\x02\x80\x80\x40\x00a\x00b");
        assert!(
            matches!(&declared, Err(Unreadable::Envelope(reason)) if reason.contains("more than")),
            "{declared:?}"
        );
    }

    #[test]
    fn no_value_broken_in_its_envelope_makes_the_unwrapping_panic_or_give_more() {
        let snapshot = read_all(&golden());
        let idb = Idb::open(&snapshot, &blobs(&golden())).unwrap();
        let mut tried = 0;
        let mut panics = Vec::new();
        let teams = idb
            .databases()
            .iter()
            .filter(|db| db.name.starts_with("Teams:"));
        for store in teams.flat_map(|database| &database.stores) {
            let prefix = store.id.prefix(RECORDS).encode();
            for entry in snapshot.live(&prefix) {
                let key = &entry.key[prefix.len()..];
                let whole = idb.payload(store.id, key, entry.value).unwrap().len();
                // The length a Snappy stream declares is left as it is: the decoder allocates it
                // before it reads the stream.
                let (_, version) = varint(entry.value).unwrap();
                let declared = match entry.value[version..] {
                    [0xFF, 0x11, 0x02, ref stream @ ..] => {
                        version + 2..version + 3 + varint(stream).unwrap().1
                    }
                    _ => 0..0,
                };
                let offsets = mutations::ends(entry.value.len(), 32)
                    .into_iter()
                    .filter(|at| !declared.contains(at));
                for (what, broken) in mutations::mutants(entry.value, offsets) {
                    tried += 1;
                    let panicked = mutations::panic_of(|| {
                        if let Ok(payload) = idb.payload(store.id, key, &broken) {
                            assert!(payload.len() <= whole.max(broken.len()));
                        }
                    });
                    if let Some(message) = panicked {
                        panics.push(format!("{} {what}: {message}", store.name));
                    }
                }
            }
        }
        assert!(tried > 5_000, "{tried} mutations");
        assert!(
            panics.is_empty(),
            "{} of {tried} panicked:\n{}",
            panics.len(),
            panics.join("\n")
        );
    }

    #[test]
    fn a_blob_entry_list_gives_the_number_of_the_entry_asked_for() {
        // A blob (kind 0): number 2, no MIME type, 70,767 bytes. A file (kind 1): number 300, the
        // MIME type "a", 5 bytes, the name "f", a modification time. A file system handle (kind 2)
        // with a token of three bytes. Then a blob with the number 4.
        let list = [
            &[0, 2, 0, 0xEF, 0xA8, 0x04][..],
            &[1, 0xAC, 0x02, 1, 0, b'a', 5, 1, 0, b'f', 0x80, 0x01],
            &[2, 3, 9, 9, 9],
            &[0, 4, 0, 1],
        ]
        .concat();
        assert_eq!(blob_number(&list, 0), Ok(2));
        assert_eq!(blob_number(&list, 1), Ok(300));
        assert!(blob_number(&list, 2).is_err());
        assert_eq!(blob_number(&list, 3), Ok(4));
        assert!(blob_number(&list, 4).is_err());
        assert!(blob_number(&list[..list.len() - 1], 3).is_err());
        assert!(blob_number(&[7], 0).is_err());
    }

    #[test]
    fn no_blob_entry_list_broken_at_a_byte_makes_its_reading_panic_or_run_past_it() {
        let snapshot = read_all(&golden());
        let idb = Idb::open(&snapshot, &blobs(&golden())).unwrap();
        let mut lists: Vec<Vec<u8>> = idb
            .databases()
            .iter()
            .flat_map(|database| &database.stores)
            .flat_map(|store| {
                let lists = snapshot.live(&store.id.prefix(BLOB_ENTRIES).encode());
                lists.map(|entry| entry.value.to_vec()).collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(lists.len(), 1, "the list of `huge`");
        // A list of each kind of entry, as the test above writes it.
        lists.push(
            [
                &[0, 2, 0, 0xEF, 0xA8, 0x04][..],
                &[1, 0xAC, 0x02, 1, 0, b'a', 5, 1, 0, b'f', 0x80, 0x01],
                &[2, 3, 9, 9, 9],
                &[0, 4, 0, 1],
            ]
            .concat(),
        );
        let mut panics = Vec::new();
        for list in &lists {
            for (what, broken) in mutations::mutants(list, 0..list.len()) {
                // An index past every entry ends at the end of the list.
                for index in [0, 1, 3, u64::MAX] {
                    if let Some(message) = mutations::panic_of(|| {
                        let _ = blob_number(&broken, index);
                    }) {
                        panics.push(format!("{what}, entry {index}: {message}"));
                    }
                }
            }
        }
        assert!(panics.is_empty(), "{}", panics.join("\n"));
    }

    #[test]
    fn a_blob_lies_under_its_database_and_the_second_byte_of_its_number() {
        // Chromium: the database id in hex, `(number & 0xff00) >> 8` as two hex digits, the number
        // in hex.
        assert_eq!(blob_name(5, 2), "5/00/2");
        assert_eq!(blob_name(300, 0x1_2abc), "12c/2a/12abc");
    }

    #[test]
    fn another_comparator_than_indexeddbs_is_refused() {
        let snapshot = holding("leveldb.BytewiseComparator", &[]);
        assert!(Idb::open(&snapshot, Path::new("no blobs")).is_err());
    }
}

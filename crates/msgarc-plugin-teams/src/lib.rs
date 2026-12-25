//! The Teams source plugin: reads the IndexedDB cache that the Teams desktop client (WebView2, 2023
//! and later) keeps on disk, and turns the messages of one account into records of protocol v2.
//!
//! The cache folder is read in place and only read: no LevelDB engine, no `LOCK`, no copy. Each
//! format has one private module: `leveldb` (MANIFEST, tables, write-ahead logs), `idb` (IndexedDB
//! keys and metadata, Blink's value envelope, blob files), `v8` (the V8 ValueSerializer as a serde
//! `Deserializer`) and `html` (message bodies). `teams` holds the Teams schema, the merge of an
//! account's copies and the mapping to records. This file owns the read as a whole: it calls
//! `leveldb`, `idb` and `v8`, hands what they decode to `teams`, and scopes what they could not
//! read. The other calls between modules: `idb` reads a `leveldb::Snapshot`, `teams` reads message
//! bodies with `html`, and `leveldb`, `idb` and `v8` read numbers with `varint` of this file, as
//! `leveldb` and `idb` read Snappy streams with its `snappy`. No other module calls another.

#[cfg(test)]
#[path = "../tests/common/fixture.rs"]
mod fixture;
mod html;
mod idb;
mod leveldb;
mod teams;
mod v8;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use msgarc_protocol::Record;
use serde_json::Value;

use crate::idb::{Scope, StoreId, Unreadable};
use crate::leveldb::Section;
use crate::teams::{Account, CHAINS, CONVERSATIONS, PROFILES, TeamsDb, in_family};

pub use crate::teams::{ANNOTATOR, category};

/// The most of the guard a cursor holds, so that its line stays far from the protocol's 8 MB.
const GUARD_BYTES: usize = 1_000_000;

/// The folder is read again while a file its MANIFEST or a record names is gone, up to this many
/// reads in all. No wait between reads: a compaction finishes within the time one read takes.
const READS: usize = 3;

/// What one read of a cache folder found.
///
/// Every record came from one MANIFEST version of the folder and the logs after it, and `damage`
/// names every section of the folder that the read could not see.
pub struct Cache {
    /// By `<tenantId>:<userObjectId>` in lower case.
    accounts: BTreeMap<String, Sourced>,
    damage: Vec<Damage>,
    files: leveldb::Files,
    /// 1, or more when the writer moved on during a read.
    reads: usize,
}

/// An account and where it was read from.
#[derive(Default)]
struct Sourced {
    account: Account,
    /// Global metadata, the metadata of each of the account's databases, and every store read.
    /// Damage that touches one of them fails `fetch` for the account.
    stores: Vec<StoreId>,
    /// The values of the records decoded that the decoding skipped without reading them.
    skipped: v8::Skipped,
}

/// How a record of a store of the family is decoded and merged into its account, from its sequence
/// and its V8 payload, with the values the decoding skipped without reading them.
type Offer = fn(&mut Account, u64, &[u8]) -> Result<v8::Skipped, v8::Error>;

/// The stores read, each family with what its records are.
const FAMILIES: [((&str, &str), Offer); 3] = [
    (CHAINS, |account, sequence, payload| {
        let (chain, skipped) = v8::from_slice_skipping(payload)?;
        account.offer_chain(sequence, chain);
        Ok(skipped)
    }),
    (CONVERSATIONS, |account, sequence, payload| {
        let (conversation, skipped) = v8::from_slice_skipping(payload)?;
        account.offer_conversation(sequence, conversation);
        Ok(skipped)
    }),
    (PROFILES, |account, sequence, payload| {
        let (profile, skipped) = v8::from_slice_skipping(payload)?;
        account.offer_profile(sequence, profile);
        Ok(skipped)
    }),
];

impl Cache {
    /// Reads the cache folder `leveldb`, the `….indexeddb.leveldb` folder as the user wrote it, and
    /// the blob folder beside it, `….indexeddb.blob`.
    ///
    /// A file that is gone during a read starts the read again, up to `READS` reads in all; after
    /// the last, what is still gone is damage like any other. Fails only when the folder cannot be
    /// read as an IndexedDB at all: no `CURRENT`, a MANIFEST that does not parse, another comparator
    /// than IndexedDB's, an I/O error other than a missing file. Damage does not fail it: it is in
    /// the result, scoped to the object stores whose records it may hide.
    pub fn read(leveldb: &Path) -> Result<Cache, String> {
        Cache::read_pinning(leveldb, Decoding::All, &mut || {})
    }

    /// As `read`, for `fetch` with the same `account`: the records of the account it answers for
    /// are decoded, and those of every other account are not. The other accounts are known by
    /// their keys and databases alone, so `stats` counts no message of them.
    pub fn read_for(leveldb: &Path, account: Option<&str>) -> Result<Cache, String> {
        Cache::read_pinning(leveldb, Decoding::For(account), &mut || {})
    }

    /// As `read`, decoding the records of the accounts `decoding` names, with `pinning` run in every
    /// read of the folder where `leveldb::pin` runs it.
    fn read_pinning(
        leveldb: &Path,
        decoding: Decoding<'_>,
        pinning: &mut dyn FnMut(),
    ) -> Result<Cache, String> {
        let blobs = leveldb.with_extension("blob");
        let mut reads = 1;
        loop {
            let snapshot = Cache::snapshot(leveldb, &blobs, decoding, pinning)?;
            let cache = Cache::decode(&snapshot, &blobs, reads, decoding)?;
            let whole = cache
                .damage
                .iter()
                .all(|damage| damage.kind != Kind::Missing);
            if whole || reads == READS {
                return Ok(cache);
            }
            reads += 1;
        }
    }

    /// One read of the folder for `decode` with `decoding`: of one pinned version, a read of the
    /// metadata alone, which names the stores of the families, and then a read that also keeps the
    /// records and blob entry lists of the stores whose records `decoding` decodes. The values of
    /// no other store are held.
    fn snapshot(
        leveldb: &Path,
        blobs: &Path,
        decoding: Decoding<'_>,
        pinning: &mut dyn FnMut(),
    ) -> Result<leveldb::Snapshot, String> {
        let pinned = leveldb::pin(leveldb, pinning)?;
        let metadata = pinned.read(&|key| idb::kept(key, &BTreeSet::new()))?;
        let stores: BTreeSet<StoreId> = families(&idb::Idb::open(&metadata, blobs)?, decoding)
            .into_iter()
            .filter(|family| family.decoded)
            .flat_map(|family| family.stores.into_iter().map(|store| store.id))
            .collect();
        pinned.read(&|key| idb::kept(key, &stores))
    }

    /// The answer to `fetch` for one account, without `done`: a `log` record for each kind of
    /// message left out or cut, with its count, then per message an `item`, or a `delete` when
    /// Teams marked it deleted, in the order of conversation id and message id.
    ///
    /// `account` may be absent when the cache holds exactly one; it is compared without regard to
    /// ASCII case. Fails, so that the host stores nothing of the run, when the account is not in the
    /// cache, when the cache holds several and none is named (the error lists their keys), and when
    /// damage touches a store or metadata the account's messages, titles or sender names are read
    /// from: a record of the account could then be missing, older than the one the archive has, or
    /// without the deletion it has.
    ///
    /// On a cache that `read_for` read, `account` is the one the read was given.
    ///
    /// `cursor` is the cursor the host returned, `{"v": 1, "newer": {...}}` (`teams::Guard`), or
    /// none. The answer ends with the cursor for the next run, which holds at most `GUARD_BYTES` of
    /// it, the newest versions first.
    pub fn fetch(
        &self,
        account: Option<&str>,
        cursor: Option<&Value>,
    ) -> Result<Vec<Record<Value>>, String> {
        let guard = match cursor {
            None | Some(Value::Null) => teams::Guard::default(),
            Some(cursor) if cursor.get("v") == Some(&Value::from(1)) => match cursor.get("newer") {
                None => teams::Guard::default(),
                Some(newer) => serde_json::from_value(newer.clone())
                    .map_err(|_| "the cursor does not read; run a full ingest of the source")?,
            },
            Some(_) => {
                return Err(
                    "the cursor is of another form; run a full ingest of the source".to_owned(),
                );
            }
        };
        let sourced = self.account(account)?;
        let touching = self.touching(sourced);
        if !touching.is_empty() {
            let kinds: Vec<String> = by_kind(&touching)
                .into_iter()
                .filter_map(|(name, count, first)| {
                    Some(format!("{name}: {count} (the first: {})", first?))
                })
                .collect();
            return Err(format!(
                "the cache is damaged where the account is read from, and nothing is written, since a part of it could bring back what was edited or deleted: {}",
                kinds.join("; ")
            ));
        }
        let fetched = sourced.account.fetch(&guard);
        let mut records: Vec<Record<Value>> = [
            (
                "messages left out without a readable time",
                fetched.without_time,
            ),
            (
                "messages left out without text or attachment",
                fetched.empty,
            ),
            ("texts cut at the longest an item may hold", fetched.cut),
            (
                "items whose reactions were cut at the most an item may hold",
                fetched.cut_reactions,
            ),
            (
                "messages left out for a conversation id or message id that is empty or longer than 1,000 characters",
                fetched.unnamed,
            ),
            (
                "messages kept as stored, since their newer copy left the cache",
                fetched.older,
            ),
            (
                "messages written without their reactions, since properties.emotions does not read",
                fetched.unread_reactions,
            ),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(what, count)| Record::Log {
            level: "warn".to_owned(),
            msg: format!("{what}: {count}"),
        })
        .collect();
        records.extend(fetched.records);
        let mut newer: Vec<_> = fetched.guard.into_iter().collect();
        newer.sort_by_key(|(_, teams::Newer(version, _))| std::cmp::Reverse(*version));
        let mut bytes = 0;
        newer.retain(|(id, _)| {
            bytes += id.len() + 32;
            bytes <= GUARD_BYTES
        });
        let newer: teams::Guard = newer.into_iter().collect();
        records.push(Record::Cursor {
            value: serde_json::json!({"v": 1, "newer": newer}),
        });
        Ok(records)
    }

    /// The counts that `--stats` prints, one `key: value` per line: files and bytes read, reads,
    /// unfinished log records, damage by kind, each kind that has any followed by the reason of its
    /// first; then for each account, as `account 1`, `account 2` in the order of their keys, the
    /// lines of `Account::stats`, the values of its records left unread by their tag, and the
    /// damage that touches it. Never a name, an id, a title or a text.
    pub fn stats(&self) -> impl fmt::Display + '_ {
        Stats(self)
    }

    /// What the read went through, as (name, count): the files and the bytes read, the reads, and
    /// the unfinished log records. The first lines of `stats`; no account is mapped for them.
    pub fn read_counts(&self) -> [(&'static str, u64); 4] {
        [
            ("files", self.files.tables + self.files.logs),
            ("bytes", self.files.bytes),
            ("reads", self.reads as u64),
            ("unfinished log records", self.files.unfinished),
        ]
    }

    /// Decodes one snapshot into accounts and scoped damage, the records of the accounts that
    /// `decoding` names only.
    fn decode(
        snapshot: &leveldb::Snapshot,
        blobs: &Path,
        reads: usize,
        decoding: Decoding<'_>,
    ) -> Result<Cache, String> {
        let idb = idb::Idb::open(snapshot, blobs)?;
        let mut damage: Vec<Damage> = snapshot
            .damage()
            .iter()
            .map(|damage| Damage {
                kind: match damage.section {
                    Section::Table => Kind::Table,
                    Section::Block => Kind::Block,
                    Section::Log => Kind::Log,
                    Section::Missing => Kind::Missing,
                },
                scope: Scope::of(damage.keys.as_ref()),
                reason: format!("{}: {}", damage.place, damage.reason),
            })
            .collect();
        let mut accounts = BTreeMap::<String, Sourced>::new();
        for family in families(&idb, decoding) {
            let sourced = accounts
                .entry(family.db.account.to_ascii_lowercase())
                .or_default();
            sourced.account.database(&family.db);
            sourced
                .stores
                .extend([StoreId::GLOBAL, StoreId::metadata(family.database.id)]);
            sourced
                .stores
                .extend(family.stores.iter().map(|store| store.id));
            if !family.decoded {
                continue;
            }
            for store in &family.stores {
                for stored in idb.records(store.id) {
                    let (kind, reason) = match stored.payload {
                        Ok(payload) => {
                            match (family.offer)(&mut sourced.account, stored.sequence, &payload) {
                                Ok(skipped) => {
                                    sourced.skipped += skipped;
                                    continue;
                                }
                                Err(error @ v8::Error::Format(_)) => {
                                    (Kind::Value, error.to_string())
                                }
                                Err(error @ v8::Error::Shape(_)) => {
                                    (Kind::Shape, error.to_string())
                                }
                            }
                        }
                        Err(Unreadable::Envelope(reason)) => (Kind::Value, reason),
                        Err(Unreadable::Blob(reason)) => (Kind::Blob, reason),
                        Err(Unreadable::Gone(file)) => (
                            Kind::Missing,
                            format!("{file}: a record names the file, and it is gone"),
                        ),
                    };
                    damage.push(Damage {
                        kind,
                        scope: Scope::Store(store.id),
                        reason,
                    });
                }
            }
        }
        damage.extend(idb.damaged.into_iter().map(|(scope, reason)| Damage {
            kind: Kind::Metadata,
            scope,
            reason,
        }));
        Ok(Cache {
            accounts,
            damage,
            files: snapshot.files(),
            reads,
        })
    }

    /// The account `key` names, or the only one.
    fn account(&self, key: Option<&str>) -> Result<&Sourced, String> {
        let keys = || {
            let keys: Vec<&str> = self.accounts.keys().map(String::as_str).collect();
            keys.join(", ")
        };
        let mut all = self.accounts.values();
        match (key, all.next(), all.next()) {
            (_, None, _) => Err("the cache holds no Teams account".to_owned()),
            (Some(key), ..) => self
                .accounts
                .get(&key.to_ascii_lowercase())
                .ok_or_else(|| format!("the cache holds no account {key}; it holds {}", keys())),
            (None, Some(only), None) => Ok(only),
            (None, ..) => Err(format!(
                "the cache holds {} accounts, and a source reads one: set account to one of {}",
                self.accounts.len(),
                keys()
            )),
        }
    }

    /// The damage that may hide a record or a name of the account.
    fn touching(&self, sourced: &Sourced) -> Vec<&Damage> {
        self.damage
            .iter()
            .filter(|damage| damage.scope.touches(&sourced.stores))
            .collect()
    }
}

/// The accounts whose records a read decodes.
#[derive(Clone, Copy)]
enum Decoding<'a> {
    /// Every account, as `stats` counts them.
    All,
    /// The account that `fetch` answers for with this key: the one it names, or the only one.
    For(Option<&'a str>),
}

impl Decoding<'_> {
    /// Whether the records of the account `key`, in lower case, are decoded in a cache of
    /// `accounts` accounts.
    fn decodes(self, key: &str, accounts: usize) -> bool {
        match self {
            Decoding::All => true,
            Decoding::For(Some(named)) => named.eq_ignore_ascii_case(key),
            Decoding::For(None) => accounts == 1,
        }
    }
}

/// A database that a family is read from.
struct Family<'i> {
    database: &'i idb::Database,
    db: TeamsDb<'i>,
    /// The family's store and its numbered copies.
    stores: Vec<&'i idb::Store>,
    offer: Offer,
    /// Whether the read decodes the records of `stores`.
    decoded: bool,
}

/// The databases of `idb` that a family is read from, in the order of `Idb::databases`.
fn families<'i>(idb: &'i idb::Idb<'_>, decoding: Decoding<'_>) -> Vec<Family<'i>> {
    let found: Vec<(&idb::Database, TeamsDb, &str, Offer)> = idb
        .databases()
        .iter()
        .filter_map(|database| {
            let db = TeamsDb::parse(&database.name)?;
            let ((_, family), offer) = FAMILIES
                .iter()
                .find(|((manager, _), _)| *manager == db.manager)?;
            Some((database, db, *family, *offer))
        })
        .collect();
    let keys: BTreeSet<String> = found
        .iter()
        .map(|(_, db, _, _)| db.account.to_ascii_lowercase())
        .collect();
    found
        .into_iter()
        .map(|(database, db, family, offer)| Family {
            database,
            stores: database
                .stores
                .iter()
                .filter(|store| in_family(&store.name, family))
                .collect(),
            decoded: decoding.decodes(&db.account.to_ascii_lowercase(), keys.len()),
            db,
            offer,
        })
        .collect()
}

/// A section the read could not see, and the stores whose records it may hide.
struct Damage {
    kind: Kind,
    scope: Scope,
    /// What went wrong, with nothing of the cache's content: file names, offsets, tags, schema terms.
    reason: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A table whose footer or index does not read, or whose size is not the MANIFEST's.
    Table,
    /// A data block with a bad checksum, an unknown compression, or entries that do not parse.
    Block,
    /// A log record that does not read, with a whole record after it; its keys are unknown.
    Log,
    /// A table, log or blob file that was gone in the last read.
    Missing,
    /// A database name or an object store name that does not decode.
    Metadata,
    /// A value whose envelope or V8 payload does not decode.
    Value,
    /// A value moved to a blob file that its blob entry list does not name, or of another size.
    Blob,
    /// A value that decodes but is not shaped as the Teams schema says.
    Shape,
}

impl Kind {
    /// The kinds of damage as `--stats` and the `fetch` error name them, in the order they list
    /// them.
    const NAMES: [(Kind, &str); 8] = [
        (Kind::Table, "damaged tables"),
        (Kind::Block, "damaged blocks"),
        (Kind::Log, "damaged log records"),
        (Kind::Missing, "missing files"),
        (Kind::Metadata, "undecodable metadata"),
        (Kind::Value, "undecodable values"),
        (Kind::Blob, "damaged blob references"),
        (Kind::Shape, "records of another shape"),
    ];
}

/// Per kind, in the order of `Kind::NAMES`: its name, how many of `damage` are of it, and the reason
/// of the first of them.
fn by_kind<'a>(damage: &[&'a Damage]) -> [(&'static str, usize, Option<&'a str>); 8] {
    Kind::NAMES.map(|(kind, name)| {
        let mut of_kind = damage.iter().filter(|damage| damage.kind == kind);
        let first = of_kind.next().map(|damage| damage.reason.as_str());
        (name, usize::from(first.is_some()) + of_kind.count(), first)
    })
}

struct Stats<'a>(&'a Cache);

impl fmt::Display for Stats<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cache = self.0;
        for (name, count) in cache.read_counts() {
            writeln!(f, "{name}: {count}")?;
        }
        let all: Vec<&Damage> = cache.damage.iter().collect();
        for (name, count, first) in by_kind(&all) {
            writeln!(f, "{name}: {count}")?;
            if let Some(first) = first {
                writeln!(f, "{name}, the first: {first}")?;
            }
        }
        writeln!(f, "accounts: {}", cache.accounts.len())?;
        for (number, sourced) in (1..).zip(cache.accounts.values()) {
            writeln!(f, "account {number}:")?;
            write!(f, "{}", sourced.account.stats())?;
            for (tag, count) in sourced.skipped.by_tag() {
                writeln!(f, "values left unread with {tag}: {count}")?;
            }
            writeln!(f, "damage touching it: {}", cache.touching(sourced).len())?;
        }
        Ok(())
    }
}

/// An unsigned LEB128 number as LevelDB, IndexedDB and V8 write it: seven bits per byte, low bits
/// first. The number and the bytes it took; None when the bytes end first or it runs past 10 bytes.
pub(crate) fn varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut number = 0;
    for (i, byte) in bytes.iter().take(10).enumerate() {
        number |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((number, i + 1));
        }
    }
    None
}

/// How many bytes a raw Snappy stream may declare for each of its own. No element of a stream
/// gives more than 64 bytes for the 3 it takes, so a stream that declares more is damaged.
const SNAPPY_RATIO: usize = 22;

/// The bytes a raw Snappy stream holds. One that declares more than `SNAPPY_RATIO` bytes for each
/// of its own is refused before they are allocated: a broken length would allocate up to 4 GiB.
pub(crate) fn snappy(stream: &[u8]) -> Result<Vec<u8>, String> {
    let declared = snap::raw::decompress_len(stream).map_err(|error| error.to_string())?;
    if declared > stream.len().saturating_mul(SNAPPY_RATIO) {
        return Err(format!(
            "a Snappy stream that declares {declared} bytes, more than its {} can hold",
            stream.len()
        ));
    }
    snap::raw::Decoder::new()
        .decompress_vec(stream)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;
    use crate::fixture::{copy, golden};
    use crate::leveldb::tests::holding;
    use crate::teams::ReplyChain;

    // `A` and `B` of `tests/golden/dataset.js`.
    pub(super) const FIRST: &str =
        "11111111-1111-4111-8111-111111111111:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    pub(super) const SECOND: &str =
        "22222222-2222-4222-8222-222222222222:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    #[test]
    fn a_cursor_keeps_the_newest_versions_that_fit_its_bytes() {
        let cache = Cache::read(&golden()).unwrap();
        // Ids of one length, each with the version of its number: more than the cursor may hold.
        let id = |n: u64| format!("19:guard@thread.v2/{n:020}");
        let entries = 40_000u64;
        let newer: serde_json::Map<String, Value> =
            (1..=entries).map(|n| (id(n), json!([n, false]))).collect();
        let records = cache
            .fetch(Some(FIRST), Some(&json!({"v": 1, "newer": newer})))
            .unwrap();
        let Some(Record::Cursor { value }) = records.last() else {
            panic!("the answer ends with its cursor")
        };
        let kept = value["newer"].as_object().unwrap();
        let fits = (GUARD_BYTES / (id(1).len() + 32)) as u64;
        assert_eq!(kept.len() as u64, fits);
        assert!(kept.contains_key(&id(entries)) && kept.contains_key(&id(entries - fits + 1)));
        assert!(!kept.contains_key(&id(entries - fits)));
        let line = serde_json::to_string(&records.last().unwrap()).unwrap();
        assert!(
            line.len() < msgarc_protocol::MAX_LINE_BYTES / 4,
            "{} bytes",
            line.len()
        );
    }

    #[test]
    fn a_cursor_that_does_not_read_fails_the_fetch_and_names_the_way_out() {
        let cache = Cache::read(&golden()).unwrap();
        for cursor in [
            json!({"v": 1, "newer": [1, 2]}),
            json!({"v": 1, "newer": {"x": [1]}}),
            json!({"v": 2}),
            json!("a position"),
        ] {
            let error = cache.fetch(Some(FIRST), Some(&cursor)).unwrap_err();
            assert!(error.contains("full ingest"), "{cursor}: {error}");
        }
        // A cursor of version 1 without `newer` is an empty guard.
        cache.fetch(Some(FIRST), Some(&json!({"v": 1}))).unwrap();
    }

    #[test]
    fn a_table_that_goes_during_a_read_is_read_again_and_nothing_is_missing() {
        let (_dir, leveldb) = copy();
        let table = leveldb.join("000007.ldb");
        let aside = leveldb.join("aside");
        let mut pinnings = 0;
        let cache = Cache::read_pinning(&leveldb, Decoding::All, &mut || {
            pinnings += 1;
            match pinnings {
                1 => fs::rename(&table, &aside).unwrap(),
                2 => fs::rename(&aside, &table).unwrap(),
                _ => {}
            }
        })
        .unwrap();
        let stats = cache.stats().to_string();
        assert!(
            stats.contains("\nreads: 2\n") && stats.contains("\nmissing files: 0\n"),
            "{stats}"
        );
        let undisturbed = Cache::read(&golden()).unwrap();
        for account in [FIRST, SECOND] {
            assert_eq!(
                cache.fetch(Some(account), None).unwrap(),
                undisturbed.fetch(Some(account), None).unwrap()
            );
        }
    }

    #[test]
    fn a_record_that_does_not_decode_fails_its_account_and_no_other() {
        let blobs = golden().with_extension("blob");
        let whole = Cache::snapshot(&golden(), &blobs, Decoding::All, &mut || {}).unwrap();
        // A value of IndexedDB version 0 in Blink's envelope of version 20, which has no trailer.
        let enveloped = |v8: &[u8]| [&[0, 0xFF, 20][..], v8].concat();
        for (value, kind) in [
            // A string where a reply chain is an object.
            (
                enveloped(&[0xFF, 15, b'"', 2, b'h', b'i']),
                "records of another shape",
            ),
            // A host object, which the V8 reader refuses.
            (enveloped(&[0xFF, 15, b'\\']), "undecodable values"),
            (vec![0, 0], "undecodable values"),
        ] {
            // The record of `noteB`: the one chain of the second account.
            let note = "Note in the second tenant".as_bytes();
            let entries: Vec<(&[u8], &[u8])> = whole
                .live(&[])
                .map(|entry| {
                    let of_note = entry.value.windows(note.len()).any(|bytes| bytes == note);
                    (entry.key, if of_note { &value[..] } else { entry.value })
                })
                .collect();
            let snapshot = holding("idb_cmp1", &entries);
            let cache = Cache::decode(&snapshot, &blobs, 1, Decoding::All).unwrap();

            let error = cache.fetch(Some(SECOND), None).unwrap_err();
            assert!(error.contains(&format!("{kind}: 1")), "{error}");
            assert_eq!(
                cache.fetch(Some(FIRST), None).unwrap().len(),
                18 + 1 + 1 + 1
            );
            let stats = cache.stats().to_string();
            assert!(stats.contains(&format!("\n{kind}: 1\n")), "{stats}");
            let touched: Vec<&str> = stats
                .lines()
                .filter(|line| line.starts_with("damage touching it"))
                .collect();
            assert_eq!(touched, ["damage touching it: 0", "damage touching it: 1"]);
        }
    }

    #[test]
    fn a_value_nobody_reads_counts_by_its_tag_in_its_account_and_fails_nothing() {
        let blobs = golden().with_extension("blob");
        let whole = Cache::snapshot(&golden(), &blobs, Decoding::All, &mut || {}).unwrap();
        // In place of the record of `noteB`, the one chain of the second account: a chain without
        // messages and with an Error in a field nobody reads, in Blink's envelope of version 20.
        let chain = b"\x00\xFF\x14\xFF\x0Fo\"\x0EconversationId\"\x0848:notes\"\x0CreplyChainId\"\x011\"\x07failurerm\"\x01x.{\x03";
        let note = "Note in the second tenant".as_bytes();
        let entries: Vec<(&[u8], &[u8])> = whole
            .live(&[])
            .map(|entry| {
                let of_note = entry.value.windows(note.len()).any(|bytes| bytes == note);
                (entry.key, if of_note { &chain[..] } else { entry.value })
            })
            .collect();
        let snapshot = holding("idb_cmp1", &entries);
        let cache = Cache::decode(&snapshot, &blobs, 1, Decoding::All).unwrap();

        cache.fetch(Some(SECOND), None).unwrap();
        let stats = cache.stats().to_string();
        let unread = |number: usize| -> Vec<String> {
            section(&stats, number)
                .into_iter()
                .filter(|line| line.starts_with("values left unread"))
                .map(str::to_owned)
                .collect()
        };
        let counts = |errors: u64| {
            [
                format!("values left unread with the V8 tag r (Error): {errors}"),
                "values left unread with the V8 tag ~ (resizable array buffer): 0".to_owned(),
                "values left unread with the Blink tag i (Blob): 0".to_owned(),
                "values left unread with the Blink tag e (File): 0".to_owned(),
            ]
        };
        assert_eq!(unread(1), counts(0), "{stats}");
        assert_eq!(unread(2), counts(1), "{stats}");
    }

    /// The count of present records of each object store, by database name and store name.
    fn records(snapshot: &leveldb::Snapshot) -> BTreeMap<(String, String), usize> {
        let idb = idb::Idb::open(snapshot, &golden().with_extension("blob")).unwrap();
        idb.databases()
            .iter()
            .flat_map(|database| {
                let idb = &idb;
                database.stores.iter().map(move |store| {
                    let count = idb.records(store.id).count();
                    ((database.name.clone(), store.name.clone()), count)
                })
            })
            .collect()
    }

    #[test]
    fn a_read_holds_the_records_of_the_stores_it_decodes_and_no_other() {
        let everything = leveldb::tests::read(&golden(), |_| true, &mut || {}).unwrap();
        let all = records(&everything);
        let filler = ("filler:synthetic".to_owned(), "filler".to_owned());
        assert_eq!(all[&filler], 3000);
        let blobs = golden().with_extension("blob");
        for (decoding, decoded) in [
            (Decoding::All, &[FIRST, SECOND][..]),
            (Decoding::For(Some(SECOND)), &[SECOND]),
        ] {
            let snapshot = Cache::snapshot(&golden(), &blobs, decoding, &mut || {}).unwrap();
            let held = records(&snapshot);
            assert_eq!(
                held.keys().collect::<Vec<_>>(),
                all.keys().collect::<Vec<_>>()
            );
            for ((database, store), count) in &all {
                let used = decoded.iter().any(|account| database.contains(account));
                assert_eq!(
                    held[&(database.clone(), store.clone())],
                    if used { *count } else { 0 },
                    "{database} {store}, decoding {decoded:?}"
                );
            }
        }
    }

    /// The lines of `stats` that follow `account N:`, up to the next account.
    fn section(stats: &str, number: usize) -> Vec<&str> {
        stats
            .lines()
            .skip_while(|line| *line != format!("account {number}:"))
            .skip(1)
            .take_while(|line| !line.starts_with("account "))
            .collect()
    }

    #[test]
    fn a_read_for_one_account_decodes_no_record_of_another() {
        let whole = Cache::read(&golden()).unwrap();
        let whole_stats = whole.stats().to_string();
        let held = |lines: &[&str], what: &str| {
            lines
                .iter()
                .find_map(|line| line.strip_prefix(&format!("{what}: ")))
                .map(|count| count.to_owned())
        };
        for named in [SECOND.to_owned(), SECOND.to_uppercase()] {
            let cache = Cache::read_for(&golden(), Some(&named)).unwrap();
            let stats = cache.stats().to_string();
            // The first account is known by its key and its databases, and holds nothing.
            let first = section(&stats, 1);
            assert_eq!(held(&first, "databases").as_deref(), Some("5"), "{stats}");
            assert_eq!(held(&first, "messages").as_deref(), Some("0"), "{stats}");
            assert!(
                !first.iter().any(|line| line.starts_with("conversations ")),
                "{stats}"
            );
            assert_eq!(section(&stats, 2), section(&whole_stats, 2));
            assert_eq!(
                cache.fetch(Some(&named), None).unwrap(),
                whole.fetch(Some(SECOND), None).unwrap()
            );
        }
        // Without a key, a cache of two accounts decodes neither, and the fetch names both.
        let cache = Cache::read_for(&golden(), None).unwrap();
        let stats = cache.stats().to_string();
        for number in [1, 2] {
            assert_eq!(
                held(&section(&stats, number), "messages").as_deref(),
                Some("0"),
                "{stats}"
            );
        }
        let error = cache.fetch(None, None).unwrap_err();
        assert!(error.contains(FIRST) && error.contains(SECOND), "{error}");
    }

    /// Times as instants: the same time has more than one text.
    fn instants(mut records: Value) -> Value {
        for record in records.as_array_mut().unwrap() {
            if let Some(ts) = record.get_mut("ts") {
                let at: jiff::Timestamp = ts.as_str().unwrap().parse().unwrap();
                *ts = json!(at.as_millisecond());
            }
        }
        records
    }

    #[test]
    fn a_reply_chain_decodes_from_v8_in_the_forms_teams_writes_a_field() {
        for name in [
            "reply chain in other forms",
            "reply chain of sparse arrays",
            "reply chain with holes in its files",
        ] {
            let vector = v8::tests::vector(name);
            let chain: ReplyChain =
                v8::from_slice(&vector.payload()).unwrap_or_else(|error| panic!("{name}: {error}"));
            let mut account = Account::default();
            account.offer_chain(1, chain);
            let records =
                serde_json::to_value(account.fetch(&teams::Guard::default()).records).unwrap();
            assert_eq!(instants(records), instants(vector.expect), "{name}");
        }
    }
}

#[cfg(test)]
mod mutations {
    use std::fs;
    use std::panic;
    use std::path::Path;

    use serde_json::Value;

    use super::*;
    use crate::fixture::{copy, golden};

    /// The message of the panic of `run`, when it panics.
    pub(crate) fn panic_of(run: impl FnOnce()) -> Option<String> {
        let cause = panic::catch_unwind(panic::AssertUnwindSafe(run)).err()?;
        Some(
            cause
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| cause.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default(),
        )
    }

    /// The offsets of `len` bytes that a test breaks: all of them, or of more than `2 * n`, the
    /// first `n` and the last `n`, where a structure has its headers and its end.
    pub(crate) fn ends(len: usize, n: usize) -> Vec<usize> {
        if len <= 2 * n {
            (0..len).collect()
        } else {
            (0..n).chain(len - n..len).collect()
        }
    }

    /// Each way of breaking `bytes` at each of `offsets`, with what was done: the byte inverted, a
    /// byte put before it, the byte removed. The byte put in changes with the offset, so that 256
    /// offsets in a row put in every value.
    pub(crate) fn mutants(
        bytes: &[u8],
        offsets: impl IntoIterator<Item = usize>,
    ) -> impl Iterator<Item = (String, Vec<u8>)> {
        offsets.into_iter().flat_map(move |at| {
            let mut inverted = bytes.to_vec();
            inverted[at] ^= 0xff;
            let put = (at as u8).wrapping_mul(151).wrapping_add(7);
            let mut inserted = bytes.to_vec();
            inserted.insert(at, put);
            let mut removed = bytes.to_vec();
            removed.remove(at);
            [
                (format!("inverted at {at}"), inverted),
                (format!("{put:#04x} put at {at}"), inserted),
                (format!("removed at {at}"), removed),
            ]
        })
    }

    /// The V8 payload of every record of a store of a family in the committed cache, with whether
    /// it is a reply chain and how a record of its store is offered.
    fn payloads() -> Vec<(bool, Offer, Vec<u8>)> {
        let blobs = golden().with_extension("blob");
        let snapshot = Cache::snapshot(&golden(), &blobs, Decoding::All, &mut || {}).unwrap();
        let idb = idb::Idb::open(&snapshot, &blobs).unwrap();
        let mut payloads = Vec::new();
        for family in families(&idb, Decoding::All) {
            let chain = family.db.manager == CHAINS.0;
            for store in &family.stores {
                for stored in idb.records(store.id) {
                    payloads.push((chain, family.offer, stored.payload.unwrap().into_owned()));
                }
            }
        }
        payloads
    }

    /// How many values `value` holds, itself included.
    fn values(value: &Value) -> u64 {
        1 + match value {
            Value::Array(items) => items.iter().map(values).sum(),
            Value::Object(fields) => fields.values().map(values).sum(),
            _ => 0,
        }
    }

    #[test]
    fn no_payload_broken_behind_its_envelope_makes_the_decoding_or_the_mapping_panic() {
        let payloads = payloads();
        assert_eq!(payloads.len(), 33);
        let mut tried = 0;
        let mut panics = Vec::new();
        for (record, (_, offer, payload)) in payloads.iter().enumerate() {
            // Every byte of a payload up to 2 KB, and the structure around a long text.
            let offsets = if payload.len() <= 2048 {
                ends(payload.len(), 1024)
            } else {
                ends(payload.len(), 64)
            };
            for (what, broken) in mutants(payload, offsets) {
                tried += 1;
                let panicked = panic_of(|| {
                    // The values a payload gives are bounded by its length, back references
                    // included.
                    if let Ok(value) = v8::from_slice::<Value>(&broken) {
                        let most = broken.len() as u64 + v8::EXTRA_VALUES;
                        assert!(values(&value) <= most, "{} values", values(&value));
                    }
                    let mut account = Account::default();
                    if offer(&mut account, 1, &broken).is_ok() {
                        for record in account.fetch(&teams::Guard::default()).records {
                            let line = serde_json::to_string(&record).unwrap();
                            assert!(line.len() < msgarc_protocol::MAX_LINE_BYTES);
                        }
                        let _ = account.stats().to_string();
                    }
                });
                if let Some(message) = panicked {
                    panics.push(format!("record {record}, {what}: {message}"));
                }
            }
        }
        assert!(tried > 45_000, "{tried} mutations");
        assert!(
            panics.is_empty(),
            "{} of {tried} panicked:\n{}",
            panics.len(),
            panics.join("\n")
        );
    }

    #[test]
    fn no_body_broken_at_a_character_makes_its_text_panic_or_grow_past_twice_its_length() {
        // The bodies of the committed cache up to 4 KB, and markup that it does not hold.
        let mut bodies: Vec<String> = payloads()
            .into_iter()
            .filter(|(chain, _, _)| *chain)
            .flat_map(|(_, _, payload)| {
                let chain: Value = v8::from_slice(&payload).unwrap();
                let messages = chain["messageMap"].as_object().unwrap().clone();
                messages
                    .into_values()
                    .filter_map(|message| Some(message["content"].as_str()?.to_owned()))
            })
            .filter(|body| body.len() <= 4096)
            .collect();
        bodies.push(
            "<pre>a\n  b</pre><codeblock><code>x  y</code></codeblock><table><tr><td>1</td>\
             <td>2</td></tr></table><!-- c --><script>s</script><style>t</style><ul><li>i</li>\
             </ul><h2>h</h2><emoji alt=\"e\"></emoji><img src=\"s\">&#x1F642;&#128578;&nbsp;&q;"
                .to_owned(),
        );
        assert_eq!(bodies.len(), 20);
        const MARKUP: [char; 12] = ['<', '>', '/', '&', ';', '#', '"', '\'', '=', '!', '-', 'x'];
        let mut tried = 0;
        let mut panics = Vec::new();
        for body in &bodies {
            let chars: Vec<(usize, char)> = body.char_indices().collect();
            for (at, c) in chars {
                let (before, after) = body.split_at(at);
                let mut broken = vec![format!("{before}{}", &after[c.len_utf8()..])];
                broken.extend(
                    MARKUP
                        .iter()
                        .map(|markup| format!("{before}{markup}{after}")),
                );
                for broken in broken {
                    tried += 1;
                    let panicked = panic_of(|| {
                        let (text, quoted) = html::text(&broken);
                        assert!(text.len() <= 2 * broken.len(), "{} bytes", text.len());
                        assert!(quoted.is_none_or(|quoted| quoted.len() <= broken.len()));
                    });
                    if let Some(message) = panicked {
                        panics.push(format!("{broken:?}: {message}"));
                    }
                }
            }
        }
        assert!(tried > 10_000, "{tried} mutations");
        assert!(
            panics.is_empty(),
            "{} of {tried} panicked:\n{}",
            panics.len(),
            panics.join("\n")
        );
    }

    /// Offsets of `file` worth breaking: every byte of a short file; of a table, its footer and
    /// the end of the index before it; of a log and a blob, the start, where the headers are. A run
    /// over every byte of the first 600 and the last 600 of each file found no panic.
    fn offsets(name: &str, len: usize) -> Vec<usize> {
        if len <= 512 {
            (0..len).collect()
        } else if name.ends_with(".ldb") {
            (len - 80..len).collect()
        } else {
            (0..40).collect()
        }
    }

    /// Reads, fetches both accounts and counts a cache; a panic anywhere is the failure.
    fn read_all(leveldb: &Path) -> Result<(), String> {
        let panicked = panic_of(|| {
            if let Ok(cache) = Cache::read(leveldb) {
                let _ = cache.stats().to_string();
                for account in [None, Some(super::tests::FIRST), Some(super::tests::SECOND)] {
                    let _ = cache.fetch(account, None);
                }
            }
        });
        panicked.map_or(Ok(()), Err)
    }

    #[test]
    fn no_byte_of_the_cache_turned_to_another_makes_the_read_panic() {
        let (_dir, leveldb) = copy();
        let blob = leveldb
            .parent()
            .unwrap()
            .join("file__0.indexeddb.blob/5/00/2");
        let mut files: Vec<_> = fs::read_dir(&leveldb)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.push(blob);
        files.sort();
        let mut panics = Vec::new();
        let mut tried = 0;
        for file in &files {
            let original = fs::read(file).unwrap();
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            for offset in offsets(&name, original.len()) {
                let mut broken = original.clone();
                broken[offset] ^= 0xff;
                fs::write(file, &broken).unwrap();
                tried += 1;
                if let Err(message) = read_all(&leveldb) {
                    panics.push(format!("{name} at {offset}: {message}"));
                }
            }
            fs::write(file, &original).unwrap();
        }
        assert!(tried > 300, "{tried} mutations");
        assert!(
            panics.is_empty(),
            "{} of {tried} panicked:\n{}",
            panics.len(),
            panics.join("\n")
        );
    }
}

//! A LevelDB folder read without a LevelDB engine (google/leveldb `doc/table_format.md`,
//! `doc/log_format.md`, `db/version_edit.cc`): the version that `CURRENT` and its MANIFEST describe,
//! the tables of that version and the write-ahead logs from its log number on, merged into the
//! newest entry of every key.
//!
//! The folder is only read, and `LOCK` is never opened. Every file of the version is opened before
//! any is read. A file the writer deletes after that stays readable through its handle, since std
//! opens files with delete sharing on Windows, so the read sees one version while Teams compacts. A
//! pinned version can be read more than once, each read keeping its own keys, and every read sees
//! the same files. A file the version names that is gone before it was opened means the writer
//! moved on: it is damage of the section `Missing`, and the caller reads again. Files the version
//! does not name are never read: a table a compaction is still writing has no footer yet, and one
//! it made obsolete can hold entries whose deletion the compaction dropped.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::ops::Bound;
use std::path::{Path, PathBuf};

use crate::{snappy, varint};

/// Opens the version of the folder `dir`: the tables its MANIFEST names and the logs from its log
/// number on. `pinning` runs once the MANIFEST is read and before any table or log is opened: the
/// span in which the writer can move on. A test removes a file of the version there.
///
/// Fails when `CURRENT` or the MANIFEST it names does not read or parse, other than an unfinished
/// last edit, and on an I/O error other than a missing file. A file of the version that is missing
/// is damage (`Section::Missing`) of every read.
pub(crate) fn pin(dir: &Path, pinning: &mut dyn FnMut()) -> Result<Pinned, String> {
    let mut manifest = None;
    // The MANIFEST can go between the two reads when the writer replaces it: CURRENT then names
    // the next one.
    for _ in 0..2 {
        let current = fs::read_to_string(dir.join("CURRENT"))
            .map_err(|error| failed(dir, "CURRENT", error))?;
        let name = current
            .strip_suffix('\n')
            .filter(|name| name.starts_with("MANIFEST-") && !name.contains(['/', '\\']))
            .ok_or_else(|| format!("{}: CURRENT does not name a MANIFEST", dir.display()))?;
        match fs::read(dir.join(name)) {
            Ok(bytes) => {
                manifest = Some(bytes);
                break;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(failed(dir, name, error)),
        }
    }
    let manifest = manifest
        .ok_or_else(|| format!("{}: the MANIFEST that CURRENT names is gone", dir.display()))?;
    let version = version(&manifest).map_err(|reason| format!("{}: {reason}", dir.display()))?;
    pinning();

    let mut logs = BTreeSet::new();
    for entry in fs::read_dir(dir).map_err(|error| failed(dir, "", error))? {
        let name = entry.map_err(|error| failed(dir, "", error))?.file_name();
        let number = name
            .to_str()
            .and_then(|name| name.strip_suffix(".log")?.parse::<u64>().ok());
        if let Some(number) = number
            && (number >= version.log_number || (number != 0 && number == version.prev_log_number))
        {
            logs.insert(number);
        }
    }
    if version.log_number != 0 {
        logs.insert(version.log_number);
    }
    open_version(dir, version, logs)
}

/// The error of an I/O operation on the file `name` of `dir`.
fn failed(dir: &Path, name: &str, error: std::io::Error) -> String {
    format!("{}: {error}", dir.join(name).display())
}

/// The files of a version that were there, open, and those that were gone.
pub(crate) struct Pinned {
    dir: PathBuf,
    comparator: String,
    /// File name, MANIFEST description, handle.
    tables: Vec<(String, Table, File)>,
    logs: Vec<(String, File)>,
    missing: Vec<Damage>,
}

impl Pinned {
    /// Reads every pinned file from its start, keeping the entries of the keys for which `keep`
    /// holds; the values of other keys are not copied. Fails on an I/O error.
    pub(crate) fn read(&self, keep: &dyn Fn(&[u8]) -> bool) -> Result<Snapshot, String> {
        let mut snapshot = Snapshot {
            comparator: self.comparator.clone(),
            newest: BTreeMap::new(),
            damage: self.missing.clone(),
            files: Files::default(),
        };
        let whole = |name: &str, mut file: &File| {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(0))
                .and_then(|_| file.read_to_end(&mut bytes))
                .map_err(|error| failed(&self.dir, name, error))?;
            Ok::<Vec<u8>, String>(bytes)
        };
        for (name, table, file) in &self.tables {
            let bytes = whole(name, file)?;
            snapshot.files.tables += 1;
            snapshot.files.bytes += bytes.len() as u64;
            read_table(
                name,
                table,
                &bytes,
                keep,
                &mut snapshot.newest,
                &mut snapshot.damage,
            );
        }
        for (name, file) in &self.logs {
            let bytes = whole(name, file)?;
            snapshot.files.logs += 1;
            snapshot.files.bytes += bytes.len() as u64;
            read_log(
                name,
                &bytes,
                keep,
                &mut snapshot.newest,
                &mut snapshot.damage,
                &mut snapshot.files,
            );
        }
        Ok(snapshot)
    }
}

/// The newest entry of every kept key of one version, and what the read could not see.
pub(crate) struct Snapshot {
    comparator: String,
    newest: BTreeMap<Box<[u8]>, Newest>,
    damage: Vec<Damage>,
    files: Files,
}

impl Snapshot {
    /// The comparator name the MANIFEST records.
    pub(crate) fn comparator(&self) -> &str {
        &self.comparator
    }

    /// The present keys that start with `prefix`, in byte order, each with its newest value. A key
    /// whose newest entry is a deletion is absent.
    pub(crate) fn live<'a>(&'a self, prefix: &[u8]) -> impl Iterator<Item = Entry<'a>> + use<'a> {
        let prefix = prefix.to_vec();
        self.newest
            .range::<[u8], _>((Bound::Included(&prefix[..]), Bound::Unbounded))
            .take_while(move |(key, _)| key.starts_with(&prefix))
            .filter_map(|(key, newest)| {
                Some(Entry {
                    key,
                    sequence: newest.sequence,
                    value: newest.value.as_deref()?,
                })
            })
    }

    /// The newest value of `key`; None when the key is absent.
    pub(crate) fn get(&self, key: &[u8]) -> Option<Entry<'_>> {
        let (key, newest) = self.newest.get_key_value(key)?;
        Some(Entry {
            key,
            sequence: newest.sequence,
            value: newest.value.as_deref()?,
        })
    }

    pub(crate) fn damage(&self) -> &[Damage] {
        &self.damage
    }

    pub(crate) fn files(&self) -> Files {
        self.files
    }
}

/// The entry with the highest sequence among all entries of one user key in the pinned files.
struct Newest {
    sequence: u64,
    /// None: that entry is a deletion, and the key is absent.
    value: Option<Box<[u8]>>,
}

pub(crate) struct Entry<'a> {
    pub(crate) key: &'a [u8],
    pub(crate) sequence: u64,
    pub(crate) value: &'a [u8],
}

/// The first and the last of the user keys a section of a file can hold.
pub(crate) type Keys = (Box<[u8]>, Box<[u8]>);

/// A section of a file that the read could not see.
#[derive(Clone, Debug)]
pub(crate) struct Damage {
    pub(crate) section: Section,
    /// The file, and the offset when the section is a part of it, such as `000012.ldb at 40960`.
    pub(crate) place: String,
    /// The first and the last user key the section can hold, in the comparator's order: from the
    /// MANIFEST for a table, missing or not, from the index for a block. None for a log, whose keys
    /// are unknown.
    pub(crate) keys: Option<Keys>,
    pub(crate) reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Section {
    /// A footer or index that does not read, or a size that is not the MANIFEST's.
    Table,
    /// A data block with a bad checksum, an unknown compression, or entries that do not parse.
    Block,
    /// A log record that does not read although the file holds all of its bytes.
    Log,
    /// A table or log the version names that was gone.
    Missing,
}

/// What the read went through, for `--stats`.
#[derive(Clone, Copy, Default)]
pub(crate) struct Files {
    pub(crate) tables: u64,
    pub(crate) logs: u64,
    pub(crate) bytes: u64,
    /// Records that the end of a log cuts short: the writer had not finished them. They were never
    /// committed, so they are neither read nor damage.
    pub(crate) unfinished: u64,
}

/// The files of the version the MANIFEST describes after its last whole edit.
struct Version {
    comparator: String,
    log_number: u64,
    prev_log_number: u64,
    tables: BTreeMap<u64, Table>,
}

/// A live table, as its `NewFile` edit describes it.
struct Table {
    size: u64,
    /// User keys: the internal keys of the edit without their 8-byte trailer.
    smallest: Box<[u8]>,
    largest: Box<[u8]>,
}

/// Replays the edits of a MANIFEST, a file in log format. Tags: 1 comparator (length-prefixed),
/// 2 log number, 3 next file number, 4 last sequence, 5 compact pointer (level, key), 6 deleted file
/// (level, number), 7 new file (level, number, size, smallest, largest), 9 previous log number. An
/// unknown tag or an edit that does not read fails: the version is unknown. An edit that the end of
/// the file cuts short was not committed and is left out.
fn version(manifest: &[u8]) -> Result<Version, String> {
    let mut version = Version {
        comparator: String::new(),
        log_number: 0,
        prev_log_number: 0,
        tables: BTreeMap::new(),
    };
    let edits = LogReader {
        bytes: manifest,
        pos: 0,
        skipping: false,
    };
    for edit in edits {
        let edit = match edit {
            Logical::Record(edit) => edit,
            Logical::Damaged { offset, reason } => {
                return Err(format!("MANIFEST at {offset}: {reason}"));
            }
            Logical::Unfinished => break,
        };
        let mut edit = Fields(&edit);
        while !edit.0.is_empty() {
            match edit.number()? {
                1 => {
                    version.comparator = String::from_utf8(edit.bytes()?.to_vec())
                        .map_err(|_| "MANIFEST: a comparator name that is not UTF-8")?;
                }
                2 => version.log_number = edit.number()?,
                3 | 4 => {
                    edit.number()?;
                }
                5 => {
                    edit.number()?;
                    edit.bytes()?;
                }
                6 => {
                    edit.number()?;
                    version.tables.remove(&edit.number()?);
                }
                7 => {
                    edit.number()?;
                    let number = edit.number()?;
                    let size = edit.number()?;
                    let mut user_key = || {
                        let (key, _) = split(edit.bytes()?)
                            .ok_or("MANIFEST: a table key shorter than its trailer")?;
                        Ok::<Box<[u8]>, String>(key.into())
                    };
                    let table = Table {
                        size,
                        smallest: user_key()?,
                        largest: user_key()?,
                    };
                    version.tables.insert(number, table);
                }
                9 => version.prev_log_number = edit.number()?,
                tag => return Err(format!("MANIFEST: an edit with the unknown tag {tag}")),
            }
        }
    }
    Ok(version)
}

/// Opens every table of `version`, as `NNNNNN.ldb` or else the older `NNNNNN.sst`, and the logs
/// `logs`, all before any is read. A file not found goes to `missing`; any other error fails.
fn open_version(dir: &Path, version: Version, logs: BTreeSet<u64>) -> Result<Pinned, String> {
    let mut pinned = Pinned {
        dir: dir.to_owned(),
        comparator: version.comparator,
        tables: Vec::new(),
        logs: Vec::new(),
        missing: Vec::new(),
    };
    let gone = |place: String, keys| Damage {
        section: Section::Missing,
        place,
        keys,
        reason: "the MANIFEST names the file, and it is gone".to_owned(),
    };
    for (number, table) in version.tables {
        let mut opened = None;
        for extension in ["ldb", "sst"] {
            let name = format!("{number:06}.{extension}");
            if let Some(file) = open(dir, &name)? {
                opened = Some((name, file));
                break;
            }
        }
        match opened {
            Some((name, file)) => pinned.tables.push((name, table, file)),
            None => pinned.missing.push(gone(
                format!("{number:06}.ldb"),
                Some((table.smallest, table.largest)),
            )),
        }
    }
    for number in logs {
        let name = format!("{number:06}.log");
        match open(dir, &name)? {
            Some(file) => pinned.logs.push((name, file)),
            None => pinned.missing.push(gone(name, None)),
        }
    }
    Ok(pinned)
}

/// The file `name` of `dir`, open for reading; None when it is not there.
fn open(dir: &Path, name: &str) -> Result<Option<File>, String> {
    match File::open(dir.join(name)) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

/// Offers one entry to the merge: it replaces the key's entry when its sequence is higher.
fn offer(
    newest: &mut BTreeMap<Box<[u8]>, Newest>,
    key: &[u8],
    sequence: u64,
    value: Option<&[u8]>,
) {
    let entry = Newest {
        sequence,
        value: value.map(Into::into),
    };
    match newest.get_mut(key) {
        Some(held) if held.sequence >= sequence => {}
        Some(held) => *held = entry,
        None => {
            newest.insert(key.into(), entry);
        }
    }
}

/// Reads one table into `newest`: the footer (the last 48 bytes: metaindex and index handles as
/// varint64 offset and size, padding, magic `0xdb4775248b80fb57` LE), the index block, then every
/// data block it lists. The metaindex and filters are not read.
///
/// A size other than the MANIFEST's, or a footer or index that does not read, makes the whole table
/// damage with the MANIFEST's key range. A data block that does not read is damage with the range
/// its index entries bound: from the previous entry's key (the table's smallest for the first) to
/// its own; IndexedDB's comparator shortens no separator, so both are real keys.
fn read_table(
    name: &str,
    table: &Table,
    bytes: &[u8],
    keep: &dyn Fn(&[u8]) -> bool,
    newest: &mut BTreeMap<Box<[u8]>, Newest>,
    damage: &mut Vec<Damage>,
) {
    let index = || -> Result<Vec<_>, String> {
        if bytes.len() as u64 != table.size {
            return Err(format!(
                "{} bytes where the MANIFEST says {}",
                bytes.len(),
                table.size
            ));
        }
        let footer = &bytes[bytes.len().checked_sub(48).ok_or("no footer")?..];
        if footer[40..] != 0xdb47_7524_8b80_fb57_u64.to_le_bytes() {
            return Err("a footer without the magic number".to_owned());
        }
        let mut handles = Fields(footer);
        Handle::parse(&mut handles)?;
        let index = block(bytes, &Handle::parse(&mut handles)?)?;
        BlockEntries::new(&index)?
            .map(|entry| {
                let (key, handle) = entry?;
                let (last, _) = split(&key).ok_or("an index key shorter than its trailer")?;
                Ok((Box::<[u8]>::from(last), Handle::parse(&mut Fields(handle))?))
            })
            .collect()
    };
    let blocks = match index() {
        Ok(blocks) => blocks,
        Err(reason) => {
            damage.push(Damage {
                section: Section::Table,
                place: name.to_owned(),
                keys: Some((table.smallest.clone(), table.largest.clone())),
                reason,
            });
            return;
        }
    };
    let mut first = &table.smallest;
    for (last, handle) in &blocks {
        let mut entries = || -> Result<(), String> {
            let block = block(bytes, handle)?;
            for entry in BlockEntries::new(&block)? {
                let (key, value) = entry?;
                let (key, trailer) = split(&key).ok_or("an entry key shorter than its trailer")?;
                let value = match trailer & 0xff {
                    0 => None,
                    1 => Some(value),
                    kind => return Err(format!("an entry of the unknown type {kind}")),
                };
                if keep(key) {
                    offer(newest, key, trailer >> 8, value);
                }
            }
            Ok(())
        };
        if let Err(reason) = entries() {
            damage.push(Damage {
                section: Section::Block,
                place: format!("{name} at {}", handle.offset),
                keys: Some((first.clone(), last.clone())),
                reason,
            });
        }
        first = last;
    }
}

/// An internal key as its user key and its trailer, `sequence << 8 | type` in 8 bytes LE.
fn split(internal: &[u8]) -> Option<(&[u8], u64)> {
    let (key, trailer) = internal.split_at_checked(internal.len().checked_sub(8)?)?;
    Some((key, u64::from_le_bytes(trailer.try_into().unwrap())))
}

/// A block's location in its table.
struct Handle {
    offset: u64,
    size: u64,
}

impl Handle {
    /// An offset and a size, each a varint64.
    fn parse(fields: &mut Fields) -> Result<Handle, String> {
        Ok(Handle {
            offset: fields.number()?,
            size: fields.number()?,
        })
    }
}

/// The contents of the block at `handle`, after the 5-byte trailer is checked: a compression type
/// (0 none, 1 Snappy; any other is not read) and the masked CRC32C over the contents and the type.
fn block<'a>(table: &'a [u8], handle: &Handle) -> Result<Cow<'a, [u8]>, String> {
    let end = handle.offset.checked_add(handle.size);
    let framed = usize::try_from(handle.offset)
        .ok()
        .zip(end.and_then(|end| usize::try_from(end).ok()))
        .and_then(|(offset, end)| table.get(offset..end.checked_add(5)?))
        .ok_or("a block past the end of the table")?;
    let (checked, crc) = framed.split_at(framed.len() - 4);
    if masked_crc(checked) != u32::from_le_bytes(crc.try_into().unwrap()) {
        return Err("a block checksum that does not match".to_owned());
    }
    let (contents, compression) = checked.split_at(checked.len() - 1);
    match compression[0] {
        0 => Ok(Cow::Borrowed(contents)),
        1 => snappy(contents)
            .map(Cow::Owned)
            .map_err(|error| format!("a Snappy block that does not decompress: {error}")),
        other => Err(format!("a block with the unknown compression type {other}")),
    }
}

/// The entries of a block: per entry the shared and non-shared key lengths and the value length
/// (varint32), the non-shared key bytes, the value. The restart array (u32 LE each) and its count
/// (u32 LE) end the block. Keys are internal keys: the user key, then 8 bytes LE of
/// `sequence << 8 | type` (1 a value, 0 a deletion).
struct BlockEntries<'a> {
    block: &'a [u8],
    pos: usize,
    /// Where the restart array starts: the entries end here.
    end: usize,
    key: Vec<u8>,
}

impl<'a> BlockEntries<'a> {
    fn new(block: &'a [u8]) -> Result<BlockEntries<'a>, String> {
        let end = block
            .last_chunk::<4>()
            .and_then(|restarts| {
                let array = usize::try_from(u32::from_le_bytes(*restarts))
                    .ok()?
                    .checked_mul(4)?;
                (block.len() - 4).checked_sub(array)
            })
            .ok_or("a block shorter than its restart array")?;
        Ok(BlockEntries {
            block,
            pos: 0,
            end,
            key: Vec::new(),
        })
    }
}

impl<'a> Iterator for BlockEntries<'a> {
    /// The internal key, rebuilt from the previous one, and the value. Ends after an error.
    type Item = Result<(Vec<u8>, &'a [u8]), String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.end {
            return None;
        }
        let mut fields = Fields(&self.block[self.pos..self.end]);
        let mut entry = || -> Result<(Vec<u8>, &'a [u8]), String> {
            let shared = fields.number()?;
            let fresh = fields.number()?;
            let value = fields.number()?;
            let shared = usize::try_from(shared)
                .ok()
                .filter(|shared| *shared <= self.key.len())
                .ok_or("an entry that shares more than the key before it")?;
            self.key.truncate(shared);
            self.key.extend_from_slice(fields.take(fresh)?);
            Ok((self.key.clone(), fields.take(value)?))
        };
        let entry = entry();
        self.pos = match entry {
            Ok(_) => self.end - fields.0.len(),
            Err(_) => self.end,
        };
        Some(entry)
    }
}

/// Reads one write-ahead log into `newest`. A record the end of the file cuts short is counted in
/// `files.unfinished`. A record that does not read otherwise is damage without keys; the read goes
/// on at the next block.
fn read_log(
    name: &str,
    bytes: &[u8],
    keep: &dyn Fn(&[u8]) -> bool,
    newest: &mut BTreeMap<Box<[u8]>, Newest>,
    damage: &mut Vec<Damage>,
    files: &mut Files,
) {
    let mut records = LogReader {
        bytes,
        pos: 0,
        skipping: false,
    };
    loop {
        let at = records.pos;
        let (offset, reason) = match records.next() {
            None => break,
            Some(Logical::Unfinished) => {
                files.unfinished += 1;
                continue;
            }
            Some(Logical::Damaged { offset, reason }) => (offset, reason),
            Some(Logical::Record(record)) => match batch(&record, keep, newest) {
                Ok(()) => continue,
                Err(reason) => (at, reason),
            },
        };
        damage.push(Damage {
            section: Section::Log,
            place: format!("{name} at {offset}"),
            keys: None,
            reason,
        });
    }
}

/// The highest sequence of LevelDB: an internal key holds it in 56 bits.
const MAX_SEQUENCE: u64 = (1 << 56) - 1;

/// Offers the entries of one write batch: sequence (8 LE), count (4 LE), then per entry a tag
/// (1 put, 0 delete), the key and, for a put, the value, each a varint32 length and the bytes. Entry
/// `i` has sequence `sequence + i`. A batch that does not parse, holds another number of entries
/// than its count, or gives an entry a sequence past `MAX_SEQUENCE`, fails: its record is log
/// damage.
fn batch(
    record: &[u8],
    keep: &dyn Fn(&[u8]) -> bool,
    newest: &mut BTreeMap<Box<[u8]>, Newest>,
) -> Result<(), String> {
    let mut entries = Fields(record);
    let sequence = u64::from_le_bytes(entries.take(8)?.try_into().unwrap());
    let count = u32::from_le_bytes(entries.take(4)?.try_into().unwrap());
    let last = sequence.checked_add(u64::from(count).saturating_sub(1));
    if last.is_none_or(|last| last > MAX_SEQUENCE) {
        return Err("a batch with sequences past the highest of LevelDB".to_owned());
    }
    for i in 0..u64::from(count) {
        let tag = entries.take(1)?[0];
        let key = entries.bytes()?;
        let value = match tag {
            0 => None,
            1 => Some(entries.bytes()?),
            tag => return Err(format!("a batch entry with the unknown tag {tag}")),
        };
        if keep(key) {
            offer(newest, key, sequence + i, value);
        }
    }
    if !entries.0.is_empty() {
        return Err("a batch with more entries than its count".to_owned());
    }
    Ok(())
}

/// The fields of an edit, a batch, a block entry or a handle, read from the front.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    /// A varint.
    fn number(&mut self) -> Result<u64, String> {
        let (number, length) = varint(self.0).ok_or("a number that does not end")?;
        self.0 = &self.0[length..];
        Ok(number)
    }

    fn take(&mut self, length: u64) -> Result<&'a [u8], String> {
        let (taken, rest) = usize::try_from(length)
            .ok()
            .and_then(|length| self.0.split_at_checked(length))
            .ok_or("a length past the end")?;
        self.0 = rest;
        Ok(taken)
    }

    /// A varint length and that many bytes.
    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let length = self.number()?;
        self.take(length)
    }
}

const BLOCK: usize = 32768;
const HEADER: usize = 7;

/// The logical records of a file in log format, which the write-ahead logs and the MANIFEST share:
/// 32,768-byte blocks of physical records, each a masked CRC32C over type and data (4 bytes LE), the
/// data length (2 bytes LE), the type (FULL 1, FIRST 2, MIDDLE 3, LAST 4) and the data. A block's
/// last six bytes or fewer, too short for a header, are zeros.
struct LogReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// After a damaged record: MIDDLE and LAST fragments belong to it until a record begins.
    skipping: bool,
}

enum Logical<'a> {
    /// Borrowed for a FULL record; FIRST, MIDDLE… and LAST joined.
    Record(Cow<'a, [u8]>),
    /// A record that does not read although the file holds all of its bytes: a checksum that does
    /// not match, a length that runs past its block, fragments out of order. After one of the first
    /// two the rest of the block is not read, since the length may be what is wrong.
    Damaged { offset: usize, reason: String },
    /// A record the end of the file cuts short: a header or data that runs past it, or fragments
    /// without their LAST. A write in progress, or one a crash cut short. Ends the iteration.
    Unfinished,
}

impl<'a> Iterator for LogReader<'a> {
    type Item = Logical<'a>;

    fn next(&mut self) -> Option<Logical<'a>> {
        let bytes = self.bytes;
        let mut joined: Option<Vec<u8>> = None;
        loop {
            let in_block = BLOCK - self.pos % BLOCK;
            if in_block < HEADER {
                self.pos += in_block;
            }
            let at = self.pos;
            if at >= bytes.len() {
                return joined.map(|_| Logical::Unfinished);
            }
            if bytes.len() - at < HEADER {
                self.pos = bytes.len();
                return Some(Logical::Unfinished);
            }
            let kind = bytes[at + 6];
            let end = at + HEADER + usize::from(u16::from_le_bytes([bytes[at + 4], bytes[at + 5]]));
            let block_end = at - at % BLOCK + BLOCK;
            let damaged = |reader: &mut LogReader, next: usize, reason: String| {
                reader.pos = next;
                reader.skipping = true;
                Some(Logical::Damaged { offset: at, reason })
            };
            if end > block_end {
                let reason = "a record longer than the rest of its block";
                return damaged(self, block_end, reason.to_owned());
            }
            if end > bytes.len() {
                self.pos = bytes.len();
                return Some(Logical::Unfinished);
            }
            // A header of type 0 and length 0 is where a writer preallocated the file and wrote
            // nothing: LevelDB passes over the rest of the block without counting it. Inside a
            // record of fragments it is damage, as any other header that does not check.
            if kind == 0 && end == at + HEADER && joined.is_none() {
                self.pos = block_end;
                continue;
            }
            if masked_crc(&bytes[at + 6..end])
                != u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
            {
                let reason = "a record checksum that does not match";
                return damaged(self, block_end, reason.to_owned());
            }
            let data = &bytes[at + HEADER..end];
            match kind {
                1 | 2 if joined.is_some() => {
                    // This record is read by the next call.
                    self.pos = at;
                    return Some(Logical::Damaged {
                        offset: at,
                        reason: "a record that begins before the one before it ended".to_owned(),
                    });
                }
                1 => {
                    self.pos = end;
                    self.skipping = false;
                    return Some(Logical::Record(Cow::Borrowed(data)));
                }
                2 => {
                    self.skipping = false;
                    joined = Some(data.to_vec());
                }
                3 | 4 if self.skipping => {}
                3 | 4 => match &mut joined {
                    None => {
                        let reason = "a record fragment without its first";
                        return damaged(self, end, reason.to_owned());
                    }
                    Some(record) => {
                        record.extend_from_slice(data);
                        if kind == 4 {
                            self.pos = end;
                            return joined.map(|record| Logical::Record(Cow::Owned(record)));
                        }
                    }
                },
                kind => {
                    return damaged(self, end, format!("a record of the unknown type {kind}"));
                }
            }
            self.pos = end;
        }
    }
}

/// LevelDB's masked CRC32C: `((crc >> 15) | (crc << 17)) + 0xa282ead8`.
fn masked_crc(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
        .rotate_right(15)
        .wrapping_add(0xa282_ead8)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{mutations, v8};

    const TABLE_OF_PASS_2: &str = "000005.ldb";
    const TABLE_OF_PASS_3: &str = "000007.ldb";
    const LOG: &str = "000006.log";

    /// The LevelDB folder of the committed cache, which Edge wrote from `tests/golden/dataset.js`.
    pub(crate) fn golden() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/cache/file__0.indexeddb.leveldb")
    }

    /// A copy of the committed cache for a test to break: the LevelDB folder, with the blob folder
    /// beside it. The first value keeps the copy on disk.
    pub(crate) fn copy() -> (tempfile::TempDir, PathBuf) {
        fn copy_folder(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let to = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_folder(&entry.path(), &to);
                } else {
                    fs::copy(entry.path(), to).unwrap();
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        copy_folder(golden().parent().unwrap(), dir.path());
        let leveldb = dir.path().join("file__0.indexeddb.leveldb");
        (dir, leveldb)
    }

    /// A snapshot of a folder with `comparator` that holds `entries`, keys with their values.
    pub(crate) fn holding(comparator: &str, entries: &[(&[u8], &[u8])]) -> Snapshot {
        let mut newest = BTreeMap::new();
        for (sequence, (key, value)) in (1..).zip(entries) {
            offer(&mut newest, key, sequence, Some(value));
        }
        Snapshot {
            comparator: comparator.to_owned(),
            newest,
            damage: Vec::new(),
            files: Files::default(),
        }
    }

    /// Changes one byte of a file.
    pub(crate) fn flip(path: &Path, offset: usize) {
        let mut bytes = fs::read(path).unwrap();
        bytes[offset] ^= 0x40;
        fs::write(path, bytes).unwrap();
    }

    fn cut(path: &Path, length: usize) {
        let bytes = fs::read(path).unwrap();
        fs::write(path, &bytes[..length]).unwrap();
    }

    fn everything(_: &[u8]) -> bool {
        true
    }

    /// Pins the version of `dir` and reads it once.
    pub(crate) fn read(
        dir: &Path,
        keep: impl Fn(&[u8]) -> bool,
        pinning: &mut dyn FnMut(),
    ) -> Result<Snapshot, String> {
        pin(dir, pinning)?.read(&keep)
    }

    /// The physical records of a log as (start, end, type), from their headers alone.
    fn physical(log: &[u8]) -> Vec<(usize, usize, u8)> {
        let mut records = Vec::new();
        let mut pos = 0;
        while pos < log.len() {
            if BLOCK - pos % BLOCK < HEADER {
                pos += BLOCK - pos % BLOCK;
                continue;
            }
            let end = pos + HEADER + usize::from(u16::from_le_bytes([log[pos + 4], log[pos + 5]]));
            records.push((pos, end, log[pos + 6]));
            pos = end;
        }
        records
    }

    /// The record of the filler store with the id `id`: the store is the first of the eighth
    /// database the generator opened, and its key path is a number.
    fn filler(id: f64) -> Vec<u8> {
        [&[0, 8, 1, 1, 3][..], &id.to_le_bytes()].concat()
    }

    #[test]
    fn the_version_of_the_cache_is_two_tables_and_one_log() {
        let dir = golden();
        let snapshot = read(&dir, everything, &mut || {}).unwrap();
        let files = snapshot.files();
        let bytes: u64 = [TABLE_OF_PASS_2, LOG, TABLE_OF_PASS_3]
            .iter()
            .map(|name| fs::metadata(dir.join(name)).unwrap().len())
            .sum();
        assert_eq!((files.tables, files.logs, files.bytes), (2, 1, bytes));
        assert_eq!(files.unfinished, 0, "the log ends with a whole record");
        let log = fs::read(dir.join(LOG)).unwrap();
        assert_eq!(physical(&log).last().unwrap().1, log.len());
        assert!(snapshot.damage().is_empty(), "{:?}", snapshot.damage());
        assert_eq!(snapshot.comparator(), "idb_cmp1");
    }

    fn bytes_of(dir: &Path, name: &str) -> usize {
        fs::read(dir.join(name)).unwrap().len()
    }

    #[test]
    fn tables_and_the_log_are_one_state() {
        let snapshot = read(&golden(), everything, &mut || {}).unwrap();
        // Pass 2 of the dataset: 3,000 puts into the filler store, more than one table holds.
        assert_eq!(snapshot.live(&[0, 8, 1, 1]).count(), 3000);
        for id in [0.0, 1455.0, 1456.0, 2999.0] {
            let entry = snapshot.get(&filler(id)).unwrap();
            // The value ends with its text, 2,100 times `a`, and the end of its V8 object.
            assert!(
                entry
                    .value
                    .ends_with(&[&[b'a'; 2100][..], b"{\x02"].concat()),
                "filler {id}"
            );
            assert!(entry.sequence > 0);
        }
        assert!(snapshot.get(&filler(3000.0)).is_none());
    }

    #[test]
    fn only_kept_keys_are_held() {
        let snapshot = read(&golden(), |key| key.starts_with(&[0, 8, 1, 1]), &mut || {}).unwrap();
        assert_eq!(snapshot.live(&[]).count(), 3000);
    }

    #[test]
    fn a_flipped_byte_in_a_block_is_damage_with_the_keys_of_the_block() {
        let (_dir, leveldb) = copy();
        let table = leveldb.join(TABLE_OF_PASS_2);
        flip(&table, 10);
        flip(&table, bytes_of(&leveldb, TABLE_OF_PASS_2) / 2);
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        let [first, middle] = snapshot.damage() else {
            panic!("{:?}", snapshot.damage());
        };
        assert_eq!(first.section, Section::Block);
        assert_eq!(first.place, "000005.ldb at 0");
        // The MANIFEST's smallest key of the table: the schema version of the global metadata.
        assert_eq!(*first.keys.as_ref().unwrap().0, [0, 0, 0, 0, 0]);
        assert_eq!(middle.section, Section::Block);
        // The middle of the table lies in the 1,456 filler records it holds.
        let (from, to) = middle.keys.as_ref().unwrap();
        assert!(
            from.starts_with(&[0, 8, 1, 1]) && to.starts_with(&[0, 8, 1, 1]),
            "{middle:?}"
        );
        // The other table and the log are read all the same.
        assert!(snapshot.get(&filler(2999.0)).is_some());
    }

    #[test]
    fn a_table_cut_short_is_damage_with_the_keys_of_the_manifest() {
        let size = bytes_of(&golden(), TABLE_OF_PASS_2);
        for length in [size - 100, size / 2, 20] {
            let (_dir, leveldb) = copy();
            cut(&leveldb.join(TABLE_OF_PASS_2), length);
            let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
            let [damage] = snapshot.damage() else {
                panic!("{:?}", snapshot.damage());
            };
            assert_eq!(damage.section, Section::Table);
            assert_eq!(damage.place, "000005.ldb");
            let (from, to) = damage.keys.as_ref().unwrap();
            assert_eq!(**from, [0, 0, 0, 0, 0]);
            // The exists entry of filler record 1455.
            assert_eq!(
                **to,
                [&[0, 8, 1, 2, 3][..], &1455f64.to_le_bytes()].concat()
            );
            assert!(snapshot.get(&filler(0.0)).is_none());
            assert!(snapshot.get(&filler(2999.0)).is_some());
        }
    }

    #[test]
    fn a_footer_that_is_not_one_is_damage_of_the_table() {
        let (_dir, leveldb) = copy();
        flip(
            &leveldb.join(TABLE_OF_PASS_3),
            bytes_of(&leveldb, TABLE_OF_PASS_3) - 1,
        );
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        let [damage] = snapshot.damage() else {
            panic!("{:?}", snapshot.damage());
        };
        assert_eq!(
            (&damage.section, &*damage.place),
            (&Section::Table, "000007.ldb")
        );
    }

    /// The index block of a table and its data blocks, uncompressed.
    fn blocks(table: &[u8]) -> Vec<Vec<u8>> {
        let mut handles = Fields(&table[table.len() - 48..]);
        Handle::parse(&mut handles).unwrap();
        let index = block(table, &Handle::parse(&mut handles).unwrap()).unwrap();
        let mut blocks = vec![index.to_vec()];
        for entry in BlockEntries::new(&index).unwrap() {
            let (_, handle) = entry.unwrap();
            let handle = Handle::parse(&mut Fields(handle)).unwrap();
            blocks.push(block(table, &handle).unwrap().into_owned());
        }
        blocks
    }

    #[test]
    fn no_block_broken_behind_its_checksum_makes_its_entries_panic_or_run_past_it() {
        let mut broken_blocks = 0;
        let mut tried = 0;
        let mut panics = Vec::new();
        for name in [TABLE_OF_PASS_2, TABLE_OF_PASS_3] {
            let table = fs::read(golden().join(name)).unwrap();
            // The index and the blocks that hold more than the records of the filler store, whose
            // blocks are all alike.
            let blocks = blocks(&table).into_iter().enumerate().filter(|(i, block)| {
                *i == 0
                    || BlockEntries::new(block)
                        .unwrap()
                        .any(|entry| !entry.unwrap().0.starts_with(&[0, 8, 1, 1]))
            });
            for (i, block) in blocks {
                broken_blocks += 1;
                for (what, broken) in mutations::mutants(&block, mutations::ends(block.len(), 64)) {
                    tried += 1;
                    let panicked = mutations::panic_of(|| {
                        let Ok(entries) = BlockEntries::new(&broken) else {
                            return;
                        };
                        let mut count = 0;
                        for entry in entries {
                            let Ok((key, value)) = entry else { break };
                            count += 1;
                            assert!(key.len() + value.len() <= broken.len());
                        }
                        // Three lengths at least, one byte each, for every entry.
                        assert!(count <= broken.len() / 3, "{count} entries");
                    });
                    if let Some(message) = panicked {
                        panics.push(format!("{name} block {i}, {what}: {message}"));
                    }
                }
            }
        }
        assert!(broken_blocks > 10, "{broken_blocks} blocks");
        assert!(
            panics.is_empty(),
            "{} of {tried} panicked:\n{}",
            panics.len(),
            panics.join("\n")
        );
    }

    #[test]
    fn a_log_cut_inside_a_record_ends_with_an_unfinished_write() {
        let log = fs::read(golden().join(LOG)).unwrap();
        let records = physical(&log);
        let &(start, end, _) = records.last().unwrap();
        // A record of several fragments: the 40,000 characters of pass 3 do not fit one block.
        let &(_, first_end, _) = records.iter().find(|(_, _, kind)| *kind == 2).unwrap();
        for length in [
            end - 1,
            start + HEADER + 1,
            start + HEADER,
            start + 3,
            first_end,
            first_end + 9,
        ] {
            let (_dir, leveldb) = copy();
            cut(&leveldb.join(LOG), length);
            let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
            assert!(
                snapshot.damage().is_empty(),
                "cut at {length}: {:?}",
                snapshot.damage()
            );
            assert_eq!(snapshot.files().unfinished, 1, "cut at {length}");
        }
    }

    #[test]
    fn a_log_cut_between_records_is_whole() {
        let log = fs::read(golden().join(LOG)).unwrap();
        let &(start, _, kind) = physical(&log).last().unwrap();
        assert_eq!(kind, 1, "the last record is in one fragment");
        let (_dir, leveldb) = copy();
        cut(&leveldb.join(LOG), start);
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        assert!(snapshot.damage().is_empty());
        assert_eq!(snapshot.files().unfinished, 0);
    }

    #[test]
    fn a_flipped_byte_inside_the_last_whole_record_is_damage() {
        let log = fs::read(golden().join(LOG)).unwrap();
        let &(start, end, _) = physical(&log).last().unwrap();
        for offset in [start, start + HEADER, end - 1] {
            let (_dir, leveldb) = copy();
            flip(&leveldb.join(LOG), offset);
            let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
            let [damage] = snapshot.damage() else {
                panic!("flipped at {offset}: {:?}", snapshot.damage());
            };
            assert_eq!(damage.section, Section::Log);
            assert_eq!(damage.place, format!("000006.log at {start}"));
            assert!(damage.keys.is_none());
            assert_eq!(snapshot.files().unfinished, 0);
        }
    }

    #[test]
    fn a_flipped_byte_in_the_middle_of_the_log_is_damage_and_the_read_goes_on() {
        let whole = read(&golden(), everything, &mut || {}).unwrap();
        let last_write = whole.live(&[]).map(|entry| entry.sequence).max();
        let (_dir, leveldb) = copy();
        let log = fs::read(leveldb.join(LOG)).unwrap();
        // The put of filler record 2992 in its batch: the tag, the key length, the key. It lies in
        // the middle of the log, with the writes of passes 3 and 4 after it.
        let put = [&[1, 13][..], &filler(2992.0)].concat();
        let at = log
            .windows(put.len())
            .position(|window| window == put)
            .unwrap();
        assert!((log.len() / 3..log.len() * 2 / 3).contains(&at));
        flip(&leveldb.join(LOG), at + 100);
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        let [damage] = snapshot.damage() else {
            panic!("{:?}", snapshot.damage());
        };
        assert_eq!(damage.section, Section::Log);
        assert!(
            damage.place.starts_with("000006.log at "),
            "{}",
            damage.place
        );
        assert!(damage.keys.is_none());
        assert_eq!(snapshot.files().unfinished, 0);
        assert!(whole.get(&filler(2992.0)).is_some());
        assert!(snapshot.get(&filler(2992.0)).is_none());
        assert_eq!(
            snapshot.live(&[]).map(|entry| entry.sequence).max(),
            last_write
        );
    }

    /// Writes `patch` over the bytes of a file at `offset`.
    fn overwrite(path: &Path, offset: usize, patch: &[u8]) {
        let mut bytes = fs::read(path).unwrap();
        bytes[offset..offset + patch.len()].copy_from_slice(patch);
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn fragments_out_of_order_are_damage_and_the_records_after_them_are_read() {
        let whole = read(&golden(), everything, &mut || {}).unwrap();
        let last_write = whole.live(&[]).map(|entry| entry.sequence).max();
        let log = fs::read(golden().join(LOG)).unwrap();
        let records = physical(&log);
        // The first record of two fragments, FIRST (2) and LAST (4), and the FULL (1) after it.
        let at = records.iter().position(|(_, _, kind)| *kind == 2).unwrap();
        let [first, last, full] = records[at..at + 3] else {
            panic!();
        };
        assert_eq!((last.2, full.2), (4, 1));
        // The fragment that gets another type, the type, and where the reader notices.
        let cases = [
            // MIDDLE for LAST: the record never ends, and the next one begins inside it.
            (last, 3, full.0),
            // MIDDLE for FIRST: two fragments of a record that never began, one damage.
            (first, 3, first.0),
            // A type that is none of the four.
            (full, 9, full.0),
        ];
        for ((start, end, _), kind, noticed) in cases {
            let (_dir, leveldb) = copy();
            let typed = [&[kind][..], &log[start + HEADER..end]].concat();
            let header = [
                &masked_crc(&typed).to_le_bytes()[..],
                &log[start + 4..start + 6],
                &[kind],
            ]
            .concat();
            overwrite(&leveldb.join(LOG), start, &header);
            let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
            let [damage] = snapshot.damage() else {
                panic!("type {kind} at {start}: {:?}", snapshot.damage());
            };
            assert_eq!(damage.section, Section::Log);
            assert_eq!(damage.place, format!("000006.log at {noticed}"));
            assert_eq!(snapshot.files().unfinished, 0);
            assert_eq!(
                snapshot.live(&[]).map(|entry| entry.sequence).max(),
                last_write
            );
        }
    }

    #[test]
    fn no_batch_broken_behind_its_checksum_makes_the_read_panic_or_hold_more_than_its_bytes() {
        let log = fs::read(golden().join(LOG)).unwrap();
        let records = LogReader {
            bytes: &log,
            pos: 0,
            skipping: false,
        };
        let records: Vec<Vec<u8>> = records
            .map(|record| match record {
                Logical::Record(record) => record.into_owned(),
                _ => panic!("the committed log is whole"),
            })
            .collect();
        let mut tried = 0;
        let mut panics = Vec::new();
        for (i, record) in records.iter().enumerate() {
            for (what, broken) in mutations::mutants(record, mutations::ends(record.len(), 64)) {
                tried += 1;
                let panicked = mutations::panic_of(|| {
                    let mut newest = BTreeMap::new();
                    let _ = batch(&broken, &everything, &mut newest);
                    // The sequence and the count, then a tag and a key length at least per entry.
                    assert!(newest.len() <= broken.len().saturating_sub(12) / 2);
                });
                if let Some(message) = panicked {
                    panics.push(format!("record {i}, {what}: {message}"));
                }
            }
        }
        assert!(tried > 50_000, "{tried} mutations");
        assert!(
            panics.is_empty(),
            "{} of {tried} panicked:\n{}",
            panics.len(),
            panics.join("\n")
        );
    }

    #[test]
    fn no_header_rewritten_with_its_checksum_makes_the_read_of_a_log_panic() {
        let log = fs::read(golden().join(LOG)).unwrap();
        let mut tried = 0;
        let mut panics = Vec::new();
        for (start, end, kind) in physical(&log) {
            // The block of the record and the one after it, where its fragments go on.
            let from = start - start % BLOCK;
            let window = &log[from..log.len().min(from + 2 * BLOCK)];
            let at = start - from;
            let length = end - start - HEADER;
            for new_kind in [0, 1, 2, 3, 4, 5, 0xff] {
                for new_length in [length, 0, length.saturating_sub(1), length + 1, 0xffff] {
                    if (new_kind, new_length) == (kind, length) {
                        continue;
                    }
                    let mut broken = window.to_vec();
                    broken[at + 4..at + 6].copy_from_slice(&(new_length as u16).to_le_bytes());
                    broken[at + 6] = new_kind;
                    if let Some(typed) = broken.get(at + 6..at + HEADER + new_length) {
                        let crc = masked_crc(typed).to_le_bytes();
                        broken[at..at + 4].copy_from_slice(&crc);
                    }
                    tried += 1;
                    let panicked = mutations::panic_of(|| {
                        let (mut newest, mut damage) = (BTreeMap::new(), Vec::new());
                        let mut files = Files::default();
                        read_log(
                            "w",
                            &broken,
                            &everything,
                            &mut newest,
                            &mut damage,
                            &mut files,
                        );
                        assert!(newest.len() <= broken.len() / 2);
                        assert!(damage.len() <= broken.len() / HEADER);
                        assert!(files.unfinished <= 1);
                    });
                    if let Some(message) = panicked {
                        panics.push(format!(
                            "{start}: type {new_kind}, length {new_length}: {message}"
                        ));
                    }
                }
            }
        }
        assert!(tried > 6_000, "{tried} mutations");
        assert!(
            panics.is_empty(),
            "{} of {tried} panicked:\n{}",
            panics.len(),
            panics.join("\n")
        );
    }

    /// `records` as LevelDB's log writer writes them into a new file: each as one FULL record when
    /// it fits the rest of its block, else as a FIRST that fills the block, a MIDDLE for each block
    /// it fills after that, and a LAST. The last six bytes of a block or fewer are zeros; with seven
    /// left, a fragment of no data takes them.
    fn written_log(records: &[Vec<u8>]) -> Vec<u8> {
        let mut log = Vec::new();
        for record in records {
            let mut rest = &record[..];
            let mut begin = true;
            loop {
                let left = BLOCK - log.len() % BLOCK;
                if left < HEADER {
                    log.resize(log.len() + left, 0);
                }
                let left = BLOCK - log.len() % BLOCK;
                let (data, after) = rest.split_at(rest.len().min(left - HEADER));
                let kind = match (begin, after.is_empty()) {
                    (true, true) => 1,
                    (true, false) => 2,
                    (false, false) => 3,
                    (false, true) => 4,
                };
                log.extend(fragment(kind, data));
                (rest, begin) = (after, false);
                if rest.is_empty() {
                    break;
                }
            }
        }
        log
    }

    /// A write batch of `sequence` that puts each of `entries`.
    fn puts(sequence: u64, entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut batch = [
            &sequence.to_le_bytes()[..],
            &u32::try_from(entries.len()).unwrap().to_le_bytes(),
        ]
        .concat();
        for (key, value) in entries {
            batch.push(1);
            for bytes in [key, value] {
                batch.extend(v8::tests::varint_of(bytes.len() as u64));
                batch.extend_from_slice(bytes);
            }
        }
        batch
    }

    /// A write batch of `sequence` of `length` bytes that puts one value under `key`.
    fn batch_of(sequence: u64, key: &[u8], length: usize) -> Vec<u8> {
        let value = (1..=3)
            .map(|digits| length - 12 - 1 - 1 - key.len() - digits)
            .find(|value| {
                v8::tests::varint_of(*value as u64).len() + value + key.len() + 14 == length
            })
            .unwrap();
        let batch = puts(sequence, &[(key, &vec![b'v'; value])]);
        assert_eq!(batch.len(), length);
        batch
    }

    #[test]
    fn a_record_in_fragments_over_four_blocks_is_read_whole_wherever_it_begins() {
        // Four values of 25,000 bytes: a batch of 100,040 bytes, more than three blocks hold.
        let keys: Vec<[u8; 2]> = (0..4).map(|i| [b'k', i]).collect();
        let values: Vec<Vec<u8>> = (0..4).map(|i| vec![b'a' + i; 25_000]).collect();
        let entries: Vec<(&[u8], &[u8])> = keys
            .iter()
            .map(|key| &key[..])
            .zip(values.iter().map(|value| &value[..]))
            .collect();
        let large = puts(10, &entries);
        assert_eq!(large.len(), 100_040);
        let after = puts(14, &[(b"after", b"1")]);
        // The bytes that the batch before it leaves in its block: none, too few for a header, a
        // header and no data, which a FIRST of no data takes, and a header and 1 to 3 bytes.
        for left in [0, 1, 6, 7, 8, 9, 10] {
            let before = batch_of(1, b"before", BLOCK - left - HEADER);
            let log = written_log(&[before, large.clone(), after.clone()]);
            let fragments = physical(&log);
            let kinds: Vec<u8> = fragments.iter().map(|(_, _, kind)| *kind).collect();
            // Where the FIRST begins and ends, and the blocks the MIDDLEs fill.
            let (first, middles) = if left >= HEADER {
                ((BLOCK - left, BLOCK), 3)
            } else {
                ((BLOCK, 2 * BLOCK), 2)
            };
            let expected = [&[1, 2][..], &vec![3; middles], &[4, 1]].concat();
            assert_eq!(kinds, expected, "{left} bytes left");
            assert_eq!((fragments[1].0, fragments[1].1), first, "{left} bytes left");

            let (mut newest, mut damage) = (BTreeMap::new(), Vec::new());
            let mut files = Files::default();
            read_log(LOG, &log, &everything, &mut newest, &mut damage, &mut files);
            assert!(damage.is_empty(), "{left} bytes left: {damage:?}");
            assert_eq!(files.unfinished, 0, "{left} bytes left");
            assert_eq!(newest.len(), 6, "{left} bytes left");
            for (i, (key, value)) in entries.iter().enumerate() {
                let held = &newest[*key];
                assert_eq!(held.sequence, 10 + i as u64);
                assert_eq!(held.value.as_deref(), Some(*value));
            }
            assert_eq!(newest[&b"after"[..]].sequence, 14);
            assert_eq!(newest[&b"before"[..]].sequence, 1);
        }
    }

    #[test]
    fn a_length_no_block_can_hold_is_damage_and_not_an_unfinished_write() {
        let log = fs::read(golden().join(LOG)).unwrap();
        let records = physical(&log);
        for (start, _, _) in [records[records.len() / 2], records[records.len() - 1]] {
            let (_dir, leveldb) = copy();
            overwrite(&leveldb.join(LOG), start + 4, &[0xFF, 0xFF]);
            let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
            let [damage] = snapshot.damage() else {
                panic!("at {start}: {:?}", snapshot.damage());
            };
            assert_eq!(damage.section, Section::Log);
            assert_eq!(damage.place, format!("000006.log at {start}"));
            assert_eq!(snapshot.files().unfinished, 0);
        }
    }

    #[test]
    fn a_table_is_found_under_its_older_name() {
        let (_dir, leveldb) = copy();
        fs::rename(leveldb.join(TABLE_OF_PASS_2), leveldb.join("000005.sst")).unwrap();
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        assert!(snapshot.damage().is_empty(), "{:?}", snapshot.damage());
        assert!(snapshot.get(&filler(0.0)).is_some());
    }

    #[test]
    fn a_file_of_the_version_that_is_gone_is_damage() {
        let (_dir, leveldb) = copy();
        fs::remove_file(leveldb.join(TABLE_OF_PASS_3)).unwrap();
        fs::remove_file(leveldb.join(LOG)).unwrap();
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        let [table, log] = snapshot.damage() else {
            panic!("{:?}", snapshot.damage());
        };
        assert_eq!(
            (&table.section, &*table.place),
            (&Section::Missing, "000007.ldb")
        );
        // The MANIFEST's range of the table: from the global metadata to an exists entry of the
        // filler store.
        let (from, to) = table.keys.as_ref().unwrap();
        assert!(
            from.starts_with(&[0, 0, 0, 0]) && to.starts_with(&[0, 8, 1, 2]),
            "{table:?}"
        );
        assert_eq!(
            (&log.section, &*log.place),
            (&Section::Missing, "000006.log")
        );
        assert!(log.keys.is_none());
        let files = snapshot.files();
        assert_eq!((files.tables, files.logs), (1, 0));
        assert!(snapshot.get(&filler(0.0)).is_some());
    }

    #[test]
    fn a_table_that_goes_once_the_manifest_is_read_is_there_for_the_next_read() {
        let (_dir, leveldb) = copy();
        let table = leveldb.join(TABLE_OF_PASS_3);
        let aside = leveldb.join("aside");
        let first = read(&leveldb, everything, &mut || {
            fs::rename(&table, &aside).unwrap()
        })
        .unwrap();
        let [gone] = first.damage() else {
            panic!("{:?}", first.damage());
        };
        assert_eq!(
            (&gone.section, &*gone.place),
            (&Section::Missing, "000007.ldb")
        );
        fs::rename(&aside, &table).unwrap();
        let second = read(&leveldb, everything, &mut || {}).unwrap();
        assert!(second.damage().is_empty());
        assert_eq!(second.live(&[0, 8, 1, 1]).count(), 3000);
    }

    #[test]
    fn files_of_the_version_that_go_once_they_are_open_are_read_whole() {
        let whole = read(&golden(), everything, &mut || {}).unwrap();
        let (_dir, leveldb) = copy();
        let pinned = pin(&leveldb, &mut || {}).unwrap();
        // A compaction deletes the tables it merged and a flush the log it wrote out.
        for name in [TABLE_OF_PASS_2, TABLE_OF_PASS_3, LOG] {
            fs::remove_file(leveldb.join(name)).unwrap();
        }
        let snapshot = pinned.read(&everything).unwrap();
        assert!(snapshot.damage().is_empty(), "{:?}", snapshot.damage());
        let (files, all) = (snapshot.files(), whole.files());
        assert_eq!(
            (files.tables, files.logs, files.bytes, files.unfinished),
            (all.tables, all.logs, all.bytes, all.unfinished)
        );
        let entries = |snapshot: &Snapshot| -> Vec<(Vec<u8>, u64, Vec<u8>)> {
            snapshot
                .live(&[])
                .map(|entry| (entry.key.to_vec(), entry.sequence, entry.value.to_vec()))
                .collect()
        };
        assert_eq!(entries(&snapshot), entries(&whole));
    }

    #[test]
    fn a_table_the_manifest_does_not_name_is_not_read() {
        let (_dir, leveldb) = copy();
        fs::write(
            leveldb.join("000009.ldb"),
            b"a table that a compaction is still writing",
        )
        .unwrap();
        fs::write(leveldb.join("000003.log"), b"a log older than the version").unwrap();
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        assert!(snapshot.damage().is_empty());
        let files = snapshot.files();
        assert_eq!((files.tables, files.logs, files.unfinished), (2, 1, 0));
    }

    /// `data` as one physical record of the type `kind` of a file in log format, which fits the
    /// rest of its block.
    fn fragment(kind: u8, data: &[u8]) -> Vec<u8> {
        let typed = [&[kind][..], data].concat();
        [
            &masked_crc(&typed).to_le_bytes()[..],
            &u16::try_from(data.len()).unwrap().to_le_bytes(),
            &typed,
        ]
        .concat()
    }

    /// Appends one version edit to the MANIFEST that `CURRENT` of `dir` names.
    fn append_edit(dir: &Path, edit: &[u8]) {
        let current = fs::read_to_string(dir.join("CURRENT")).unwrap();
        let manifest = dir.join(current.trim_end());
        let mut bytes = fs::read(&manifest).unwrap();
        bytes.extend(fragment(1, edit));
        fs::write(manifest, bytes).unwrap();
    }

    #[test]
    fn a_table_that_a_later_edit_deletes_is_not_read() {
        let (_dir, leveldb) = copy();
        // Tag 6, level 0, file 5: a compaction merged the table of pass 2 away.
        append_edit(&leveldb, &[6, 0, 5]);
        fs::remove_file(leveldb.join(TABLE_OF_PASS_2)).unwrap();
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        assert!(snapshot.damage().is_empty(), "{:?}", snapshot.damage());
        assert_eq!(snapshot.files().tables, 1);
        // Pass 2 wrote the 3,000 filler records, and the deleted table held some of them.
        assert!(snapshot.live(&[0, 8, 1, 1]).count() < 3000);
    }

    #[test]
    fn the_log_of_the_previous_log_number_is_read_and_an_older_one_is_not() {
        let (_dir, leveldb) = copy();
        // A batch of one put of filler 0, with a sequence after every write of the dataset.
        let key = filler(0.0);
        let batch = [
            &MAX_SEQUENCE.to_le_bytes()[..],
            &1u32.to_le_bytes(),
            &[1, u8::try_from(key.len()).unwrap()],
            &key,
            &[4],
            b"late",
        ]
        .concat();
        fs::write(leveldb.join("000004.log"), fragment(1, &batch)).unwrap();
        let value = |leveldb: &Path| {
            let snapshot = read(leveldb, everything, &mut || {}).unwrap();
            assert!(snapshot.damage().is_empty(), "{:?}", snapshot.damage());
            snapshot.get(&key).unwrap().value.to_vec()
        };
        assert_ne!(
            value(&leveldb),
            b"late",
            "log 4 is older than the log number"
        );
        // Tag 9: the previous log number, a log that a flush had not finished with.
        append_edit(&leveldb, &[9, 4]);
        assert_eq!(value(&leveldb), b"late");
    }

    #[test]
    fn a_batch_whose_sequences_pass_the_highest_of_leveldb_does_not_read() {
        let key = filler(0.0);
        let put = [
            &[1, u8::try_from(key.len()).unwrap()][..],
            &key,
            &[4],
            b"late",
        ]
        .concat();
        let batch_of = |sequence: u64, count: u32| {
            [
                &sequence.to_le_bytes()[..],
                &count.to_le_bytes(),
                &put.repeat(count as usize),
            ]
            .concat()
        };
        let highest = MAX_SEQUENCE;
        let mut newest = BTreeMap::new();
        assert_eq!(
            batch(&batch_of(highest - 1, 2), &everything, &mut newest),
            Ok(())
        );
        assert_eq!(newest[&key[..]].sequence, highest);
        for (sequence, count) in [(highest, 2), (highest + 1, 1), (u64::MAX, 2)] {
            assert!(
                batch(&batch_of(sequence, count), &everything, &mut newest).is_err(),
                "{sequence} and {count}"
            );
        }
    }

    #[test]
    fn zeros_after_the_last_record_of_a_log_are_not_damage() {
        let (_dir, leveldb) = copy();
        let log = leveldb.join(LOG);
        let whole = read(&leveldb, everything, &mut || {}).unwrap();
        // A file system leaves zeros where a crash cut a preallocated file short. LevelDB skips a
        // header of type 0 and length 0 to the end of its block.
        let mut bytes = fs::read(&log).unwrap();
        bytes.extend([0; 2 * 32768]);
        fs::write(&log, bytes).unwrap();
        let zeroed = read(&leveldb, everything, &mut || {}).unwrap();
        assert!(zeroed.damage().is_empty(), "{:?}", zeroed.damage());
        assert_eq!(zeroed.files().unfinished, 0);
        assert_eq!(zeroed.live(&[]).count(), whole.live(&[]).count());
    }

    #[test]
    fn a_folder_without_its_current_or_its_manifest_fails() {
        let (_dir, leveldb) = copy();
        fs::remove_file(leveldb.join("MANIFEST-000001")).unwrap();
        assert!(read(&leveldb, everything, &mut || {}).is_err());
        fs::remove_file(leveldb.join("CURRENT")).unwrap();
        assert!(read(&leveldb, everything, &mut || {}).is_err());
    }

    #[test]
    fn a_manifest_with_a_damaged_edit_fails() {
        let (_dir, leveldb) = copy();
        flip(&leveldb.join("MANIFEST-000001"), 30);
        assert!(read(&leveldb, everything, &mut || {}).is_err());
    }

    #[test]
    fn a_manifest_cut_inside_its_last_edit_gives_the_version_before_it() {
        let (_dir, leveldb) = copy();
        // The last edit made table 7 from log 4; without it the version is table 5 and the logs
        // from 4 on, of which only log 6 is there.
        cut(&leveldb.join("MANIFEST-000001"), 140);
        let snapshot = read(&leveldb, everything, &mut || {}).unwrap();
        let [gone] = snapshot.damage() else {
            panic!("{:?}", snapshot.damage());
        };
        assert_eq!(
            (&gone.section, &*gone.place),
            (&Section::Missing, "000004.log")
        );
        let files = snapshot.files();
        assert_eq!((files.tables, files.logs), (1, 1));
    }
}

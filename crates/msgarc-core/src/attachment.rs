//! Attachments: their metadata in the archive, and their originals, which plugins keep (ADR 0008).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::plugin::{Missing, Plugin, ProcessPlugin};
use crate::store::Store;

#[derive(Debug)]
pub enum AttachmentError {
    /// An argument is malformed. The text is for the caller.
    BadArgument(String),
    /// No such item or attachment.
    NotFound(String),
    /// The plugin answered that it cannot hand the original out.
    Missing(Missing, String),
    /// What the plugin sent is not what the item describes.
    Changed(String),
    /// The file to write is already there.
    Exists(PathBuf),
    Failed(crate::Error),
}

impl AttachmentError {
    /// The code of the control channel answer.
    pub fn code(&self) -> &'static str {
        match self {
            AttachmentError::BadArgument(_) => "bad_argument",
            AttachmentError::NotFound(_) => "not_found",
            AttachmentError::Missing(Missing::Gone, _) => "gone",
            AttachmentError::Missing(Missing::Unavailable, _) => "unavailable",
            AttachmentError::Changed(_) => "changed",
            AttachmentError::Exists(_) => "exists",
            AttachmentError::Failed(_) => "failed",
        }
    }
}

impl std::fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttachmentError::BadArgument(message)
            | AttachmentError::NotFound(message)
            | AttachmentError::Changed(message) => f.write_str(message),
            AttachmentError::Missing(Missing::Gone, reason) => {
                write!(f, "the original is gone: {reason}")
            }
            AttachmentError::Missing(Missing::Unavailable, reason) => {
                write!(f, "the original cannot be reached now: {reason}")
            }
            AttachmentError::Exists(path) => write!(f, "{} already exists", path.display()),
            AttachmentError::Failed(error) => write!(f, "{error}"),
        }
    }
}

impl From<rusqlite::Error> for AttachmentError {
    fn from(error: rusqlite::Error) -> Self {
        AttachmentError::Failed(crate::Error::Db(error))
    }
}

impl From<crate::Error> for AttachmentError {
    fn from(error: crate::Error) -> Self {
        AttachmentError::Failed(error)
    }
}

pub type Result<T> = std::result::Result<T, AttachmentError>;

/// Which items are meant. Every condition that is set must hold; none set means every item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selector {
    /// Source names; an item of any one of them matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kind: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub container: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item: Vec<i64>,
    /// Part of the sender name, case-insensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Part of the mail folder, case-insensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// `YYYY-MM-DD` or an RFC 3339 datetime, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `YYYY-MM-DD` (to the end of that day) or an RFC 3339 datetime, exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

impl Selector {
    pub fn is_empty(&self) -> bool {
        *self == Selector::default()
    }
}

/// Which attachments of the selected items are meant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// Part of the file name, case-insensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Part of the media type, such as `image/` or `pdf`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// Only attachments shown inside the body (true) or only the others (false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline: Option<bool>,
    /// Only attachments of at least this many bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_size: Option<u64>,
    /// Only attachments whose original is kept.
    #[serde(default)]
    pub stored: bool,
}

/// One attachment, with what tells its item apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub item_id: i64,
    /// The place among the attachments of its item, from 0.
    pub pos: i64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    /// `owned` or `referenced`; absent when no original is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    pub source: String,
    /// RFC 3339 with the offset of the time zone.
    pub ts: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

/// What the plugin of `source` needs to hand out one original, and what the answer must match.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Original {
    pub source: String,
    pub reference: String,
    pub name: String,
    pub size: Option<u64>,
    pub hash: Option<String>,
}

/// The attachments of the selected items that pass `filter`, newest item first, `limit` at most.
/// `deleted` also takes the items deleted at their source, whose attachments stay until the user
/// removes them.
pub fn find(
    store: &Store,
    tz: &jiff::tz::TimeZone,
    selector: &Selector,
    filter: &Filter,
    deleted: bool,
    limit: usize,
) -> Result<Vec<Row>> {
    let (from, to) = bounds(tz, selector)?;
    let folded = |text: &Option<String>| text.as_deref().map(crate::text::normalize);
    let (sender, folder, name) = (
        folded(&selector.sender),
        folded(&selector.folder),
        folded(&filter.name),
    );
    let mime = filter.mime.as_deref().map(str::to_lowercase);
    let mut statement = store.conn().prepare_cached(&format!(
        "SELECT a.item_id, a.pos, a.name, a.mime, a.size, a.inline, a.stored, a.hash,
                s.name, i.ts_ms, c.name, i.sender_name, i.title, i.folder
         FROM item_attachments a
         JOIN items i ON i.id = a.item_id
         JOIN sources s ON s.id = i.source_id
         JOIN containers c ON c.id = i.container_id
         WHERE {ITEM_CONDITIONS}
         ORDER BY i.ts_ms DESC, a.item_id DESC, a.pos"
    ))?;
    let mut rows = statement.query(params![
        json_list(&selector.source),
        json_list(&selector.kind),
        json_list(&selector.container),
        json_list(&selector.item),
        from,
        to,
        deleted
    ])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        if found.len() == limit {
            break;
        }
        let ts_ms: i64 = row.get(9)?;
        let candidate = Row {
            item_id: row.get(0)?,
            pos: row.get(1)?,
            name: row.get(2)?,
            mime: row.get(3)?,
            size: row.get::<_, Option<i64>>(4)?.map(|size| size as u64),
            inline: row.get(5)?,
            stored: row.get(6)?,
            hash: row.get(7)?,
            source: row.get(8)?,
            ts: match jiff::Timestamp::from_millisecond(ts_ms) {
                Ok(ts) => ts
                    .to_zoned_datetime(tz.clone())
                    .strftime("%Y-%m-%dT%H:%M:%S%.f%:z")
                    .to_string(),
                Err(_) => ts_ms.to_string(),
            },
            container: row.get(10)?,
            sender: row.get(11)?,
            title: row.get(12)?,
            folder: row.get(13)?,
        };
        let passes = within(&sender, candidate.sender.as_deref())
            && within(&folder, candidate.folder.as_deref())
            && within(&name, Some(&candidate.name))
            && mime.as_deref().is_none_or(|part| {
                candidate
                    .mime
                    .as_deref()
                    .is_some_and(|mime| mime.to_lowercase().contains(part))
            })
            && filter
                .inline
                .is_none_or(|inline| inline == candidate.inline)
            && filter
                .min_size
                .is_none_or(|min| candidate.size.is_some_and(|size| size >= min))
            && (!filter.stored || candidate.stored.is_some());
        if passes {
            found.push(candidate);
        }
    }
    Ok(found)
}

/// The ids of the selected items, oldest first, also those deleted at their source. A removed item
/// is not among them.
pub fn items(store: &Store, tz: &jiff::tz::TimeZone, selector: &Selector) -> Result<Vec<i64>> {
    let (from, to) = bounds(tz, selector)?;
    let folded = |text: &Option<String>| text.as_deref().map(crate::text::normalize);
    let (sender, folder) = (folded(&selector.sender), folded(&selector.folder));
    let mut statement = store.conn().prepare_cached(&format!(
        "SELECT i.id, i.sender_name, i.folder
         FROM items i JOIN sources s ON s.id = i.source_id
         WHERE {ITEM_CONDITIONS}
         ORDER BY i.id"
    ))?;
    let mut rows = statement.query(params![
        json_list(&selector.source),
        json_list(&selector.kind),
        json_list(&selector.container),
        json_list(&selector.item),
        from,
        to,
        true
    ])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        let (sender_name, folder_name): (Option<String>, Option<String>) =
            (row.get(1)?, row.get(2)?);
        if within(&sender, sender_name.as_deref()) && within(&folder, folder_name.as_deref()) {
            ids.push(row.get(0)?);
        }
    }
    Ok(ids)
}

/// The conditions of a `Selector` that SQL decides, on `items i` and `sources s`. The parameters
/// are the JSON lists of sources, kinds, containers and items, the two time bounds, then whether an
/// item deleted at its source is taken. A removed item never is.
const ITEM_CONDITIONS: &str = "i.removed_at IS NULL AND (?7 OR i.deleted_at IS NULL)
           AND (?1 IS NULL OR s.name IN (SELECT value FROM json_each(?1)))
           AND (?2 IS NULL OR s.kind IN (SELECT value FROM json_each(?2)))
           AND (?3 IS NULL OR i.container_id IN (SELECT value FROM json_each(?3)))
           AND (?4 IS NULL OR i.id IN (SELECT value FROM json_each(?4)))
           AND (?5 IS NULL OR i.ts_ms >= ?5)
           AND (?6 IS NULL OR i.ts_ms < ?6)";

/// The time bounds of a selector as epoch milliseconds.
fn bounds(tz: &jiff::tz::TimeZone, selector: &Selector) -> Result<(Option<i64>, Option<i64>)> {
    let bound = |text: &Option<String>, end: bool| {
        text.as_deref()
            .map(|text| crate::query::time_bound(tz, text, end))
            .transpose()
            .map_err(|error| AttachmentError::BadArgument(error.to_string()))
    };
    Ok((bound(&selector.from, false)?, bound(&selector.to, true)?))
}

/// Whether `whole` holds `part`, which is already normalized. Parts of names are matched here, as
/// `search` matches a sender, after the same normalization.
fn within(part: &Option<String>, whole: Option<&str>) -> bool {
    part.as_deref()
        .is_none_or(|part| whole.is_some_and(|whole| crate::text::normalize(whole).contains(part)))
}

/// A list as the JSON array an SQL parameter carries, or NULL for an empty one.
fn json_list<T: Serialize>(values: &[T]) -> Option<String> {
    (!values.is_empty()).then(|| serde_json::to_string(values).expect("a list serializes"))
}

/// The original of the attachment at `pos` of `item`.
pub fn original(store: &Store, item: i64, pos: i64) -> Result<Original> {
    let source: Option<String> = store
        .conn()
        .query_row(
            "SELECT s.name FROM items i JOIN sources s ON s.id = i.source_id
             WHERE i.id = ?1 AND i.deleted_at IS NULL",
            [item],
            |row| row.get(0),
        )
        .optional()?;
    let Some(source) = source else {
        return Err(AttachmentError::NotFound(format!(
            "there is no item with id {item}"
        )));
    };
    let row = store
        .conn()
        .query_row(
            "SELECT name, size, hash, ref FROM item_attachments WHERE item_id = ?1 AND pos = ?2",
            params![item, pos],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    match row {
        None => Err(AttachmentError::NotFound(format!(
            "item {item} has no attachment {pos}"
        ))),
        Some((_, _, _, None)) => Err(AttachmentError::NotFound(format!(
            "the original of attachment {pos} of item {item} is not kept"
        ))),
        Some((name, size, hash, Some(reference))) => Ok(Original {
            source,
            reference,
            name,
            size: size.map(|size| size as u64),
            hash,
        }),
    }
}

/// Reads `original` from `plugin` and checks it against the item. Returns its size.
/// `sink` receives the bytes as they arrive, before the check.
pub fn read(
    plugin: &dyn Plugin,
    original: &Original,
    sink: &mut dyn FnMut(&[u8]) -> crate::Result<()>,
) -> Result<u64> {
    let mut hasher = blake3::Hasher::new();
    let mut size = 0u64;
    let missing = plugin.attachment(&original.reference, &mut |bytes| {
        hasher.update(bytes);
        size += bytes.len() as u64;
        sink(bytes)
    })?;
    if let Some((code, reason)) = missing {
        return Err(AttachmentError::Missing(code, reason));
    }
    if original.size.is_some_and(|expected| expected != size) {
        return Err(AttachmentError::Changed(format!(
            "the plugin sent {size} bytes and the item describes {}",
            original.size.unwrap_or_default()
        )));
    }
    if original
        .hash
        .as_deref()
        .is_some_and(|expected| expected != hasher.finalize().to_hex().as_str())
    {
        return Err(AttachmentError::Changed(
            "the plugin sent other bytes than the item describes".to_string(),
        ));
    }
    Ok(size)
}

/// Writes `original` into the folder `dir` under a name that stays inside it, and returns the path.
/// An existing file is not replaced.
pub fn export(plugin: &dyn Plugin, original: &Original, dir: &Path) -> Result<(PathBuf, u64)> {
    let name = safe_name(&original.name);
    let path = dir.join(&name);
    let io = |what: &str, path: &Path, e| crate::Error::Io(format!("{what} {}", path.display()), e);
    // The name is taken first, empty, so that no file of the user's is ever replaced; the bytes
    // go to a partial file that takes the name after the checks.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => AttachmentError::Exists(path.clone()),
            _ => AttachmentError::Failed(io("creating", &path, e)),
        })?;
    let partial = dir.join(format!(".{name}.{}.partial", std::process::id()));
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|e| io("creating", &partial, e));
    let mut file = match created {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            return Err(error.into());
        }
    };
    let written = read(plugin, original, &mut |bytes| {
        file.write_all(bytes)
            .map_err(|e| io("writing", &partial, e))
    })
    .and_then(|size| {
        file.sync_all().map_err(|e| io("writing", &partial, e))?;
        drop(file);
        std::fs::rename(&partial, &path).map_err(|e| io("creating", &path, e))?;
        Ok(size)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(&path);
    }
    written.map(|size| (path, size))
}

/// The plugin of `source` as the configuration has it, after it said that it hands out originals.
/// A disabled source still has its plugin; one that left the configuration has none. Every call of
/// the plugin, the one that asks it, too, ends once `cancel` is set.
pub fn plugin_of<'a>(
    config: &Config,
    source: &str,
    cancel: &'a AtomicBool,
) -> Result<ProcessPlugin<'a>> {
    let (plugin, capabilities) = configured(config, source, cancel)?;
    if !capabilities.attachments {
        return Err(AttachmentError::NotFound(format!(
            "the plugin of source {source:?} hands out no originals"
        )));
    }
    Ok(plugin)
}

/// The plugin of `source`, after it said that it deletes the originals it owns (ADR 0009). Every
/// call of the plugin ends once `cancel` is set.
pub fn discarder_of<'a>(
    config: &Config,
    source: &str,
    cancel: &'a AtomicBool,
) -> Result<ProcessPlugin<'a>> {
    let (plugin, capabilities) = configured(config, source, cancel)?;
    if !capabilities.discard {
        return Err(AttachmentError::NotFound(format!(
            "the plugin of source {source:?} deletes no originals"
        )));
    }
    Ok(plugin)
}

fn configured<'a>(
    config: &Config,
    source: &str,
    cancel: &'a AtomicBool,
) -> Result<(ProcessPlugin<'a>, msgarc_protocol::Capabilities)> {
    let configured = config
        .sources
        .iter()
        .find(|candidate| candidate.name == source)
        .ok_or_else(|| {
            AttachmentError::NotFound(format!("source {source:?} is not in the configuration"))
        })?;
    let plugin = ProcessPlugin::for_source(config, configured)?.cancelled_by(cancel);
    let capabilities = plugin.describe()?.capabilities;
    Ok((plugin, capabilities))
}

/// The kept originals among the attachments of the selected items, each with its item and place.
pub fn originals(
    store: &Store,
    tz: &jiff::tz::TimeZone,
    selector: &Selector,
) -> Result<Vec<(Row, Original)>> {
    let kept = Filter {
        stored: true,
        ..Filter::default()
    };
    find(store, tz, selector, &kept, false, usize::MAX)?
        .into_iter()
        .map(|row| {
            let original = original(store, row.item_id, row.pos)?;
            Ok((row, original))
        })
        .collect()
}

/// An original that could not be read back as its item describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub item_id: i64,
    pub pos: i64,
    pub name: String,
    pub source: String,
    /// `gone`, `unavailable`, `changed`, `not_found` or `failed`.
    pub problem: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub checked: usize,
    pub ok: usize,
    pub problems: Vec<Problem>,
}

/// Reads every original of `list` from the plugin that `plugin_of` gives for its source, and
/// reports those that do not come back as described. An original that several items share is read once.
pub fn check<P: Plugin>(
    list: &[(Row, Original)],
    plugin_of: &dyn Fn(&str) -> Result<P>,
) -> CheckReport {
    let mut plugins: std::collections::HashMap<&str, std::result::Result<P, (String, String)>> =
        std::collections::HashMap::new();
    let mut verdicts: std::collections::HashMap<&Original, Option<(String, String)>> =
        std::collections::HashMap::new();
    let mut report = CheckReport {
        checked: list.len(),
        ..CheckReport::default()
    };
    let told = |error: AttachmentError| (error.code().to_string(), error.to_string());
    for (row, original) in list {
        let plugin = plugins
            .entry(original.source.as_str())
            .or_insert_with(|| plugin_of(&original.source).map_err(told));
        let verdict = match plugin {
            Err(problem) => Some(problem.clone()),
            Ok(plugin) => verdicts
                .entry(original)
                .or_insert_with(|| read(plugin, original, &mut |_| Ok(())).err().map(told))
                .clone(),
        };
        match verdict {
            None => report.ok += 1,
            Some((problem, detail)) => report.problems.push(Problem {
                item_id: row.item_id,
                pos: row.pos,
                name: row.name.clone(),
                source: row.source.clone(),
                problem,
                detail,
            }),
        }
    }
    report
}

/// Names that Windows keeps for devices, with any extension.
const DEVICES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// The longest name written, in bytes; file systems stop at 255.
const MAX_NAME_BYTES: usize = 200;

/// A file name for `name` that is one path component on Windows and on Linux.
pub fn safe_name(name: &str) -> String {
    let mut safe: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if crate::text::is_display_control(c) => '_',
            c => c,
        })
        .collect();
    // Windows drops trailing dots and spaces, which would make two names one.
    safe.truncate(safe.trim_end_matches(['.', ' ']).len());
    let safe = safe.trim_start();
    if safe.is_empty() {
        return "attachment".to_string();
    }
    let mut safe = safe.to_string();
    if safe.len() > MAX_NAME_BYTES {
        // The extension tells what opens the file; the stem gives way.
        let extension = match safe.rfind('.') {
            Some(dot) if safe.len() - dot <= 16 => safe[dot..].to_string(),
            _ => String::new(),
        };
        let mut keep = MAX_NAME_BYTES - extension.len();
        while !safe.is_char_boundary(keep) {
            keep -= 1;
        }
        safe.truncate(keep);
        safe.push_str(&extension);
    }
    let stem = safe.split('.').next().unwrap_or_default().to_lowercase();
    if DEVICES.contains(&stem.as_str()) {
        safe.insert(0, '_');
    }
    safe
}

#[cfg(test)]
mod tests {
    use msgarc_protocol::{Attachment, Stored};

    use super::*;
    use crate::plugin::{Describe, Record, Value};
    use crate::store::NewItem;

    /// A plugin whose originals are a map from `ref` to bytes; `gone` and `down` answer as errors.
    struct Fake(Vec<(&'static str, &'static [u8])>);

    impl Plugin for Fake {
        fn describe(&self) -> crate::Result<Describe> {
            unreachable!()
        }

        fn fetch(
            &self,
            _cursor: Option<&Value>,
            _sink: &mut dyn FnMut(Record) -> crate::Result<()>,
        ) -> crate::Result<()> {
            unreachable!()
        }

        fn attachment(
            &self,
            reference: &str,
            sink: &mut dyn FnMut(&[u8]) -> crate::Result<()>,
        ) -> crate::Result<Option<(Missing, String)>> {
            if reference == "breaks" {
                sink(b"half of the ")?;
                return Err(crate::Error::Plugin(crate::plugin::PluginError::NoDone));
            }
            match reference {
                "gone" => return Ok(Some((Missing::Gone, "deleted".to_string()))),
                "down" => return Ok(Some((Missing::Unavailable, "offline".to_string()))),
                _ => {}
            }
            let bytes = self
                .0
                .iter()
                .find(|(name, _)| *name == reference)
                .unwrap()
                .1;
            // In two parts, as a large file arrives.
            let (head, tail) = bytes.split_at(bytes.len() / 2);
            sink(head)?;
            sink(tail)?;
            Ok(None)
        }

        fn discard(&self, _hashes: &[String]) -> crate::Result<u64> {
            unreachable!()
        }

        fn annotate(
            &self,
            _items: &[crate::plugin::Item],
        ) -> crate::Result<Vec<crate::plugin::Annotated>> {
            unreachable!("reading an original annotates nothing")
        }
    }

    fn mail(id: &str, ts_ms: i64, sender: &str, attachments: Vec<Attachment>) -> NewItem {
        NewItem {
            container_aliases: Vec::new(),
            reference: None,
            src_item_id: id.to_string(),
            container_id: format!("thread-{id}"),
            container_name: Some(format!("제목 {id}")),
            sender_id: None,
            sender_name: sender.to_string(),
            ts_ms,
            seq: None,
            title: Some(format!("제목 {id}")),
            text: "본문".to_string(),
            reply_to: None,
            attachments,
            extra: None,
            recipients: vec![],
            folder: Some(if id == "m3" { "Promotions" } else { "INBOX" }.to_string()),
            restriction_mask: 0,
            category: None,
            edited_ms: None,
            reactions: None,
        }
    }

    fn file(name: &str, mime: &str, size: u64) -> Attachment {
        Attachment {
            name: name.to_string(),
            mime: Some(mime.to_string()),
            size: Some(size),
            ..Default::default()
        }
    }

    fn owned(name: &str, mime: &str, bytes: &[u8]) -> Attachment {
        let hash = blake3::hash(bytes).to_hex().to_string();
        Attachment {
            stored: Some(Stored::Owned),
            reference: Some(name.to_string()),
            hash: Some(hash),
            ..file(name, mime, bytes.len() as u64)
        }
    }

    /// m1 (work-mail, Kim, 1000): plan.pdf owned, logo.png inline owned.
    /// m2 (work-mail, Park, 2000): 회의록.hwp without an original.
    /// m3 (news, Shop, 3000, Promotions): banner.jpg referenced.
    fn archive() -> Store {
        let store = Store::open_in_memory().unwrap();
        let work = store
            .create_source("work-mail", "email", "imap", 0)
            .unwrap();
        let news = store.create_source("news", "email", "imap", 0).unwrap();
        let tx = store.begin().unwrap();
        let logo = Attachment {
            inline: true,
            content_id: Some("logo@example.com".to_string()),
            ..owned("logo.png", "image/png", b"\x89PNG")
        };
        let m1 = mail(
            "m1",
            1_000,
            "Kim Minsu",
            vec![owned("plan.pdf", "application/pdf", b"%PDF-1.4\n"), logo],
        );
        let m2 = mail(
            "m2",
            2_000,
            "Park",
            vec![file("회의록.hwp", "application/x-hwp", 30)],
        );
        let banner = Attachment {
            stored: Some(Stored::Referenced),
            reference: Some("files/banner.jpg".to_string()),
            ..file("banner.jpg", "image/jpeg", 5_000)
        };
        let m3 = mail("m3", 3_000, "Shop News", vec![banner]);
        tx.upsert_item(work.id, &m1, 0, false).unwrap();
        tx.upsert_item(work.id, &m2, 0, false).unwrap();
        tx.upsert_item(news.id, &m3, 0, false).unwrap();
        tx.commit().unwrap();
        store
    }

    fn names(store: &Store, selector: &Selector, filter: &Filter) -> Vec<String> {
        find(
            store,
            &jiff::tz::TimeZone::UTC,
            selector,
            filter,
            false,
            100,
        )
        .unwrap()
        .into_iter()
        .map(|row| row.name)
        .collect()
    }

    #[test]
    fn attachments_are_found_by_item_and_file_conditions() {
        let store = archive();
        let all = Selector::default();
        let any = Filter::default();
        assert_eq!(
            names(&store, &all, &any),
            ["banner.jpg", "회의록.hwp", "plan.pdf", "logo.png"],
            "newest item first, then the order within the item"
        );
        let rows = find(&store, &jiff::tz::TimeZone::UTC, &all, &any, false, 100).unwrap();
        assert_eq!(
            rows[3],
            Row {
                item_id: 1,
                pos: 1,
                name: "logo.png".to_string(),
                mime: Some("image/png".to_string()),
                size: Some(4),
                inline: true,
                stored: Some("owned".to_string()),
                hash: Some(blake3::hash(b"\x89PNG").to_hex().to_string()),
                source: "work-mail".to_string(),
                ts: "1970-01-01T00:00:01+00:00".to_string(),
                container: Some("제목 m1".to_string()),
                sender: Some("Kim Minsu".to_string()),
                title: Some("제목 m1".to_string()),
                folder: Some("INBOX".to_string()),
            }
        );
        assert_eq!(names(&store, &all, &any).len(), 4);
        assert_eq!(
            find(&store, &jiff::tz::TimeZone::UTC, &all, &any, false, 2)
                .unwrap()
                .len(),
            2
        );

        let select = |selector: Selector| names(&store, &selector, &any);
        assert_eq!(
            select(Selector {
                source: vec!["news".into()],
                ..Default::default()
            }),
            ["banner.jpg"]
        );
        assert_eq!(
            select(Selector {
                kind: vec!["chat".into()],
                ..Default::default()
            }),
            [""; 0]
        );
        assert_eq!(
            select(Selector {
                item: vec![2, 3],
                ..Default::default()
            }),
            ["banner.jpg", "회의록.hwp"]
        );
        assert_eq!(
            select(Selector {
                container: vec![1],
                ..Default::default()
            }),
            ["plan.pdf", "logo.png"]
        );
        assert_eq!(
            select(Selector {
                sender: Some("KIM".into()),
                ..Default::default()
            }),
            ["plan.pdf", "logo.png"]
        );
        assert_eq!(
            select(Selector {
                folder: Some("promo".into()),
                ..Default::default()
            }),
            ["banner.jpg"]
        );
        assert_eq!(
            select(Selector {
                from: Some("1970-01-01T00:00:02Z".into()),
                to: Some("1970-01-01T00:00:03Z".into()),
                ..Default::default()
            }),
            ["회의록.hwp"],
            "from is inclusive, to exclusive"
        );
        assert!(matches!(
            find(
                &store,
                &jiff::tz::TimeZone::UTC,
                &Selector {
                    from: Some("yesterday".into()),
                    ..Default::default()
                },
                &any,
                false,
                10
            ),
            Err(AttachmentError::BadArgument(_))
        ));

        let filter = |filter: Filter| names(&store, &all, &filter);
        assert_eq!(
            filter(Filter {
                name: Some("회의".into()),
                ..Default::default()
            }),
            ["회의록.hwp"]
        );
        assert_eq!(
            filter(Filter {
                name: Some("PLAN".into()),
                ..Default::default()
            }),
            ["plan.pdf"]
        );
        assert_eq!(
            filter(Filter {
                mime: Some("image/".into()),
                ..Default::default()
            }),
            ["banner.jpg", "logo.png"]
        );
        assert_eq!(
            filter(Filter {
                inline: Some(true),
                ..Default::default()
            }),
            ["logo.png"]
        );
        assert_eq!(
            filter(Filter {
                inline: Some(false),
                ..Default::default()
            }),
            ["banner.jpg", "회의록.hwp", "plan.pdf"]
        );
        assert_eq!(
            filter(Filter {
                min_size: Some(30),
                ..Default::default()
            }),
            ["banner.jpg", "회의록.hwp"]
        );
        assert_eq!(
            filter(Filter {
                stored: true,
                ..Default::default()
            }),
            ["banner.jpg", "plan.pdf", "logo.png"]
        );
    }

    #[test]
    fn items_are_selected_by_the_same_conditions() {
        let store = archive();
        let ids = |selector: Selector| items(&store, &jiff::tz::TimeZone::UTC, &selector).unwrap();
        assert_eq!(ids(Selector::default()), [1, 2, 3]);
        assert_eq!(
            ids(Selector {
                source: vec!["news".into()],
                ..Default::default()
            }),
            [3]
        );
        assert_eq!(
            ids(Selector {
                sender: Some("park".into()),
                ..Default::default()
            }),
            [2]
        );
        assert_eq!(
            ids(Selector {
                folder: Some("inbox".into()),
                ..Default::default()
            }),
            [1, 2]
        );
        assert_eq!(
            ids(Selector {
                item: vec![3, 1, 99],
                to: Some("1970-01-01T00:00:02Z".into()),
                ..Default::default()
            }),
            [1]
        );
        let tx = store.begin().unwrap();
        tx.delete_item(1, "m2", 9).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            ids(Selector::default()),
            [1, 2, 3],
            "an item deleted at its source keeps its text until the user removes it"
        );
        assert_eq!(
            ids(Selector {
                sender: Some("park".into()),
                ..Default::default()
            }),
            [2]
        );
        let tx = store.begin().unwrap();
        tx.remove_items(&[2, 3], 10, "advertising").unwrap();
        tx.commit().unwrap();
        assert_eq!(ids(Selector::default()), [1]);
    }

    #[test]
    fn a_deleted_item_has_no_attachments_to_find() {
        let store = archive();
        let tx = store.begin().unwrap();
        tx.delete_item(2, "m3", 9).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            names(&store, &Selector::default(), &Filter::default()),
            ["회의록.hwp", "plan.pdf", "logo.png"]
        );
        assert!(matches!(
            original(&store, 3, 0),
            Err(AttachmentError::NotFound(_))
        ));
    }

    #[test]
    fn an_original_is_what_its_plugin_needs_or_a_clear_refusal() {
        let store = archive();
        assert_eq!(
            original(&store, 1, 0).unwrap(),
            Original {
                source: "work-mail".to_string(),
                reference: "plan.pdf".to_string(),
                name: "plan.pdf".to_string(),
                size: Some(9),
                hash: Some(blake3::hash(b"%PDF-1.4\n").to_hex().to_string()),
            }
        );
        for (item, pos, text) in [
            (9, 0, "there is no item with id 9"),
            (1, 5, "item 1 has no attachment 5"),
            (2, 0, "the original of attachment 0 of item 2 is not kept"),
        ] {
            match original(&store, item, pos) {
                Err(AttachmentError::NotFound(message)) => assert_eq!(message, text),
                other => panic!("{item}.{pos}: {other:?}"),
            }
        }
    }

    fn plan(reference: &str, bytes: &[u8]) -> Original {
        Original {
            source: "work-mail".to_string(),
            reference: reference.to_string(),
            name: "plan.pdf".to_string(),
            size: Some(bytes.len() as u64),
            hash: Some(blake3::hash(bytes).to_hex().to_string()),
        }
    }

    #[test]
    fn an_original_is_written_only_when_it_is_what_the_item_describes() {
        let plugin = Fake(vec![
            ("plan", b"%PDF-1.4\n"),
            ("other", b"%PDF-9.9\n"),
            ("short", b"%PDF"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let (path, size) = export(&plugin, &plan("plan", b"%PDF-1.4\n"), dir.path()).unwrap();
        assert_eq!(path, dir.path().join("plan.pdf"));
        assert_eq!(size, 9);
        assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-1.4\n");

        assert!(matches!(
            export(&plugin, &plan("plan", b"%PDF-1.4\n"), dir.path()),
            Err(AttachmentError::Exists(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-1.4\n", "not replaced");

        let fresh = tempfile::tempdir().unwrap();
        let left = |dir: &Path| std::fs::read_dir(dir).unwrap().count();
        // The same size, other bytes.
        assert!(matches!(
            export(&plugin, &plan("other", b"%PDF-1.4\n"), fresh.path()),
            Err(AttachmentError::Changed(_))
        ));
        assert!(matches!(
            export(&plugin, &plan("short", b"%PDF-1.4\n"), fresh.path()),
            Err(AttachmentError::Changed(_))
        ));
        assert!(matches!(
            export(&plugin, &plan("gone", b"x"), fresh.path()),
            Err(AttachmentError::Missing(Missing::Gone, _))
        ));
        assert!(matches!(
            export(&plugin, &plan("down", b"x"), fresh.path()),
            Err(AttachmentError::Missing(Missing::Unavailable, _))
        ));
        assert_eq!(left(fresh.path()), 0, "a refused original leaves no file");

        // Without a hash and a size, whatever the plugin sends is the original.
        let unknown = Original {
            size: None,
            hash: None,
            ..plan("short", b"")
        };
        assert_eq!(export(&plugin, &unknown, fresh.path()).unwrap().1, 4);
    }

    #[test]
    fn an_answer_that_breaks_off_or_a_folder_that_is_not_there_leaves_nothing_behind() {
        let plugin = Fake(vec![("plan", b"%PDF-1.4\n")]);
        let dir = tempfile::tempdir().unwrap();
        let broken = Original {
            size: None,
            hash: None,
            ..plan("breaks", b"")
        };
        assert!(matches!(
            export(&plugin, &broken, dir.path()),
            Err(AttachmentError::Failed(_))
        ));
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "neither the file nor a part of it"
        );
        // The name is free again.
        export(&plugin, &plan("plan", b"%PDF-1.4\n"), dir.path()).unwrap();

        let missing = dir.path().join("no such folder");
        match export(&plugin, &plan("plan", b"%PDF-1.4\n"), &missing) {
            Err(AttachmentError::Failed(error)) => {
                assert!(error.to_string().contains("no such folder"), "{error}")
            }
            other => panic!("{other:?}"),
        }
        let file = dir.path().join("plan.pdf");
        assert!(matches!(
            export(&plugin, &plan("plan", b"%PDF-1.4\n"), &file),
            Err(AttachmentError::Failed(_))
        ));
    }

    #[test]
    fn a_file_name_stays_inside_the_folder_it_is_written_to() {
        for (name, safe) in [
            ("plan.pdf", "plan.pdf"),
            ("회의록 최종.hwp", "회의록 최종.hwp"),
            ("../../etc/passwd", ".._.._etc_passwd"),
            ("..", "attachment"),
            (".", "attachment"),
            ("", "attachment"),
            ("   ", "attachment"),
            ("/etc/passwd", "_etc_passwd"),
            (r"C:\Users\me\a.txt", "C__Users_me_a.txt"),
            ("a<b>c:d\"e|f?g*h", "a_b_c_d_e_f_g_h"),
            ("line\nbreak\t.txt", "line_break_.txt"),
            ("보고서\u{202e}fdp.exe", "보고서_fdp.exe"),
            ("a\u{2028}b\u{2029}c.txt", "a_b_c.txt"),
            ("보고서\u{61c}fdp.exe", "보고서_fdp.exe"),
            (
                "\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{2066}\u{2067}\u{2068}\u{2069}x",
                "__________x",
            ),
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("com1.log", "_com1.log"),
            ("console.txt", "console.txt"),
            ("report.pdf. . ", "report.pdf"),
        ] {
            assert_eq!(safe_name(name), safe, "{name:?}");
        }
        let long = safe_name(&format!("{}.pdf", "가".repeat(300)));
        assert!(long.len() <= 200 && long.ends_with(".pdf"), "{long}");
        let dir = tempfile::tempdir().unwrap();
        let plugin = Fake(vec![("x", b"hi")]);
        let escaping = Original {
            name: "../outside.txt".to_string(),
            size: None,
            hash: None,
            ..plan("x", b"")
        };
        let (path, _) = export(&plugin, &escaping, dir.path()).unwrap();
        assert_eq!(path.parent().unwrap(), dir.path());
    }
}

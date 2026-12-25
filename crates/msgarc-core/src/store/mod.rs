//! The SQLite archive: schema, migrations and queries (`docs/design/storage.md`).
//!
//! `items` is the canonical data. `items_fts` is derived from it and can be rebuilt.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::{Error, Result};

/// Applied in order; the index of the last applied entry plus one is `PRAGMA user_version`.
pub(crate) const MIGRATIONS: &[&str] = &[
    include_str!("schema_v1.sql"),
    include_str!("schema_v2.sql"),
    include_str!("schema_v3.sql"),
    include_str!("schema_v4.sql"),
    include_str!("schema_v5.sql"),
    include_str!("schema_v6.sql"),
    include_str!("schema_v7.sql"),
    include_str!("schema_v8.sql"),
    include_str!("schema_v9.sql"),
    include_str!("schema_v10.sql"),
    include_str!("schema_v11.sql"),
];

/// The key in `meta` of an index file's number.
const COLD_NO: &str = "cold_no";

/// The key in `meta` of the highest row id given to a container. A new container gets a higher one,
/// so that the id of a container that went in a merge names nothing afterwards (ADR 0020).
const LAST_CONTAINER_ID: &str = "last_container_id";

/// A page of [`Tx::stored_items`]: the items of the source `?1` after the row id `?2`.
const STORED_ITEMS: &str = "SELECT i.id, i.src_item_id, c.src_container_id, c.name, i.sender_id, coalesce(i.sender_name, ''),
        i.ts_ms, i.seq, i.title, i.text, i.reply_to, i.extra, i.folder, i.restriction_mask,
        i.category || '/' || i.category_name
     FROM items i JOIN containers c ON c.id = i.container_id
     WHERE i.source_id = ?1 AND i.id > ?2 AND i.deleted_at IS NULL ORDER BY i.id";

/// The refs kept for an item of a cold source: the same text in this many places.
const MAX_REFS: i64 = 8;

/// `restrictions.id` is a bit position, and SQLite integers are signed.
const MAX_RESTRICTIONS: i64 = 63;

/// The file names of the attachments of the item `i`, in their order, as a JSON array: every
/// attachment the item arrived with, inline ones and those whose original the user removed among
/// them. A line shows these names, and the index holds them.
macro_rules! attachment_names_sql {
    () => {
        "(SELECT json_group_array(name) FROM (SELECT name FROM item_attachments WHERE item_id = i.id ORDER BY pos))"
    };
}
pub(crate) use attachment_names_sql;

/// The names that `attachment_names_sql` gives, read from the column `index` of `row`.
pub(crate) fn attachment_names(row: &rusqlite::Row, index: usize) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(&row.get::<_, String>(index)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, e.into())
    })
}

pub struct Store {
    conn: Connection,
    /// The number of this file where it is the index of a cold source (ADR 0021).
    cold: Option<i64>,
    /// What reads the texts of a cold source, for the length of one query.
    reading: std::cell::RefCell<Option<Reading>>,
    /// The sender names of the last search on this connection, which `query` uses again while the
    /// archive and the scope are the same.
    pub(crate) sender_names: std::cell::RefCell<Option<crate::query::KeptNames>>,
}

struct Reading {
    texts: Box<dyn crate::cold::Texts>,
    /// The texts read so far, by item: a check, an excerpt and a line ask for the same one.
    kept: std::collections::HashMap<i64, Option<String>>,
    /// The length of the kept texts.
    bytes: usize,
}

/// Kept texts longer than this together are let go, and read again if they are asked for again.
const MAX_KEPT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub plugin: String,
    /// Opaque JSON owned by the plugin.
    pub cursor: Option<String>,
    pub restriction_mask: i64,
    /// The `annotator` whose rules the categories of the items come from.
    pub annotator: Option<String>,
    /// The number of the source's index file, for a cold source (ADR 0021).
    pub cold_no: Option<i64>,
}

/// A stored item as the record its plugin wrote.
pub type StoredItem = msgarc_protocol::Item<serde_json::Value>;

/// The columns `category` and `category_name` of a category written `class/name`.
fn category_columns(category: Option<&str>) -> (Option<&str>, Option<&str>) {
    category.and_then(|text| text.split_once('/')).unzip()
}

/// An item as it arrives from a plugin, already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewItem {
    pub src_item_id: String,
    /// Where the plugin reads the text again. Kept by the index of a cold source alone.
    pub reference: Option<String>,
    pub container_id: String,
    /// Other ids of the container: containers that share one become one (ADR 0020).
    pub container_aliases: Vec<String>,
    pub container_name: Option<String>,
    pub sender_id: Option<String>,
    pub sender_name: String,
    pub ts_ms: i64,
    pub seq: Option<i64>,
    pub title: Option<String>,
    pub text: String,
    pub reply_to: Option<String>,
    pub attachments: Vec<msgarc_protocol::Attachment>,
    /// JSON, plugin-specific.
    pub extra: Option<String>,
    pub recipients: Vec<msgarc_protocol::Recipient>,
    pub folder: Option<String>,
    pub restriction_mask: i64,
    /// `class/name`, already checked with `msgarc_protocol::category_parts`.
    pub category: Option<String>,
    /// When the source last edited the item. None keeps the stored one.
    pub edited_ms: Option<i64>,
    /// Every reaction the item has at the source. None: not known, and the stored ones stay.
    pub reactions: Option<Vec<NewReaction>>,
}

/// One person's reaction with one key; at least one of `sender_id` and `sender_name` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewReaction {
    pub key: String,
    pub sender_id: Option<String>,
    pub sender_name: Option<String>,
    pub ts_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upsert {
    Inserted,
    /// The content changed, or a deleted item came back. The item is due for re-indexing.
    Updated,
    /// Only the category changed. The container is due for chunking.
    Recategorized,
    /// Only the restrictions changed.
    Restricted,
    /// Only the attachments changed. The item is due for re-indexing when their names did.
    Reattached,
    /// Only the reactions or the edit time changed. Nothing is due.
    Amended,
    /// The user removed this item (ADR 0009); what the source sent was not stored.
    Removed,
    Unchanged,
}

/// When the user removed the original of an attachment, and the reason given.
type Mark = (i64, Option<String>);

/// What a removal by the user took (ADR 0009).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removal {
    pub items: i64,
    /// Attachments that went with their item, or whose original was removed.
    pub attachments: i64,
    /// Owned originals that no attachment needs any more: their plugin is to delete them.
    pub originals: i64,
    /// The bytes of those originals, as their items describe them.
    pub bytes: i64,
    /// Owned originals that another attachment of the source still needs; they stay.
    pub shared: i64,
    /// Originals in files of the user's; the removal is recorded and nothing is deleted.
    pub referenced: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Ingest,
    Index,
    Embed,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Ingest => "ingest",
            Stage::Index => "index",
            Stage::Embed => "embed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Ok,
    Failed,
    /// Stopped on request before it finished (R15).
    Cancelled,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            JobStatus::Ok => "ok",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

/// What `schedule_state` holds for one schedule entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScheduleState {
    /// The latest scheduled instant whose run completed.
    pub done_due_at: Option<i64>,
    pub last_attempt_at: Option<i64>,
}

/// The latest finished run of one stage and source, for `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastRun {
    pub stage: String,
    pub source: Option<String>,
    pub status: String,
    pub trigger: String,
    pub finished_at: i64,
    pub items: Option<i64>,
    /// The `log` records of level `warn` that the plugin of the run wrote.
    pub warnings: i64,
    pub error: Option<String>,
}

/// An item that waits for the index stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingItem {
    pub id: i64,
    pub title: Option<String>,
    pub text: String,
    /// The file names of its attachments, as `attachment_names_sql` gives them.
    pub attachments: Vec<String>,
    pub deleted: bool,
}

/// blake3 over the title and the text. The separator keeps `("ab", "c")` and `("a", "bc")` apart.
pub fn content_hash(
    title: Option<&str>,
    text: &str,
    recipients: &[msgarc_protocol::Recipient],
    folder: Option<&str>,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(title.unwrap_or("").as_bytes());
    hasher.update(&[0]);
    hasher.update(text.as_bytes());
    // Only when present, so that an item without them keeps the hash it was stored with.
    if !recipients.is_empty() || folder.is_some() {
        for recipient in recipients {
            for part in [
                Some(recipient.role.as_str()),
                recipient.name.as_deref(),
                recipient.address.as_deref(),
            ] {
                hasher.update(&[1]);
                hasher.update(part.unwrap_or("").as_bytes());
            }
        }
        hasher.update(&[2]);
        hasher.update(folder.unwrap_or("").as_bytes());
    }
    *hasher.finalize().as_bytes()
}

impl Store {
    /// Opens the archive, creating it and applying migrations as needed.
    ///
    /// A DB on a network filesystem is opened with an exclusive lock, which makes WAL work without
    /// shared memory; no other process can open it while this one runs.
    pub fn open(path: &Path) -> Result<Store> {
        let exclusive = crate::platform::is_network_path(path);
        Store::open_with(path, exclusive)
    }

    fn open_with(path: &Path, exclusive: bool) -> Result<Store> {
        let conn = Connection::open(path)?;
        if exclusive {
            // Must precede the first access to the file.
            conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        }
        Store::configure(conn)
    }

    /// Opens the index file `number` of a cold source as [`Store::open`] opens the archive. A new
    /// file takes the number; a file of another number is refused.
    pub fn open_cold(path: &Path, number: i64) -> Result<Store> {
        let mut store = Store::open(path)?;
        if let Some(found) = store.meta(COLD_NO)?
            && found != number.to_string()
        {
            return Err(Error::Config(format!(
                "{} is the index file of cold source number {found:?}, not {number}; delete it, and the next ingest of the source builds it again",
                path.display()
            )));
        }
        if store.cold.is_none() {
            let tx = store.begin()?;
            tx.set_meta(COLD_NO, &number.to_string())?;
            tx.commit()?;
            store.cold = Some(number);
        }
        Ok(store)
    }

    /// Whether this is the index of a cold source, which holds no text.
    pub fn is_cold(&self) -> bool {
        self.cold.is_some()
    }

    /// Has `work` read texts through `texts`, on the index of a cold source.
    pub fn reading<T>(&self, texts: Box<dyn crate::cold::Texts>, work: impl FnOnce() -> T) -> T {
        *self.reading.borrow_mut() = Some(Reading {
            texts,
            kept: Default::default(),
            bytes: 0,
        });
        let out = work();
        *self.reading.borrow_mut() = None;
        out
    }

    /// The text of the item `id`, whose row holds `stored`. None for an item of a cold source whose
    /// text cannot be read now.
    pub(crate) fn text(&self, id: i64, stored: String) -> Result<Option<String>> {
        if !self.is_cold() {
            return Ok(Some(stored));
        }
        let mut reading = self.reading.borrow_mut();
        let Some(reading) = reading.as_mut() else {
            return Ok(None);
        };
        if let Some(text) = reading.kept.get(&id) {
            return Ok(text.clone());
        }
        let text = self
            .refs(id)?
            .iter()
            .find_map(|reference| reading.texts.text(reference));
        reading.bytes += text.as_ref().map_or(0, String::len);
        if reading.bytes > MAX_KEPT_BYTES {
            reading.kept.clear();
            reading.bytes = 0;
        }
        reading.kept.insert(id, text.clone());
        Ok(text)
    }

    /// A connection that only reads, beside the writer. The writer has already brought the schema up
    /// to date; this one refuses any other version.
    pub fn open_read(path: &Path) -> Result<Store> {
        // Without the flag that creates a missing file.
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update(None, "trusted_schema", "OFF")?;
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        conn.pragma_update(None, "query_only", "ON")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != MIGRATIONS.len() as i64 {
            return Err(Error::Config(format!(
                "{} has schema version {version}, this build reads {}",
                path.display(),
                MIGRATIONS.len()
            )));
        }
        Store::of(conn)
    }

    #[cfg(test)]
    pub(crate) fn open_in_memory() -> Result<Store> {
        Store::configure(Connection::open_in_memory()?)
    }

    fn configure(mut conn: Connection) -> Result<Store> {
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "trusted_schema", "OFF")?;
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;

        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let version = usize::try_from(version).unwrap_or(usize::MAX);
        if version > MIGRATIONS.len() {
            return Err(Error::Config(format!(
                "the archive has schema version {version}, newer than this build supports ({})",
                MIGRATIONS.len()
            )));
        }
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", index as i64 + 1)?;
            tx.commit()?;
        }
        Store::of(conn)
    }

    fn of(conn: Connection) -> Result<Store> {
        let mut store = Store {
            conn,
            cold: None,
            reading: Default::default(),
            sender_names: Default::default(),
        };
        store.cold = store.meta(COLD_NO)?.and_then(|number| number.parse().ok());
        Ok(store)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Starts a write transaction. Only one can be open at a time; a second `begin` fails.
    pub fn begin(&self) -> Result<Tx<'_>> {
        let behavior = rusqlite::TransactionBehavior::Immediate;
        Ok(Tx {
            tx: rusqlite::Transaction::new_unchecked(&self.conn, behavior)?,
            cold: self.cold,
        })
    }

    /// The owned originals that wait for their plugin to delete them: the id and the name of the
    /// source and the hash, in the order of the last two.
    pub fn discards(&self) -> Result<Vec<(i64, String, String)>> {
        let mut select = self.conn.prepare_cached(
            "SELECT d.source_id, s.name, d.hash FROM discards d JOIN sources s ON s.id = d.source_id
             ORDER BY s.name, d.hash",
        )?;
        let rows = select.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Rebuilds the archive file without the pages that removed rows left behind, and empties the
    /// write-ahead log. Needs free space of about the size of the archive while it runs.
    pub fn compact(&self) -> Result<()> {
        self.conn.execute_batch("VACUUM")?;
        // A checkpoint answers with a row, which a batch would refuse.
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn source(&self, name: &str) -> Result<Option<SourceRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, kind, plugin, cursor, restriction_mask, annotator, cold_no FROM sources WHERE name = ?1",
                [name],
                |row| {
                    Ok(SourceRow {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        kind: row.get(2)?,
                        plugin: row.get(3)?,
                        cursor: row.get(4)?,
                        restriction_mask: row.get(5)?,
                        annotator: row.get(6)?,
                        cold_no: row.get(7)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn create_source(
        &self,
        name: &str,
        kind: &str,
        plugin: &str,
        now_ms: i64,
    ) -> Result<SourceRow> {
        self.conn.execute(
            "INSERT INTO sources (name, kind, plugin, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![name, kind, plugin, now_ms],
        )?;
        Ok(SourceRow {
            id: self.conn.last_insert_rowid(),
            name: name.to_string(),
            kind: kind.to_string(),
            plugin: plugin.to_string(),
            cursor: None,
            restriction_mask: 0,
            annotator: None,
            cold_no: None,
        })
    }

    /// Whether the archive holds an item of the source, deleted ones included.
    pub fn has_items(&self, source_id: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM items WHERE source_id = ?1")?
            .exists([source_id])?)
    }

    /// Gives the source an index file of its own and returns the number: the next one, which no
    /// source had before, since sources are never deleted.
    pub fn make_cold(&self, source_id: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "UPDATE sources SET cold_no = coalesce(cold_no, (SELECT coalesce(max(cold_no), 0) + 1 FROM sources))
             WHERE id = ?1 RETURNING cold_no",
            [source_id],
            |row| row.get(0),
        )?)
    }

    /// The numbers of the index files of the cold sources.
    pub fn cold_numbers(&self) -> Result<Vec<i64>> {
        let mut select = self
            .conn
            .prepare("SELECT cold_no FROM sources WHERE cold_no IS NOT NULL ORDER BY cold_no")?;
        let numbers = select.query_map([], |row| row.get(0))?;
        Ok(numbers.collect::<rusqlite::Result<_>>()?)
    }

    /// The refs of an item of a cold source, the one stated last first.
    pub fn refs(&self, item: i64) -> Result<Vec<String>> {
        let mut select = self
            .conn
            .prepare_cached("SELECT ref FROM item_refs WHERE item_id = ?1 ORDER BY id DESC")?;
        let rows = select.query_map([item], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sets the source of a run that started before the source row existed.
    pub fn set_job_source(&self, id: i64, source_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE job_runs SET source_id = ?2 WHERE id = ?1",
            params![id, source_id],
        )?;
        Ok(())
    }

    /// Records the start of a run and returns its id.
    pub fn start_job(
        &self,
        stage: Stage,
        source_id: Option<i64>,
        trigger: &str,
        now_ms: i64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO job_runs (stage, source_id, trigger, started_at, status) VALUES (?1, ?2, ?3, ?4, 'running')",
            params![stage.as_str(), source_id, trigger, now_ms],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_job(
        &self,
        id: i64,
        status: JobStatus,
        items_in: i64,
        warnings: i64,
        error: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE job_runs SET status = ?2, items_in = ?3, warnings = ?4, error = ?5, finished_at = ?6 WHERE id = ?1",
            params![id, status.as_str(), items_in, warnings, error, now_ms],
        )?;
        Ok(())
    }

    /// Marks runs left in `running` as failed with `error`. Returns how many there were.
    pub fn fail_running_jobs(&self, now_ms: i64, error: &str) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE job_runs SET status = 'failed', error = ?2, finished_at = ?1 WHERE status = 'running'",
            params![now_ms, error],
        )?)
    }

    pub fn schedule_state(&self, entry: &str) -> Result<Option<ScheduleState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT done_due_at, last_attempt_at FROM schedule_state WHERE entry = ?1",
                [entry],
                |row| {
                    Ok(ScheduleState {
                        done_due_at: row.get(0)?,
                        last_attempt_at: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn save_schedule_state(&self, entry: &str, state: ScheduleState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO schedule_state (entry, done_due_at, last_attempt_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (entry) DO UPDATE SET done_due_at = excluded.done_due_at,
                                               last_attempt_at = excluded.last_attempt_at",
            params![entry, state.done_due_at, state.last_attempt_at],
        )?;
        Ok(())
    }

    /// The latest finished run of every stage and source, ordered by stage name and source name.
    pub fn last_runs(&self) -> Result<Vec<LastRun>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT j.stage, s.name, j.status, j.trigger, j.finished_at, j.items_in, j.warnings, j.error
             FROM job_runs j LEFT JOIN sources s ON s.id = j.source_id
             WHERE j.id IN (SELECT max(id) FROM job_runs WHERE status != 'running' GROUP BY stage, source_id)
             ORDER BY j.stage, s.name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(LastRun {
                stage: row.get(0)?,
                source: row.get(1)?,
                status: row.get(2)?,
                trigger: row.get(3)?,
                finished_at: row.get(4)?,
                items: row.get(5)?,
                warnings: row.get(6)?,
                error: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many items wait for the index stage.
    pub fn pending_fts_count(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM items WHERE fts_version IS NULL",
            [],
            |row| row.get(0),
        )?)
    }

    /// Up to `limit` items whose FTS row is missing or stale, oldest id first. The page ends before
    /// the item that takes the titles, texts and attachment names past `max_bytes`, and holds at
    /// least one item.
    pub fn pending_fts(&self, limit: usize, max_bytes: usize) -> Result<Vec<PendingItem>> {
        let mut statement = self.conn.prepare_cached(concat!(
            "SELECT i.id, i.title, i.text, i.deleted_at IS NOT NULL, ",
            attachment_names_sql!(),
            " FROM items i WHERE i.fts_version IS NULL ORDER BY i.id LIMIT ?1"
        ))?;
        let mut rows = statement.query([limit as i64])?;
        let mut page = Vec::new();
        let mut bytes = 0usize;
        while let Some(row) = rows.next()? {
            let item = PendingItem {
                id: row.get(0)?,
                title: row.get(1)?,
                text: row.get(2)?,
                deleted: row.get(3)?,
                attachments: attachment_names(row, 4)?,
            };
            let size = item.title.as_ref().map_or(0, String::len)
                + item.text.len()
                + item.attachments.iter().map(String::len).sum::<usize>();
            if !page.is_empty() && bytes.saturating_add(size) > max_bytes {
                break;
            }
            bytes = bytes.saturating_add(size);
            page.push(item);
        }
        Ok(page)
    }
}

/// A write transaction. Dropping it without `commit` rolls everything back.
pub struct Tx<'a> {
    /// As in the store.
    cold: Option<i64>,
    tx: rusqlite::Transaction<'a>,
}

impl Tx<'_> {
    pub fn commit(self) -> Result<()> {
        Ok(self.tx.commit()?)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.tx
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    /// The bit mask of the given restriction names. A name seen for the first time gets the next free bit.
    pub fn restriction_mask(&self, names: &[String]) -> Result<i64> {
        let mut mask = 0;
        for name in names {
            let known: Option<i64> = self
                .tx
                .query_row(
                    "SELECT id FROM restrictions WHERE name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .optional()?;
            let bit = match known {
                Some(bit) => bit,
                None => {
                    // Restrictions are never removed, so the ids are dense and the count is the next free bit.
                    let next: i64 =
                        self.tx
                            .query_row("SELECT count(*) FROM restrictions", [], |row| row.get(0))?;
                    if next >= MAX_RESTRICTIONS {
                        return Err(Error::TooManyRestrictions);
                    }
                    self.tx.execute(
                        "INSERT INTO restrictions (id, name) VALUES (?1, ?2)",
                        params![next, name],
                    )?;
                    next
                }
            };
            mask |= 1 << bit;
        }
        Ok(mask)
    }

    /// Adds the restrictions a plugin declared for the whole source, or replaces them when `reset` is set.
    pub fn set_source_restrictions(&self, source_id: i64, mask: i64, reset: bool) -> Result<()> {
        self.tx.execute(
            "UPDATE sources SET restriction_mask = CASE WHEN ?3 THEN ?2 ELSE restriction_mask | ?2 END WHERE id = ?1",
            params![source_id, mask, reset],
        )?;
        Ok(())
    }

    /// Records the `annotator` whose rules the categories of the source's items now come from.
    pub fn set_annotator(&self, source_id: i64, annotator: Option<&str>) -> Result<()> {
        self.tx.execute(
            "UPDATE sources SET annotator = ?2 WHERE id = ?1",
            params![source_id, annotator],
        )?;
        Ok(())
    }

    /// Adds `aliases` to the container of a stored item; the containers they name become one with
    /// it (ADR 0020). An item that is not there changes nothing.
    pub fn add_aliases(&self, source_id: i64, src_item_id: &str, aliases: &[String]) -> Result<()> {
        let container: Option<String> = self
            .tx
            .query_row(
                "SELECT c.src_container_id FROM items i JOIN containers c ON c.id = i.container_id
                 WHERE i.source_id = ?1 AND i.src_item_id = ?2",
                params![source_id, src_item_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(container) = container {
            self.container(source_id, &container, aliases, None)?;
        }
        Ok(())
    }

    /// The container that `id` or one of `aliases` names, with `name` where one is given; a new
    /// one with `id` when none does. The containers they name between them become the one stored
    /// first, and every one of them names it from then on (ADR 0020).
    fn container(
        &self,
        source_id: i64,
        id: &str,
        aliases: &[String],
        name: Option<&str>,
    ) -> Result<i64> {
        let mut named = self.tx.prepare_cached(
            "SELECT id FROM containers WHERE source_id = ?1 AND src_container_id = ?2
             UNION ALL SELECT container_id FROM container_keys WHERE source_id = ?1 AND key = ?2",
        )?;
        let mut found = std::collections::BTreeSet::new();
        let mut unknown = Vec::new();
        for key in std::iter::once(id).chain(aliases.iter().map(String::as_str)) {
            match named
                .query_row(params![source_id, key], |row| row.get::<_, i64>(0))
                .optional()?
            {
                Some(container) => {
                    found.insert(container);
                }
                None => unknown.push(key),
            }
        }
        let mut found = found.into_iter();
        let container = match found.next() {
            Some(first) => {
                for other in found {
                    self.merge_containers(first, other)?;
                }
                // The name is in every chunk's header: a new one chunks the whole container again.
                self.tx.execute(
                    "UPDATE containers SET name = coalesce(?2, name),
                         dirty_from_ms = CASE WHEN ?2 IS NOT NULL AND ?2 IS NOT name
                                              THEN -9223372036854775808 ELSE dirty_from_ms END
                     WHERE id = ?1",
                    params![first, name],
                )?;
                first
            }
            None => {
                // The new container has `id` as its own, wherever else the record names it.
                unknown.retain(|key| *key != id);
                // The cast is needed: `meta.value` is text, which SQLite orders after every integer.
                let container: i64 = self.tx.query_row(
                    "INSERT INTO containers (id, source_id, src_container_id, name)
                     VALUES (max((SELECT coalesce(max(id), ?4) FROM containers),
                                 (SELECT coalesce(max(CAST(value AS INTEGER)), ?4) FROM meta WHERE key = ?5)) + 1,
                             ?1, ?2, ?3)
                     RETURNING id",
                    params![source_id, id, name, self.first_id(), LAST_CONTAINER_ID],
                    |row| row.get(0),
                )?;
                self.set_meta(LAST_CONTAINER_ID, &container.to_string())?;
                container
            }
        };
        let mut add = self.tx.prepare_cached(
            "INSERT INTO container_keys (source_id, key, container_id) VALUES (?1, ?2, ?3)
             ON CONFLICT (source_id, key) DO NOTHING",
        )?;
        for key in unknown {
            add.execute(params![source_id, key, container])?;
        }
        Ok(container)
    }

    /// Gives `into` the items, ids and aliases of `from`, which goes. `into` is chunked again as a
    /// whole: its chunks hold neither the items nor the order they now have.
    fn merge_containers(&self, into: i64, from: i64) -> Result<()> {
        self.tx.execute(
            "UPDATE items SET container_id = ?1 WHERE container_id = ?2",
            [into, from],
        )?;
        self.tx
            .execute("DELETE FROM chunks WHERE container_id = ?1", [from])?;
        self.tx.execute(
            "UPDATE container_keys SET container_id = ?1 WHERE container_id = ?2",
            [into, from],
        )?;
        self.tx.execute(
            "INSERT INTO container_keys (source_id, key, container_id)
             SELECT source_id, src_container_id, ?1 FROM containers WHERE id = ?2",
            [into, from],
        )?;
        self.tx.execute(
            "UPDATE containers SET dirty_from_ms = -9223372036854775808,
                 last_ts_ms = (SELECT max(last_ts_ms) FROM containers WHERE id IN (?1, ?2))
             WHERE id = ?1",
            [into, from],
        )?;
        self.tx
            .execute("DELETE FROM containers WHERE id = ?1", [from])?;
        Ok(())
    }

    /// Gives a stored item the category `class/name`, or none. Returns whether that changed it; a
    /// changed item marks its container for chunking. An item that is not there changes nothing.
    pub fn set_category(
        &self,
        source_id: i64,
        src_item_id: &str,
        category: Option<&str>,
    ) -> Result<bool> {
        let (class, name) = category_columns(category);
        let changed = self
            .tx
            .query_row(
                "UPDATE items SET category = ?3, category_name = ?4
                 WHERE source_id = ?1 AND src_item_id = ?2 AND deleted_at IS NULL
                   AND (category IS NOT ?3 OR category_name IS NOT ?4)
                 RETURNING container_id, ts_ms",
                params![source_id, src_item_id, class, name],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        match changed {
            Some((container, ts_ms)) => {
                self.touch_container(container, ts_ms)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// The stored items of a source as the records its plugin wrote, in the order of their row ids,
    /// from the one after `after` on. The page ends before the item that takes the serialized
    /// records past `max_bytes`, and holds at least one item. Deleted and removed items are left out.
    pub fn stored_items(
        &self,
        source_id: i64,
        after: i64,
        max_bytes: usize,
    ) -> Result<Vec<(i64, StoredItem)>> {
        let mut select = self.tx.prepare_cached(STORED_ITEMS)?;
        let mut recipients = self.tx.prepare_cached(
            "SELECT role, name, address FROM item_recipients WHERE item_id = ?1 ORDER BY pos",
        )?;
        let mut restrictions = self
            .tx
            .prepare_cached("SELECT name FROM restrictions WHERE (?1 >> id) & 1 ORDER BY id")?;
        let mut rows = select.query(params![source_id, after])?;
        let mut page = Vec::new();
        let mut bytes = 0usize;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let ts = jiff::Timestamp::from_millisecond(row.get(6)?)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            let extra: Option<String> = row.get(11)?;
            let item = StoredItem {
                id: row.get(1)?,
                reference: None,
                container: msgarc_protocol::Container {
                    id: row.get(2)?,
                    aliases: Vec::new(),
                    name: row.get(3)?,
                },
                sender: msgarc_protocol::Sender {
                    id: row.get(4)?,
                    name: row.get(5)?,
                },
                ts: ts.to_string(),
                seq: row.get(7)?,
                title: row.get(8)?,
                text: row.get(9)?,
                reply_to: row.get(10)?,
                attachments: self
                    .attachments(id)?
                    .into_iter()
                    .map(|(attachment, _)| attachment)
                    .collect(),
                recipients: recipients
                    .query_map([id], |row| {
                        Ok(msgarc_protocol::Recipient {
                            role: match row.get::<_, String>(0)?.as_str() {
                                "cc" => msgarc_protocol::Role::Cc,
                                _ => msgarc_protocol::Role::To,
                            },
                            name: row.get(1)?,
                            address: row.get(2)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?,
                folder: row.get(12)?,
                // The host wrote this text from a JSON value.
                extra: extra.and_then(|text| serde_json::from_str(&text).ok()),
                restrictions: restrictions
                    .query_map([row.get::<_, i64>(13)?], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?,
                category: row.get(14)?,
                edited_ts: None,
                reactions: None,
            };
            let size = serde_json::to_string(&item)
                .expect("an item has only string keys")
                .len();
            if !page.is_empty() && bytes.saturating_add(size) > max_bytes {
                break;
            }
            bytes = bytes.saturating_add(size);
            page.push((id, item));
        }
        Ok(page)
    }

    pub fn set_cursor(&self, source_id: i64, cursor: &str) -> Result<()> {
        self.tx.execute(
            "UPDATE sources SET cursor = ?2 WHERE id = ?1",
            params![source_id, cursor],
        )?;
        Ok(())
    }

    /// Stores an item under `(source_id, src_item_id)`.
    ///
    /// An item whose content hash is unchanged keeps every stored field; restrictions are only added unless
    /// `reset_restrictions` is set. A changed or revived item is overwritten and becomes due for re-indexing.
    pub fn upsert_item(
        &self,
        source_id: i64,
        item: &NewItem,
        now_ms: i64,
        reset_restrictions: bool,
    ) -> Result<Upsert> {
        let container = self.container(
            source_id,
            &item.container_id,
            &item.container_aliases,
            item.container_name.as_deref(),
        )?;
        let hash = content_hash(
            item.title.as_deref(),
            &item.text,
            &item.recipients,
            item.folder.as_deref(),
        );
        let stored = self
            .tx
            .query_row(
                "SELECT id, content_hash, restriction_mask, deleted_at IS NOT NULL, container_id, ts_ms,
                        removed_at IS NOT NULL, category || '/' || category_name
                 FROM items WHERE source_id = ?1 AND src_item_id = ?2",
                params![source_id, item.src_item_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, bool>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, bool>(6)?,
                        row.get::<_, Option<String>>(7)?,
                    ))
                },
            )
            .optional()?;

        let (class, name) = category_columns(item.category.as_deref());
        // The index of a cold source keeps neither the text nor what the plugin adds.
        let (text, extra) = match self.cold {
            Some(_) => ("", None),
            None => (item.text.as_str(), item.extra.as_deref()),
        };
        let Some((id, old_hash, old_mask, deleted, old_container, old_ts, removed, old_category)) =
            stored
        else {
            self.tx.execute(
                "INSERT INTO items (source_id, container_id, src_item_id, sender_id, sender_name, ts_ms, seq, title,
                                    text, reply_to, extra, content_hash, ingested_at, restriction_mask, folder,
                                    category, category_name, id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                         (SELECT coalesce(max(id), ?18) + 1 FROM items))",
                params![
                    source_id,
                    container,
                    item.src_item_id,
                    item.sender_id,
                    item.sender_name,
                    item.ts_ms,
                    item.seq,
                    item.title,
                    text,
                    item.reply_to,
                    extra,
                    hash.as_slice(),
                    now_ms,
                    item.restriction_mask,
                    item.folder,
                    class,
                    name,
                    self.first_id()
                ],
            )?;
            let id = self.tx.last_insert_rowid();
            self.write_recipients(id, &item.recipients)?;
            self.amend(id, item, now_ms)?;
            let attachments: Vec<_> = item
                .attachments
                .iter()
                .map(|attachment| (attachment.clone(), None))
                .collect();
            self.write_attachments(id, &attachments)?;
            self.touch_container(container, item.ts_ms)?;
            return Ok(Upsert::Inserted);
        };

        if removed {
            // The plugin may have kept the originals of this mail again; they go, as the item did.
            for attachment in &item.attachments {
                if let (Some(msgarc_protocol::Stored::Owned), Some(hash)) =
                    (attachment.stored, &attachment.hash)
                {
                    self.queue_discard(source_id, hash)?;
                }
            }
            return Ok(Upsert::Removed);
        }
        let mask = if reset_restrictions {
            item.restriction_mask
        } else {
            old_mask | item.restriction_mask
        };
        if deleted || old_hash != hash {
            self.tx.execute(
                "UPDATE items SET container_id = ?2, sender_id = ?3, sender_name = ?4, ts_ms = ?5, seq = ?6, title = ?7,
                                  text = ?8, reply_to = ?9, extra = ?10, content_hash = ?11,
                                  restriction_mask = ?12, folder = ?13, category = ?14, category_name = ?15,
                                  deleted_at = NULL, fts_version = NULL
                 WHERE id = ?1",
                params![
                    id,
                    container,
                    item.sender_id,
                    item.sender_name,
                    item.ts_ms,
                    item.seq,
                    item.title,
                    text,
                    item.reply_to,
                    extra,
                    hash.as_slice(),
                    mask,
                    item.folder,
                    class,
                    name
                ],
            )?;
            self.write_recipients(id, &item.recipients)?;
            self.settle_attachments(source_id, id, &item.attachments)?;
            self.amend(id, item, now_ms)?;
            // Chunks around the old position are stale as well as those around the new one.
            self.touch_container(old_container, old_ts)?;
            self.touch_container(container, item.ts_ms)?;
            Ok(Upsert::Updated)
        } else {
            // No chunk holds an attachment, so a new list leaves the chunks alone.
            let reattached = self.settle_attachments(source_id, id, &item.attachments)?;
            let restricted = mask != old_mask;
            let recategorized = old_category != item.category;
            let amended = self.amend(id, item, now_ms)?;
            if restricted || recategorized {
                self.tx.execute(
                    "UPDATE items SET restriction_mask = ?2, category = ?3, category_name = ?4 WHERE id = ?1",
                    params![id, mask, class, name],
                )?;
                // Chunks end where restrictions or the category change.
                self.touch_container(old_container, old_ts)?;
            }
            if recategorized {
                Ok(Upsert::Recategorized)
            } else if restricted {
                Ok(Upsert::Restricted)
            } else if reattached {
                Ok(Upsert::Reattached)
            } else if amended {
                Ok(Upsert::Amended)
            } else {
                Ok(Upsert::Unchanged)
            }
        }
    }

    /// The id that the first item and the first container come after.
    fn first_id(&self) -> i64 {
        self.cold.unwrap_or(0) * crate::cold::ID_SPAN
    }

    /// Keeps `item.reference` as a place of the stored item's text, and drops the places of another
    /// text. Returns the id of the item when its index row is due under `version`. For the index of
    /// a cold source.
    pub fn keep_ref(&self, source_id: i64, item: &NewItem, version: i64) -> Result<Option<i64>> {
        let (id, indexed): (i64, Option<i64>) = self.tx.query_row(
            "SELECT id, fts_version FROM items WHERE source_id = ?1 AND src_item_id = ?2",
            params![source_id, item.src_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let hash = blake3::hash(item.text.as_bytes());
        self.tx
            .prepare_cached("DELETE FROM item_refs WHERE item_id = ?1 AND text_hash IS NOT ?2")?
            .execute(params![id, hash.as_bytes()])?;
        self.tx
            .prepare_cached(
                "INSERT INTO item_refs (item_id, ref, text_hash) VALUES (?1, ?2, ?3)
                 ON CONFLICT (item_id, ref) DO NOTHING",
            )?
            .execute(params![id, item.reference, hash.as_bytes()])?;
        self.tx
            .prepare_cached(
                "DELETE FROM item_refs WHERE item_id = ?1 AND id NOT IN
                     (SELECT id FROM item_refs WHERE item_id = ?1 ORDER BY id DESC LIMIT ?2)",
            )?
            .execute([id, MAX_REFS])?;
        Ok((indexed != Some(version)).then_some(id))
    }

    /// Forgets the cursor of the source, so that the next fetch reads it from the start.
    pub fn clear_cursor(&self, source_id: i64) -> Result<()> {
        self.tx.execute(
            "UPDATE sources SET cursor = NULL WHERE id = ?1",
            [source_id],
        )?;
        Ok(())
    }

    /// Stores the edit time and the reactions of `item` where it states them. A reaction stated
    /// again keeps its `observed_ms`, a new one takes `now_ms`, and one no longer stated goes; of
    /// one key and one person, the last counts. Returns whether anything changed.
    fn amend(&self, id: i64, item: &NewItem, now_ms: i64) -> Result<bool> {
        let mut changed = self
            .tx
            .prepare_cached("UPDATE items SET edited_ms = ?2 WHERE id = ?1 AND ?2 IS NOT NULL AND edited_ms IS NOT ?2")?
            .execute(params![id, item.edited_ms])?;
        let Some(reactions) = &item.reactions else {
            return Ok(changed > 0);
        };
        let mut upsert = self.tx.prepare_cached(
            "INSERT INTO item_reactions (item_id, key, who, sender_id, sender_name, ts_ms, observed_ms, pos)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (item_id, key, who) DO UPDATE SET
                 sender_id = excluded.sender_id, sender_name = excluded.sender_name, ts_ms = excluded.ts_ms,
                 pos = excluded.pos
             WHERE sender_id IS NOT excluded.sender_id OR sender_name IS NOT excluded.sender_name
                   OR ts_ms IS NOT excluded.ts_ms OR pos IS NOT excluded.pos",
        )?;
        let mut stated = Vec::with_capacity(reactions.len());
        for (pos, reaction) in reactions.iter().enumerate() {
            // The CHECK of the table refuses a reaction with neither.
            let who = match (&reaction.sender_id, &reaction.sender_name) {
                (Some(id), _) => format!("i{id}"),
                (None, name) => format!("n{}", name.as_deref().unwrap_or_default()),
            };
            changed += upsert.execute(params![
                id,
                reaction.key,
                who,
                reaction.sender_id,
                reaction.sender_name,
                reaction.ts_ms,
                now_ms,
                pos as i64
            ])?;
            stated.push((reaction.key.as_str(), who));
        }
        changed += self
            .tx
            .prepare_cached(
                // json_each has a column `key` of its own.
                "DELETE FROM item_reactions WHERE item_id = ?1 AND NOT EXISTS
                     (SELECT 1 FROM json_each(?2) s
                      WHERE s.value ->> 0 = item_reactions.key AND s.value ->> 1 = item_reactions.who)",
            )?
            .execute(params![
                id,
                serde_json::to_string(&stated).expect("strings serialize")
            ])?;
        Ok(changed > 0)
    }

    /// Replaces the recipients of an item.
    fn write_recipients(&self, item: i64, recipients: &[msgarc_protocol::Recipient]) -> Result<()> {
        self.tx
            .execute("DELETE FROM item_recipients WHERE item_id = ?1", [item])?;
        let mut insert = self.tx.prepare_cached(
            "INSERT INTO item_recipients (item_id, pos, role, name, address) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (pos, recipient) in recipients.iter().enumerate() {
            insert.execute(params![
                item,
                pos as i64,
                recipient.role.as_str(),
                recipient.name,
                recipient.address
            ])?;
        }
        Ok(())
    }

    /// Replaces the attachments of an item. Each comes with the removal the user made of its
    /// original, if any: when and why.
    fn write_attachments(
        &self,
        item: i64,
        attachments: &[(msgarc_protocol::Attachment, Option<Mark>)],
    ) -> Result<()> {
        self.tx
            .execute("DELETE FROM item_attachments WHERE item_id = ?1", [item])?;
        let mut insert = self.tx.prepare_cached(
            "INSERT INTO item_attachments (item_id, pos, name, mime, size, inline, content_id, stored, ref, hash,
                                           removed_at, removed_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;
        for (pos, (attachment, mark)) in attachments.iter().enumerate() {
            insert.execute(params![
                item,
                pos as i64,
                attachment.name,
                attachment.mime,
                attachment.size.map(|size| size as i64),
                attachment.inline,
                attachment.content_id,
                attachment.stored.map(msgarc_protocol::Stored::as_str),
                attachment.reference,
                attachment.hash,
                mark.as_ref().map(|mark| mark.0),
                mark.as_ref().and_then(|mark| mark.1.as_deref())
            ])?;
        }
        Ok(())
    }

    fn attachments(&self, item: i64) -> Result<Vec<(msgarc_protocol::Attachment, Option<Mark>)>> {
        let mut select = self.tx.prepare_cached(
            "SELECT name, mime, size, inline, content_id, stored, ref, hash, removed_at, removed_reason
             FROM item_attachments WHERE item_id = ?1 ORDER BY pos",
        )?;
        let rows = select.query_map([item], |row| {
            let attachment = msgarc_protocol::Attachment {
                name: row.get(0)?,
                mime: row.get(1)?,
                size: row.get::<_, Option<i64>>(2)?.map(|size| size as u64),
                inline: row.get(3)?,
                content_id: row.get(4)?,
                stored: match row.get::<_, Option<String>>(5)?.as_deref() {
                    Some("owned") => Some(msgarc_protocol::Stored::Owned),
                    Some(_) => Some(msgarc_protocol::Stored::Referenced),
                    None => None,
                },
                reference: row.get(6)?,
                hash: row.get(7)?,
            };
            let mark = row
                .get::<_, Option<i64>>(8)?
                .map(|at| Ok::<_, rusqlite::Error>((at, row.get(9)?)))
                .transpose()?;
            Ok((attachment, mark))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Stores the attachments an existing item arrived with, and returns whether they changed.
    /// An original that the user removed stays removed: its attachment is stored without `stored`
    /// and `ref`, and a copy the plugin kept again goes back on the list to discard. An item whose
    /// attachment names changed is due for re-indexing, since the index holds them.
    fn settle_attachments(
        &self,
        source_id: i64,
        item: i64,
        incoming: &[msgarc_protocol::Attachment],
    ) -> Result<bool> {
        let stored = self.attachments(item)?;
        let mut settled = Vec::with_capacity(incoming.len());
        let mut kept_again = Vec::new();
        for attachment in incoming {
            // The same file by its hash; a removed one that had none, by its name.
            let mark = stored.iter().find_map(|(old, mark)| {
                let same = match (&old.hash, &attachment.hash) {
                    (Some(old), Some(new)) => old == new,
                    (None, _) => old.name == attachment.name,
                    (Some(_), None) => false,
                };
                mark.clone().filter(|_| same)
            });
            match mark {
                Some(mark) => {
                    if attachment.stored == Some(msgarc_protocol::Stored::Owned) {
                        kept_again.extend(attachment.hash.clone());
                    }
                    let removed = msgarc_protocol::Attachment {
                        stored: None,
                        reference: None,
                        ..attachment.clone()
                    };
                    settled.push((removed, Some(mark)));
                }
                None => settled.push((attachment.clone(), None)),
            }
        }
        let changed = settled != stored;
        if changed {
            self.write_attachments(item, &settled)?;
        }
        let names = |list: &[(msgarc_protocol::Attachment, Option<Mark>)]| {
            list.iter()
                .map(|(attachment, _)| attachment.name.clone())
                .collect::<Vec<_>>()
        };
        if names(&settled) != names(&stored) {
            self.tx
                .execute("UPDATE items SET fts_version = NULL WHERE id = ?1", [item])?;
        }
        for hash in kept_again {
            self.queue_discard(source_id, &hash)?;
        }
        Ok(changed)
    }

    /// Raises `last_ts_ms` and lowers `dirty_from_ms` of a container to include `ts_ms`.
    fn touch_container(&self, container: i64, ts_ms: i64) -> Result<()> {
        self.tx.execute(
            "UPDATE containers SET last_ts_ms = max(coalesce(last_ts_ms, ?2), ?2),
                                   dirty_from_ms = min(coalesce(dirty_from_ms, ?2), ?2)
             WHERE id = ?1",
            params![container, ts_ms],
        )?;
        Ok(())
    }

    /// Removes the items `ids` for good: their text, title, sender, recipients and attachments go,
    /// and what stays tells the item apart when its source sends it again. An id that names no item,
    /// or one already removed, is passed over.
    pub fn remove_items(&self, ids: &[i64], now_ms: i64, reason: &str) -> Result<Removal> {
        let mut removal = Removal::default();
        let mut owned = Vec::new();
        for id in ids {
            let found = self
                .tx
                .query_row(
                    "SELECT source_id, container_id, ts_ms FROM items WHERE id = ?1 AND removed_at IS NULL",
                    [id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
                )
                .optional()?;
            let Some((source, container, ts_ms)) = found else {
                continue;
            };
            for (attachment, _) in self.attachments(*id)? {
                removal.attachments += 1;
                match (attachment.stored, attachment.hash) {
                    (Some(msgarc_protocol::Stored::Owned), Some(hash)) => {
                        owned.push((source, hash, attachment.size.unwrap_or(0) as i64))
                    }
                    (Some(_), _) => removal.referenced += 1,
                    (None, _) => {}
                }
            }
            self.tx
                .execute("DELETE FROM item_attachments WHERE item_id = ?1", [id])?;
            self.tx
                .execute("DELETE FROM item_recipients WHERE item_id = ?1", [id])?;
            self.tx
                .execute("DELETE FROM item_reactions WHERE item_id = ?1", [id])?;
            self.tx.execute(
                "UPDATE items SET text = '', title = NULL, sender_id = NULL, sender_name = NULL, reply_to = NULL,
                                  extra = NULL, folder = NULL, category = NULL, category_name = NULL, edited_ms = NULL,
                                  content_hash = x'',
                                  deleted_at = coalesce(deleted_at, ?2), removed_at = ?2, removed_reason = ?3,
                                  fts_version = NULL
                 WHERE id = ?1",
                params![id, now_ms, reason],
            )?;
            self.touch_container(container, ts_ms)?;
            removal.items += 1;
        }
        self.settle_owned(owned, &mut removal)?;
        Ok(removal)
    }

    /// Removes the originals of the attachments `(item, pos)`. Their rows stay, without `stored` and
    /// `ref`. One that has no original, or whose original was removed before, is passed over.
    pub fn remove_attachments(
        &self,
        keys: &[(i64, i64)],
        now_ms: i64,
        reason: &str,
    ) -> Result<Removal> {
        let mut removal = Removal::default();
        let mut owned = Vec::new();
        for (item, pos) in keys {
            let found = self
                .tx
                .query_row(
                    "SELECT a.stored, a.hash, a.size, i.source_id
                     FROM item_attachments a JOIN items i ON i.id = a.item_id
                     WHERE a.item_id = ?1 AND a.pos = ?2 AND a.stored IS NOT NULL",
                    params![item, pos],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()?;
            let Some((stored, hash, size, source)) = found else {
                continue;
            };
            self.tx.execute(
                "UPDATE item_attachments SET stored = NULL, ref = NULL, removed_at = ?3, removed_reason = ?4
                 WHERE item_id = ?1 AND pos = ?2",
                params![item, pos, now_ms, reason],
            )?;
            removal.attachments += 1;
            match hash {
                Some(hash) if stored == "owned" => owned.push((source, hash, size.unwrap_or(0))),
                _ => removal.referenced += 1,
            }
        }
        self.settle_owned(owned, &mut removal)?;
        Ok(removal)
    }

    /// Counts each owned original that lost an attachment: still needed by another one, or queued
    /// for its plugin. `owned` holds source, hash and size.
    fn settle_owned(&self, owned: Vec<(i64, String, i64)>, removal: &mut Removal) -> Result<()> {
        for (source, hash, size) in owned {
            if self.needed(source, &hash)? {
                removal.shared += 1;
            } else if self.queue_discard(source, &hash)? {
                removal.originals += 1;
                removal.bytes = removal.bytes.saturating_add(size);
            }
        }
        Ok(())
    }

    /// Whether an attachment of the source still has this owned original. An item deleted at the
    /// source counts: it comes back when the source sends it again.
    fn needed(&self, source_id: i64, hash: &str) -> Result<bool> {
        Ok(self.tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM item_attachments a JOIN items i ON i.id = a.item_id
                            WHERE i.source_id = ?1 AND a.hash = ?2 AND a.stored = 'owned')",
            params![source_id, hash],
            |row| row.get(0),
        )?)
    }

    /// Puts an owned original that nothing needs on the list for its plugin. Returns whether it
    /// was added: false when it is needed or already listed.
    fn queue_discard(&self, source_id: i64, hash: &str) -> Result<bool> {
        if self.needed(source_id, hash)? {
            return Ok(false);
        }
        let added = self.tx.execute(
            "INSERT OR IGNORE INTO discards (source_id, hash) VALUES (?1, ?2)",
            params![source_id, hash],
        )?;
        Ok(added == 1)
    }

    /// Takes these hashes of a source off the list of originals to discard.
    pub fn forget_discards(&self, source_id: i64, hashes: &[String]) -> Result<()> {
        let mut delete = self
            .tx
            .prepare_cached("DELETE FROM discards WHERE source_id = ?1 AND hash = ?2")?;
        for hash in hashes {
            delete.execute(params![source_id, hash])?;
        }
        Ok(())
    }

    /// Takes off the list the originals of a source that an attachment needs again.
    pub fn keep_needed_discards(&self, source_id: i64) -> Result<()> {
        self.tx.execute(
            "DELETE FROM discards WHERE source_id = ?1 AND EXISTS (
                 SELECT 1 FROM item_attachments a JOIN items i ON i.id = a.item_id
                 WHERE i.source_id = discards.source_id AND a.hash = discards.hash AND a.stored = 'owned')",
            [source_id],
        )?;
        Ok(())
    }

    /// Marks an item as deleted at the origin. Returns false when there is no such live item. In the
    /// index of a cold source the item also loses its FTS row and its refs here - no index stage
    /// runs there.
    pub fn delete_item(&self, source_id: i64, src_item_id: &str, now_ms: i64) -> Result<bool> {
        let live = self
            .tx
            .query_row(
                "SELECT id, container_id, ts_ms FROM items
                 WHERE source_id = ?1 AND src_item_id = ?2 AND deleted_at IS NULL",
                params![source_id, src_item_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, container, ts_ms)) = live else {
            return Ok(false);
        };
        self.tx.execute(
            "UPDATE items SET deleted_at = ?2, fts_version = NULL WHERE id = ?1",
            params![id, now_ms],
        )?;
        if self.cold.is_some() {
            self.tx
                .execute("DELETE FROM items_fts WHERE rowid = ?1", [id])?;
            self.tx
                .execute("DELETE FROM item_refs WHERE item_id = ?1", [id])?;
        }
        self.touch_container(container, ts_ms)?;
        Ok(true)
    }

    /// Replaces the FTS row of an item and marks the item as indexed with `version`.
    /// `tokens` is the title and body tokens; None for a deleted item, which only loses its FTS row.
    pub fn write_fts(
        &self,
        item_id: i64,
        tokens: Option<(&str, &str)>,
        version: i64,
    ) -> Result<()> {
        self.tx
            .execute("DELETE FROM items_fts WHERE rowid = ?1", [item_id])?;
        if let Some((title, body)) = tokens {
            self.tx.execute(
                "INSERT INTO items_fts (rowid, title, body) VALUES (?1, ?2, ?3)",
                params![item_id, title, body],
            )?;
        }
        self.tx.execute(
            "UPDATE items SET fts_version = ?2 WHERE id = ?1",
            params![item_id, version],
        )?;
        Ok(())
    }

    /// Empties the FTS index and marks every item as not indexed.
    pub fn reset_fts(&self) -> Result<()> {
        self.tx.execute(
            "INSERT INTO items_fts (items_fts) VALUES ('delete-all')",
            [],
        )?;
        self.tx.execute("UPDATE items SET fts_version = NULL", [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

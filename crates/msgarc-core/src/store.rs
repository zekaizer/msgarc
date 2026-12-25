//! The SQLite archive: schema, migrations and queries (`docs/design/storage.md`).
//!
//! `items` is the canonical data. `items_fts` is derived from it and can be rebuilt.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::{Error, Result};

/// Applied in order; the index of the last applied entry plus one is `PRAGMA user_version`.
pub(crate) const MIGRATIONS: &[&str] = &[
    include_str!("store/schema_v1.sql"),
    include_str!("store/schema_v2.sql"),
    include_str!("store/schema_v3.sql"),
    include_str!("store/schema_v4.sql"),
    include_str!("store/schema_v5.sql"),
    include_str!("store/schema_v6.sql"),
    include_str!("store/schema_v7.sql"),
    include_str!("store/schema_v8.sql"),
    include_str!("store/schema_v9.sql"),
    include_str!("store/schema_v10.sql"),
    include_str!("store/schema_v11.sql"),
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
mod tests {
    use super::*;

    fn item(id: &str, ts_ms: i64, text: &str) -> NewItem {
        NewItem {
            container_aliases: Vec::new(),
            reference: None,
            src_item_id: id.to_string(),
            container_id: "room-1".to_string(),
            container_name: Some("가족방".to_string()),
            sender_id: Some("u1".to_string()),
            sender_name: "홍길동".to_string(),
            ts_ms,
            seq: None,
            title: None,
            text: text.to_string(),
            reply_to: None,
            attachments: vec![],
            extra: None,
            recipients: vec![],
            folder: None,
            restriction_mask: 0,
            category: None,
            edited_ms: None,
            reactions: None,
        }
    }

    fn store_with_source() -> (Store, i64) {
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "jsonl", 1)
            .unwrap();
        (store, source.id)
    }

    fn one<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
        store.conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn a_new_archive_has_the_schema_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
            assert_eq!(one::<String>(&store, "PRAGMA journal_mode"), "wal");
            assert_eq!(one::<i64>(&store, "PRAGMA foreign_keys"), 1);
            let tables: i64 = one(
                &store,
                "SELECT count(*) FROM sqlite_master WHERE name IN ('meta','restrictions','sources','containers','items',
                 'items_fts','chunks','chunk_items','vecs','job_runs','schedule_state','v_items')",
            );
            assert_eq!(tables, 12);
            store.create_source("s", "chat", "p", 1).unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.source("s").unwrap().unwrap().kind, "chat");
        assert_eq!(store.source("missing").unwrap(), None);
    }

    #[test]
    fn an_archive_from_a_newer_build_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        Store::open(&path)
            .unwrap()
            .conn
            .pragma_update(None, "user_version", 99)
            .unwrap();
        assert!(matches!(Store::open(&path), Err(Error::Config(_))));
    }

    #[test]
    fn exclusive_mode_uses_no_shared_memory_file_and_locks_others_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let store = Store::open_with(&path, true).unwrap();
        store.create_source("s", "chat", "p", 1).unwrap();
        assert!(dir.path().join("archive.db-wal").exists());
        assert!(!dir.path().join("archive.db-shm").exists());
        let second = Connection::open(&path).unwrap();
        second.busy_timeout(std::time::Duration::ZERO).unwrap();
        assert!(
            second
                .query_row("SELECT count(*) FROM sources", [], |row| row
                    .get::<_, i64>(0))
                .is_err()
        );
    }

    #[test]
    fn an_item_is_stored_once_with_its_fields() {
        let (store, source) = store_with_source();
        let mut new = item("m1", 1_000, "주간회의 자료 공유합니다");
        new.seq = Some(3);
        new.reply_to = Some("m0".to_string());
        new.attachments = vec![msgarc_protocol::Attachment {
            name: "a.pdf".to_string(),
            ..Default::default()
        }];
        new.extra = Some(r#"{"k":1}"#.to_string());

        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &new, 50, false).unwrap(),
            Upsert::Inserted
        );
        assert_eq!(
            tx.upsert_item(source, &new, 60, false).unwrap(),
            Upsert::Unchanged
        );
        tx.commit().unwrap();

        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 1);
        let row = store
            .conn
            .query_row(
                "SELECT s.kind, c.src_container_id, c.name, i.sender_id, i.sender_name, i.ts_ms, i.seq, i.text,
                        i.reply_to, (SELECT group_concat(name) FROM item_attachments WHERE item_id = i.id), i.extra,
                        i.ingested_at, i.fts_version, c.last_ts_ms, c.dirty_from_ms,
                        i.content_hash
                 FROM items i JOIN containers c ON c.id = i.container_id JOIN sources s ON s.id = i.source_id",
                [],
                |r| {
                    Ok((
                        (r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?),
                        (r.get::<_, String>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?, r.get::<_, String>(7)?),
                        (r.get::<_, String>(8)?, r.get::<_, String>(9)?, r.get::<_, String>(10)?, r.get::<_, i64>(11)?),
                        (r.get::<_, Option<i64>>(12)?, r.get::<_, i64>(13)?, r.get::<_, i64>(14)?, r.get::<_, Vec<u8>>(15)?),
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            row.0,
            ("chat".into(), "room-1".into(), "가족방".into(), "u1".into())
        );
        assert_eq!(
            row.1,
            ("홍길동".into(), 1_000, 3, "주간회의 자료 공유합니다".into())
        );
        assert_eq!(
            row.2,
            ("m0".into(), "a.pdf".into(), r#"{"k":1}"#.into(), 50)
        );
        assert_eq!(
            row.3,
            (
                None,
                1_000,
                1_000,
                content_hash(None, "주간회의 자료 공유합니다", &[], None).to_vec()
            )
        );
        assert_eq!(
            one::<String>(&store, "SELECT text FROM v_items"),
            "주간회의 자료 공유합니다"
        );
    }

    #[test]
    fn the_same_id_in_two_sources_is_two_items() {
        let (store, first) = store_with_source();
        let second = store
            .create_source("chat-other", "chat", "jsonl", 1)
            .unwrap()
            .id;
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(first, &item("m1", 1, "a"), 1, false)
                .unwrap(),
            Upsert::Inserted
        );
        assert_eq!(
            tx.upsert_item(second, &item("m1", 1, "a"), 1, false)
                .unwrap(),
            Upsert::Inserted
        );
        tx.commit().unwrap();
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 2);
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM containers"), 2);
    }

    #[test]
    fn an_edit_overwrites_and_requests_reindexing() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 5_000, "old"), 1, false)
            .unwrap();
        tx.upsert_item(source, &item("m2", 9_000, "later"), 1, false)
            .unwrap();
        tx.write_fts(1, Some(("", "old")), 1).unwrap();
        tx.tx
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();
        assert_eq!(
            tx.upsert_item(source, &item("m1", 5_000, "new"), 2, false)
                .unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();

        assert_eq!(
            one::<String>(&store, "SELECT text FROM items WHERE src_item_id = 'm1'"),
            "new"
        );
        assert_eq!(
            one::<Option<i64>>(
                &store,
                "SELECT fts_version FROM items WHERE src_item_id = 'm1'"
            ),
            None
        );
        assert_eq!(
            one::<i64>(&store, "SELECT dirty_from_ms FROM containers"),
            5_000
        );
        assert_eq!(
            one::<i64>(&store, "SELECT last_ts_ms FROM containers"),
            9_000,
            "last_ts_ms is only raised"
        );
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 2);
    }

    fn reaction(
        key: &str,
        id: Option<&str>,
        name: Option<&str>,
        ts_ms: Option<i64>,
    ) -> NewReaction {
        NewReaction {
            key: key.to_string(),
            sender_id: id.map(str::to_string),
            sender_name: name.map(str::to_string),
            ts_ms,
        }
    }

    /// `(key, who, sender_name, ts_ms, observed_ms)`.
    type ReactionRow = (String, String, Option<String>, Option<i64>, i64);

    /// Every reaction, in key order.
    fn reactions_of(store: &Store) -> Vec<ReactionRow> {
        let mut statement = store
            .conn
            .prepare("SELECT key, who, sender_name, ts_ms, observed_ms FROM item_reactions ORDER BY key, who")
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// Marks every item indexed and every container chunked, so that a test sees what an upsert asks for.
    fn settled(tx: &Tx<'_>) {
        tx.tx
            .execute_batch(
                "UPDATE items SET fts_version = 1; UPDATE containers SET dirty_from_ms = NULL;",
            )
            .unwrap();
    }

    fn asks_nothing_again(tx: &Tx<'_>) {
        let (indexed, chunked): (Option<i64>, Option<i64>) = tx
            .tx
            .query_row(
                "SELECT (SELECT min(fts_version) FROM items), (SELECT min(dirty_from_ms) FROM containers)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((indexed, chunked), (Some(1), None));
    }

    #[test]
    fn r52_reactions_are_kept_when_not_stated_and_replaced_when_stated() {
        let (store, source) = store_with_source();
        let mut message = item("m1", 5_000, "내일 10시 괜찮을까요?");
        message.reactions = Some(vec![
            reaction("ok", Some("u7"), Some("김서연"), None),
            reaction("like", None, Some("이도윤"), Some(5_500)),
        ]);
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &message, 10, false).unwrap(),
            Upsert::Inserted
        );
        settled(&tx);
        let first = vec![
            (
                "like".to_string(),
                "n이도윤".to_string(),
                Some("이도윤".to_string()),
                Some(5_500),
                10,
            ),
            (
                "ok".to_string(),
                "iu7".to_string(),
                Some("김서연".to_string()),
                None,
                10,
            ),
        ];
        tx.commit().unwrap();
        assert_eq!(reactions_of(&store), first);

        let tx = store.begin().unwrap();
        message.reactions = None;
        assert_eq!(
            tx.upsert_item(source, &message, 20, false).unwrap(),
            Upsert::Unchanged
        );
        tx.commit().unwrap();
        assert_eq!(
            reactions_of(&store),
            first,
            "not known: the stored ones stay"
        );

        let tx = store.begin().unwrap();
        // The same person renamed keeps the reaction, and its observation, by id.
        message.reactions = Some(vec![
            reaction("ok", Some("u7"), Some("김서연 (영업)"), None),
            reaction("heart", Some("u8"), Some("박지후"), None),
        ]);
        assert_eq!(
            tx.upsert_item(source, &message, 30, false).unwrap(),
            Upsert::Amended
        );
        asks_nothing_again(&tx);
        tx.commit().unwrap();
        assert_eq!(
            reactions_of(&store),
            [
                (
                    "heart".to_string(),
                    "iu8".to_string(),
                    Some("박지후".to_string()),
                    None,
                    30
                ),
                (
                    "ok".to_string(),
                    "iu7".to_string(),
                    Some("김서연 (영업)".to_string()),
                    None,
                    10
                ),
            ]
        );

        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &message, 40, false).unwrap(),
            Upsert::Unchanged
        );
        message.reactions = Some(vec![]);
        assert_eq!(
            tx.upsert_item(source, &message, 50, false).unwrap(),
            Upsert::Amended
        );
        tx.commit().unwrap();
        assert_eq!(reactions_of(&store), []);
    }

    #[test]
    fn r52_reactions_keep_the_order_the_record_states_them() {
        let (store, source) = store_with_source();
        let order = |store: &Store| -> Vec<(String, i64)> {
            store
                .conn
                .prepare("SELECT who, pos FROM item_reactions ORDER BY pos")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let mut message = item("m1", 5_000, "회의 끝");
        message.reactions = Some(vec![
            reaction("ok", Some("u7"), None, None),
            reaction("ok", Some("u3"), None, None),
        ]);
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &message, 10, false).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            order(&store),
            [("iu7".to_string(), 0), ("iu3".to_string(), 1)]
        );

        message.reactions.as_mut().unwrap().reverse();
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &message, 20, false).unwrap(),
            Upsert::Amended
        );
        tx.commit().unwrap();
        assert_eq!(
            order(&store),
            [("iu3".to_string(), 0), ("iu7".to_string(), 1)]
        );
    }

    #[test]
    fn r52_the_same_person_with_the_same_key_twice_counts_once() {
        let (store, source) = store_with_source();
        let mut message = item("m1", 5_000, "회의 끝");
        message.reactions = Some(vec![
            reaction("ok", Some("u7"), Some("김서연"), None),
            reaction("ok", Some("u7"), Some("김서연"), Some(5_100)),
            reaction("ok", None, Some("u7"), None),
        ]);
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &message, 10, false).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            reactions_of(&store),
            [
                (
                    "ok".to_string(),
                    "iu7".to_string(),
                    Some("김서연".to_string()),
                    Some(5_100),
                    10
                ),
                (
                    "ok".to_string(),
                    "nu7".to_string(),
                    Some("u7".to_string()),
                    None,
                    10
                ),
            ],
            "an id and a name that read alike are two people"
        );
    }

    #[test]
    fn r52_an_edit_time_is_replaced_when_stated_and_kept_otherwise() {
        let (store, source) = store_with_source();
        let edited = |store: &Store| one::<Option<i64>>(store, "SELECT edited_ms FROM items");
        let mut message = item("m1", 5_000, "first");
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &message, 10, false).unwrap();
        settled(&tx);
        message.edited_ms = Some(6_000);
        assert_eq!(
            tx.upsert_item(source, &message, 20, false).unwrap(),
            Upsert::Amended
        );
        asks_nothing_again(&tx);
        tx.commit().unwrap();
        assert_eq!(edited(&store), Some(6_000));

        let tx = store.begin().unwrap();
        message.edited_ms = None;
        assert_eq!(
            tx.upsert_item(source, &message, 30, false).unwrap(),
            Upsert::Unchanged
        );
        tx.commit().unwrap();
        assert_eq!(edited(&store), Some(6_000));

        let tx = store.begin().unwrap();
        message.text = "second".to_string();
        message.edited_ms = Some(7_000);
        assert_eq!(
            tx.upsert_item(source, &message, 40, false).unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();
        assert_eq!(edited(&store), Some(7_000));
    }

    #[test]
    fn r52_a_changed_text_alone_is_no_edit_time() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 5_000, "first"), 10, false)
            .unwrap();
        tx.upsert_item(source, &item("m1", 5_000, "rendered otherwise"), 20, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT edited_ms FROM items"),
            None
        );
    }

    #[test]
    fn r52_a_removed_item_loses_its_reactions_and_edit_time() {
        let (store, source) = store_with_source();
        let mut message = item("m1", 5_000, "회의 끝");
        message.edited_ms = Some(6_000);
        message.reactions = Some(vec![reaction("ok", Some("u7"), Some("김서연"), None)]);
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &message, 10, false).unwrap();
        let id = tx.tx.last_insert_rowid();
        tx.remove_items(&[id], 20, "test").unwrap();
        assert_eq!(
            tx.upsert_item(source, &message, 30, false).unwrap(),
            Upsert::Removed
        );
        tx.commit().unwrap();
        assert_eq!(reactions_of(&store), []);
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT edited_ms FROM items"),
            None
        );
    }

    #[test]
    fn a_title_change_is_an_edit() {
        let (store, source) = store_with_source();
        let mut mail = item("m1", 1, "body");
        mail.title = Some("first".to_string());
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &mail, 1, false).unwrap();
        mail.title = Some("second".to_string());
        assert_eq!(
            tx.upsert_item(source, &mail, 2, false).unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();
        assert_eq!(one::<String>(&store, "SELECT title FROM items"), "second");
    }

    #[test]
    fn delete_leaves_a_tombstone_and_the_item_can_come_back() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 7_000, "text"), 1, false)
            .unwrap();
        tx.write_fts(1, Some(("", "text")), 1).unwrap();
        tx.tx
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();

        assert!(!tx.delete_item(source, "unknown", 10).unwrap());
        assert!(tx.delete_item(source, "m1", 10).unwrap());
        assert!(
            !tx.delete_item(source, "m1", 11).unwrap(),
            "already deleted"
        );
        tx.commit().unwrap();
        assert_eq!(one::<i64>(&store, "SELECT deleted_at FROM items"), 10);
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
            None
        );
        assert_eq!(
            one::<i64>(&store, "SELECT dirty_from_ms FROM containers"),
            7_000
        );
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM v_items"), 0);

        let tx = store.begin().unwrap();
        tx.write_fts(1, None, 1).unwrap();
        assert_eq!(
            tx.upsert_item(source, &item("m1", 7_000, "text"), 20, false)
                .unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT deleted_at FROM items"),
            None
        );
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
            None
        );
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 1);
    }

    fn kim() -> msgarc_protocol::Recipient {
        msgarc_protocol::Recipient {
            role: msgarc_protocol::Role::To,
            name: Some("Kim".into()),
            address: Some("kim@example.com".into()),
        }
    }

    fn recipients_of(
        store: &Store,
        src_item_id: &str,
    ) -> Vec<(String, Option<String>, Option<String>)> {
        store
            .conn()
            .prepare(
                "SELECT r.role, r.name, r.address FROM item_recipients r JOIN items i ON i.id = r.item_id
                 WHERE i.src_item_id = ?1 ORDER BY r.pos",
            )
            .unwrap()
            .query_map([src_item_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn an_archive_of_schema_1_gains_recipients_and_folders_and_keeps_its_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 1;
                 INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 'work-mail', 'email', 'p', 0);
                 INSERT INTO containers (id, source_id, src_container_id) VALUES (1, 1, 't1');
                 INSERT INTO items (source_id, container_id, src_item_id, ts_ms, text, content_hash, ingested_at)
                 VALUES (1, 1, 'm1', 0, '본문', x'00', 0);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
        assert_eq!(
            one::<Option<String>>(&store, "SELECT folder FROM items WHERE src_item_id = 'm1'"),
            None
        );
        assert_eq!(
            one::<i64>(&store, "SELECT count(*) FROM item_recipients"),
            0
        );
    }

    fn attachment(name: &str) -> msgarc_protocol::Attachment {
        msgarc_protocol::Attachment {
            name: name.to_string(),
            ..Default::default()
        }
    }

    /// name, mime, size, inline, content_id, stored, ref, hash of every attachment, in order.
    #[allow(clippy::type_complexity)]
    fn attachment_rows(
        store: &Store,
    ) -> Vec<(
        String,
        Option<String>,
        Option<i64>,
        bool,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> {
        store
            .conn
            .prepare(
                "SELECT name, mime, size, inline, content_id, stored, ref, hash FROM item_attachments
                 ORDER BY item_id, pos",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn an_archive_of_schema_2_keeps_its_attachments_as_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.execute_batch(MIGRATIONS[1]).unwrap();
            conn.execute_batch(
                r#"PRAGMA user_version = 2;
                 INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 'work-mail', 'email', 'p', 0);
                 INSERT INTO containers (id, source_id, src_container_id) VALUES (1, 1, 't1');
                 INSERT INTO items (source_id, container_id, src_item_id, ts_ms, text, content_hash, ingested_at, attachments)
                 VALUES (1, 1, 'm1', 0, '본문', x'00', 0, '[{"name":"회의록.pdf","mime":"application/pdf","size":1200},{"name":"a.png"}]'),
                        (1, 1, 'm2', 1, '본문', x'00', 0, NULL),
                        (1, 1, 'm3', 2, '본문', x'00', 0, '[{"name":"cut off'),
                        (1, 1, 'm4', 3, '본문', x'00', 0, '{"name":"not a list"}'),
                        (1, 1, 'm5', 4, '본문', x'00', 0, '[{"mime":"no/name"}, 7]');"#,
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
        assert_eq!(
            attachment_rows(&store),
            [
                (
                    "회의록.pdf".to_string(),
                    Some("application/pdf".to_string()),
                    Some(1200),
                    false,
                    None,
                    None,
                    None,
                    None
                ),
                (
                    "a.png".to_string(),
                    None,
                    None,
                    false,
                    None,
                    None,
                    None,
                    None
                ),
                (
                    String::new(),
                    Some("no/name".to_string()),
                    None,
                    false,
                    None,
                    None,
                    None,
                    None
                )
            ],
            "a list that cannot be read is dropped, and the archive still opens"
        );
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 5);
        assert_eq!(
            one::<i64>(
                &store,
                "SELECT count(*) FROM pragma_table_info('items') WHERE name = 'attachments'"
            ),
            0,
            "the JSON column is gone"
        );
    }

    #[test]
    fn attachments_are_rows_that_a_second_ingest_replaces_without_reindexing() {
        let (store, source) = store_with_source();
        let mut mail = item("m1", 5_000, "본문");
        mail.attachments = vec![attachment("plan.pdf"), attachment("logo.png")];
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &mail, 10, false).unwrap();
        tx.commit().unwrap();
        store
            .conn
            .execute("UPDATE items SET fts_version = 1", [])
            .unwrap();
        store
            .conn
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();
        assert_eq!(
            attachment_rows(&store)
                .iter()
                .map(|row| row.0.as_str())
                .collect::<Vec<_>>(),
            ["plan.pdf", "logo.png"]
        );

        let hash = "ab".repeat(32);
        mail.attachments = vec![
            msgarc_protocol::Attachment {
                mime: Some("application/pdf".to_string()),
                size: Some(3),
                stored: Some(msgarc_protocol::Stored::Owned),
                reference: Some(hash.clone()),
                hash: Some(hash.clone()),
                ..attachment("plan.pdf")
            },
            msgarc_protocol::Attachment {
                stored: Some(msgarc_protocol::Stored::Referenced),
                reference: Some("files/logo.png".to_string()),
                inline: true,
                content_id: Some("logo@example.com".to_string()),
                ..attachment("logo.png")
            },
        ];
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &mail, 20, false).unwrap(),
            Upsert::Reattached
        );
        assert_eq!(
            tx.upsert_item(source, &mail, 30, false).unwrap(),
            Upsert::Unchanged
        );
        tx.commit().unwrap();
        assert_eq!(
            attachment_rows(&store),
            [
                (
                    "plan.pdf".to_string(),
                    Some("application/pdf".to_string()),
                    Some(3),
                    false,
                    None,
                    Some("owned".to_string()),
                    Some(hash.clone()),
                    Some(hash)
                ),
                (
                    "logo.png".to_string(),
                    None,
                    None,
                    true,
                    Some("logo@example.com".to_string()),
                    Some("referenced".to_string()),
                    Some("files/logo.png".to_string()),
                    None
                )
            ]
        );
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
            Some(1),
            "the text is as indexed"
        );
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
            None,
            "no chunk holds an attachment"
        );

        mail.attachments.clear();
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &mail, 40, false).unwrap(),
            Upsert::Reattached
        );
        tx.commit().unwrap();
        assert!(attachment_rows(&store).is_empty());
    }

    fn owned(name: &str, bytes: &[u8]) -> msgarc_protocol::Attachment {
        let hash = blake3::hash(bytes).to_hex().to_string();
        msgarc_protocol::Attachment {
            size: Some(bytes.len() as u64),
            stored: Some(msgarc_protocol::Stored::Owned),
            reference: Some(hash.clone()),
            hash: Some(hash),
            ..attachment(name)
        }
    }

    fn referenced(name: &str) -> msgarc_protocol::Attachment {
        msgarc_protocol::Attachment {
            size: Some(500),
            stored: Some(msgarc_protocol::Stored::Referenced),
            reference: Some(format!("files/{name}")),
            ..attachment(name)
        }
    }

    fn mail(id: &str, ts_ms: i64, attachments: Vec<msgarc_protocol::Attachment>) -> NewItem {
        let mut mail = item(id, ts_ms, "광고 본문입니다");
        mail.title = Some("특가 안내".to_string());
        mail.folder = Some("Promotions".to_string());
        mail.recipients = vec![msgarc_protocol::Recipient {
            role: msgarc_protocol::Role::To,
            name: Some("Kim".to_string()),
            address: None,
        }];
        mail.extra = Some(r#"{"headers":"x"}"#.to_string());
        mail.attachments = attachments;
        mail
    }

    fn queued(store: &Store) -> Vec<String> {
        store
            .discards()
            .unwrap()
            .into_iter()
            .map(|(_, source, hash)| format!("{source}:{}", &hash[..4]))
            .collect()
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn a_removed_original_leaves_its_row_and_goes_to_the_plugin_once_nothing_needs_it() {
        let (store, source) = store_with_source();
        let banner = blake3::hash(b"banner").to_hex().to_string();
        let tx = store.begin().unwrap();
        tx.upsert_item(
            source,
            &mail(
                "m1",
                1_000,
                vec![
                    owned("banner.jpg", b"banner"),
                    referenced("price.xlsx"),
                    attachment("old.txt"),
                ],
            ),
            0,
            false,
        )
        .unwrap();
        tx.upsert_item(
            source,
            &mail("m2", 2_000, vec![owned("banner.jpg", b"banner")]),
            0,
            false,
        )
        .unwrap();
        tx.commit().unwrap();

        let tx = store.begin().unwrap();
        let first = tx
            .remove_attachments(&[(1, 0), (1, 1), (1, 2), (1, 9), (7, 0)], 50, "advertising")
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            first,
            Removal {
                items: 0,
                attachments: 2,
                originals: 0,
                bytes: 0,
                shared: 1,
                referenced: 1
            },
            "an attachment without an original and one that does not exist are passed over"
        );
        assert!(queued(&store).is_empty(), "m2 still needs the banner");
        let rows: Vec<(String, Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>)> = store
            .conn
            .prepare("SELECT name, stored, ref, hash, removed_at, removed_reason FROM item_attachments WHERE item_id = 1 ORDER BY pos")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (
                    "banner.jpg".to_string(),
                    None,
                    None,
                    Some(banner.clone()),
                    Some(50),
                    Some("advertising".to_string())
                ),
                (
                    "price.xlsx".to_string(),
                    None,
                    None,
                    None,
                    Some(50),
                    Some("advertising".to_string())
                ),
                ("old.txt".to_string(), None, None, None, None, None)
            ]
        );

        let tx = store.begin().unwrap();
        let second = tx
            .remove_attachments(&[(2, 0), (1, 0)], 60, "advertising")
            .unwrap();
        assert_eq!(
            second,
            Removal {
                attachments: 1,
                originals: 1,
                bytes: 6,
                ..Removal::default()
            }
        );
        assert_eq!(
            tx.remove_attachments(&[(2, 0)], 70, "again").unwrap(),
            Removal::default()
        );
        tx.commit().unwrap();
        assert_eq!(queued(&store), [format!("chat-main:{}", &banner[..4])]);
        assert_eq!(
            one::<i64>(
                &store,
                "SELECT removed_at FROM item_attachments WHERE item_id = 2"
            ),
            60,
            "the first removal stands"
        );

        let tx = store.begin().unwrap();
        tx.forget_discards(source, std::slice::from_ref(&banner))
            .unwrap();
        tx.commit().unwrap();
        assert!(queued(&store).is_empty());

        // The source sends the mail again, and the plugin kept the file once more.
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(
                source,
                &mail("m2", 2_000, vec![owned("banner.jpg", b"banner")]),
                80,
                false
            )
            .unwrap(),
            Upsert::Unchanged
        );
        tx.commit().unwrap();
        assert_eq!(
            one::<Option<String>>(
                &store,
                "SELECT stored FROM item_attachments WHERE item_id = 2"
            ),
            None,
            "the original stays removed"
        );
        assert_eq!(queued(&store), [format!("chat-main:{}", &banner[..4])]);
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn a_removed_item_keeps_only_what_recognizes_it_and_never_comes_back() {
        let (store, source) = store_with_source();
        let other = store.create_source("news", "email", "p", 1).unwrap().id;
        let banner = blake3::hash(b"banner").to_hex().to_string();
        let tx = store.begin().unwrap();
        tx.upsert_item(
            source,
            &mail(
                "m1",
                1_000,
                vec![owned("banner.jpg", b"banner"), referenced("price.xlsx")],
            ),
            0,
            false,
        )
        .unwrap();
        tx.upsert_item(source, &mail("m2", 2_000, vec![]), 0, false)
            .unwrap();
        // The same file in another source is that plugin's own copy.
        tx.upsert_item(
            other,
            &mail("n1", 3_000, vec![owned("banner.jpg", b"banner")]),
            0,
            false,
        )
        .unwrap();
        tx.commit().unwrap();
        store
            .conn
            .execute("UPDATE items SET fts_version = 1", [])
            .unwrap();
        store
            .conn
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();

        let tx = store.begin().unwrap();
        let removal = tx.remove_items(&[1, 99], 50, "advertising").unwrap();
        assert_eq!(
            tx.remove_items(&[1], 60, "again").unwrap(),
            Removal::default()
        );
        tx.commit().unwrap();
        assert_eq!(
            removal,
            Removal {
                items: 1,
                attachments: 2,
                originals: 1,
                bytes: 6,
                shared: 0,
                referenced: 1
            }
        );
        assert_eq!(queued(&store), [format!("chat-main:{}", &banner[..4])]);
        let row: (String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, i64, i64, Option<String>, Option<i64>) = store
            .conn
            .query_row(
                "SELECT text, title, sender_name, sender_id, extra, folder, deleted_at, removed_at, removed_reason, fts_version
                 FROM items WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                String::new(),
                None,
                None,
                None,
                None,
                None,
                50,
                50,
                Some("advertising".to_string()),
                None
            )
        );
        assert_eq!(
            one::<i64>(
                &store,
                "SELECT count(*) FROM item_recipients WHERE item_id = 1"
            ),
            0
        );
        assert_eq!(
            one::<i64>(
                &store,
                "SELECT count(*) FROM item_attachments WHERE item_id = 1"
            ),
            0
        );
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM v_items"), 2);
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers WHERE id = 1"),
            Some(1_000),
            "the chunks around it are stale"
        );
        assert_eq!(
            one::<i64>(
                &store,
                "SELECT count(*) FROM item_attachments WHERE item_id = 3 AND stored = 'owned'"
            ),
            1,
            "the other source keeps its copy"
        );

        let tx = store.begin().unwrap();
        tx.forget_discards(source, std::slice::from_ref(&banner))
            .unwrap();
        assert_eq!(
            tx.upsert_item(
                source,
                &mail("m1", 1_000, vec![owned("banner.jpg", b"banner")]),
                70,
                false
            )
            .unwrap(),
            Upsert::Removed
        );
        assert!(!tx.delete_item(source, "m1", 80).unwrap());
        tx.commit().unwrap();
        assert_eq!(
            one::<String>(&store, "SELECT text FROM items WHERE id = 1"),
            ""
        );
        assert_eq!(
            one::<i64>(
                &store,
                "SELECT count(*) FROM item_attachments WHERE item_id = 1"
            ),
            0
        );
        assert_eq!(
            queued(&store),
            [format!("chat-main:{}", &banner[..4])],
            "what the plugin kept again is discarded again"
        );
    }

    #[test]
    fn a_removed_original_stays_removed_when_the_mail_changes() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        let first = mail(
            "m1",
            1_000,
            vec![owned("a.pdf", b"same"), referenced("b.xlsx")],
        );
        tx.upsert_item(source, &first, 0, false).unwrap();
        tx.remove_attachments(&[(1, 0), (1, 1)], 50, "x").unwrap();
        let mut edited = mail(
            "m1",
            1_000,
            vec![
                owned("a.pdf", b"same"),
                referenced("b.xlsx"),
                owned("new.pdf", b"new"),
            ],
        );
        edited.text = "고친 본문".to_string();
        assert_eq!(
            tx.upsert_item(source, &edited, 60, false).unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();
        let rows: Vec<(String, Option<String>, Option<i64>)> = store
            .conn
            .prepare("SELECT name, stored, removed_at FROM item_attachments ORDER BY pos")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("a.pdf".to_string(), None, Some(50)),
                ("b.xlsx".to_string(), None, Some(50)),
                ("new.pdf".to_string(), Some("owned".to_string()), None)
            ]
        );
        assert_eq!(
            queued(&store).len(),
            1,
            "the copy the plugin kept again goes"
        );
    }

    #[test]
    fn an_original_of_an_item_deleted_at_the_source_is_still_needed() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(
            source,
            &mail("m1", 1_000, vec![owned("a.pdf", b"same")]),
            0,
            false,
        )
        .unwrap();
        tx.upsert_item(
            source,
            &mail("m2", 2_000, vec![owned("a.pdf", b"same")]),
            0,
            false,
        )
        .unwrap();
        tx.delete_item(source, "m2", 10).unwrap();
        let removal = tx.remove_items(&[1], 50, "x").unwrap();
        tx.commit().unwrap();
        assert_eq!(
            (removal.originals, removal.shared),
            (0, 1),
            "m2 may come back"
        );
        assert!(queued(&store).is_empty());
    }

    #[test]
    fn a_mail_keeps_its_recipients_and_folder() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        let mut mail = item("m1", 5_000, "본문");
        mail.recipients = vec![
            kim(),
            msgarc_protocol::Recipient {
                role: msgarc_protocol::Role::Cc,
                name: None,
                address: Some("lee@example.com".into()),
            },
        ];
        mail.folder = Some("Sent".into());
        tx.upsert_item(source, &mail, 1, false).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            recipients_of(&store, "m1"),
            [
                (
                    "to".into(),
                    Some("Kim".into()),
                    Some("kim@example.com".into())
                ),
                ("cc".into(), None, Some("lee@example.com".into()))
            ]
        );
        assert_eq!(
            one::<Option<String>>(&store, "SELECT folder FROM items"),
            Some("Sent".into())
        );
    }

    #[test]
    fn recipients_and_a_folder_that_arrive_later_replace_the_stored_ones() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        let mut mail = item("m1", 5_000, "본문");
        tx.upsert_item(source, &mail, 1, false).unwrap();
        mail.recipients = vec![kim()];
        mail.folder = Some("INBOX".into());
        assert_eq!(
            tx.upsert_item(source, &mail, 2, false).unwrap(),
            Upsert::Updated,
            "an ingest with --full fills mail stored before recipients were fields"
        );
        assert_eq!(
            tx.upsert_item(source, &mail, 3, false).unwrap(),
            Upsert::Unchanged
        );
        mail.recipients.clear();
        assert_eq!(
            tx.upsert_item(source, &mail, 4, false).unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();
        assert!(recipients_of(&store, "m1").is_empty());
        assert_eq!(
            one::<Option<String>>(&store, "SELECT folder FROM items"),
            Some("INBOX".into())
        );
    }

    #[test]
    fn an_item_without_recipients_or_folder_keeps_the_hash_it_had() {
        assert_eq!(
            content_hash(None, "주간회의", &[], None),
            *blake3::hash("\0주간회의".as_bytes()).as_bytes(),
            "a stored chat item is not rewritten by the next ingest"
        );
        assert_ne!(
            content_hash(None, "주간회의", &[kim()], None),
            content_hash(None, "주간회의", &[], None)
        );
        assert_ne!(
            content_hash(None, "주간회의", &[], Some("Sent")),
            content_hash(None, "주간회의", &[], None)
        );
    }

    fn category_of(store: &Store, id: &str) -> (Option<String>, Option<String>) {
        store
            .conn
            .query_row(
                "SELECT category, category_name FROM items WHERE src_item_id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn pair(class: &str, name: &str) -> (Option<String>, Option<String>) {
        (Some(class.to_string()), Some(name.to_string()))
    }

    #[test]
    fn an_item_keeps_its_category_and_the_one_it_arrives_with_next_replaces_it() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        let mut review = item("m1", 5_000, "patch set 2 uploaded");
        review.category = Some("auto/gerrit".to_string());
        assert_eq!(
            tx.upsert_item(source, &review, 1, false).unwrap(),
            Upsert::Inserted
        );
        tx.tx
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();
        tx.tx
            .execute("UPDATE items SET fts_version = 1", [])
            .unwrap();
        assert_eq!(
            tx.upsert_item(source, &review, 2, false).unwrap(),
            Upsert::Unchanged
        );
        tx.commit().unwrap();
        assert_eq!(category_of(&store, "m1"), pair("auto", "gerrit"));
        assert_eq!(
            one::<Option<String>>(&store, "SELECT category FROM v_items"),
            Some("auto/gerrit".to_string())
        );

        // The same content with another category, then with none.
        let tx = store.begin().unwrap();
        review.category = Some("noise/ci".to_string());
        assert_eq!(
            tx.upsert_item(source, &review, 3, false).unwrap(),
            Upsert::Recategorized
        );
        tx.commit().unwrap();
        assert_eq!(category_of(&store, "m1"), pair("noise", "ci"));
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
            Some(5_000),
            "a chunk has one category, and noise is in none"
        );
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
            Some(1),
            "the index holds no category"
        );
        let tx = store.begin().unwrap();
        review.category = None;
        assert_eq!(
            tx.upsert_item(source, &review, 4, false).unwrap(),
            Upsert::Recategorized
        );
        // Changed content brings its category along.
        review.text = "patch set 3 uploaded".to_string();
        review.category = Some("auto/gerrit".to_string());
        assert_eq!(
            tx.upsert_item(source, &review, 5, false).unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();
        assert_eq!(category_of(&store, "m1"), pair("auto", "gerrit"));
    }

    #[test]
    fn a_removed_or_deleted_item_has_no_category_and_takes_none() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        for id in ["removed", "deleted"] {
            let mut ad = item(id, 5_000, "광고");
            ad.category = Some("noise/bulk".to_string());
            tx.upsert_item(source, &ad, 1, false).unwrap();
        }
        let removed: i64 = tx
            .tx
            .query_row(
                "SELECT id FROM items WHERE src_item_id = 'removed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        tx.remove_items(&[removed], 2, "test").unwrap();
        tx.delete_item(source, "deleted", 2).unwrap();
        assert!(
            !tx.set_category(source, "removed", Some("auto/bot"))
                .unwrap()
        );
        assert!(
            !tx.set_category(source, "deleted", Some("auto/bot"))
                .unwrap()
        );
        tx.commit().unwrap();
        assert_eq!(
            category_of(&store, "removed"),
            (None, None),
            "what is left of a removed item says nothing about it"
        );
        assert_eq!(
            category_of(&store, "deleted"),
            pair("noise", "bulk"),
            "an item deleted at the source may come back as it was"
        );
    }

    #[test]
    fn set_category_changes_what_differs_and_marks_the_container() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 5_000, "one"), 1, false)
            .unwrap();
        tx.upsert_item(source, &item("m2", 9_000, "two"), 1, false)
            .unwrap();
        tx.tx
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();
        assert!(!tx.set_category(source, "m1", None).unwrap(), "it had none");
        assert!(!tx.set_category(source, "gone", Some("noise/spam")).unwrap());
        assert!(tx.set_category(source, "m2", Some("noise/spam")).unwrap());
        assert!(!tx.set_category(source, "m2", Some("noise/spam")).unwrap());
        assert!(tx.set_category(source, "m2", Some("noise/bulk")).unwrap());
        tx.commit().unwrap();
        assert_eq!(category_of(&store, "m1"), (None, None));
        assert_eq!(category_of(&store, "m2"), pair("noise", "bulk"));
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
            Some(9_000)
        );
        // An item of another source with the same id is not touched.
        let other = store.create_source("other", "chat", "jsonl", 1).unwrap();
        let tx = store.begin().unwrap();
        tx.upsert_item(other.id, &item("m1", 1, "theirs"), 1, false)
            .unwrap();
        assert!(tx.set_category(source, "m1", Some("auto/bot")).unwrap());
        tx.commit().unwrap();
        assert_eq!(
            one::<i64>(&store, "SELECT count(*) FROM items WHERE category = 'auto'"),
            1
        );
    }

    #[test]
    fn stored_items_come_back_as_the_records_their_plugin_wrote() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        let mut full = mail("m1", 1_764_240_000_123, vec![owned("a.pdf", b"pdf")]);
        full.seq = Some(7);
        full.title = Some("주간 보고".to_string());
        full.reply_to = Some("m0".to_string());
        full.extra = Some(r#"{"headers":"X-Test: 1"}"#.to_string());
        full.recipients = vec![kim()];
        full.folder = Some("INBOX".to_string());
        full.restriction_mask = tx
            .restriction_mask(&["corp".to_string(), "hr".to_string()])
            .unwrap();
        full.category = Some("auto/ticket".to_string());
        tx.upsert_item(source, &full, 1, false).unwrap();
        tx.upsert_item(source, &item("m2", 2_000, "second"), 1, false)
            .unwrap();
        tx.upsert_item(
            source,
            &item("m3", 3_000, "deleted at the source"),
            1,
            false,
        )
        .unwrap();
        tx.delete_item(source, "m3", 5).unwrap();
        tx.upsert_item(source, &item("m4", 4_000, "removed by the user"), 1, false)
            .unwrap();
        tx.upsert_item(source, &item("m5", 5_000, "fifth"), 1, false)
            .unwrap();
        let removed: i64 = tx
            .tx
            .query_row("SELECT id FROM items WHERE src_item_id = 'm4'", [], |row| {
                row.get(0)
            })
            .unwrap();
        tx.remove_items(&[removed], 6, "test").unwrap();
        tx.commit().unwrap();
        let other = store.create_source("other", "chat", "jsonl", 1).unwrap();
        let tx = store.begin().unwrap();
        tx.upsert_item(other.id, &item("x1", 1, "of another source"), 1, false)
            .unwrap();
        tx.commit().unwrap();

        let tx = store.begin().unwrap();
        let all = tx.stored_items(source, 0, usize::MAX).unwrap();
        let ids: Vec<&str> = all.iter().map(|(_, item)| item.id.as_str()).collect();
        assert_eq!(ids, ["m1", "m2", "m5"]);
        let (_, first) = &all[0];
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::json!({
                "id": "m1",
                "container": {"id": "room-1", "name": "가족방"},
                "sender": {"id": "u1", "name": "홍길동"},
                "ts": "2025-11-27T10:40:00.123Z",
                "seq": 7,
                "text": "광고 본문입니다",
                "title": "주간 보고",
                "reply_to": "m0",
                "attachments": [serde_json::to_value(owned("a.pdf", b"pdf")).unwrap()],
                "recipients": [serde_json::to_value(kim()).unwrap()],
                "folder": "INBOX",
                "extra": {"headers": "X-Test: 1"},
                "restrictions": ["corp", "hr"],
                "category": "auto/ticket",
            })
        );

        // Pages: from the row after the last one, and at least one item however small the limit.
        let page = tx.stored_items(source, 0, 1).unwrap();
        assert_eq!(page.len(), 1);
        let rest = tx.stored_items(source, page[0].0, usize::MAX).unwrap();
        let ids: Vec<&str> = rest.iter().map(|(_, item)| item.id.as_str()).collect();
        assert_eq!(ids, ["m2", "m5"]);
        let one_line = serde_json::to_string(&rest[0].1).unwrap().len();
        let two = tx.stored_items(source, page[0].0, one_line + 1).unwrap();
        assert_eq!(two.len(), 1, "the second item would pass the limit");
        assert!(
            tx.stored_items(source, rest[1].0, usize::MAX)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_page_of_stored_items_reads_the_source_in_row_order_through_an_index_without_sorting() {
        let (store, _) = store_with_source();
        let mut explained = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {STORED_ITEMS}"))
            .unwrap();
        let plan: Vec<String> = explained
            .query_map(params![1, 0], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan[0].contains("USING INDEX items_source_id (source_id=? AND id>?)"),
            "{plan:?}"
        );
        assert!(
            plan.iter().all(|detail| !detail.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_source_remembers_the_annotator_of_its_categories() {
        let (store, source) = store_with_source();
        assert_eq!(store.source("chat-main").unwrap().unwrap().annotator, None);
        let tx = store.begin().unwrap();
        tx.set_annotator(source, Some("rules-2")).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .annotator
                .as_deref(),
            Some("rules-2")
        );
    }

    #[test]
    fn an_archive_of_schema_4_gains_categories_and_keeps_its_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        {
            let conn = Connection::open(&path).unwrap();
            for schema in &MIGRATIONS[..4] {
                conn.execute_batch(schema).unwrap();
            }
            conn.execute_batch(
                "PRAGMA user_version = 4;
                 INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 's', 'chat', 'jsonl', 1);
                 INSERT INTO containers (id, source_id, src_container_id, name) VALUES (1, 1, 'r', 'room');
                 INSERT INTO items (source_id, container_id, src_item_id, sender_name, ts_ms, text, content_hash, ingested_at)
                 VALUES (1, 1, 'm1', 'kim', 1000, 'kept', x'00', 1);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
        assert_eq!(category_of(&store, "m1"), (None, None));
        assert_eq!(one::<String>(&store, "SELECT text FROM v_items"), "kept");
        assert_eq!(
            one::<Option<String>>(&store, "SELECT category FROM v_items"),
            None
        );
        assert_eq!(store.source("s").unwrap().unwrap().annotator, None);
    }

    #[test]
    fn an_archive_of_schema_5_keeps_its_labels_as_restrictions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        {
            let conn = Connection::open(&path).unwrap();
            for schema in &MIGRATIONS[..5] {
                conn.execute_batch(schema).unwrap();
            }
            conn.execute_batch(
                "PRAGMA user_version = 5;
                 INSERT INTO labels (id, name) VALUES (0, 'corp'), (1, 'hr');
                 INSERT INTO sources (id, name, kind, plugin, created_at, label_mask) VALUES (1, 's', 'chat', 'jsonl', 1, 1);
                 INSERT INTO containers (id, source_id, src_container_id, name) VALUES (1, 1, 'r', 'room');
                 INSERT INTO items (source_id, container_id, src_item_id, sender_name, ts_ms, text, content_hash, ingested_at, label_mask)
                 VALUES (1, 1, 'm1', 'kim', 1000, 'kept', x'00', 1, 2);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
        assert_eq!(store.source("s").unwrap().unwrap().restriction_mask, 1);
        assert_eq!(one::<i64>(&store, "SELECT restriction_mask FROM items"), 2);
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.restriction_mask(&["hr".to_string(), "corp".to_string()])
                .unwrap(),
            3,
            "the names keep their bits"
        );
        assert_eq!(one::<String>(&store, "SELECT text FROM v_items"), "kept");
    }

    #[test]
    fn an_archive_of_schema_6_keeps_its_runs_with_no_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        {
            let conn = Connection::open(&path).unwrap();
            for schema in &MIGRATIONS[..6] {
                conn.execute_batch(schema).unwrap();
            }
            conn.execute_batch(
                "PRAGMA user_version = 6;
                 INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 's', 'chat', 'jsonl', 1);
                 INSERT INTO job_runs (stage, source_id, trigger, started_at, finished_at, status, items_in)
                 VALUES ('ingest', 1, 'cli', 10, 11, 'ok', 4);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
        let last = store.last_runs().unwrap();
        assert_eq!(
            (last[0].source.as_deref(), last[0].items, last[0].warnings),
            (Some("s"), Some(4), 0)
        );
        let run = store.start_job(Stage::Index, None, "cli", 20).unwrap();
        assert_eq!(
            one::<i64>(
                &store,
                &format!("SELECT warnings FROM job_runs WHERE id = {run}")
            ),
            0,
            "a run that has not finished has none"
        );
    }

    #[test]
    fn a_restricted_item_marks_its_container_for_chunking() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        let mut restricted = item("m1", 5_000, "text");
        tx.upsert_item(source, &restricted, 1, false).unwrap();
        tx.tx
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();
        restricted.restriction_mask = tx.restriction_mask(&["corp".to_string()]).unwrap();
        assert_eq!(
            tx.upsert_item(source, &restricted, 2, false).unwrap(),
            Upsert::Restricted
        );
        tx.commit().unwrap();
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
            Some(5_000),
            "chunks end where restrictions change"
        );
    }

    #[test]
    fn restrictions_get_bits_and_are_only_added_unless_reset() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        let corp = tx.restriction_mask(&["corp".to_string()]).unwrap();
        let both = tx
            .restriction_mask(&["hr".to_string(), "corp".to_string()])
            .unwrap();
        assert_eq!(corp, 1);
        assert_eq!(both, 3);
        assert_eq!(tx.restriction_mask(&[]).unwrap(), 0);

        let mut restricted = item("m1", 1, "text");
        restricted.restriction_mask = corp;
        tx.upsert_item(source, &restricted, 1, false).unwrap();
        restricted.restriction_mask = both;
        assert_eq!(
            tx.upsert_item(source, &restricted, 2, false).unwrap(),
            Upsert::Restricted
        );
        restricted.restriction_mask = 0;
        assert_eq!(
            tx.upsert_item(source, &restricted, 3, false).unwrap(),
            Upsert::Unchanged,
            "restrictions are not removed"
        );
        tx.commit().unwrap();
        assert_eq!(one::<i64>(&store, "SELECT restriction_mask FROM items"), 3);

        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &restricted, 4, true).unwrap(),
            Upsert::Restricted
        );
        tx.set_source_restrictions(source, corp, false).unwrap();
        tx.set_source_restrictions(source, 2, false).unwrap();
        tx.commit().unwrap();
        assert_eq!(one::<i64>(&store, "SELECT restriction_mask FROM items"), 0);
        assert_eq!(
            store.source("chat-main").unwrap().unwrap().restriction_mask,
            3
        );

        let tx = store.begin().unwrap();
        tx.set_source_restrictions(source, 2, true).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            store.source("chat-main").unwrap().unwrap().restriction_mask,
            2
        );
    }

    #[test]
    fn the_sixty_fourth_restriction_is_refused() {
        let store = Store::open_in_memory().unwrap();
        let tx = store.begin().unwrap();
        let names: Vec<String> = (0..63).map(|i| format!("l{i}")).collect();
        assert_eq!(tx.restriction_mask(&names).unwrap(), i64::MAX);
        assert!(matches!(
            tx.restriction_mask(&["one-more".to_string()]),
            Err(Error::TooManyRestrictions)
        ));
    }

    #[test]
    fn cursor_meta_and_job_runs() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.set_cursor(source, r#"{"line":3}"#).unwrap();
        tx.set_meta("tokenizer_version", "1").unwrap();
        tx.set_meta("tokenizer_version", "2").unwrap();
        tx.commit().unwrap();
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":3}"#)
        );
        assert_eq!(
            store.meta("tokenizer_version").unwrap().as_deref(),
            Some("2")
        );
        assert_eq!(store.meta("missing").unwrap(), None);

        let done = store
            .start_job(Stage::Ingest, Some(source), "cli", 100)
            .unwrap();
        let killed = store.start_job(Stage::Index, None, "cli", 110).unwrap();
        store
            .finish_job(done, JobStatus::Failed, 7, 0, Some("broken line"), 120)
            .unwrap();
        assert_eq!(store.fail_running_jobs(130, "interrupted").unwrap(), 1);
        let status = |id: i64| -> (String, Option<i64>, Option<String>) {
            store
                .conn
                .query_row(
                    "SELECT status, items_in, error FROM job_runs WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
        };
        assert_eq!(
            status(done),
            ("failed".into(), Some(7), Some("broken line".into()))
        );
        assert_eq!(
            status(killed),
            ("failed".into(), None, Some("interrupted".into()))
        );
    }

    #[test]
    fn a_dropped_transaction_changes_nothing() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 1, "kept"), 1, false)
            .unwrap();
        tx.commit().unwrap();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m2", 2, "lost"), 2, false)
            .unwrap();
        tx.set_cursor(source, "9").unwrap();
        drop(tx);
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 1);
        assert_eq!(store.source("chat-main").unwrap().unwrap().cursor, None);
    }

    #[test]
    fn fts_rows_follow_write_and_reset() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 1, "주간회의"), 1, false)
            .unwrap();
        tx.upsert_item(source, &item("m2", 2, "회의록"), 1, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(store.pending_fts(10, usize::MAX).unwrap().len(), 2);
        assert_eq!(store.pending_fts(1, usize::MAX).unwrap()[0].id, 1);

        let tx = store.begin().unwrap();
        tx.write_fts(1, Some(("", "주간 간회 회의")), 1).unwrap();
        tx.write_fts(2, Some(("", "회의 의록")), 1).unwrap();
        tx.commit().unwrap();
        assert!(store.pending_fts(10, usize::MAX).unwrap().is_empty());
        fn ids(store: &Store, expr: &str) -> Vec<i64> {
            let mut statement = store
                .conn
                .prepare("SELECT rowid FROM items_fts WHERE items_fts MATCH ?1 ORDER BY rowid")
                .unwrap();
            statement
                .query_map([expr], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }
        assert_eq!(ids(&store, r#""회의""#), [1, 2]);
        assert_eq!(ids(&store, r#""주간 간회 회의""#), [1]);
        assert_eq!(ids(&store, r#""의록""#), [2]);

        let tx = store.begin().unwrap();
        tx.write_fts(1, Some(("", "바뀐 내용")), 1).unwrap();
        tx.write_fts(2, None, 1).unwrap();
        tx.commit().unwrap();
        assert!(
            ids(&store, r#""회의""#).is_empty(),
            "rewriting replaces the row, None removes it"
        );
        assert_eq!(ids(&store, r#""바뀐""#), [1]);

        let tx = store.begin().unwrap();
        tx.reset_fts().unwrap();
        tx.commit().unwrap();
        assert!(ids(&store, r#""바뀐""#).is_empty());
        assert_eq!(store.pending_fts(10, usize::MAX).unwrap().len(), 2);
    }

    #[test]
    fn an_item_that_moves_marks_both_containers() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 4_000, "text"), 1, false)
            .unwrap();
        tx.tx
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();
        let mut moved = item("m1", 6_000, "text edited");
        moved.container_id = "room-2".to_string();
        moved.container_name = None;
        assert_eq!(
            tx.upsert_item(source, &moved, 2, false).unwrap(),
            Upsert::Updated
        );
        tx.commit().unwrap();
        let dirty: Vec<(String, Option<String>, i64, i64)> = store
            .conn
            .prepare("SELECT src_container_id, name, dirty_from_ms, last_ts_ms FROM containers ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            dirty,
            [
                (
                    "room-1".to_string(),
                    Some("가족방".to_string()),
                    4_000,
                    4_000
                ),
                ("room-2".to_string(), None, 6_000, 6_000),
            ]
        );
        assert_eq!(
            one::<String>(
                &store,
                "SELECT c.src_container_id FROM items i JOIN containers c ON c.id = i.container_id"
            ),
            "room-2"
        );
    }

    #[test]
    fn a_container_keeps_its_name_when_an_item_omits_it() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 1, "a"), 1, false)
            .unwrap();
        let mut unnamed = item("m2", 2, "b");
        unnamed.container_name = None;
        tx.upsert_item(source, &unnamed, 1, false).unwrap();
        let mut renamed = item("m3", 3, "c");
        renamed.container_name = Some("새 이름".to_string());
        tx.upsert_item(source, &renamed, 1, false).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            one::<String>(&store, "SELECT name FROM containers"),
            "새 이름"
        );
        assert_eq!(one::<i64>(&store, "SELECT count(*) FROM containers"), 1);
    }

    #[test]
    fn an_item_deleted_before_it_was_ever_indexed_loses_a_row_it_never_had() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item("m1", 1, "회의"), 1, false)
            .unwrap();
        tx.delete_item(source, "m1", 2).unwrap();
        tx.write_fts(1, None, 1).unwrap();
        tx.commit().unwrap();
        assert!(store.pending_fts(10, usize::MAX).unwrap().is_empty());
        assert_eq!(
            one::<i64>(&store, "SELECT count(*) FROM items_fts_docsize"),
            0
        );
    }

    #[test]
    fn a_second_transaction_cannot_start_while_one_is_open() {
        let (store, _) = store_with_source();
        let _open = store.begin().unwrap();
        assert!(store.begin().is_err());
    }

    #[test]
    fn schedule_state_and_last_runs() {
        let (store, source) = store_with_source();
        assert_eq!(store.schedule_state("nightly").unwrap(), None);
        let state = ScheduleState {
            done_due_at: Some(5),
            last_attempt_at: None,
        };
        store.save_schedule_state("nightly", state).unwrap();
        let later = ScheduleState {
            done_due_at: Some(5),
            last_attempt_at: Some(9),
        };
        store.save_schedule_state("nightly", later).unwrap();
        assert_eq!(store.schedule_state("nightly").unwrap(), Some(later));

        let first = store
            .start_job(Stage::Ingest, Some(source), "schedule", 10)
            .unwrap();
        store
            .finish_job(first, JobStatus::Failed, 1, 3, Some("broken"), 11)
            .unwrap();
        let second = store
            .start_job(Stage::Ingest, Some(source), "cli", 20)
            .unwrap();
        store
            .finish_job(second, JobStatus::Ok, 4, 2, None, 21)
            .unwrap();
        let index = store.start_job(Stage::Index, None, "cli", 30).unwrap();
        store
            .finish_job(index, JobStatus::Cancelled, 0, 0, None, 31)
            .unwrap();
        store.start_job(Stage::Index, None, "cli", 40).unwrap();
        let last = store.last_runs().unwrap();
        assert_eq!(last.len(), 2, "{last:?}");
        assert_eq!(
            (
                last[1].stage.as_str(),
                last[1].source.as_deref(),
                last[1].status.as_str(),
                last[1].items,
                last[1].warnings
            ),
            ("ingest", Some("chat-main"), "ok", Some(4), 2)
        );
        assert_eq!(
            (
                last[0].stage.as_str(),
                last[0].status.as_str(),
                last[0].finished_at,
                last[0].warnings
            ),
            ("index", "cancelled", 31, 0)
        );
    }

    fn in_thread(id: &str, ts_ms: i64, container: &str, aliases: &[&str]) -> NewItem {
        NewItem {
            container_id: container.to_string(),
            container_aliases: aliases.iter().map(|alias| alias.to_string()).collect(),
            container_name: None,
            ..item(id, ts_ms, id)
        }
    }

    /// The containers in the order they were stored, each with the ids of its items.
    fn threads(store: &Store) -> Vec<(String, Vec<String>)> {
        let mut containers = store
            .conn
            .prepare("SELECT id, source_id || ':' || src_container_id FROM containers ORDER BY id")
            .unwrap();
        let mut items = store
            .conn
            .prepare("SELECT src_item_id FROM items WHERE container_id = ?1 ORDER BY src_item_id")
            .unwrap();
        let found: Vec<(i64, String)> = containers
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        found
            .into_iter()
            .map(|(id, name)| {
                let held = items
                    .query_map([id], |row| row.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                (name, held)
            })
            .collect()
    }

    fn thread(name: &str, items: &[&str]) -> (String, Vec<String>) {
        (
            name.to_string(),
            items.iter().map(|id| id.to_string()).collect(),
        )
    }

    #[test]
    fn containers_that_share_an_alias_become_the_one_stored_first() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &in_thread("a", 1_000, "a", &[]), 1, false)
            .unwrap();
        tx.upsert_item(source, &in_thread("c", 3_000, "b", &["c"]), 1, false)
            .unwrap();
        tx.tx
            .execute_batch(
                "UPDATE containers SET dirty_from_ms = NULL;
                 INSERT INTO chunks (container_id, ts_start, ts_end, text_hash, chunker_version)
                 SELECT containers.id, ts_ms, ts_ms, x'00', 1 FROM containers JOIN items ON container_id = containers.id;",
            )
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            threads(&store),
            [thread("1:a", &["a"]), thread("1:b", &["c"])]
        );

        // The mail between them names both.
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &in_thread("b", 2_000, "a", &["b"]), 1, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(threads(&store), [thread("1:a", &["a", "b", "c"])]);
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
            Some(i64::MIN),
            "the whole container is chunked again"
        );
        assert_eq!(
            one::<Option<i64>>(&store, "SELECT last_ts_ms FROM containers"),
            Some(3_000)
        );
        assert_eq!(
            one::<i64>(&store, "SELECT ts_start FROM chunks"),
            1_000,
            "the chunks of the container that went are gone"
        );

        // The id of the container that went, and an alias, name the one that stayed.
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &in_thread("d", 4_000, "b", &[]), 1, false)
            .unwrap();
        tx.upsert_item(source, &in_thread("e", 5_000, "c", &["f"]), 1, false)
            .unwrap();
        tx.upsert_item(source, &in_thread("g", 6_000, "f", &[]), 1, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            threads(&store),
            [thread("1:a", &["a", "b", "c", "d", "e", "g"])]
        );
    }

    #[test]
    fn a_chain_of_parents_becomes_one_container_in_every_order_of_arrival() {
        // Each mail names its parent alone, as a reply with `In-Reply-To` and no `References` does.
        let chain = [
            ("a", "a", vec![]),
            ("b", "a", vec!["b"]),
            ("c", "b", vec!["c"]),
            ("d", "c", vec!["d"]),
        ];
        let mut orders = vec![vec![]];
        for _ in 0..chain.len() {
            orders = orders
                .into_iter()
                .flat_map(|order: Vec<usize>| {
                    (0..chain.len())
                        .filter(|next| !order.contains(next))
                        .map(|next| [order.clone(), vec![next]].concat())
                        .collect::<Vec<_>>()
                })
                .collect();
        }
        assert_eq!(orders.len(), 24);
        for order in orders {
            let (store, source) = store_with_source();
            let tx = store.begin().unwrap();
            for at in &order {
                let (id, container, aliases) = &chain[*at];
                tx.upsert_item(source, &in_thread(id, 1_000, container, aliases), 1, false)
                    .unwrap();
            }
            tx.commit().unwrap();
            let found = threads(&store);
            assert_eq!(found.len(), 1, "{order:?}: {found:?}");
            assert_eq!(found[0].1, ["a", "b", "c", "d"], "{order:?}");
        }
    }

    #[test]
    fn an_alias_names_a_container_of_its_source_alone_and_stated_again_changes_nothing() {
        let (store, source) = store_with_source();
        let other = store.create_source("other", "chat", "jsonl", 1).unwrap();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &in_thread("a", 1_000, "a", &["x"]), 1, false)
            .unwrap();
        tx.upsert_item(other.id, &in_thread("b", 1_000, "b", &["x", "a"]), 1, false)
            .unwrap();
        tx.tx
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();
        assert_eq!(
            tx.upsert_item(
                source,
                &in_thread("a", 1_000, "a", &["x", "a", "x"]),
                1,
                false
            )
            .unwrap(),
            Upsert::Unchanged
        );
        tx.commit().unwrap();
        assert_eq!(
            threads(&store),
            [thread("1:a", &["a"]), thread("2:b", &["b"])]
        );
        assert_eq!(
            one::<i64>(
                &store,
                "SELECT count(*) FROM containers WHERE dirty_from_ms IS NOT NULL"
            ),
            0
        );
        assert_eq!(
            one::<String>(
                &store,
                "SELECT group_concat(source_id || ':' || key, ' ') FROM container_keys"
            ),
            "1:x 2:a 2:x"
        );
    }

    #[test]
    fn a_container_keeps_its_name_through_a_merge_until_an_item_states_another() {
        let (store, source) = store_with_source();
        let named = |id: &str, container: &str, aliases: &[&str], name: Option<&str>| NewItem {
            container_name: name.map(str::to_string),
            ..in_thread(id, 1_000, container, aliases)
        };
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &named("a", "a", &[], Some("주간 보고")), 1, false)
            .unwrap();
        tx.upsert_item(source, &named("b", "b", &[], Some("다른 제목")), 1, false)
            .unwrap();
        tx.upsert_item(source, &named("c", "b", &["a"], None), 1, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            one::<String>(&store, "SELECT name FROM containers"),
            "주간 보고"
        );
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &named("d", "b", &[], Some("새 제목")), 1, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            one::<String>(&store, "SELECT name FROM containers"),
            "새 제목"
        );
    }

    #[test]
    fn add_aliases_merges_the_container_of_a_stored_item() {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &in_thread("a", 1_000, "a", &[]), 1, false)
            .unwrap();
        tx.upsert_item(source, &in_thread("b", 2_000, "b", &[]), 1, false)
            .unwrap();
        tx.add_aliases(source, "gone", &["a".to_string(), "b".to_string()])
            .unwrap();
        tx.add_aliases(source, "b", &[]).unwrap();
        tx.commit().unwrap();
        assert_eq!(threads(&store).len(), 2);
        let tx = store.begin().unwrap();
        tx.add_aliases(source, "b", &["a".to_string(), "c".to_string()])
            .unwrap();
        tx.upsert_item(source, &in_thread("d", 3_000, "c", &[]), 1, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(threads(&store), [thread("1:a", &["a", "b", "d"])]);
    }
}

//! The SQLite archive: schema, migrations and queries (`docs/design/storage.md`).
//!
//! `items` is the canonical data. `items_fts` is derived from it and can be rebuilt.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Result};

mod attachments;
mod cold;
mod containers;
mod fts;
mod items;
mod jobs;
mod sources;

pub use attachments::Removal;
pub(crate) use attachments::{attachment_names, attachment_names_sql};
use cold::{COLD_NO, Reading};
pub use fts::PendingItem;
pub use items::{NewItem, NewReaction, StoredItem, Upsert, content_hash};
pub use jobs::{JobStatus, LastRun, ScheduleState, Stage};
pub use sources::SourceRow;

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
    include_str!("schema_v12.sql"),
];

pub struct Store {
    conn: Connection,
    /// The file, as the caller named it.
    path: PathBuf,
    /// The number of this file where it is the index of a cold source (ADR 0021).
    cold: Option<i64>,
    /// What reads the texts of a cold source, for the length of one query.
    reading: std::cell::RefCell<Option<Reading>>,
    /// The sender names of the last search on this connection, which `query` uses again while the
    /// archive and the scope are the same.
    pub(crate) sender_names: std::cell::RefCell<Option<crate::query::KeptNames>>,
}

impl Store {
    /// Opens the archive, creating it and applying migrations as needed.
    ///
    /// A DB on a network filesystem is opened with an exclusive lock, which makes WAL work without
    /// shared memory; no other process can open it while this one runs.
    pub fn open(path: &Path) -> Result<Store> {
        Store::open_as(path, "the archive")
    }

    /// Opens `path` as [`Store::open`] does; `what` names the file in an error.
    fn open_as(path: &Path, what: &str) -> Result<Store> {
        let exclusive = crate::platform::is_network_path(path);
        Store::open_with(path, exclusive, what)
    }

    fn open_with(path: &Path, exclusive: bool, what: &str) -> Result<Store> {
        let conn = Connection::open(path)?;
        if exclusive {
            // Must precede the first access to the file.
            conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        }
        Store::configure(conn, path, what)
    }

    /// A connection that only reads, beside the writer. The writer has already brought the schema up
    /// to date; this one refuses any other version. A missing file is an [`Error::Io`] of the kind
    /// `NotFound`.
    pub fn open_read(path: &Path) -> Result<Store> {
        // Without the flag that creates a missing file.
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn =
            Connection::open_with_flags(path, flags).map_err(|error| match path.try_exists() {
                Ok(false) => Error::Io(
                    format!("opening {}", path.display()),
                    std::io::ErrorKind::NotFound.into(),
                ),
                _ => error.into(),
            })?;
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
        Store::of(conn, path)
    }

    #[cfg(test)]
    pub(crate) fn open_in_memory() -> Result<Store> {
        Store::configure(
            Connection::open_in_memory()?,
            Path::new(":memory:"),
            "the archive",
        )
    }

    fn configure(mut conn: Connection, path: &Path, what: &str) -> Result<Store> {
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
                "{what} has schema version {version}, newer than this build supports ({})",
                MIGRATIONS.len()
            )));
        }
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", index as i64 + 1)?;
            tx.commit()?;
        }
        Store::of(conn, path)
    }

    fn of(conn: Connection, path: &Path) -> Result<Store> {
        let mut store = Store {
            conn,
            path: path.to_path_buf(),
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

    /// The row id of a new row of `table`, `items` or `containers`: one above every row of the table,
    /// and above `n * ID_SPAN` in the index file `n` of a cold source. With `last`, also above the id
    /// that `meta` holds under that key, which this id replaces in the transaction. Items keep their
    /// rows, so they need no such key.
    fn next_id(&self, table: &str, last: Option<&str>) -> Result<i64> {
        let first = self.cold.unwrap_or(0) * crate::cold::ID_SPAN;
        let mut id: i64 = self
            .tx
            .prepare_cached(&format!("SELECT coalesce(max(id), ?1) + 1 FROM {table}"))?
            .query_row([first], |row| row.get(0))?;
        if let Some(key) = last {
            // The cast is needed: `meta.value` is text.
            let above: i64 = self
                .tx
                .prepare_cached(
                    "SELECT coalesce(max(CAST(value AS INTEGER)), ?1) + 1 FROM meta WHERE key = ?2",
                )?
                .query_row(rusqlite::params![first, key], |row| row.get(0))?;
            id = id.max(above);
            self.set_meta(key, &id.to_string())?;
        }
        Ok(id)
    }
}

#[cfg(test)]
mod tests;

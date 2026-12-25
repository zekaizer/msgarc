//! The index file of a cold source (ADR 0021): its number, the refs of its items, and the texts
//! read through them.

use std::path::Path;

use rusqlite::{OptionalExtension, params};

use super::{NewItem, Store, Tx};
use crate::{Error, Result};

/// The key in `meta` of an index file's number.
pub(super) const COLD_NO: &str = "cold_no";

/// The refs kept for an item of a cold source: the same text in this many places.
const MAX_REFS: i64 = 8;

pub(super) struct Reading {
    texts: Box<dyn crate::cold::Texts>,
    /// The texts read so far, by item: a check, an excerpt and a line ask for the same one.
    kept: std::collections::HashMap<i64, Option<String>>,
    /// The length of the kept texts.
    bytes: usize,
}

/// Kept texts longer than this together are let go, and read again if they are asked for again.
const MAX_KEPT_BYTES: usize = 64 * 1024 * 1024;

impl Store {
    /// Opens the index file `number` of a cold source as [`Store::open`] opens the archive. A new
    /// file takes the number; a file of another number is refused.
    pub fn open_cold(path: &Path, number: i64) -> Result<Store> {
        let mut store = Store::open_as(path, &format!("the index file {}", path.display()))?;
        if store.meta(COLD_NO)?.is_none() {
            let tx = store.begin()?;
            tx.set_meta(COLD_NO, &number.to_string())?;
            tx.commit()?;
            store.cold = Some(number);
        }
        store.check_number(number)?;
        Ok(store)
    }

    /// Refuses this file unless it is the index file `number` of the cold source `name`: it holds
    /// that number and no source of another name. The error names the file.
    pub fn check_cold(&self, number: i64, name: &str) -> Result<()> {
        self.check_number(number)?;
        let other: Option<String> = self
            .conn
            .query_row(
                "SELECT name FROM sources WHERE name IS NOT ?1 LIMIT 1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        match other {
            Some(other) => Err(self.refused(&format!(
                "the index file of cold source {other:?}, not {name:?}"
            ))),
            None => Ok(()),
        }
    }

    fn check_number(&self, number: i64) -> Result<()> {
        match self.meta(COLD_NO)? {
            Some(found) if found == number.to_string() => Ok(()),
            Some(found) => Err(self.refused(&format!(
                "the index file of cold source number {found:?}, not {number}"
            ))),
            None => Err(self.refused(&format!(
                "not the index file of cold source number {number}"
            ))),
        }
    }

    /// This file is refused for being `what`.
    fn refused(&self, what: &str) -> Error {
        Error::Config(format!(
            "{} is {what}; delete it, and the next ingest of the source builds it again",
            self.path.display()
        ))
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

    /// Gives the source an index file of its own and returns the number: the next one, which no
    /// source had before, since sources are never deleted and a number is only ever replaced by a
    /// higher one. A source that has a number keeps it.
    pub fn make_cold(&self, source_id: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "UPDATE sources SET cold_no = coalesce(cold_no, (SELECT coalesce(max(cold_no), 0) + 1 FROM sources))
             WHERE id = ?1 RETURNING cold_no",
            [source_id],
            |row| row.get(0),
        )?)
    }

    /// Makes the file `number`, higher than every number of a source, the index file of the source.
    pub fn set_cold_no(&self, source_id: i64, number: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE sources SET cold_no = ?2 WHERE id = ?1",
            [source_id, number],
        )?;
        Ok(())
    }

    /// The name of the source whose index file is `number`.
    pub fn cold_source(&self, number: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT name FROM sources WHERE cold_no = ?1",
                [number],
                |row| row.get(0),
            )
            .optional()?)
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
}

impl Tx<'_> {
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
}

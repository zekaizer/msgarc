//! The sources: their rows, cursors and annotators, and the restrictions a plugin declares.

use rusqlite::{OptionalExtension, params};

use super::{Store, Tx};
use crate::{Error, Result};

/// `restrictions.id` is a bit position, and SQLite integers are signed.
const MAX_RESTRICTIONS: i64 = 63;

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

impl Store {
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
}

impl Tx<'_> {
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

    pub fn set_cursor(&self, source_id: i64, cursor: &str) -> Result<()> {
        self.tx.execute(
            "UPDATE sources SET cursor = ?2 WHERE id = ?1",
            params![source_id, cursor],
        )?;
        Ok(())
    }

    /// Forgets the cursor of the source, so that the next fetch reads it from the start.
    pub fn clear_cursor(&self, source_id: i64) -> Result<()> {
        self.tx.execute(
            "UPDATE sources SET cursor = NULL WHERE id = ?1",
            [source_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

//! The keyword index: the items that wait for the index stage, and their rows in `items_fts`.

use rusqlite::params;

use super::{Store, Tx, attachment_names, attachment_names_sql};
use crate::Result;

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

impl Store {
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

impl Tx<'_> {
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

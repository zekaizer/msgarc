//! The attachments of the items, and the removals the user makes of items and originals (ADR 0009):
//! the rows that stay, and the owned originals that wait for their plugin to delete them.

use rusqlite::{OptionalExtension, params};

use super::{Store, Tx};
use crate::Result;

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

impl Store {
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
}

impl Tx<'_> {
    /// Replaces the attachments of an item. Each comes with the removal the user made of its
    /// original, if any: when and why.
    pub(super) fn write_attachments(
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

    pub(super) fn attachments(
        &self,
        item: i64,
    ) -> Result<Vec<(msgarc_protocol::Attachment, Option<Mark>)>> {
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
    pub(super) fn settle_attachments(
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
    pub(super) fn queue_discard(&self, source_id: i64, hash: &str) -> Result<bool> {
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
}

#[cfg(test)]
mod tests;

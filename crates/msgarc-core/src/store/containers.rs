//! The containers of the items: their keys, merges and the marks that ask for chunking (ADR 0020).

use rusqlite::{OptionalExtension, params};

use super::Tx;
use crate::Result;

/// The key in `meta` of the highest row id given to a container. A new container gets a higher one,
/// so that the id of a container that went in a merge names nothing afterwards (ADR 0020).
const LAST_CONTAINER_ID: &str = "last_container_id";

impl Tx<'_> {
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
    pub(super) fn container(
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

    /// Raises `last_ts_ms` and lowers `dirty_from_ms` of a container to include `ts_ms`.
    pub(super) fn touch_container(&self, container: i64, ts_ms: i64) -> Result<()> {
        self.tx.execute(
            "UPDATE containers SET last_ts_ms = max(coalesce(last_ts_ms, ?2), ?2),
                                   dirty_from_ms = min(coalesce(dirty_from_ms, ?2), ?2)
             WHERE id = ?1",
            params![container, ts_ms],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

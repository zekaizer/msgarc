//! The reading tools: `context` with the thread of an item, `range` over a container, `sources` and
//! `containers`.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, params};

use super::budget::{budget, chars, fitting};
use super::contract::{
    ContainerSummary, ContainersArgs, ContainersResult, ContextArgs, ContextResult, Line,
    QueryError, QueryResult, RangeArgs, RangeResult, SourceSummary, SourcesResult,
};
use super::cursor::parse_cursor;
use super::excerpt::cut;
use super::plan::bounded;
use super::scope::{Allow, SourceInfo, VISIBLE, Visible};
use super::senders::SenderNames;
use super::{Archive, ITEM, ItemRow, NO_SEQ};

impl Archive<'_> {
    pub fn context(&self, allow: &Allow, args: &ContextArgs) -> QueryResult<ContextResult> {
        let visible = self.visible(allow)?;
        let anchor = self.item(&visible, args.item_id)?;
        let offset = args.offset.unwrap_or(0) as usize;
        if offset > 0 && anchor.unread {
            return Err(QueryError::NotFound(format!(
                "the text of item {} cannot be read now",
                anchor.id
            )));
        }
        if offset > 0 {
            let length = anchor.text.chars().count();
            if offset >= length {
                return Err(QueryError::BadArgument(format!(
                    "offset {offset} is not inside the text of item {}, which has {length} characters: \
                     pass a smaller offset, such as the next_offset of its line, or 0 to read from the start",
                    anchor.id
                )));
            }
        }
        let rows = if args.thread {
            self.thread(&visible, &anchor)?
        } else {
            let before = bounded(args.before, 10, 0, 100);
            let after = bounded(args.after, 10, 0, 100);
            self.window(&visible, &anchor, before, after)?
        };
        let (source, kind) = self.source_of(&visible, &anchor);
        let mut result = ContextResult {
            item_id: anchor.id,
            source,
            kind,
            container: self.container_ref(anchor.container_id)?,
            items: Vec::new(),
            truncated: false,
        };
        let mut lines: Vec<Line> = rows
            .iter()
            .map(|row| self.line(row, false, if row.id == anchor.id { offset } else { 0 }))
            .collect::<QueryResult<_>>()?;
        // Over the limit, the items farthest from the reference item go first.
        let budget = budget(&result);
        let sizes: Vec<usize> = lines.iter().map(|line| chars(line) + 1).collect();
        let at = rows.iter().position(|row| row.id == anchor.id).unwrap_or(0);
        let (mut low, mut high) = (0, lines.len());
        let mut used: usize = sizes.iter().sum();
        while used > budget && high - low > 1 {
            if at - low > high - 1 - at {
                used -= sizes[low];
                low += 1;
            } else {
                used -= sizes[high - 1];
                high -= 1;
            }
        }
        result.truncated = high - low < lines.len();
        lines.truncate(high);
        lines.drain(..low);
        result.items = lines;
        Ok(result)
    }

    /// The reply ancestors and descendants of `anchor` and `anchor` itself, in container order. A
    /// link to an item that is missing, deleted or hidden ends the walk in that direction.
    fn thread(&self, visible: &Visible, anchor: &ItemRow) -> QueryResult<Vec<ItemRow>> {
        const MAX: usize = 200;
        let conn = self.store.conn();
        let parent_sql = format!(
            "SELECT {ITEM} FROM items i WHERE i.source_id = ?3 AND i.src_item_id = ?4 AND {VISIBLE}"
        );
        let children_sql = format!(
            "SELECT {ITEM} FROM items i WHERE i.source_id = ?3 AND i.reply_to = ?4 AND {VISIBLE}
             ORDER BY i.ts_ms, i.seq, i.id LIMIT {MAX}"
        );
        let (sources, deny) = (visible.all(), visible.deny);
        let mut seen = HashSet::from([anchor.id]);
        let mut rows = vec![anchor.clone()];

        let mut current = anchor.clone();
        while rows.len() < MAX {
            let Some(parent) = &current.reply_to else {
                break;
            };
            let parent = conn
                .prepare_cached(&parent_sql)?
                .query_row(
                    params![sources, deny, current.source_id, parent],
                    ItemRow::read,
                )
                .optional()?
                .map(|parent| self.with_text(parent))
                .transpose()?;
            match parent {
                Some(parent) if seen.insert(parent.id) => {
                    rows.push(parent.clone());
                    current = parent;
                }
                _ => break,
            }
        }

        let mut queue = std::collections::VecDeque::from([anchor.clone()]);
        while let Some(node) = queue.pop_front() {
            let mut statement = conn.prepare_cached(&children_sql)?;
            let children = statement
                .query_map(
                    params![sources, deny, node.source_id, node.src_item_id],
                    ItemRow::read,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for child in children {
                if rows.len() >= MAX {
                    break;
                }
                if seen.insert(child.id) {
                    let child = self.with_text(child)?;
                    rows.push(child.clone());
                    queue.push_back(child);
                }
            }
        }
        rows.sort_by_key(ItemRow::key);
        Ok(rows)
    }

    pub fn range(&self, allow: &Allow, args: &RangeArgs) -> QueryResult<RangeResult> {
        let visible = self.visible(allow)?;
        let (container, source) = self.visible_container(&visible, args.container_id)?;
        let (from, to) = self.bounds(args.from.as_ref(), args.to.as_ref())?;
        let after = args
            .cursor
            .as_deref()
            .map(|cursor| parse_cursor::<3>(cursor, "r"))
            .transpose()?;
        let limit = bounded(args.limit, 50, 1, 200);
        let sql = format!(
            "SELECT {ITEM} FROM items i
             WHERE i.container_id = ?3 AND {VISIBLE}
               AND (?4 IS NULL OR i.ts_ms >= ?4) AND (?5 IS NULL OR i.ts_ms < ?5)
               AND (?6 IS NULL OR (i.ts_ms, coalesce(i.seq, {NO_SEQ}), i.id) > (?6, ?7, ?8))
             ORDER BY i.ts_ms, i.seq, i.id
             LIMIT ?9"
        );
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let mut rows = statement
            .query_map(
                params![
                    visible.all(),
                    visible.deny,
                    container.id,
                    from,
                    to,
                    after.map(|a| a[0]),
                    after.map(|a| a[1]),
                    after.map(|a| a[2]),
                    limit as i64 + 1
                ],
                ItemRow::read,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let rows = self.rows(rows.into_iter().map(Ok))?;
        let mut result = RangeResult {
            source: source.name.clone(),
            kind: source.kind.clone(),
            container,
            items: Vec::new(),
            next_cursor: None,
            truncated: false,
        };
        let mut lines: Vec<Line> = rows
            .iter()
            .map(|row| self.line(row, false, 0))
            .collect::<QueryResult<_>>()?;
        let keep = fitting(&lines, budget(&result)).max(1).min(lines.len());
        result.truncated = keep < lines.len();
        lines.truncate(keep);
        if more || result.truncated {
            let (ts, seq, id) = rows[keep - 1].key();
            result.next_cursor = Some(format!("r:{ts}:{seq}:{id}"));
        }
        result.items = lines;
        Ok(result)
    }

    pub fn sources(&self, allow: &Allow) -> QueryResult<SourcesResult> {
        let visible = self.visible(allow)?;
        let sql = format!(
            "SELECT i.source_id, count(*), count(DISTINCT i.container_id), min(i.ts_ms), max(i.ts_ms)
             FROM items i WHERE {VISIBLE} GROUP BY i.source_id"
        );
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let counts = statement
            .query_map(params![visible.all(), visible.deny], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    (
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ),
                ))
            })?
            .collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;
        let configured = |source: &SourceInfo| {
            self.sources
                .iter()
                .find(|configured| configured.name == source.name)
                .map_or(&[][..], |configured| configured.self_names.as_slice())
        };
        let named: Vec<i64> = visible
            .sources
            .iter()
            .filter(|source| !configured(source).is_empty())
            .map(|source| source.id)
            .collect();
        // A name only hidden or deleted items carry would fail as `sender` in this scope (R26).
        let names = if named.is_empty() {
            Default::default()
        } else {
            SenderNames::read_by_source(self.store, &named, visible.deny)?
        };
        let sources = visible
            .sources
            .iter()
            .map(|source| {
                let counts = counts.get(&source.id);
                let self_names = configured(source)
                    .iter()
                    .filter(|name| {
                        names.get(&source.id).is_some_and(|names| {
                            names
                                .holding(&crate::text::normalize(name))
                                .next()
                                .is_some()
                        })
                    })
                    .cloned()
                    .collect();
                if let Some(number) = source.cold {
                    return self.cold_summary(allow, source, number);
                }
                SourceSummary {
                    name: source.name.clone(),
                    kind: source.kind.clone(),
                    items: counts.map_or(0, |c| c.0),
                    containers: counts.map_or(0, |c| c.1),
                    ts_start: counts.map(|c| self.ts(c.2)),
                    ts_end: counts.map(|c| self.ts(c.3)),
                    self_names,
                    cold: false,
                }
            })
            .collect();
        Ok(SourcesResult { sources })
    }

    pub fn containers(
        &self,
        allow: &Allow,
        args: &ContainersArgs,
    ) -> QueryResult<ContainersResult> {
        let visible = self.visible(allow)?;
        let after = args
            .cursor
            .as_deref()
            .map(|cursor| parse_cursor::<2>(cursor, "c"))
            .transpose()?;
        let limit = bounded(args.limit, 50, 1, 200);
        let wanted = args.query.as_deref().map(crate::text::normalize);
        // Order, counts and spans come from the visible items alone: `containers.last_ts_ms` also
        // counts hidden and deleted items, and an order or a cursor made from it would show them.
        let sql = format!(
            "SELECT c.id, c.name, c.source_id, count(*), min(i.ts_ms), max(i.ts_ms) AS last
             FROM items i JOIN containers c ON c.id = i.container_id
             WHERE {VISIBLE} AND i.source_id IN (SELECT value FROM json_each(?3))
             GROUP BY c.id
             HAVING ?4 IS NULL OR (max(i.ts_ms), c.id) < (?4, ?5)
             ORDER BY last DESC, c.id DESC"
        );
        let selected = visible.select(args.source.as_ref(), args.kind.as_ref())?;
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let mut rows = statement.query(params![
            visible.all(),
            visible.deny,
            selected,
            after.map(|a| a[0]),
            after.map(|a| a[1])
        ])?;
        // The latest visible time of each container, for the cursor.
        let mut lasts = Vec::new();
        let mut containers = Vec::new();
        while containers.len() <= limit {
            let Some(row) = rows.next()? else { break };
            let name: Option<String> = row.get(1)?;
            if let Some(wanted) = &wanted
                && !crate::text::normalize(name.as_deref().unwrap_or("")).contains(wanted.as_str())
            {
                continue;
            }
            let source = visible
                .get(row.get(2)?)
                .expect("selected among the visible sources");
            let (first, last): (i64, i64) = (row.get(4)?, row.get(5)?);
            lasts.push(last);
            containers.push(ContainerSummary {
                id: row.get(0)?,
                name: name.as_deref().map(|name| cut(name).0),
                source: source.name.clone(),
                kind: source.kind.clone(),
                items: row.get(3)?,
                ts_start: self.ts(first),
                ts_end: self.ts(last),
            });
        }
        let more = containers.len() > limit;
        containers.truncate(limit);
        let mut result = ContainersResult {
            containers: Vec::new(),
            next_cursor: None,
            truncated: false,
        };
        let keep = fitting(&containers, budget(&result))
            .max(1)
            .min(containers.len());
        result.truncated = keep < containers.len();
        containers.truncate(keep);
        if more || result.truncated {
            result.next_cursor = Some(format!("c:{}:{}", lasts[keep - 1], containers[keep - 1].id));
        }
        result.containers = containers;
        Ok(result)
    }
}

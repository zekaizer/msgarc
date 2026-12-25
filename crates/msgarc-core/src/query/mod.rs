//! The five read operations behind the MCP tools and the CLI (`docs/design/mcp.md`, "Tools"):
//! `search`, `context`, `range`, `sources` and `containers`. Every one applies the scope filter (R26)
//! and the response limits of `docs/design/security.md`, "Limits".

mod budget;
mod cold;
mod contract;
mod cursor;
mod eval;
mod excerpt;
mod fusion;
mod lines;
mod plan;
mod read;
mod scope;
mod search;
mod senders;
mod would_match;

use std::collections::HashSet;

use jiff::tz::TimeZone;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::config::SourceConfig;
use crate::store::Store;

pub use cold::ColdFiles;
pub use contract::{
    Change, ColdMatches, ContainersArgs, ContextArgs, ContextResult, FilterArg, Line, Matches,
    OneOrMany, Order, QueryError, RangeArgs, SearchArgs, SearchResult, Tool,
};
pub use eval::EvalQuery;
pub(crate) use plan::{ItemFilter, time_bound};
pub use scope::Allow;
pub(crate) use scope::allowed;
pub(crate) use senders::KeptNames;
pub use senders::unmatched_self_names;

use contract::{ContainerRef, QueryResult, SourcesArgs};
use eval::{EvalScore, Ranking};
use excerpt::cut;
use scope::{SourceInfo, VISIBLE, Visible, visible};

/// The archive as the query operations see it: a connection, the configured sources (whose restrictions
/// are not stored) and the time zone for dates without an offset and for returned timestamps.
pub struct Archive<'a> {
    pub store: &'a Store,
    pub sources: &'a [SourceConfig],
    pub tz: TimeZone,
    /// Semantic search, when embedding is on.
    pub semantic: Option<&'a dyn SemanticSource>,
    /// Lines show recipient addresses, and the recipient filter matches them.
    pub addresses: bool,
    /// The index files of the cold sources; None where the archive answers for itself alone.
    pub cold: Option<&'a dyn ColdFiles>,
}

/// What the semantic half of a search needs: the vector of the query and the index of the model.
pub trait SemanticSource {
    /// The query's vector and the vector index, or why semantic search cannot run now: the endpoint
    /// did not answer within the query timeout, or the model changed.
    fn prepare(
        &self,
        store: &Store,
        query: &str,
    ) -> std::result::Result<(Vec<f32>, std::sync::Arc<crate::search::vector::VectorIndex>), String>;

    /// How the semantic half of a search ended: None when it ranked chunks, else why the search
    /// answers with keyword results only.
    fn report(&self, failure: Option<&str>);
}

impl Archive<'_> {
    /// The scores of the three rankings on `query`, or None when it has no relevant item that the
    /// archive holds.
    pub fn evaluate(
        &self,
        allow: &Allow,
        query: &EvalQuery,
    ) -> QueryResult<Option<Vec<EvalScore>>> {
        let mut relevant = HashSet::new();
        for item in &query.relevant {
            let id: Option<i64> = self
                .store
                .conn()
                .prepare_cached(
                    "SELECT i.id FROM items i JOIN sources s ON s.id = i.source_id WHERE s.name = ?1 AND i.src_item_id = ?2",
                )?
                .query_row(params![item.source, item.id], |row| row.get(0))
                .optional()?;
            relevant.extend(id);
        }
        if relevant.is_empty() {
            return Ok(None);
        }
        let mut args = query.search.clone();
        args.limit = Some(10);
        let mut scores = Vec::new();
        for ranking in [Ranking::Keyword, Ranking::Semantic, Ranking::Hybrid] {
            let result = self.search_as(allow, &args, ranking)?;
            let lines: HashSet<i64> = result
                .hits
                .iter()
                .flat_map(|hit| hit.lines.iter().map(|line| line.item_id))
                .collect();
            let matched: HashSet<i64> = result
                .hits
                .iter()
                .flat_map(|hit| {
                    hit.lines
                        .iter()
                        .filter(|line| line.hit)
                        .map(|line| line.item_id)
                        .chain([hit.anchor_item_id])
                })
                .collect();
            let first = result.hits.iter().position(|hit| {
                hit.lines
                    .iter()
                    .any(|line| relevant.contains(&line.item_id))
            });
            let share = |found: &HashSet<i64>| {
                relevant.intersection(found).count() as f64 / relevant.len() as f64
            };
            scores.push(EvalScore {
                ranking,
                recall_lines: share(&lines),
                recall_matched: share(&matched),
                reciprocal_rank: first.map_or(0.0, |rank| 1.0 / (rank as f64 + 1.0)),
                semantic: result.semantic,
            });
        }
        Ok(Some(scores))
    }
}

/// The columns `ItemRow::read` takes, from `items i`.
const ITEM: &str = concat!(
    "i.id, i.source_id, i.container_id, i.src_item_id, i.ts_ms, i.seq, i.sender_name, i.title, i.text, i.reply_to, ",
    crate::store::attachment_names_sql!(),
    ", i.folder, i.category || '/' || i.category_name, i.edited_ms"
);

/// `seq` of an item that has none, as it sorts: before every number.
pub(crate) const NO_SEQ: i64 = i64::MIN;

#[derive(Debug, Clone)]
struct ItemRow {
    id: i64,
    source_id: i64,
    container_id: i64,
    src_item_id: String,
    ts_ms: i64,
    seq: Option<i64>,
    sender: Option<String>,
    title: Option<String>,
    text: String,
    reply_to: Option<String>,
    /// The names of the attachments, in their order.
    attachments: Vec<String>,
    folder: Option<String>,
    /// `class/name`.
    category: Option<String>,
    edited_ms: Option<i64>,
    /// The item is in a cold source and its text cannot be read now.
    unread: bool,
}

impl ItemRow {
    fn read(row: &rusqlite::Row) -> rusqlite::Result<ItemRow> {
        Ok(ItemRow {
            id: row.get(0)?,
            source_id: row.get(1)?,
            container_id: row.get(2)?,
            src_item_id: row.get(3)?,
            ts_ms: row.get(4)?,
            seq: row.get(5)?,
            sender: row.get(6)?,
            title: row.get(7)?,
            text: row.get(8)?,
            reply_to: row.get(9)?,
            attachments: crate::store::attachment_names(row, 10)?,
            folder: row.get(11)?,
            category: row.get(12)?,
            edited_ms: row.get(13)?,
            unread: false,
        })
    }

    /// The position in the order of a container: `(ts_ms, seq, id)`.
    fn key(&self) -> (i64, i64, i64) {
        (self.ts_ms, self.seq.unwrap_or(NO_SEQ), self.id)
    }
}

fn arguments<T: serde::de::DeserializeOwned>(args: serde_json::Value) -> QueryResult<T> {
    // A tool without arguments may be called with none at all.
    let args = if args.is_null() {
        serde_json::Value::Object(Default::default())
    } else {
        args
    };
    serde_json::from_value(args).map_err(|error| QueryError::BadArgument(error.to_string()))
}

fn answer<T: Serialize>(result: &T, count: usize) -> QueryResult<(serde_json::Value, usize)> {
    Ok((
        serde_json::to_value(result).expect("answers serialize"),
        count,
    ))
}

impl Archive<'_> {
    /// Runs `tool` with arguments in their JSON form. Returns the answer and the number of hits,
    /// items, sources or containers it holds.
    pub fn call(
        &self,
        allow: &Allow,
        tool: Tool,
        args: serde_json::Value,
    ) -> QueryResult<(serde_json::Value, usize)> {
        // One read transaction: every statement of the call sees the same snapshot of the archive.
        let snapshot = self.store.conn().unchecked_transaction()?;
        let answer = match self.cold_source(allow, tool, &args)? {
            Some(source) => self.ask_cold(&source, allow, tool, &args),
            None => self.dispatch(allow, tool, args),
        };
        snapshot.finish()?;
        answer
    }

    fn dispatch(
        &self,
        allow: &Allow,
        tool: Tool,
        args: serde_json::Value,
    ) -> QueryResult<(serde_json::Value, usize)> {
        match tool {
            Tool::Search => {
                let result = self.search(allow, &arguments(args)?)?;
                answer(&result, result.hits.len())
            }
            Tool::Context => {
                let result = self.context(allow, &arguments(args)?)?;
                answer(&result, result.items.len())
            }
            Tool::Range => {
                let result = self.range(allow, &arguments(args)?)?;
                answer(&result, result.items.len())
            }
            Tool::Sources => {
                let SourcesArgs {} = arguments(args)?;
                let result = self.sources(allow)?;
                answer(&result, result.sources.len())
            }
            Tool::Containers => {
                let result = self.containers(allow, &arguments(args)?)?;
                answer(&result, result.containers.len())
            }
        }
    }

    fn visible(&self, allow: &Allow) -> QueryResult<Visible> {
        Ok(visible(self.store, self.sources, allow)?)
    }

    /// RFC 3339 with the offset of the time zone.
    fn ts(&self, ms: i64) -> String {
        match jiff::Timestamp::from_millisecond(ms) {
            Ok(ts) => ts
                .to_zoned_datetime(self.tz.clone())
                .strftime("%Y-%m-%dT%H:%M:%S%.f%:z")
                .to_string(),
            Err(_) => ms.to_string(),
        }
    }

    fn bound(&self, text: &str, end: bool) -> QueryResult<i64> {
        time_bound(&self.tz, text, end)
    }

    fn bounds(
        &self,
        from: Option<&String>,
        to: Option<&String>,
    ) -> QueryResult<(Option<i64>, Option<i64>)> {
        Ok((
            from.map(|from| self.bound(from, false)).transpose()?,
            to.map(|to| self.bound(to, true)).transpose()?,
        ))
    }

    /// `row` with its text, which the row of a cold source does not hold.
    fn with_text(&self, mut row: ItemRow) -> QueryResult<ItemRow> {
        let text = self.store.text(row.id, std::mem::take(&mut row.text))?;
        row.unread = text.is_none();
        row.text = text.unwrap_or_default();
        Ok(row)
    }

    /// The rows of a statement on `ITEM`, with their texts.
    fn rows(
        &self,
        rows: impl Iterator<Item = rusqlite::Result<ItemRow>>,
    ) -> QueryResult<Vec<ItemRow>> {
        rows.map(|row| self.with_text(row?)).collect()
    }

    /// A visible item by id.
    fn item(&self, visible: &Visible, id: i64) -> QueryResult<ItemRow> {
        let sql = format!("SELECT {ITEM} FROM items i WHERE i.id = ?3 AND {VISIBLE}");
        let row = self
            .store
            .conn()
            .prepare_cached(&sql)?
            .query_row(params![visible.all(), visible.deny, id], ItemRow::read)
            .optional()?
            .ok_or_else(|| QueryError::NotFound(format!("there is no item with id {id}")))?;
        self.with_text(row)
    }

    /// The name of a container, which the caller knows to exist.
    fn container_ref(&self, id: i64) -> QueryResult<ContainerRef> {
        let name: Option<String> = self
            .store
            .conn()
            .prepare_cached("SELECT name FROM containers WHERE id = ?1")?
            .query_row([id], |row| row.get(0))?;
        Ok(ContainerRef {
            id,
            name: name.as_deref().map(|name| cut(name).0),
        })
    }

    /// Up to `count` visible items next to `row` in its container, nearest first.
    fn neighbours(
        &self,
        visible: &Visible,
        row: &ItemRow,
        before: bool,
        count: usize,
    ) -> QueryResult<Vec<ItemRow>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let (compare, order) = if before { ("<", "DESC") } else { (">", "ASC") };
        let sql = format!(
            "SELECT {ITEM} FROM items i
             WHERE i.container_id = ?3 AND {VISIBLE}
               AND (i.ts_ms, coalesce(i.seq, {NO_SEQ}), i.id) {compare} (?4, ?5, ?6)
             ORDER BY i.ts_ms {order}, i.seq {order}, i.id {order}
             LIMIT ?7"
        );
        let (ts, seq, id) = row.key();
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let rows = statement.query_map(
            params![
                visible.all(),
                visible.deny,
                row.container_id,
                ts,
                seq,
                id,
                count as i64
            ],
            ItemRow::read,
        )?;
        self.rows(rows)
    }

    /// `row` with `around` visible items on each side, in container order.
    fn window(
        &self,
        visible: &Visible,
        row: &ItemRow,
        before: usize,
        after: usize,
    ) -> QueryResult<Vec<ItemRow>> {
        let mut rows = self.neighbours(visible, row, true, before)?;
        rows.reverse();
        rows.push(row.clone());
        rows.extend(self.neighbours(visible, row, false, after)?);
        Ok(rows)
    }

    fn source_of(&self, visible: &Visible, row: &ItemRow) -> (String, String) {
        visible
            .get(row.source_id)
            .map(|source| (source.name.clone(), source.kind.clone()))
            .unwrap_or_default()
    }

    /// The `search` tool: the hits of both rankings, and what the items the scope sees say about the
    /// words and the arguments of the request (R45).
    pub fn search(&self, allow: &Allow, args: &SearchArgs) -> QueryResult<SearchResult> {
        self.search_within(allow, args, crate::search::MAX_EXAMINED)
    }

    /// A container that holds at least one visible item, with its source.
    fn visible_container<'v>(
        &self,
        visible: &'v Visible,
        id: i64,
    ) -> QueryResult<(ContainerRef, &'v SourceInfo)> {
        let sql = format!(
            "SELECT c.name, c.source_id FROM containers c
             WHERE c.id = ?3 AND EXISTS (SELECT 1 FROM items i WHERE i.container_id = c.id AND {VISIBLE})"
        );
        let found: Option<(Option<String>, i64)> = self
            .store
            .conn()
            .prepare_cached(&sql)?
            .query_row(params![visible.all(), visible.deny, id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let missing = || QueryError::NotFound(format!("there is no container with id {id}"));
        let (name, source_id) = found.ok_or_else(missing)?;
        let source = visible.get(source_id).ok_or_else(missing)?;
        Ok((
            ContainerRef {
                id,
                name: name.as_deref().map(|name| cut(name).0),
            },
            source,
        ))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod hybrid_tests;

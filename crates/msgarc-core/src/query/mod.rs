//! The five read operations behind the MCP tools and the CLI (`docs/design/mcp.md`, "Tools"):
//! `search`, `context`, `range`, `sources` and `containers`. Every one applies the scope filter (R26)
//! and the response limits of `docs/design/security.md`, "Limits".

mod budget;
mod cold;
mod contract;
mod cursor;
mod eval;
mod excerpt;
mod plan;
mod scope;
mod senders;
mod would_match;

use std::collections::HashSet;
use std::sync::Arc;

use jiff::tz::TimeZone;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::config::SourceConfig;
use crate::search::{self, Direction, Key, Mode};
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

use budget::{budget, chars, fit, fitting};
use contract::{
    ContainerRef, ContainerSummary, ContainersResult, LineReaction, LineRecipient,
    MAX_ADDRESS_CHARS, MAX_ATTACHMENT_NAME_CHARS, MAX_ATTACHMENTS, MAX_NAME_CHARS, MAX_REACTIONS,
    MAX_RECIPIENTS, MAX_TEXT_CHARS, Matched, QueryResult, RangeResult, SearchHit, Semantic,
    SourceSummary, SourcesArgs, SourcesResult,
};
use cursor::parse_cursor;
use eval::{EvalScore, Ranking};
use excerpt::{cut, cut_at, match_start, match_terms};
use plan::{Plan, Query, bounded, categories, query_words};
use scope::{SourceInfo, VISIBLE, Visible, visible};
use senders::SenderNames;
use would_match::changes;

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
    ) -> std::result::Result<(Vec<f32>, std::sync::Arc<search::vector::VectorIndex>), String>;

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

/// Each ranking contributes `1 / (RRF_K + rank)` to a unit's fused score.
const RRF_K: f64 = 60.0;
/// Items and chunks each ranking contributes to the fusion.
const CANDIDATES: usize = 100;

/// What one search hit is made of: a chunk, or a single item that is in no usable chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Unit {
    Chunk(i64),
    Item(i64),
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

    /// The line of `row`, whose text starts at its character `start`, which is inside it or 0.
    fn line(&self, row: &ItemRow, hit: bool, start: usize) -> QueryResult<Line> {
        let begin = row
            .text
            .char_indices()
            .nth(start)
            .map_or(row.text.len(), |(at, _)| at);
        let (text, more) = cut(&row.text[begin..]);
        let whole = start == 0 && !more;
        let (sender, cut_sender) = cut(row.sender.as_deref().unwrap_or(""));
        let title = row.title.as_deref().map(cut);
        let (source_item_id, cut_id) = cut(&row.src_item_id);
        let folder = row.folder.as_deref().map(cut);
        let mut statement = self.store.conn().prepare_cached(
            "SELECT role, name, address FROM item_recipients WHERE item_id = ?1 ORDER BY pos LIMIT ?2",
        )?;
        let mut cut_recipient = false;
        let mut recipients = statement
            .query_map(params![row.id, MAX_RECIPIENTS as i64 + 1], |r| {
                let role: String = r.get(0)?;
                let mut cut_to = |text: Option<String>, max: usize| {
                    text.map(|text| {
                        let (text, was_cut) = cut_at(&text, max);
                        cut_recipient |= was_cut;
                        text
                    })
                };
                Ok(LineRecipient {
                    // The schema admits to and cc only.
                    role: if role == "cc" {
                        msgarc_protocol::Role::Cc
                    } else {
                        msgarc_protocol::Role::To
                    },
                    name: cut_to(r.get(1)?, MAX_NAME_CHARS),
                    address: cut_to(
                        if self.addresses { r.get(2)? } else { None },
                        MAX_ADDRESS_CHARS,
                    ),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let cut_recipients = cut_recipient || recipients.len() > MAX_RECIPIENTS;
        recipients.truncate(MAX_RECIPIENTS);
        let mut cut_attachments = row.attachments.len() > MAX_ATTACHMENTS;
        let attachments = row
            .attachments
            .iter()
            .take(MAX_ATTACHMENTS)
            .map(|name| {
                let (name, was_cut) = cut_at(name, MAX_ATTACHMENT_NAME_CHARS);
                cut_attachments |= was_cut;
                name
            })
            .collect();
        let mut cut_reactor = false;
        let mut all = 0;
        let mut statement = self.store.conn().prepare_cached(
            "SELECT key, count(*),
                    json_group_array(sender_name ORDER BY coalesce(ts_ms, observed_ms), pos)
                        FILTER (WHERE sender_name IS NOT NULL),
                    min(ts_ms), min(observed_ms) FILTER (WHERE ts_ms IS NULL), count(*) OVER ()
             FROM item_reactions WHERE item_id = ?1 GROUP BY key
             ORDER BY min(coalesce(ts_ms, observed_ms)), min(pos) LIMIT ?2",
        )?;
        let reactions = statement
            .query_map(params![row.id, MAX_REACTIONS as i64], |r| {
                let names: String = r.get(2)?;
                let names: Vec<String> =
                    serde_json::from_str(&names).expect("json_group_array gives an array of texts");
                let by = names
                    .iter()
                    .take(MAX_REACTIONS)
                    .map(|name| {
                        let (name, cut_name) = cut(name);
                        cut_reactor |= cut_name;
                        name
                    })
                    .collect();
                all = r.get::<_, i64>(5)? as usize;
                Ok(LineReaction {
                    key: r.get(0)?,
                    count: r.get::<_, i64>(1)? as usize,
                    by,
                    at: r.get::<_, Option<i64>>(3)?.map(|ms| self.ts(ms)),
                    not_after: r.get::<_, Option<i64>>(4)?.map(|ms| self.ts(ms)),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let reactions_more = all.saturating_sub(reactions.len());
        Ok(Line {
            item_id: row.id,
            source_item_id,
            ts: self.ts(row.ts_ms),
            sender,
            truncated: !whole
                || cut_sender
                || cut_id
                || cut_recipients
                || cut_attachments
                || cut_reactor
                || title.as_ref().is_some_and(|(_, cut)| *cut)
                || folder.as_ref().is_some_and(|(_, cut)| *cut),
            title: title.map(|(title, _)| title),
            text,
            text_offset: start,
            next_offset: more.then_some(start + MAX_TEXT_CHARS),
            text_chars: (!whole).then(|| row.text.chars().count()),
            recipients,
            folder: folder.map(|(folder, _)| folder),
            category: row.category.clone(),
            attachments,
            edited_at: row.edited_ms.map(|ms| self.ts(ms)),
            reactions,
            reactions_more,
            text_unavailable: row.unread,
            hit,
        })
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

    /// The chunk an item belongs to, the first part of a split item, when no item of it is hidden or
    /// deleted.
    fn chunk_of(&self, item: i64, deny: i64) -> QueryResult<Option<i64>> {
        Ok(self
            .store
            .conn()
            .prepare_cached(
                "SELECT k.id FROM chunk_items ci JOIN chunks k ON k.id = ci.chunk_id
                 WHERE ci.item_id = ?1 AND NOT EXISTS (
                     SELECT 1 FROM chunk_items o JOIN items i ON i.id = o.item_id
                     WHERE o.chunk_id = k.id AND (i.deleted_at IS NOT NULL OR (i.restriction_mask & ?2) != 0))
                 ORDER BY k.part_no, k.id LIMIT 1",
            )?
            .query_row(params![item, deny], |row| row.get(0))
            .optional()?)
    }

    fn text_hash(&self, chunk: i64) -> QueryResult<Vec<u8>> {
        Ok(self
            .store
            .conn()
            .prepare_cached("SELECT text_hash FROM chunks WHERE id = ?1")?
            .query_row([chunk], |row| row.get(0))?)
    }

    /// The visible items of a chunk, in container order.
    fn chunk_rows(&self, visible: &Visible, chunk: i64) -> QueryResult<Vec<ItemRow>> {
        let sql = format!(
            "SELECT {ITEM} FROM chunk_items ci JOIN items i ON i.id = ci.item_id
             WHERE ci.chunk_id = ?3 AND {VISIBLE} ORDER BY i.ts_ms, i.seq, i.id"
        );
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let rows =
            statement.query_map(params![visible.all(), visible.deny, chunk], ItemRow::read)?;
        self.rows(rows)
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
        self.search_within(allow, args, search::MAX_EXAMINED)
    }

    /// `search`, with a count and a page in time order that each examine at most `bound` rows.
    fn search_within(
        &self,
        allow: &Allow,
        args: &SearchArgs,
        bound: usize,
    ) -> QueryResult<SearchResult> {
        let plan = Plan::of(args)?;
        let visible = self.visible(allow)?;
        let query = plan.query();
        let words = query.map_or_else(Vec::new, |query| query_words(query.text));
        let names = self.sender_names(&visible, args, &words)?;
        // `sender` may name someone of a cold source that the search covers; the words of the query
        // are looked up in the names of the archive alone.
        let senders = self.with_cold_senders(allow, &visible, &names, args);
        let filter = self.item_filter(&visible, &senders, args)?;
        let searched = query.map(|query| &query.words);
        let (semantic, hits, page) = match &plan {
            Plan::Relevance { query, limit } => {
                let (semantic, hits) =
                    self.ranked(&visible, &filter, query, args, *limit, Ranking::Hybrid)?;
                (semantic, hits, None)
            }
            Plan::Timeline {
                direction,
                after,
                limit,
                ..
            } => {
                let page = search::page(
                    self.store, searched, &filter, *direction, *after, *limit, bound,
                )?;
                let hits = self.listed(&visible, &page.keys, query)?;
                (Semantic::Disabled, hits, Some((*direction, page)))
            }
        };
        let matches = if args.cursor.is_none() && searched.is_none_or(search::Words::has_terms) {
            // The items the answer shows as selected: by relevance the lines marked `hit`, in time
            // order every hit, which a listing does not mark.
            let shown: HashSet<i64> = match page {
                None => hits
                    .iter()
                    .flat_map(|hit| hit.lines.iter().filter(|line| line.hit))
                    .map(|line| line.item_id)
                    .collect(),
                Some(_) => hits.iter().map(|hit| hit.anchor_item_id).collect(),
            };
            Some(match search::count(self.store, searched, &filter, bound)? {
                Matches::AtLeast(counted) => Matches::AtLeast(counted.max(shown.len())),
                total => total,
            })
        } else {
            None
        };
        // A page that a cursor reached, or that reads on, is part of a read that may select items.
        let found_nothing = hits.is_empty()
            && args.cursor.is_none()
            && page.as_ref().is_none_or(|(_, page)| page.more.is_none());
        let keyword_hit = hits
            .iter()
            .any(|hit| hit.matched.contains(&Matched::Keyword));
        let words_in_no_text = if args.mode == Mode::All && keyword_hit {
            Vec::new()
        } else {
            self.words_in_no_text(&visible, &words, searched)?
        };
        // A name that a text holds as well is still a person, found by `sender`, while a container
        // name that a text holds, such as a mail subject, is found by `query` already.
        let words_in_sender_names = names.naming_words(&words);
        let words_in_container_names =
            self.words_in_container_names(&visible, &words_in_no_text)?;
        let would_match = if found_nothing {
            let listing = match &plan {
                Plan::Timeline {
                    query: None,
                    direction,
                    ..
                } => Some((*direction, bound)),
                _ => None,
            };
            self.would_match(&visible, &senders, args, searched, listing)?
        } else {
            Vec::new()
        };
        let result = SearchResult {
            semantic,
            hits,
            matches,
            order: page.as_ref().map(|(direction, _)| (*direction).into()),
            next_cursor: None,
            words_in_no_text: words_in_no_text.into_iter().map(str::to_string).collect(),
            words_in_sender_names,
            words_in_container_names,
            would_match,
            cold: self.cold_matches(allow, &visible, args),
            truncated: false,
        };
        Ok(fit(
            result,
            page.as_ref().map(|(direction, page)| (*direction, page)),
        ))
    }

    /// The hits of a page in time order: each item alone, as a match of the words of `query` where
    /// given.
    fn listed(
        &self,
        visible: &Visible,
        keys: &[Key],
        query: Option<&Query>,
    ) -> QueryResult<Vec<SearchHit>> {
        let terms = query.map_or_else(Vec::new, |query| match_terms(query.text));
        let matched = query.map_or_else(Vec::new, |_| vec![Matched::Keyword]);
        keys.iter()
            .map(|key| {
                let row = self.item(visible, key.id)?;
                let (source, kind) = self.source_of(visible, &row);
                Ok(SearchHit {
                    anchor_item_id: row.id,
                    matched: matched.clone(),
                    source,
                    kind,
                    container: self.container_ref(row.container_id)?,
                    ts_start: self.ts(row.ts_ms),
                    ts_end: self.ts(row.ts_ms),
                    lines: vec![self.line(
                        &row,
                        query.is_some(),
                        match_start(&row.text, &terms),
                    )?],
                })
            })
            .collect()
    }

    /// `search` with one ranking or both and nothing but its hits, for the evaluation, which scores
    /// the ranking of the request as sent.
    pub fn search_as(
        &self,
        allow: &Allow,
        args: &SearchArgs,
        ranking: Ranking,
    ) -> QueryResult<SearchResult> {
        let Plan::Relevance { query, limit } = Plan::of(args)? else {
            return Err(QueryError::BadArgument(
                "an evaluation question is ranked by relevance: leave order and cursor out"
                    .to_string(),
            ));
        };
        let visible = self.visible(allow)?;
        let names = self.sender_names(&visible, args, &[])?;
        let filter = self.item_filter(&visible, &names, args)?;
        let (semantic, hits) = self.ranked(&visible, &filter, &query, args, limit, ranking)?;
        let result = SearchResult {
            semantic,
            hits,
            matches: None,
            order: None,
            next_cursor: None,
            words_in_no_text: Vec::new(),
            words_in_sender_names: Vec::new(),
            words_in_container_names: Vec::new(),
            would_match: Vec::new(),
            cold: Vec::new(),
            truncated: false,
        };
        Ok(fit(result, None))
    }

    /// The sender names that `args` or `words` need: those of `visible` where the request names a
    /// sender or the query has a word to look up, and none otherwise, which then nothing reads. The
    /// names of the last pass on the connection serve while the archive and the scope are the same.
    fn sender_names(
        &self,
        visible: &Visible,
        args: &SearchArgs,
        words: &[&str],
    ) -> QueryResult<Arc<SenderNames>> {
        if args.sender.is_none() && words.is_empty() {
            return Ok(Arc::default());
        }
        let conn = self.store.conn();
        let archive = (
            conn.query_row("PRAGMA data_version", [], |row| row.get(0))?,
            conn.total_changes(),
        );
        let scope = (visible.all(), visible.deny);
        let mut kept = self.store.sender_names.borrow_mut();
        if let Some(kept) = kept
            .as_ref()
            .filter(|kept| kept.archive == archive && kept.scope == scope)
        {
            return Ok(kept.names.clone());
        }
        let names = Arc::new(SenderNames::read(self.store, visible)?);
        *kept = Some(KeptNames {
            archive,
            scope,
            names: names.clone(),
        });
        Ok(names)
    }

    /// The filter that the request `args` searches with, `sender` resolved against `names`, or the
    /// tool error of an argument that is malformed or names nothing the scope sees.
    fn item_filter(
        &self,
        visible: &Visible,
        names: &SenderNames,
        args: &SearchArgs,
    ) -> QueryResult<ItemFilter> {
        let (from, to) = self.bounds(args.from.as_ref(), args.to.as_ref())?;
        if let (Some(start), Some(end), Some(from_text), Some(to_text)) =
            (from, to, &args.from, &args.to)
            && start >= end
        {
            return Err(QueryError::BadArgument(format!(
                "from {from_text:?} is not earlier than to {to_text:?}, so the time span is empty"
            )));
        }
        for id in args.container_id.iter().flat_map(OneOrMany::to_vec) {
            self.visible_container(visible, id)?;
        }
        let senders = match args.sender.as_deref() {
            None => None,
            Some(sender) => {
                let part = crate::text::normalize(sender.trim());
                // A blank part is part of every name, or of every name with a space, and would
                // select nearly everything under the name of a filter.
                if part.trim().is_empty() {
                    return Err(QueryError::BadArgument(format!(
                        "sender {sender:?} is blank; a sender needs a part of a name, as the lines of hits show it"
                    )));
                }
                let held: Vec<String> =
                    names.holding(&part).map(|(name, _)| name.clone()).collect();
                if held.is_empty() {
                    return Err(QueryError::NotFound(format!(
                        "there is no sender whose name holds {sender:?}; sender matches a part of the name as the lines of hits show it"
                    )));
                }
                Some(held)
            }
        };
        Ok(ItemFilter {
            deny: visible.deny,
            sources: visible.select(args.source.as_ref(), args.kind.as_ref())?,
            containers: args.container_id.as_ref().map(OneOrMany::to_vec),
            from,
            to,
            senders,
            recipient: args.recipient.as_deref().map(crate::text::normalize),
            folder: args.folder.as_deref().map(crate::text::normalize),
            categories: categories(args.category.as_ref())?,
            addresses: self.addresses,
        })
    }

    /// The words that the title, the text and the attachment names of no visible item hold, in any
    /// category. A word that is the whole of `searched`, the words of the request, is looked up with
    /// them, which keep the checks of the request.
    fn words_in_no_text<'w>(
        &self,
        visible: &Visible,
        words: &[&'w str],
        searched: Option<&search::Words>,
    ) -> QueryResult<Vec<&'w str>> {
        let everything = ItemFilter::everything(visible);
        let mut absent = Vec::new();
        for word in words {
            let alone = search::Words::new(word, Mode::All);
            let alone = searched
                .filter(|searched| searched.same_as(&alone))
                .unwrap_or(&alone);
            if !search::has_match(self.store, Some(alone), &everything, None)? {
                absent.push(*word);
            }
        }
        Ok(absent)
    }

    /// The words that are part of the name of a container with a visible item, as the `query` of
    /// `containers` matches a name: both normalized.
    fn words_in_container_names(
        &self,
        visible: &Visible,
        words: &[&str],
    ) -> QueryResult<Vec<String>> {
        let wanted: Vec<String> = words
            .iter()
            .map(|word| crate::text::normalize(word))
            .collect();
        let mut found = vec![false; words.len()];
        let mut statement = self.store.conn().prepare_cached(&format!(
            "SELECT c.name FROM containers c
             WHERE EXISTS (SELECT 1 FROM items i WHERE i.container_id = c.id AND {VISIBLE})"
        ))?;
        let mut names = statement.query(params![visible.all(), visible.deny])?;
        while found.contains(&false) {
            let Some(row) = names.next()? else { break };
            let name: Option<String> = row.get(0)?;
            let name = crate::text::normalize(name.as_deref().unwrap_or(""));
            for (found, wanted) in found.iter_mut().zip(&wanted) {
                *found |= name.contains(wanted.as_str());
            }
        }
        Ok(words
            .iter()
            .zip(found)
            .filter(|(_, found)| *found)
            .map(|(word, _)| word.to_string())
            .collect())
    }

    /// The changes of `args`, a request without hits, that give a keyword match: every single change
    /// that does, or else the first combined change that does. A listing passes the `page` it reads,
    /// and a change matches only where the first page of the changed listing would hold a hit. A
    /// change that keeps the mode looks up `searched`, the words of the request; the others share the
    /// words of the other mode.
    fn would_match(
        &self,
        visible: &Visible,
        names: &SenderNames,
        args: &SearchArgs,
        searched: Option<&search::Words>,
        page: Option<(Direction, usize)>,
    ) -> QueryResult<Vec<Change>> {
        let other_mode = std::cell::OnceCell::new();
        let matches = |change: &Change| -> QueryResult<bool> {
            let changed = change.applied_to(args);
            let filter = self.item_filter(visible, names, &changed)?;
            let words = match changed.query_text() {
                None => None,
                Some(_) if changed.mode == args.mode && searched.is_some() => searched,
                Some(query) => {
                    Some(other_mode.get_or_init(|| search::Words::new(query, changed.mode)))
                }
            };
            Ok(search::has_match(self.store, words, &filter, page)?)
        };
        let (single, combined) = changes(&self.changeable(args));
        let mut matching = Vec::new();
        for change in single {
            if matches(&change)? {
                matching.push(change);
            }
        }
        if matching.is_empty() {
            for change in combined {
                if matches(&change)? {
                    return Ok(vec![change]);
                }
            }
        }
        Ok(matching)
    }

    /// The `limit` best hits of `query` in `args`, whose filter is `filter`, under `ranking`, before the
    /// size limit.
    fn ranked(
        &self,
        visible: &Visible,
        filter: &ItemFilter,
        query: &Query,
        args: &SearchArgs,
        limit: usize,
        ranking: Ranking,
    ) -> QueryResult<(Semantic, Vec<SearchHit>)> {
        // The semantic ranking, when embedding is on and the request wants it.
        let mut semantic = Semantic::Disabled;
        // Each chunk with its first item that meets the filter.
        let mut by_meaning: Vec<(i64, i64)> = Vec::new();
        if let Some(source) = self
            .semantic
            .filter(|_| args.semantic && ranking != Ranking::Keyword)
        {
            match source.prepare(self.store, query.text) {
                Ok((vector, index)) => {
                    semantic = Semantic::Ok;
                    let sources: Vec<i64> =
                        serde_json::from_str(&filter.sources).expect("ids serialize");
                    let containers = args.container_id.as_ref().map(OneOrMany::to_vec);
                    let chunk_filter = search::vector::ChunkFilter {
                        sources: &sources,
                        containers: containers.as_deref(),
                        from: filter.from,
                        to: filter.to,
                        deny: visible.deny,
                        categories: &filter.categories,
                        senders: filter.senders.as_deref(),
                        item: filter.item(),
                    };
                    // A failing semantic half leaves the keyword hits.
                    match index.search(self.store, &vector, &chunk_filter, CANDIDATES) {
                        Ok(chunks) => {
                            by_meaning = chunks
                                .into_iter()
                                .map(|(chunk, _, item)| (chunk, item))
                                .collect();
                            source.report(None);
                        }
                        Err(error) => {
                            semantic = Semantic::Unavailable;
                            source.report(Some(&error.to_string()));
                        }
                    }
                }
                Err(why) => {
                    semantic = Semantic::Unavailable;
                    source.report(Some(&why));
                }
            }
        }
        let fusing = semantic == Semantic::Ok;
        // More than `limit` even without fusion: a unit that folds into an earlier hit takes no place.
        let found = if ranking == Ranking::Semantic {
            Vec::new()
        } else {
            search::keyword_search(self.store, &query.words, filter, CANDIDATES)?
        };
        let matched: HashSet<i64> = found.iter().map(|hit| hit.id).collect();
        let terms = match_terms(query.text);

        // Fusion units, each with its semantic rank and its keyword rank: its place among the units in
        // the order of their best items, so that the items of one chunk take one rank. Chunks of one
        // text are one unit, the first of them in keyword order and then in semantic order, and take
        // one rank in each ranking.
        let mut by_text: std::collections::HashMap<Vec<u8>, Unit> = Default::default();
        let mut one = |unit: Unit| -> QueryResult<Unit> {
            match unit {
                Unit::Chunk(chunk) => Ok(*by_text.entry(self.text_hash(chunk)?).or_insert(unit)),
                Unit::Item(_) => Ok(unit),
            }
        };
        let mut units: Vec<Unit> = Vec::new();
        let mut keyword_rank: std::collections::HashMap<Unit, usize> = Default::default();
        for hit in &found {
            let unit = if fusing {
                one(self
                    .chunk_of(hit.id, visible.deny)?
                    .map_or(Unit::Item(hit.id), Unit::Chunk))?
            } else {
                Unit::Item(hit.id)
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = keyword_rank.entry(unit) {
                slot.insert(units.len());
                units.push(unit);
            }
        }
        let mut semantic_rank: std::collections::HashMap<Unit, usize> = Default::default();
        for (chunk, _) in &by_meaning {
            let unit = one(Unit::Chunk(*chunk))?;
            let rank = semantic_rank.len();
            if let std::collections::hash_map::Entry::Vacant(slot) = semantic_rank.entry(unit) {
                slot.insert(rank);
                if !keyword_rank.contains_key(&unit) {
                    units.push(unit);
                }
            }
        }
        let meets: std::collections::HashMap<i64, i64> = by_meaning.iter().copied().collect();
        let score = |unit: &Unit| {
            let part =
                |rank: Option<&usize>| rank.map_or(0.0, |rank| 1.0 / (RRF_K + *rank as f64 + 1.0));
            part(keyword_rank.get(unit)) + part(semantic_rank.get(unit))
        };
        // Stable: a tie keeps the keyword order, then the semantic order.
        units.sort_by(|a, b| score(b).total_cmp(&score(a)));
        // The hit that shows each item as a line.
        let mut shown: std::collections::HashMap<i64, usize> = Default::default();
        // Where the line of each item that matched starts: once per item, which windows can share.
        let mut starts: std::collections::HashMap<i64, usize> = Default::default();
        let mut hits: Vec<SearchHit> = Vec::new();
        for unit in units {
            if hits.len() == limit {
                break;
            }
            let rows = match unit {
                Unit::Item(id) => {
                    let row = self.item(visible, id)?;
                    self.window(visible, &row, 2, 2)?
                }
                Unit::Chunk(chunk) => self.chunk_rows(visible, chunk)?,
            };
            let Some(first) = rows.first() else { continue };
            let anchor = match unit {
                Unit::Item(id) => rows.iter().find(|row| row.id == id).unwrap_or(first),
                Unit::Chunk(chunk) => found
                    .iter()
                    .find_map(|hit| rows.iter().find(|row| row.id == hit.id))
                    .or_else(|| rows.iter().find(|row| meets.get(&chunk) == Some(&row.id)))
                    .unwrap_or(first),
            };
            let mut how = Vec::new();
            if keyword_rank.contains_key(&unit) {
                how.push(Matched::Keyword);
            }
            if semantic_rank.contains_key(&unit) {
                how.push(Matched::Semantic);
            }
            // A unit whose anchor an earlier hit shows adds its rankings to that hit, so that no hit
            // grows past its window and a run of matches does not take every place of the limit.
            if let Some(&earlier) = shown.get(&anchor.id) {
                let matched = &mut hits[earlier].matched;
                matched.extend(how);
                matched.sort();
                matched.dedup();
                continue;
            }
            for row in &rows {
                shown.entry(row.id).or_insert(hits.len());
            }
            let (source, kind) = self.source_of(visible, anchor);
            hits.push(SearchHit {
                anchor_item_id: anchor.id,
                matched: how,
                source,
                kind,
                container: self.container_ref(anchor.container_id)?,
                ts_start: self.ts(first.ts_ms),
                ts_end: self.ts(rows.last().map_or(first.ts_ms, |last| last.ts_ms)),
                lines: rows
                    .iter()
                    .map(|row| {
                        let hit = matched.contains(&row.id);
                        let start = if hit {
                            *starts
                                .entry(row.id)
                                .or_insert_with(|| match_start(&row.text, &terms))
                        } else {
                            0
                        };
                        self.line(row, hit, start)
                    })
                    .collect::<QueryResult<_>>()?,
            });
        }
        Ok((semantic, hits))
    }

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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod hybrid_tests;

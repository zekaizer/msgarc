//! Keyword search over the FTS index (R4).

use std::cell::RefCell;
use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Result;

pub mod semantic;
pub mod vector;
use crate::query::{ItemFilter, Matches, NO_SEQ};
use crate::store::Store;
use crate::text::{Term, match_expr, normalize, translate_query};

/// How the terms of a query combine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Every term must match.
    #[default]
    All,
    /// At least one term must match.
    Any,
}

/// One keyword hit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeywordHit {
    pub id: i64,
    /// BM25; lower is better.
    pub score: f64,
}

/// The categories of a search whose request names none: everything but `noise`. A JSON array, as
/// `category_sql` takes it.
pub(crate) const DEFAULT_CATEGORIES: &str = r#"["none","auto"]"#;

/// Every category, for a scan that leaves nothing out.
pub(crate) const EVERY_CATEGORY: &str = r#"["none","auto","noise"]"#;

/// The condition that the item `i` has one of the categories in the JSON array bound to parameter
/// `param`: `none`, a class, or `class/name`. Never NULL - a caller may negate it.
pub(crate) fn category_sql(param: usize) -> String {
    format!(
        "(coalesce(i.category, 'none') IN (SELECT value FROM json_each(?{param}))
          OR coalesce(i.category || '/' || i.category_name, '') IN (SELECT value FROM json_each(?{param})))"
    )
}

/// Rows a count or a page in time order examines at most, where a row is examined as `scan` says. A
/// count that stops there is a lower bound, and a page that stops there reads on from the last row it
/// examined.
pub(crate) const MAX_EXAMINED: usize = 10_000;

/// Rows whose text a scan of a cold source checks at most: each text is read from the source.
const MAX_COLD_CHECKS: usize = 1_000;

/// A time order across containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Oldest,
    Newest,
}

/// The place of an item in time order: the order of `ItemRow::key` in a container, across containers.
/// `seq` is `NO_SEQ` where the item has none, and `id` breaks every tie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Key {
    pub ts_ms: i64,
    pub seq: i64,
    pub id: i64,
}

/// The words of a query as the index searches them (`text::translate_query`), and the checks the
/// index cannot make. One value serves one request: it keeps the outcome of each check, so that the
/// scans of a request read the text of an item once.
pub(crate) struct Words {
    terms: Vec<Term>,
    mode: Mode,
    /// The outcome of `hold` by item id.
    held: RefCell<HashMap<i64, bool>>,
}

impl Words {
    pub(crate) fn new(query: &str, mode: Mode) -> Words {
        Words {
            terms: translate_query(query),
            mode,
            held: RefCell::default(),
        }
    }

    /// Whether `other` gives the same terms under the same mode, so that a lookup of either finds
    /// the same items.
    pub(crate) fn same_as(&self, other: &Words) -> bool {
        self.mode == other.mode && self.terms == other.terms
    }

    /// Whether a word of the query gives a term that the index searches.
    pub(crate) fn has_terms(&self) -> bool {
        !self.terms.is_empty()
    }

    /// The words as the index alone matches them, without the checks of the texts.
    pub(crate) fn unchecked(mut self) -> Words {
        for term in &mut self.terms {
            term.must_contain.clear();
        }
        self
    }

    /// The FTS5 expression of the terms under `mode`.
    fn expr(&self) -> String {
        match self.mode {
            Mode::All => match_expr(&self.terms),
            Mode::Any => or_expr(self.terms.iter()),
        }
    }

    /// Whether an item the index matched can still fail to hold the words: a term whose phrase is
    /// weaker than the term has parts the text must contain.
    fn checks_rows(&self) -> bool {
        self.terms.iter().any(|term| !term.must_contain.is_empty())
    }

    /// Whether the item `id`, which the index matched, holds the words. One whose text cannot be
    /// read now counts as holding them: nothing but the index can tell.
    fn hold(&self, store: &Store, id: i64) -> Result<bool> {
        if !self.checks_rows() {
            return Ok(true);
        }
        if let Some(held) = self.held.borrow().get(&id) {
            return Ok(*held);
        }
        let held = self.check(store, id)?;
        self.held.borrow_mut().insert(id, held);
        Ok(held)
    }

    /// `hold` for words with checks, reading the item.
    fn check(&self, store: &Store, id: i64) -> Result<bool> {
        let conn = store.conn();
        let (title, text): (Option<String>, String) = conn
            .prepare_cached("SELECT title, text FROM items WHERE id = ?1")?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let Some(text) = store.text(id, text)? else {
            return Ok(true);
        };
        let text = normalize(&text);
        let title = normalize(title.as_deref().unwrap_or(""));
        let in_text = |part: &String| text.contains(part.as_str()) || title.contains(part.as_str());
        let names = if self
            .terms
            .iter()
            .flat_map(|term| &term.must_contain)
            .all(in_text)
        {
            Vec::new()
        } else {
            attachment_names(conn, id)?
        };
        // A part is held by one field: across two, the end of one and the start of the next form
        // strings that neither holds.
        let holds = |term: &Term| {
            term.must_contain
                .iter()
                .all(|part| in_text(part) || names.iter().any(|name| name.contains(part.as_str())))
        };
        Ok(match self.mode {
            Mode::All => self.terms.iter().all(holds),
            Mode::Any => {
                self.terms
                    .iter()
                    .any(|term| !term.must_contain.is_empty() && holds(term))
                    || {
                        // Terms whose phrase is exact need no check against the text; one of them may
                        // be what matched, which only the index can tell.
                        let exact = or_expr(
                            self.terms
                                .iter()
                                .filter(|term| term.must_contain.is_empty()),
                        );
                        !exact.is_empty()
                            && conn
                                .prepare_cached(
                                    "SELECT 1 FROM items_fts WHERE items_fts MATCH ?1 AND rowid = ?2",
                                )?
                                .exists(rusqlite::params![exact, id])?
                    }
            }
        })
    }
}

/// The visible items that `filter` selects and `words` match, best match first.
pub(crate) fn keyword_search(
    store: &Store,
    words: &Words,
    filter: &ItemFilter,
    limit: usize,
) -> Result<Vec<KeywordHit>> {
    let mut hits = Vec::new();
    if limit > 0 {
        scan(store, Some(words), filter, Walk::Ranked, None, |kept| {
            hits.push(KeywordHit {
                id: kept.id,
                score: kept.score,
            });
            hits.len() < limit
        })?;
    }
    Ok(hits)
}

/// Whether `keyword_search` finds at least one item, or without words, whether `filter` selects one.
/// Reads them in no order up to the first one it keeps, or with `page`, as the first page in that
/// direction reads them, examining at most that many rows: a match past them counts as none. Where the
/// check of a cold source stops early, the index alone counts.
pub(crate) fn has_match(
    store: &Store,
    words: Option<&Words>,
    filter: &ItemFilter,
    page: Option<(Direction, usize)>,
) -> Result<bool> {
    let (walk, bound) = match page {
        Some((direction, bound)) => (
            Walk::Time {
                direction,
                after: None,
            },
            Some(bound),
        ),
        None => (Walk::Unordered, None),
    };
    let mut found = false;
    let scanned = scan(store, words, filter, walk, bound, |_| {
        found = true;
        false
    })?;
    Ok(found || (checks_cold(store, words) && scanned != Scanned::Done))
}

/// How many items `keyword_search` finds without a limit, or without words, `filter` selects: every
/// one where the scan ends within `bound` examined rows, and otherwise those among the rows it examined.
pub(crate) fn count(
    store: &Store,
    words: Option<&Words>,
    filter: &ItemFilter,
    bound: usize,
) -> Result<Matches> {
    let mut kept = 0;
    let scanned = scan(store, words, filter, Walk::Unordered, Some(bound), |_| {
        kept += 1;
        true
    })?;
    Ok(match scanned {
        Scanned::Done => Matches::Total(kept),
        Scanned::Bounded { .. } => Matches::AtLeast(kept),
    })
}

/// A page in time order: the items it holds, and where the next page starts when more may follow.
pub(crate) struct Page {
    pub keys: Vec<Key>,
    pub more: Option<Key>,
}

/// The items that `keyword_search` finds without a limit, or without words, `filter` selects, in
/// `direction` after `after` where given: at most `limit`, and fewer, even none, where the page
/// examined `bound` rows first.
pub(crate) fn page(
    store: &Store,
    words: Option<&Words>,
    filter: &ItemFilter,
    direction: Direction,
    after: Option<Key>,
    limit: usize,
    bound: usize,
) -> Result<Page> {
    let mut keys = Vec::new();
    let walk = Walk::Time { direction, after };
    let scanned = scan(store, words, filter, walk, Some(bound), |kept| {
        keys.push(kept.key);
        keys.len() <= limit
    })?;
    let more = if keys.len() > limit {
        keys.truncate(limit);
        keys.last().copied()
    } else {
        match scanned {
            Scanned::Done => None,
            Scanned::Bounded { last } => Some(last),
        }
    };
    Ok(Page { keys, more })
}

/// The order in which `scan` hands over the rows it selects.
#[derive(Debug, Clone, Copy)]
enum Walk {
    /// Best match first, by BM25; with words only.
    Ranked,
    /// In no order.
    Unordered,
    /// In time order, after `after` where given.
    Time {
        direction: Direction,
        after: Option<Key>,
    },
}

/// A row that met every condition of a scan.
#[derive(Debug, Clone, Copy)]
struct Kept {
    id: i64,
    key: Key,
    /// BM25 under `Walk::Ranked`, 0 otherwise; lower is better.
    score: f64,
}

/// How a scan ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scanned {
    /// `visit` stopped it, or no row was left.
    Done,
    /// It examined as many rows as its bound and more were left; `last` is the last row it examined.
    Bounded { last: Key },
}

/// Hands the visible items that `filter` selects and `words`, where given, match to `visit` in the
/// order of `walk`, until `visit` returns false, no row is left, or `bound` rows were examined. A row
/// is examined when the SQL conditions let it through to the checks of `ItemMatch::holds` and
/// `Words::hold`; where the latter reads the texts of a cold source, `MAX_COLD_CHECKS` is a bound as
/// well. So hidden and deleted items, and the items of other senders, never count toward
/// the bound (R26).
fn scan(
    store: &Store,
    words: Option<&Words>,
    filter: &ItemFilter,
    walk: Walk,
    bound: Option<usize>,
    mut visit: impl FnMut(Kept) -> bool,
) -> Result<Scanned> {
    if words.is_some_and(|words| !words.has_terms()) {
        return Ok(Scanned::Done);
    }
    let bound = match bound {
        _ if !checks_cold(store, words) => bound,
        Some(bound) => Some(bound.min(MAX_COLD_CHECKS)),
        None => Some(MAX_COLD_CHECKS),
    };
    let (sql, values) = statement(words, filter, walk);
    let conn = store.conn();
    let mut statement = conn.prepare_cached(&sql)?;
    let mut rows = statement.query(rusqlite::params_from_iter(values))?;
    let item = filter.item();
    let mut examined = 0;
    let mut last = None;
    while let Some(row) = rows.next()? {
        if let (Some(bound), Some(last)) = (bound, last)
            && examined == bound
        {
            return Ok(Scanned::Bounded { last });
        }
        examined += 1;
        let id: i64 = row.get(0)?;
        let key = Key {
            ts_ms: row.get(3)?,
            seq: row.get(4)?,
            id,
        };
        last = Some(key);
        let folder: Option<String> = row.get(1)?;
        if item.holds(conn, id, folder.as_deref())?
            && words.map_or(Ok(true), |words| words.hold(store, id))?
            && !visit(Kept {
                id,
                key,
                score: row.get(2)?,
            })
        {
            break;
        }
    }
    Ok(Scanned::Done)
}

/// Whether a scan reads the texts of a cold source to check `words`.
fn checks_cold(store: &Store, words: Option<&Words>) -> bool {
    store.is_cold() && words.is_some_and(Words::checks_rows)
}

/// The statement of a scan, with its parameters: the id, the folder, the score and the place in time
/// order of each row that the conditions SQL can check let through, in the order of `walk`.
fn statement(
    words: Option<&Words>,
    filter: &ItemFilter,
    walk: Walk,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    let mut bind = |value: rusqlite::types::Value| {
        values.push(value);
        values.len()
    };
    let mut conditions = Vec::new();
    let from = match words {
        Some(words) => {
            conditions.push(format!("items_fts MATCH ?{}", bind(words.expr().into())));
            "items_fts JOIN items i ON i.id = items_fts.rowid"
        }
        None => "items i",
    };
    // The unary plus keeps SQLite from reading the items by their source, which nearly every item
    // matches, and sorting them all: a walk in time order follows the index on the time instead.
    conditions.extend([
        "i.deleted_at IS NULL".to_string(),
        format!("(i.restriction_mask & ?{}) = 0", bind(filter.deny.into())),
        format!(
            "+i.source_id IN (SELECT value FROM json_each(?{}))",
            bind(filter.sources.clone().into())
        ),
    ]);
    match filter.containers.as_deref() {
        // An equality lets a walk in time order follow the index on the container and the time;
        // the items of several containers are sorted.
        Some([container]) => {
            conditions.push(format!("i.container_id = ?{}", bind((*container).into())));
        }
        Some(containers) => conditions.push(format!(
            "i.container_id IN (SELECT value FROM json_each(?{}))",
            bind(
                serde_json::to_string(containers)
                    .expect("integers serialize")
                    .into()
            )
        )),
        None => {}
    }
    if let Some(from) = filter.from {
        conditions.push(format!("i.ts_ms >= ?{}", bind(from.into())));
    }
    if let Some(to) = filter.to {
        conditions.push(format!("i.ts_ms < ?{}", bind(to.into())));
    }
    if let Some(senders) = &filter.senders {
        conditions.push(format!(
            "i.sender_name IN (SELECT value FROM json_each(?{}))",
            bind(
                serde_json::to_string(senders)
                    .expect("strings serialize")
                    .into()
            )
        ));
    }
    conditions.push(category_sql(bind(filter.categories.clone().into())));
    let (score, order) = match walk {
        Walk::Ranked => ("bm25(items_fts, 2.0, 1.0)", "ORDER BY score, i.id"),
        Walk::Unordered => ("0.0", ""),
        Walk::Time { direction, after } => {
            let (seek, past, order) = match direction {
                Direction::Oldest => (">=", ">", "ORDER BY i.ts_ms, i.seq, i.id"),
                Direction::Newest => ("<=", "<", "ORDER BY i.ts_ms DESC, i.seq DESC, i.id DESC"),
            };
            if let Some(after) = after {
                let ts = bind(after.ts_ms.into());
                let (seq, id) = (bind(after.seq.into()), bind(after.id.into()));
                // SQLite takes a condition on the time alone as a range, so nothing before the
                // cursor is sorted; the row value orders the ties.
                conditions.push(format!("i.ts_ms {seek} ?{ts}"));
                conditions.push(format!(
                    "(i.ts_ms, coalesce(i.seq, {NO_SEQ}), i.id) {past} (?{ts}, ?{seq}, ?{id})"
                ));
            }
            ("0.0", order)
        }
    };
    let sql = format!(
        "SELECT i.id, i.folder, {score} AS score, i.ts_ms, coalesce(i.seq, {NO_SEQ})
         FROM {from}
         WHERE {}
         {order}",
        conditions.join(" AND ")
    );
    (sql, values)
}

/// The file names of the attachments of the item `id`, normalized.
fn attachment_names(conn: &rusqlite::Connection, id: i64) -> Result<Vec<String>> {
    let names = conn
        .prepare_cached(concat!(
            "SELECT ",
            crate::store::attachment_names_sql!(),
            " FROM items i WHERE i.id = ?1"
        ))?
        .query_row([id], |row| crate::store::attachment_names(row, 0))?;
    Ok(names.iter().map(|name| normalize(name)).collect())
}

/// The conditions on one item that SQL does not check. Each part is normalized with
/// `text::normalize` and matches a part of the field.
#[derive(Debug, Clone, Copy, Default)]
pub struct ItemMatch<'a> {
    /// Part of a recipient's name, or of an address where `addresses` is set.
    pub recipient: Option<&'a str>,
    pub folder: Option<&'a str>,
    /// The request may see recipient addresses.
    pub addresses: bool,
}

impl ItemMatch<'_> {
    /// Whether the item `id`, with its folder, meets every condition.
    pub fn holds(
        &self,
        conn: &rusqlite::Connection,
        id: i64,
        folder: Option<&str>,
    ) -> Result<bool> {
        let part_of =
            |wanted: &str, field: Option<&str>| normalize(field.unwrap_or("")).contains(wanted);
        if self.folder.is_some_and(|wanted| !part_of(wanted, folder)) {
            return Ok(false);
        }
        let Some(wanted) = self.recipient else {
            return Ok(true);
        };
        let mut recipients =
            conn.prepare_cached("SELECT name, address FROM item_recipients WHERE item_id = ?1")?;
        let mut rows = recipients.query([id])?;
        while let Some(row) = rows.next()? {
            let name: Option<String> = row.get(0)?;
            let address: Option<String> = row.get(1)?;
            if part_of(wanted, name.as_deref())
                || (self.addresses && part_of(wanted, address.as_deref()))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The FTS5 expression that requires at least one of `terms`; empty for none.
fn or_expr<'a>(terms: impl Iterator<Item = &'a Term>) -> String {
    terms
        .map(|term| term.phrase.as_str())
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::clock::Clock;
    use crate::pipeline::index::index;
    use crate::store::{NewItem, Stage, Upsert};
    use crate::text::TOKENIZER_VERSION;

    struct FixedClock;

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            7
        }
    }

    fn new_item(id: usize, title: Option<&str>, text: &str) -> NewItem {
        NewItem {
            container_aliases: Vec::new(),
            reference: None,
            src_item_id: id.to_string(),
            container_id: "r1".to_string(),
            container_name: Some("가족방".to_string()),
            sender_id: None,
            sender_name: "홍길동".to_string(),
            ts_ms: id as i64,
            seq: None,
            title: title.map(str::to_string),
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

    /// An archive holding `texts` as items 1, 2, ... of one source, indexed.
    fn indexed(texts: &[&str]) -> Store {
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        let tx = store.begin().unwrap();
        for (i, text) in texts.iter().enumerate() {
            tx.upsert_item(source, &new_item(i + 1, None, text), 0, false)
                .unwrap();
        }
        tx.commit().unwrap();
        index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
        store
    }

    /// Every item of every source, as the CLI sees them.
    fn found(store: &Store, query: &str, limit: usize) -> Result<Vec<KeywordHit>> {
        keyword_search(
            store,
            &Words::new(query, Mode::All),
            &every_item(store),
            limit,
        )
    }

    /// The filter of every item of every source but `noise`.
    fn every_item(store: &Store) -> ItemFilter {
        let sources: Vec<i64> = store
            .conn()
            .prepare("SELECT id FROM sources")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        ItemFilter {
            deny: 0,
            sources: serde_json::to_string(&sources).unwrap(),
            containers: None,
            from: None,
            to: None,
            senders: None,
            recipient: None,
            folder: None,
            categories: DEFAULT_CATEGORIES.to_string(),
            addresses: false,
        }
    }

    fn text_of(store: &Store, id: i64) -> (Option<String>, String) {
        store
            .conn()
            .query_row("SELECT title, text FROM items WHERE id = ?1", [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap()
    }

    fn ids(store: &Store, query: &str) -> Vec<i64> {
        let mut ids: Vec<i64> = found(store, query, 100)
            .unwrap()
            .iter()
            .map(|hit| hit.id)
            .collect();
        ids.sort();
        ids
    }

    /// The details of the query plan of the statement that a listing by `filter` reads with.
    fn listing_plan(store: &Store, filter: &ItemFilter, walk: Walk) -> Vec<String> {
        let (sql, values) = statement(None, filter, walk);
        let mut explained = store
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        explained
            .query_map(rusqlite::params_from_iter(values), |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn r48_a_listing_reads_the_items_in_time_order_through_an_index_without_sorting_them() {
        let store = indexed(&["가", "나", "다"]);
        let filter = |containers: Option<&[i64]>, span: bool, sender: Option<&str>| ItemFilter {
            deny: 0,
            sources: "[1]".to_string(),
            containers: containers.map(<[i64]>::to_vec),
            from: span.then_some(1),
            to: span.then_some(3),
            senders: sender.map(|name| vec![name.to_string()]),
            recipient: None,
            folder: None,
            categories: DEFAULT_CATEGORIES.to_string(),
            addresses: false,
        };
        let cursor = Some(Key {
            ts_ms: 2,
            seq: NO_SEQ,
            id: 2,
        });
        for direction in [Direction::Oldest, Direction::Newest] {
            for (containers, span, sender, after, index) in [
                (None, false, Some("홍길동"), None, "items_ts"),
                (None, true, None, None, "items_ts"),
                (None, false, Some("홍길동"), cursor, "items_ts"),
                (Some(&[1][..]), false, None, None, "items_container_ts"),
                (
                    Some(&[1]),
                    true,
                    Some("홍길동"),
                    cursor,
                    "items_container_ts",
                ),
            ] {
                let walk = Walk::Time { direction, after };
                let plan = listing_plan(&store, &filter(containers, span, sender), walk);
                let case = format!("{direction:?} {containers:?} {span} {after:?}: {plan:?}");
                assert!(plan[0].contains(&format!("USING INDEX {index}")), "{case}");
                // Only the items of one time, which the index on the time alone leaves in no order,
                // may be sorted.
                assert!(
                    plan.iter()
                        .all(|detail| !detail.starts_with("USE TEMP B-TREE")
                            || (index == "items_ts"
                                && detail == "USE TEMP B-TREE FOR LAST 2 TERMS OF ORDER BY")),
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn r4_a_korean_term_matches_as_a_substring() {
        let store = indexed(&[
            "내일 회의를 3시에 합시다",
            "주간회의 자료 공유합니다",
            "점심 뭐 먹지",
            "사회의 변화",
        ]);
        assert_eq!(
            ids(&store, "회의"),
            [1, 2, 4],
            "particles, compounds, and the known over-match on 사회의"
        );
        assert_eq!(ids(&store, "주간회의"), [2]);
        assert_eq!(ids(&store, "회의를"), [1]);
        assert_eq!(ids(&store, "공유합니다"), [2]);
        assert_eq!(ids(&store, "점심"), [3]);
        assert_eq!(ids(&store, "저녁"), Vec::<i64>::new());
    }

    #[test]
    fn terms_are_combined_with_and() {
        let store = indexed(&["주간회의 자료 공유합니다", "주간 일정", "회의 자료"]);
        assert_eq!(ids(&store, "주간 자료"), [1]);
        assert_eq!(ids(&store, "자료"), [1, 3]);
        assert_eq!(
            ids(&store, "주간 회의"),
            [1],
            "spaced terms find the unspaced text"
        );
        assert_eq!(
            ids(&store, "주간일정"),
            Vec::<i64>::new(),
            "an unspaced term does not find spaced text"
        );
    }

    #[test]
    fn words_single_syllables_prefixes_and_mixed_runs() {
        let store = indexed(&[
            "USB케이블 가져와",
            "usb3 허브",
            "3시에 보자",
            "오후 2시30분 출발",
            "kernel 빌드",
            "네",
        ]);
        assert_eq!(ids(&store, "usb"), [1], "alphanumerics match by whole word");
        assert_eq!(ids(&store, "USB*"), [1, 2]);
        assert_eq!(ids(&store, "usb케이블"), [1]);
        assert_eq!(ids(&store, "kern*"), [5]);
        assert_eq!(ids(&store, "3시"), [3]);
        assert_eq!(
            ids(&store, "시30분"),
            [4],
            "a leading single syllable is checked against the text"
        );
        assert_eq!(
            ids(&store, "초30분"),
            Vec::<i64>::new(),
            "the phrase matches but the text does not contain the term"
        );
        assert_eq!(ids(&store, "네"), [6]);
        assert_eq!(
            ids(&store, "보"),
            [3],
            "a single syllable matches as a prefix of a bigram"
        );
    }

    #[test]
    fn the_words_of_a_request_check_the_text_of_an_item_once() {
        let store = indexed(&["1월 회의", "제1 안건", "1번 출구"]);
        let filter = every_item(&store);
        let words = Words::new("제1", Mode::All);
        let hits: Vec<i64> = keyword_search(&store, &words, &filter, 10)
            .unwrap()
            .iter()
            .map(|hit| hit.id)
            .collect();
        assert_eq!(hits, [2]);
        // A text that changes after the search checked it shows which lookups read it again.
        store
            .conn()
            .execute("UPDATE items SET text = '제1 출구' WHERE id = 3", [])
            .unwrap();
        assert_eq!(
            count(&store, Some(&words), &filter, MAX_EXAMINED).unwrap(),
            Matches::Total(1),
            "the count of the same words reads no text the search checked"
        );
        assert_eq!(
            count(
                &store,
                Some(&Words::new("제1", Mode::All)),
                &filter,
                MAX_EXAMINED
            )
            .unwrap(),
            Matches::Total(2),
            "other words read the texts"
        );
    }

    #[test]
    fn the_title_is_searched_and_weighs_more() {
        let store = Store::open_in_memory().unwrap();
        let source = store.create_source("mail", "email", "fake", 0).unwrap().id;
        let tx = store.begin().unwrap();
        tx.upsert_item(
            source,
            &new_item(1, Some("점심 메뉴"), "회의 끝나고 정하자 회의"),
            0,
            false,
        )
        .unwrap();
        tx.upsert_item(
            source,
            &new_item(2, Some("회의 안건"), "내일 봅시다 점심 이후"),
            0,
            false,
        )
        .unwrap();
        tx.commit().unwrap();
        index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
        let hits = found(&store, "안건", 10).unwrap();
        assert_eq!(
            (
                hits.len(),
                hits[0].id,
                text_of(&store, hits[0].id).0.as_deref()
            ),
            (1, 2, Some("회의 안건"))
        );
        let both: Vec<i64> = found(&store, "점심", 10)
            .unwrap()
            .iter()
            .map(|hit| hit.id)
            .collect();
        assert_eq!(both, [1, 2], "a title match ranks above a body match");
    }

    #[test]
    fn letters_that_older_unicode_tables_do_not_know_are_found() {
        // U+19B0 is a letter for the host and a separator for the unicode61 tokenizer of SQLite.
        let store = indexed(&["\u{19B0} 회의", "회의"]);
        assert_eq!(ids(&store, "\u{19B0}"), [1]);
        assert_eq!(ids(&store, "\u{19B0} 회의"), [1]);
    }

    #[test]
    fn text_and_query_meet_after_normalization() {
        use unicode_normalization::UnicodeNormalization;

        let decomposed: String = "주간회의 자료".nfd().collect();
        let store = indexed(&[
            &decomposed,
            "주간회의 일정",
            "회\u{200B}의록",
            "ＵＳＢ 허브",
            "NUL\u{0}사이 회의",
        ]);
        let decomposed_query: String = "주간회의".nfd().collect();
        assert_eq!(
            ids(&store, "주간회의"),
            [1, 2],
            "text copied from a macOS file name is in NFD"
        );
        assert_eq!(ids(&store, &decomposed_query), [1, 2]);
        assert_eq!(
            ids(&store, "회의록"),
            [3],
            "a zero-width space inside a word is ignored"
        );
        assert_eq!(ids(&store, "usb"), [4], "fullwidth letters are folded");
        assert_eq!(ids(&store, "사이"), [5], "a NUL character separates words");
        let hit = &found(&store, "사이", 1).unwrap()[0];
        assert_eq!(
            text_of(&store, hit.id).1,
            "NUL\u{0}사이 회의",
            "the stored text keeps it"
        );
    }

    #[test]
    fn a_large_body_is_indexed_and_found() {
        let mut body = "가나다라 ".repeat(500_000);
        body.push_str("마지막단어");
        let store = indexed(&[&body]);
        assert_eq!(ids(&store, "마지막단어"), [1]);
        assert_eq!(ids(&store, "가나다라"), [1]);
    }

    #[test]
    fn fts_syntax_in_a_query_is_searched_as_words() {
        let store = indexed(&["회의 AND 자료", "c++ 빌드 NOT 실패", "평범한 문장"]);
        for query in [
            "\"",
            "회의\" OR \"자료",
            "NOT",
            "col:회의",
            "회의 NEAR(자료)",
            "(회의",
            "회의*자료",
            "^회의",
            "-",
            "* *",
            "a\"b",
        ] {
            assert!(found(&store, query, 10).is_ok(), "{query}");
        }
        assert_eq!(ids(&store, "and"), [1]);
        assert_eq!(ids(&store, "not"), [2]);
        assert_eq!(
            ids(&store, "회의\" OR \"평범한"),
            Vec::<i64>::new(),
            "OR is a word, not an operator"
        );
        assert_eq!(ids(&store, ""), Vec::<i64>::new());
    }

    #[test]
    fn the_limit_keeps_the_best_hits() {
        let store = indexed(&[
            "회의",
            "회의 회의 회의",
            "회의는 길었고 다른 이야기도 아주 많이 했다",
        ]);
        let hits = found(&store, "회의", 2).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].score <= hits[1].score);
        assert!(
            !hits.iter().any(|hit| hit.id == 3),
            "the weakest match is cut"
        );
    }

    #[test]
    fn index_follows_edits_and_deletes() {
        let store = indexed(&["주간회의 자료", "점심 메뉴"]);
        let source = store.source("chat-main").unwrap().unwrap().id;
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &new_item(1, None, "월간보고 자료"), 0, false)
            .unwrap();
        tx.delete_item(source, "2", 0).unwrap();
        tx.upsert_item(source, &new_item(3, None, "저녁 메뉴"), 0, false)
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            ids(&store, "점심"),
            Vec::<i64>::new(),
            "a deleted item is not a hit even before the stage runs"
        );

        assert_eq!(
            index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap(),
            3
        );
        assert_eq!(ids(&store, "주간회의"), Vec::<i64>::new());
        assert_eq!(ids(&store, "월간보고"), [1]);
        assert_eq!(ids(&store, "메뉴"), [3]);
        assert_eq!(
            index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap(),
            0,
            "nothing is pending afterwards"
        );

        let tx = store.begin().unwrap();
        tx.upsert_item(source, &new_item(2, None, "점심 메뉴"), 0, false)
            .unwrap();
        tx.commit().unwrap();
        index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
        assert_eq!(
            ids(&store, "메뉴"),
            [2, 3],
            "a deleted item that arrives again is found again"
        );
    }

    #[test]
    fn a_changed_tokenizer_version_rebuilds_the_index() {
        let store = indexed(&["주간회의 자료", "점심 메뉴"]);
        assert_eq!(
            store.meta("tokenizer_version").unwrap(),
            Some(TOKENIZER_VERSION.to_string())
        );
        // An index written by other rules: wrong tokens under an old version number.
        let tx = store.begin().unwrap();
        tx.write_fts(1, Some(("", "엉뚱한 토큰")), TOKENIZER_VERSION - 1)
            .unwrap();
        tx.write_fts(2, Some(("", "엉뚱한 토큰")), TOKENIZER_VERSION - 1)
            .unwrap();
        tx.set_meta("tokenizer_version", &(TOKENIZER_VERSION - 1).to_string())
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(ids(&store, "점심"), Vec::<i64>::new());

        assert_eq!(
            index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap(),
            2
        );
        assert_eq!(ids(&store, "점심"), [2]);
        assert_eq!(ids(&store, "엉뚱한"), Vec::<i64>::new());
        assert_eq!(
            store.meta("tokenizer_version").unwrap(),
            Some(TOKENIZER_VERSION.to_string())
        );
    }

    fn attachment(name: &str) -> msgarc_protocol::Attachment {
        msgarc_protocol::Attachment {
            name: name.to_string(),
            mime: None,
            size: None,
            stored: None,
            reference: None,
            hash: None,
            inline: false,
            content_id: None,
        }
    }

    /// Item 1 of the source `mail` as an ingest stores it: `text` with attachments of these names.
    fn ingest(store: &Store, text: &str, names: &[&str]) -> Upsert {
        let source = match store.source("mail").unwrap() {
            Some(source) => source.id,
            None => store.create_source("mail", "email", "fake", 0).unwrap().id,
        };
        let mut item = new_item(1, None, text);
        item.attachments = names.iter().map(|name| attachment(name)).collect();
        let tx = store.begin().unwrap();
        let stored = tx.upsert_item(source, &item, 0, false).unwrap();
        tx.commit().unwrap();
        stored
    }

    /// An archive of one source holding items 1, 2, ... with these texts and attachment names, indexed.
    fn attached(items: &[(&str, &[&str])]) -> Store {
        let store = Store::open_in_memory().unwrap();
        let source = store.create_source("mail", "email", "fake", 0).unwrap().id;
        let tx = store.begin().unwrap();
        for (i, (text, names)) in items.iter().enumerate() {
            let mut item = new_item(i + 1, None, text);
            item.attachments = names.iter().map(|name| attachment(name)).collect();
            tx.upsert_item(source, &item, 0, false).unwrap();
        }
        tx.commit().unwrap();
        index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
        store
    }

    #[test]
    fn r46_a_term_matches_in_an_attachment_name_as_in_a_text() {
        let name = "임대차계약서_최종.pdf";
        let store = attached(&[(name, &[]), ("첨부합니다", &[name])]);
        for query in [
            "계약",
            "계약서",
            "임대차계약서",
            "서_최종",
            "약서_최",
            "최종",
            "pdf",
            "pd*",
            "계*",
            "최종.pdf",
            name,
        ] {
            assert_eq!(ids(&store, query), [1, 2], "{query}");
        }
        for query in ["계약서류", "대차계약서류", "최종본", "pdfs"] {
            assert_eq!(ids(&store, query), Vec::<i64>::new(), "{query}");
        }
    }

    #[test]
    fn r46_a_phrase_does_not_run_from_the_text_into_a_name_or_from_one_name_into_the_next() {
        let store = attached(&[("보고서 드립니다", &["임대차계약서.pdf", "summary.xlsx"])]);
        for query in [
            "드립니다 임대차",
            "임대차계약서.pdf",
            "pdf summary",
            "summary.xlsx",
        ] {
            assert_eq!(ids(&store, query), [1], "{query}");
        }
        for query in [
            "드립니다.임대차",
            "드립니다_임대차계약서",
            "pdf.summary",
            "pdf_summary",
        ] {
            assert_eq!(ids(&store, query), Vec::<i64>::new(), "{query}");
        }
    }

    #[test]
    fn r46_an_ingest_that_changes_only_the_attachment_names_indexes_the_item_again() {
        let store = Store::open_in_memory().unwrap();
        let run = || index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
        let text = "서류 첨부합니다";
        assert_eq!(ingest(&store, text, &["견적서.xlsx"]), Upsert::Inserted);
        run();
        assert_eq!(ids(&store, "견적서"), [1]);
        store
            .conn()
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();

        assert_eq!(
            ingest(&store, text, &["계약서.pdf", "견적서.xlsx"]),
            Upsert::Reattached
        );
        assert_eq!(run(), 1, "a name added");
        assert_eq!(
            (ids(&store, "계약서"), ids(&store, "견적서")),
            (vec![1], vec![1])
        );
        assert_eq!(ingest(&store, text, &["계약서.pdf"]), Upsert::Reattached);
        assert_eq!(run(), 1, "a name removed");
        assert_eq!(
            (ids(&store, "계약서"), ids(&store, "견적서")),
            (vec![1], Vec::<i64>::new())
        );
        let dirty: Option<i64> = store
            .conn()
            .query_row("SELECT dirty_from_ms FROM containers", [], |row| row.get(0))
            .unwrap();
        assert_eq!(dirty, None, "no chunk holds a name");

        let source = store.source("mail").unwrap().unwrap().id;
        let mut item = new_item(1, None, text);
        item.attachments = vec![msgarc_protocol::Attachment {
            stored: Some(msgarc_protocol::Stored::Referenced),
            reference: Some("files/계약서.pdf".to_string()),
            ..attachment("계약서.pdf")
        }];
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(source, &item, 0, false).unwrap(),
            Upsert::Reattached
        );
        tx.commit().unwrap();
        assert_eq!(
            run(),
            0,
            "the same names, now with an original, are as indexed"
        );
    }

    #[test]
    fn r46_an_archive_indexed_before_attachment_names_is_rebuilt_and_finds_them() {
        // The version whose rows hold the title and the text alone.
        const WITHOUT_NAMES: i64 = 1;
        let store = attached(&[("서류 첨부합니다", &["계약서.pdf"]), ("점심 메뉴", &[])]);
        let tx = store.begin().unwrap();
        for (id, text) in [(1, "서류 첨부합니다"), (2, "점심 메뉴")] {
            tx.write_fts(
                id,
                Some(("", crate::text::index_tokens(text).as_str())),
                WITHOUT_NAMES,
            )
            .unwrap();
        }
        tx.set_meta("tokenizer_version", &WITHOUT_NAMES.to_string())
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(ids(&store, "계약서"), Vec::<i64>::new());

        assert_eq!(
            index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap(),
            2,
            "every item is indexed again"
        );
        assert_eq!(
            (ids(&store, "계약서"), ids(&store, "메뉴")),
            (vec![1], vec![2])
        );
        assert_eq!(
            store.meta("tokenizer_version").unwrap(),
            Some(TOKENIZER_VERSION.to_string())
        );
    }

    #[test]
    fn more_items_than_one_batch_are_all_indexed_and_the_run_is_recorded() {
        let texts: Vec<String> = (0..2_500).map(|i| format!("항목 번호{i}")).collect();
        let store = indexed(&texts.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(store.pending_fts(1, usize::MAX).unwrap().is_empty());
        assert_eq!(found(&store, "항목", 5_000).unwrap().len(), 2_500);
        assert_eq!(ids(&store, "번호2499"), [2_500]);
        let (stage, status, items): (String, String, i64) = store
            .conn()
            .query_row("SELECT stage, status, items_in FROM job_runs", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(
            (stage.as_str(), status.as_str(), items),
            (Stage::Index.as_str(), "ok", 2_500)
        );
    }

    /// R10 for the index stage: stopping after the first batch keeps that batch, and a rerun reaches
    /// the state of an uninterrupted run. A process killed in the middle of a batch leaves the same
    /// state, because the batch is one transaction. The stop comes from the stage's own progress
    /// report, so the test does not race the stage.
    #[test]
    fn r10_index_stopped_after_a_batch_completes_on_rerun() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let texts: Vec<String> = (0..2_500).map(|i| format!("메시지 번호{i}")).collect();
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let uninterrupted = indexed(&texts);

        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        let tx = store.begin().unwrap();
        for (i, text) in texts.iter().enumerate() {
            tx.upsert_item(source, &new_item(i + 1, None, text), 0, false)
                .unwrap();
        }
        tx.commit().unwrap();
        let cancel = AtomicBool::new(false);
        let stop_after_first_batch = |_| cancel.store(true, Ordering::Relaxed);
        let job = crate::pipeline::Job {
            trigger: "cli",
            cancel: &cancel,
            progress: &stop_after_first_batch,
        };
        assert!(matches!(
            index(&store, &FixedClock, &job),
            Err(crate::Error::Cancelled)
        ));
        let indexed_items: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM items WHERE fts_version IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            indexed_items,
            crate::pipeline::index::BATCH as i64,
            "the first batch stays"
        );
        let status: String = store
            .conn()
            .query_row("SELECT status FROM job_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "cancelled");

        index(&store, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
        for query in ["메시지", "번호1234", "번호2499", "번호24*", "없는말"] {
            assert_eq!(ids(&store, query), ids(&uninterrupted, query), "{query}");
        }
        let rows: i64 = store
            .conn()
            .query_row("SELECT count(*) FROM items_fts_docsize", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2_500, "one FTS row per item");
    }

    #[test]
    fn a_batch_of_the_index_stage_ends_where_its_texts_pass_the_bound() {
        use crate::pipeline::index::BATCH_BYTES;
        use std::sync::Mutex;

        let third = "word ".repeat(BATCH_BYTES / 3 / 5 + 1);
        let whole = "word ".repeat(BATCH_BYTES / 5 + 1);
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        let tx = store.begin().unwrap();
        for (i, text) in [&third, &third, &third, &whole, &third].iter().enumerate() {
            tx.upsert_item(source, &new_item(i + 1, None, text), 0, false)
                .unwrap();
        }
        tx.commit().unwrap();
        let done = Mutex::new(Vec::new());
        let note = |progress| {
            if let crate::pipeline::Progress::Index { done: handled, .. } = progress {
                done.lock().unwrap().push(handled);
            }
        };
        let job = crate::pipeline::Job {
            trigger: "cli",
            cancel: &std::sync::atomic::AtomicBool::new(false),
            progress: &note,
        };
        assert_eq!(index(&store, &FixedClock, &job).unwrap(), 5);
        assert_eq!(
            *done.lock().unwrap(),
            [2, 3, 4, 5],
            "two thirds fit, a third more does not, and a text over the bound has a batch of its own"
        );
    }

    fn hangul_word() -> impl Strategy<Value = String> {
        // A small alphabet makes repeated syllables and shared bigrams common.
        proptest::collection::vec(
            proptest::sample::select(vec!['가', '나', '다', '라', '마', '회', '의', '주', '간']),
            1..7,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    fn hangul_document() -> impl Strategy<Value = String> {
        proptest::collection::vec(hangul_word(), 1..6).prop_map(|words| words.join(" "))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// R4: every substring of two or more syllables finds the document it was cut from, and every hit
        /// contains the term.
        #[test]
        fn any_substring_of_a_word_finds_its_document(documents in proptest::collection::vec(hangul_document(), 1..12)) {
            let store = indexed(&documents.iter().map(String::as_str).collect::<Vec<_>>());
            for (index, document) in documents.iter().enumerate() {
                for word in document.split(' ') {
                    let chars: Vec<char> = word.chars().collect();
                    for start in 0..chars.len() {
                        for end in start + 2..=chars.len() {
                            let term: String = chars[start..end].iter().collect();
                            let found = ids(&store, &term);
                            prop_assert!(found.contains(&(index as i64 + 1)), "{term:?} did not find {document:?}");
                            for id in found {
                                prop_assert!(documents[id as usize - 1].contains(&term), "{term:?} hit {:?}", documents[id as usize - 1]);
                            }
                        }
                    }
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Query injection: whatever a user types, the translated query is valid FTS5 syntax.
        #[test]
        fn any_query_is_valid_fts_syntax(query in "\\PC{0,40}", documents in proptest::collection::vec("\\PC{0,40}", 0..4)) {
            let store = indexed(&documents.iter().map(String::as_str).collect::<Vec<_>>());
            prop_assert!(found(&store, &query, 10).is_ok(), "{query:?}");
        }

        /// Queries built from the characters that FTS5 and the translation treat specially.
        #[test]
        fn syntax_characters_in_any_order_are_valid(query in "[\"*():^+\\-{}\\[\\]. a회의ㅋ0]{0,30}") {
            let store = indexed(&["회의 a 0 ㅋㅋ"]);
            prop_assert!(found(&store, &query, 10).is_ok(), "{query:?}");
        }

        /// A word of letters or digits is found by itself, whatever script it is in.
        #[test]
        fn any_alphanumeric_word_finds_its_document(word in "[\\p{L}\\p{N}]{1,8}", filler in "[a-z ]{0,10}") {
            let document = format!("{filler} {word} {filler}");
            let store = indexed(&[&document]);
            let normalized = crate::text::normalize(&word);
            prop_assume!(!normalized.is_empty() && normalized.chars().all(char::is_alphanumeric));
            prop_assert_eq!(ids(&store, &word), vec![1], "{:?} in {:?}", word, document);
        }
    }
}

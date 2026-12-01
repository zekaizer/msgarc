//! Keyword search over the FTS index (R4).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Result;

pub mod semantic;
pub mod vector;
use crate::query::ItemFilter;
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

/// The visible items that `filter` selects and the terms of `query` match, best match first.
pub(crate) fn keyword_search(
    store: &Store,
    query: &str,
    mode: Mode,
    filter: &ItemFilter,
    limit: usize,
) -> Result<Vec<KeywordHit>> {
    let mut hits = Vec::new();
    if limit > 0 {
        scan(store, query, mode, filter, true, |hit| {
            hits.push(hit);
            hits.len() < limit
        })?;
    }
    Ok(hits)
}

/// Whether `keyword_search` finds at least one item. Reads the matches in no order, up to the first
/// one it keeps.
pub(crate) fn has_match(
    store: &Store,
    query: &str,
    mode: Mode,
    filter: &ItemFilter,
) -> Result<bool> {
    let mut found = false;
    scan(store, query, mode, filter, false, |_| {
        found = true;
        false
    })?;
    Ok(found)
}

/// Hands the visible items that `filter` selects and the terms of `query` match to `visit` until it
/// returns false: best match first where `ranked`, in no order and without a score otherwise.
fn scan(
    store: &Store,
    query: &str,
    mode: Mode,
    filter: &ItemFilter,
    ranked: bool,
    mut visit: impl FnMut(KeywordHit) -> bool,
) -> Result<()> {
    let terms = translate_query(query);
    if terms.is_empty() {
        return Ok(());
    }
    let expr = match mode {
        Mode::All => match_expr(&terms),
        Mode::Any => or_expr(terms.iter()),
    };
    // Terms whose phrase is exact need no check against the text; under `any` one of them may be what
    // matched, which only the index can tell.
    let exact = or_expr(terms.iter().filter(|term| term.must_contain.is_empty()));
    let (score, order) = if ranked {
        ("bm25(items_fts, 2.0, 1.0)", "ORDER BY score, i.id")
    } else {
        ("0.0", "")
    };
    let conn = store.conn();
    let mut statement = conn.prepare_cached(&format!(
        "SELECT i.id, i.title, i.text, i.sender_name, {score} AS score, i.folder
         FROM items_fts
         JOIN items i ON i.id = items_fts.rowid
         WHERE items_fts MATCH ?1
           AND i.deleted_at IS NULL
           AND (i.restriction_mask & ?2) = 0
           AND i.source_id IN (SELECT value FROM json_each(?3))
           AND (?4 IS NULL OR i.container_id IN (SELECT value FROM json_each(?4)))
           AND (?5 IS NULL OR i.ts_ms >= ?5)
           AND (?6 IS NULL OR i.ts_ms < ?6)
           AND {}
         {order}",
        category_sql(7)
    ))?;
    let mut rows = statement.query(rusqlite::params![
        expr,
        filter.deny,
        filter.sources,
        filter.containers,
        filter.from,
        filter.to,
        filter.categories
    ])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let title: Option<String> = row.get(1)?;
        let text: String = row.get(2)?;
        let sender: Option<String> = row.get(3)?;
        let folder: Option<String> = row.get(5)?;
        if !filter
            .item()
            .holds(conn, id, sender.as_deref(), folder.as_deref())?
        {
            continue;
        }
        let text = normalize(&text);
        let title = normalize(title.as_deref().unwrap_or(""));
        let holds = |term: &Term| {
            term.must_contain
                .iter()
                .all(|part| text.contains(part.as_str()) || title.contains(part.as_str()))
        };
        let kept =
            match mode {
                Mode::All => terms.iter().all(holds),
                Mode::Any => terms
                    .iter()
                    .any(|term| !term.must_contain.is_empty() && holds(term))
                    || (!exact.is_empty()
                        && conn
                            .prepare_cached(
                                "SELECT 1 FROM items_fts WHERE items_fts MATCH ?1 AND rowid = ?2",
                            )?
                            .exists(rusqlite::params![exact, id])?),
            };
        if kept
            && !visit(KeywordHit {
                id,
                score: row.get(4)?,
            })
        {
            break;
        }
    }
    Ok(())
}

/// The conditions on one item besides its source, container and time. Each part is normalized with
/// `text::normalize` and matches a part of the field.
#[derive(Debug, Clone, Copy, Default)]
pub struct ItemMatch<'a> {
    pub sender: Option<&'a str>,
    /// Part of a recipient's name, or of an address where `addresses` is set.
    pub recipient: Option<&'a str>,
    pub folder: Option<&'a str>,
    /// The request may see recipient addresses.
    pub addresses: bool,
}

impl ItemMatch<'_> {
    pub fn is_set(&self) -> bool {
        self.sender.is_some() || self.recipient.is_some() || self.folder.is_some()
    }

    /// Whether the item `id`, with its sender name and folder, meets every condition.
    pub fn holds(
        &self,
        conn: &rusqlite::Connection,
        id: i64,
        sender: Option<&str>,
        folder: Option<&str>,
    ) -> Result<bool> {
        let part_of =
            |wanted: &str, field: Option<&str>| normalize(field.unwrap_or("")).contains(wanted);
        if self.sender.is_some_and(|wanted| !part_of(wanted, sender))
            || self.folder.is_some_and(|wanted| !part_of(wanted, folder))
        {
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
    use crate::store::{NewItem, Stage};
    use crate::text::TOKENIZER_VERSION;

    struct FixedClock;

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            7
        }
    }

    fn new_item(id: usize, title: Option<&str>, text: &str) -> NewItem {
        NewItem {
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
        let sources: Vec<i64> = store
            .conn()
            .prepare("SELECT id FROM sources")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let filter = ItemFilter {
            deny: 0,
            sources: serde_json::to_string(&sources).unwrap(),
            containers: None,
            from: None,
            to: None,
            sender: None,
            recipient: None,
            folder: None,
            categories: DEFAULT_CATEGORIES.to_string(),
            addresses: false,
        };
        keyword_search(store, query, Mode::All, &filter, limit)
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

    #[test]
    fn more_items_than_one_batch_are_all_indexed_and_the_run_is_recorded() {
        let texts: Vec<String> = (0..2_500).map(|i| format!("항목 번호{i}")).collect();
        let store = indexed(&texts.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(store.pending_fts(1).unwrap().is_empty());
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

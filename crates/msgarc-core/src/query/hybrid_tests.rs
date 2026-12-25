use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::contract::{Matched, SearchHit, Semantic};
use super::*;
use crate::clock::Clock;
use crate::config::{ChunkConfig, Config};
use crate::embed::{EmbedError, Embedder, Endpoint};
use crate::pipeline::embed::{EmbedOptions, embed};
use crate::pipeline::index::index;
use crate::search::vector::VectorIndex;
use crate::store::NewItem;

const KST: TimeZone = TimeZone::fixed(jiff::tz::offset(9));
const DAY: i64 = 1_795_705_200_000;
const HOUR: i64 = 3_600_000;

const TOPICS: [&[&str]; 4] = [
    &["병원", "정형외과", "진료", "치과", "검진"],
    &["저녁", "점심", "식당", "밥"],
    &["회의", "미팅", "안건"],
    &["여행", "비행기", "숙소"],
];

/// A vector per topic word found, plus a little noise from the text so that no two texts tie.
fn topical(text: &str) -> Vec<f32> {
    let mut vector = vec![0.0f32; 12];
    for (topic, words) in TOPICS.iter().enumerate() {
        if words.iter().any(|word| text.contains(word)) {
            vector[topic] += 1.0;
        }
    }
    for (i, byte) in blake3::hash(text.as_bytes()).as_bytes()[..8]
        .iter()
        .enumerate()
    {
        vector[4 + i] = f32::from(*byte) / 2550.0;
    }
    vector
}

struct Topics;

impl Endpoint for Topics {
    fn post(
        &self,
        inputs: &[String],
        _timeout: Duration,
    ) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
        Ok(inputs.iter().map(|input| topical(input)).collect())
    }
}

struct Source {
    embedder: Embedder,
    down: bool,
    /// What each search reported of its semantic half.
    reports: std::sync::Mutex<Vec<Option<String>>>,
}

impl SemanticSource for Source {
    fn prepare(
        &self,
        store: &Store,
        query: &str,
    ) -> std::result::Result<(Vec<f32>, Arc<VectorIndex>), String> {
        if self.down {
            return Err("the endpoint did not answer".to_string());
        }
        let model = store
            .meta("embed.model_id")
            .map_err(|e| e.to_string())?
            .ok_or("no vectors yet")?;
        let index = VectorIndex::load(store, &model).map_err(|e| e.to_string())?;
        Ok((
            self.embedder
                .embed_query(query, &self.embedder.deadline())
                .map_err(|e| e.to_string())?,
            Arc::new(index),
        ))
    }

    fn report(&self, failure: Option<&str>) {
        self.reports
            .lock()
            .unwrap()
            .push(failure.map(str::to_string));
    }
}

struct Fixed;

impl Clock for Fixed {
    fn now_ms(&self) -> i64 {
        DAY
    }
}

struct World {
    store: Store,
    config: Config,
    source: Source,
}

/// Items an hour apart, so that each is a chunk of its own, except `with_next`, which is a minute
/// before the following item.
fn world(items: &[(&str, &str, bool, bool)]) -> World {
    let store = Store::open_in_memory().unwrap();
    let source = store
        .create_source("chat-main", "chat", "fake", 0)
        .unwrap()
        .id;
    let tx = store.begin().unwrap();
    let corp = tx.restriction_mask(&["corp".to_string()]).unwrap();
    let mut ts = DAY;
    for (id, text, restricted, with_next) in items {
        tx.upsert_item(
            source,
            &NewItem {
                container_aliases: Vec::new(),
                reference: None,
                src_item_id: id.to_string(),
                container_id: "room".into(),
                container_name: Some("가족방".into()),
                sender_id: None,
                sender_name: "홍길동".into(),
                ts_ms: ts,
                seq: None,
                title: None,
                text: text.to_string(),
                reply_to: None,
                attachments: vec![],
                extra: None,
                recipients: vec![],
                folder: None,
                restriction_mask: if *restricted { corp } else { 0 },
                category: None,
                edited_ms: None,
                reactions: None,
            },
            0,
            false,
        )
        .unwrap();
        ts += if *with_next { 60_000 } else { HOUR };
    }
    tx.commit().unwrap();
    let settings = crate::embed::tests::config("http://127.0.0.1:1/v1");
    let config = Config {
        file: None,
        data_dir: "/d".into(),
        db: "/d/a.db".into(),
        sources: vec![crate::config::tests::source("chat-main", &[])],
        schedules: vec![],
        mcp: Default::default(),
        audit: Default::default(),
        embed: Some(EmbedConfig {
            clearances: vec!["*".into()],
            ..settings.clone()
        }),
        chunk: ChunkConfig {
            session_gap: Duration::from_secs(1800),
            max_chars: 1200,
        },
    };
    index(&store, &Fixed, &crate::pipeline::Job::cli()).unwrap();
    let embedder = Embedder::new(Box::new(Topics), &settings);
    embed(
        &store,
        &config,
        &embedder,
        &Fixed,
        &KST,
        EmbedOptions::default(),
        &crate::pipeline::Job::cli(),
    )
    .unwrap();
    World {
        store,
        config,
        source: Source {
            embedder: Embedder::new(Box::new(Topics), &settings),
            down: false,
            reports: Default::default(),
        },
    }
}

use crate::config::EmbedConfig;

impl World {
    fn archive(&self) -> Archive<'_> {
        Archive {
            store: &self.store,
            sources: &self.config.sources,
            tz: KST,
            semantic: Some(&self.source),
            addresses: true,
            cold: None,
        }
    }

    fn search(&self, allow: &Allow, args: serde_json::Value) -> SearchResult {
        self.archive()
            .search(allow, &serde_json::from_value(args).unwrap())
            .unwrap()
    }

    /// The answer of the `search` tool to `args` in a scope that sees everything.
    fn call(&self, args: serde_json::Value) -> serde_json::Value {
        self.archive()
            .call(&Allow::All, Tool::Search, args)
            .unwrap()
            .0
    }

    /// Indexes and embeds what was stored since.
    fn index_and_embed(&self) {
        index(&self.store, &Fixed, &crate::pipeline::Job::cli()).unwrap();
        embed(
            &self.store,
            &self.config,
            &self.source.embedder,
            &Fixed,
            &KST,
            EmbedOptions::default(),
            &crate::pipeline::Job::cli(),
        )
        .unwrap();
    }

    fn text(&self, id: i64) -> String {
        self.store
            .conn()
            .query_row("SELECT text FROM items WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

fn plain(id: &str, text: &str) -> (String, String, bool, bool) {
    (id.to_string(), text.to_string(), false, false)
}

fn of(items: &[(String, String, bool, bool)]) -> Vec<(&str, &str, bool, bool)> {
    items
        .iter()
        .map(|(a, b, c, d)| (a.as_str(), b.as_str(), *c, *d))
        .collect()
}

/// An item of 홍길동 in the container `container` named `name`.
fn item(container: &str, name: &str, id: &str, ts_ms: i64, text: &str) -> NewItem {
    NewItem {
        container_aliases: Vec::new(),
        reference: None,
        src_item_id: id.into(),
        container_id: container.into(),
        container_name: Some(name.into()),
        sender_id: None,
        sender_name: "홍길동".into(),
        ts_ms,
        seq: None,
        title: None,
        text: text.into(),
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

#[test]
fn r43_semantic_hits_meet_the_category_of_the_request() {
    let items = [
        plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
        plain("b", "주말에 저녁 같이 먹자"),
    ];
    let w = world(&of(&items));
    // Whether the chunk of `a` answers a search by meaning.
    let found = |category: Option<&str>| -> bool {
        let mut args = json!({"query": "병원 진료"});
        if let Some(category) = category {
            args["category"] = json!(category);
        }
        w.search(&Allow::All, args)
            .hits
            .iter()
            .any(|hit| w.text(hit.anchor_item_id) == items[0].1)
    };
    let set = |class: &str, name: &str| {
        w.store
            .conn()
            .execute(
                "UPDATE items SET category = ?1, category_name = ?2 WHERE src_item_id = 'a'",
                [class, name],
            )
            .unwrap();
    };
    assert!(found(None));
    assert!(found(Some("none")));
    assert!(!found(Some("auto")));

    set("auto", "calendar");
    assert!(found(None));
    assert!(found(Some("auto/calendar")));
    assert!(!found(Some("auto/ticket")));
    assert!(!found(Some("none")));

    // A chunk made before its item became noise is left out until it is chunked again.
    set("noise", "spam");
    assert!(!found(None));
    assert!(
        found(Some("noise")),
        "only a request that names noise sees it"
    );
}

#[test]
fn r7_a_sender_that_two_names_hold_selects_the_chunks_of_both_and_no_other() {
    let items = [
        plain("a", "정형외과 예약함"),
        plain("b", "치과 다녀옴"),
        plain("c", "검진 결과 나옴"),
        plain("d", "저녁 뭐 먹지"),
    ];
    let w = world(&of(&items));
    w.store
        .conn()
        .execute_batch(
            "UPDATE items SET sender_name = '김철수' WHERE src_item_id = 'a';
             UPDATE items SET sender_name = '김영희' WHERE src_item_id = 'b';
             UPDATE items SET sender_name = '박부장' WHERE src_item_id = 'c';
             UPDATE items SET sender_name = '이영희' WHERE src_item_id = 'd';",
        )
        .unwrap();
    // `진료` is in no text, so every hit is found by meaning.
    let found = |args: serde_json::Value| -> Vec<String> {
        let answer = w.call(args);
        assert_eq!(answer["semantic"], json!("ok"), "{answer}");
        let mut ids: Vec<String> = answer["hits"]
            .as_array()
            .unwrap()
            .iter()
            .inspect(|hit| assert_eq!(hit["matched"], json!(["semantic"]), "{hit}"))
            .flat_map(|hit| hit["lines"].as_array().unwrap().clone())
            .map(|line| line["source_item_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(found(json!({"query": "진료"})), ["a", "b", "c", "d"]);
    assert_eq!(found(json!({"query": "진료", "sender": "김"})), ["a", "b"]);
    assert_eq!(
        found(json!({"query": "진료", "sender": "영희"})),
        ["b", "d"]
    );
}

/// The `source_item_id` of the anchor of each hit of `args`, every hit found by meaning alone.
fn meaning_anchors(w: &World, args: serde_json::Value) -> Vec<String> {
    let result = w.search(&Allow::All, args);
    assert_eq!(result.semantic, Semantic::Ok);
    result
        .hits
        .iter()
        .map(|hit| {
            assert_eq!(hit.matched, [Matched::Semantic]);
            let anchor = hit
                .lines
                .iter()
                .find(|line| line.item_id == hit.anchor_item_id);
            anchor.unwrap().source_item_id.clone()
        })
        .collect()
}

#[test]
fn r7_a_chunk_whose_item_of_the_sender_is_outside_the_period_is_no_semantic_hit() {
    let items = [
        ("a".to_string(), "병원 예약했어".to_string(), false, true),
        plain("b", "응"),
    ];
    let w = world(&of(&items));
    w.store
        .conn()
        .execute_batch(
            "UPDATE items SET sender_name = '김민수', folder = 'Sent' WHERE src_item_id = 'a';
             UPDATE items SET sender_name = '이영희' WHERE src_item_id = 'b';",
        )
        .unwrap();
    // The period starts at `b`, a minute after `a`.
    let from = "2026-11-27T00:01:00+09:00";
    assert_eq!(
        meaning_anchors(&w, json!({"query": "진료", "sender": "김민수"})),
        ["a"]
    );
    assert_eq!(
        meaning_anchors(&w, json!({"query": "진료", "folder": "Sent"})),
        ["a"]
    );
    assert!(
        meaning_anchors(
            &w,
            json!({"query": "진료", "sender": "김민수", "from": from})
        )
        .is_empty(),
        "no item is by the sender and in the period"
    );
    assert!(
        meaning_anchors(&w, json!({"query": "진료", "folder": "Sent", "from": from})).is_empty(),
        "no item is in the folder and in the period"
    );
}

#[test]
fn r7_a_period_between_the_items_of_a_chunk_selects_none_of_it_by_meaning() {
    let items = [
        ("a".to_string(), "병원 예약했어".to_string(), false, true),
        plain("b", "응"),
    ];
    let w = world(&of(&items));
    assert_eq!(meaning_anchors(&w, json!({"query": "진료"})), ["a"]);
    // The chunk spans the period, and its items are a minute apart on either side of it.
    assert!(
        meaning_anchors(
            &w,
            json!({
                "query": "진료",
                "from": "2026-11-27T00:00:30+09:00",
                "to": "2026-11-27T00:01:00+09:00"
            })
        )
        .is_empty()
    );
}

#[test]
fn r7_the_anchor_of_a_hit_found_by_meaning_alone_is_its_first_item_that_meets_the_filters() {
    let items = [
        ("a".to_string(), "정형외과 예약함".to_string(), false, true),
        ("b".to_string(), "몇 시야".to_string(), false, true),
        plain("c", "4시"),
    ];
    let w = world(&of(&items));
    w.store
        .conn()
        .execute_batch(
            "UPDATE items SET sender_name = '김민수' WHERE src_item_id IN ('a', 'c');
             UPDATE items SET sender_name = '이영희' WHERE src_item_id = 'b';",
        )
        .unwrap();
    // `b` is a minute after `a`, and `c` a minute after `b`.
    let from = "2026-11-27T00:01:00+09:00";
    assert_eq!(meaning_anchors(&w, json!({"query": "진료"})), ["a"]);
    assert_eq!(
        meaning_anchors(&w, json!({"query": "진료", "sender": "이영희"})),
        ["b"]
    );
    assert_eq!(
        meaning_anchors(&w, json!({"query": "진료", "from": from})),
        ["b"]
    );
    let both = json!({"query": "진료", "sender": "김민수", "from": from});
    assert_eq!(meaning_anchors(&w, both.clone()), ["c"]);
    let lines: Vec<String> = w.search(&Allow::All, both).hits[0]
        .lines
        .iter()
        .map(|line| line.source_item_id.clone())
        .collect();
    assert_eq!(
        lines,
        ["a", "b", "c"],
        "the lines are the items of the chunk"
    );
}

#[test]
fn r33_semantic_hits_meet_the_recipient_and_folder_filters() {
    let items = [
        plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
        plain("b", "주말에 저녁 같이 먹자"),
    ];
    let w = world(&of(&items));
    w.store
        .conn()
        .execute_batch(
            "UPDATE items SET folder = 'Sent' WHERE src_item_id = 'a';
             INSERT INTO item_recipients (item_id, pos, role, name)
             SELECT id, 0, 'to', '엄마' FROM items WHERE src_item_id = 'a';",
        )
        .unwrap();
    let anchors = |args: serde_json::Value| -> Vec<String> {
        w.search(&Allow::All, args)
            .hits
            .iter()
            .map(|hit| w.text(hit.anchor_item_id))
            .collect()
    };
    assert_eq!(
        anchors(json!({"query": "병원 진료", "recipient": "엄마"})),
        ["아빠 정형외과 예약 화요일 4시로 바꿨어"]
    );
    assert!(anchors(json!({"query": "병원 진료", "recipient": "아빠"})).is_empty());
    assert!(anchors(json!({"query": "병원 진료", "folder": "inbox"})).is_empty());
}

#[test]
fn r7_semantic_hits_meet_the_container_id_source_and_kind_filters() {
    // `진료` is in no text, so every hit is found by meaning: `a` in `room` and `b` in `room2` of the
    // chat, `c` in a mail of another source and kind.
    let mut w = world(&of(&[plain("a", "정형외과 예약함")]));
    let chat = w.store.source("chat-main").unwrap().unwrap().id;
    let mail = w
        .store
        .create_source("mail-main", "email", "fake", 0)
        .unwrap()
        .id;
    w.config
        .sources
        .push(crate::config::tests::source("mail-main", &[]));
    let tx = w.store.begin().unwrap();
    tx.upsert_item(
        chat,
        &item("room2", "회사방", "b", DAY + HOUR, "치과 다녀옴"),
        0,
        false,
    )
    .unwrap();
    tx.upsert_item(
        mail,
        &item("thread", "검진 안내", "c", DAY + 2 * HOUR, "검진 결과 나옴"),
        0,
        false,
    )
    .unwrap();
    tx.commit().unwrap();
    w.index_and_embed();
    let container = |id: &str| -> i64 {
        w.store
            .conn()
            .query_row(
                "SELECT id FROM containers WHERE src_container_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    };
    let found = |args: serde_json::Value| -> Vec<String> {
        let mut anchors = meaning_anchors(&w, args);
        anchors.sort();
        anchors
    };
    assert_eq!(found(json!({"query": "진료"})), ["a", "b", "c"]);
    assert_eq!(
        found(json!({"query": "진료", "source": "mail-main"})),
        ["c"]
    );
    assert_eq!(
        found(json!({"query": "진료", "source": ["chat-main"]})),
        ["a", "b"]
    );
    assert_eq!(found(json!({"query": "진료", "kind": "email"})), ["c"]);
    assert_eq!(found(json!({"query": "진료", "kind": "chat"})), ["a", "b"]);
    assert_eq!(
        found(json!({"query": "진료", "container_id": container("room2")})),
        ["b"]
    );
    assert_eq!(
        found(json!({
            "query": "진료",
            "container_id": [container("room"), container("thread")]
        })),
        ["a", "c"]
    );
    assert!(
        found(json!({
            "query": "진료",
            "kind": "chat",
            "container_id": container("thread")
        }))
        .is_empty(),
        "the container is in a source of another kind"
    );
}

#[test]
fn r5_a_question_in_other_words_is_found_by_meaning() {
    let items = [
        plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
        plain("b", "주말에 저녁 같이 먹자"),
        plain("c", "여행 숙소 예약했어"),
    ];
    let w = world(&of(&items));
    let result = w.search(&Allow::All, json!({"query": "병원 진료"}));
    assert_eq!(result.semantic, Semantic::Ok);
    assert_eq!(
        w.text(result.hits[0].anchor_item_id),
        "아빠 정형외과 예약 화요일 4시로 바꿨어"
    );
    assert_eq!(
        result.hits[0].matched,
        [Matched::Semantic],
        "no word of the query is in it"
    );
    let keyword_only = w.search(
        &Allow::All,
        json!({"query": "병원 진료", "semantic": false}),
    );
    assert_eq!(
        (keyword_only.semantic, keyword_only.hits.len()),
        (Semantic::Disabled, 0)
    );
}

#[test]
fn r45_a_hit_found_by_meaning_alone_comes_with_the_words_no_text_holds() {
    let items = [
        plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
        plain("b", "주말에 저녁 같이 먹자"),
    ];
    let w = world(&of(&items));
    let by_meaning = w.search(&Allow::All, json!({"query": "정형외과 병원 진료"}));
    assert_eq!(by_meaning.semantic, Semantic::Ok);
    assert!(
        !by_meaning.hits.is_empty()
            && by_meaning
                .hits
                .iter()
                .all(|hit| hit.matched == [Matched::Semantic]),
        "{by_meaning:?}"
    );
    assert_eq!(by_meaning.words_in_no_text, ["병원", "진료"]);
    assert_eq!(
        by_meaning.would_match,
        [],
        "an answer with hits names no change"
    );
    let by_keyword = w.search(&Allow::All, json!({"query": "정형외과 예약"}));
    assert!(by_keyword.hits[0].matched.contains(&Matched::Keyword));
    assert_eq!(by_keyword.words_in_no_text, Vec::<String>::new());
}

#[test]
fn r47_matches_counts_keyword_matches_beside_hits_found_by_meaning_alone() {
    let items = [
        plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
        plain("b", "주말에 저녁 같이 먹자"),
    ];
    let w = world(&of(&items));
    let answer = w.call(json!({"query": "병원 진료"}));
    assert_eq!(answer["semantic"], json!("ok"));
    let hits = answer["hits"].as_array().unwrap();
    assert!(
        !hits.is_empty() && hits.iter().all(|hit| hit["matched"] == json!(["semantic"])),
        "{answer}"
    );
    assert_eq!(answer["matches"], json!({"total": 0}), "{answer}");
}

#[test]
fn r47_semantic_true_in_time_order_is_disabled_and_changes_no_hit() {
    let items = [
        plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
        plain("b", "주말에 저녁 같이 먹자"),
        plain("c", "여행 숙소 예약했어"),
    ];
    let w = world(&of(&items));
    assert_eq!(
        w.call(json!({"query": "예약 병원", "mode": "any"}))["semantic"],
        json!("ok"),
        "embedding is on"
    );
    for order in ["oldest", "newest"] {
        let asked = w.call(json!({"query": "예약", "order": order, "semantic": true}));
        assert_eq!(asked["semantic"], json!("disabled"), "{order}");
        assert_eq!(
            asked["hits"].as_array().unwrap().len(),
            2,
            "{order}: {asked}"
        );
        assert_eq!(
            asked,
            w.call(json!({"query": "예약", "order": order})),
            "{order}"
        );
    }
}

#[test]
fn r45_the_evaluation_rankings_with_embedding_compute_none_of_the_fields() {
    let items = [
        plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
        plain("b", "주말에 저녁 같이 먹자"),
    ];
    let w = world(&of(&items));
    let archive = Archive {
        store: &w.store,
        sources: &w.config.sources,
        tz: KST,
        semantic: Some(&w.source),
        addresses: true,
        cold: None,
    };
    let args: SearchArgs = serde_json::from_value(json!({"query": "정형외과 병원"})).unwrap();
    let searched = w.search(&Allow::All, json!({"query": "정형외과 병원"}));
    assert_eq!(searched.words_in_no_text, ["병원"]);
    for ranking in [Ranking::Semantic, Ranking::Keyword] {
        let ranked = archive.search_as(&Allow::All, &args, ranking).unwrap();
        assert_eq!(
            (
                ranked.words_in_no_text,
                ranked.words_in_sender_names,
                ranked.words_in_container_names,
                ranked.would_match
            ),
            (vec![], vec![], vec![], vec![]),
            "{ranking:?}"
        );
    }
    let by_meaning = archive
        .search_as(&Allow::All, &args, Ranking::Semantic)
        .unwrap();
    assert!(!by_meaning.hits.is_empty(), "{by_meaning:?}");
}

#[test]
fn a_hit_of_both_rankings_comes_first() {
    let items = [
        plain("a", "다음 미팅 일정 잡자"),
        plain("b", "회의 안건 정리해서 공유할게"),
        plain("c", "회의실 청소 담당 정하자"),
        plain("d", "점심 뭐 먹지"),
    ];
    let w = world(&of(&items));
    let result = w.search(&Allow::All, json!({"query": "회의 안건"}));
    assert_eq!(
        w.text(result.hits[0].anchor_item_id),
        "회의 안건 정리해서 공유할게"
    );
    assert_eq!(
        result.hits[0].matched,
        [Matched::Keyword, Matched::Semantic]
    );
    let found: Vec<String> = result
        .hits
        .iter()
        .map(|hit| w.text(hit.anchor_item_id))
        .collect();
    assert!(
        found.contains(&"다음 미팅 일정 잡자".to_string()),
        "found by meaning: {found:?}"
    );
}

#[test]
fn the_matches_of_one_chunk_take_one_keyword_rank() {
    // Eight matches in one session, which is one chunk, and four chunks of the topic that hold no word
    // of the query, so that the semantic ranking is these five chunks.
    let mut items: Vec<_> = (0..8)
        .map(|i| (format!("a{i}"), "회의".to_string(), false, i < 7))
        .collect();
    items.extend([
        plain("s1", "미팅 일정 잡자"),
        plain("s2", "안건 정리했어"),
        plain("s3", "미팅 장소 공유"),
        plain("s4", "안건 하나 추가"),
    ]);
    let w = world(&of(&items));
    // A longer match, below the eight by BM25, in a room of its own and after the embed stage ran, so
    // that it is a unit of the keyword ranking alone and its window shows no other item.
    let source = w.store.source("chat-main").unwrap().unwrap().id;
    let tx = w.store.begin().unwrap();
    let late = NewItem {
        container_aliases: Vec::new(),
        reference: None,
        src_item_id: "b".into(),
        container_id: "work".into(),
        container_name: Some("팀방".into()),
        sender_id: None,
        sender_name: "홍길동".into(),
        ts_ms: DAY + 20 * HOUR,
        seq: None,
        title: None,
        text: "회의 끝나고 다 같이 저녁 먹으러 가자".into(),
        reply_to: None,
        attachments: vec![],
        extra: None,
        recipients: vec![],
        folder: None,
        restriction_mask: 0,
        category: None,
        edited_ms: None,
        reactions: None,
    };
    tx.upsert_item(source, &late, 0, false).unwrap();
    tx.commit().unwrap();
    index(&w.store, &Fixed, &crate::pipeline::Job::cli()).unwrap();

    let result = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(result.semantic, Semantic::Ok);
    let anchors: Vec<String> = result
        .hits
        .iter()
        .map(|hit| w.text(hit.anchor_item_id))
        .collect();
    let second = anchors
        .iter()
        .position(|text| text == &late.text)
        .unwrap_or_else(|| panic!("{anchors:?}"));
    assert_eq!(result.hits[second].matched, [Matched::Keyword]);
    // Keyword rank 1 scores as semantic rank 1 does and wins the tie, so only the chunk of semantic
    // rank 0 can come first among those found by meaning alone.
    let by_meaning_first = result.hits[..second]
        .iter()
        .filter(|hit| hit.matched == [Matched::Semantic])
        .count();
    assert!(by_meaning_first <= 1, "{anchors:?}");
}

#[test]
fn chunks_of_the_same_text_are_one_unit_with_one_rank_in_each_ranking() {
    // By meaning to `회의`: the same text in three rooms of one name first, then `미팅 끝나고 저녁`,
    // then the two keyword matches, which hold two more topics.
    let same = "미팅 일정 잡자";
    let w = world(&of(&[
        plain("k1", "회의 저녁 숙소"),
        plain("k2", "회의 점심 비행기"),
        plain("q", "미팅 끝나고 저녁"),
        plain("d", same),
    ]));
    let source = w.store.source("chat-main").unwrap().unwrap().id;
    let tx = w.store.begin().unwrap();
    for room in ["room2", "room3"] {
        tx.upsert_item(
            source,
            &item(room, "가족방", room, DAY + 3 * HOUR, same),
            0,
            false,
        )
        .unwrap();
    }
    tx.commit().unwrap();
    w.index_and_embed();
    let copies: i64 = w
        .store
        .conn()
        .query_row(
            "SELECT max(n) FROM (SELECT count(*) AS n FROM chunks GROUP BY text_hash)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(copies, 3);
    // A keyword match below the two by BM25 and in no chunk: keyword rank 2 alone.
    let late = "회의 자료는 내일 오전까지 메일로 보내 주세요";
    let tx = w.store.begin().unwrap();
    tx.upsert_item(
        source,
        &item("work", "팀방", "r", DAY + 20 * HOUR, late),
        0,
        false,
    )
    .unwrap();
    tx.commit().unwrap();
    index(&w.store, &Fixed, &crate::pipeline::Job::cli()).unwrap();

    let result = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(result.semantic, Semantic::Ok);
    let anchors: Vec<String> = result
        .hits
        .iter()
        .map(|hit| w.text(hit.anchor_item_id))
        .collect();
    assert_eq!(
        anchors.iter().filter(|text| *text == same).count(),
        1,
        "{anchors:?}"
    );
    let at = |text: &str| {
        anchors
            .iter()
            .position(|anchor| anchor == text)
            .unwrap_or_else(|| panic!("{text}: {anchors:?}"))
    };
    // Semantic rank 1 (1/62) is above keyword rank 2 (1/63); with the copies at ranks 1 and 2 it
    // would be rank 3 (1/64).
    assert!(at("미팅 끝나고 저녁") < at(late), "{anchors:?}");
}

#[test]
fn a_chunk_is_one_hit_with_its_items_as_lines() {
    let items = [
        (
            "a".to_string(),
            "내일 회의 몇 시야".to_string(),
            false,
            true,
        ),
        ("b".to_string(), "3시".to_string(), false, true),
        ("c".to_string(), "회의실은 2층".to_string(), false, false),
        plain("d", "점심 메뉴"),
    ];
    let w = world(&of(&items));
    let result = w.search(&Allow::All, json!({"query": "회의"}));
    let first = &result.hits[0];
    let lines: Vec<String> = first
        .lines
        .iter()
        .map(|line| w.text(line.item_id))
        .collect();
    assert_eq!(lines, ["내일 회의 몇 시야", "3시", "회의실은 2층"]);
    assert_eq!(
        first.lines.iter().map(|line| line.hit).collect::<Vec<_>>(),
        [true, false, true]
    );
    assert_eq!(
        result
            .hits
            .iter()
            .filter(|hit| hit.lines.len() == 3)
            .count(),
        1,
        "two keyword items, one unit"
    );
}

#[test]
fn r26_a_hidden_item_is_left_out_of_semantic_search_but_not_its_neighbours() {
    let items = [
        (
            "a".to_string(),
            "사내 병원 검진 일정".to_string(),
            true,
            true,
        ),
        ("b".to_string(), "정형외과 예약함".to_string(), false, false),
        plain("c", "저녁 뭐 먹지"),
    ];
    let w = world(&of(&items));
    let restricted = w.search(&Allow::Restrictions(vec![]), json!({"query": "진료"}));
    assert!(
        restricted.hits.iter().all(|hit| hit
            .lines
            .iter()
            .all(|line| !w.text(line.item_id).contains("사내"))),
        "{restricted:?}"
    );
    assert!(
        restricted.hits.iter().any(|hit| {
            w.text(hit.anchor_item_id) == "정형외과 예약함" && hit.matched == [Matched::Semantic]
        }),
        "a chunk ends where restrictions change, so the hidden item has a chunk of its own: {restricted:?}"
    );
    let everything = w.search(&Allow::All, json!({"query": "진료"}));
    assert!(everything.hits.iter().any(|hit| {
        hit.lines
            .iter()
            .any(|line| w.text(line.item_id).contains("사내"))
    }));
}

#[test]
fn r26_a_source_gone_from_the_configuration_is_left_out_of_semantic_search() {
    // `진료` is in no text, so every hit is a semantic one.
    let mut w = world(&of(&[
        plain("a", "정형외과 예약함"),
        plain("b", "저녁 뭐 먹지"),
    ]));
    let found = |w: &World, allow: &Allow| {
        let result = w.search(allow, json!({"query": "진료"}));
        assert_eq!(result.semantic, Semantic::Ok);
        result.hits.len()
    };
    let cleared = Allow::Restrictions(vec!["corp".into()]);
    assert_eq!(found(&w, &cleared), 2);
    w.config.sources.clear();
    assert_eq!(found(&w, &cleared), 0);
    assert_eq!(found(&w, &Allow::All), 2);
}

#[test]
fn the_pieces_of_a_long_item_are_one_hit() {
    let long = (0..40)
        .map(|i| format!("병원 검진 안내 {i}번째 문단입니다. 금식은 전날 밤부터."))
        .collect::<Vec<_>>()
        .join("\n\n");
    let items = [
        plain("a", &long),
        plain("b", "저녁 뭐 먹지"),
        plain("c", "여행 숙소"),
    ];
    let w = world(&of(&items));
    let pieces: i64 = w
        .store
        .conn()
        .query_row(
            "SELECT count(*) FROM chunk_items WHERE item_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pieces > 1, "the item is split: {pieces}");
    let result = w.search(&Allow::All, json!({"query": "진료"}));
    let repeats = result
        .hits
        .iter()
        .filter(|hit| hit.anchor_item_id == 1)
        .count();
    assert_eq!(repeats, 1, "{} hits", result.hits.len());
}

#[test]
fn an_endpoint_that_does_not_answer_leaves_the_keyword_hits() {
    let items = [plain("a", "주간회의 자료"), plain("b", "정형외과 예약")];
    let mut w = world(&of(&items));
    w.source.down = true;
    let result = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(result.semantic, Semantic::Unavailable);
    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].matched, [Matched::Keyword]);
}

#[test]
fn the_semantic_half_reports_why_a_search_answers_with_keyword_results() {
    let items = [plain("a", "주간회의 자료"), plain("b", "정형외과 예약")];
    let mut w = world(&of(&items));
    w.search(&Allow::All, json!({"query": "회의"}));
    w.source.down = true;
    w.search(&Allow::All, json!({"query": "회의"}));
    w.search(&Allow::All, json!({"query": "회의", "semantic": false}));
    assert_eq!(
        *w.source.reports.lock().unwrap(),
        [None, Some("the endpoint did not answer".to_string())],
        "a search without its semantic half reports nothing"
    );
}

#[test]
fn a_fused_hit_that_an_earlier_hit_shows_is_folded_into_it() {
    // Twelve matches in a row that arrived after the embed stage ran, so that no chunk holds them.
    let w = world(&of(&[plain("a", "점심 메뉴"), plain("b", "여행 숙소")]));
    let source = w.store.source("chat-main").unwrap().unwrap().id;
    let tx = w.store.begin().unwrap();
    for i in 0..12 {
        let late = NewItem {
            container_aliases: Vec::new(),
            reference: None,
            src_item_id: format!("r{i:02}"),
            container_id: "room".into(),
            container_name: Some("가족방".into()),
            sender_id: None,
            sender_name: "홍길동".into(),
            ts_ms: DAY + 10 * HOUR + i * 60_000,
            seq: None,
            title: None,
            text: "회의 안건".into(),
            reply_to: None,
            attachments: vec![],
            extra: None,
            recipients: vec![],
            folder: None,
            restriction_mask: 0,
            category: None,
            edited_ms: None,
            reactions: None,
        };
        tx.upsert_item(source, &late, 0, false).unwrap();
    }
    tx.commit().unwrap();
    index(&w.store, &Fixed, &crate::pipeline::Job::cli()).unwrap();

    let result = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(result.semantic, Semantic::Ok);
    let mut shown = HashSet::new();
    for hit in &result.hits {
        assert!(
            !shown.contains(&hit.anchor_item_id),
            "{} is a line of an earlier hit",
            w.text(hit.anchor_item_id)
        );
        shown.extend(hit.lines.iter().map(|line| line.item_id));
    }
    let matched: HashSet<i64> = result
        .hits
        .iter()
        .flat_map(|hit| hit.lines.iter().filter(|line| line.hit))
        .map(|line| line.item_id)
        .collect();
    assert_eq!(matched.len(), 12, "every match is a line with hit set");
    let both = result
        .hits
        .iter()
        .find(|hit| {
            hit.lines
                .iter()
                .any(|line| w.text(line.item_id) == "여행 숙소")
        })
        .unwrap();
    assert_eq!(
        both.matched,
        [Matched::Keyword, Matched::Semantic],
        "the chunk of 여행 숙소 is folded into the window that shows it"
    );
}

/// The `source_item_id` of each line of `hit`.
fn line_ids(hit: &SearchHit) -> Vec<&str> {
    hit.lines
        .iter()
        .map(|line| line.source_item_id.as_str())
        .collect()
}

#[test]
fn the_anchor_of_a_chunk_is_its_best_keyword_match_and_not_its_first_item() {
    // One chunk of two matches; the shorter text, the second, ranks first by BM25.
    let items = [
        (
            "a".to_string(),
            "회의 끝나고 다 같이 저녁 먹으러 가자".to_string(),
            false,
            true,
        ),
        plain("b", "회의"),
        plain("c", "점심 뭐 먹지"),
    ];
    let w = world(&of(&items));
    let result = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(result.semantic, Semantic::Ok);
    let first = &result.hits[0];
    assert_eq!(line_ids(first), ["a", "b"], "the lines are the chunk");
    assert_eq!(w.text(first.anchor_item_id), "회의");
}

#[test]
fn without_the_semantic_half_a_keyword_match_is_a_hit_of_its_window_and_not_of_its_chunk() {
    let items = [
        (
            "a".to_string(),
            "회의 끝나고 다 같이 저녁 먹으러 가자".to_string(),
            false,
            true,
        ),
        plain("b", "회의"),
        plain("c", "점심 뭐 먹지"),
    ];
    let mut w = world(&of(&items));
    w.source.down = true;
    let result = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(result.semantic, Semantic::Unavailable);
    assert_eq!(
        result.hits.len(),
        1,
        "the match a is a line of the hit of b"
    );
    let hit = &result.hits[0];
    assert_eq!(w.text(hit.anchor_item_id), "회의");
    assert_eq!(hit.matched, [Matched::Keyword]);
    assert_eq!(
        line_ids(hit),
        ["a", "b", "c"],
        "the window of b reaches past the chunk of a and b"
    );
}

#[test]
fn a_keyword_match_whose_chunk_holds_a_hidden_item_is_a_hit_of_its_window() {
    let items = [
        ("a".to_string(), "내일 몇 시야".to_string(), false, true),
        plain("b", "회의 안건 정리했어"),
        plain("c", "점심 뭐 먹지"),
    ];
    let w = world(&of(&items));
    // Restricted after the chunk of a and b was made, so that the chunk holds a hidden item.
    let tx = w.store.begin().unwrap();
    let corp = tx.restriction_mask(&["corp".to_string()]).unwrap();
    tx.commit().unwrap();
    w.store
        .conn()
        .execute(
            "UPDATE items SET restriction_mask = ?1 WHERE src_item_id = 'a'",
            [corp],
        )
        .unwrap();

    let everything = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(line_ids(&everything.hits[0]), ["a", "b"]);

    let restricted = w.search(&Allow::Restrictions(vec![]), json!({"query": "회의"}));
    assert_eq!(restricted.semantic, Semantic::Ok);
    let hit = &restricted.hits[0];
    assert_eq!(w.text(hit.anchor_item_id), "회의 안건 정리했어");
    assert!(hit.matched.contains(&Matched::Keyword), "{hit:?}");
    assert_eq!(
        line_ids(hit),
        ["b", "c"],
        "the item and the visible items after it, not the chunk"
    );
}

#[test]
fn copies_of_one_text_that_the_keyword_ranking_finds_are_one_hit_of_both_rankings() {
    // The same text in one room on one day: two chunks of one text_hash.
    let w = world(&of(&[
        plain("d1", "회의 일정 잡자"),
        plain("x", "점심 뭐 먹지"),
        plain("d2", "회의 일정 잡자"),
        plain("y", "여행 숙소"),
    ]));
    let copies: i64 = w
        .store
        .conn()
        .query_row(
            "SELECT max(n) FROM (SELECT count(*) AS n FROM chunks GROUP BY text_hash)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(copies, 2);

    let result = w.search(&Allow::All, json!({"query": "회의"}));
    assert_eq!(result.semantic, Semantic::Ok);
    let same: Vec<&SearchHit> = result
        .hits
        .iter()
        .filter(|hit| w.text(hit.anchor_item_id) == "회의 일정 잡자")
        .collect();
    assert_eq!(same.len(), 1, "{:?}", result.hits);
    assert_eq!(same[0].matched, [Matched::Keyword, Matched::Semantic]);
    assert_eq!(same[0].lines.len(), 1, "the lines are one copy");
    assert_eq!(result.matches, Some(Matches::Total(2)));
}

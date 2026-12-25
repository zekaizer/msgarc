use crate::store::tests::{item, one, store_with_source};
use crate::store::{NewItem, Store, Upsert};

#[test]
fn a_container_keeps_its_name_when_an_item_omits_it() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 1, "a"), 1, false)
        .unwrap();
    let mut unnamed = item("m2", 2, "b");
    unnamed.container_name = None;
    tx.upsert_item(source, &unnamed, 1, false).unwrap();
    let mut renamed = item("m3", 3, "c");
    renamed.container_name = Some("새 이름".to_string());
    tx.upsert_item(source, &renamed, 1, false).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        one::<String>(&store, "SELECT name FROM containers"),
        "새 이름"
    );
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM containers"), 1);
}

fn in_thread(id: &str, ts_ms: i64, container: &str, aliases: &[&str]) -> NewItem {
    NewItem {
        container_id: container.to_string(),
        container_aliases: aliases.iter().map(|alias| alias.to_string()).collect(),
        container_name: None,
        ..item(id, ts_ms, id)
    }
}

/// The containers in the order they were stored, each with the ids of its items.
fn threads(store: &Store) -> Vec<(String, Vec<String>)> {
    let mut containers = store
        .conn
        .prepare("SELECT id, source_id || ':' || src_container_id FROM containers ORDER BY id")
        .unwrap();
    let mut items = store
        .conn
        .prepare("SELECT src_item_id FROM items WHERE container_id = ?1 ORDER BY src_item_id")
        .unwrap();
    let found: Vec<(i64, String)> = containers
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    found
        .into_iter()
        .map(|(id, name)| {
            let held = items
                .query_map([id], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (name, held)
        })
        .collect()
}

fn thread(name: &str, items: &[&str]) -> (String, Vec<String>) {
    (
        name.to_string(),
        items.iter().map(|id| id.to_string()).collect(),
    )
}

#[test]
fn containers_that_share_an_alias_become_the_one_stored_first() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("a", 1_000, "a", &[]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("c", 3_000, "b", &["c"]), 1, false)
        .unwrap();
    tx.tx
        .execute_batch(
            "UPDATE containers SET dirty_from_ms = NULL;
             INSERT INTO chunks (container_id, ts_start, ts_end, text_hash, chunker_version)
             SELECT containers.id, ts_ms, ts_ms, x'00', 1 FROM containers JOIN items ON container_id = containers.id;",
        )
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        threads(&store),
        [thread("1:a", &["a"]), thread("1:b", &["c"])]
    );

    // The mail between them names both.
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("b", 2_000, "a", &["b"]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(threads(&store), [thread("1:a", &["a", "b", "c"])]);
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
        Some(i64::MIN),
        "the whole container is chunked again"
    );
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT last_ts_ms FROM containers"),
        Some(3_000)
    );
    assert_eq!(
        one::<i64>(&store, "SELECT ts_start FROM chunks"),
        1_000,
        "the chunks of the container that went are gone"
    );

    // The id of the container that went, and an alias, name the one that stayed.
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("d", 4_000, "b", &[]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("e", 5_000, "c", &["f"]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("g", 6_000, "f", &[]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        threads(&store),
        [thread("1:a", &["a", "b", "c", "d", "e", "g"])]
    );
}

#[test]
fn a_container_made_after_a_merge_gets_an_id_above_every_earlier_one() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("a", 1_000, "a", &[]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("b", 2_000, "b", &[]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    let highest: i64 = one(&store, "SELECT max(id) FROM containers");

    // The one stored last goes in the merge, which leaves its id above every row.
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("c", 3_000, "a", &["b"]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert!(one::<i64>(&store, "SELECT max(id) FROM containers") < highest);
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("d", 4_000, "d", &[]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    let made: i64 = one(
        &store,
        "SELECT id FROM containers WHERE src_container_id = 'd'",
    );
    assert!(made > highest, "{made} is not above {highest}");
}

#[test]
fn a_chain_of_parents_becomes_one_container_in_every_order_of_arrival() {
    // Each mail names its parent alone, as a reply with `In-Reply-To` and no `References` does.
    let chain = [
        ("a", "a", vec![]),
        ("b", "a", vec!["b"]),
        ("c", "b", vec!["c"]),
        ("d", "c", vec!["d"]),
    ];
    let mut orders = vec![vec![]];
    for _ in 0..chain.len() {
        orders = orders
            .into_iter()
            .flat_map(|order: Vec<usize>| {
                (0..chain.len())
                    .filter(|next| !order.contains(next))
                    .map(|next| [order.clone(), vec![next]].concat())
                    .collect::<Vec<_>>()
            })
            .collect();
    }
    assert_eq!(orders.len(), 24);
    for order in orders {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        for at in &order {
            let (id, container, aliases) = &chain[*at];
            tx.upsert_item(source, &in_thread(id, 1_000, container, aliases), 1, false)
                .unwrap();
        }
        tx.commit().unwrap();
        let found = threads(&store);
        assert_eq!(found.len(), 1, "{order:?}: {found:?}");
        assert_eq!(found[0].1, ["a", "b", "c", "d"], "{order:?}");
    }
}

#[test]
fn an_alias_names_a_container_of_its_source_alone_and_stated_again_changes_nothing() {
    let (store, source) = store_with_source();
    let other = store.create_source("other", "chat", "jsonl", 1).unwrap();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("a", 1_000, "a", &["x"]), 1, false)
        .unwrap();
    tx.upsert_item(other.id, &in_thread("b", 1_000, "b", &["x", "a"]), 1, false)
        .unwrap();
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    assert_eq!(
        tx.upsert_item(
            source,
            &in_thread("a", 1_000, "a", &["x", "a", "x"]),
            1,
            false
        )
        .unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();
    assert_eq!(
        threads(&store),
        [thread("1:a", &["a"]), thread("2:b", &["b"])]
    );
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT count(*) FROM containers WHERE dirty_from_ms IS NOT NULL"
        ),
        0
    );
    assert_eq!(
        one::<String>(
            &store,
            "SELECT group_concat(source_id || ':' || key, ' ') FROM container_keys"
        ),
        "1:x 2:a 2:x"
    );
}

#[test]
fn a_container_keeps_its_name_through_a_merge_until_an_item_states_another() {
    let (store, source) = store_with_source();
    let named = |id: &str, container: &str, aliases: &[&str], name: Option<&str>| NewItem {
        container_name: name.map(str::to_string),
        ..in_thread(id, 1_000, container, aliases)
    };
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &named("a", "a", &[], Some("주간 보고")), 1, false)
        .unwrap();
    tx.upsert_item(source, &named("b", "b", &[], Some("다른 제목")), 1, false)
        .unwrap();
    tx.upsert_item(source, &named("c", "b", &["a"], None), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        one::<String>(&store, "SELECT name FROM containers"),
        "주간 보고"
    );
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &named("d", "b", &[], Some("새 제목")), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        one::<String>(&store, "SELECT name FROM containers"),
        "새 제목"
    );
}

#[test]
fn add_aliases_merges_the_container_of_a_stored_item() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("a", 1_000, "a", &[]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("b", 2_000, "b", &[]), 1, false)
        .unwrap();
    tx.add_aliases(source, "gone", &["a".to_string(), "b".to_string()])
        .unwrap();
    tx.add_aliases(source, "b", &[]).unwrap();
    tx.commit().unwrap();
    assert_eq!(threads(&store).len(), 2);
    let tx = store.begin().unwrap();
    tx.add_aliases(source, "b", &["a".to_string(), "c".to_string()])
        .unwrap();
    tx.upsert_item(source, &in_thread("d", 3_000, "c", &[]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(threads(&store), [thread("1:a", &["a", "b", "d"])]);
}

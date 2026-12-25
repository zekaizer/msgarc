//! `msgarc search` when matches next to each other share a hit: each item that matched is printed
//! once, the anchor of each hit before the other matches of that hit. A hit too large for an answer
//! is named with the command that reads it.

mod common;

use common::*;

#[test]
fn search_prints_every_item_that_matched_once() {
    let world = World::new();
    // Twelve matches in a row take four hits whose windows overlap.
    let texts: Vec<String> = (0..12).map(|i| format!("회의 {i:02}번")).collect();
    let items: Vec<String> = texts
        .iter()
        .enumerate()
        .map(|(i, text)| item(&format!("m{i:02}"), text))
        .collect();
    world.write("a.jsonl", &items);
    world.msgarc(&["run"]).ok();

    let printed = world.msgarc(&["search", "회의"]).ok().stdout;
    let shown: Vec<&str> = printed
        .lines()
        .map(|line| line.rsplit(" | ").next().unwrap())
        .collect();
    assert_eq!(shown, texts, "{printed}");

    let one = world
        .msgarc(&["search", "회의", "--limit", "1"])
        .ok()
        .stdout;
    let lines: Vec<&str> = one.lines().collect();
    assert_eq!(
        lines.len(),
        4,
        "one hit, its anchor and the two matches after it, and the count: {one}"
    );
    assert_eq!(lines[3], "(matches: 12)", "the lines show 3 of them");
}

#[test]
fn search_names_a_hit_too_large_for_one_answer_and_how_to_read_it() {
    let world = World::new();
    // 200 reactors with names of 300 characters: the window of `big` is larger than an answer.
    let crowded = |id: &str| {
        let mut crowded: serde_json::Value = serde_json::from_str(&item(id, "응")).unwrap();
        crowded["reactions"] = (0..200)
            .map(|i| {
                serde_json::json!({
                    "key": format!("k{}", i % 10),
                    "sender": {"id": format!("{id}{i}"), "name": format!("{i}{}", "가".repeat(300))},
                })
            })
            .collect();
        crowded.to_string()
    };
    let mut small: serde_json::Value =
        serde_json::from_str(&item("small", "회의 자료는 내일 보냅니다")).unwrap();
    small["container"] = serde_json::json!({"id": "r2", "name": "회사방"});
    world.write(
        "a.jsonl",
        &[
            crowded("before"),
            item("big", "회의"),
            crowded("after"),
            small.to_string(),
        ],
    );
    world.msgarc(&["run"]).ok();

    let printed = world.msgarc(&["search", "회의"]).ok().stdout;
    let lines: Vec<&str> = printed.lines().collect();
    assert!(lines[0].ends_with("회의 자료는 내일 보냅니다"), "{printed}");
    assert_eq!(
        lines[1..],
        [
            "(the hit at item 2 is too large for one answer: read it with msgarc context 2)",
            "(more hits than fit in one answer)",
            "(matches: 2)",
        ],
        "{printed}"
    );
}

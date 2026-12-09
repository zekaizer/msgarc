//! Reactions and edit times end to end (R52, ADR 0019): a real plugin process states them, and the
//! lines of `msgarc search` and `msgarc context` show them.

mod common;

use common::*;

#[test]
fn r52_the_lines_of_search_and_context_show_the_edit_and_the_reactions_by_key() {
    let world = World::new();
    world.configure("", "");
    let mut question: serde_json::Value =
        serde_json::from_str(&item("1", "내일 회의 10시 괜찮을까요")).unwrap();
    question["edited_ts"] = serde_json::json!("2026-11-27T19:40:00+09:00");
    question["reactions"] = serde_json::json!([
        {"key": "ok", "sender": {"id": "u7", "name": "김서연"}},
        {"key": "ok", "sender": {"id": "u9"}},
        {"key": "ok", "sender": {"id": "u3", "name": "정민준"}},
        {"key": "like", "sender": {"name": "이도윤"}, "ts": "2026-11-27T19:36:00+09:00"},
        {"key": "eyes", "sender": {"id": "u9"}},
    ]);
    world.write(
        "a.jsonl",
        &[question.to_string(), item("2", "회의 자료 올렸어요")],
    );
    world.msgarc(&["run", "--wait"]).ok();

    let shown = " (edited) {like 1: 이도윤; ok 3: 김서연, 정민준; eyes 1}";
    let search = world.msgarc(&["search", "회의"]).ok().stdout;
    let context = world.msgarc(&["context", "1", "--after", "1"]).ok().stdout;
    for lines in [&search, &context] {
        let question = lines
            .lines()
            .find(|line| line.contains("괜찮을까요"))
            .unwrap();
        assert!(question.ends_with(shown), "{lines}");
        let other = lines
            .lines()
            .find(|line| line.contains("올렸어요"))
            .unwrap();
        assert!(other.ends_with("회의 자료 올렸어요"), "{lines}");
    }
}

#[test]
fn r52_a_line_says_how_many_keys_it_leaves_out() {
    let world = World::new();
    world.configure("", "");
    let mut question: serde_json::Value = serde_json::from_str(&item("1", "회의 끝")).unwrap();
    question["reactions"] = (0..22)
        .map(|n| serde_json::json!({"key": format!("k{n:02}"), "sender": {"id": "u7"}}))
        .collect();
    world.write("a.jsonl", &[question.to_string()]);
    world.msgarc(&["run", "--wait"]).ok();

    let line = world.msgarc(&["context", "1"]).ok().stdout;
    assert!(
        line.trim_end().ends_with("k18 1; k19 1; 2 more keys}"),
        "{line}"
    );
}

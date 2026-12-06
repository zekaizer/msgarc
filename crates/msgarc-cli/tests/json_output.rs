//! `--json` of `msgarc search`, `msgarc context` and `msgarc status`: the answer as one JSON value.

mod common;

use common::*;
use serde_json::{Value, json};

/// Standard output as the one JSON value it holds.
#[track_caller]
fn value(run: &Run) -> Value {
    serde_json::from_str(&run.stdout).unwrap_or_else(|e| {
        panic!(
            "standard output is not one JSON value ({e}): {}",
            run.stdout
        )
    })
}

fn archive() -> World {
    let world = World::new();
    world.write(
        "a.jsonl",
        &[
            timed("m1", "19:35", "주간 회의 자료 공유합니다"),
            timed("m2", "19:36", "확인했습니다"),
        ],
    );
    world.msgarc(&["run"]).ok();
    world
}

#[test]
fn search_prints_the_answer_of_the_search_tool_as_json() {
    let world = archive();

    let found = value(&world.msgarc(&["search", "회의", "--json"]).ok());
    assert_eq!(found["semantic"], "disabled", "{found}");
    assert_eq!(found["matches"], json!({"total": 1}), "{found}");
    let hit = found["hits"][0]["lines"]
        .as_array()
        .and_then(|lines| lines.iter().find(|line| line["hit"] == true))
        .unwrap_or_else(|| panic!("no line is marked as the hit: {found}"));
    assert_eq!(hit["source_item_id"], "m1", "{found}");
    assert_eq!(hit["text"], "주간 회의 자료 공유합니다", "{found}");

    let listed = value(
        &world
            .msgarc(&[
                "search",
                "--order",
                "oldest",
                "--limit",
                "1",
                "--from",
                "2026-11-27",
                "--json",
            ])
            .ok(),
    );
    assert_eq!(listed["order"], "oldest", "{listed}");
    assert_eq!(listed["hits"].as_array().map(Vec::len), Some(1), "{listed}");
    assert!(listed["next_cursor"].is_string(), "{listed}");

    let nothing = value(&world.msgarc(&["search", "없는말", "--json"]).ok());
    assert_eq!(nothing["hits"], json!([]), "{nothing}");
    assert_eq!(nothing["words_in_no_text"], json!(["없는말"]), "{nothing}");

    let refused = world.msgarc(&["search", "--json"]);
    assert_eq!(refused.code, Some(2), "{}", refused.stderr);
    assert_eq!(refused.stdout, "");
}

#[test]
fn context_prints_the_answer_of_the_context_tool_as_json() {
    let world = archive();
    let id = world.count("SELECT id FROM items WHERE src_item_id = 'm1'");

    let around = value(&world.msgarc(&["context", &id.to_string(), "--json"]).ok());
    assert_eq!(around["item_id"], id, "{around}");
    let ids: Vec<&str> = around["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items: {around}"))
        .iter()
        .filter_map(|line| line["source_item_id"].as_str())
        .collect();
    assert_eq!(ids, ["m1", "m2"], "{around}");

    let missing = world.msgarc(&["context", "999", "--json"]);
    assert_eq!(missing.code, Some(1), "{}", missing.stderr);
    assert_eq!(missing.stdout, "");
}

#[test]
fn status_prints_the_state_of_the_daemon_as_json() {
    let world = archive();

    let lines = world.msgarc(&["status"]).ok().stdout;
    let status = value(&world.msgarc(&["status", "--json"]).ok());
    assert_eq!(status["pid"], status_pid(&lines), "{status}");
    assert_eq!(status["running"], Value::Null, "{status}");
    let ingest = status["last"]
        .as_array()
        .and_then(|last| last.iter().find(|run| run["stage"] == "ingest"))
        .unwrap_or_else(|| panic!("no ingest run: {status}"));
    assert_eq!(ingest["status"], "ok", "{status}");
    assert_eq!(ingest["items"], 2, "{status}");
    assert_eq!(ingest["warnings"], 0, "{status}");

    world.stop_daemon();
    let stopped = world.msgarc(&["status", "--json"]);
    assert_eq!(stopped.code, Some(3), "{}", stopped.stderr);
    assert_eq!(stopped.stdout, "");
}

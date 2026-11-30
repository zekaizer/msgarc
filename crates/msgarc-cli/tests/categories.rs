//! Categories end to end (ADR 0010): a real plugin process states them, the daemon stores them,
//! replays stored items when the rules change, and search leaves noise out.

mod common;

use common::*;

fn from(sender: &str, id: &str, text: &str) -> String {
    let mut record: serde_json::Value = serde_json::from_str(&item(id, text)).unwrap();
    record["sender"]["name"] = serde_json::json!(sender);
    record.to_string()
}

fn category(world: &World, id: &str) -> Option<String> {
    world
        .db()
        .query_row(
            "SELECT category || '/' || category_name FROM items WHERE src_item_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
}

fn found(world: &World, args: &[&str]) -> Vec<String> {
    let mut command = vec!["search", "회의"];
    command.extend(args);
    let mut ids: Vec<String> = world
        .msgarc(&command)
        .ok()
        .stdout
        .lines()
        .filter_map(|line| line.split(" | ").next()?.trim().parse::<i64>().ok())
        .map(|id| {
            world
                .db()
                .query_row("SELECT src_item_id FROM items WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .unwrap()
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

#[test]
fn r41_r42_r43_a_category_is_stored_replayed_when_the_rules_change_and_narrows_a_search() {
    let world = World::new();
    world.configure("", "");
    let mut spam: serde_json::Value = serde_json::from_str(&item("2", "회의 없이 당첨")).unwrap();
    spam["category"] = serde_json::json!("noise/spam");
    world.write(
        "a.jsonl",
        &[
            item("1", "회의 자료"),
            spam.to_string(),
            from("빌드봇", "3", "회의 서버 배포 완료"),
        ],
    );
    world.msgarc(&["run", "--wait"]).ok();
    assert_eq!(category(&world, "1"), None);
    assert_eq!(category(&world, "2").as_deref(), Some("noise/spam"));
    assert_eq!(category(&world, "3"), None);

    // R43: noise is found only when the request names it.
    assert_eq!(found(&world, &[]), ["1", "3"]);
    assert_eq!(found(&world, &["--category", "noise"]), ["2"]);
    assert_eq!(
        found(&world, &["--category", "none", "--category", "noise/spam"]),
        ["1", "2", "3"]
    );
    let refused = world.msgarc(&["search", "회의", "--category", "junk"]);
    assert!(refused.stdout.is_empty(), "{}", refused.stdout);
    assert!(refused.stderr.contains("junk"), "{}", refused.stderr);

    // R42: rules in the plugin's configuration reach the items already stored. The cursor stands at
    // the end of the file, so nothing is fetched: the host replays what it has.
    world.configure(
        "",
        "categories = [{ category = 'auto/bot', sender = '빌드봇' }, { category = 'noise/ad', text = '당첨' }]",
    );
    let run = world.msgarc(&["run", "--wait"]).ok();
    assert!(
        run.stdout.contains("ingest chat-main: 0 items"),
        "{}",
        run.stdout
    );
    assert_eq!(category(&world, "1"), None);
    assert_eq!(category(&world, "2").as_deref(), Some("noise/ad"));
    assert_eq!(category(&world, "3").as_deref(), Some("auto/bot"));
    assert_eq!(found(&world, &["--category", "auto"]), ["3"]);
    assert_eq!(found(&world, &["--category", "auto/bot"]), ["3"]);
    assert_eq!(found(&world, &["--category", "none"]), ["1"]);
    let shown = world.msgarc(&["search", "배포"]).ok().stdout;
    assert!(
        shown.contains("(auto/bot)"),
        "a line says its category: {shown}"
    );

    // A new item gets the category of the same rules while it is fetched.
    world.append("a.jsonl", &[from("빌드봇", "4", "회의 서버 재시작")]);
    world.msgarc(&["run", "--wait"]).ok();
    assert_eq!(category(&world, "4").as_deref(), Some("auto/bot"));

    // Without the rules the items keep what their own lines say, and the rest loses its category.
    world.configure("", "");
    world.msgarc(&["run", "--wait"]).ok();
    assert_eq!(
        category(&world, "3").as_deref(),
        Some("auto/bot"),
        "this plugin answers annotate only while it has rules"
    );
    world.msgarc(&["run", "--wait", "--reannotate"]).failed();
    assert!(world.last_ingest().1.contains("annotate"));
}

/// A plugin that fetches two items, names its rules, and answers `annotate` with `answer`.
fn annotating(world: &World, name: &str, answer: &str) -> Option<String> {
    let body = format!(
        r#"if request["op"] == "describe":
    print(json.dumps({{"protocol": 2, "name": "script", "kind": "chat", "capabilities": {{"annotate": True}}, "annotator": os.environ.get("RULES")}}))
    sys.exit(0)
if request["op"] == "annotate":
    items = [json.loads(line) for line in sys.stdin]
{answer}
    sys.exit(0)
{}{}print(json.dumps({{"type": "done"}}))
"#,
        python_item("1"),
        python_item("2"),
    );
    python_source(world, name, &body, "env = ['RULES']")
}

#[test]
fn r42_an_annotate_answer_that_breaks_the_contract_fails_the_run_and_changes_no_category() {
    let say = |id: &str, category: &str| {
        format!(
            r#"    print(json.dumps({{"type": "category", "id": items[{id}]["id"], "category": "{category}"}}))"#
        )
    };
    let done = r#"    print(json.dumps({"type": "done"}))"#;
    let cases = [
        (
            "order",
            format!("{}\n{}\n{done}", say("1", "auto/bot"), say("0", "auto/bot")),
            "order",
        ),
        ("few", format!("{}\n{done}", say("0", "auto/bot")), "1 of 2"),
        (
            "many",
            format!(
                "{}\n{}\n{}\n{done}",
                say("0", "auto/bot"),
                say("1", "auto/bot"),
                say("1", "auto/bot")
            ),
            "not asked",
        ),
        (
            "nodone",
            format!("{}\n{}", say("0", "auto/bot"), say("1", "auto/bot")),
            "done",
        ),
        (
            "class",
            format!("{}\n{}\n{done}", say("0", "auto/bot"), say("1", "junk/x")),
            "junk/x",
        ),
        ("garbled", "    print('hello')".to_string(), "line 1"),
        ("exit", "    sys.exit(4)".to_string(), "code 4"),
    ];
    for (name, answer, expected) in cases {
        let world = World::new();
        let Some(source) = annotating(&world, name, &answer) else {
            eprintln!("skipped: no Python interpreter in PATH");
            return;
        };
        world.configure_raw(&source);
        // The first run of a source asks nothing.
        world.daemon_env("RULES", "one");
        world.msgarc(&["run", "--wait"]).ok();
        world.stop_daemon();
        world.daemon_env("RULES", "two");
        world.msgarc(&["run", "--wait"]).failed();
        let (status, error) = world.last_ingest();
        assert_eq!(status, "failed", "{name}");
        assert!(error.contains(expected), "{name}: {error}");
        assert_eq!(
            world.count("SELECT count(*) FROM items WHERE category IS NOT NULL"),
            0,
            "{name}"
        );
        assert_eq!(
            world.count("SELECT count(*) FROM sources WHERE annotator = 'one'"),
            1,
            "{name}: the next run asks again"
        );
    }
}

#[test]
fn r42_a_plugin_states_the_categories_of_the_stored_items_again_with_reannotate() {
    let world = World::new();
    let answer = r#"    for item in items:
        print(json.dumps({"type": "category", "id": item["id"], "category": "auto/bot" if item["text"].endswith("2") else None}))
    print(json.dumps({"type": "done"}))"#;
    let Some(source) = annotating(&world, "rules", answer) else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    world.daemon_env("RULES", "one");
    world.msgarc(&["run", "--wait"]).ok();
    assert_eq!(
        world.count("SELECT count(*) FROM items WHERE category IS NOT NULL"),
        0,
        "the same rules: nothing is asked"
    );
    world.msgarc(&["run", "--wait", "--reannotate"]).ok();
    assert_eq!(
        world.count("SELECT count(*) FROM items WHERE category = 'auto' AND category_name = 'bot' AND text LIKE '%2'"),
        1
    );
    assert_eq!(
        world.count("SELECT count(*) FROM items WHERE category IS NOT NULL"),
        1
    );
}

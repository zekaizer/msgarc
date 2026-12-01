mod common;

use common::*;

#[test]
fn r22_a_source_whose_plugin_cannot_be_prepared_fails_alone_and_the_job_goes_on() {
    let world = World::new();
    world.configure_raw(&format!(
        "{}{}",
        world.source("first", "", ""),
        world.source("second", "", "")
    ));
    world.write("a.jsonl", &[item("1", "하나")]);
    world.msgarc(&["run"]).ok();

    // A file in the place of its state folder: the folder cannot be made, and the plugin cannot start.
    let state = world.data().join("plugin-state").join("first");
    std::fs::remove_dir_all(&state).unwrap();
    std::fs::write(&state, "").unwrap();
    world.append("a.jsonl", &[item("2", "둘")]);

    let run = world.msgarc(&["run"]).failed();
    assert!(
        run.stdout.contains("ingest first: failed"),
        "{}{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stdout.contains("ingest second: 1 items"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("index: "), "{}", run.stdout);
    let found = world.msgarc(&["search", "둘"]).ok().stdout;
    assert_eq!(found.lines().count(), 1, "indexed: {found}");

    let failed: String = world
        .db()
        .query_row(
            "SELECT j.error FROM job_runs j JOIN sources s ON s.id = j.source_id
             WHERE s.name = 'first' AND j.stage = 'ingest' AND j.status = 'failed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(failed.contains("first"), "{failed}");
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        status.contains("last: ingest first failed (cli) at "),
        "{status}"
    );
    assert!(
        status.contains("last: ingest second ok (cli) at "),
        "{status}"
    );
}

/// Puts a file in the place of the state folder of `source`: the folder cannot be made, and the
/// plugin cannot start.
fn break_state_folder(world: &World, source: &str) {
    let state = world.data().join("plugin-state").join(source);
    std::fs::remove_dir_all(&state).unwrap();
    std::fs::write(&state, "").unwrap();
}

#[test]
fn r22_a_job_whose_every_source_cannot_be_prepared_fails_and_still_indexes() {
    let world = World::new();
    world.configure_raw(&format!(
        "{}{}",
        world.source("first", "", ""),
        world.source("second", "", "")
    ));
    world.write("a.jsonl", &[item("1", "하나")]);
    world.msgarc(&["run"]).ok();
    break_state_folder(&world, "first");
    break_state_folder(&world, "second");
    world.append("a.jsonl", &[item("2", "둘")]);

    let one = world.msgarc(&["run", "--source", "first"]).failed();
    assert!(
        one.stdout.contains("ingest first: failed") && !one.stdout.contains("ingest second"),
        "{}{}",
        one.stdout,
        one.stderr
    );
    assert!(one.stdout.contains("index: "), "{}", one.stdout);

    let all = world.msgarc(&["run"]).failed();
    for source in ["first", "second"] {
        assert!(
            all.stdout.contains(&format!("ingest {source}: failed")),
            "{}{}",
            all.stdout,
            all.stderr
        );
    }
    assert!(all.stdout.contains("index: "), "{}", all.stdout);
    let status = world.msgarc(&["status"]).ok().stdout;
    for source in ["first", "second"] {
        assert!(
            status.contains(&format!("last: ingest {source} failed (cli) at ")),
            "{status}"
        );
    }
}

#[test]
fn r22_originals_waiting_for_a_source_whose_plugin_cannot_be_prepared_do_not_stop_the_job() {
    let world = World::new();
    world.configure_raw(&format!(
        "{}{}",
        world.source("first", "", ""),
        world.source("second", "", "")
    ));
    let original = b"banner";
    let hash = blake3::hash(original).to_hex().to_string();
    let mut advert: serde_json::Value = serde_json::from_str(&item("1", "특가 할인")).unwrap();
    advert["attachments"] = serde_json::json!([{"name": "banner.jpg", "mime": "image/jpeg",
        "size": original.len(), "stored": "owned", "ref": hash, "hash": hash}]);
    world.write("a.jsonl", &[advert.to_string()]);
    world.msgarc(&["run"]).ok();
    // The plugin deletes no originals, so the removal leaves them on the list for the next ingest.
    world
        .msgarc(&["prune", "items", "--sender", "홍길동", "--reason", "ads"])
        .failed();
    let waiting = "SELECT count(*) FROM discards";
    assert_eq!(world.count(waiting), 2, "one per source");

    break_state_folder(&world, "first");
    world.append("a.jsonl", &[item("2", "둘")]);
    let run = world.msgarc(&["run"]).failed();
    assert!(
        run.stdout.contains("ingest first: failed")
            && run.stdout.contains("ingest second: 1 items")
            && run.stdout.contains("index: "),
        "{}{}",
        run.stdout,
        run.stderr
    );
    assert_eq!(world.count(waiting), 2, "they wait for the next ingest");
}

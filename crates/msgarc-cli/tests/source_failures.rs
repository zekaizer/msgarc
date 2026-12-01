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

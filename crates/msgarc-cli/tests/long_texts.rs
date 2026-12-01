//! Reading a text longer than a line holds (R44) through `msgarc context --offset`.

mod common;

use common::*;

#[test]
fn r44_context_reads_a_long_text_on_from_an_offset() {
    let world = World::new();
    let text = format!("{}뒷부분 시작{}", "앞".repeat(4000), "끝".repeat(100));
    world.write("a.jsonl", &[item("long", &text)]);
    world.msgarc(&["run"]).ok();
    let id = world
        .count("SELECT id FROM items WHERE src_item_id = 'long'")
        .to_string();

    let start = world.msgarc(&["context", &id]).ok().stdout;
    assert!(!start.contains("뒷부분"), "{start}");
    let on = world
        .msgarc(&["context", &id, "--offset", "4000"])
        .ok()
        .stdout;
    assert!(on.contains("| 뒷부분 시작끝"), "{on}");
    assert!(!on.contains("앞"), "{on}");

    let past = world.msgarc(&["context", &id, "--offset", "4106"]);
    assert_eq!(past.code, Some(2), "{}", past.stderr);
    assert!(past.stderr.contains("4106 characters"), "{}", past.stderr);
}

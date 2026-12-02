//! `msgarc search` when matches next to each other share a hit: each item that matched is printed
//! once, the anchor of each hit before the other matches of that hit.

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

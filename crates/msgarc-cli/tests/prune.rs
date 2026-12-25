//! ADR 0009: removing items and the originals of attachments through the CLI. `msgarc-plugin-jsonl`
//! owns the originals in the folder `blobs`, as a mail plugin owns those in its state folder.

mod common;

use common::*;
use serde_json::{Value, json};

const BANNER: &[u8] = b"banner banner banner";
const COUPON: &[u8] = b"coupon";
const PLAN: &[u8] = b"the plan of the quarter";

fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn owned(name: &str, mime: &str, bytes: &[u8]) -> Value {
    json!({"name": name, "mime": mime, "size": bytes.len(), "stored": "owned", "ref": hash(bytes), "hash": hash(bytes)})
}

fn mail(id: &str, sender: &str, at: &str, text: &str, attachments: Value) -> String {
    json!({
        "type": "item", "id": id, "container": {"id": format!("t-{id}"), "name": format!("제목 {id}")},
        "sender": {"name": sender}, "ts": format!("2026-11-{at}:00+09:00"), "title": format!("제목 {id}"),
        "text": text, "folder": if sender == "Shop News" { "Promotions" } else { "INBOX" },
        "attachments": attachments
    })
    .to_string()
}

struct Archive {
    world: World,
    blobs: std::path::PathBuf,
}

impl Archive {
    /// Items 1 and 2 (Shop News): the banner, and with the first a coupon. Item 3 (Kim): the plan,
    /// and a price list in a file of the user's.
    fn new() -> Archive {
        Archive::with_plugin_keys(true)
    }

    fn with_plugin_keys(discards: bool) -> Archive {
        let world = World::new();
        let blobs = world.dir.path().join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::create_dir_all(world.input().join("files")).unwrap();
        std::fs::write(world.input().join("files/price.xlsx"), b"prices").unwrap();
        let archive = Archive { world, blobs };
        archive.keep(&[BANNER, COUPON, PLAN]);
        let keys = if discards {
            format!("blobs = {}", literal(&archive.blobs))
        } else {
            String::new()
        };
        archive.world.configure("", &keys);
        archive.world.write(
            "a.jsonl",
            &[
                mail("s1", "Shop News", "20T09:00", "특가 할인 쿠폰을 드립니다", json!([owned("banner.jpg", "image/jpeg", BANNER), owned("coupon.pdf", "application/pdf", COUPON)])),
                mail("s2", "Shop News", "21T09:00", "주말 특가 안내", json!([owned("banner.jpg", "image/jpeg", BANNER)])),
                mail("k1", "Kim Minsu", "22T09:00", "분기 계획서 보냅니다", json!([
                    owned("plan.pdf", "application/pdf", PLAN),
                    {"name": "price.xlsx", "size": 6, "stored": "referenced", "ref": "files/price.xlsx"}
                ])),
            ],
        );
        archive.world.msgarc(&["run"]).ok();
        archive
    }

    /// Puts these originals into the plugin's folder, as its `fetch` would.
    fn keep(&self, originals: &[&[u8]]) {
        for bytes in originals {
            std::fs::write(self.blobs.join(hash(bytes)), bytes).unwrap();
        }
    }

    fn kept(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.blobs)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn hashes(originals: &[&[u8]]) -> Vec<String> {
        let mut hashes: Vec<String> = originals.iter().map(|bytes| hash(bytes)).collect();
        hashes.sort();
        hashes
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = args.to_vec();
        all.push("--json");
        serde_json::from_str(&self.world.msgarc(&all).ok().stdout).unwrap()
    }

    /// The items `msgarc search` prints for `query`: its lines that are not a note in parentheses.
    fn found(&self, query: &str) -> usize {
        self.world
            .msgarc(&["search", query])
            .ok()
            .stdout
            .lines()
            .filter(|line| !line.starts_with('('))
            .count()
    }

    fn audit(&self) -> String {
        std::fs::read_to_string(self.world.data().join("logs/audit.log")).unwrap()
    }
}

#[test]
fn usage_shows_who_takes_the_space() {
    let archive = Archive::new();
    let usage = archive.json(&["usage", "--by", "sender"]);
    assert_eq!(
        usage["rows"],
        json!([
            {"key": "Shop News", "items": 2, "attachments": 3, "kept": 3, "bytes": 2 * BANNER.len() + COUPON.len()},
            {"key": "Kim Minsu", "items": 1, "attachments": 2, "kept": 1, "bytes": PLAN.len()}
        ])
    );
    assert_eq!(usage["total"]["attachments"], 5);
    let lines = archive
        .world
        .msgarc(&["usage", "--by", "mime", "--folder", "promo"])
        .ok()
        .stdout;
    assert_eq!(lines.lines().count(), 3, "{lines}");
    assert!(
        lines.starts_with(&format!("image/jpeg | 2 | 2 | 2 | {}", 2 * BANNER.len()))
            && lines
                .lines()
                .last()
                .unwrap()
                .starts_with("total | 2 | 3 | 3 | "),
        "{lines}"
    );
    assert_eq!(
        archive.json(&["usage"])["rows"][0]["key"],
        "chat-main",
        "by source unless told otherwise"
    );
}

#[test]
fn pruning_attachments_frees_their_originals_and_keeps_the_items() {
    let archive = Archive::new();
    let dry = archive.json(&[
        "prune",
        "attachments",
        "--sender",
        "shop",
        "--reason",
        "advertising",
        "--dry-run",
    ]);
    assert_eq!(
        dry,
        json!({"dry_run": true, "items": 0, "attachments": 3, "originals": 2, "bytes": BANNER.len() + COUPON.len(),
               "shared": 0, "referenced": 0, "pending": 0})
    );
    assert_eq!(
        archive.kept(),
        Archive::hashes(&[BANNER, COUPON, PLAN]),
        "a dry run deletes nothing"
    );

    let done = archive
        .world
        .msgarc(&[
            "prune",
            "attachments",
            "--sender",
            "shop",
            "--reason",
            "advertising",
        ])
        .ok();
    assert!(
        done.stdout.contains("removed: 0 items, 3 attachments")
            && done
                .stdout
                .contains(&format!("freed: {} bytes", BANNER.len() + COUPON.len())),
        "{}",
        done.stdout
    );
    assert_eq!(archive.kept(), Archive::hashes(&[PLAN]));
    assert_eq!(archive.found("특가"), 2, "the mails are still there");
    let rows = archive.json(&["attachment", "list", "1"]);
    assert_eq!(rows["attachments"][0]["name"], "banner.jpg");
    assert!(rows["attachments"][0].get("stored").is_none(), "{rows}");
    let gone = archive
        .world
        .msgarc(&[
            "attachment",
            "get",
            "1",
            "0",
            "--out",
            archive.world.dir.path().to_str().unwrap(),
        ])
        .failed();
    assert!(gone.stderr.contains("is not kept"), "{}", gone.stderr);

    // An original in a file of the user's is recorded as removed and stays where it is.
    let own = archive.json(&[
        "prune",
        "attachments",
        "--item",
        "3",
        "--name",
        "price",
        "--reason",
        "outdated",
    ]);
    assert_eq!(
        (
            own["attachments"].as_i64(),
            own["referenced"].as_i64(),
            own["freed"].as_i64()
        ),
        (Some(1), Some(1), Some(0))
    );
    assert!(archive.world.input().join("files/price.xlsx").exists());

    let audit = archive.audit();
    for line in [
        "tool=prune_dry_run items=0 attachments=3 originals=2 freed=null reason=\"advertising\"",
        &format!(
            "tool=prune_attachments items=0 attachments=3 originals=2 freed={} reason=\"advertising\"",
            BANNER.len() + COUPON.len()
        ),
    ] {
        assert!(audit.contains(line), "{line}\n{audit}");
    }
}

#[test]
fn pruned_items_are_gone_from_search_and_stay_gone_when_the_source_sends_them_again() {
    let archive = Archive::new();
    let report = archive.json(&[
        "prune",
        "items",
        "--sender",
        "shop",
        "--to",
        "2026-11-21",
        "--reason",
        "advertising",
    ]);
    assert_eq!(
        report,
        json!({"dry_run": false, "items": 2, "attachments": 3, "originals": 2, "bytes": BANNER.len() + COUPON.len(),
               "shared": 0, "referenced": 0, "freed": BANNER.len() + COUPON.len(), "pending": 0})
    );
    assert_eq!(archive.kept(), Archive::hashes(&[PLAN]));
    archive.world.msgarc(&["run", "index"]).ok();
    assert_eq!(archive.found("특가"), 0);
    assert_eq!(archive.found("계획서"), 1);
    assert_eq!(
        archive.world.count("SELECT count(*) FROM items WHERE removed_at IS NOT NULL AND text = '' AND title IS NULL"),
        2
    );
    assert_eq!(
        archive
            .world
            .count("SELECT count(*) FROM items_fts WHERE items_fts MATCH '\"특가\"'"),
        0
    );

    // A full re-ingest: the plugin has kept the originals again, as a mail plugin would.
    archive.keep(&[BANNER, COUPON]);
    let again = archive.world.msgarc(&["run", "--full"]).ok();
    assert!(
        again.stdout.contains("ingest chat-main: 1 items"),
        "{}",
        again.stdout
    );
    assert_eq!(archive.found("특가"), 0);
    assert_eq!(archive.world.count("SELECT count(*) FROM v_items"), 1);
    assert_eq!(
        archive.kept(),
        Archive::hashes(&[PLAN]),
        "what was kept again is discarded again"
    );
    assert!(
        archive
            .audit()
            .contains("tool=prune_items items=2 attachments=3 originals=2")
    );
}

#[test]
fn an_item_deleted_at_its_source_is_pruned_and_stays_removed_through_a_full_reingest() {
    let archive = Archive::new();
    // The source deleted the first mail of Shop News; its text and originals stay in the archive.
    archive.world.append(
        "a.jsonl",
        &[json!({"type": "delete", "id": "s1"}).to_string()],
    );
    archive.world.msgarc(&["run"]).ok();
    let deleted = "SELECT count(*) FROM items WHERE src_item_id = 's1' AND deleted_at IS NOT NULL AND removed_at IS NULL AND text <> ''";
    assert_eq!(archive.world.count(deleted), 1);
    assert_eq!(archive.found("쿠폰"), 0, "a deleted item is not found");
    assert_eq!(archive.kept().len(), 3);

    let report = archive.json(&[
        "prune",
        "items",
        "--sender",
        "shop",
        "--reason",
        "advertising",
    ]);
    assert_eq!(
        report,
        json!({"dry_run": false, "items": 2, "attachments": 3, "originals": 2, "bytes": BANNER.len() + COUPON.len(),
               "shared": 0, "referenced": 0, "freed": BANNER.len() + COUPON.len(), "pending": 0}),
        "the deleted item is selected like the other"
    );
    assert_eq!(archive.kept(), Archive::hashes(&[PLAN]));

    // A full re-ingest sends both mails and the delete again, and the plugin has kept the originals
    // again: the mails stay removed, and only the mail of Kim stays in the archive.
    archive.keep(&[BANNER, COUPON]);
    archive.world.msgarc(&["run", "--full"]).ok();
    let removed = "SELECT count(*) FROM items WHERE src_item_id IN ('s1', 's2') AND removed_at IS NOT NULL AND deleted_at IS NOT NULL AND text = '' AND title IS NULL AND sender_name IS NULL";
    assert_eq!(archive.world.count(removed), 2);
    assert_eq!(archive.world.count("SELECT count(*) FROM items"), 3);
    assert_eq!(archive.world.count("SELECT count(*) FROM v_items"), 1);
    assert_eq!(archive.found("특가"), 0);
    assert_eq!(archive.found("쿠폰"), 0);
    assert_eq!(archive.found("계획서"), 1);
    assert_eq!(
        archive.kept(),
        Archive::hashes(&[PLAN]),
        "what was kept again is discarded again"
    );
    assert!(
        archive
            .audit()
            .contains("tool=prune_items items=2 attachments=3 originals=2"),
        "{}",
        archive.audit()
    );
}

#[test]
fn a_removal_needs_a_condition_and_a_reason() {
    let archive = Archive::new();
    let refused = |args: &[&str]| {
        let run = archive.world.msgarc(args);
        assert_eq!(run.code, Some(2), "{args:?}: {}", run.stderr);
        run.stderr
    };
    assert!(
        refused(&["prune", "items", "--reason", "all of it"]).contains("at least one condition")
    );
    assert!(
        refused(&["prune", "attachments", "--reason", "all of it"])
            .contains("at least one condition")
    );
    refused(&["prune", "items", "--sender", "shop"]);
    assert!(refused(&["prune", "items", "--sender", "shop", "--reason", " "]).contains("reason"));
    assert_eq!(archive.kept().len(), 3);
    assert_eq!(archive.world.count("SELECT count(*) FROM v_items"), 3);
}

#[test]
fn originals_wait_when_their_plugin_deletes_none_and_go_once_it_does() {
    let archive = Archive::with_plugin_keys(false);
    let run = archive
        .world
        .msgarc(&[
            "prune",
            "items",
            "--sender",
            "shop",
            "--reason",
            "advertising",
        ])
        .failed();
    assert!(
        run.stdout.contains("removed: 2 items, 3 attachments")
            && run.stdout.contains("pending: 2 originals")
            && run.stdout.contains("deletes no originals"),
        "{}",
        run.stdout
    );
    assert_eq!(archive.kept().len(), 3);
    assert_eq!(archive.world.count("SELECT count(*) FROM discards"), 2);

    // The plugin learns to delete: the next ingest of the source clears the list.
    archive
        .world
        .configure("", &format!("blobs = {}", literal(&archive.blobs)));
    archive.world.msgarc(&["run", "ingest"]).ok();
    assert_eq!(archive.kept(), Archive::hashes(&[PLAN]));
    assert_eq!(archive.world.count("SELECT count(*) FROM discards"), 0);
}

#[test]
fn compact_returns_the_space_of_removed_rows() {
    let archive = Archive::new();
    let long = "긴 본문 ".repeat(20_000);
    archive.world.write(
        "b.jsonl",
        &[mail("big", "Shop News", "23T09:00", &long, json!([]))],
    );
    archive.world.msgarc(&["run"]).ok();
    archive
        .world
        .msgarc(&["prune", "items", "--item", "4", "--reason", "too long"])
        .ok();
    archive.world.msgarc(&["run", "index"]).ok();
    let out = archive.world.msgarc(&["compact"]).ok().stdout;
    let sizes: Vec<u64> = out
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect();
    assert!(
        out.starts_with("compacted: ") && sizes.len() == 2 && sizes[1] < sizes[0],
        "{out}"
    );
    assert_eq!(archive.found("계획서"), 1, "the archive still answers");
}

#[test]
fn the_words_of_a_removed_item_leave_the_index_with_the_removal() {
    let archive = Archive::new();
    archive
        .world
        .msgarc(&[
            "prune",
            "items",
            "--sender",
            "shop",
            "--reason",
            "advertising",
        ])
        .ok();
    // No index stage was asked for.
    assert_eq!(
        archive
            .world
            .count("SELECT count(*) FROM items_fts WHERE items_fts MATCH '\"특가\"'"),
        0
    );
    assert_eq!(
        archive
            .world
            .count("SELECT count(*) FROM items WHERE fts_version IS NULL"),
        0
    );
    assert_eq!(archive.found("계획서"), 1);
}

#[test]
fn a_request_too_large_for_the_daemon_is_refused_with_a_reason() {
    let archive = Archive::new();
    // Eleven conditions of 100,000 characters: more than the megabyte the daemon reads, and
    // within what Linux passes on a command line.
    let name = "x".repeat(100_000);
    let mut args = vec!["prune", "items", "--reason", "many"];
    for _ in 0..11 {
        args.extend(["--source", name.as_str()]);
    }
    // Windows does not start a process with a command line this long; there is nothing to refuse.
    let Ok(output) = archive.world.command(&args).output() else {
        return;
    };
    let run = Run::from(output);
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert!(run.stderr.contains("too large"), "{}", run.stderr);
    assert_eq!(archive.world.count("SELECT count(*) FROM v_items"), 3);
    archive.world.msgarc(&["status"]).ok();
}

#[test]
fn originals_are_freed_without_a_secret_that_is_not_set() {
    let world = World::new();
    let blobs = world.dir.path().join("blobs");
    std::fs::create_dir(&blobs).unwrap();
    for bytes in [BANNER, COUPON] {
        std::fs::write(blobs.join(hash(bytes)), bytes).unwrap();
    }
    let body = format!(
        r#"blobs = r{blobs}
with open(os.path.join(request["state_dir"], "secrets-" + request["op"]), "w") as seen:
    seen.write(json.dumps(request.get("secrets", "no secrets key")))
if request["op"] == "describe":
    print(json.dumps({{"protocol": 2, "name": "script", "kind": "email",
                      "capabilities": {{"attachments": True, "discard": True}}}}))
elif request["op"] == "fetch":
    for number, (digest, size) in enumerate([("{banner}", {banner_size}), ("{coupon}", {coupon_size})]):
        print(json.dumps({{"type": "item", "id": f"m{{number}}", "container": {{"id": "c"}},
                          "sender": {{"name": "n"}}, "ts": "2026-11-27T19:35:00+09:00", "text": "t",
                          "attachments": [{{"name": "a.bin", "size": size, "stored": "owned",
                                           "ref": digest, "hash": digest}}]}}))
    print(json.dumps({{"type": "done"}}))
elif request["op"] == "discard":
    freed = 0
    for digest in request["hashes"]:
        path = os.path.join(blobs, digest)
        if os.path.exists(path):
            freed += os.path.getsize(path)
            os.remove(path)
    print(json.dumps({{"bytes": freed}}))
"#,
        blobs = literal(&blobs),
        banner = hash(BANNER),
        banner_size = BANNER.len(),
        coupon = hash(COUPON),
        coupon_size = COUPON.len(),
    );
    let (Some(without), Some(with)) = (
        python_source(&world, "scripted", &body, ""),
        python_source(
            &world,
            "scripted",
            &body,
            "secrets = ['MSGARC_TEST_RETIRED_PASSWORD']",
        ),
    ) else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&without);
    world.msgarc(&["run", "ingest"]).ok();
    world.configure_raw(&with);
    let prune = |item: &str, bytes: usize| {
        world.ensure_daemon();
        let done = world
            .msgarc(&[
                "prune",
                "attachments",
                "--item",
                item,
                "--reason",
                "retired",
            ])
            .ok();
        assert!(
            done.stdout.contains("removed: 0 items, 1 attachments")
                && done.stdout.contains(&format!("freed: {bytes} bytes")),
            "{}",
            done.stdout
        );
        std::fs::read_to_string(world.data().join("plugin-state/scripted/secrets-discard")).unwrap()
    };

    assert_eq!(prune("1", BANNER.len()), r#""no secrets key""#);
    assert!(!blobs.join(hash(BANNER)).exists());
    world.daemon_env("MSGARC_TEST_RETIRED_PASSWORD", "s3cret-2b7c41");
    assert_eq!(
        prune("2", COUPON.len()),
        r#"{"MSGARC_TEST_RETIRED_PASSWORD": "s3cret-2b7c41"}"#
    );
    assert!(!blobs.join(hash(COUPON)).exists());
}

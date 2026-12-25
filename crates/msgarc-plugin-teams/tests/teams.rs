//! The Teams plugin as the host sees it, run as a process on the committed synthetic cache, which
//! Edge wrote from `tests/golden/dataset.js`. Every expected value below is a value of that file.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use serde_json::{Value, json};

// `A` and `B` of the dataset, as `<tenant>:<user>`.
const FIRST: &str = "11111111-1111-4111-8111-111111111111:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const SECOND: &str = "22222222-2222-4222-8222-222222222222:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

// The people of the dataset, as (MRI, `NAMES`).
const ANN: (&str, &str) = (
    "8:orgid:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    "Ann Example",
);
const ANN_B: (&str, &str) = (
    "8:orgid:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
    "Ann Example",
);
const DANA: (&str, &str) = (
    "8:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd",
    "Dana Example",
);
const HANEUL: (&str, &str) = ("8:orgid:cccccccc-cccc-4ccc-8ccc-cccccccccccc", "김하늘");

// `conversations` of the dataset, as (id, the title it shows).
const ONE_ON_ONE: (&str, Option<&str>) = (
    "19:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa_dddddddd-dddd-4ddd-8ddd-dddddddddddd@thread.v2",
    Some("Dana Example"),
);
const CHANNEL: (&str, Option<&str>) = ("19:channel_synthetic0001@thread.v2", Some("General"));
const MEETING: (&str, Option<&str>) = ("19:meeting_synthetic0001@thread.v2", Some("주간 동기화"));
const NOTES: (&str, Option<&str>) = ("48:notes", None);

fn fetch(path: &Path, account: &str) -> Run {
    teams("fetch", &json!({"path": path, "account": account}))
}

/// The first account of the committed cache, fetched.
fn first() -> Run {
    let run = fetch(&golden(), FIRST);
    assert!(run.success, "{}", run.stderr);
    run
}

fn id(conversation: (&str, Option<&str>), message: &str) -> String {
    format!("{}/{message}", conversation.0)
}

/// The item of a message without `ts`: what every message has, to which a test adds the rest.
fn item(
    conversation: (&str, Option<&str>),
    message: &str,
    sender: (&str, &str),
    kind: &str,
    text: &str,
) -> Value {
    let mut container = json!({"id": conversation.0});
    if let Some(name) = conversation.1 {
        container["name"] = json!(name);
    }
    json!({
        "type": "item", "id": id(conversation, message), "container": container,
        "sender": {"id": sender.0, "name": sender.1}, "text": text,
        "extra": {"message_type": kind}, "reactions": [],
    })
}

/// `run` wrote the item `expected`, whole, at the instant `ts`.
#[track_caller]
fn assert_item(run: &Run, ts: &str, expected: Value) {
    let mut written = run.item(expected["id"].as_str().unwrap()).clone();
    let at = written.as_object_mut().unwrap().remove("ts").unwrap();
    let at: jiff::Timestamp = at.as_str().unwrap().parse().unwrap();
    assert_eq!(at, ts.parse::<jiff::Timestamp>().unwrap());
    assert_eq!(written, expected);
}

#[test]
fn describe_names_a_chat_source_that_deletes_and_annotates() {
    let run = teams(
        "describe",
        &json!({"path": golden(), "restrictions": ["corp"]}),
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.records,
        [
            json!({"protocol": 2, "name": "teams", "kind": "chat", "restrictions": ["corp"], "capabilities": {"incremental": true, "deletes": true, "attachments": false, "discard": false, "annotate": true, "read": false}, "annotator": "teams-1"})
        ]
    );
}

#[test]
fn an_unknown_config_key_fails() {
    let run = teams("describe", &json!({"path": golden(), "acount": FIRST}));
    assert!(!run.success);
    assert!(run.records.is_empty());
    assert!(run.stderr.contains("acount"), "{}", run.stderr);
}

#[test]
fn an_account_is_fetched_as_its_live_messages_once_each() {
    let run = first();
    // Every message of `A` that was put and neither deleted, purged nor empty, in the order of
    // conversation and message. `plain` and `korean` are in both display-language sets, `post` in
    // both stores.
    let expected: Vec<String> = [
        (ONE_ON_ONE, "1790000000001"),
        (ONE_ON_ONE, "1790000000002"),
        (ONE_ON_ONE, "1790000000003"),
        (ONE_ON_ONE, "1790000000004"),
        (ONE_ON_ONE, "1790000000005"),
        (ONE_ON_ONE, "1790000000006"),
        (ONE_ON_ONE, "1790000000007"),
        (ONE_ON_ONE, "1790000000008"),
        (ONE_ON_ONE, "1790000000009"),
        (CHANNEL, "1790000200001"),
        (CHANNEL, "1790000200002"),
        (CHANNEL, "1790000200003"),
        (CHANNEL, "1790000200004"),
        (MEETING, "1790000100001"),
        (MEETING, "1790000100002"),
        (MEETING, "1790000100003"),
        (MEETING, "1790000100006"),
        (NOTES, "1790000400001"),
    ]
    .into_iter()
    .map(|(conversation, message)| id(conversation, message))
    .collect();
    assert_eq!(run.ids(), expected);

    // `deleted` has a `deletetime`. The chain of `purged` was deleted from its store: the client
    // purged it, which says nothing about the message.
    assert_eq!(
        run.of_type("delete"),
        [&json!({"type": "delete", "id": id(MEETING, "1790000100004")})]
    );
    let purged = id(CHANNEL, "1790000300001");
    assert!(run.records.iter().all(|record| record["id"] != purged));

    // `call` has no text: its content is elements alone.
    let logs = run.of_type("log");
    let [log] = logs[..] else {
        panic!("one log record: {logs:?}");
    };
    assert_eq!(log["level"], "warn");
    assert!(log["msg"].as_str().unwrap().ends_with(": 1"), "{log}");

    assert_eq!(run.records.last().unwrap(), &json!({"type": "done"}));
    // The cursor: no message of the cache has copies of two versions.
    assert_eq!(
        run.records[run.records.len() - 2],
        json!({"type": "cursor", "value": {"v": 1, "newer": {}}})
    );
    assert_eq!(run.records.len(), 18 + 1 + 1 + 1 + 1);
}

#[test]
fn messages_of_a_chat_keep_their_text_and_what_they_answer() {
    let run = first();
    // `plain`
    assert_item(
        &run,
        "2026-09-21T01:13:20.001Z",
        item(ONE_ON_ONE, "1790000000001", DANA, "Text", "Lunch at noon?"),
    );
    // `rich`: an entity, a mention, an emoji and a line break in two paragraphs.
    assert_item(
        &run,
        "2026-09-21T01:14:00.000Z",
        item(
            ONE_ON_ONE,
            "1790000000002",
            ANN,
            "RichText/Html",
            "Sure & thanks, Dana Example!\nSee you 🙂\nat the door",
        ),
    );
    // `quoted`: the quote names `rich` and is no part of the text.
    let mut quoted = item(
        ONE_ON_ONE,
        "1790000000003",
        DANA,
        "RichText/Html",
        "Great, booked a table",
    );
    quoted["reply_to"] = json!(id(ONE_ON_ONE, "1790000000002"));
    assert_item(&run, "2026-09-21T01:20:00.000Z", quoted);
    // `late`, of the last pass: in the log alone.
    assert_item(
        &run,
        "2026-09-26T00:00:00.000Z",
        item(
            ONE_ON_ONE,
            "1790000000006",
            ANN,
            "RichText/Html",
            "Written in the last pass",
        ),
    );
}

#[test]
fn messages_of_a_meeting_keep_their_file_their_time_and_their_last_text() {
    let run = first();
    // `korean`
    let mut korean = item(
        MEETING,
        "1790000100001",
        HANEUL,
        "RichText/Html",
        "회의 자료 공유합니다",
    );
    korean["attachments"] = json!([{"name": "주간보고.pptx"}]);
    assert_item(&run, "2026-09-21T03:00:00.000Z", korean);
    // `numericTime`: 1790000100002 ms.
    assert_item(
        &run,
        "2026-09-21T14:15:00.002Z",
        item(MEETING, "1790000100002", ANN, "RichText/Html", "Got it"),
    );
    // `edited`, which replaced `toEdit`, with its `edittime`.
    let mut edited = item(
        MEETING,
        "1790000100003",
        ANN,
        "RichText/Html",
        "The final version is ready",
    );
    edited["edited_ts"] = json!("2026-09-21T14:28:20Z");
    assert_item(&run, "2026-09-21T03:05:00.000Z", edited);
    // `added`: what Teams wrote about the meeting, not what somebody wrote in it.
    let mut added = item(
        MEETING,
        "1790000100006",
        ANN,
        "ThreadActivity/AddMember",
        "17900001000068:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd",
    );
    added["category"] = json!("noise/system");
    assert_item(&run, "2026-09-21T04:01:00.000Z", added);
}

#[test]
fn a_channel_post_has_its_subject_and_its_replies_point_at_it() {
    let run = first();
    let root = id(CHANNEL, "1790000200001");
    // `post`
    let mut post = item(
        CHANNEL,
        "1790000200001",
        DANA,
        "RichText/Html",
        "Release plan for the autumn",
    );
    post["title"] = json!("Release plan");
    assert_item(&run, "2026-09-22T00:00:00.000Z", post);
    // `reply1`, `reply2`, and `copyOnly`, which only the chain in `replychains-2` holds.
    for (message, sender, ts, text) in [
        (
            "1790000200002",
            ANN,
            "2026-09-22T00:10:00.000Z",
            "Looks good to me",
        ),
        (
            "1790000200003",
            HANEUL,
            "2026-09-22T00:20:00.000Z",
            "일정 확인했습니다",
        ),
        (
            "1790000200004",
            DANA,
            "2026-09-22T00:30:00.000Z",
            "Only in the second store",
        ),
    ] {
        let mut reply = item(CHANNEL, message, sender, "RichText/Html", text);
        reply["reply_to"] = json!(root);
        assert_item(&run, ts, reply);
    }
}

#[test]
fn large_texts_are_whole_however_the_cache_holds_them() {
    let run = first();
    // `medium`, `large` (Snappy-wrapped), `huge` (moved to a blob file), `wideInTable` and
    // `wideInLog` (40,000 characters, more than a log block). A paragraph ends in a space, which
    // the end of the paragraph drops.
    let medium = "A medium paragraph of synthetic text. ".repeat(250);
    let large = "큰 본문을 가진 합성 메시지입니다. ".repeat(9000);
    for (message, sender, ts, text) in [
        (
            "1790000000004",
            ANN,
            "2026-09-24T00:00:00.000Z",
            medium.trim_end(),
        ),
        (
            "1790000000005",
            DANA,
            "2026-09-25T00:00:00.000Z",
            large.trim_end(),
        ),
        (
            "1790000000007",
            DANA,
            "2026-09-27T00:00:00.000Z",
            &noise(70000, 0x2545f491)[..],
        ),
        (
            "1790000000008",
            ANN,
            "2026-09-28T00:00:00.000Z",
            &noise(40000, 0x1234567)[..],
        ),
        (
            "1790000000009",
            DANA,
            "2026-09-29T00:00:00.000Z",
            &noise(40000, 0x7654321)[..],
        ),
    ] {
        let written = run.item(&id(ONE_ON_ONE, message));
        assert!(written["text"] == text, "the text of {message}");
        assert_item(
            &run,
            ts,
            item(ONE_ON_ONE, message, sender, "RichText/Html", text),
        );
    }
}

#[test]
fn the_notes_of_two_accounts_share_an_id_and_not_a_text() {
    // `noteA` and `noteB`
    assert_item(
        &first(),
        "2026-09-23T00:00:00.000Z",
        item(
            NOTES,
            "1790000400001",
            ANN,
            "RichText/Html",
            "Note in the first tenant",
        ),
    );
    let second = fetch(&golden(), SECOND);
    assert!(second.success, "{}", second.stderr);
    assert_eq!(second.ids(), [id(NOTES, "1790000400001")]);
    assert_item(
        &second,
        "2026-09-23T00:00:00.000Z",
        item(
            NOTES,
            "1790000400001",
            ANN_B,
            "RichText/Html",
            "Note in the second tenant",
        ),
    );
}

#[test]
fn a_cache_of_several_accounts_needs_the_key_of_one_of_them() {
    let unnamed = teams("fetch", &json!({"path": golden()}));
    assert!(!unnamed.success);
    assert!(unnamed.records.is_empty(), "{:?}", unnamed.records);
    assert!(
        unnamed.stderr.contains(FIRST) && unnamed.stderr.contains(SECOND),
        "{}",
        unnamed.stderr
    );

    let unknown = fetch(
        &golden(),
        "33333333-3333-4333-8333-333333333333:eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee",
    );
    assert!(!unknown.success);
    assert!(unknown.records.is_empty(), "{:?}", unknown.records);

    let upper = fetch(&golden(), &SECOND.to_uppercase());
    assert!(upper.success, "{}", upper.stderr);
    assert_eq!(upper.ids(), [id(NOTES, "1790000400001")]);
}

#[test]
fn annotate_gives_stored_items_the_category_fetch_gave_them() {
    let fetched = first();
    let items = fetched.of_type("item");
    let run = annotate(&json!({"path": golden()}), &items);
    assert!(run.success, "{}", run.stderr);
    let mut expected: Vec<Value> = items
        .iter()
        .map(|item| {
            let mut annotation = json!({"type": "category", "id": item["id"]});
            if let Some(category) = item.get("category") {
                annotation["category"] = category.clone();
            }
            annotation
        })
        .collect();
    expected.push(json!({"type": "done"}));
    assert_eq!(run.records, expected);
    // `added` is the one system message that is written.
    let system: Vec<&Value> = run
        .records
        .iter()
        .filter(|annotation| annotation["category"] == "noise/system")
        .collect();
    assert_eq!(
        system,
        [
            &json!({"type": "category", "id": id(MEETING, "1790000100006"), "category": "noise/system"})
        ]
    );
}

#[test]
fn stats_count_the_cache_without_showing_any_of_it() {
    let (ok, out, err) = stats(&golden());
    assert!(ok, "{err}");
    // Two tables and one log are the version of the committed cache.
    let bytes: u64 = ["000005.ldb", "000007.ldb", "000006.log"]
        .iter()
        .map(|name| fs::metadata(golden().join(name)).unwrap().len())
        .sum();
    assert_eq!(
        section(&out, None),
        format!(
            "files: 3\nbytes: {bytes}\nreads: 1\nunfinished log records: 0\ndamaged tables: 0\n\
             damaged blocks: 0\ndamaged log records: 0\nmissing files: 0\n\
             undecodable metadata: 0\nundecodable values: 0\ndamaged blob references: 0\n\
             records of another shape: 0\naccounts: 2\n"
        )
    );
    // `A`: three managers in `en-us` and two in `ko-kr`; `conversations(A)`; 17 chains that hold 20
    // messages, of which `deleted` is deleted and `call` empty; `plain` and `korean` once more in
    // `ko-kr` and `post` once more in `replychains-2`; every item from 21 to 29 September.
    assert_eq!(
        section(&out, Some(1)),
        "databases: 5\ndisplay languages: 2\nconversations Chat: 1\nconversations Meeting: 1\n\
         conversations Space: 1\nconversations StreamOfNotes: 1\nreply chains: 17\nmessages: 20\n\
         messages Event/Call: 1\nmessages RichText/Html: 17\nmessages Text: 1\n\
         messages ThreadActivity/AddMember: 1\ncopies merged away: 3\ndeleted: 1\n\
         without a time: 0\nleft out as empty: 1\nleft out for their ids: 0\nsender names from a profile: 0\n\
         edited: 1\nwith reactions: 0\nreactions: 0\nreactions that do not read: 0\n\
         messages without version: 0\nmessages without originalArrivalTime: 0\n\
         messages without properties.deletetime: 19\nmessages without properties.emotions: 20\n\
         first day: 2026-09-21\nlast day: 2026-09-29\nmonth 2026-09: 18\n\
         values left unread with the V8 tag r (Error): 0\n\
         values left unread with the V8 tag ~ (resizable array buffer): 0\n\
         values left unread with the Blink tag i (Blob): 0\n\
         values left unread with the Blink tag e (File): 0\ndamage touching it: 0\n"
    );
    // `B`: its notes conversation and `noteB`.
    assert_eq!(
        section(&out, Some(2)),
        "databases: 2\ndisplay languages: 1\nconversations StreamOfNotes: 1\nreply chains: 1\n\
         messages: 1\nmessages RichText/Html: 1\ncopies merged away: 0\ndeleted: 0\n\
         without a time: 0\nleft out as empty: 0\nleft out for their ids: 0\nsender names from a profile: 0\n\
         edited: 0\nwith reactions: 0\nreactions: 0\nreactions that do not read: 0\n\
         messages without version: 0\nmessages without originalArrivalTime: 0\n\
         messages without properties.deletetime: 1\nmessages without properties.emotions: 1\n\
         first day: 2026-09-23\nlast day: 2026-09-23\nmonth 2026-09: 1\n\
         values left unread with the V8 tag r (Error): 0\n\
         values left unread with the V8 tag ~ (resizable array buffer): 0\n\
         values left unread with the Blink tag i (Blob): 0\n\
         values left unread with the Blink tag e (File): 0\ndamage touching it: 0\n"
    );

    // Names, ids, titles, file names and words of the texts of the dataset.
    for private in [
        "Ann",
        "Dana",
        "Example",
        "김하늘",
        "11111111",
        "22222222",
        "aaaaaaaa",
        "bbbbbbbb",
        "cccccccc",
        "dddddddd",
        "orgid",
        "thread.v2",
        "synthetic",
        "48:notes",
        "1790000",
        "주간",
        "동기화",
        "General",
        "Synthetic",
        "Release",
        "pptx",
        "Lunch",
        "noon",
        "thanks",
        "door",
        "회의",
        "Got it",
        "final",
        "Wrong",
        "autumn",
        "Looks",
        "일정",
        "purged",
        "tenant",
        "paragraph",
        "본문",
        "booked",
        "pass",
        "store",
    ] {
        assert!(!out.contains(private), "{private:?} in:\n{out}");
    }
}

#[test]
fn a_damaged_block_fails_the_fetch_of_the_account_it_holds_and_of_no_other() {
    let (_dir, leveldb) = copy();
    // `wideInTable` was put in the first pass, so it is in the first table, and Snappy cannot
    // shrink it, so the table holds its characters as they are: the block they are in is the one
    // that holds the record of its chain, in the `replychains` store of `A`.
    let table = leveldb.join("000005.ldb");
    let mut bytes = fs::read(&table).unwrap();
    let text = noise(40000, 0x1234567);
    let middle = &text.as_bytes()[20000..20064];
    let at = bytes
        .windows(middle.len())
        .position(|window| window == middle)
        .expect("the text is in the table");
    bytes[at] ^= 0x40;
    fs::write(&table, bytes).unwrap();

    let failed = fetch(&leveldb, FIRST);
    assert!(!failed.success);
    assert!(failed.records.is_empty(), "{:?}", failed.records);
    assert!(
        failed.stderr.contains("damaged blocks: 1") && failed.stderr.contains("000005.ldb"),
        "{}",
        failed.stderr
    );

    let other = fetch(&leveldb, SECOND);
    assert!(other.success, "{}", other.stderr);
    assert_eq!(other.ids(), [id(NOTES, "1790000400001")]);

    let (ok, out, err) = stats(&leveldb);
    assert!(ok, "--stats counts damage instead of failing: {err}");
    let all = section(&out, None);
    assert_eq!(value(&all, "damaged blocks"), "1");
    assert!(
        value(&all, "damaged blocks, the first").contains("000005.ldb"),
        "{all}"
    );
    assert_eq!(value(&section(&out, Some(1)), "damage touching it"), "1");
    assert_eq!(value(&section(&out, Some(2)), "damage touching it"), "0");
}

#[test]
fn a_log_cut_inside_its_last_record_is_not_damage() {
    let (_dir, leveldb) = copy();
    let log = leveldb.join("000006.log");
    let bytes = fs::read(&log).unwrap();
    fs::write(&log, &bytes[..bytes.len() - 10]).unwrap();

    let run = fetch(&leveldb, FIRST);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.records.last().unwrap(), &json!({"type": "done"}));

    let (ok, out, err) = stats(&leveldb);
    assert!(ok, "{err}");
    let all = section(&out, None);
    assert_eq!(value(&all, "unfinished log records"), "1");
    assert_eq!(value(&all, "damaged log records"), "0");
    assert_eq!(value(&section(&out, Some(1)), "damage touching it"), "0");
}

#[test]
fn a_folder_without_its_current_is_no_cache() {
    let (_dir, leveldb) = copy();
    fs::remove_file(leveldb.join("CURRENT")).unwrap();

    let run = fetch(&leveldb, FIRST);
    assert!(!run.success);
    assert!(run.records.is_empty(), "{:?}", run.records);
    assert!(run.stderr.contains("CURRENT"), "{}", run.stderr);

    let (ok, out, err) = stats(&leveldb);
    assert!(!ok);
    assert_eq!(out, "");
    assert!(err.contains("CURRENT"), "{err}");
}

#[test]
fn a_file_that_stays_gone_is_damage_after_three_reads() {
    // A table the MANIFEST names: its keys run from the global metadata on, so no account is whole.
    let (_dir, leveldb) = copy();
    fs::remove_file(leveldb.join("000007.ldb")).unwrap();
    for account in [FIRST, SECOND] {
        let run = fetch(&leveldb, account);
        assert!(!run.success);
        assert!(run.records.is_empty(), "{:?}", run.records);
        assert!(
            run.stderr.contains("missing files: 1") && run.stderr.contains("000007.ldb"),
            "{}",
            run.stderr
        );
    }
    let (ok, out, err) = stats(&leveldb);
    assert!(ok, "{err}");
    let all = section(&out, None);
    assert_eq!(value(&all, "reads"), "3");
    assert_eq!(value(&all, "missing files"), "1");

    // The blob file of `huge`, which a record of `A` names.
    let (dir, leveldb) = copy();
    fs::remove_file(dir.path().join("file__0.indexeddb.blob/5/00/2")).unwrap();
    assert!(!fetch(&leveldb, FIRST).success);
    let other = fetch(&leveldb, SECOND);
    assert!(other.success, "{}", other.stderr);
    let (ok, out, err) = stats(&leveldb);
    assert!(ok, "{err}");
    let all = section(&out, None);
    assert_eq!(value(&all, "reads"), "3");
    assert_eq!(value(&all, "missing files"), "1");
    assert_eq!(value(&section(&out, Some(1)), "damage touching it"), "1");
    assert_eq!(value(&section(&out, Some(2)), "damage touching it"), "0");
}

/// Every file below `dir` by its path relative to `dir`, with its bytes and its modification time.
fn files(dir: &Path) -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                let relative = entry
                    .path()
                    .strip_prefix(dir)
                    .unwrap()
                    .display()
                    .to_string();
                let modified = entry.metadata().unwrap().modified().unwrap();
                found.push((relative, fs::read(entry.path()).unwrap(), modified));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn reading_a_cache_writes_nothing_into_it() {
    let (dir, leveldb) = copy();
    let before = files(dir.path());
    for account in [FIRST, SECOND] {
        assert!(fetch(&leveldb, account).success);
    }
    assert!(teams("fetch", &json!({"path": leveldb})).records.is_empty());
    assert!(stats(&leveldb).0);
    let after = files(dir.path());
    assert_eq!(
        before.iter().map(|(name, ..)| name).collect::<Vec<_>>(),
        after.iter().map(|(name, ..)| name).collect::<Vec<_>>(),
        "the same files"
    );
    assert!(before == after, "the same bytes and modification times");
}

/// Runs the plugin with `input` on stdin, then closed; when `output_closed`, its stdout is closed
/// before it can write. Whether it succeeded, its stdout and its stderr.
fn run_with(input: &[u8], output_closed: bool) -> (bool, String, String) {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let mut child = Command::new(EXE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().filter(|_| !output_closed);
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).unwrap();
    drop(stdin);
    let mut written = String::new();
    if let Some(stdout) = &mut stdout {
        stdout.read_to_string(&mut written).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    (
        output.status.success(),
        written,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn request(op: &str, config: Value) -> String {
    json!({"protocol": 2, "op": op, "source": "teams", "cursor": null, "state_dir": ".", "config": config})
        .to_string()
}

#[test]
fn input_that_ends_before_a_request_fails_at_once() {
    let (success, written, stderr) = run_with(b"", false);
    assert!(!success);
    assert_eq!(written, "");
    assert!(stderr.contains("request"), "{stderr}");
}

#[test]
fn a_request_without_its_line_end_is_read() {
    let line = request("fetch", json!({"path": golden(), "account": SECOND}));
    let (success, written, stderr) = run_with(line.as_bytes(), false);
    assert!(success, "{stderr}");
    assert!(written.ends_with("{\"type\":\"done\"}\n"), "{written}");
}

#[test]
fn a_closed_output_ends_the_plugin_with_a_failure() {
    let line = request("fetch", json!({"path": golden(), "account": FIRST})) + "\n";
    let (success, _, stderr) = run_with(line.as_bytes(), true);
    assert!(!success);
    assert!(stderr.contains("writing to stdout"), "{stderr}");
}

#[test]
fn annotate_without_items_answers_done_and_with_a_broken_one_fails() {
    let config = json!({"path": golden(), "account": FIRST});
    let (success, written, stderr) = run_with(
        (request("annotate", config.clone()) + "\n").as_bytes(),
        false,
    );
    assert!(success, "{stderr}");
    assert_eq!(written, "{\"type\":\"done\"}\n");
    let broken = request("annotate", config) + "\n{\"type\":\"item\",\n";
    let (success, written, stderr) = run_with(broken.as_bytes(), false);
    assert!(!success);
    assert!(!written.contains("\"done\""), "{written}");
    assert!(stderr.contains("stored item"), "{stderr}");
}

#[test]
fn damage_in_the_middle_of_the_log_fails_the_fetch_of_every_account() {
    let (_dir, leveldb) = copy();
    // `wideInLog` was put in the third pass, so it is in the log, and Snappy does not compress a
    // log: its characters are there as they are, in the record of a chain of `A`. A record of a log
    // has no keys that the reader can trust, so its damage may hide a record of any account.
    let log = leveldb.join("000006.log");
    let mut bytes = fs::read(&log).unwrap();
    let text = noise(40000, 0x7654321);
    let middle = &text.as_bytes()[20000..20064];
    let at = bytes
        .windows(middle.len())
        .position(|window| window == middle)
        .expect("the text is in the log");
    bytes[at] ^= 0x40;
    fs::write(&log, bytes).unwrap();

    for account in [FIRST, SECOND] {
        let failed = fetch(&leveldb, account);
        assert!(!failed.success, "{account}");
        assert!(failed.records.is_empty(), "{:?}", failed.records);
        assert!(
            failed.stderr.contains("damaged log records: 1"),
            "{}",
            failed.stderr
        );
    }
    let (ok, out, err) = stats(&leveldb);
    assert!(ok, "{err}");
    assert_eq!(value(&section(&out, None), "damaged log records"), "1");
    for account in [1, 2] {
        assert_eq!(
            value(&section(&out, Some(account)), "damage touching it"),
            "1"
        );
    }
}

#[test]
fn a_path_written_with_a_separator_at_its_end_reads_the_blobs_beside_it() {
    // A path copied from a file manager often ends with a separator.
    let path = format!("{}{}", golden().display(), std::path::MAIN_SEPARATOR);
    let run = teams("fetch", &json!({"path": path, "account": FIRST}));
    assert!(run.success, "{}", run.stderr);
    // `huge` of the dataset, which Chromium moved to the blob folder: 70,000 characters of noise.
    let huge = run.item(&id(ONE_ON_ONE, "1790000000007"));
    assert_eq!(huge["text"], noise(70000, 0x2545f491));
}

fn fetch_from(cursor: Value) -> Run {
    let path = golden();
    let request = json!({"protocol": 2, "op": "fetch", "source": "teams", "cursor": cursor, "state_dir": ".", "config": {"path": path, "account": FIRST}});
    let (success, written, stderr) = run_with((request.to_string() + "\n").as_bytes(), false);
    Run {
        records: written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect(),
        stderr,
        success,
    }
}

#[test]
fn a_cursor_with_a_newer_version_keeps_the_message_as_the_archive_has_it() {
    // `edited` of the dataset is at version 1790000900000 in the cache; a run before had a newer
    // copy, which the client has since dropped.
    let edited = id(MEETING, "1790000100003");
    let newer = json!({"v": 1, "newer": {edited.clone(): [1790000999999u64, false]}});
    let run = fetch_from(newer.clone());
    assert!(run.success, "{}", run.stderr);
    assert!(!run.ids().contains(&edited.as_str()), "{:?}", run.ids());
    let logs: Vec<&str> = run
        .of_type("log")
        .iter()
        .map(|log| log["msg"].as_str().unwrap())
        .collect();
    assert!(
        logs.contains(&"messages kept as stored, since their newer copy left the cache: 1"),
        "{logs:?}"
    );
    assert_eq!(run.records[run.records.len() - 2]["value"], newer);

    let deleted = json!({"v": 1, "newer": {edited.clone(): [1790000999999u64, true]}});
    let run = fetch_from(deleted);
    assert!(
        run.of_type("delete")
            .iter()
            .any(|record| record["id"] == edited.as_str())
    );

    let other = fetch_from(json!({"v": 0}));
    assert!(!other.success);
    assert!(other.records.is_empty());
    assert!(other.stderr.contains("full ingest"), "{}", other.stderr);
}

#[test]
fn a_fetch_tells_its_log_how_far_it_got_without_any_content() {
    let run = first();
    let steps: Vec<&str> = run.stderr.lines().collect();
    // The request, the read of the cache with its counts, and the answer: where a run that never
    // ends stopped is in the source's log.
    assert_eq!(steps.len(), 3, "{steps:?}");
    assert!(steps[0].ends_with("fetch"), "{steps:?}");
    assert!(steps[1].contains("files: 3, bytes: "), "{steps:?}");
    assert!(
        steps[2].ends_with(&format!("{} lines written", run.records.len())),
        "{steps:?}"
    );
}

#[test]
fn a_request_the_plugin_cannot_answer_fails_with_its_reason() {
    let config = json!({"path": golden(), "account": FIRST});
    let other_protocol = json!({"protocol": 1, "op": "fetch", "source": "teams", "cursor": null, "state_dir": ".", "config": config}).to_string();
    let attachment = json!({"protocol": 2, "op": "attachment", "source": "teams", "cursor": null, "state_dir": ".", "config": config, "ref": "x"}).to_string();
    let no_path = request("describe", json!({"account": FIRST}));
    for (line, reason) in [
        (other_protocol, "protocol 1"),
        (attachment, "no originals"),
        (no_path, "path"),
        ("not json".to_string(), "request"),
    ] {
        let (success, written, stderr) = run_with((line + "\n").as_bytes(), false);
        assert!(!success, "{reason}");
        assert_eq!(written, "", "{reason}");
        assert!(stderr.contains(reason), "{reason}: {stderr}");
    }
}

#[test]
fn arguments_other_than_stats_and_its_path_fail_with_the_usage() {
    use std::process::Command;
    for args in [&["--stats"][..], &["--stats", "a", "b"], &["--other", "a"]] {
        let output = Command::new(EXE).args(args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage"),
            "{args:?}"
        );
    }
}

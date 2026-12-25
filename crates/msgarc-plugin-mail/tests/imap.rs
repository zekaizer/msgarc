//! R20: the IMAP plugin as the host sees it, run as a process against a fake server.

mod common;

use common::*;
use serde_json::{Value, json};

fn server() -> FakeImap {
    let server = FakeImap::start();
    server.mailbox("INBOX", &["\\HasNoChildren"], 7);
    server.mailbox("Sent", &["\\HasNoChildren", "\\Sent"], 9);
    server.mailbox("Archive", &["\\HasNoChildren"], 11);
    server
}

fn item<'a>(run: &'a Run, id: &str) -> &'a Value {
    run.items()
        .into_iter()
        .find(|item| item["id"] == id)
        .unwrap_or_else(|| panic!("no item {id}: {:?}", run.ids()))
}

#[test]
fn describe_names_an_incremental_email_source() {
    let server = server();
    let mut config = server.config();
    config["restrictions"] = json!(["corp"]);
    let run = plugin("describe", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let mut described = run.records.clone();
    let annotator = described[0].as_object_mut().unwrap().remove("annotator");
    assert_eq!(
        described,
        [
            json!({"protocol": 2, "name": "imap", "kind": "email", "restrictions": ["corp"], "capabilities": {"incremental": true, "deletes": false, "attachments": true, "discard": true, "annotate": true, "read": false}})
        ]
    );
    assert!(
        annotator.unwrap().as_str().unwrap().starts_with("mail-"),
        "the rules have a name"
    );
    assert!(server.commands().is_empty(), "describe does not connect");
}

fn annotator_of(config: &Value) -> String {
    let run = plugin("describe", config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    run.records[0]["annotator"].as_str().unwrap().to_string()
}

#[test]
fn r41_a_mail_gets_its_category_from_the_rules_of_the_configuration_and_the_built_in_ones() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", REVIEW);
    let categories = |config: &Value| {
        let run = plugin("fetch", config, &Value::Null);
        assert!(run.success, "{}", run.stderr);
        (
            item(&run, "t1@example.com")["category"].clone(),
            item(&run, "g1@example.com")["category"].clone(),
        )
    };
    let built_in = server.config();
    assert_eq!(categories(&built_in), (Value::Null, json!("auto/gerrit")));

    let mut own = server.config();
    own["categories"] = json!([
        {"category": "noise/review", "header": "X-Gerrit-MessageType", "value": "newpatchset"},
        {"category": "auto/notice", "subject": "회의"},
    ]);
    assert_eq!(
        categories(&own),
        (json!("auto/notice"), json!("noise/review")),
        "the rules of the configuration come first"
    );

    let mut off = server.config();
    off["default_categories"] = json!(false);
    assert_eq!(categories(&off), (Value::Null, Value::Null));

    let names = [
        annotator_of(&built_in),
        annotator_of(&own),
        annotator_of(&off),
    ];
    assert!(
        names[0] != names[1] && names[0] != names[2] && names[1] != names[2],
        "other rules have another name, so the host asks again: {names:?}"
    );

    let mut bad = server.config();
    bad["categories"] = json!([{"category": "junk/x", "folder": "a"}]);
    let run = plugin("fetch", &bad, &Value::Null);
    assert!(!run.success);
    assert!(run.stderr.contains("junk/x"), "{}", run.stderr);
    assert!(run.items().is_empty());
}

#[test]
fn r42_annotate_states_for_a_stored_mail_what_fetch_states_for_the_same_record() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", REVIEW);
    let mut config = server.config();
    config["categories"] = json!([{"category": "auto/notice", "subject": "회의"}]);
    let fetched = plugin("fetch", &config, &Value::Null);
    assert!(fetched.success, "{}", fetched.stderr);
    let records: Vec<Value> = fetched.items().into_iter().cloned().collect();
    let commands = server.commands().len();

    let run = annotate("imap", &config, &records);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.records,
        [
            json!({"type": "category", "id": "t1@example.com", "category": "auto/notice"}),
            json!({"type": "category", "id": "g1@example.com", "category": "auto/gerrit"}),
            json!({"type": "done"}),
        ],
        "one answer for every item, in their order, as fetch gave them"
    );
    assert_eq!(
        server.commands().len(),
        commands,
        "annotate does not connect"
    );

    // Other rules, the same records: the answer follows the rules, not what the record carried.
    let run = annotate("imap", &server.config(), &records);
    assert_eq!(
        run.records[..2],
        [
            json!({"type": "category", "id": "t1@example.com"}),
            json!({"type": "category", "id": "g1@example.com", "category": "auto/gerrit"}),
        ]
    );

    // No item is an answer of `done` alone; a line that is no item fails the run.
    assert_eq!(
        annotate("imap", &config, &[]).records,
        [json!({"type": "done"})]
    );
    let broken = annotate("imap", &config, &[json!({"type": "cursor", "value": 1})]);
    assert!(!broken.success);
}

#[test]
fn r20_a_thread_across_inbox_and_sent_is_one_container() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("Sent", REPLY);
    server.add("INBOX", SECOND_REPLY);
    server.add("Archive", LEGACY);
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.records.last().unwrap(), &json!({"type": "done"}));
    assert_eq!(
        run.ids(),
        ["t1@example.com", "t3@example.com", "t2@example.com"],
        "INBOX, then the mailboxes marked \\Sent; Archive is not read by default"
    );

    let first = item(&run, "t1@example.com");
    assert_eq!(
        first["container"],
        json!({"id": "t1@example.com", "name": "주간 회의 일정"})
    );
    assert_eq!(
        first["sender"],
        json!({"id": "hong@example.com", "name": "홍길동"})
    );
    assert_eq!(first["ts"], "2026-11-26T10:00:00+09:00");
    assert_eq!(first["title"], "주간 회의 일정");
    assert_eq!(first["text"], "이번 주 회의는 목요일 3시입니다.");
    assert_eq!(first["extra"]["mailbox"], "INBOX");
    assert_eq!(first["folder"], "INBOX");
    assert!(
        first["extra"]["headers"]
            .as_str()
            .is_some_and(|h| h.starts_with("Message-ID: <t1@example.com>\nFrom:")),
        "{}",
        first["extra"]
    );
    assert!(first.get("reply_to").is_none());

    let reply = item(&run, "t2@example.com");
    assert_eq!(reply["container"]["id"], "t1@example.com");
    assert_eq!(reply["container"]["name"], "주간 회의 일정");
    assert_eq!(reply["reply_to"], "t1@example.com");
    assert_eq!(
        reply["text"], "참석하겠습니다.",
        "the quoted mail is removed"
    );
    assert_eq!(reply["extra"]["mailbox"], "Sent");
    assert_eq!(reply["extra"]["to"], json!(["hong@example.com"]));
    assert_eq!(reply["extra"]["cc"], json!(["kim@example.com"]));
    assert_eq!(reply["folder"], "Sent");
    assert_eq!(
        reply["recipients"],
        json!([{"role": "to", "name": "홍길동", "address": "hong@example.com"}, {"role": "cc", "address": "kim@example.com"}])
    );

    let second = item(&run, "t3@example.com");
    assert_eq!(second["container"]["id"], "t1@example.com");
    assert_eq!(second["container"]["name"], "주간 회의 일정");
    assert_eq!(second["reply_to"], "t2@example.com");
    assert_eq!(second["text"], "감사합니다.");
}

#[test]
fn r20_legacy_charsets_html_and_attachments_are_decoded() {
    let server = server();
    server.add("INBOX", LEGACY);
    server.add("INBOX", HTML);
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);

    let legacy = item(&run, "k1@example.com");
    assert_eq!(legacy["title"], "분기 공지");
    assert_eq!(legacy["sender"]["name"], "분기 공지");
    assert_eq!(legacy["text"], "안녕하세요. 다음 주 월요일은 휴무입니다.");

    let html = run.items()[1].clone();
    let id = html["id"].as_str().unwrap();
    assert!(id.starts_with("sha:"), "no Message-ID: {id}");
    assert_eq!(html["container"]["id"], id);
    assert_eq!(
        html["sender"],
        json!({"id": "lunch@example.com", "name": "lunch@example.com"})
    );
    assert!(
        html["text"].as_str().unwrap().contains("점심 메뉴 투표"),
        "{}",
        html["text"]
    );
    let hash = blake3::hash(b"%PDF-1.4\n").to_hex().to_string();
    assert_eq!(
        html["attachments"],
        json!([{"name": "menu.pdf", "mime": "application/pdf", "size": 9, "stored": "owned", "ref": hash, "hash": hash}])
    );

    let again = plugin("fetch", &server.config(), &Value::Null);
    assert_eq!(again.ids(), run.ids(), "the same mail gets the same id");
}

#[test]
fn r20_iso_2022_kr_is_decoded_in_headers_and_every_transfer_encoding() {
    let server = server();
    server.add("INBOX", ISO_2022_KR);
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let found = item(&run, "k2@example.com");
    assert_eq!(found["title"], "분기 공지");
    assert_eq!(found["container"]["name"], "분기 공지");
    assert_eq!(found["sender"]["name"], "총무팀");
    assert_eq!(
        found["text"],
        "안녕하세요.\n다음 주 월요일은 휴무입니다.\n감사합니다."
    );
    assert_eq!(found["attachments"][0]["name"], "보고서.txt");
    assert!(
        found["extra"]["headers"]
            .as_str()
            .unwrap()
            .contains("Subject: =?ISO-2022-KR?B?GyQpQw46UDFiDyAOMHhBdg8=?="),
        "the header block as sent: {}",
        found["extra"]["headers"]
    );
}

#[test]
fn r20_the_next_run_fetches_only_new_mail_and_changes_nothing_on_the_server() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("Sent", REPLY);
    let first = plugin("fetch", &server.config(), &Value::Null);
    assert!(first.success, "{}", first.stderr);
    let cursor = first.last_cursor();
    assert_eq!(
        cursor,
        json!({"v": 1, "mailboxes": {"INBOX": {"uidvalidity": 7, "uid": 1}, "Sent": {"uidvalidity": 9, "uid": 1}}})
    );

    let nothing = plugin("fetch", &server.config(), &cursor);
    assert!(nothing.success, "{}", nothing.stderr);
    assert!(nothing.ids().is_empty(), "{:?}", nothing.ids());
    assert_eq!(nothing.last_cursor(), cursor);

    server.add("INBOX", SECOND_REPLY);
    let next = plugin("fetch", &server.config(), &cursor);
    assert_eq!(next.ids(), ["t3@example.com"]);
    assert_eq!(next.last_cursor()["mailboxes"]["INBOX"]["uid"], 2);

    let commands = server.commands();
    assert!(
        commands.iter().all(|c| {
            let c = c.to_ascii_uppercase();
            !c.starts_with("SELECT") && !c.contains("STORE") && !c.contains("EXPUNGE")
        }),
        "read-only: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .filter(|c| c.to_ascii_uppercase().starts_with("UID FETCH"))
            .all(|c| {
                let c = c.to_ascii_uppercase();
                c.contains("BODY.PEEK[]") || c.ends_with("(UID RFC822.SIZE)")
            }),
        "the \\Seen flag stays as it is: {commands:?}"
    );
}

#[test]
fn r20_a_renumbered_mailbox_is_read_again_from_the_start() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", SECOND_REPLY);
    let cursor = plugin("fetch", &server.config(), &Value::Null).last_cursor();
    server.renumber("INBOX", 8);
    let run = plugin("fetch", &server.config(), &cursor);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t1@example.com", "t3@example.com"]);
    assert_eq!(
        run.last_cursor()["mailboxes"]["INBOX"],
        json!({"uidvalidity": 8, "uid": 2})
    );
}

#[test]
fn a_cursor_follows_every_hundred_mails_and_each_mailbox() {
    let server = server();
    for i in 0..250 {
        server.add(
            "INBOX",
            &FIRST.replace("t1@example.com", &format!("n{i}@example.com")),
        );
    }
    server.add("Sent", REPLY);
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let mut seen = 0;
    let mut at = Vec::new();
    for record in &run.records {
        match record["type"].as_str() {
            Some("item") => seen += 1,
            Some("cursor") => at.push((seen, record["value"]["mailboxes"]["INBOX"]["uid"].clone())),
            _ => {}
        }
    }
    assert_eq!(
        at,
        [
            (100, json!(100)),
            (200, json!(200)),
            (250, json!(250)),
            (251, json!(250))
        ]
    );
}

/// A mail of about `bytes` bytes, most of them an attached file.
fn large(id: &str, bytes: usize) -> String {
    let line = "A".repeat(76);
    format!(
        "Message-ID: <{id}>\nFrom: a@example.com\nDate: Fri, 27 Nov 2026 11:30:00 +0900\n\
         Content-Type: multipart/mixed; boundary=\"b1\"\n\n--b1\nContent-Type: text/plain\n\nbody\n--b1\n\
         Content-Type: application/octet-stream; name=\"big.bin\"\nContent-Disposition: attachment; filename=\"big.bin\"\n\
         Content-Transfer-Encoding: base64\n\n{}\n--b1--\n",
        vec![line; bytes / 78].join("\n")
    )
}

/// The UID sets of the commands that fetched whole messages.
fn body_fetches(server: &FakeImap) -> Vec<Vec<u32>> {
    server
        .commands()
        .iter()
        .filter(|c| c.to_ascii_uppercase().starts_with("UID FETCH") && c.contains("BODY"))
        .map(|c| {
            let set = c.split(' ').nth(2).unwrap();
            set.split(',').map(|uid| uid.parse().unwrap()).collect()
        })
        .collect()
}

#[test]
fn a_fetch_stays_under_a_size_limit_and_a_larger_mail_comes_alone() {
    const MIB: usize = 1024 * 1024;
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", &large("b1@example.com", 5 * MIB));
    server.add("INBOX", &large("b2@example.com", 5 * MIB));
    server.add("INBOX", &large("b3@example.com", 9 * MIB));
    let mut config = server.config();
    config["attachments"] = json!(false);
    let run = plugin("fetch", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        [
            "t1@example.com",
            "b1@example.com",
            "b2@example.com",
            "b3@example.com"
        ]
    );
    assert_eq!(body_fetches(&server), [vec![1, 2], vec![3], vec![4]]);
    let cursors: Vec<Value> = run
        .records
        .iter()
        .filter(|r| r["type"] == "cursor")
        .map(|r| r["value"]["mailboxes"]["INBOX"]["uid"].clone())
        .collect();
    assert_eq!(
        cursors[..3],
        [json!(2), json!(3), json!(4)],
        "one after each"
    );
}

#[test]
fn a_mail_the_server_refuses_to_send_is_logged_and_passed_over() {
    let server = server();
    for mailbox in ["INBOX", "Archive"] {
        server.add(mailbox, FIRST);
        server.add(mailbox, REPLY);
        server.add(mailbox, SECOND_REPLY);
        server.add(mailbox, LEGACY);
        server.refuse(mailbox, 2, "NO");
        server.refuse(mailbox, 4, "BAD");
    }
    server.state.lock().unwrap().mailboxes[2].refuse_sizes = true;
    let mut config = server.config();
    config["mailboxes"] = json!(["INBOX", "Archive"]);
    let run = plugin("fetch", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        [
            "t1@example.com",
            "t3@example.com",
            "t1@example.com",
            "t3@example.com"
        ]
    );
    let warnings: Vec<&str> = run
        .records
        .iter()
        .filter(|r| r["type"] == "log")
        .map(|r| r["msg"].as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 4, "{warnings:?}");
    for (warning, (mailbox, uid)) in
        warnings
            .iter()
            .zip([("INBOX", 2), ("INBOX", 4), ("Archive", 2), ("Archive", 4)])
    {
        assert!(
            warning.contains(mailbox) && warning.contains(&format!("UID {uid}")),
            "{warning}"
        );
        assert!(
            !warning.contains("example.com") && !warning.contains("회의"),
            "no address and no subject: {warning}"
        );
    }
    assert_eq!(
        run.last_cursor()["mailboxes"],
        json!({"INBOX": {"uidvalidity": 7, "uid": 4}, "Archive": {"uidvalidity": 11, "uid": 4}}),
        "the cursor passes them"
    );

    let commands: Vec<String> = server
        .commands()
        .into_iter()
        .filter(|c| c.contains("BODY"))
        .collect();
    assert!(
        commands[0].contains("UID FETCH 1,2,3,4 "),
        "the batch first: {commands:?}"
    );
}

#[test]
fn a_connection_lost_during_a_fetch_fails_the_run() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", REPLY);
    server.refuse("INBOX", 2, "DROP");
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(!run.success);
    assert!(run.ids().is_empty(), "{:?}", run.ids());
    assert!(
        run.records.iter().all(|r| r["type"] != "log"),
        "nothing is passed over: {:?}",
        run.records
    );
    assert_eq!(run.last_cursor(), Value::Null);
}

/// A mail of exactly `bytes` bytes as the server holds it, with CRLF line ends: `large` with text
/// after its closing boundary, where MIME has none.
fn exactly(id: &str, bytes: usize) -> String {
    let mail = large(id, bytes / 2);
    let held = mail.replace('\n', "\r\n").len();
    format!("{mail}{}", "x".repeat(bytes - held))
}

#[test]
fn mails_of_exactly_the_size_limit_are_one_fetch() {
    const MIB: usize = 1024 * 1024;
    let server = server();
    server.add("INBOX", &exactly("b1@example.com", 3 * MIB));
    server.add("INBOX", &exactly("b2@example.com", 5 * MIB));
    server.add("INBOX", FIRST);
    let mut config = server.config();
    config["attachments"] = json!(false);
    let run = plugin("fetch", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        ["b1@example.com", "b2@example.com", "t1@example.com"]
    );
    assert_eq!(body_fetches(&server), [vec![1, 2], vec![3]]);
}

#[test]
fn a_mail_over_the_bound_of_one_mail_is_passed_over_before_its_body_is_asked_for() {
    const MAX: u64 = 256 * 1024 * 1024;
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", REPLY);
    server.add("INBOX", SECOND_REPLY);
    server.add("INBOX", LEGACY);
    // The sizes the server gives; the mails it would send are small.
    server.state.lock().unwrap().mailboxes[0].claimed = vec![(2, MAX), (4, MAX + 1)];
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        ["t1@example.com", "t2@example.com", "t3@example.com"]
    );
    assert_eq!(body_fetches(&server), [vec![1], vec![2], vec![3]]);
    let warnings: Vec<&str> = run
        .records
        .iter()
        .filter(|r| r["type"] == "log")
        .map(|r| r["msg"].as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("INBOX UID 4") && warnings[0].contains(&(MAX + 1).to_string()),
        "{warnings:?}"
    );
    assert_eq!(
        run.last_cursor()["mailboxes"]["INBOX"],
        json!({"uidvalidity": 7, "uid": 4}),
        "the cursor passes it"
    );
}

#[test]
fn a_mail_left_out_of_the_answer_of_sizes_is_still_read() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", REPLY);
    server.add("INBOX", SECOND_REPLY);
    server.state.lock().unwrap().mailboxes[0].sizeless = vec![2];
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        ["t1@example.com", "t2@example.com", "t3@example.com"]
    );
    assert!(
        run.records.iter().all(|r| r["type"] != "log"),
        "{:?}",
        run.records
    );
}

#[test]
fn a_mail_left_out_of_the_answer_of_bodies_is_logged_and_answers_not_asked_for_are_not() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", REPLY);
    server.add("INBOX", SECOND_REPLY);
    {
        let mut state = server.state.lock().unwrap();
        // The flags of a mail read before and of one asked for come unasked.
        state.mailboxes[0].flagged = vec![1, 2];
        state.mailboxes[0].bodiless = vec![3];
    }
    let cursor = json!({"v": 1, "mailboxes": {"INBOX": {"uidvalidity": 7, "uid": 1}}});
    let run = plugin("fetch", &server.config(), &cursor);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t2@example.com"]);
    let warnings: Vec<&str> = run
        .records
        .iter()
        .filter(|r| r["type"] == "log")
        .map(|r| r["msg"].as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("INBOX UID 3"), "{warnings:?}");
    assert_eq!(
        run.last_cursor()["mailboxes"]["INBOX"],
        json!({"uidvalidity": 7, "uid": 3}),
        "the cursor passes it"
    );
}

#[test]
fn a_batch_the_server_refuses_whole_is_passed_over_and_not_asked_for_again() {
    let server = server();
    for raw in [FIRST, REPLY, SECOND_REPLY] {
        let uid = server.add("INBOX", raw);
        server.refuse("INBOX", uid, "NO");
    }
    let first = plugin("fetch", &server.config(), &Value::Null);
    assert!(first.success, "{}", first.stderr);
    assert!(first.ids().is_empty(), "{:?}", first.ids());
    let warnings: Vec<&str> = first
        .records
        .iter()
        .filter(|r| r["type"] == "log")
        .map(|r| r["msg"].as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    for (warning, uid) in warnings.iter().zip(1..) {
        assert!(warning.contains(&format!("INBOX UID {uid}")), "{warning}");
    }
    let cursor = first.last_cursor();
    assert_eq!(
        cursor["mailboxes"]["INBOX"],
        json!({"uidvalidity": 7, "uid": 3}),
        "the cursor passes the last of them"
    );

    let fetched = body_fetches(&server).len();
    let next = plugin("fetch", &server.config(), &cursor);
    assert!(next.success, "{}", next.stderr);
    assert!(
        next.records
            .iter()
            .all(|r| r["type"] == "cursor" || r["type"] == "done"),
        "{:?}",
        next.records
    );
    assert_eq!(next.last_cursor(), cursor);
    assert_eq!(
        body_fetches(&server).len(),
        fetched,
        "only --full asks again"
    );
}

#[test]
fn a_connection_lost_while_mails_are_asked_for_alone_fails_the_run() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("INBOX", REPLY);
    server.add("INBOX", SECOND_REPLY);
    server.refuse("INBOX", 2, "NO");
    server.refuse("INBOX", 3, "DROP");
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(!run.success);
    assert_eq!(
        body_fetches(&server),
        [vec![1, 2, 3], vec![1], vec![2], vec![3]]
    );
    assert_eq!(
        run.last_cursor(),
        Value::Null,
        "the next run asks for the batch again"
    );
    assert!(run.records.iter().all(|r| r["type"] != "done"));
}

#[test]
fn the_configured_mailboxes_are_read_in_their_order() {
    let server = server();
    server.add("INBOX", FIRST);
    server.add("Archive", LEGACY);
    let mut config = server.config();
    config["mailboxes"] = json!(["Archive", "INBOX"]);
    let run = plugin("fetch", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["k1@example.com", "t1@example.com"]);
}

#[test]
fn a_server_with_special_use_is_asked_which_mailbox_holds_sent_mail() {
    let server = server();
    server.state.lock().unwrap().special_use = true;
    server.add("INBOX", FIRST);
    server.add("Sent", REPLY);
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t1@example.com", "t2@example.com"]);
    assert!(
        run.records.iter().all(|r| r["type"] != "log"),
        "{:?}",
        run.records
    );
}

#[test]
fn a_server_without_a_mailbox_marked_sent_gets_a_warning_unless_mailboxes_are_configured() {
    let server = FakeImap::start();
    server.mailbox("INBOX", &["\\HasNoChildren"], 7);
    server.mailbox("Sent Items", &["\\HasNoChildren"], 9);
    server.add("INBOX", FIRST);
    server.add("Sent Items", REPLY);
    let run = plugin("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t1@example.com"]);
    let warnings: Vec<&Value> = run.records.iter().filter(|r| r["type"] == "log").collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["level"], "warn");
    let warning = warnings[0]["msg"].as_str().unwrap();
    assert!(
        warning.contains("\\Sent") && warning.contains("mailboxes"),
        "{warning}"
    );

    let mut config = server.config();
    config["mailboxes"] = json!(["INBOX", "Sent Items"]);
    let configured = plugin("fetch", &config, &Value::Null);
    assert!(configured.success, "{}", configured.stderr);
    assert_eq!(configured.ids(), ["t1@example.com", "t2@example.com"]);
    assert!(
        configured.records.iter().all(|r| r["type"] != "log"),
        "{:?}",
        configured.records
    );
}

#[test]
fn a_missing_or_wrong_password_fails_without_showing_it() {
    let server = server();
    let missing = plugin_with("fetch", &server.config(), &Value::Null, &[], &[]);
    assert!(!missing.success);
    assert!(
        missing.stderr.contains("the variable that password_env names is set neither in the request's secrets nor in the environment; list it in the source's secrets"),
        "{}",
        missing.stderr
    );
    let wrong = plugin_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[(PASSWORD_ENV, "not it")],
        &[],
    );
    assert!(!wrong.success);
    assert!(wrong.stderr.contains("login"), "{}", wrong.stderr);
    assert!(!wrong.stderr.contains("not it"), "{}", wrong.stderr);
    assert!(wrong.records.is_empty());
}

#[test]
fn a_password_written_in_password_env_is_not_shown() {
    let server = server();
    // Built at run time: one that has the form of a variable name, and one that has not.
    let named = ["Spring", "Tide", "2026"].concat();
    let unnamed = ["tide", " pool-", "2026"].concat();
    for (value, says) in [
        (&named, "list it in the source's secrets"),
        (&unnamed, "password_env is not a variable name"),
    ] {
        let mut config = server.config();
        config["password_env"] = json!(value);
        let run = plugin_with("fetch", &config, &Value::Null, &[], &[]);
        assert!(!run.success);
        assert!(!run.stderr.contains(value.as_str()), "{}", run.stderr);
        assert!(run.stderr.contains(says), "{}", run.stderr);
        assert!(run.records.is_empty());
    }
}

#[test]
fn the_password_in_the_request_comes_before_the_environment() {
    let server = server();
    server.add("INBOX", FIRST);
    let older_host = plugin_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[],
        &[(PASSWORD_ENV, PASSWORD)],
    );
    assert!(older_host.success, "{}", older_host.stderr);
    let request_first = plugin_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[(PASSWORD_ENV, PASSWORD)],
        &[(PASSWORD_ENV, "not it")],
    );
    assert!(request_first.success, "{}", request_first.stderr);
    let request_wrong = plugin_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[(PASSWORD_ENV, "not it")],
        &[(PASSWORD_ENV, PASSWORD)],
    );
    assert!(!request_wrong.success);
    assert!(
        request_wrong.stderr.contains("login"),
        "{}",
        request_wrong.stderr
    );
}

#[test]
fn password_env_finds_the_secret_whose_name_differs_in_letter_case_only() {
    let server = server();
    server.add("INBOX", FIRST);
    let mut config = server.config();
    config["password_env"] = json!(PASSWORD_ENV.to_lowercase());
    let run = plugin_with(
        "fetch",
        &config,
        &Value::Null,
        &[(PASSWORD_ENV, PASSWORD)],
        &[],
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.items().len(), 1, "{:?}", run.records);
}

#[test]
fn plain_text_is_refused_beyond_loopback() {
    let config = json!({"host": "imap.example.com", "tls": false, "user": USER, "password_env": PASSWORD_ENV});
    let run = plugin("fetch", &config, &Value::Null);
    assert!(!run.success);
    assert!(run.stderr.contains("tls"), "{}", run.stderr);
}

#[test]
fn a_foreign_cursor_a_missing_mailbox_and_an_unknown_key_fail_the_run() {
    let server = server();
    server.add("INBOX", FIRST);
    let foreign = plugin(
        "fetch",
        &server.config(),
        &json!({"file": "a.jsonl", "line": 3}),
    );
    assert!(!foreign.success);
    assert!(foreign.stderr.contains("--full"), "{}", foreign.stderr);

    let mut config = server.config();
    config["mailboxes"] = json!(["INBOX", "Nowhere"]);
    let missing = plugin("fetch", &config, &Value::Null);
    assert!(!missing.success);
    assert!(missing.stderr.contains("Nowhere"), "{}", missing.stderr);
    assert_eq!(
        missing.ids(),
        ["t1@example.com"],
        "what came before the failure was written with its cursor"
    );
    assert_eq!(missing.last_cursor()["mailboxes"]["INBOX"]["uid"], 1);

    let mut typo = server.config();
    typo["mailbox"] = json!(["INBOX"]);
    let refused = plugin("describe", &typo, &Value::Null);
    assert!(!refused.success);
    assert!(refused.stderr.contains("mailbox"), "{}", refused.stderr);
}

#[test]
fn a_line_break_in_the_credentials_never_reaches_the_server() {
    let server = server();
    let run = plugin_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[(PASSWORD_ENV, "x\r\nA1 DELETE INBOX")],
        &[],
    );
    assert!(!run.success);
    assert!(run.stderr.contains("line break"), "{}", run.stderr);
    assert!(
        server.commands().iter().all(|c| !c.contains("DELETE")),
        "{:?}",
        server.commands()
    );
}

#[test]
fn mailbox_names_beyond_ascii_are_spoken_in_modified_utf7() {
    let server = FakeImap::start();
    server.mailbox("INBOX", &[], 7);
    server.mailbox("&vPSwuNO4ycDVaA-", &["\\Sent"], 9);
    server.mailbox("Sent &- Drafts", &[], 10);
    server.add("&vPSwuNO4ycDVaA-", REPLY);
    server.add("Sent &- Drafts", LEGACY);
    let found = plugin("fetch", &server.config(), &Value::Null);
    assert!(found.success, "{}", found.stderr);
    assert_eq!(
        item(&found, "t2@example.com")["extra"]["mailbox"],
        "보낸편지함"
    );
    assert_eq!(
        found.last_cursor()["mailboxes"]["보낸편지함"],
        json!({"uidvalidity": 9, "uid": 1})
    );

    let mut config = server.config();
    config["mailboxes"] = json!(["보낸편지함", "Sent & Drafts"]);
    let named = plugin("fetch", &config, &Value::Null);
    assert!(named.success, "{}", named.stderr);
    assert_eq!(named.ids(), ["t2@example.com", "k1@example.com"]);
    assert_eq!(
        item(&named, "k1@example.com")["extra"]["mailbox"],
        "Sent & Drafts"
    );
}

#[test]
fn an_attachment_is_kept_once_and_read_back_by_its_ref() {
    let server = server();
    server.add("INBOX", HTML);
    server.add("INBOX", INLINE);
    let state = tempfile::tempdir().unwrap();
    let run = plugin_in(state.path(), "fetch", &server.config(), &Value::Null, None);
    assert!(run.success, "{}", run.stderr);
    let attachments: Vec<&Value> = run
        .items()
        .iter()
        .flat_map(|item| item["attachments"].as_array().unwrap())
        .collect();
    let pdf = blake3::hash(b"%PDF-1.4\n").to_hex().to_string();
    assert_eq!(attachments.len(), 3, "{attachments:?}");
    assert_eq!(attachments[0]["hash"], pdf);
    assert_eq!(
        attachments[1],
        &json!({"name": "logo.png", "mime": "image/png", "size": 4, "stored": "owned",
                "ref": blake3::hash(b"\x89PNG").to_hex().to_string(),
                "hash": blake3::hash(b"\x89PNG").to_hex().to_string(),
                "inline": true, "content_id": "logo@example.com"})
    );
    assert_eq!(
        attachments[2]["hash"], pdf,
        "the same file in a second mail"
    );
    let kept: Vec<_> = walk(&state.path().join("attachments"));
    assert_eq!(kept.len(), 2, "one copy per content: {kept:?}");

    let answer = plugin_in(
        state.path(),
        "attachment",
        &server.config(),
        &Value::Null,
        Some(&pdf),
    );
    assert!(answer.success, "{}", answer.stderr);
    assert_eq!(data(&answer), b"%PDF-1.4\n");
    assert_eq!(answer.records.last().unwrap(), &json!({"type": "done"}));

    let gone = "0".repeat(64);
    let answer = plugin_in(
        state.path(),
        "attachment",
        &server.config(),
        &Value::Null,
        Some(&gone),
    );
    assert!(
        answer.success,
        "an answer, not a failure: {}",
        answer.stderr
    );
    assert_eq!(answer.records.len(), 1);
    assert_eq!(answer.records[0]["type"], "error");
    assert_eq!(answer.records[0]["code"], "gone");

    for bad in [Some("../../etc/passwd"), Some("ABCDEF"), None] {
        let answer = plugin_in(
            state.path(),
            "attachment",
            &server.config(),
            &Value::Null,
            bad,
        );
        assert!(!answer.success, "{bad:?} is not a ref of this plugin");
        assert!(answer.records.is_empty());
    }
}

#[test]
fn an_attachment_over_the_limit_or_with_attachments_off_is_only_described() {
    let server = server();
    server.add("INBOX", HTML);
    let state = tempfile::tempdir().unwrap();
    let mut config = server.config();
    config["attachment_max_bytes"] = json!(8);
    let run = plugin_in(state.path(), "fetch", &config, &Value::Null, None);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.items()[0]["attachments"],
        json!([{"name": "menu.pdf", "mime": "application/pdf", "size": 9}])
    );

    let mut config = server.config();
    config["attachments"] = json!(false);
    let run = plugin_in(state.path(), "fetch", &config, &Value::Null, None);
    assert_eq!(
        run.items()[0]["attachments"],
        json!([{"name": "menu.pdf", "mime": "application/pdf", "size": 9}])
    );
    assert!(
        !state.path().join("attachments").exists(),
        "nothing was kept"
    );
}

/// Every file below `dir`.
fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn discard_deletes_the_copies_it_is_told_to_and_may_be_asked_twice() {
    let server = server();
    server.add("INBOX", INLINE);
    let state = tempfile::tempdir().unwrap();
    let config = server.config();
    assert!(plugin_in(state.path(), "fetch", &config, &Value::Null, None).success);
    let pdf = blake3::hash(b"%PDF-1.4\n").to_hex().to_string();
    let png = blake3::hash(b"\x89PNG").to_hex().to_string();
    assert_eq!(walk(&state.path().join("attachments")).len(), 2);

    let never = "0".repeat(64);
    let asked = format!("{pdf},{never}");
    let first = plugin_in(state.path(), "discard", &config, &Value::Null, Some(&asked));
    assert!(first.success, "{}", first.stderr);
    assert_eq!(first.records, [json!({"bytes": 9})]);
    let again = plugin_in(state.path(), "discard", &config, &Value::Null, Some(&asked));
    assert_eq!(
        again.records,
        [json!({"bytes": 0})],
        "what is gone frees nothing and is no error"
    );
    let kept = walk(&state.path().join("attachments"));
    assert_eq!(kept.len(), 1);
    assert!(kept[0].ends_with(&png), "{kept:?}");

    let gone = plugin_in(
        state.path(),
        "attachment",
        &config,
        &Value::Null,
        Some(&pdf),
    );
    assert_eq!(gone.records[0]["code"], "gone");

    let bad = plugin_in(
        state.path(),
        "discard",
        &config,
        &Value::Null,
        Some("../../x"),
    );
    assert!(
        !bad.success && bad.records.is_empty(),
        "a hash is 64 hex digits"
    );
    assert_eq!(walk(&state.path().join("attachments")).len(), 1);
}

#[test]
fn a_damaged_copy_is_replaced_when_the_mail_is_read_again() {
    let server = server();
    server.add("INBOX", HTML);
    let state = tempfile::tempdir().unwrap();
    let config = server.config();
    assert!(plugin_in(state.path(), "fetch", &config, &Value::Null, None).success);
    let pdf = blake3::hash(b"%PDF-1.4\n").to_hex().to_string();
    let copy = walk(&state.path().join("attachments")).remove(0);
    std::fs::write(&copy, b"%PD").unwrap();

    assert!(plugin_in(state.path(), "fetch", &config, &Value::Null, None).success);
    assert_eq!(std::fs::read(&copy).unwrap(), b"%PDF-1.4\n");
    let answer = plugin_in(
        state.path(),
        "attachment",
        &config,
        &Value::Null,
        Some(&pdf),
    );
    assert_eq!(data(&answer), b"%PDF-1.4\n");
    assert_eq!(
        walk(&state.path().join("attachments")).len(),
        1,
        "no partial file is left"
    );
}

#[test]
fn a_large_original_is_sent_in_lines_of_bounded_size() {
    use base64::Engine;
    let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let body: Vec<&str> = encoded
        .as_bytes()
        .chunks(76)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect();
    let mail = format!(
        "Message-ID: <big@example.com>\nFrom: a@example.com\nDate: Fri, 27 Nov 2026 11:30:00 +0900\n\
         Content-Type: multipart/mixed; boundary=\"b1\"\n\n--b1\nContent-Type: text/plain\n\nbody\n--b1\n\
         Content-Type: application/octet-stream; name=\"big.bin\"\nContent-Disposition: attachment; filename=\"big.bin\"\n\
         Content-Transfer-Encoding: base64\n\n{}\n--b1--\n",
        body.join("\n")
    );
    let server = server();
    server.add("INBOX", &mail);
    let state = tempfile::tempdir().unwrap();
    let config = server.config();
    let run = plugin_in(state.path(), "fetch", &config, &Value::Null, None);
    assert!(run.success, "{}", run.stderr);
    let hash = run.items()[0]["attachments"][0]["hash"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(hash, blake3::hash(&bytes).to_hex().to_string());

    let answer = plugin_in(
        state.path(),
        "attachment",
        &config,
        &Value::Null,
        Some(&hash),
    );
    assert!(data(&answer) == bytes);
    let lines: Vec<usize> = answer
        .records
        .iter()
        .filter(|record| record["type"] == "data")
        .map(|record| record["base64"].as_str().unwrap().len())
        .collect();
    // The host holds a few lines at a time; a line is what bounds its memory.
    assert!(lines.iter().all(|len| *len <= 65_536), "{lines:?}");
    assert!(lines.len() >= 7, "{lines:?}");
}

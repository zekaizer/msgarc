//! R20: the POP3 plugin as the host sees it, run as a process against a fake server.

mod common;

use common::*;
use serde_json::{Value, json};

fn item<'a>(run: &'a Run, id: &str) -> &'a Value {
    run.items()
        .into_iter()
        .find(|item| item["id"] == id)
        .unwrap_or_else(|| panic!("no item {id}: {:?}", run.ids()))
}

#[test]
fn describe_names_an_incremental_email_source() {
    let server = FakePop3::start();
    let mut config = server.config();
    config["restrictions"] = json!(["corp"]);
    let run = pop3("describe", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let mut described = run.records.clone();
    let annotator = described[0].as_object_mut().unwrap().remove("annotator");
    assert!(annotator.unwrap().as_str().unwrap().starts_with("mail-"));
    assert_eq!(
        described,
        [
            json!({"protocol": 2, "name": "pop3", "kind": "email", "restrictions": ["corp"], "capabilities": {"incremental": true, "deletes": false, "attachments": true, "discard": true, "annotate": true, "read": false}})
        ]
    );
    assert!(server.commands().is_empty(), "describe does not connect");
}

#[test]
fn r20_the_maildrop_is_read_into_threads_with_the_shared_mapping() {
    let server = FakePop3::start();
    server.add(FIRST);
    server.add(SECOND_REPLY);
    server.add(LEGACY);
    let run = pop3("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.records.last().unwrap(), &json!({"type": "done"}));
    assert_eq!(
        run.ids(),
        ["t1@example.com", "t3@example.com", "k1@example.com"]
    );
    let reply = item(&run, "t3@example.com");
    assert_eq!(
        reply["container"],
        json!({"id": "t1@example.com", "name": "주간 회의 일정",
               "aliases": ["t3@example.com", "t2@example.com"]})
    );
    assert_eq!(reply["reply_to"], "t2@example.com");
    assert_eq!(reply["text"], "감사합니다.");
    assert_eq!(reply["extra"]["mailbox"], "INBOX");
    assert_eq!(reply["folder"], "INBOX");
    assert_eq!(
        reply["recipients"],
        json!([{"role": "to", "address": "tester@example.com"}])
    );
    assert_eq!(item(&run, "k1@example.com")["title"], "분기 공지");
    assert_eq!(
        run.last_cursor(),
        json!({"v": 1, "recent": ["u1", "u2", "u3"]})
    );
}

#[test]
fn r20_the_next_run_reads_only_new_mail_and_deletes_nothing() {
    let server = FakePop3::start();
    server.add(FIRST);
    let cursor = pop3("fetch", &server.config(), &Value::Null).last_cursor();
    let nothing = pop3("fetch", &server.config(), &cursor);
    assert!(nothing.success, "{}", nothing.stderr);
    assert!(nothing.ids().is_empty(), "{:?}", nothing.ids());
    assert_eq!(nothing.last_cursor(), cursor);

    server.add(SECOND_REPLY);
    let next = pop3("fetch", &server.config(), &cursor);
    assert_eq!(next.ids(), ["t3@example.com"]);
    assert_eq!(next.last_cursor(), json!({"v": 1, "recent": ["u1", "u2"]}));

    let commands = server.commands();
    let verbs: std::collections::BTreeSet<String> = commands
        .iter()
        .map(|c| c.split(' ').next().unwrap().to_ascii_uppercase())
        .collect();
    assert!(
        verbs
            .iter()
            .all(|v| ["USER", "PASS", "UIDL", "RETR", "QUIT"].contains(&v.as_str())),
        "{commands:?}"
    );
}

#[test]
fn r20_mail_the_server_let_go_does_not_lose_the_place() {
    let server = FakePop3::start();
    server.add(FIRST);
    server.add(SECOND_REPLY);
    let cursor = pop3("fetch", &server.config(), &Value::Null).last_cursor();
    server.remove("u2");
    server.add(LEGACY);
    let run = pop3("fetch", &server.config(), &cursor);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["k1@example.com"], "after u1, the newest left");

    let cursor = run.last_cursor();
    server.remove("u1");
    server.remove("u3");
    server.add(HTML);
    let again = pop3("fetch", &server.config(), &cursor);
    assert!(again.success, "{}", again.stderr);
    assert_eq!(
        again.items().len(),
        1,
        "none of the recent ones left: from the start"
    );
}

#[test]
fn a_cursor_follows_every_hundred_mails_and_keeps_the_last_fifty() {
    let server = FakePop3::start();
    for i in 0..250 {
        server.add(&FIRST.replace("t1@example.com", &format!("n{i}@example.com")));
    }
    let run = pop3("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let mut seen = 0;
    let mut at = Vec::new();
    for record in &run.records {
        match record["type"].as_str() {
            Some("item") => seen += 1,
            Some("cursor") => {
                let recent = record["value"]["recent"].as_array().unwrap();
                at.push((seen, recent.len(), recent.last().unwrap().clone()));
            }
            _ => {}
        }
    }
    assert_eq!(
        at,
        [
            (100, 50, json!("u100")),
            (200, 50, json!("u200")),
            (250, 50, json!("u250"))
        ]
    );
}

#[test]
fn a_line_that_starts_with_a_dot_survives_the_transfer() {
    let server = FakePop3::start();
    server.add(&FIRST.replace("이번 주 회의는 목요일 3시입니다.", "..점 두 개\n.점 하나"));
    let run = pop3("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(item(&run, "t1@example.com")["text"], "..점 두 개\n.점 하나");
}

#[test]
fn a_mail_without_a_date_takes_the_time_it_was_received() {
    let server = FakePop3::start();
    server.add(&FIRST.replace(
        "Date: Thu, 26 Nov 2026 10:00:00 +0900\n",
        "Received: from mx.example.com by pop.example.com; Thu, 26 Nov 2026 10:00:05 +0900\n",
    ));
    let run = pop3("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        item(&run, "t1@example.com")["ts"],
        "2026-11-26T10:00:05+09:00"
    );
}

#[test]
fn a_missing_or_wrong_password_and_a_foreign_cursor_fail_the_run() {
    let server = FakePop3::start();
    server.add(FIRST);
    let missing = pop3_with("fetch", &server.config(), &Value::Null, &[], &[]);
    assert!(!missing.success);
    assert!(
        missing.stderr.contains(&format!("the password variable {PASSWORD_ENV} is set neither in the request's secrets nor in the environment; list it in the source's secrets")),
        "{}",
        missing.stderr
    );
    let wrong = pop3_with(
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
    let foreign = pop3("fetch", &server.config(), &json!({"v": 1, "mailboxes": {}}));
    assert!(!foreign.success);
    assert!(foreign.stderr.contains("--full"), "{}", foreign.stderr);
}

#[test]
fn the_password_in_the_request_comes_before_the_environment() {
    let server = FakePop3::start();
    server.add(FIRST);
    let older_host = pop3_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[],
        &[(PASSWORD_ENV, PASSWORD)],
    );
    assert!(older_host.success, "{}", older_host.stderr);
    let request_first = pop3_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[(PASSWORD_ENV, PASSWORD)],
        &[(PASSWORD_ENV, "not it")],
    );
    assert!(request_first.success, "{}", request_first.stderr);
    let request_wrong = pop3_with(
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
fn plain_text_is_refused_beyond_loopback() {
    let config = json!({"host": "pop.example.com", "tls": false, "user": USER, "password_env": PASSWORD_ENV});
    let run = pop3("fetch", &config, &Value::Null);
    assert!(!run.success);
    assert!(run.stderr.contains("tls"), "{}", run.stderr);
}

#[test]
fn a_mail_with_no_time_at_all_is_logged_and_passed_over() {
    let server = FakePop3::start();
    server.add(&FIRST.replace("Date: Thu, 26 Nov 2026 10:00:00 +0900\n", ""));
    server.add(SECOND_REPLY);
    let run = pop3("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t3@example.com"]);
    assert!(
        run.records
            .iter()
            .any(|r| r["type"] == "log" && r["msg"].as_str().unwrap().contains("u1")),
        "{:?}",
        run.records
    );
    assert_eq!(run.last_cursor(), json!({"v": 1, "recent": ["u1", "u2"]}));
}

#[test]
fn a_mail_the_server_refuses_to_send_is_logged_and_passed_over() {
    let server = FakePop3::start();
    server.add(FIRST);
    server.add(SECOND_REPLY);
    server.add(LEGACY);
    server.state.lock().unwrap().refused.push("u2".to_string());
    let run = pop3("fetch", &server.config(), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t1@example.com", "k1@example.com"]);
    let warnings: Vec<&str> = run
        .records
        .iter()
        .filter(|r| r["type"] == "log")
        .map(|r| r["msg"].as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("u2"), "{}", warnings[0]);
    assert!(
        !warnings[0].contains("example.com") && !warnings[0].contains("회의"),
        "no address and no subject: {}",
        warnings[0]
    );
    assert_eq!(
        run.last_cursor(),
        json!({"v": 1, "recent": ["u1", "u2", "u3"]}),
        "the cursor passes it"
    );
}

#[test]
fn messages_the_server_refuses_are_not_asked_for_again() {
    let server = FakePop3::start();
    for raw in [FIRST, SECOND_REPLY, LEGACY] {
        let uidl = server.add(raw);
        server.state.lock().unwrap().refused.push(uidl);
    }
    let first = pop3("fetch", &server.config(), &Value::Null);
    assert!(first.success, "{}", first.stderr);
    assert!(first.ids().is_empty(), "{:?}", first.ids());
    let warnings: Vec<&str> = first
        .records
        .iter()
        .filter(|r| r["type"] == "log")
        .map(|r| r["msg"].as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    let cursor = first.last_cursor();
    assert_eq!(cursor, json!({"v": 1, "recent": ["u1", "u2", "u3"]}));

    let retrieved = |server: &FakePop3| {
        server
            .commands()
            .iter()
            .filter(|c| c.starts_with("RETR"))
            .count()
    };
    let asked = retrieved(&server);
    let next = pop3("fetch", &server.config(), &cursor);
    assert!(next.success, "{}", next.stderr);
    assert_eq!(
        next.records,
        [
            json!({"type": "cursor", "value": cursor}),
            json!({"type": "done"})
        ]
    );
    assert_eq!(retrieved(&server), asked, "only --full asks again");
}

#[test]
fn a_line_break_in_the_credentials_never_reaches_the_server() {
    let server = FakePop3::start();
    server.add(FIRST);
    let password = pop3_with(
        "fetch",
        &server.config(),
        &Value::Null,
        &[(PASSWORD_ENV, "x\r\nDELE 1")],
        &[],
    );
    let mut config = server.config();
    config["user"] = json!("tester@example.com\r\nDELE 1");
    let user = pop3("fetch", &config, &Value::Null);
    for run in [&password, &user] {
        assert!(!run.success);
        assert!(run.stderr.contains("line break"), "{}", run.stderr);
        assert!(!run.stderr.contains("DELE"), "{}", run.stderr);
    }
    let commands = server.commands();
    assert!(
        commands
            .iter()
            .all(|c| !c.to_ascii_uppercase().starts_with("DELE")),
        "{commands:?}"
    );
}

#[test]
fn a_connection_lost_midway_fails_the_run_after_its_last_cursor() {
    let server = FakePop3::start();
    for i in 0..150 {
        server.add(&FIRST.replace("t1@example.com", &format!("n{i}@example.com")));
    }
    server.state.lock().unwrap().drop_at_retr = Some(120);
    let run = pop3("fetch", &server.config(), &Value::Null);
    assert!(!run.success);
    assert!(run.stderr.contains("closed"), "{}", run.stderr);
    assert!(run.records.iter().all(|r| r["type"] != "done"));
    assert_eq!(
        run.last_cursor()["recent"]
            .as_array()
            .unwrap()
            .last()
            .unwrap(),
        "u100"
    );
    assert_eq!(
        run.ids().len(),
        119,
        "the host keeps the 100 before the cursor"
    );

    let again = pop3("fetch", &server.config(), &run.last_cursor());
    assert!(again.success, "{}", again.stderr);
    assert_eq!(
        again.ids().len(),
        50,
        "the next run goes on from the cursor"
    );
}

#[test]
fn an_attachment_is_kept_and_read_back_by_its_ref() {
    let server = FakePop3::start();
    server.add(HTML);
    let state = tempfile::tempdir().unwrap();
    let run = pop3_in(state.path(), "fetch", &server.config(), &Value::Null, None);
    assert!(run.success, "{}", run.stderr);
    let hash = blake3::hash(b"%PDF-1.4\n").to_hex().to_string();
    assert_eq!(
        run.items()[0]["attachments"],
        json!([{"name": "menu.pdf", "mime": "application/pdf", "size": 9, "stored": "owned", "ref": hash, "hash": hash}])
    );
    let answer = pop3_in(
        state.path(),
        "attachment",
        &server.config(),
        &Value::Null,
        Some(&hash),
    );
    assert!(answer.success, "{}", answer.stderr);
    assert_eq!(data(&answer), b"%PDF-1.4\n");
}

#[test]
fn r42_annotate_states_the_category_of_a_stored_mail() {
    let config = FakePop3::start().config();
    let run = annotate(
        "pop3",
        &config,
        &[
            stored("m1", "From: a@example.com"),
            stored("m2", "X-Gerrit-MessageType: comment"),
            stored(
                "m3",
                "References: <r@example.com>\n <p@example.com>\nThread-Index: AdxeKhFAq6urq6urq6urq6urq6urqw==",
            ),
        ],
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.records,
        [
            json!({"type": "category", "id": "m1"}),
            json!({"type": "category", "id": "m2", "category": "auto/gerrit"}),
            json!({"type": "category", "id": "m3", "aliases": [
                "thread-index:abababababababababababababababab", "r@example.com", "p@example.com"]}),
            json!({"type": "done"}),
        ]
    );
}

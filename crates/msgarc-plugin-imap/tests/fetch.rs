//! R20: the IMAP plugin as the host sees it, run as a process against a fake server.

mod common;

use common::*;
use serde_json::{Value, json};

const FIRST: &str = "Message-ID: <t1@example.com>
From: 홍길동 <Hong@example.com>
To: tester@example.com
Subject: 주간 회의 일정
Date: Thu, 26 Nov 2026 10:00:00 +0900
Content-Type: text/plain; charset=utf-8

이번 주 회의는 목요일 3시입니다.
";

const REPLY: &str = "Message-ID: <t2@example.com>
From: Tester <tester@example.com>
To: hong@example.com
Cc: kim@example.com
Subject: Re: 주간 회의 일정
In-Reply-To: <t1@example.com>
References: <t1@example.com>
Date: Thu, 26 Nov 2026 10:30:00 +0900
Content-Type: text/plain; charset=utf-8

참석하겠습니다.

2026년 11월 26일 (목) 오전 10:00, 홍길동 <hong@example.com>님이 작성:
> 이번 주 회의는 목요일 3시입니다.
";

const SECOND_REPLY: &str = "Message-ID: <t3@example.com>
From: 홍길동 <hong@example.com>
To: tester@example.com
Subject: RE: Re: 주간 회의 일정
In-Reply-To: <t2@example.com>
References: <t1@example.com> <t2@example.com>
Date: Thu, 26 Nov 2026 11:00:00 +0900
Content-Type: text/plain; charset=utf-8

감사합니다.

-----Original Message-----
From: Tester
참석하겠습니다.
";

/// EUC-KR in the subject (an RFC 2047 encoded word) and in the body (base64).
const LEGACY: &str = "Message-ID: <k1@example.com>
From: =?EUC-KR?B?utCx4iCw+MH2?= <notice@example.com>
To: tester@example.com
Subject: =?EUC-KR?B?utCx4iCw+MH2?=
Date: Fri, 27 Nov 2026 09:00:00 +0900
Content-Type: text/plain; charset=euc-kr
Content-Transfer-Encoding: base64

vsiz58fPvLy/5C4gtNnAvSDB1iC/+b/kwM/AuiDI3rmrwNS0z7TZLg==
";

/// HTML only, an attachment, and no Message-ID.
const HTML: &str = "From: lunch@example.com
To: tester@example.com
Subject: 점심 투표
Date: Fri, 27 Nov 2026 11:30:00 +0900
Content-Type: multipart/mixed; boundary=\"b1\"

--b1
Content-Type: text/html; charset=utf-8

<html><body><p>점심 <b>메뉴</b> 투표</p></body></html>
--b1
Content-Type: application/pdf; name=\"menu.pdf\"
Content-Disposition: attachment; filename=\"menu.pdf\"
Content-Transfer-Encoding: base64

JVBERi0xLjQK
--b1--
";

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
    config["labels"] = json!(["corp"]);
    let run = plugin("describe", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.records,
        [
            json!({"protocol": 1, "name": "imap", "kind": "email", "labels": ["corp"], "capabilities": {"incremental": true, "deletes": false}})
        ]
    );
    assert!(server.commands().is_empty(), "describe does not connect");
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
    assert_eq!(
        html["attachments"],
        json!([{"name": "menu.pdf", "mime": "application/pdf", "size": 9}])
    );

    let again = plugin("fetch", &server.config(), &Value::Null);
    assert_eq!(again.ids(), run.ids(), "the same mail gets the same id");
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
            .all(|c| c.to_ascii_uppercase().contains("BODY.PEEK[]")),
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
fn a_missing_or_wrong_password_fails_without_showing_it() {
    let server = server();
    let missing = plugin_with_env("fetch", &server.config(), &Value::Null, &[]);
    assert!(!missing.success);
    assert!(
        missing.stderr.contains(PASSWORD_ENV) && missing.stderr.contains("env"),
        "{}",
        missing.stderr
    );
    let wrong = plugin_with_env(
        "fetch",
        &server.config(),
        &Value::Null,
        &[(PASSWORD_ENV, "not it")],
    );
    assert!(!wrong.success);
    assert!(wrong.stderr.contains("login"), "{}", wrong.stderr);
    assert!(!wrong.stderr.contains("not it"), "{}", wrong.stderr);
    assert!(wrong.records.is_empty());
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

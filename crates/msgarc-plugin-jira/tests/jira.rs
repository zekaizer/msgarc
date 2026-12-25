//! `msgarc-plugin-jira` as a process against a fake Jira Data Center (R51).

mod common;

use common::{
    FakeIssue, FakeJira, NOW, ORDER, PROXY_VARIABLES, T, TOKEN, TOKEN_ENV, fetch, issue, jira_time,
    plugin, send, user,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

fn moved_issue() -> FakeIssue {
    FakeIssue {
        key: "OPS-7".to_string(),
        summary: "Login page returns 500".to_string(),
        description: Some("Steps:\n* open /login\n* see [~bob]".to_string()),
        security: Some(json!({"id": "10100", "name": "Internal", "description": "staff only"})),
        ..issue(10001, T)
    }
    .history(
        30001,
        user("ada", "Ada Example"),
        T - 80_000_000,
        &[("Key", "DEMO-3", "OPS-7")],
    )
    .history(
        30002,
        user("bob", "Bob Example"),
        T - 70_000_000,
        &[("status", "Open", "In Progress"), ("labels", "a", "b")],
    )
    .history(
        30003,
        user("bob", "Bob Example"),
        T - 60_000_000,
        &[("Comment", "deleted words", "")],
    )
    .comment(
        20001,
        Some(user("bob", "Bob Example")),
        "Reproduced, see *logs*",
        T - 75_000_000,
    )
    .comment(20002, None, "a note", T - 65_000_000)
}

#[test]
fn a_first_run_writes_each_issue_as_created_with_its_comments_and_kept_changes() {
    let jira = FakeJira::start();
    jira.add(moved_issue());
    jira.add(issue(10002, T + 5000));
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        [
            "i:10001", "h:30001", "c:20001", "h:30002", "c:20002", "i:10002"
        ]
    );
    let created = run.item("i:10001");
    assert_eq!(created["title"], "DEMO-3 Login page returns 500");
    assert_eq!(created["text"], "Steps:\n- open /login\n- see @bob");
    assert_eq!(
        created["container"],
        json!({"id": "10001", "name": "OPS-7 Login page returns 500"})
    );
    assert_eq!(
        created["sender"],
        json!({"id": "ada", "name": "Ada Example"})
    );
    assert_eq!(created["ts"], "2026-11-30T03:00:20.000+00:00");
    assert_eq!(created["category"], "auto/ticket");
    assert_eq!(
        created["extra"],
        json!({"security": {"id": "10100", "name": "Internal"}})
    );
    let comment = run.item("c:20001");
    assert_eq!(comment["text"], "Reproduced, see logs");
    assert_eq!(comment["sender"]["id"], "bob");
    assert!(comment.get("category").is_none());
    assert_eq!(
        comment["extra"],
        json!({"security": {"id": "10100", "name": "Internal"}})
    );
    assert_eq!(run.item("c:20002")["sender"], json!({"name": "(unknown)"}));
    assert_eq!(run.item("h:30002")["text"], "status: Open → In Progress");
    assert_eq!(run.item("h:30001")["text"], "Key: DEMO-3 → OPS-7");
    assert!(!run.stdout.contains("deleted words"));

    assert_eq!(run.logs()[0], "Jira 10.3.26 (Server)");
    assert_eq!(run.cursors(), [NOW]);
    let cursor = run.last_cursor();
    assert_eq!(cursor["v"], 1);
    assert_eq!(cursor["scope"].as_str().unwrap().len(), 16);
    assert_eq!(run.records.last().unwrap(), &json!({"type": "done"}));

    let searches = jira.searches();
    assert_eq!(searches.len(), 1);
    assert_eq!(
        searches[0].jql(),
        format!("(project = DEMO) AND updated < {NOW}{ORDER}")
    );
    assert_eq!(searches[0].query["expand"], "changelog");
    assert_eq!(searches[0].query["maxResults"], "100");
    assert_eq!(searches[0].start_at(), 0);
    let paths: Vec<String> = jira.requests().iter().map(|r| r.path.clone()).collect();
    assert_eq!(paths, ["/rest/api/2/serverInfo", "/rest/api/2/search"]);
}

#[test]
fn a_token_goes_as_bearer_to_base_url_only_and_into_no_message() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    for request in jira.requests() {
        assert_eq!(request.authorization, Some(format!("Bearer {TOKEN}")));
        assert_eq!(request.cookie, None, "every answer sets a cookie");
    }
    assert!(!run.stdout.contains(TOKEN) && !run.stderr.contains(TOKEN));

    let jira = FakeJira::start();
    jira.reply("/rest/api/2/serverInfo", 401, "", "{}");
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(!run.success);
    assert!(
        run.stderr.contains("401") && run.stderr.contains(TOKEN_ENV),
        "{}",
        run.stderr
    );
    assert!(!run.stdout.contains(TOKEN) && !run.stderr.contains(TOKEN));
    assert_eq!(jira.requests().len(), 1);
}

#[test]
fn a_token_the_server_sends_back_is_in_no_message() {
    // A proxy that answers 403 with the request's headers in its body.
    let echo = |text: String| json!({"errorMessages": [text], "errors": {}}).to_string();
    for body in [
        echo(format!("Forbidden. Authorization: Bearer {TOKEN}")),
        // The message is cut inside the token.
        echo(format!("{}{TOKEN}", "x".repeat(288))),
    ] {
        let jira = FakeJira::start();
        jira.reply("/rest/api/2/search", 403, "", &body);
        let run = fetch(&jira.config(json!({})), &Value::Null);
        assert!(!run.success);
        assert!(
            run.stderr.contains("403") && run.stderr.contains("***"),
            "{}",
            run.stderr
        );
        for output in [&run.stdout, &run.stderr] {
            assert!(!output.contains(&TOKEN[..6]), "{output}");
        }
    }

    // An issue that cannot be read, whose key is the token, is named in a `log` record.
    let jira = FakeJira::start();
    jira.add(FakeIssue {
        key: TOKEN.to_string(),
        description: Some("@@".to_string()),
        ..issue(1, T)
    });
    jira.set(|state| state.rewrite = Some(("@@".to_string(), "\\ud83d".to_string())));
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.logs()[1],
        "issue *** (id 1) cannot be read and is left out: fields.description holds text that is not valid JSON"
    );
    assert!(!run.stdout.contains(&TOKEN[..6]), "{}", run.stdout);
}

#[test]
fn a_redirect_is_not_followed() {
    let jira = FakeJira::start();
    let elsewhere = FakeJira::start();
    let location = format!("Location: {}/login?next=%2Fjira\r\n", elsewhere.url);
    jira.reply("/rest/api/2/serverInfo", 302, &location, "");
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(!run.success);
    assert!(
        run.stderr
            .contains(&format!("redirects to {}/login;", elsewhere.url)),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("next="), "{}", run.stderr);
    assert_eq!(jira.requests().len(), 1);
    assert!(elsewhere.requests().is_empty());
}

#[test]
fn without_token_env_no_authorization_goes() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    let mut config = jira.config(json!({}));
    config.as_object_mut().unwrap().remove("token_env");
    let run = plugin(
        "fetch",
        &config,
        &Value::Null,
        &[(TOKEN_ENV, TOKEN)],
        &[],
        &[],
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["i:1"]);
    assert!(jira.requests().iter().all(|r| r.authorization.is_none()));
}

#[test]
fn a_missing_token_variable_fails_before_any_request() {
    let jira = FakeJira::start();
    let run = plugin(
        "fetch",
        &jira.config(json!({})),
        &Value::Null,
        &[],
        &[],
        &[],
    );
    assert!(!run.success);
    assert!(
        run.stderr.contains(
            "the variable that token_env names is set neither in the request's secrets nor in the environment: start the daemon with it set, and list it in the source's secrets"
        ),
        "{}",
        run.stderr
    );
    assert!(jira.requests().is_empty());
}

#[test]
fn a_token_written_in_token_env_reaches_neither_stderr_nor_a_log_record() {
    let jira = FakeJira::start();
    let config = jira.config(json!({"token_env": TOKEN}));
    let run = plugin(
        "fetch",
        &config,
        &Value::Null,
        &[(TOKEN_ENV, TOKEN)],
        &[],
        &[],
    );
    assert!(!run.success);
    assert!(run.stderr.contains("token_env"), "{}", run.stderr);
    assert!(!run.stderr.contains(&TOKEN[..6]), "{}", run.stderr);
    assert!(!run.stdout.contains(&TOKEN[..6]), "{}", run.stdout);
    assert!(jira.requests().is_empty());
}

#[test]
fn the_token_in_the_request_comes_before_the_environment() {
    for (secrets, env) in [
        (vec![], vec![(TOKEN_ENV, TOKEN)]),
        (vec![(TOKEN_ENV, TOKEN)], vec![(TOKEN_ENV, "pat-other")]),
    ] {
        let jira = FakeJira::start();
        jira.add(issue(1, T));
        let config = jira.config(json!({}));
        let run = plugin("fetch", &config, &Value::Null, &secrets, &env, &[]);
        assert!(run.success, "{secrets:?} {env:?}: {}", run.stderr);
        let requests = jira.requests();
        assert!(!requests.is_empty(), "{secrets:?} {env:?}");
        for request in requests {
            assert_eq!(
                request.authorization,
                Some(format!("Bearer {TOKEN}")),
                "{secrets:?} {env:?}"
            );
        }
    }
}

#[test]
fn token_env_finds_the_secret_whose_name_differs_in_letter_case_only() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    let config = jira.config(json!({"token_env": TOKEN_ENV.to_lowercase()}));
    let run = plugin(
        "fetch",
        &config,
        &Value::Null,
        &[(TOKEN_ENV, TOKEN)],
        &[],
        &[],
    );
    assert!(run.success, "{}", run.stderr);
    let requests = jira.requests();
    assert!(!requests.is_empty());
    for request in requests {
        assert_eq!(request.authorization, Some(format!("Bearer {TOKEN}")));
    }
}

#[test]
fn a_malformed_secrets_field_fails_the_request_without_quoting_it() {
    let jira = FakeJira::start();
    let mut not_a_string = serde_json::Map::new();
    not_a_string.insert(TOKEN_ENV.to_string(), json!(616161));
    for secrets in [json!(TOKEN), Value::Object(not_a_string)] {
        let state = tempfile::tempdir().unwrap();
        let mut request = json!({"protocol": 2, "op": "fetch", "source": "jira", "cursor": null, "state_dir": state.path(), "config": jira.config(json!({}))});
        request["secrets"] = secrets.clone();
        let run = send(&request, &[], &[]);
        assert!(!run.success, "{secrets}");
        assert!(
            run.stderr.contains("the request is not valid: ") && run.stderr.contains("secret"),
            "{secrets}: {}",
            run.stderr
        );
        assert!(
            !run.stderr.contains(TOKEN) && !run.stderr.contains("616161"),
            "{}",
            run.stderr
        );
        assert!(run.records.is_empty(), "{}", run.stdout);
    }
    assert!(jira.requests().is_empty());
}

#[test]
fn a_token_a_header_cannot_carry_fails_before_any_request() {
    for (token, says) in [
        ("pat-tokén", "holds a character a header cannot carry"),
        ("pat\u{7f}x", "holds a character a header cannot carry"),
        ("pat\u{1}x", "holds a character a header cannot carry"),
        ("pat x", "holds whitespace; a token is one word"),
        ("pat\tx", "holds whitespace; a token is one word"),
        (
            "Bearer pat-x",
            "starts with the word Bearer; give the token alone",
        ),
    ] {
        let jira = FakeJira::start();
        let run = plugin(
            "fetch",
            &jira.config(json!({})),
            &Value::Null,
            &[(TOKEN_ENV, token)],
            &[],
            &[],
        );
        assert!(!run.success, "{token:?}");
        assert!(
            run.stderr
                .contains(&format!("the token in {TOKEN_ENV} {says}")),
            "{token:?}: {}",
            run.stderr
        );
        assert!(!run.stdout.contains(token) && !run.stderr.contains(token));
        assert!(jira.requests().is_empty(), "{token:?}");
    }
}

#[test]
fn describe_and_annotate_need_no_server_no_token_and_no_ca_file() {
    let jira = FakeJira::start();
    let config =
        jira.config(json!({"ca_file": "/nonexistent/example-root.crt", "restrictions": ["corp"]}));
    let run = plugin("describe", &config, &Value::Null, &[], &[], &[]);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.records,
        [json!({
            "protocol": 2, "name": "jira", "kind": "issue", "restrictions": ["corp"],
            "capabilities": {"incremental": true, "deletes": false, "attachments": false, "discard": false, "annotate": true, "read": false},
            "annotator": "jira-1",
        })]
    );

    let stored = |id: &str| json!({"type": "item", "id": id, "container": {"id": "1"}, "sender": {"name": "Ada Example"}, "ts": "2026-12-01T03:00:20.000+00:00", "text": "x"});
    let items = [stored("i:1"), stored("c:2"), stored("h:3")];
    let run = plugin("annotate", &config, &Value::Null, &[], &[], &items);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.records,
        [
            json!({"type": "category", "id": "i:1", "category": "auto/ticket"}),
            json!({"type": "category", "id": "c:2"}),
            json!({"type": "category", "id": "h:3", "category": "auto/ticket"}),
            json!({"type": "done"}),
        ]
    );
    assert!(jira.requests().is_empty());
}

#[test]
fn a_bad_configuration_or_cursor_fails_before_any_request() {
    let jira = FakeJira::start();
    for (op, config) in [
        ("describe", jira.config(json!({"overlap_seconds": 60}))),
        (
            "describe",
            jira.config(json!({"restrictions": ["Corp Only"]})),
        ),
        (
            "fetch",
            jira.config(json!({"jql": "project = DEMO ORDER BY key"})),
        ),
    ] {
        let run = plugin(op, &config, &Value::Null, &[(TOKEN_ENV, TOKEN)], &[], &[]);
        assert!(!run.success, "{op}");
        assert!(
            run.stderr.contains("[source.config] is not valid"),
            "{}",
            run.stderr
        );
    }
    let run = fetch(&jira.config(json!({})), &json!({"v": 9}));
    assert!(!run.success);
    assert!(run.stderr.contains("--full"), "{}", run.stderr);
    let run = plugin(
        "attachment",
        &jira.config(json!({})),
        &Value::Null,
        &[],
        &[],
        &[],
    );
    assert!(!run.success);
    assert!(jira.requests().is_empty());
}

#[test]
fn the_next_run_reads_from_the_index_lag_before_its_cursor_and_an_edit_keeps_its_id() {
    let jira = FakeJira::start();
    jira.add(moved_issue());
    let config = jira.config(json!({}));
    let first = fetch(&config, &Value::Null);
    assert!(first.success, "{}", first.stderr);
    jira.set(|state| {
        let edited = &mut state.issues[0];
        edited.comments[0]["body"] = json!("Reproduced on 10.3 too");
        edited.updated = NOW - 1000;
    });
    let second = fetch(&config, &first.last_cursor());
    assert!(second.success, "{}", second.stderr);
    let searches = jira.searches();
    assert_eq!(
        searches[1].jql(),
        format!(
            "(project = DEMO) AND updated >= {} AND updated < {NOW}{ORDER}",
            NOW - 900_000
        )
    );
    assert_eq!(second.item("c:20001")["text"], "Reproduced on 10.3 too");
    assert_eq!(
        second.item("i:10001")["text"],
        first.item("i:10001")["text"]
    );
    assert_eq!(second.cursors(), [NOW]);

    let before = searches.len();
    let third = fetch(
        &jira.config(json!({"index_lag_seconds": 60})),
        &first.last_cursor(),
    );
    assert!(third.success, "{}", third.stderr);
    assert_eq!(
        jira.searches()[before].jql(),
        format!(
            "(project = DEMO) AND updated >= {} AND updated < {NOW}{ORDER}",
            NOW - 60_000
        )
    );
}

#[test]
fn a_cursor_of_another_jql_starts_over() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    let cursor = json!({"v": 1, "scope": "0123456789abcdef", "since": NOW});
    let run = fetch(&jira.config(json!({})), &cursor);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["i:1"]);
    assert_eq!(jira.searches()[0].bounds(), (None, NOW));
    assert!(
        run.logs()
            .iter()
            .any(|log| log.contains("another base_url or jql"))
    );
}

#[test]
fn more_issues_in_one_second_than_a_page_are_read_by_offset() {
    let jira = FakeJira::start();
    for id in 1..=5 {
        jira.add(issue(id, T));
    }
    let run = fetch(&jira.config(json!({"page_size": 2})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let searches: Vec<((Option<i64>, i64), u32)> = jira
        .searches()
        .iter()
        .map(|search| (search.bounds(), search.start_at()))
        .collect();
    assert_eq!(
        searches,
        [
            ((None, NOW), 0),
            ((Some(T), T + 1000), 0),
            ((Some(T), T + 1000), 2),
            ((Some(T), T + 1000), 4),
            ((Some(T + 1000), NOW), 0),
        ]
    );
    assert_eq!(run.ids(), ["i:1", "i:2", "i:3", "i:4", "i:5"]);
    assert_eq!(run.cursors(), [T, T, T, T + 1000, NOW]);
}

#[test]
fn an_issue_leaving_its_second_while_it_is_read_restarts_that_second() {
    let jira = FakeJira::start();
    for id in 1..=5 {
        jira.add(issue(id, T));
    }
    jira.after_search(|request, issues| {
        if request.bounds() == (Some(T), T + 1000)
            && request.start_at() == 0
            && issues[1].updated == T
        {
            issues[1].updated = T + 60_000;
        }
    });
    let run = fetch(&jira.config(json!({"page_size": 2})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let window: Vec<u32> = jira
        .searches()
        .iter()
        .filter(|search| search.bounds().1 == T + 1000)
        .map(|search| search.start_at())
        .collect();
    assert_eq!(window, [0, 2, 0, 2]);
    for id in ["i:1", "i:2", "i:3", "i:4", "i:5"] {
        assert!(run.ids().contains(&id), "{id}");
    }
}

#[test]
fn a_server_that_caps_the_page_lower_is_followed() {
    let jira = FakeJira::start();
    for id in 1..=7 {
        jira.add(issue(id, T + id as i64 * 1000));
    }
    jira.set(|state| state.cap = 2);
    let run = fetch(&jira.config(json!({"page_size": 5})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let mut ids = run.ids();
    ids.dedup();
    assert_eq!(ids, ["i:1", "i:2", "i:3", "i:4", "i:5", "i:6", "i:7"]);
    assert!(jira.searches().len() <= 7);
}

#[test]
fn comments_beyond_the_search_answer_are_paged() {
    let jira = FakeJira::start();
    let mut many = issue(1, T);
    for id in 1..=5 {
        many = many.comment(
            id,
            Some(user("bob", "Bob Example")),
            &format!("comment {id}"),
            T - 10_000 + id as i64 * 1000,
        );
    }
    jira.add(many);
    jira.set(|state| {
        state.embed = 2;
        state.comment_page = 2;
    });
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let pages: Vec<(String, u32)> = jira
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/comment"))
        .map(|r| (r.path.clone(), r.start_at()))
        .collect();
    assert_eq!(
        pages,
        [0, 2, 4].map(|at| ("/rest/api/2/issue/1/comment".to_string(), at))
    );
    assert_eq!(run.ids(), ["i:1", "c:1", "c:2", "c:3", "c:4", "c:5"]);
}

#[test]
fn comments_of_an_issue_deleted_or_hidden_since_the_search_are_kept_as_read() {
    for status in [404, 403] {
        let jira = FakeJira::start();
        jira.set(|state| state.embed = 1);
        jira.add(issue(1, T).comment(1, None, "first", T - 3000).comment(
            2,
            None,
            "second",
            T - 2000,
        ));
        jira.add(issue(2, T + 1000));
        let gone = json!({"errorMessages": ["Issue Does Not Exist"], "errors": {}});
        jira.reply("/rest/api/2/issue/1/comment", status, "", &gone.to_string());
        let run = fetch(&jira.config(json!({})), &Value::Null);
        assert!(run.success, "{status}: {}", run.stderr);
        assert_eq!(run.ids(), ["i:1", "c:1", "i:2"], "{status}");
        assert!(
            run.logs()
                .iter()
                .any(|log| log.contains("issue 1") && log.contains("gone")),
            "{status}: {:?}",
            run.logs()
        );
    }
}

#[test]
fn an_issue_that_cannot_be_read_is_left_out_and_the_run_goes_on() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    jira.add(FakeIssue {
        description: Some("cut in the middle of @@".to_string()),
        ..issue(2, T + 1000)
    });
    jira.add(issue(3, T + 2000));
    // Half of a surrogate pair, which no JSON string may hold.
    jira.set(|state| state.rewrite = Some(("@@".to_string(), "\\ud83d".to_string())));
    let config = jira.config(json!({}));
    let run = fetch(&config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["i:1", "i:3"]);
    let warning = json!({
        "type": "log", "level": "warn",
        "msg": "issue DEMO-2 (id 2) cannot be read and is left out: fields.description holds text that is not valid JSON",
    });
    assert!(run.records.contains(&warning), "{:?}", run.logs());
    assert_eq!(run.cursors(), [NOW]);
    assert_eq!(run.records.last().unwrap(), &json!({"type": "done"}));

    let next = fetch(&config, &run.last_cursor());
    assert!(next.success, "{}", next.stderr);
    assert_eq!(next.cursors(), [NOW]);
}

#[test]
fn a_rate_limit_is_waited_out() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    jira.reply("/rest/api/2/search", 429, "Retry-After: 0\r\n", "{}");
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(jira.searches().len(), 2);
    assert!(run.logs().iter().any(|log| log.contains("limits the rate")));
    assert_eq!(run.ids(), ["i:1"]);
}

#[test]
fn a_503_with_a_dated_retry_after_is_waited_out_as_a_rate_limit() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    // The fake's own Date: a wait of 0 s, in the asctime form.
    jira.reply(
        "/rest/api/2/search",
        503,
        "Retry-After: Tue Dec  1 04:00:20 2026\r\n",
        "{}",
    );
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(jira.searches().len(), 2);
    assert!(
        run.logs()
            .iter()
            .any(|log| log.contains("limits the rate; waiting 0 s")),
        "{:?}",
        run.logs()
    );
}

/// A maintenance page of a gateway in EUC-KR, which is no UTF-8.
const EUC_KR_PAGE: &[u8] = b"<html>\xbc\xad\xba\xf1\xbd\xba \xc1\xa1\xb0\xcb \xc1\xdf</html>";
const EUC_KR_HTML: &str = "Content-Type: text/html; charset=euc-kr\r\n";

#[test]
fn a_503_whose_page_is_not_utf8_is_tried_again() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    jira.reply("/rest/api/2/search", 503, EUC_KR_HTML, EUC_KR_PAGE);
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(jira.searches().len(), 2);
    assert!(
        run.logs()
            .iter()
            .any(|log| log.contains("the server answered 503; trying again in 1 s")),
        "{:?}",
        run.logs()
    );
    assert_eq!(run.ids(), ["i:1"]);
}

#[test]
fn a_429_whose_page_is_not_utf8_is_waited_out() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    let headers = format!("Retry-After: 0\r\n{EUC_KR_HTML}");
    jira.reply("/rest/api/2/search", 429, &headers, EUC_KR_PAGE);
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(jira.searches().len(), 2);
    assert!(
        run.logs()
            .iter()
            .any(|log| log.contains("limits the rate; waiting 0 s")),
        "{:?}",
        run.logs()
    );
}

#[test]
fn a_401_whose_page_is_not_utf8_names_the_token_variable() {
    let jira = FakeJira::start();
    jira.reply("/rest/api/2/serverInfo", 401, EUC_KR_HTML, EUC_KR_PAGE);
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(!run.success);
    assert!(
        run.stderr
            .contains(&format!("401: the server refused the token in {TOKEN_ENV}")),
        "{}",
        run.stderr
    );
    assert_eq!(jira.requests().len(), 1);

    let jira = FakeJira::start();
    jira.reply("/rest/api/2/serverInfo", 401, EUC_KR_HTML, EUC_KR_PAGE);
    let mut config = jira.config(json!({}));
    config.as_object_mut().unwrap().remove("token_env");
    let run = plugin("fetch", &config, &Value::Null, &[], &[], &[]);
    assert!(!run.success);
    assert!(
        run.stderr
            .contains("401: the server wants a token; set token_env"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_proxy_in_the_environment_is_not_used_for_a_loopback_server() {
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    let closed = "http://127.0.0.1:1";
    let config = jira.config(json!({}));
    let secrets = [(TOKEN_ENV, TOKEN)];
    let env = [
        ("ALL_PROXY", closed),
        ("HTTPS_PROXY", closed),
        ("HTTP_PROXY", closed),
        ("http_proxy", closed),
    ];
    let run = plugin("fetch", &config, &Value::Null, &secrets, &env, &[]);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["i:1"]);

    let env = [("ALL_PROXY", "socks5h://127.0.0.1:1")];
    let run = plugin("fetch", &config, &Value::Null, &secrets, &env, &[]);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["i:1"]);
}

/// A proxy on a loopback port that answers the nth `CONNECT` with the nth status and closes, or
/// closes without an answer when that status is 0. After a 200 it reads the first TLS record of
/// the client whole and writes `plain`. Its address with a user and a password, and the `CONNECT`
/// lines it got.
fn fake_proxy(statuses: Vec<u16>, plain: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://ada-example:s3cr3t@{}",
        listener.local_addr().unwrap()
    );
    let connects = Arc::new(Mutex::new(vec![]));
    let record = connects.clone();
    std::thread::spawn(move || {
        for status in statuses {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            record.lock().unwrap().push(first.trim_end().to_string());
            if status == 0 {
                continue;
            }
            let answer = format!("HTTP/1.1 {status} X\r\n\r\n");
            reader.get_mut().write_all(answer.as_bytes()).unwrap();
            if status == 200 {
                let mut head = [0; 5];
                reader.read_exact(&mut head).unwrap();
                let mut hello = vec![0; usize::from(u16::from_be_bytes([head[3], head[4]]))];
                reader.read_exact(&mut hello).unwrap();
                reader.get_mut().write_all(plain.as_bytes()).unwrap();
            }
        }
    });
    (url, connects)
}

/// A fetch of `https://jira.example.com` through `proxy`. No name is looked up: the proxy gets
/// the host as it is written.
fn fetch_through(proxy: &str) -> common::Run {
    let config = json!({"base_url": "https://jira.example.com", "jql": "project = DEMO", "token_env": TOKEN_ENV});
    let env = [("ALL_PROXY", proxy)];
    plugin(
        "fetch",
        &config,
        &Value::Null,
        &[(TOKEN_ENV, TOKEN)],
        &env,
        &[],
    )
}

#[test]
fn the_proxy_is_that_of_the_first_proxy_variable_that_holds_an_address() {
    let config = json!({"base_url": "https://jira.example.com", "jql": "project = DEMO", "token_env": TOKEN_ENV});
    for (at, first) in PROXY_VARIABLES.iter().enumerate() {
        let (taken, connects) = fake_proxy(vec![403], "");
        let (passed, unused) = fake_proxy(vec![403], "");
        // The variables before `first` hold no address and the ones after it another proxy.
        // `first` is set last: where names differ by case only, as `ALL_PROXY` and `all_proxy`
        // on Windows, the two are one variable, which then holds the address of `first`.
        let mut env: Vec<_> = PROXY_VARIABLES[..at]
            .iter()
            .map(|name| (*name, ""))
            .collect();
        let after = PROXY_VARIABLES[at + 1..].iter();
        env.extend(after.map(|name| (*name, passed.as_str())));
        env.push((first, taken.as_str()));
        let run = plugin(
            "fetch",
            &config,
            &Value::Null,
            &[(TOKEN_ENV, TOKEN)],
            &env,
            &[],
        );
        assert!(!run.success, "{first}");
        assert!(
            run.stderr
                .contains("refused the connection to the host of base_url (403)"),
            "{first}: {}",
            run.stderr
        );
        assert_eq!(
            *connects.lock().unwrap(),
            ["CONNECT jira.example.com:443 HTTP/1.1"],
            "{first}"
        );
        assert_eq!(*unused.lock().unwrap(), [""; 0], "{first}");
    }
}

#[test]
fn a_no_proxy_entry_with_a_port_or_after_a_comma_and_a_space_excepts_no_host() {
    let config = json!({"base_url": "https://jira.example.com", "jql": "project = DEMO", "token_env": TOKEN_ENV});
    let (proxy, connects) = fake_proxy(vec![403], "");
    let env = [
        ("ALL_PROXY", proxy.as_str()),
        ("NO_PROXY", "jira.example.com:443, jira.example.com"),
    ];
    let run = plugin(
        "fetch",
        &config,
        &Value::Null,
        &[(TOKEN_ENV, TOKEN)],
        &env,
        &[],
    );
    assert!(!run.success);
    assert_eq!(
        *connects.lock().unwrap(),
        ["CONNECT jira.example.com:443 HTTP/1.1"]
    );
}

#[test]
fn a_proxy_that_fails_is_tried_again_and_one_that_wants_credentials_is_named() {
    let (proxy, connects) = fake_proxy(vec![502, 407], "");
    let run = fetch_through(&proxy);
    assert!(!run.success);
    assert_eq!(
        *connects.lock().unwrap(),
        ["CONNECT jira.example.com:443 HTTP/1.1"; 2]
    );
    assert_eq!(
        run.logs()[0],
        "GET /rest/api/2/serverInfo: the proxy that the environment names answered 502 to CONNECT; trying again in 1 s"
    );
    assert!(
        run.stderr.contains(
            "the proxy that the environment names wants credentials (407); they go in the proxy's address in the environment"
        ),
        "{}",
        run.stderr
    );
    for output in [&run.stdout, &run.stderr] {
        assert!(
            !output.contains("s3cr3t") && !output.contains(TOKEN),
            "{output}"
        );
    }
}

#[test]
fn a_proxy_that_closes_without_an_answer_is_tried_again() {
    let (proxy, connects) = fake_proxy(vec![0, 407], "");
    let run = fetch_through(&proxy);
    assert!(!run.success);
    assert_eq!(connects.lock().unwrap().len(), 2);
    assert_eq!(
        run.logs()[0],
        "GET /rest/api/2/serverInfo: CONNECT proxy failed: proxy server did not respond, through the proxy that the environment names; trying again in 1 s"
    );
    assert!(
        run.stderr.contains("wants credentials (407)"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_proxy_that_refuses_the_host_is_named() {
    let (proxy, connects) = fake_proxy(vec![403], "");
    let run = fetch_through(&proxy);
    assert!(!run.success);
    assert_eq!(connects.lock().unwrap().len(), 1);
    assert!(
        run.stderr.contains(
            "the proxy that the environment names refused the connection to the host of base_url (403)"
        ),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("s3cr3t"), "{}", run.stderr);
}

#[test]
fn an_answer_that_is_not_tls_through_a_proxy_does_not_blame_base_url() {
    let plain = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
    let (proxy, _) = fake_proxy(vec![200], plain);
    let run = fetch_through(&proxy);
    assert!(!run.success);
    assert!(
        run.stderr.contains(
            "the peer behind the proxy that the environment names did not answer with TLS"
        ),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("is base_url"), "{}", run.stderr);
    assert!(!run.stderr.contains("s3cr3t"), "{}", run.stderr);
}

#[test]
fn an_https_proxy_that_answers_with_plain_http_is_named() {
    // A proxy that speaks plain HTTP, written with an https address. Behind it, only a server
    // with an https address speaks TLS too and may be the one that did not.
    for (base_url, says) in [
        (
            "http://jira.example.com",
            "; the proxy did not answer with TLS: is the proxy's address an http address?",
        ),
        (
            "https://jira.example.com",
            "; the proxy or the server behind it did not answer with TLS: is the proxy's address or base_url an http address?",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!(
            "https://ada-example:s3cr3t@{}",
            listener.local_addr().unwrap()
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = [0; 5];
            stream.read_exact(&mut head).unwrap();
            let mut hello = vec![0; usize::from(u16::from_be_bytes([head[3], head[4]]))];
            stream.read_exact(&mut hello).unwrap();
            stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let config = json!({"base_url": base_url, "jql": "project = DEMO"});
        let env = [("ALL_PROXY", proxy.as_str())];
        let run = plugin("fetch", &config, &Value::Null, &[], &env, &[]);
        server.join().unwrap();
        assert!(!run.success, "{base_url}");
        assert!(
            run.stderr.trim_end().ends_with(says),
            "{base_url}: {}",
            run.stderr
        );
        assert!(!run.stderr.contains("s3cr3t"), "{}", run.stderr);
    }
}

#[test]
fn a_socks_proxy_in_the_environment_fails_the_run() {
    let config = json!({"base_url": "https://jira.example.com", "jql": "project = DEMO"});
    for scheme in ["socks4", "socks4a", "socks5", "socks5h"] {
        let proxy = format!("{scheme}://ada-example:s3cr3t@127.0.0.1:1");
        let run = plugin(
            "fetch",
            &config,
            &Value::Null,
            &[],
            &[("ALL_PROXY", &proxy)],
            &[],
        );
        assert!(!run.success, "{scheme}");
        assert!(
            run.stderr.contains(
                "the proxy that the environment names is a SOCKS proxy; this plugin speaks through http:// and https:// proxies only"
            ),
            "{scheme}: {}",
            run.stderr
        );
        assert!(!run.stderr.contains("s3cr3t"), "{}", run.stderr);
        assert!(run.records.is_empty(), "{scheme}: {}", run.stdout);
    }
}

#[test]
fn an_answer_that_is_not_jiras_json_fails() {
    let jira = FakeJira::start();
    jira.reply(
        "/rest/api/2/serverInfo",
        200,
        "Content-Type: text/html\r\n",
        "<html>Please log in</html>",
    );
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(!run.success);
    assert!(run.stderr.contains("not Jira's JSON"), "{}", run.stderr);
    assert!(!run.stderr.contains("Please log in"));
}

#[test]
fn a_login_page_that_is_not_utf8_is_named_a_login_page() {
    for kind in ["text/html; charset=euc-kr", "application/xhtml+xml"] {
        let jira = FakeJira::start();
        jira.reply(
            "/rest/api/2/serverInfo",
            200,
            &format!("Content-Type: {kind}\r\n"),
            EUC_KR_PAGE,
        );
        let run = fetch(&jira.config(json!({})), &Value::Null);
        assert!(!run.success, "{kind}");
        assert!(
            run.stderr.contains(&format!(
                "the answer is not Jira's JSON (content-type {kind}); base_url may lead to a login page or a proxy"
            )),
            "{kind}: {}",
            run.stderr
        );
        assert_eq!(jira.requests().len(), 1, "{kind}");
    }
}

#[test]
fn a_jql_error_shows_the_servers_message() {
    let jira = FakeJira::start();
    let error = json!({"errorMessages": ["The value 'NOPE' does not exist for the field 'project'."], "errors": {}});
    jira.reply("/rest/api/2/search", 400, "", &error.to_string());
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(!run.success);
    assert!(
        run.stderr.contains("The value 'NOPE' does not exist"),
        "{}",
        run.stderr
    );
}

#[test]
fn control_characters_of_a_servers_text_reach_neither_stderr_nor_a_log_record() {
    let jira = FakeJira::start();
    let info = json!({"version": "10.3\u{1b}[31m.26", "deploymentType": "Server\r\n"});
    jira.reply("/rest/api/2/serverInfo", 200, "", &info.to_string());
    // A title for the terminal, a color, and a line that looks like one of the log.
    let error = json!({"errorMessages": ["\u{1b}]0;title\u{7}\u{1b}[31mFAKE\u{1b}[0m\n2026-12-06T00:00:00Z msgarc-plugin-jira: a forged line\u{2028}and another"], "errors": {}});
    jira.reply("/rest/api/2/search", 400, "", &error.to_string());
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(!run.success);
    assert_eq!(run.logs()[0], "Jira 10.3 [31m.26 (Server  )");
    let message = run.stderr.strip_suffix('\n').unwrap_or(&run.stderr);
    assert!(
        message.ends_with(
            "400:  ]0;title  [31mFAKE [0m 2026-12-06T00:00:00Z msgarc-plugin-jira: a forged line and another"
        ),
        "{message:?}"
    );
    assert!(
        !message.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
        "{message:?}"
    );
}

#[test]
fn a_run_ends_at_jiras_server_time_rather_than_the_date_of_the_answer() {
    // A proxy in front of Jira writes `Date` by a clock 30 minutes ahead of Jira's.
    let jira = FakeJira::start();
    jira.add(issue(1, T));
    jira.add(issue(2, NOW - 600_000));
    let server_time = NOW - 1_800_000;
    let info = json!({"version": "10.3.26", "deploymentType": "Server", "serverTime": jira_time(server_time + 789)});
    jira.reply("/rest/api/2/serverInfo", 200, "", &info.to_string());
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(jira.searches()[0].bounds(), (None, server_time));
    assert_eq!(run.ids(), ["i:1"]);
    assert_eq!(run.cursors(), [server_time]);
}

#[test]
fn jira_cloud_fails_before_any_search() {
    for deployment in ["Cloud", "cloud", "CLOUD"] {
        let jira = FakeJira::start();
        jira.add(issue(1, T));
        let info = json!({"version": "1001.0.0-SNAPSHOT", "deploymentType": deployment});
        jira.reply("/rest/api/2/serverInfo", 200, "", &info.to_string());
        let run = fetch(&jira.config(json!({})), &Value::Null);
        assert!(!run.success, "{deployment}");
        assert!(
            run.stderr
                .contains("Jira Cloud is not supported; this plugin reads Jira Data Center"),
            "{deployment}: {}",
            run.stderr
        );
        assert!(jira.searches().is_empty(), "{deployment}");
        assert!(run.ids().is_empty() && run.cursors().is_empty());
    }
}

#[test]
fn a_server_answer_without_date_fails() {
    let jira = FakeJira::start();
    jira.set(|state| state.date = false);
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert!(!run.success);
    assert!(run.stderr.contains("Date"), "{}", run.stderr);
    assert!(jira.searches().is_empty());
}

#[test]
fn times_are_written_in_rfc3339() {
    assert_eq!(jira_time(T), "2026-12-01T03:00:20.000+0000");
    let jira = FakeJira::start();
    jira.add(issue(1, T).comment(2, None, "x", T - 1500));
    let run = fetch(&jira.config(json!({})), &Value::Null);
    assert_eq!(run.item("c:2")["ts"], "2026-12-01T03:00:18.500+00:00");
}

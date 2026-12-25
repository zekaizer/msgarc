use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::*;

pub(crate) fn user(key: &str, name: &str) -> Value {
    json!({"key": key, "name": key, "displayName": name, "emailAddress": format!("{key}@example.com")})
}

/// A search answer of one issue, as Jira DC 10 writes it.
pub(crate) fn search_answer() -> Value {
    json!({
        "startAt": 0, "maxResults": 100, "total": 1,
        "issues": [{
            "id": "10001", "key": "OPS-7", "self": "https://jira.example.com/rest/api/2/issue/10001",
            "fields": {
                "summary": "Login page returns 500",
                "description": "Steps:\n* open /login",
                "creator": user("ada", "Ada Example"),
                "created": "2026-11-02T09:15:04.000+0000",
                "updated": "2026-11-03T10:05:00.000+0900",
                "security": {"id": "10100", "name": "Internal", "description": "staff"},
                "comment": {"startAt": 0, "maxResults": 1000, "total": 3, "comments": [
                    {"id": "20002", "author": user("bob", "Bob Example"), "body": "second",
                     "created": "2026-11-02T11:00:00.000+0000", "updated": "2026-11-02T11:00:00.000+0000",
                     "visibility": {"type": "role", "value": "Developers"}},
                    {"id": "20001", "body": "first, by nobody",
                     "created": "2026-11-02T10:00:00.000+0000", "updated": "2026-11-02T10:00:00.000+0000"}
                ]}
            },
            "changelog": {"startAt": 0, "maxResults": 2, "total": 2, "histories": [
                {"id": "30002", "author": user("bob", "Bob Example"), "created": "2026-11-02T10:05:00.000+0000",
                 "items": [{"field": "status", "fieldtype": "jira", "from": "1", "fromString": "Open", "to": "3", "toString": "In Progress"}]},
                {"id": "30001", "author": user("ada", "Ada Example"), "created": "2026-11-02T09:20:00.000+0000",
                 "items": [
                    {"field": "Key", "fieldtype": "jira", "from": null, "fromString": "DEMO-3", "to": null, "toString": "OPS-7"},
                    {"field": "Severity", "fieldtype": "custom", "fromString": null, "toString": "High"}
                 ]}
            ]}
        }]
    })
}

#[test]
fn cut_server_text_turns_each_control_character_into_a_space() {
    for control in [
        '\0', '\u{1}', '\u{7}', '\u{8}', '\t', '\n', '\u{b}', '\u{c}', '\r', '\u{1b}', '\u{1f}',
        '\u{7f}', '\u{80}', '\u{85}', '\u{9b}', '\u{9f}', '\u{2028}', '\u{2029}',
    ] {
        assert_eq!(
            cut_server_text(&format!("a{control}b")),
            "a b",
            "{control:?}"
        );
    }
    let kept = "a b\u{a0}é 한글 😀 [31m";
    assert_eq!(cut_server_text(kept), kept);
    assert_eq!(
        cut_server_text("\u{1b}]0;title\u{7}\u{1b}[31mFAKE\u{1b}[0m\nnext line"),
        " ]0;title  [31mFAKE [0m next line"
    );
}

#[test]
fn a_jira_time_gives_milliseconds_and_rfc3339() {
    for (raw, ms, text) in [
        (
            "2026-12-01T03:00:20.000+0000",
            1_796_094_020_000,
            "2026-12-01T03:00:20.000+00:00",
        ),
        (
            "2026-12-01T12:00:20.000+0900",
            1_796_094_020_000,
            "2026-12-01T12:00:20.000+09:00",
        ),
        (
            "2026-11-30T23:30:20.123-0330",
            1_796_094_020_123,
            "2026-11-30T23:30:20.123-03:30",
        ),
        (
            "2026-12-01T03:00:20Z",
            1_796_094_020_000,
            "2026-12-01T03:00:20Z",
        ),
        (
            "2026-12-01T03:00:20.000+00:00",
            1_796_094_020_000,
            "2026-12-01T03:00:20.000+00:00",
        ),
    ] {
        let stamp = Stamp::parse(raw).unwrap();
        assert_eq!(stamp.ms, Ms(ms), "{raw}");
        assert_eq!(stamp.text, text, "{raw}");
        let host: jiff::Timestamp = stamp.text.parse().unwrap();
        assert_eq!(host.as_millisecond(), ms, "{raw}");
    }
    for raw in ["", "yesterday", "2026-12-01T03:00:20", "2026-12-01"] {
        assert!(Stamp::parse(raw).is_err(), "{raw}");
    }
}

#[test]
fn a_search_answer_becomes_issues() {
    let page = parse_search(&search_answer().to_string()).unwrap();
    assert_eq!(page.total, 1);
    let [issue] = page.issues.as_slice() else {
        panic!("{page:?}")
    };
    assert_eq!(issue.id, IssueId(10001));
    assert_eq!(issue.key, "OPS-7");
    assert_eq!(issue.summary, "Login page returns 500");
    assert_eq!(issue.description.as_deref(), Some("Steps:\n* open /login"));
    assert_eq!(issue.created.text, "2026-11-02T09:15:04.000+00:00");
    assert_eq!(
        issue.updated.ms,
        Stamp::parse("2026-11-03T01:05:00Z").unwrap().ms
    );
    assert_eq!(
        issue.creator,
        Some(Person {
            key: "ada".to_string(),
            name: "Ada Example".to_string()
        })
    );
    assert_eq!(
        issue.security,
        Some(Named {
            id: "10100".to_string(),
            name: "Internal".to_string()
        })
    );
    assert_eq!(issue.comments.total, 3);
    let comments: Vec<u64> = issue.comments.list.iter().map(|c| c.id).collect();
    assert_eq!(comments, [20001, 20002]);
    assert_eq!(issue.comments.list[0].author, None);
    assert_eq!(
        issue.comments.list[1].visibility,
        Some(Visibility {
            kind: "role".to_string(),
            value: "Developers".to_string()
        })
    );
    let histories: Vec<u64> = issue.history.iter().map(|h| h.id).collect();
    assert_eq!(histories, [30001, 30002]);
    assert_eq!(
        issue.history[0].changes,
        [
            Change {
                field: "Key".to_string(),
                custom: false,
                from: Some("DEMO-3".to_string()),
                to: Some("OPS-7".to_string())
            },
            Change {
                field: "Severity".to_string(),
                custom: true,
                from: None,
                to: Some("High".to_string())
            },
        ]
    );
    assert_eq!(issue.history_missing, 0);
}

#[test]
fn missing_parts_have_their_meaning() {
    let mut answer = search_answer();
    let issue = &mut answer["issues"][0];
    issue["fields"]["description"] = Value::Null;
    issue["fields"].as_object_mut().unwrap().remove("creator");
    issue["fields"].as_object_mut().unwrap().remove("security");
    issue["fields"].as_object_mut().unwrap().remove("comment");
    issue["changelog"]["total"] = json!(5);
    issue["fields"]["summary"] = json!("");
    let page = parse_search(&answer.to_string()).unwrap();
    let issue = &page.issues[0];
    assert_eq!(issue.description, None);
    assert_eq!(issue.creator, None);
    assert_eq!(issue.security, None);
    assert_eq!(issue.comments, Comments::default());
    assert_eq!(issue.history_missing, 3);
}

#[test]
fn an_issue_without_its_changelog_fails() {
    let mut answer = search_answer();
    answer["issues"][0]
        .as_object_mut()
        .unwrap()
        .remove("changelog");
    let error = parse_search(&answer.to_string()).unwrap_err();
    assert_eq!(
        error,
        "the answer lacks the changelog of issue OPS-7 (id 10001)"
    );
}

#[test]
fn a_user_is_named_by_what_jira_gives() {
    let creator = |user: Value| {
        let mut answer = search_answer();
        answer["issues"][0]["fields"]["creator"] = user;
        parse_search(&answer.to_string()).unwrap().issues[0]
            .creator
            .clone()
    };
    let person = |key: &str, name: &str| {
        Some(Person {
            key: key.to_string(),
            name: name.to_string(),
        })
    };
    assert_eq!(
        creator(json!({"name": "ada", "displayName": "Ada Example"})),
        person("ada", "Ada Example")
    );
    assert_eq!(
        creator(json!({"key": "JIRAUSER10100", "name": "ada"})),
        person("JIRAUSER10100", "ada")
    );
    assert_eq!(
        creator(json!({"key": "JIRAUSER10100"})),
        person("JIRAUSER10100", "JIRAUSER10100")
    );
    assert_eq!(creator(json!({"displayName": "Ada Example"})), None);
}

/// The page of a search answer of three issues: OPS-7, then DEMO-8 of id 10002 as `damage`
/// leaves it, then DEMO-9. `rewrite` replaces a text of the answer as sent, for what a JSON
/// value cannot hold.
fn page_with_a_damaged_issue(
    damage: impl FnOnce(&mut Value),
    rewrite: Option<(&str, &str)>,
) -> Page {
    let mut answer = search_answer();
    let whole = answer["issues"][0].clone();
    let mut damaged = whole.clone();
    damaged["id"] = json!("10002");
    damaged["key"] = json!("DEMO-8");
    damaged["fields"]["summary"] = json!("SECRET-SUMMARY");
    damage(&mut damaged);
    let mut last = whole.clone();
    last["id"] = json!("10003");
    last["key"] = json!("DEMO-9");
    answer["issues"] = json!([whole, damaged, last]);
    answer["total"] = json!(3);
    let mut body = answer.to_string();
    if let Some((from, to)) = rewrite {
        assert!(body.contains(from));
        body = body.replace(from, to);
    }
    parse_search(&body).unwrap_or_else(|error| panic!("the whole page fails: {error}"))
}

fn drop_member(of: &mut Value, name: &str) {
    of.as_object_mut().unwrap().remove(name);
}

#[test]
fn an_issue_that_cannot_be_read_is_left_out_and_named_without_its_content() {
    type Damage = fn(&mut Value);
    let cases: [(&str, Damage, &str, &str); 12] = [
        (
            "updated is missing",
            |issue| drop_member(&mut issue["fields"], "updated"),
            "issue DEMO-8 (id 10002)",
            "fields.updated is missing",
        ),
        (
            "updated is a number",
            |issue| issue["fields"]["updated"] = json!(1_796_094_020_000_i64),
            "issue DEMO-8 (id 10002)",
            "fields.updated is not of the form Jira sends",
        ),
        (
            "updated is no time",
            |issue| issue["fields"]["updated"] = json!("SECRET-TIME"),
            "issue DEMO-8 (id 10002)",
            "fields.updated is not a time",
        ),
        (
            "created is null",
            |issue| issue["fields"]["created"] = Value::Null,
            "issue DEMO-8 (id 10002)",
            "fields.created is missing",
        ),
        (
            "fields is null",
            |issue| issue["fields"] = Value::Null,
            "issue DEMO-8 (id 10002)",
            "fields is missing",
        ),
        (
            "the id is not digits",
            |issue| issue["id"] = json!("SECRET-ID"),
            "issue DEMO-8 ",
            "id is not a number",
        ),
        (
            "the id is a number",
            |issue| issue["id"] = json!(10002),
            "issue DEMO-8 ",
            "id is not of the form Jira sends",
        ),
        (
            "the key is missing",
            |issue| drop_member(issue, "key"),
            "the issue of id 10002 ",
            "key is missing",
        ),
        (
            "the issue is no object",
            |issue| *issue = json!("SECRET-ISSUE"),
            "issue 2 of the page ",
            "the issue is not of the form Jira sends",
        ),
        (
            "a comment has no time",
            |issue| issue["fields"]["comment"]["comments"][0]["created"] = json!("SECRET-TIME"),
            "issue DEMO-8 (id 10002)",
            "fields.comment holds a comment",
        ),
        (
            "a history has no number",
            |issue| issue["changelog"]["histories"][0]["id"] = json!("SECRET-ID"),
            "issue DEMO-8 (id 10002)",
            "changelog holds a history",
        ),
        (
            "the changelog is a number",
            |issue| issue["changelog"] = json!(5),
            "issue DEMO-8 (id 10002)",
            "changelog is not of the form Jira sends",
        ),
    ];
    for (case, damage, name, fault) in cases {
        let page = page_with_a_damaged_issue(damage, None);
        assert_eq!(page.total, 3, "{case}");
        let ids: Vec<u64> = page.issues.iter().map(|issue| issue.id.0).collect();
        assert_eq!(ids, [10001, 10003], "{case}");
        let [text] = page.left_out.as_slice() else {
            panic!("{case}: {:?}", page.left_out)
        };
        assert!(text.starts_with(name), "{case}: {text}");
        assert!(
            text.ends_with(&format!("cannot be read and is left out: {fault}"))
                || text.contains(&format!("cannot be read and is left out: {fault} ")),
            "{case}: {text}"
        );
        assert!(!text.contains("SECRET"), "{case}: {text}");
        assert_eq!(page.received(), 3, "{case}");
    }
}

#[test]
fn half_of_a_surrogate_pair_costs_one_issue_and_not_the_page() {
    // Jira cuts a text at a count of UTF-16 units, which can split a character.
    let lone = "\\ud83d";
    let page = page_with_a_damaged_issue(
        |issue| issue["fields"]["description"] = json!("SECRET-BODY @@"),
        Some(("@@", lone)),
    );
    assert_eq!(page.issues.len(), 2);
    assert_eq!(
        page.left_out,
        [
            "issue DEMO-8 (id 10002) cannot be read and is left out: fields.description holds text that is not valid JSON"
        ]
    );
    let page =
        page_with_a_damaged_issue(|issue| issue["key"] = json!("DEMO-@@"), Some(("@@", lone)));
    assert_eq!(page.issues.len(), 2);
    assert_eq!(
        page.left_out,
        [
            "the issue of id 10002 cannot be read and is left out: key holds text that is not valid JSON"
        ]
    );
}

#[test]
fn a_text_of_five_megabytes_in_an_answer_makes_no_long_message() {
    let huge = "K".repeat(5_000_000);
    let short = |message: &str| {
        assert!(message.len() < 800, "{} bytes", message.len());
        assert!(message.contains(&"K".repeat(200)) && !message.contains(&"K".repeat(301)));
    };

    let mut answer = search_answer();
    answer["issues"][0]["key"] = json!(huge);
    drop_member(&mut answer["issues"][0], "changelog");
    short(&parse_search(&answer.to_string()).unwrap_err());

    let page = page_with_a_damaged_issue(
        |issue| {
            issue["key"] = json!(huge);
            drop_member(&mut issue["fields"], "updated");
        },
        None,
    );
    short(&page.left_out[0]);

    let mut answer = search_answer();
    answer["total"] = json!(huge);
    short(&parse_search(&answer.to_string()).unwrap_err());

    let comments = json!({"total": 1, "comments": [{"id": "1", "created": huge}]});
    short(&parse_comments(&comments.to_string()).unwrap_err());
    let comments =
        json!({"total": 1, "comments": [{"id": huge, "created": "2026-11-02T11:00:00.000+0000"}]});
    short(&parse_comments(&comments.to_string()).unwrap_err());

    let info = json!({"version": "10.3.26", "serverTime": huge}).to_string();
    short(&parse_server_info(&info, None).unwrap_err());
    short(&parse_server_info(r#"{"version": "10.3.26"}"#, Some(&huge)).unwrap_err());
}

#[test]
fn an_answer_that_is_no_search_answer_fails() {
    assert!(parse_search("<html>login</html>").is_err());
    assert!(parse_search(r#"{"issues": []}"#).is_err());
    assert!(parse_search(r#"{"total": 1, "issues": {}}"#).is_err());
}

#[test]
fn a_comment_page_becomes_comments_and_adds_only_new_ones() {
    let mut issue = parse_search(&search_answer().to_string()).unwrap().issues[0].clone();
    let page = parse_comments(
        &json!({"startAt": 1, "maxResults": 1000, "total": 3, "comments": [
            {"id": "20002", "body": "second", "created": "2026-11-02T11:00:00.000+0000"},
            {"id": "20003", "author": user("cy", "Cy Example"), "body": "third", "created": "2026-11-02T09:00:00.000+0000"}
        ]})
        .to_string(),
    )
    .unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.comments.len(), 2);
    let ids = |issue: &Issue| -> Vec<u64> { issue.comments.list.iter().map(|c| c.id).collect() };
    issue.comments.absorb(page.clone());
    assert_eq!(ids(&issue), [20003, 20001, 20002]);
    issue.comments.absorb(page);
    assert_eq!(ids(&issue), [20003, 20001, 20002]);
}

#[test]
fn comments_of_overlapping_pages_are_kept_once_each_as_first_read_and_in_order() {
    // Two comments to each time, so that the id orders those of one time. Pages of 1,000
    // that overlap by 500, each in reverse and with one comment twice.
    const COUNT: u64 = 5_000;
    let comment = |id: u64, body: &str| Comment {
        id,
        author: None,
        body: body.to_string(),
        created: Stamp {
            ms: Ms(1_796_000_000_000 + (id * 7_919 % (COUNT / 2)) as i64 * 1000),
            text: String::new(),
        },
        visibility: None,
    };
    let mut comments = Comments::default();
    let mut read = BTreeSet::new();
    for start in (0..COUNT).step_by(500) {
        let mut page: Vec<Comment> = (start..(start + 1000).min(COUNT))
            .map(|id| comment(id, if read.insert(id) { "first" } else { "again" }))
            .collect();
        page.reverse();
        page.push(comment(start, "again"));
        comments.absorb(CommentPage {
            total: COUNT as u32,
            comments: page,
        });
    }
    assert_eq!(comments.total, COUNT as u32);
    let ids: Vec<u64> = comments.list.iter().map(|c| c.id).collect();
    assert_eq!(BTreeSet::from_iter(ids.clone()), (0..COUNT).collect());
    assert_eq!(ids.len(), COUNT as usize);
    assert!(comments.list.iter().all(|c| c.body == "first"));
    assert!(
        comments
            .list
            .windows(2)
            .all(|w| (w[0].created.ms, w[0].id) < (w[1].created.ms, w[1].id))
    );
}

#[test]
fn server_info_gives_the_version_and_the_servers_clock() {
    let body = json!({"version": "10.3.26", "deploymentType": "Server", "buildNumber": 10_030_026})
        .to_string();
    let info = parse_server_info(&body, Some("Tue, 01 Dec 2026 03:00:20 GMT")).unwrap();
    assert_eq!(info.version, "10.3.26");
    assert_eq!(info.deployment, "Server");
    assert_eq!(info.until, Ms(1_796_094_020_000));
    let error = parse_server_info(&body, None).unwrap_err();
    assert!(error.contains("Date"), "{error}");
    assert!(parse_server_info(&body, Some("tomorrow")).is_err());
    assert!(parse_server_info("[]", Some("Tue, 01 Dec 2026 03:00:20 GMT")).is_err());
}

#[test]
fn an_http_date_has_three_forms() {
    for text in [
        "Tue, 01 Dec 2026 03:00:20 GMT",
        "Tuesday, 01-Dec-26 03:00:20 GMT",
        "Tue Dec  1 03:00:20 2026",
    ] {
        let at = http_date(text).map(|at| at.as_millisecond());
        assert_eq!(at, Ok(1_796_094_020_000), "{text}");
        let info = parse_server_info(r#"{"version": "10.3.26"}"#, Some(text)).unwrap();
        assert_eq!(info.until, Ms(1_796_094_020_000), "{text}");
    }
    for text in [
        "",
        "tomorrow",
        "Tue, 01 Dec 2026 03:00:20",
        "Tuesday, 01-Dec-26 03:00:20",
        "Tue Dec 32 03:00:20 2026",
        "Tue Dec  1 03:00:20",
    ] {
        assert!(http_date(text).is_err(), "{text}");
    }
}

#[test]
fn server_time_wins_over_the_date_header() {
    // A proxy in front of Jira may write its own Date, by its own clock.
    let body = json!({"version": "10.3.26", "deploymentType": "Server",
        "serverTime": "2026-12-01T12:00:20.789+0900"})
    .to_string();
    for date in [Some("Tue, 01 Dec 2026 03:10:00 GMT"), None] {
        let info = parse_server_info(&body, date).unwrap();
        assert_eq!(info.until, Ms(1_796_094_020_000), "{date:?}");
    }
    let body = json!({"version": "10.3.26", "serverTime": "soon"}).to_string();
    let error = parse_server_info(&body, Some("Tue, 01 Dec 2026 03:00:20 GMT")).unwrap_err();
    assert!(error.contains("serverTime"), "{error}");
}

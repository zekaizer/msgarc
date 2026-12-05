//! What Jira answers, as domain types. The JSON is parsed here and nowhere else; later stages
//! trust these types.

use serde::Deserialize;

/// Milliseconds since the Unix epoch, the unit of `updated` in JQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Ms(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct IssueId(pub u64);

/// One Jira time: epoch milliseconds for the cursor and RFC 3339 text for `ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub ms: Ms,
    pub text: String,
}

impl Stamp {
    /// Accepts `Z`, `+hh:mm` and Jira's `+hhmm`; writes `+hh:mm`.
    pub(crate) fn parse(raw: &str) -> Result<Stamp, String> {
        let not_a_time = |e: String| format!("{raw:?} is not a time: {e}");
        let at: jiff::Timestamp = raw
            .parse()
            .map_err(|e: jiff::Error| not_a_time(e.to_string()))?;
        let bytes = raw.as_bytes();
        let text = match bytes.len().checked_sub(5) {
            Some(sign)
                if matches!(bytes[sign], b'+' | b'-')
                    && bytes[sign + 1..].iter().all(u8::is_ascii_digit) =>
            {
                format!("{}:{}", &raw[..raw.len() - 2], &raw[raw.len() - 2..])
            }
            _ => raw.to_string(),
        };
        if text.parse::<jiff::Timestamp>().is_err() {
            return Err(not_a_time("no RFC 3339 form".to_string()));
        }
        Ok(Stamp {
            ms: Ms(at.as_millisecond()),
            text,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Person {
    /// The user's `key`, which a rename does not change.
    pub key: String,
    pub name: String,
}

/// A security level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Named {
    pub id: String,
    pub name: String,
}

/// The role or group a comment is restricted to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Visibility {
    pub kind: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Issue {
    pub id: IssueId,
    /// Current.
    pub key: String,
    /// Current.
    pub summary: String,
    /// Current, in wiki markup.
    pub description: Option<String>,
    pub created: Stamp,
    pub updated: Stamp,
    pub creator: Option<Person>,
    pub security: Option<Named>,
    pub comments: Comments,
    /// Sorted by time, then id.
    pub history: Vec<History>,
    /// How many histories the changelog counts but did not return.
    pub history_missing: u32,
}

/// The comments of an issue so far, sorted by time, then id, each id once; `total` is how many
/// Jira counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Comments {
    pub total: u32,
    pub list: Vec<Comment>,
}

impl Comments {
    /// Adds the comments of `page` that are not here yet and returns how many were new.
    pub(crate) fn absorb(&mut self, page: CommentPage) -> usize {
        let before = self.list.len();
        for comment in page.comments {
            if !self.list.iter().any(|known| known.id == comment.id) {
                self.list.push(comment);
            }
        }
        self.list
            .sort_by_key(|comment| (comment.created.ms, comment.id));
        self.total = page.total;
        self.list.len() - before
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Comment {
    pub id: u64,
    pub author: Option<Person>,
    /// Wiki markup.
    pub body: String,
    pub created: Stamp,
    pub visibility: Option<Visibility>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct History {
    pub id: u64,
    pub author: Option<Person>,
    pub created: Stamp,
    /// In Jira's order.
    pub changes: Vec<Change>,
}

/// One changed field; `from` and `to` are the readable `fromString` and `toString`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub field: String,
    pub custom: bool,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Page {
    pub total: u32,
    pub issues: Vec<Issue>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommentPage {
    pub total: u32,
    pub comments: Vec<Comment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerInfo {
    pub version: String,
    pub deployment: String,
    /// The server's clock when it answered, to the second: the end of a run.
    pub until: Ms,
}

pub(crate) fn parse_search(body: &str) -> Result<Page, String> {
    let wire: wire::Search = json(body, "the search")?;
    let issues = wire
        .issues
        .into_iter()
        .map(issue)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Page {
        total: wire.total,
        issues,
    })
}

pub(crate) fn parse_comments(body: &str) -> Result<CommentPage, String> {
    let wire: wire::CommentBlock = json(body, "the comments")?;
    Ok(CommentPage {
        total: wire.total,
        comments: comments(wire.comments, "the comments")?,
    })
}

/// `date` is the `Date` header of the answer. `serverTime` is Jira's own clock; a proxy may write
/// `Date` by another.
pub(crate) fn parse_server_info(body: &str, date: Option<&str>) -> Result<ServerInfo, String> {
    let wire: wire::ServerInfo = json(body, "serverInfo")?;
    let seconds = match (wire.server_time, date) {
        (Some(time), _) => Stamp::parse(&time)
            .map_err(|e| format!("the serverTime of serverInfo: {e}"))?
            .ms
            .0
            .div_euclid(1000),
        (None, Some(date)) => http_date(date)
            .map_err(|e| format!("the Date header of serverInfo: {e}"))?
            .as_second(),
        (None, None) => {
            return Err(
                "the answer to serverInfo has neither serverTime nor a Date header, which give the end of the run"
                    .to_string(),
            );
        }
    };
    Ok(ServerInfo {
        version: wire.version.unwrap_or_else(|| "(no version)".to_string()),
        deployment: wire
            .deployment_type
            .unwrap_or_else(|| "(no deployment type)".to_string()),
        until: Ms(seconds * 1000),
    })
}

/// An HTTP-date of RFC 9110: IMF-fixdate, or the obsolete RFC 850 and asctime forms.
pub(crate) fn http_date(text: &str) -> Result<jiff::Timestamp, String> {
    let text = text.trim();
    let fixdate = || jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(text);
    let obsolete = |format: &str| {
        jiff::fmt::strtime::parse(format, text)
            .and_then(|parsed| parsed.to_datetime())
            .and_then(|at| at.to_zoned_datetime(jiff::tz::TimeZone::UTC))
            .map(|at| at.timestamp())
    };
    fixdate()
        .or_else(|_| obsolete("%A, %d-%b-%y %H:%M:%S GMT"))
        .or_else(|_| obsolete("%a %b %e %H:%M:%S %Y"))
        .map_err(|_| format!("{text:?} is not an HTTP date"))
}

fn json<'a, T: Deserialize<'a>>(body: &'a str, what: &str) -> Result<T, String> {
    serde_json::from_str(body)
        .map_err(|e| format!("the answer to {what} is not what Jira sends: {e}"))
}

fn issue(wire: wire::Issue) -> Result<Issue, String> {
    let key = wire.key;
    let at = |field: &str| format!("{key}: {field}");
    let id = wire
        .id
        .parse()
        .map_err(|_| format!("{}: is not a number: {:?}", at("id"), wire.id))?;
    let fields = wire.fields;
    let time = |field: &str, raw: Option<String>| {
        let raw = raw.ok_or_else(|| format!("{} is missing", at(field)))?;
        Stamp::parse(&raw).map_err(|e| format!("{}: {e}", at(field)))
    };
    let created = time("created", fields.created)?;
    let updated = time("updated", fields.updated)?;
    let block = fields.comment.unwrap_or_default();
    let mut list = comments(block.comments, &key)?;
    list.sort_by_key(|comment| (comment.created.ms, comment.id));
    list.dedup_by_key(|comment| comment.id);
    let changelog = wire
        .changelog
        .ok_or_else(|| format!("the answer lacks the changelog of issue {key} (id {id})"))?;
    let returned = changelog.histories.len() as u32;
    let mut history = changelog
        .histories
        .into_iter()
        .map(|h| {
            Ok(History {
                id: number(&h.id, &at("history id"))?,
                author: h.author.and_then(person),
                created: time("history created", h.created)?,
                changes: h
                    .items
                    .into_iter()
                    .map(|item| Change {
                        field: item.field,
                        custom: item.fieldtype.as_deref() == Some("custom"),
                        from: item.from_string,
                        to: item.to_string,
                    })
                    .collect(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    history.sort_by_key(|h| (h.created.ms, h.id));
    Ok(Issue {
        id: IssueId(id),
        summary: fields.summary.unwrap_or_default(),
        description: fields.description,
        created,
        updated,
        creator: fields.creator.and_then(person),
        security: fields.security.map(|s| Named {
            id: s.id.unwrap_or_default(),
            name: s.name.unwrap_or_default(),
        }),
        comments: Comments {
            total: block.total.max(list.len() as u32),
            list,
        },
        history,
        history_missing: changelog.total.unwrap_or(returned).saturating_sub(returned),
        key,
    })
}

fn comments(wire: Vec<wire::Comment>, owner: &str) -> Result<Vec<Comment>, String> {
    wire.into_iter()
        .map(|c| {
            let at = |field: &str| format!("{owner}: comment {}: {field}", c.id);
            let created = c
                .created
                .as_deref()
                .ok_or_else(|| format!("{} is missing", at("created")))?;
            Ok(Comment {
                id: number(&c.id, &format!("{owner}: comment id"))?,
                created: Stamp::parse(created).map_err(|e| format!("{}: {e}", at("created")))?,
                author: c.author.and_then(person),
                body: c.body.unwrap_or_default(),
                visibility: c.visibility.map(|v| Visibility {
                    kind: v.kind.unwrap_or_default(),
                    value: v.value.unwrap_or_default(),
                }),
            })
        })
        .collect()
}

fn number(text: &str, what: &str) -> Result<u64, String> {
    text.parse()
        .map_err(|_| format!("{what} is not a number: {text:?}"))
}

/// A user Jira names by neither key nor name is no one.
fn person(user: wire::User) -> Option<Person> {
    let key = user.key.or(user.name.clone())?;
    let name = user
        .display_name
        .or(user.name)
        .unwrap_or_else(|| key.clone());
    Some(Person { key, name })
}

/// The answers of Jira DC's REST API, version 2, as far as the plugin reads them. Unknown
/// fields are ignored: the server adds fields over versions.
mod wire {
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub(super) struct Search {
        pub total: u32,
        #[serde(default)]
        pub issues: Vec<Issue>,
    }

    #[derive(Deserialize)]
    pub(super) struct Issue {
        pub id: String,
        pub key: String,
        pub fields: Fields,
        pub changelog: Option<Changelog>,
    }

    #[derive(Deserialize)]
    pub(super) struct Fields {
        pub summary: Option<String>,
        pub description: Option<String>,
        pub creator: Option<User>,
        pub created: Option<String>,
        pub updated: Option<String>,
        pub security: Option<Security>,
        pub comment: Option<CommentBlock>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct User {
        pub key: Option<String>,
        pub name: Option<String>,
        pub display_name: Option<String>,
    }

    #[derive(Deserialize)]
    pub(super) struct Security {
        pub id: Option<String>,
        pub name: Option<String>,
    }

    #[derive(Deserialize, Default)]
    pub(super) struct CommentBlock {
        #[serde(default)]
        pub total: u32,
        #[serde(default)]
        pub comments: Vec<Comment>,
    }

    #[derive(Deserialize)]
    pub(super) struct Comment {
        pub id: String,
        pub author: Option<User>,
        pub body: Option<String>,
        pub created: Option<String>,
        pub visibility: Option<Visibility>,
    }

    #[derive(Deserialize)]
    pub(super) struct Visibility {
        #[serde(rename = "type")]
        pub kind: Option<String>,
        pub value: Option<String>,
    }

    #[derive(Deserialize)]
    pub(super) struct Changelog {
        pub total: Option<u32>,
        #[serde(default)]
        pub histories: Vec<History>,
    }

    #[derive(Deserialize)]
    pub(super) struct History {
        pub id: String,
        pub author: Option<User>,
        pub created: Option<String>,
        #[serde(default)]
        pub items: Vec<HistoryItem>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct HistoryItem {
        pub field: String,
        pub fieldtype: Option<String>,
        pub from_string: Option<String>,
        pub to_string: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct ServerInfo {
        pub version: Option<String>,
        pub deployment_type: Option<String>,
        pub server_time: Option<String>,
    }
}

#[cfg(test)]
pub(crate) mod tests {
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

    #[test]
    fn a_damaged_answer_names_the_issue_and_the_field() {
        let damage = |path: &[&str], value: Value| {
            let mut answer = search_answer();
            let mut at = &mut answer["issues"][0];
            for step in &path[..path.len() - 1] {
                at = &mut at[*step];
            }
            at[path[path.len() - 1]] = value;
            parse_search(&answer.to_string()).unwrap_err()
        };
        let error = damage(&["fields", "updated"], json!("soon"));
        assert!(
            error.contains("OPS-7") && error.contains("updated"),
            "{error}"
        );
        let error = damage(&["id"], json!("ten"));
        assert!(error.contains("OPS-7") && error.contains("id"), "{error}");
        let error = damage(&["fields", "created"], Value::Null);
        assert!(
            error.contains("OPS-7") && error.contains("created"),
            "{error}"
        );
        assert!(parse_search("<html>login</html>").is_err());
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
        assert_eq!(issue.comments.absorb(page.clone()), 1);
        let ids: Vec<u64> = issue.comments.list.iter().map(|c| c.id).collect();
        assert_eq!(ids, [20003, 20001, 20002]);
        assert_eq!(issue.comments.absorb(page), 0);
    }

    #[test]
    fn server_info_gives_the_version_and_the_servers_clock() {
        let body =
            json!({"version": "10.3.26", "deploymentType": "Server", "buildNumber": 10_030_026})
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
}

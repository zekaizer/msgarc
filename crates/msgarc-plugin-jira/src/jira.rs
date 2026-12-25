//! What Jira answers, as domain types. The JSON is parsed here and nowhere else; later stages
//! trust these types.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::value::RawValue;

/// How much of a text that the server sent a message shows.
const MAX_SHOWN_CHARS: usize = 300;

/// A text that the server sent, as a message shows it. No message takes such a text another
/// way: an answer may hold megabytes where a key or a time belongs, or control characters that
/// would start a line of their own in the log or drive a terminal. Each C0 and C1 control, DEL
/// and the line and paragraph separators is shown as a space.
pub(crate) fn cut_server_text(text: &str) -> String {
    text.chars()
        .take(MAX_SHOWN_CHARS)
        .map(|c| match c {
            c if c.is_control() => ' ',
            '\u{2028}' | '\u{2029}' => ' ',
            c => c,
        })
        .collect()
}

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
        let not_a_time = |e: String| {
            format!(
                "{:?} is not a time: {}",
                cut_server_text(raw),
                cut_server_text(&e)
            )
        };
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
    /// Adds the comments of `page` that are not here yet.
    pub(crate) fn absorb(&mut self, page: CommentPage) {
        let mut known: HashSet<u64> = self.list.iter().map(|comment| comment.id).collect();
        self.list.extend(
            page.comments
                .into_iter()
                .filter(|comment| known.insert(comment.id)),
        );
        self.list
            .sort_by_key(|comment| (comment.created.ms, comment.id));
        self.total = page.total;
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
    /// One text for each issue of the answer that cannot be read: it names the issue and what is
    /// wrong with it, and holds no other value of the answer.
    pub left_out: Vec<String>,
}

impl Page {
    /// How many issues the answer holds, which offsets and the count of the search go by.
    pub(crate) fn received(&self) -> u32 {
        (self.issues.len() + self.left_out.len()) as u32
    }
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

/// An issue of the answer that cannot be read is left out and named in `Page::left_out`; the
/// others are read.
pub(crate) fn parse_search(body: &str) -> Result<Page, String> {
    let wire: wire::Search = json(body, "the search")?;
    let mut page = Page {
        total: wire.total,
        issues: vec![],
        left_out: vec![],
    };
    for (at, raw) in wire.issues.into_iter().enumerate() {
        match issue(raw.get()) {
            Ok(issue) => page.issues.push(issue),
            Err(Unread::Issue(fault)) => page.left_out.push(format!(
                "{} cannot be read and is left out: {fault}",
                named(raw.get(), at)
            )),
            Err(Unread::Search(message)) => return Err(message),
        }
    }
    Ok(page)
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
        .map_err(|_| format!("{:?} is not an HTTP date", cut_server_text(text)))
}

fn json<'a, T: Deserialize<'a>>(body: &'a str, what: &str) -> Result<T, String> {
    serde_json::from_str(body).map_err(|e| {
        format!(
            "the answer to {what} is not what Jira sends: {}",
            cut_server_text(&e.to_string())
        )
    })
}

/// Why the JSON of one issue of a search answer gives no issue.
enum Unread {
    /// The issue is left out. The text names a member and what is wrong with it, and holds no
    /// value of the answer.
    Issue(String),
    /// The search did not answer what was asked: the run fails with this text.
    Search(String),
}

/// What a `log` record calls an issue that cannot be read: its key and id as far as they can be
/// read, or else its place in the page.
fn named(raw: &str, at: usize) -> String {
    let wire = serde_json::from_str::<wire::Issue>(raw).ok();
    let text = |raw: Option<&RawValue>| serde_json::from_str::<String>(raw?.get()).ok();
    let key = wire
        .as_ref()
        .and_then(|wire| text(wire.key))
        .map(|key| cut_server_text(&key));
    let id = wire
        .as_ref()
        .and_then(|wire| text(wire.id))
        .and_then(|id| id.parse::<u64>().ok());
    match (key, id) {
        (Some(key), Some(id)) => format!("issue {key} (id {id})"),
        (Some(key), None) => format!("issue {key}"),
        (None, Some(id)) => format!("the issue of id {id}"),
        (None, None) => format!("issue {} of the page", at + 1),
    }
}

/// A member of an issue, read apart from the others so that a fault is known by its name.
fn member<'a, T: Deserialize<'a>>(
    raw: Option<&'a RawValue>,
    name: &str,
) -> Result<Option<T>, Unread> {
    raw.map(|raw| serde_json::from_str(raw.get()))
        .transpose()
        .map_err(|e| Unread::Issue(format!("{name} {}", fault(&e))))
}

fn required<'a, T: Deserialize<'a>>(raw: Option<&'a RawValue>, name: &str) -> Result<T, Unread> {
    member(raw, name)?.ok_or_else(|| Unread::Issue(format!("{name} is missing")))
}

/// The kind of a JSON error. serde's own text quotes values of the answer.
fn fault(error: &serde_json::Error) -> &'static str {
    match error.classify() {
        serde_json::error::Category::Data => "is not of the form Jira sends",
        _ => "holds text that is not valid JSON",
    }
}

fn issue(raw: &str) -> Result<Issue, Unread> {
    let wire: wire::Issue =
        serde_json::from_str(raw).map_err(|e| Unread::Issue(format!("the issue {}", fault(&e))))?;
    let id = required::<String>(wire.id, "id")?
        .parse()
        .map_err(|_| Unread::Issue("id is not a number".to_string()))?;
    let key: String = required(wire.key, "key")?;
    let fields: wire::Fields = required(wire.fields, "fields")?;
    let time = |raw: Option<&RawValue>, name: &str| {
        Stamp::parse(&required::<String>(raw, name)?)
            .map_err(|_| Unread::Issue(format!("{name} is not a time")))
    };
    let created = time(fields.created, "fields.created")?;
    let updated = time(fields.updated, "fields.updated")?;
    let block: wire::CommentBlock = member(fields.comment, "fields.comment")?.unwrap_or_default();
    let mut list = comments(block.comments, &key).map_err(|_| {
        Unread::Issue(
            "fields.comment holds a comment whose id is not a number or whose created is not a time"
                .to_string(),
        )
    })?;
    list.sort_by_key(|comment| (comment.created.ms, comment.id));
    list.dedup_by_key(|comment| comment.id);
    let changelog: wire::Changelog = member(wire.changelog, "changelog")?.ok_or_else(|| {
        Unread::Search(format!(
            "the answer lacks the changelog of issue {} (id {id})",
            cut_server_text(&key)
        ))
    })?;
    let returned = changelog.histories.len() as u32;
    let mut history = changelog
        .histories
        .into_iter()
        .map(|h| {
            Some(History {
                id: h.id.parse().ok()?,
                author: h.author.and_then(person),
                created: Stamp::parse(&h.created?).ok()?,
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
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            Unread::Issue(
                "changelog holds a history whose id is not a number or whose created is not a time"
                    .to_string(),
            )
        })?;
    history.sort_by_key(|h| (h.created.ms, h.id));
    Ok(Issue {
        id: IssueId(id),
        summary: member(fields.summary, "fields.summary")?.unwrap_or_default(),
        description: member(fields.description, "fields.description")?,
        created,
        updated,
        creator: member(fields.creator, "fields.creator")?.and_then(person),
        security: member::<wire::Security>(fields.security, "fields.security")?.map(|s| Named {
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
            let at = |field: &str| format!("{owner}: comment {}: {field}", cut_server_text(&c.id));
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
        .map_err(|_| format!("{what} is not a number: {:?}", cut_server_text(text)))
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
    use serde_json::value::RawValue;

    /// Each issue as raw JSON: one that cannot be read does not cost the page. Raw JSON also
    /// passes a string escape that no string may hold, such as half of a surrogate pair.
    #[derive(Deserialize)]
    pub(super) struct Search<'a> {
        pub total: u32,
        #[serde(borrow, default)]
        pub issues: Vec<&'a RawValue>,
    }

    /// The members of an issue as raw JSON, null as absent, each read on its own.
    #[derive(Deserialize)]
    pub(super) struct Issue<'a> {
        #[serde(borrow)]
        pub id: Option<&'a RawValue>,
        #[serde(borrow)]
        pub key: Option<&'a RawValue>,
        #[serde(borrow)]
        pub fields: Option<&'a RawValue>,
        #[serde(borrow)]
        pub changelog: Option<&'a RawValue>,
    }

    #[derive(Deserialize)]
    pub(super) struct Fields<'a> {
        #[serde(borrow)]
        pub summary: Option<&'a RawValue>,
        #[serde(borrow)]
        pub description: Option<&'a RawValue>,
        #[serde(borrow)]
        pub creator: Option<&'a RawValue>,
        #[serde(borrow)]
        pub created: Option<&'a RawValue>,
        #[serde(borrow)]
        pub updated: Option<&'a RawValue>,
        #[serde(borrow)]
        pub security: Option<&'a RawValue>,
        #[serde(borrow)]
        pub comment: Option<&'a RawValue>,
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
    fn a_control_character_of_a_servers_text_is_shown_as_a_space() {
        for control in [
            '\0', '\u{1}', '\u{7}', '\u{8}', '\t', '\n', '\u{b}', '\u{c}', '\r', '\u{1b}',
            '\u{1f}', '\u{7f}', '\u{80}', '\u{85}', '\u{9b}', '\u{9f}', '\u{2028}', '\u{2029}',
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
        let comments = json!({"total": 1, "comments": [{"id": huge, "created": "2026-11-02T11:00:00.000+0000"}]});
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
        let ids =
            |issue: &Issue| -> Vec<u64> { issue.comments.list.iter().map(|c| c.id).collect() };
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

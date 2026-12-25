//! What Jira answers, as domain types. The JSON is parsed here and nowhere else; later stages
//! trust these types.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::value::RawValue;

/// How much of a text that the server sent a message shows.
const MAX_SERVER_TEXT_CHARS: usize = 300;

/// A text that the server sent, as a message shows it. No message takes such a text another
/// way: an answer may hold megabytes where a key or a time belongs, or control characters that
/// would start a line of their own in the log or drive a terminal. Each C0 and C1 control, DEL
/// and the line and paragraph separators is shown as a space.
pub(crate) fn cut_server_text(text: &str) -> String {
    text.chars()
        .take(MAX_SERVER_TEXT_CHARS)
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
pub(crate) mod tests;

#![doc = include_str!("../PROTOCOL.md")]
//!
//! ## This crate
//!
//! The types below are the lines of the protocol. `V` stands for a JSON value that only one side
//! interprets (the cursor, the source configuration, `extra`). [`request`], [`write`] and [`log`]
//! are the plugin's side of the lines; the crate depends on serde and serde_json only.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 2;

/// The contract as a Markdown document, the text that `msgarc plugin protocol` prints.
pub const SPECIFICATION: &str = include_str!("../PROTOCOL.md");

/// A line, without its line ending, may not be longer than this.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// The longest `ref` of an item and of an attachment, in characters.
pub const MAX_REF_CHARS: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Describe,
    Fetch,
    /// The bytes of one attachment; only for a plugin with the capability `attachments`.
    Attachment,
    /// Delete owned originals; only for a plugin with the capability `discard`.
    Discard,
    /// The categories of the stored items that follow the request line; only for a plugin with the
    /// capability `annotate`.
    Annotate,
    /// The texts behind the refs that follow the request line; only for a plugin with the capability
    /// `read`.
    Read,
}

/// The one line the host writes to the plugin's stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request<V> {
    pub protocol: u32,
    pub op: Op,
    pub source: String,
    pub cursor: Option<V>,
    pub state_dir: String,
    pub config: V,
    /// The `ref` of the attachment that `attachment` asks for.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The hashes of the owned originals that `discard` deletes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hashes: Vec<String>,
    /// Every op but `describe`: the variables that the source lists in `secrets`, with the values
    /// the host read from its own environment.
    #[serde(default, skip_serializing_if = "Secrets::is_empty")]
    pub secrets: Secrets,
}

/// Variable names and their values. `Debug` shows the names only, and a malformed field fails
/// without quoting a value.
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Secrets(BTreeMap<String, String>);

impl Secrets {
    /// The value of the variable `name`: the request's under this name, else under one that differs
    /// in letter case only, else the plugin's environment, where a host that sends no `secrets`
    /// passes it. Letter case does not tell two names apart in the host's configuration.
    pub fn var(&self, name: &str) -> Result<String, SecretError> {
        let upper = name.to_uppercase();
        let found = self.0.get(name).or_else(|| {
            self.0
                .iter()
                .find_map(|(key, value)| (key.to_uppercase() == upper).then_some(value))
        });
        if let Some(value) = found {
            return Ok(value.clone());
        }
        std::env::var(name).map_err(|e| match e {
            std::env::VarError::NotPresent => SecretError::NotSet(name.to_string()),
            std::env::VarError::NotUnicode(_) => SecretError::NotUnicode(name.to_string()),
        })
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(String, String)> for Secrets {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> Self {
        Secrets(iter.into_iter().collect())
    }
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.keys().map(|name| (name, format_args!(".."))))
            .finish()
    }
}

impl<'de> Deserialize<'de> for Secrets {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Read as any JSON value first: serde's own type errors quote the value.
        let Value::Object(map) = Value::deserialize(deserializer)? else {
            return Err(serde::de::Error::custom(
                "secrets must be an object of strings",
            ));
        };
        map.into_iter()
            .map(|(name, value)| match value {
                Value::String(value) => Ok((name, value)),
                _ => Err(serde::de::Error::custom(format!(
                    "the secret {name} is not a string"
                ))),
            })
            .collect()
    }
}

/// Why [`Secrets::var`] has no value. Holds the name, never a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    /// Neither the request nor the environment has the name.
    NotSet(String),
    /// The environment has the name, but its value is not UTF-8.
    NotUnicode(String),
}

impl fmt::Display for SecretError {
    /// A clause that starts with the name, for the plugin to put after a noun such as "the token
    /// variable ".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretError::NotSet(name) => write!(
                f,
                "{name} is set neither in the request's secrets nor in the environment"
            ),
            SecretError::NotUnicode(name) => write!(
                f,
                "{name} is set in the environment, but its value is not UTF-8"
            ),
        }
    }
}

/// The request line on stdin. Another protocol number fails every op but `describe`, which a host
/// sends to learn the number the plugin speaks (ADR 0023).
pub fn request() -> Result<Request<Value>, String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("reading the request: {e}"))?;
    parse_request(&line)
}

/// The request in `line`, as [`request`] takes it.
fn parse_request(line: &str) -> Result<Request<Value>, String> {
    let request: Request<Value> =
        serde_json::from_str(line).map_err(|e| format!("the request is not valid: {e}"))?;
    if request.protocol != PROTOCOL_VERSION && request.op != Op::Describe {
        return Err(format!("protocol {} is not supported", request.protocol));
    }
    Ok(request)
}

/// The answer to `discard`: one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discarded {
    /// The bytes the plugin freed. An original it no longer had counts as 0.
    pub bytes: u64,
}

/// The answer to `describe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Describe {
    pub protocol: u32,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub restrictions: Vec<String>,
    #[serde(default)]
    pub capabilities: Capabilities,
    /// Names the rules that give items their category; another text means another outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotator: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub incremental: bool,
    #[serde(default)]
    pub deletes: bool,
    /// Whether the plugin answers `attachment`.
    #[serde(default)]
    pub attachments: bool,
    /// Whether the plugin answers `discard`.
    #[serde(default)]
    pub discard: bool,
    /// Whether the plugin answers `annotate`.
    #[serde(default)]
    pub annotate: bool,
    /// Whether the plugin answers `read` and gives each item a `ref`.
    #[serde(default)]
    pub read: bool,
}

/// One line of the answer to `fetch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Record<V> {
    Item(Box<Item<V>>),
    Delete { id: String },
    Cursor { value: V },
    Log { level: String, msg: String },
    Done,
}

/// Writes `value` as one line and flushes it. A failed write means the host has given up on the
/// run, so the plugin ends.
pub fn write(out: &mut impl Write, value: &impl Serialize) -> Result<(), String> {
    let line = serde_json::to_string(value).expect("records serialize");
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| format!("writing to stdout: {e}"))
}

/// Writes a `log` record as [`write`] does.
pub fn log(out: &mut impl Write, level: &str, msg: &str) -> Result<(), String> {
    write(
        out,
        &Record::<Value>::Log {
            level: level.to_string(),
            msg: msg.to_string(),
        },
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item<V> {
    pub id: String,
    /// What the plugin needs to read the text again. Opaque to the host.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub container: Container,
    pub sender: Sender,
    /// RFC 3339 with an offset.
    pub ts: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The people a mail was addressed or copied to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipients: Vec<Recipient>,
    /// The mail folder the item was read from, such as `Sent` or `Inbox/Projects`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub extra: Option<V>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restrictions: Vec<String>,
    /// What the item is, as `class/name`. None: a message between people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// When the source last edited the item, RFC 3339 with an offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_ts: Option<String>,
    /// Every reaction the item has at the source. None: not known, and the stored ones stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reactions: Option<Vec<Reaction>>,
}

/// One person's reaction with one key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    /// 1 to [`MAX_REACTION_KEY_CHARS`] characters.
    pub key: String,
    /// At least one of `id` and `name`.
    #[serde(default)]
    pub sender: Reactor,
    /// RFC 3339 with an offset; None when the source does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reactor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The longest `key` of a reaction, in characters.
pub const MAX_REACTION_KEY_CHARS: usize = 128;

/// The classes of a category, which the host treats differently.
pub const CATEGORY_CLASSES: [&str; 2] = ["noise", "auto"];

/// The class and the name of a category written `class/name`. None when the class is not one of
/// [`CATEGORY_CLASSES`] or the name is not 1 to 32 lowercase ASCII letters, digits, `-` and `_`.
pub fn category_parts(category: &str) -> Option<(&str, &str)> {
    let (class, name) = category.split_once('/')?;
    let named = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    (CATEGORY_CLASSES.contains(&class) && named).then_some((class, name))
}

/// Restriction and scope names use lowercase ASCII letters, digits, `-` and `_`, at most 32 of them.
pub fn is_restriction_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// One line of the answer to `annotate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Annotation {
    /// The category of the stored item `id`, none when the field is absent, and aliases to add to
    /// its container.
    Category {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        aliases: Vec<String>,
    },
    Done,
}

/// `#[serde(default)]` on `Option<V>` would require `V: Default`.
fn none<V>() -> Option<V> {
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Other ids of the same container: containers of one source that share an id or an alias are
    /// one container (ADR 0020).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sender {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Who holds the original. None: no original is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<Stored>,
    /// What the plugin needs to read the original again. Opaque to the host.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// BLAKE3 of the original, 64 lowercase hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// Shown inside the body, such as a logo in a signature.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stored {
    /// The plugin holds a copy of its own, one per `hash`.
    Owned,
    /// The original is in a file of the user's that the plugin only reads.
    Referenced,
}

impl Stored {
    pub fn as_str(self) -> &'static str {
        match self {
            Stored::Owned => "owned",
            Stored::Referenced => "referenced",
        }
    }
}

/// Whether `text` is a hash as an attachment carries it: 64 lowercase hex digits.
pub fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The bytes of one `data` line: 64 KiB of base64. The host holds a few lines at a time, so the
/// line is what bounds its memory. A multiple of three, so that only the last line is padded.
pub const DATA_BYTES: usize = 48 * 1024;

/// One line of the answer to `attachment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Part {
    /// The next bytes of the original, in standard base64 with padding.
    Data {
        base64: String,
    },
    /// The original cannot be handed out. It ends the answer in place of `done`.
    Error {
        code: Missing,
        msg: String,
    },
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Missing {
    /// The original no longer exists.
    Gone,
    /// The original cannot be reached now; a later request may succeed.
    Unavailable,
}

/// One line of the input of `read`, after the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextRef {
    #[serde(rename = "ref")]
    pub reference: String,
}

/// What the plugin answers for one ref of `read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TextLine {
    Text { text: String },
    Error { code: Missing, msg: String },
}

/// One line of the answer to `read`: the answer for one ref, and that ref (ADR 0022).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextAnswer {
    #[serde(flatten)]
    pub line: TextLine,
    /// The ref the line answers. None from a plugin of an earlier release: the line then answers
    /// the ref the host wrote last.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// Answers `read`: passes each ref on stdin to `text` and writes its answer, with the ref, before
/// the next ref is read, until stdin ends.
pub fn answer_read(
    out: &mut impl Write,
    mut text: impl FnMut(&str) -> TextLine,
) -> Result<(), String> {
    for line in std::io::stdin().lines() {
        let line = line.map_err(|e| format!("reading the refs: {e}"))?;
        let asked: TextRef =
            serde_json::from_str(&line).map_err(|e| format!("a ref line is not valid: {e}"))?;
        let answer = TextAnswer {
            line: text(&asked.reference),
            reference: Some(asked.reference),
        };
        write(out, &answer)?;
    }
    Ok(())
}

/// One recipient; at least one of `name` and `address` is present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipient {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    To,
    Cc,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::To => "to",
            Role::Cc => "cc",
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn record(line: &str) -> Result<Record<Value>, serde_json::Error> {
        serde_json::from_str(line)
    }

    #[test]
    fn the_design_examples_parse() {
        let item = record(
            r#"{"type": "item", "id": "r1:8812", "container": {"id": "r1", "name": "가족방"}, "sender": {"name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": "주간회의 자료 공유합니다"}"#,
        )
        .unwrap();
        let Record::Item(item) = item else {
            panic!("not an item")
        };
        assert_eq!(item.id, "r1:8812");
        assert_eq!(
            item.container,
            Container {
                id: "r1".into(),
                aliases: Vec::new(),
                name: Some("가족방".into())
            }
        );
        assert_eq!(
            item.sender,
            Sender {
                id: None,
                name: "홍길동".into()
            }
        );
        assert_eq!(item.text, "주간회의 자료 공유합니다");
        assert!(item.attachments.is_empty() && item.restrictions.is_empty() && item.seq.is_none());

        assert_eq!(
            record(r#"{"type": "cursor", "value": {"last_id": 8812}}"#).unwrap(),
            Record::Cursor {
                value: json!({"last_id": 8812})
            }
        );
        assert_eq!(record(r#"{"type": "done"}"#).unwrap(), Record::Done);
        assert_eq!(
            record(r#"{"type": "delete", "id": "r1:1"}"#).unwrap(),
            Record::Delete { id: "r1:1".into() }
        );
        assert_eq!(
            record(r#"{"type": "log", "level": "warn", "msg": "skipped a file"}"#).unwrap(),
            Record::Log {
                level: "warn".into(),
                msg: "skipped a file".into()
            }
        );

        let describe: Describe = serde_json::from_str(
            r#"{"protocol": 2, "name": "jsonl", "kind": "chat", "restrictions": ["corp"], "capabilities": {"incremental": true, "deletes": false}}"#,
        )
        .unwrap();
        assert_eq!(describe.restrictions, ["corp"]);
        assert!(describe.capabilities.incremental && !describe.capabilities.deletes);
    }

    #[test]
    fn a_mail_carries_its_recipients_and_folder() {
        let Record::Item(item) = record(
            r#"{"type": "item", "id": "m1", "container": {"id": "t1"}, "sender": {"name": "Park"}, "ts": "2026-11-28T09:00:00+09:00", "text": "", "recipients": [{"role": "to", "name": "Kim", "address": "kim@example.com"}, {"role": "cc", "address": "lee@example.com"}], "folder": "Sent"}"#,
        )
        .unwrap() else {
            panic!("not an item")
        };
        assert_eq!(
            item.recipients,
            [
                Recipient {
                    role: Role::To,
                    name: Some("Kim".into()),
                    address: Some("kim@example.com".into())
                },
                Recipient {
                    role: Role::Cc,
                    name: None,
                    address: Some("lee@example.com".into())
                }
            ]
        );
        assert_eq!(item.folder.as_deref(), Some("Sent"));
        assert!(
            record(r#"{"type": "item", "id": "m1", "container": {"id": "t1"}, "sender": {"name": "Park"}, "ts": "2026-11-28T09:00:00+09:00", "text": "", "recipients": [{"role": "bcc", "address": "x@example.com"}]}"#).is_err(),
            "a role is to or cc"
        );
    }

    #[test]
    fn optional_parts_of_describe_may_be_absent() {
        let describe: Describe =
            serde_json::from_str(r#"{"protocol": 2, "name": "x", "kind": "chat"}"#).unwrap();
        assert!(describe.restrictions.is_empty());
        assert_eq!(describe.capabilities, Capabilities::default());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        assert_eq!(
            record(r#"{"type": "done", "elapsed_ms": 12}"#).unwrap(),
            Record::Done
        );
        assert!(record(r#"{"type": "item", "id": "1", "container": {"id": "c", "color": "red"}, "sender": {"name": "n"}, "ts": "2026-01-01T00:00:00Z", "text": "", "future": [1]}"#).is_ok());
    }

    #[test]
    fn an_unknown_type_and_a_missing_required_field_are_errors() {
        assert!(record(r#"{"type": "watch"}"#).is_err());
        assert!(record(r#"{"id": "1"}"#).is_err());
        assert!(record(r#"{"type": "cursor"}"#).is_err());
        for missing in ["id", "container", "sender", "ts", "text"] {
            let mut item = json!({"type": "item", "id": "1", "container": {"id": "c"}, "sender": {"name": "n"}, "ts": "2026-01-01T00:00:00Z", "text": "t"});
            item.as_object_mut().unwrap().remove(missing);
            assert!(
                serde_json::from_value::<Record<Value>>(item).is_err(),
                "{missing} must be required"
            );
        }
        assert!(record(r#"{"type": "item", "id": "1", "container": {}, "sender": {"name": "n"}, "ts": "t", "text": ""}"#).is_err());
        assert!(record(r#"{"type": "item", "id": "1", "container": {"id": "c"}, "sender": {}, "ts": "t", "text": ""}"#).is_err());
    }

    #[test]
    fn the_request_is_written_as_the_design_shows() {
        let request = Request {
            protocol: PROTOCOL_VERSION,
            op: Op::Fetch,
            source: "chat-main".to_string(),
            cursor: None::<Value>,
            state_dir: "/data/plugin-state/chat-main".to_string(),
            config: json!({"path": "/exports/chat"}),
            reference: None,
            hashes: vec![],
            secrets: Secrets::default(),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"protocol": 2, "op": "fetch", "source": "chat-main", "cursor": null, "state_dir": "/data/plugin-state/chat-main", "config": {"path": "/exports/chat"}})
        );
        let back: Request<Value> =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(back, request);
    }

    #[test]
    fn describe_is_read_whatever_protocol_number_the_request_holds() {
        let line = |protocol: u32, op: &str| {
            format!(
                r#"{{"protocol": {protocol}, "op": "{op}", "source": "s", "cursor": null, "state_dir": "d", "config": {{}}}}"#
            )
        };
        let read = |protocol: u32, op: &str| {
            parse_request(&line(protocol, op)).map(|request| (request.protocol, request.op))
        };
        for protocol in [1, 2, 3] {
            assert_eq!(read(protocol, "describe"), Ok((protocol, Op::Describe)));
        }
        assert_eq!(read(2, "fetch"), Ok((2, Op::Fetch)));
        for op in ["fetch", "attachment", "discard", "annotate", "read"] {
            for protocol in [1, 3] {
                assert_eq!(
                    read(protocol, op),
                    Err(format!("protocol {protocol} is not supported")),
                    "{op}"
                );
            }
        }
    }

    #[test]
    fn secrets_go_in_the_request_and_debug_shows_their_names_only() {
        let request = Request {
            protocol: PROTOCOL_VERSION,
            op: Op::Fetch,
            source: "mail".to_string(),
            cursor: None::<Value>,
            state_dir: "/data/plugin-state/mail".to_string(),
            config: json!({}),
            reference: None,
            hashes: vec![],
            secrets: [("MSGARC_TEST_PASSWORD".to_string(), "pw-6f1d0e".to_string())]
                .into_iter()
                .collect(),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"protocol": 2, "op": "fetch", "source": "mail", "cursor": null, "state_dir": "/data/plugin-state/mail", "config": {}, "secrets": {"MSGARC_TEST_PASSWORD": "pw-6f1d0e"}})
        );
        let back: Request<Value> =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(back, request);
        for shown in [format!("{request:?}"), format!("{request:#?}")] {
            assert!(shown.contains("\"MSGARC_TEST_PASSWORD\": .."), "{shown}");
            assert!(!shown.contains("pw-6f1d0e"), "{shown}");
        }
    }

    #[test]
    fn a_malformed_secrets_field_fails_without_quoting_a_value() {
        let not_an_object = "secrets must be an object of strings at line 1 column";
        let not_a_string = "the secret A is not a string at line 1 column";
        for (secrets, expected) in [
            (r#""pw-6f1d0e""#, not_an_object),
            (r#"["pw-6f1d0e"]"#, not_an_object),
            ("616161", not_an_object),
            ("null", not_an_object),
            (r#"{"A": 616161}"#, not_a_string),
            (r#"{"A": ["pw-6f1d0e"]}"#, not_a_string),
            (r#"{"A": {"k": "pw-6f1d0e"}}"#, not_a_string),
        ] {
            let line = format!(
                r#"{{"protocol": 2, "op": "fetch", "source": "mail", "cursor": null, "state_dir": "s", "config": {{}}, "secrets": {secrets}}}"#
            );
            let error = serde_json::from_str::<Request<Value>>(&line)
                .unwrap_err()
                .to_string();
            assert!(error.starts_with(expected), "{secrets}: {error}");
            assert!(
                !error.contains("pw-6f1d0e") && !error.contains("616161"),
                "{secrets}: {error}"
            );
        }
        for (secrets, expected) in [
            (r#"{"A": "pw-6f1d0e\q"}"#, "invalid escape at line 1 column"),
            (
                r#"{"A": "pw-6f1d0e" "B": "x"}"#,
                "expected `,` or `}` at line 1 column",
            ),
        ] {
            let line = format!(
                r#"{{"protocol": 2, "op": "fetch", "source": "mail", "cursor": null, "state_dir": "s", "config": {{}}, "secrets": {secrets}}}"#
            );
            let error = serde_json::from_str::<Request<Value>>(&line)
                .unwrap_err()
                .to_string();
            assert!(error.starts_with(expected), "{secrets}: {error}");
            assert!(
                !error.contains("pw-") && !error.contains("6f1d0e"),
                "{secrets}: {error}"
            );
        }
    }

    #[test]
    fn a_secret_in_the_request_comes_before_the_environment() {
        let secrets: Secrets = [("PATH".to_string(), "from-request".to_string())]
            .into_iter()
            .collect();
        assert_eq!(secrets.var("PATH"), Ok("from-request".to_string()));
        let unset = Secrets::default().var("MSGARC_TEST_NEVER_SET_7F3A");
        assert_eq!(
            unset,
            Err(SecretError::NotSet(
                "MSGARC_TEST_NEVER_SET_7F3A".to_string()
            ))
        );
        assert_eq!(
            unset.unwrap_err().to_string(),
            "MSGARC_TEST_NEVER_SET_7F3A is set neither in the request's secrets nor in the environment"
        );
        assert_eq!(
            SecretError::NotUnicode("A".to_string()).to_string(),
            "A is set in the environment, but its value is not UTF-8"
        );
    }

    #[test]
    fn a_secret_in_the_request_matches_exactly_first_and_then_without_letter_case() {
        let one: Secrets = [("IMAP_PASS".to_string(), "pw-upper".to_string())]
            .into_iter()
            .collect();
        assert_eq!(one.var("imap_pass"), Ok("pw-upper".to_string()));
        assert_eq!(one.var("Imap_Pass"), Ok("pw-upper".to_string()));
        let both: Secrets = [
            ("IMAP_PASS".to_string(), "pw-upper".to_string()),
            ("imap_pass".to_string(), "pw-lower".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(both.var("imap_pass"), Ok("pw-lower".to_string()));
        assert_eq!(both.var("IMAP_PASS"), Ok("pw-upper".to_string()));
    }

    #[test]
    fn an_attachment_says_who_holds_its_original() {
        let Record::Item(item) = record(
            r#"{"type": "item", "id": "m1", "container": {"id": "t1"}, "sender": {"name": "Park"}, "ts": "2026-11-28T09:00:00+09:00", "text": "", "attachments": [{"name": "plan.pdf", "mime": "application/pdf", "size": 3, "stored": "owned", "ref": "b3:ab", "hash": "ab"}, {"name": "logo.png", "stored": "referenced", "ref": "files/logo.png", "inline": true, "content_id": "logo@example.com"}, {"name": "old.txt"}]}"#,
        )
        .unwrap() else {
            panic!("not an item")
        };
        assert_eq!(
            item.attachments,
            [
                Attachment {
                    name: "plan.pdf".into(),
                    mime: Some("application/pdf".into()),
                    size: Some(3),
                    stored: Some(Stored::Owned),
                    reference: Some("b3:ab".into()),
                    hash: Some("ab".into()),
                    ..Attachment::default()
                },
                Attachment {
                    name: "logo.png".into(),
                    stored: Some(Stored::Referenced),
                    reference: Some("files/logo.png".into()),
                    inline: true,
                    content_id: Some("logo@example.com".into()),
                    ..Attachment::default()
                },
                Attachment {
                    name: "old.txt".into(),
                    ..Attachment::default()
                }
            ]
        );
        assert_eq!(
            serde_json::to_value(&item.attachments[2]).unwrap(),
            json!({"name": "old.txt"}),
            "an attachment without an original is written as before"
        );
        assert!(
            record(r#"{"type": "item", "id": "m1", "container": {"id": "t1"}, "sender": {"name": "Park"}, "ts": "2026-11-28T09:00:00+09:00", "text": "", "attachments": [{"name": "a", "stored": "elsewhere"}]}"#).is_err(),
            "stored is owned or referenced"
        );
    }

    #[test]
    fn the_attachment_request_and_its_answer() {
        let request = Request {
            protocol: PROTOCOL_VERSION,
            op: Op::Attachment,
            source: "mail".to_string(),
            cursor: None::<Value>,
            state_dir: "/data/plugin-state/mail".to_string(),
            config: json!({}),
            reference: Some("b3:ab".to_string()),
            hashes: vec![],
            secrets: Secrets::default(),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"protocol": 2, "op": "attachment", "source": "mail", "cursor": null, "state_dir": "/data/plugin-state/mail", "config": {}, "ref": "b3:ab"})
        );
        let part = |line: &str| serde_json::from_str::<Part>(line);
        assert_eq!(
            part(r#"{"type": "data", "base64": "aGk="}"#).unwrap(),
            Part::Data {
                base64: "aGk=".into()
            }
        );
        assert_eq!(part(r#"{"type": "done"}"#).unwrap(), Part::Done);
        assert_eq!(
            part(r#"{"type": "error", "code": "gone", "msg": "the file was deleted"}"#).unwrap(),
            Part::Error {
                code: Missing::Gone,
                msg: "the file was deleted".into()
            }
        );
        assert!(part(r#"{"type": "error", "code": "lost", "msg": ""}"#).is_err());
        assert!(part(r#"{"type": "item"}"#).is_err());
        let describe: Describe = serde_json::from_str(
            r#"{"protocol": 2, "name": "x", "kind": "email", "capabilities": {"attachments": true}}"#,
        )
        .unwrap();
        assert!(describe.capabilities.attachments);
    }

    #[test]
    fn the_discard_request_and_its_answer() {
        let request = Request {
            protocol: PROTOCOL_VERSION,
            op: Op::Discard,
            source: "mail".to_string(),
            cursor: None::<Value>,
            state_dir: "/data/plugin-state/mail".to_string(),
            config: json!({}),
            reference: None,
            hashes: vec!["ab".repeat(32)],
            secrets: Secrets::default(),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"protocol": 2, "op": "discard", "source": "mail", "cursor": null, "state_dir": "/data/plugin-state/mail", "config": {}, "hashes": ["ab".repeat(32)]})
        );
        assert_eq!(
            serde_json::from_str::<Discarded>(r#"{"bytes": 1200}"#).unwrap(),
            Discarded { bytes: 1200 }
        );
        assert!(serde_json::from_str::<Discarded>(r#"{"bytes": -1}"#).is_err());
        let describe: Describe = serde_json::from_str(
            r#"{"protocol": 2, "name": "x", "kind": "email", "capabilities": {"attachments": true, "discard": true}}"#,
        )
        .unwrap();
        assert!(describe.capabilities.discard);
    }

    #[test]
    fn an_answer_to_read_names_the_ref_it_answers() {
        let answer = |line: &str| serde_json::from_str::<TextAnswer>(line);
        let text = TextAnswer {
            line: TextLine::Text { text: "t".into() },
            reference: Some("9f2c:1".into()),
        };
        assert_eq!(
            serde_json::to_value(&text).unwrap(),
            json!({"type": "text", "text": "t", "ref": "9f2c:1"})
        );
        assert_eq!(
            answer(r#"{"type": "error", "code": "gone", "msg": "m", "ref": "9f2c:1"}"#).unwrap(),
            TextAnswer {
                line: TextLine::Error {
                    code: Missing::Gone,
                    msg: "m".into()
                },
                reference: Some("9f2c:1".into()),
            }
        );
        assert_eq!(
            answer(r#"{"type": "text", "text": "t"}"#)
                .unwrap()
                .reference,
            None,
            "a plugin of an earlier release names no ref"
        );
        assert!(answer(r#"{"type": "done", "ref": "9f2c:1"}"#).is_err());
        assert!(answer(r#"{"type": "text", "ref": "9f2c:1"}"#).is_err());
    }

    #[test]
    fn records_are_written_without_empty_optional_fields() {
        let item = Record::Item(Box::new(Item {
            id: "1".into(),
            reference: None,
            container: Container {
                id: "c".into(),
                aliases: Vec::new(),
                name: None,
            },
            sender: Sender {
                id: None,
                name: "n".into(),
            },
            ts: "2026-01-01T00:00:00Z".into(),
            seq: None,
            text: "t".into(),
            title: None,
            reply_to: None,
            attachments: vec![],
            recipients: vec![],
            folder: None,
            extra: None::<Value>,
            restrictions: vec![],
            category: None,
            edited_ts: None,
            reactions: None,
        }));
        assert_eq!(
            serde_json::to_value(&item).unwrap(),
            json!({"type": "item", "id": "1", "container": {"id": "c"}, "sender": {"name": "n"}, "ts": "2026-01-01T00:00:00Z", "text": "t"})
        );
        assert_eq!(
            serde_json::to_value(Record::<Value>::Done).unwrap(),
            json!({"type": "done"})
        );
    }

    #[test]
    fn reactions_tell_none_apart_from_not_known() {
        let read = |line: Value| match serde_json::from_value::<Record<Value>>(line).unwrap() {
            Record::Item(item) => *item,
            other => panic!("not an item: {other:?}"),
        };
        let base = json!({"type": "item", "id": "1", "container": {"id": "c"}, "sender": {"name": "n"}, "ts": "2026-01-01T00:00:00Z", "text": "t"});
        assert_eq!(read(base.clone()).reactions, None);

        let mut none = base.clone();
        none["reactions"] = json!([]);
        assert_eq!(read(none.clone()).reactions, Some(vec![]));
        assert_eq!(
            serde_json::to_value(Record::Item(Box::new(read(none.clone())))).unwrap(),
            none
        );

        let mut some = base;
        some["edited_ts"] = json!("2026-01-01T00:05:00Z");
        some["reactions"] = json!([
            {"key": "ok", "sender": {"id": "u7", "name": "Kim"}, "ts": "2026-01-01T00:01:00Z"},
            {"key": "like", "sender": {"name": "Lee"}}
        ]);
        let item = read(some.clone());
        assert_eq!(item.edited_ts.as_deref(), Some("2026-01-01T00:05:00Z"));
        assert_eq!(
            item.reactions,
            Some(vec![
                Reaction {
                    key: "ok".into(),
                    sender: Reactor {
                        id: Some("u7".into()),
                        name: Some("Kim".into())
                    },
                    ts: Some("2026-01-01T00:01:00Z".into()),
                },
                Reaction {
                    key: "like".into(),
                    sender: Reactor {
                        id: None,
                        name: Some("Lee".into())
                    },
                    ts: None,
                },
            ])
        );
        assert_eq!(
            serde_json::to_value(Record::Item(Box::new(item))).unwrap(),
            some
        );
    }

    #[test]
    fn restriction_names() {
        for good in ["corp", "hr_2", "a-b", "0"] {
            assert!(is_restriction_name(good), "{good}");
        }
        for bad in ["", "Corp", "a b", "한글", "a.b", "*"] {
            assert!(!is_restriction_name(bad), "{bad}");
        }
        assert!(is_restriction_name(&"a".repeat(32)));
        assert!(
            !is_restriction_name(&"a".repeat(33)),
            "at most 32 characters"
        );
    }
}

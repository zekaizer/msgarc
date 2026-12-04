#![doc = include_str!("../PROTOCOL.md")]
//!
//! ## This crate
//!
//! The types below are the lines of the protocol. `V` stands for a JSON value that only one side
//! interprets (the cursor, the source configuration, `extra`). [`request`], [`write`] and [`log`]
//! are the plugin's side of the lines; the crate depends on serde and serde_json only.

use std::io::Write;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 2;

/// The contract as a Markdown document, the text that `msgarc plugin protocol` prints.
pub const SPECIFICATION: &str = include_str!("../PROTOCOL.md");

/// A line, without its line ending, may not be longer than this.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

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
}

/// The request line on stdin; another protocol number fails.
pub fn request() -> Result<Request<Value>, String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("reading the request: {e}"))?;
    let request: Request<Value> =
        serde_json::from_str(&line).map_err(|e| format!("the request is not valid: {e}"))?;
    if request.protocol != PROTOCOL_VERSION {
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
}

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

/// One line of the answer to `annotate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Annotation {
    /// The category of the stored item `id`; none when the field is absent.
    Category {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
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
    fn records_are_written_without_empty_optional_fields() {
        let item = Record::Item(Box::new(Item {
            id: "1".into(),
            container: Container {
                id: "c".into(),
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
}

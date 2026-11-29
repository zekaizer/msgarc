#![doc = include_str!("../PROTOCOL.md")]
//!
//! ## This crate
//!
//! The types below are the lines of the protocol. `V` stands for a JSON value that only one side
//! interprets (the cursor, the source configuration, `extra`); the crate depends on serde only.

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

/// The contract as a Markdown document, the text that `msgarc plugin protocol` prints.
pub const SPECIFICATION: &str = include_str!("../PROTOCOL.md");

/// A line, without its line ending, may not be longer than this.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Describe,
    Fetch,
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
}

/// The answer to `describe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Describe {
    pub protocol: u32,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub incremental: bool,
    #[serde(default)]
    pub deletes: bool,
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
    pub labels: Vec<String>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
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
        assert!(item.attachments.is_empty() && item.labels.is_empty() && item.seq.is_none());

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
            r#"{"protocol": 1, "name": "jsonl", "kind": "chat", "labels": ["corp"], "capabilities": {"incremental": true, "deletes": false}}"#,
        )
        .unwrap();
        assert_eq!(describe.labels, ["corp"]);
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
            serde_json::from_str(r#"{"protocol": 1, "name": "x", "kind": "chat"}"#).unwrap();
        assert!(describe.labels.is_empty());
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
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"protocol": 1, "op": "fetch", "source": "chat-main", "cursor": null, "state_dir": "/data/plugin-state/chat-main", "config": {"path": "/exports/chat"}})
        );
        let back: Request<Value> =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(back, request);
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
            labels: vec![],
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

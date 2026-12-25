//! The Teams schema: the databases and stores read, and the fields of their records that the
//! mapping reads.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::de::{self, IgnoredAny};
use serde::{Deserialize, Deserializer};

/// The stores read, as (manager of the database, store). A store is read when its name is the
/// family's or a numbered copy of it such as `replychains-2`.
pub(crate) const CHAINS: (&str, &str) = ("replychain-manager", "replychains");
pub(crate) const CONVERSATIONS: (&str, &str) = ("conversation-manager", "conversations");
pub(crate) const PROFILES: (&str, &str) = ("profiles", "profiles");

/// A Teams database name, `Teams:<manager>:react-web-client:<tenantId>:<userObjectId>:<locale>`,
/// read from the right so that a manager with more parts still parses.
pub(crate) struct TeamsDb<'a> {
    pub(crate) manager: &'a str,
    /// `<tenantId>:<userObjectId>`.
    pub(crate) account: String,
    pub(crate) locale: &'a str,
}

impl<'a> TeamsDb<'a> {
    pub(crate) fn parse(name: &'a str) -> Option<TeamsDb<'a>> {
        let mut parts = name.rsplitn(4, ':');
        let (locale, user, tenant) = (parts.next()?, parts.next()?, parts.next()?);
        let manager = parts
            .next()?
            .strip_prefix("Teams:")?
            .strip_suffix(":react-web-client")?;
        Some(TeamsDb {
            manager,
            account: format!("{tenant}:{user}"),
            locale,
        })
    }
}

/// Whether the store `name` is `family` or a numbered copy of it: `family`, `-`, digits.
pub(crate) fn in_family(name: &str, family: &str) -> bool {
    name == family
        || name
            .strip_prefix(family)
            .and_then(|copy| copy.strip_prefix('-'))
            .is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
}

// The Teams schema: only the fields the mapping reads. A field the mapping needs that has another
// type than below fails the record's decoding. No error text made here holds a value of the record.

/// A record of a `replychains` store: one reply chain of one conversation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReplyChain {
    pub(super) conversation_id: String,
    pub(super) reply_chain_id: String,
    /// Keyed by message id.
    #[serde(default, deserialize_with = "or_default")]
    pub(super) message_map: BTreeMap<String, Message>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Message {
    /// Absent: the key of `messageMap` is the id.
    pub(super) id: Option<Text>,
    /// None when absent, `null` or `undefined`.
    pub(super) version: Option<Version>,
    pub(super) original_arrival_time: Option<Instant>,
    pub(super) creator: Option<String>,
    pub(super) im_display_name: Option<String>,
    pub(super) from_display_name_in_token: Option<String>,
    pub(super) message_type: Option<String>,
    /// Plain text when `messageType` is `Text`, HTML otherwise. `contentType` does not tell them
    /// apart: it is `text` on HTML messages too.
    pub(super) content: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub(super) properties: Properties,
}

#[derive(Deserialize, Default)]
pub(super) struct Properties {
    pub(super) subject: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub(super) files: Files,
    /// Set, and not `0` or blank, when the message was deleted.
    pub(super) deletetime: Option<Text>,
    #[serde(rename = "hardDeleteTime")]
    pub(super) hard_delete_time: Option<Text>,
    pub(super) composetime: Option<Instant>,
    /// When the message was last edited.
    #[serde(default)]
    pub(super) edittime: Lenient<Instant>,
    /// The reactions to the message, grouped by key.
    #[serde(default)]
    pub(super) emotions: Lenient<Emotions>,
}

/// A field the mapping can do without: a value of another shape is `Unreadable` rather than a
/// record of another shape, which would fail the run.
#[derive(Default)]
pub(super) enum Lenient<T> {
    /// Absent, `null` or `undefined`.
    #[default]
    Absent,
    Read(T),
    Unreadable,
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Lenient<T>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written<T> {
            Read(T),
            Other(IgnoredAny),
        }
        Ok(match Option::<Written<T>>::deserialize(deserializer)? {
            None => Lenient::Absent,
            Some(Written::Read(value)) => Lenient::Read(value),
            Some(Written::Other(_)) => Lenient::Unreadable,
        })
    }
}

/// `properties.emotions`: an array of reactions by key, or the same array as JSON text.
#[derive(Default)]
pub(super) struct Emotions(pub(super) Vec<Emotion>);

impl<'de> Deserialize<'de> for Emotions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Emotions, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Array(Vec<Emotion>),
            Json(String),
        }
        match Written::deserialize(deserializer)? {
            Written::Array(emotions) => Ok(Emotions(emotions)),
            Written::Json(text) if blank(&text) => Ok(Emotions::default()),
            Written::Json(text) => serde_json::from_str(&text).map(Emotions).map_err(|_| {
                de::Error::custom("properties.emotions is not the JSON text of an array")
            }),
        }
    }
}

/// One key of `properties.emotions` with the people who reacted with it.
#[derive(Deserialize)]
pub(super) struct Emotion {
    pub(super) key: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub(super) users: Vec<EmotionUser>,
}

#[derive(Deserialize)]
pub(super) struct EmotionUser {
    pub(super) mri: Option<String>,
    pub(super) time: Option<Instant>,
}

/// `properties.files`: an array of file references, or the same array as JSON text. A hole or a
/// `null` among them is no reference and is dropped.
#[derive(Default)]
pub(super) struct Files(pub(super) Vec<FileRef>);

impl<'de> Deserialize<'de> for Files {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Files, D::Error> {
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "an array of file references or the JSON text of one"
        )]
        enum Written {
            Array(Vec<Option<FileRef>>),
            Json(String),
        }
        let files: Vec<Option<FileRef>> = match Written::deserialize(deserializer)? {
            Written::Array(files) => files,
            Written::Json(text) if blank(&text) => Vec::new(),
            // Not serde_json's own text: for a value of another type it quotes the value.
            Written::Json(text) => serde_json::from_str(&text).map_err(|error| {
                de::Error::custom(format_args!(
                    "properties.files is not the JSON text of an array of file references: {:?} error at line {}, column {}",
                    error.classify(),
                    error.line(),
                    error.column()
                ))
            })?,
        };
        Ok(Files(files.into_iter().flatten().collect()))
    }
}

/// An attachment is named by `fileName`, else `title`; a reference with neither is left out.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FileRef {
    pub(super) file_name: Option<String>,
    pub(super) title: Option<String>,
}

/// A record of the `conversations` store.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Conversation {
    pub(super) id: String,
    /// `Chat`, `Meeting`, `Space`, `StreamOfNotes`, …
    #[serde(rename = "type")]
    pub(super) kind: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub(super) thread_properties: ThreadProperties,
    pub(super) chat_title: Option<ChatTitle>,
}

#[derive(Deserialize, Default)]
pub(super) struct ThreadProperties {
    pub(super) topic: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChatTitle {
    pub(super) short_title: Option<String>,
    pub(super) long_title: Option<String>,
    pub(super) has_unknown_user_in_short_title: Option<bool>,
}

/// A record of the `profiles` store.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Profile {
    pub(super) mri: String,
    pub(super) display_name: Option<String>,
}

/// A field that is absent, `null` or `undefined` reads as its default.
fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A value Teams writes as a string in one record and as a number in another. Every JavaScript
/// number is a double, so `f64` holds each as written.
#[derive(Deserialize)]
#[serde(untagged, expecting = "a string or a number")]
enum Scalar {
    Text(String),
    Number(f64),
}

/// A `Scalar` read as text: the string, or the number's decimal digits.
#[derive(Deserialize)]
#[serde(from = "Scalar")]
pub(super) struct Text(pub(super) String);

impl From<Scalar> for Text {
    fn from(scalar: Scalar) -> Text {
        match scalar {
            Scalar::Text(text) => Text(text),
            Scalar::Number(number) => Text(number.to_string()),
        }
    }
}

/// A `Scalar` read as a time: ISO 8601 text, or milliseconds since 1970 as a number or as digits.
/// Parsed by the mapping, not by the decoder, so that an unreadable time leaves the message out
/// instead of failing its record.
#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct Instant(Scalar);

impl Instant {
    /// The time, when jiff, and so the host, reads it.
    pub(super) fn timestamp(&self) -> Option<Timestamp> {
        let millis = match &self.0 {
            Scalar::Text(text) => match text.trim().parse() {
                Ok(time) => return Some(time),
                Err(_) => text.trim().parse().ok()?,
            },
            Scalar::Number(millis) if millis.is_finite() => *millis as i64,
            Scalar::Number(_) => return None,
        };
        Timestamp::from_millisecond(millis).ok()
    }
}

/// A message's `version`: the stamp Teams raises when the message is edited or deleted, a number
/// or a string of digits. 0 when it is blank or anything else, as for a message without one, so
/// that such a message is ordered by the sequence of its record alone.
pub(super) struct Version(pub(super) u64);

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Version, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Scalar(Scalar),
            Other(IgnoredAny),
        }
        Ok(Version(match Written::deserialize(deserializer)? {
            Written::Scalar(Scalar::Text(digits)) => digits.trim().parse().unwrap_or(0),
            // `as` gives 0 for a negative number and for NaN.
            Written::Scalar(Scalar::Number(number)) => number as u64,
            Written::Other(_) => 0,
        }))
    }
}

pub(super) fn blank(text: &str) -> bool {
    text.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use msgarc_protocol::Sender;
    use serde_json::json;

    use super::*;
    use crate::teams::Guard;
    use crate::teams::testing::{MEETING, SENT, account, only_item};

    #[test]
    fn files_text_that_is_not_the_array_fails_the_record_without_showing_it() {
        for files in [
            "[{\"fileName\": \"secret-plan.docx\"",
            "[\"secret-plan.docx\"]",
            "secret-plan.docx",
        ] {
            let error = serde_json::from_value::<ReplyChain>(json!({
                "conversationId": MEETING, "replyChainId": "1001",
                "messageMap": {"1001": {"properties": {"files": files}}},
            }))
            .err()
            .unwrap_or_else(|| panic!("{files} is accepted"))
            .to_string();
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn absent_and_null_parts_of_a_record_read_as_empty() {
        let chain: ReplyChain = serde_json::from_value(json!({
            "conversationId": MEETING, "replyChainId": "1001",
            "messageMap": {"1001": {
                "originalArrivalTime": SENT, "content": "<p>bare</p>", "properties": null,
            }},
        }))
        .unwrap();
        let item = only_item(&account(vec![(1, chain)]));
        assert_eq!(item.text, "bare");
        assert_eq!(
            item.sender,
            Sender {
                id: None,
                name: String::new()
            }
        );
        for empty in [
            json!({"conversationId": MEETING, "replyChainId": "1002"}),
            json!({"conversationId": MEETING, "replyChainId": "1002", "messageMap": null}),
        ] {
            let chain: ReplyChain = serde_json::from_value(empty).unwrap();
            assert!(
                account(vec![(1, chain)])
                    .fetch(&Guard::default())
                    .records
                    .is_empty()
            );
        }
    }

    #[test]
    fn a_field_the_mapping_needs_of_another_type_fails_the_record() {
        assert!(
            serde_json::from_value::<ReplyChain>(
                json!({"conversationId": 7, "replyChainId": "1001", "messageMap": {}})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ReplyChain>(json!({
                "conversationId": MEETING, "replyChainId": "1001",
                "messageMap": {"1001": {"originalArrivalTime": {"at": 1}}},
            }))
            .is_err()
        );
        assert!(serde_json::from_value::<Conversation>(json!({"type": "Chat"})).is_err());
        assert!(serde_json::from_value::<Profile>(json!({"displayName": "Dana Example"})).is_err());
    }

    #[test]
    fn a_database_name_gives_its_manager_account_and_locale() {
        let db = TeamsDb::parse(
            "Teams:replychain-manager:react-web-client:11111111-1111-4111-8111-111111111111:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa:en-us",
        )
        .unwrap();
        assert_eq!(
            (db.manager, db.account.as_str(), db.locale),
            (
                "replychain-manager",
                "11111111-1111-4111-8111-111111111111:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "en-us"
            )
        );
        let parts = TeamsDb::parse("Teams:sync:state-manager:react-web-client:t:u:ko-kr").unwrap();
        assert_eq!(
            (parts.manager, parts.account.as_str(), parts.locale),
            ("sync:state-manager", "t:u", "ko-kr")
        );
        for other in [
            "filler:synthetic",
            "Teams:profiles:react-web-client:t:u",
            "Teams:react-web-client:t:u:en-us",
            "Other:profiles:react-web-client:t:u:en-us",
            "Teams:profiles:another-client:t:u:en-us",
            "",
        ] {
            assert!(TeamsDb::parse(other).is_none(), "{other}");
        }
    }

    #[test]
    fn a_store_family_is_the_store_and_its_numbered_copies() {
        for (name, expected) in [
            ("replychains", true),
            ("replychains-2", true),
            ("replychains-10", true),
            ("replychains-", false),
            ("replychains-x", false),
            ("replychains2", false),
            ("replychains-2-3", false),
            ("replychain", false),
            ("conversations", false),
        ] {
            assert_eq!(in_family(name, CHAINS.1), expected, "{name}");
        }
    }
}

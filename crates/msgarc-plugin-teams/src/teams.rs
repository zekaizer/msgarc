//! The Teams schema and its mapping to records of protocol v2: what a reply chain, a conversation
//! and a profile hold, how the copies of one account merge, and what each message becomes.
//! Nothing here knows how the cache stores a value: the read decodes the records of the stores
//! below and offers them to an `Account`.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use jiff::Timestamp;
use jiff::tz::Offset;
use msgarc_protocol::{Attachment, Container, Item, Reaction, Reactor, Record, Sender};
use serde::de::{self, IgnoredAny};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::html;

/// Names the category rule of `category`. Change it whenever an item may get another category.
pub const ANNOTATOR: &str = "teams-1";

/// A `text` is cut at this many characters, so that no item line reaches the protocol's 8 MB.
const TEXT_CHARS: usize = 1_000_000;

/// The reactions of an item are cut, in their order, where their JSON would pass this many bytes.
const REACTIONS_BYTES: usize = 700_000;

/// Limits of the other fields of an item, so that its line stays under the protocol's 8,388,608
/// bytes with every character escaped in JSON as six bytes: the text 6,000,000, the attachments
/// about 1,550,000, the reactions 700,000, the names and ids together under 61,000.
const MAX_NAME_CHARS: usize = 1_000;
const MAX_ATTACHMENTS: usize = 1_000;
const MAX_ATTACHMENT_NAME_CHARS: usize = 255;
/// A conversation id or message id longer than this names no message: ids are stored as they
/// are, never cut, so that a message keeps its id.
const MAX_ID_CHARS: usize = 1_000;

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

/// The data of one account, merged over its database sets (one per display language) and over the
/// numbered copies of a store (`replychains`, `replychains-2`, …).
///
/// One LevelDB numbers every write of every database, so the sequence of the record a value came
/// in orders the copies of a conversation and of a profile. A reply chain is stored as a whole, in
/// each database set and store at its own time, so a record with a higher sequence can hold an
/// older copy of a message: the copies of a message are ordered by the message's `version` first.
#[derive(Default)]
pub(crate) struct Account {
    /// The (manager, locale) of each database read.
    databases: BTreeSet<(String, String)>,
    /// Stamped (`version`, sequence).
    messages: Newest<MessageKey, (u64, u64), Posted>,
    /// The messages of which two copies have another `version`: the older copy may be all that is
    /// left once the client drops the newer one.
    disputed: BTreeSet<MessageKey>,
    conversations: Newest<String, u64, Conversation>,
    /// Display names by MRI.
    profiles: Newest<String, u64, String>,
}

impl Account {
    /// Counts `db` among the databases and display languages the account was read from.
    pub(crate) fn database(&mut self, db: &TeamsDb<'_>) {
        self.databases
            .insert((db.manager.to_string(), db.locale.to_string()));
    }

    /// Merges the messages of a record of a `replychains` store, read at `sequence`.
    pub(crate) fn offer_chain(&mut self, sequence: u64, chain: ReplyChain) {
        for (id, message) in chain.message_map {
            let key = MessageKey {
                conversation: chain.conversation_id.clone(),
                message: match &message.id {
                    Some(Text(written)) if !blank(written) => written.clone(),
                    _ => id,
                },
            };
            let posted = Posted {
                chain: chain.reply_chain_id.clone(),
                message,
            };
            let version = posted.message.version.0;
            if let Some(((held, _), _)) = self.messages.map.get(&key)
                && *held != version
            {
                self.disputed.insert(MessageKey {
                    conversation: key.conversation.clone(),
                    message: key.message.clone(),
                });
            }
            self.messages.offer(key, (version, sequence), posted);
        }
    }

    /// Merges a record of the `conversations` store, read at `sequence`.
    pub(crate) fn offer_conversation(&mut self, sequence: u64, conversation: Conversation) {
        self.conversations
            .offer(conversation.id.clone(), sequence, conversation);
    }

    /// Merges a record of the `profiles` store, read at `sequence`.
    pub(crate) fn offer_profile(&mut self, sequence: u64, profile: Profile) {
        self.profiles.offer(
            profile.mri,
            sequence,
            profile.display_name.unwrap_or_default(),
        );
    }

    /// Every message of the account as the archive takes it, in the order of conversation id and
    /// message id.
    ///
    /// A message whose `version` in the cache is lower than the one `guard` holds is not written
    /// from the cache: a deletion is written again, and an edit is left as the archive has it and
    /// counted. The guard for the next run adds the version written of each message whose copies
    /// disagree, and keeps what `guard` holds.
    pub(crate) fn fetch(&self, guard: &Guard) -> Fetched {
        let mut fetched = Fetched {
            guard: guard.clone(),
            ..Fetched::default()
        };
        for (key, ((version, _), posted)) in &self.messages.map {
            let id = key.id();
            if let Some(&Newer(newer, deleted)) = guard.get(&id)
                && newer > *version
            {
                if deleted {
                    fetched.records.push(Record::Delete { id });
                } else {
                    fetched.older += 1;
                }
                continue;
            }
            let mapped = self.record(key, posted);
            if *version > 0 && self.disputed.contains(key) && !matches!(mapped, Mapped::Unnamed) {
                let deleted = matches!(mapped, Mapped::Deleted);
                fetched.guard.insert(id, Newer(*version, deleted));
            }
            match mapped {
                Mapped::Item {
                    item,
                    cut,
                    cut_reactions,
                    ..
                } => {
                    fetched.unread_reactions += u64::from(item.reactions.is_none());
                    fetched.records.push(Record::Item(item));
                    fetched.cut += u64::from(cut);
                    fetched.cut_reactions += u64::from(cut_reactions);
                }
                Mapped::Deleted => fetched.records.push(Record::Delete { id: key.id() }),
                Mapped::NoTime => fetched.without_time += 1,
                Mapped::Empty => fetched.empty += 1,
                Mapped::Unnamed => fetched.unnamed += 1,
            }
        }
        fetched
    }

    /// The account's lines of `--stats`, one `key: value` per line: databases, display languages,
    /// conversations by type, reply chains, messages and messages by type, copies merged away,
    /// deleted, without a time, left out as empty, left out for their ids, sender names from a
    /// profile, items edited, items with reactions, reactions, items whose reactions do not read,
    /// the first and the last day, and items by month.
    ///
    /// `messages` is the sum of `deleted`, `without a time`, `left out as empty`, `left out for their
    /// ids` and the months:
    /// days and months are those, in UTC, of the items `fetch` writes. Every count is derived from
    /// the merged data but `copies merged away`, which counts what the merge dropped. Never a name,
    /// an id, a title or a text: message and conversation types are Teams' own constants.
    pub(crate) fn stats(&self) -> impl fmt::Display + '_ {
        Stats(self)
    }

    /// What one message is to the archive.
    ///
    /// `id` is `<conversationId>/<messageId>`: message ids are arrival times in milliseconds, unique
    /// within a conversation only, and conversation ids hold `:` and `@` but never `/`. `reply_to`
    /// is `<conversationId>/<replyChainId>` when the message is not the root of its chain, else
    /// `<conversationId>/<the message its body quotes>`. `sender.name` is `imDisplayName`, else
    /// `fromDisplayNameInToken`, else the profile of `creator`, else `creator`, each when not blank.
    /// `ts` is `originalArrivalTime`, else `properties.composetime`. `extra` is
    /// `{"message_type": …}`, and `category` comes from it.
    fn record(&self, key: &MessageKey, posted: &Posted) -> Mapped {
        if !names(&key.conversation) || !names(&key.message) {
            return Mapped::Unnamed;
        }
        let message = &posted.message;
        let properties = &message.properties;
        if [&properties.deletetime, &properties.hard_delete_time]
            .into_iter()
            .flatten()
            .any(|Text(mark)| !blank(mark) && mark.trim() != "0")
        {
            return Mapped::Deleted;
        }
        let Some(sent) = [&message.original_arrival_time, &properties.composetime]
            .into_iter()
            .flatten()
            .find_map(Instant::timestamp)
        else {
            return Mapped::NoTime;
        };
        let content = message.content.as_deref().unwrap_or_default();
        let (mut text, quoted) = match message.message_type.as_deref() {
            Some("Text") => (content.to_string(), None),
            _ => html::text(content),
        };
        let attachments: Vec<Attachment> = properties
            .files
            .0
            .iter()
            .filter_map(|file| present(&file.file_name).or(present(&file.title)))
            .take(MAX_ATTACHMENTS)
            .map(|name| Attachment {
                name: first(name, MAX_ATTACHMENT_NAME_CHARS),
                ..Attachment::default()
            })
            .collect();
        if blank(&text) && attachments.is_empty() {
            return Mapped::Empty;
        }
        let cut = text.char_indices().nth(TEXT_CHARS).map(|(at, _)| at);
        if let Some(at) = cut {
            text.truncate(at);
        }
        let creator = present(&message.creator);
        let profile_of = |mri: &str| {
            self.profiles
                .map
                .get(mri)
                .map(|(_, name)| name.as_str())
                .filter(|name| !blank(name))
        };
        let profile = creator.and_then(profile_of);
        let mut cut_reactions = false;
        let reactions = match &properties.emotions {
            Lenient::Absent => Some(Vec::new()),
            Lenient::Read(Emotions(emotions)) => {
                let mut reactions = Vec::new();
                let mut bytes = 0usize;
                'emotions: for emotion in emotions {
                    let Some(key) = present(&emotion.key) else {
                        continue;
                    };
                    let key = first(key, msgarc_protocol::MAX_REACTION_KEY_CHARS);
                    for user in &emotion.users {
                        let Some(mri) = present(&user.mri) else {
                            continue;
                        };
                        let reaction = Reaction {
                            key: key.clone(),
                            sender: Reactor {
                                id: Some(first(mri, MAX_ID_CHARS)),
                                name: profile_of(mri).map(|name| first(name, MAX_NAME_CHARS)),
                            },
                            ts: user
                                .time
                                .as_ref()
                                .and_then(Instant::timestamp)
                                .map(|time| time.to_string()),
                        };
                        // The reaction and the comma before the next.
                        let length = serde_json::to_string(&reaction)
                            .map_or(usize::MAX, |json| json.len() + 1);
                        bytes = bytes.saturating_add(length);
                        if bytes > REACTIONS_BYTES {
                            cut_reactions = true;
                            break 'emotions;
                        }
                        reactions.push(reaction);
                    }
                }
                Some(reactions)
            }
            Lenient::Unreadable => None,
        };
        let edited = match &properties.edittime {
            Lenient::Read(edited) => edited.timestamp().filter(|time| time.as_millisecond() > 0),
            Lenient::Absent | Lenient::Unreadable => None,
        };
        let written =
            present(&message.im_display_name).or(present(&message.from_display_name_in_token));
        let replied = if posted.chain == key.message {
            quoted
        } else {
            Some(posted.chain.clone())
        }
        .filter(|message| names(message));
        let mut item = Item {
            id: key.id(),
            reference: None,
            container: Container {
                id: key.conversation.clone(),
                aliases: Vec::new(),
                name: self
                    .conversations
                    .map
                    .get(&key.conversation)
                    .and_then(|(_, conversation)| Account::title(conversation))
                    .map(|name| first(&name, MAX_NAME_CHARS)),
            },
            sender: Sender {
                id: creator.map(|mri| first(mri, MAX_ID_CHARS)),
                name: first(
                    written.or(profile).or(creator).unwrap_or_default(),
                    MAX_NAME_CHARS,
                ),
            },
            ts: sent.to_string(),
            seq: None,
            text,
            title: present(&properties.subject).map(|subject| first(subject, MAX_NAME_CHARS)),
            reply_to: replied.map(|message| format!("{}/{message}", key.conversation)),
            attachments,
            recipients: Vec::new(),
            folder: None,
            extra: message
                .message_type
                .as_ref()
                .map(|kind| json!({"message_type": first(kind, MAX_NAME_CHARS)})),
            restrictions: Vec::new(),
            category: None,
            edited_ts: edited.map(|time| time.to_string()),
            reactions,
        };
        item.category = category(&item);
        Mapped::Item {
            item: Box::new(item),
            sent,
            cut: cut.is_some(),
            cut_reactions,
            named_by_profile: written.is_none() && profile.is_some(),
        }
    }

    /// `threadProperties.topic`; else `chatTitle.shortTitle` unless Teams marks it as naming an
    /// unknown member; else `chatTitle.longTitle`; None when all are blank.
    fn title(conversation: &Conversation) -> Option<String> {
        let chat = conversation.chat_title.as_ref();
        present(&conversation.thread_properties.topic)
            .or(chat
                .filter(|chat| chat.has_unknown_user_in_short_title != Some(true))
                .and_then(|chat| present(&chat.short_title)))
            .or(chat.and_then(|chat| present(&chat.long_title)))
            .map(str::to_string)
    }
}

/// What earlier runs wrote of the messages whose copies disagreed, by item id: the message that a
/// later run finds only in an older copy, since the newer one left the cache, is not written again
/// from that copy.
pub(crate) type Guard = BTreeMap<String, Newer>;

/// The `version` that was written of a message, and whether it was a deletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Newer(pub(crate) u64, pub(crate) bool);

/// The answer of an account to `fetch`.
#[derive(Default)]
pub(crate) struct Fetched {
    /// An `item` per message, or a `delete` when Teams marked it deleted.
    pub(crate) records: Vec<Record<Value>>,
    /// Messages left out because neither of their times reads.
    pub(crate) without_time: u64,
    /// Messages left out because they have no text and no attachment.
    pub(crate) empty: u64,
    /// Items whose text was cut at `TEXT_CHARS`.
    pub(crate) cut: u64,
    /// Messages left out because their conversation id or message id is empty or longer than
    /// `MAX_ID_CHARS`.
    pub(crate) unnamed: u64,
    /// Messages left out because the guard holds a newer version of them than the cache does.
    pub(crate) older: u64,
    /// Items written without reactions, since `properties.emotions` does not read.
    pub(crate) unread_reactions: u64,
    /// Items whose reactions were cut at `REACTIONS_BYTES`.
    pub(crate) cut_reactions: u64,
    /// The guard for the next run.
    pub(crate) guard: Guard,
}

/// What a message is to the archive. `Unnamed` is decided first, then `Deleted`, `NoTime` and
/// `Empty`.
enum Mapped {
    Item {
        item: Box<Item<Value>>,
        /// The time `ts` holds.
        sent: Timestamp,
        cut: bool,
        cut_reactions: bool,
        named_by_profile: bool,
    },
    /// Teams marked it deleted: `properties.deletetime` or `hardDeleteTime` is neither blank nor `0`.
    Deleted,
    /// Neither time reads, and the protocol requires `ts`.
    NoTime,
    /// No text and no attachment, whatever its type.
    Empty,
    /// Its conversation id or its message id is empty or longer than `MAX_ID_CHARS`.
    Unnamed,
}

/// Whether `id` can name a conversation or a message: not empty, at most `MAX_ID_CHARS`.
fn names(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= MAX_ID_CHARS
}

/// The first `n` characters of `text`.
fn first(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Per key, the value with the greatest stamp, and how many copies lost to it.
struct Newest<K, S, V> {
    map: BTreeMap<K, (S, V)>,
    copies: u64,
}

impl<K: Ord, S: Ord, V> Newest<K, S, V> {
    /// Keeps `value` unless the key holds a value with a greater stamp. No two records share a
    /// sequence, and a record holds a key once, so there are no ties.
    fn offer(&mut self, key: K, stamp: S, value: V) {
        match self.map.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert((stamp, value));
            }
            Entry::Occupied(mut entry) => {
                self.copies += 1;
                if stamp > entry.get().0 {
                    entry.insert((stamp, value));
                }
            }
        }
    }
}

impl<K, S, V> Default for Newest<K, S, V> {
    fn default() -> Self {
        Newest {
            map: BTreeMap::new(),
            copies: 0,
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct MessageKey {
    conversation: String,
    message: String,
}

impl MessageKey {
    /// The `id` of the message's item.
    fn id(&self) -> String {
        format!("{}/{}", self.conversation, self.message)
    }
}

/// A message and the reply chain whose record held it.
struct Posted {
    chain: String,
    message: Message,
}

// The Teams schema: only the fields the mapping reads. A field the mapping needs that has another
// type than below fails the record's decoding. No error text made here holds a value of the record.

/// A record of a `replychains` store: one reply chain of one conversation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReplyChain {
    conversation_id: String,
    reply_chain_id: String,
    /// Keyed by message id.
    #[serde(default, deserialize_with = "or_default")]
    message_map: BTreeMap<String, Message>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    /// Absent: the key of `messageMap` is the id.
    id: Option<Text>,
    #[serde(default)]
    version: Version,
    original_arrival_time: Option<Instant>,
    creator: Option<String>,
    im_display_name: Option<String>,
    from_display_name_in_token: Option<String>,
    message_type: Option<String>,
    /// Plain text when `messageType` is `Text`, HTML otherwise. `contentType` does not tell them
    /// apart: it is `text` on HTML messages too.
    content: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    properties: Properties,
}

#[derive(Deserialize, Default)]
struct Properties {
    subject: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    files: Files,
    /// Set, and not `0` or blank, when the message was deleted.
    deletetime: Option<Text>,
    #[serde(rename = "hardDeleteTime")]
    hard_delete_time: Option<Text>,
    composetime: Option<Instant>,
    /// When the message was last edited.
    #[serde(default)]
    edittime: Lenient<Instant>,
    /// The reactions to the message, grouped by key.
    #[serde(default)]
    emotions: Lenient<Emotions>,
}

/// A field the mapping can do without: a value of another shape is `Unreadable` rather than a
/// record of another shape, which would fail the run.
#[derive(Default)]
enum Lenient<T> {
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
struct Emotions(Vec<Emotion>);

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
struct Emotion {
    key: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    users: Vec<EmotionUser>,
}

#[derive(Deserialize)]
struct EmotionUser {
    mri: Option<String>,
    time: Option<Instant>,
}

/// `properties.files`: an array of file references, or the same array as JSON text.
#[derive(Default)]
struct Files(Vec<FileRef>);

impl<'de> Deserialize<'de> for Files {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Files, D::Error> {
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "an array of file references or the JSON text of one"
        )]
        enum Written {
            Array(Vec<FileRef>),
            Json(String),
        }
        match Written::deserialize(deserializer)? {
            Written::Array(files) => Ok(Files(files)),
            Written::Json(text) if blank(&text) => Ok(Files::default()),
            // Not serde_json's own text: for a value of another type it quotes the value.
            Written::Json(text) => serde_json::from_str(&text).map(Files).map_err(|error| {
                de::Error::custom(format_args!(
                    "properties.files is not the JSON text of an array of file references: {:?} error at line {}, column {}",
                    error.classify(),
                    error.line(),
                    error.column()
                ))
            }),
        }
    }
}

/// An attachment is named by `fileName`, else `title`; a reference with neither is left out.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileRef {
    file_name: Option<String>,
    title: Option<String>,
}

/// A record of the `conversations` store.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Conversation {
    id: String,
    /// `Chat`, `Meeting`, `Space`, `StreamOfNotes`, …
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    thread_properties: ThreadProperties,
    chat_title: Option<ChatTitle>,
}

#[derive(Deserialize, Default)]
struct ThreadProperties {
    topic: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatTitle {
    short_title: Option<String>,
    long_title: Option<String>,
    has_unknown_user_in_short_title: Option<bool>,
}

/// A record of the `profiles` store.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Profile {
    mri: String,
    display_name: Option<String>,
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
struct Text(String);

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
struct Instant(Scalar);

impl Instant {
    /// The time, when jiff, and so the host, reads it.
    fn timestamp(&self) -> Option<Timestamp> {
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
/// or a string of digits. 0 when it is absent, blank or anything else, so that such a message is
/// ordered by the sequence of its record alone.
#[derive(Default)]
struct Version(u64);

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

struct Stats<'a>(&'a Account);

impl fmt::Display for Stats<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let account = self.0;
        let locales: BTreeSet<&str> = account
            .databases
            .iter()
            .map(|(_, locale)| locale.as_str())
            .collect();
        writeln!(f, "databases: {}", account.databases.len())?;
        writeln!(f, "display languages: {}", locales.len())?;
        let conversations = account.conversations.map.values();
        for (kind, count) in by_type(conversations.map(|(_, conversation)| &conversation.kind)) {
            writeln!(f, "conversations {kind}: {count}")?;
        }

        let mut chains = BTreeSet::new();
        let mut days = BTreeSet::new();
        let mut months = BTreeMap::<_, u64>::new();
        let (mut deleted, mut without_time, mut empty, mut unnamed, mut named_by_profile) =
            (0, 0, 0, 0, 0);
        let (mut edited, mut reacted, mut reactions, mut unread_reactions) = (0, 0, 0, 0);
        for (key, (_, posted)) in &account.messages.map {
            chains.insert((&key.conversation, &posted.chain));
            match account.record(key, posted) {
                Mapped::Item {
                    item,
                    sent,
                    named_by_profile: by_profile,
                    ..
                } => {
                    edited += u64::from(item.edited_ts.is_some());
                    match &item.reactions {
                        Some(stated) => {
                            reacted += u64::from(!stated.is_empty());
                            reactions += stated.len() as u64;
                        }
                        None => unread_reactions += 1,
                    }
                    let day = Offset::UTC.to_datetime(sent).date();
                    days.insert(day);
                    *months.entry((day.year(), day.month())).or_default() += 1;
                    named_by_profile += u64::from(by_profile);
                }
                Mapped::Deleted => deleted += 1,
                Mapped::NoTime => without_time += 1,
                Mapped::Empty => empty += 1,
                Mapped::Unnamed => unnamed += 1,
            }
        }
        writeln!(f, "reply chains: {}", chains.len())?;
        writeln!(f, "messages: {}", account.messages.map.len())?;
        let messages = account.messages.map.values();
        for (kind, count) in by_type(messages.map(|(_, posted)| &posted.message.message_type)) {
            writeln!(f, "messages {kind}: {count}")?;
        }
        writeln!(f, "copies merged away: {}", account.messages.copies)?;
        writeln!(f, "deleted: {deleted}")?;
        writeln!(f, "without a time: {without_time}")?;
        writeln!(f, "left out as empty: {empty}")?;
        writeln!(f, "left out for their ids: {unnamed}")?;
        writeln!(f, "sender names from a profile: {named_by_profile}")?;
        writeln!(f, "edited: {edited}")?;
        writeln!(f, "with reactions: {reacted}")?;
        writeln!(f, "reactions: {reactions}")?;
        writeln!(f, "reactions that do not read: {unread_reactions}")?;
        if let (Some(first), Some(last)) = (days.first(), days.last()) {
            writeln!(f, "first day: {first}")?;
            writeln!(f, "last day: {last}")?;
        }
        for ((year, month), count) in months {
            writeln!(f, "month {year:04}-{month:02}: {count}")?;
        }
        Ok(())
    }
}

/// How many of `types` there are of each type, `(none)` standing for an absent one.
fn by_type<'a>(types: impl Iterator<Item = &'a Option<String>>) -> BTreeMap<&'a str, u64> {
    let mut counts = BTreeMap::new();
    for kind in types {
        *counts
            .entry(kind.as_deref().unwrap_or("(none)"))
            .or_default() += 1;
    }
    counts
}

fn blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// The text of a field that is set and not blank.
fn present(field: &Option<String>) -> Option<&str> {
    field.as_deref().filter(|text| !blank(text))
}

/// `noise/system` for what Teams writes about a conversation rather than in it: an `extra.message_type`
/// that starts with `Event/`, `ThreadActivity/` or `RichText/Media_`; none otherwise. Reads the item
/// record alone, so that `annotate` gives a stored item what `fetch` gave it.
pub fn category(item: &Item<Value>) -> Option<String> {
    let kind = item.extra.as_ref()?.get("message_type")?.as_str()?;
    ["Event/", "ThreadActivity/", "RichText/Media_"]
        .iter()
        .any(|system| kind.starts_with(system))
        .then(|| "noise/system".to_string())
}

#[cfg(test)]
mod tests {
    use msgarc_protocol::{Attachment, Container, Sender};
    use serde_json::json;

    use super::*;

    const MEETING: &str = "19:meeting_synthetic0001@thread.v2";
    const CHANNEL: &str = "19:channel_synthetic0001@thread.v2";
    const ANN: &str = "8:orgid:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const DANA: &str = "8:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    const SENT: &str = "2026-09-21T03:00:00.000Z";

    /// A message from Ann as `tests/golden/dataset.js` shapes one, with the fields of `more` in
    /// place of its own.
    fn message(id: &str, more: Value) -> Value {
        let mut message = json!({
            "id": id, "version": id, "clientMessageId": format!("c{id}"), "conversationId": MEETING,
            "parentMessageId": id, "sequenceId": 1, "originalArrivalTime": SENT,
            "clientArrivalTime": SENT, "creator": ANN, "imDisplayName": "Ann Example",
            "isSentByCurrentUser": true, "messageType": "RichText/Html", "contentType": "text",
            "content": "<p>Got it</p>", "properties": {"composetime": SENT},
        });
        let Value::Object(more) = more else {
            panic!("more is an object")
        };
        message.as_object_mut().unwrap().extend(more);
        message
    }

    fn chain(conversation: &str, id: &str, messages: &[Value]) -> ReplyChain {
        let map: serde_json::Map<String, Value> = messages
            .iter()
            .map(|message| (message["id"].as_str().unwrap().to_string(), message.clone()))
            .collect();
        serde_json::from_value(json!({
            "conversationId": conversation, "replyChainId": id,
            "latestDeliveryTime": 1790000100002u64, "messageMap": map,
        }))
        .unwrap()
    }

    /// An account that read each chain at the sequence beside it.
    fn account(chains: Vec<(u64, ReplyChain)>) -> Account {
        let mut account = Account::default();
        for (sequence, chain) in chains {
            account.offer_chain(sequence, chain);
        }
        account
    }

    /// An account whose only message is `message`, the root of its chain in the meeting.
    fn posted(message: Value) -> Account {
        let id = message["id"].as_str().unwrap().to_string();
        account(vec![(1, chain(MEETING, &id, &[message]))])
    }

    fn conversation(value: Value) -> Conversation {
        serde_json::from_value(value).unwrap()
    }

    fn profile(mri: &str, name: &str) -> Profile {
        serde_json::from_value(json!({"mri": mri, "displayName": name})).unwrap()
    }

    fn items(account: &Account) -> Vec<Item<Value>> {
        account
            .fetch(&Guard::default())
            .records
            .into_iter()
            .map(|record| match record {
                Record::Item(item) => *item,
                other => panic!("not an item: {other:?}"),
            })
            .collect()
    }

    fn only_item(account: &Account) -> Item<Value> {
        let [item] = <[Item<Value>; 1]>::try_from(items(account)).expect("one item");
        item
    }

    fn time(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn reaction(key: &str, mri: &str, name: Option<&str>, at: Option<&str>) -> Reaction {
        Reaction {
            key: key.to_string(),
            sender: Reactor {
                id: Some(mri.to_string()),
                name: name.map(str::to_string),
            },
            ts: at.map(str::to_string),
        }
    }

    #[test]
    fn r52_the_edit_time_and_the_reactions_of_a_message_go_with_its_item() {
        let emotions = json!([
            {"key": "like", "users": [
                {"mri": ANN, "time": 1790000200000u64, "value": "1"},
                {"mri": DANA, "time": "1790000300000"},
            ]},
            {"key": "heart", "users": [{"mri": DANA}, {"mri": " "}, {"time": 1790000300000u64}]},
            {"key": " ", "users": [{"mri": ANN}]},
            {"key": "k".repeat(129), "users": [{"mri": ANN, "time": "soon"}]},
        ]);
        for emotions in [emotions.clone(), json!(emotions.to_string())] {
            let mut account = posted(message(
                "1790000100003",
                json!({"properties": {"composetime": SENT, "edittime": "1790000900000", "emotions": emotions}}),
            ));
            account.offer_profile(1, profile(ANN, "Ann Example"));
            let item = only_item(&account);
            assert_eq!(item.edited_ts.as_deref(), Some("2026-09-21T14:28:20Z"));
            assert_eq!(
                item.reactions,
                Some(vec![
                    reaction(
                        "like",
                        ANN,
                        Some("Ann Example"),
                        Some("2026-09-21T14:16:40Z")
                    ),
                    reaction("like", DANA, None, Some("2026-09-21T14:18:20Z")),
                    reaction("heart", DANA, None, None),
                    reaction(&"k".repeat(128), ANN, Some("Ann Example"), None),
                ])
            );
        }
    }

    #[test]
    fn r52_a_message_without_emotions_has_none_and_one_whose_emotions_do_not_read_has_them_unknown()
    {
        let reactions = |properties: Value| {
            let account = posted(message("1790000100003", json!({"properties": properties})));
            let fetched = account.fetch(&Guard::default());
            let [Record::Item(item)] = <[Record<Value>; 1]>::try_from(fetched.records).unwrap()
            else {
                panic!("not an item")
            };
            (item.reactions, fetched.unread_reactions)
        };
        assert_eq!(reactions(json!({"composetime": SENT})), (Some(vec![]), 0));
        assert_eq!(
            reactions(json!({"composetime": SENT, "emotions": null})),
            (Some(vec![]), 0)
        );
        assert_eq!(
            reactions(json!({"composetime": SENT, "emotions": []})),
            (Some(vec![]), 0)
        );
        assert_eq!(
            reactions(json!({"composetime": SENT, "emotions": ""})),
            (Some(vec![]), 0)
        );
        for unreadable in [
            json!({"like": 1}),
            json!("not json"),
            json!([{"key": "like", "users": 3}]),
            json!([{"key": 7, "users": []}]),
        ] {
            assert_eq!(
                reactions(json!({"composetime": SENT, "emotions": unreadable})),
                (None, 1),
                "{unreadable}"
            );
        }
    }

    #[test]
    fn r52_reactions_are_cut_in_their_order_where_their_json_would_pass_its_bytes() {
        let mri = |i: usize| format!("8:orgid:{i:08}");
        let each = serde_json::to_string(&reaction("like", &mri(0), None, None))
            .unwrap()
            .len()
            + 1;
        let fit = REACTIONS_BYTES / each;
        let fetch = |people: usize| {
            let users: Vec<Value> = (0..people).map(|i| json!({"mri": mri(i)})).collect();
            let account = posted(message(
                "1790000100003",
                json!({"properties": {"composetime": SENT, "emotions": [{"key": "like", "users": users}]}}),
            ));
            let fetched = account.fetch(&Guard::default());
            let [Record::Item(item)] = <[Record<Value>; 1]>::try_from(fetched.records).unwrap()
            else {
                panic!("not an item")
            };
            (item.reactions.unwrap(), fetched.cut_reactions)
        };
        let (all, cut) = fetch(fit);
        assert_eq!((all.len(), cut), (fit, 0));
        let (kept, cut) = fetch(fit + 1);
        assert_eq!((kept, cut), (all, 1));
    }

    #[test]
    fn r52_an_edit_time_of_0_or_that_does_not_read_is_none() {
        for edittime in [
            json!("0"),
            json!(0),
            json!(""),
            json!("soon"),
            json!({"at": 1}),
            json!(null),
        ] {
            let item = only_item(&posted(message(
                "1790000100003",
                json!({"properties": {"composetime": SENT, "edittime": edittime}}),
            )));
            assert_eq!(item.edited_ts, None, "{edittime}");
        }
    }

    #[test]
    fn a_message_becomes_an_item_of_its_conversation() {
        let mut account = posted(message(
            "1790000100001",
            json!({"content": "<p>회의 자료 공유합니다</p>", "properties": {"subject": "Weekly sync"}}),
        ));
        account.offer_conversation(
            2,
            conversation(json!({"id": MEETING, "type": "Meeting", "threadProperties": {"topic": "주간 동기화"}})),
        );
        let item = only_item(&account);
        assert_eq!(item.id, format!("{MEETING}/1790000100001"));
        assert_eq!(
            item.container,
            Container {
                id: MEETING.to_string(),
                aliases: Vec::new(),
                name: Some("주간 동기화".to_string())
            }
        );
        assert_eq!(
            item.sender,
            Sender {
                id: Some(ANN.to_string()),
                name: "Ann Example".to_string()
            }
        );
        assert_eq!(time(&item.ts), time(SENT));
        assert_eq!(item.text, "회의 자료 공유합니다");
        assert_eq!(item.title.as_deref(), Some("Weekly sync"));
        assert_eq!(item.extra, Some(json!({"message_type": "RichText/Html"})));
        assert_eq!(item.reply_to, None);
        assert_eq!(item.category, None);
        assert!(item.attachments.is_empty() && item.restrictions.is_empty());
    }

    #[test]
    fn a_blank_subject_is_no_title_and_an_unknown_conversation_has_no_name() {
        let item = only_item(&posted(message(
            "1001",
            json!({"properties": {"subject": " "}}),
        )));
        assert_eq!(item.title, None);
        assert_eq!(
            item.container,
            Container {
                id: MEETING.to_string(),
                aliases: Vec::new(),
                name: None
            }
        );
    }

    #[test]
    fn the_sender_name_falls_back_from_the_message_to_the_profile_to_the_mri() {
        let sender_of = |more: Value, profiles: &[(&str, &str)]| {
            let mut account = posted(message("1001", more));
            for (sequence, (mri, name)) in profiles.iter().enumerate() {
                account.offer_profile(sequence as u64, profile(mri, name));
            }
            only_item(&account).sender
        };
        let ann = |name: &str| Sender {
            id: Some(ANN.to_string()),
            name: name.to_string(),
        };
        let profiles = [(ANN, "Ann from the profile"), (DANA, "Dana Example")];

        assert_eq!(
            sender_of(
                json!({"fromDisplayNameInToken": "Ann in the token"}),
                &profiles
            ),
            ann("Ann Example")
        );
        assert_eq!(
            sender_of(
                json!({"imDisplayName": " ", "fromDisplayNameInToken": "Ann in the token"}),
                &profiles
            ),
            ann("Ann in the token")
        );
        assert_eq!(
            sender_of(
                json!({"imDisplayName": null, "fromDisplayNameInToken": ""}),
                &profiles
            ),
            ann("Ann from the profile")
        );
        assert_eq!(
            sender_of(json!({"imDisplayName": null}), &[(DANA, "Dana Example")]),
            ann(ANN),
            "no profile of the creator"
        );
        assert_eq!(
            sender_of(json!({"imDisplayName": null}), &[(ANN, "")]),
            ann(ANN),
            "a profile without a name"
        );
    }

    #[test]
    fn the_time_is_read_as_iso_text_as_milliseconds_and_with_an_offset() {
        let sent = |original: Value| {
            let item = only_item(&posted(message(
                "1001",
                json!({"originalArrivalTime": original}),
            )));
            assert!(item.ts.ends_with('Z'), "written in UTC: {}", item.ts);
            time(&item.ts)
        };
        assert_eq!(
            sent(json!("2026-09-21T01:13:20.001Z")),
            time("2026-09-21T01:13:20.001Z")
        );
        assert_eq!(
            sent(json!(1790000100002u64)),
            Timestamp::from_millisecond(1790000100002).unwrap()
        );
        assert_eq!(
            sent(json!(1790000100002.0)),
            Timestamp::from_millisecond(1790000100002).unwrap()
        );
        assert_eq!(
            sent(json!("1790000100002")),
            Timestamp::from_millisecond(1790000100002).unwrap()
        );
        assert_eq!(
            sent(json!("2026-10-01T08:30:00+09:00")),
            time("2026-09-30T23:30:00Z")
        );
    }

    #[test]
    fn the_compose_time_stands_in_for_a_missing_or_unreadable_arrival_time() {
        for original in [json!(null), json!("yesterday"), json!("")] {
            let item = only_item(&posted(message(
                "1001",
                json!({
                    "originalArrivalTime": original,
                    "properties": {"composetime": "2026-09-22T00:10:00.000Z"},
                }),
            )));
            assert_eq!(time(&item.ts), time("2026-09-22T00:10:00.000Z"));
        }
    }

    #[test]
    fn a_message_without_a_readable_time_is_left_out_and_counted() {
        let mut account = posted(message("1001", json!({})));
        account.offer_chain(
            2,
            chain(
                MEETING,
                "1002",
                &[message(
                    "1002",
                    json!({"originalArrivalTime": null, "properties": {}}),
                )],
            ),
        );
        account.offer_chain(
            3,
            chain(
                MEETING,
                "1003",
                &[message(
                    "1003",
                    json!({"originalArrivalTime": "soon", "properties": {"composetime": 1e300}}),
                )],
            ),
        );
        let fetched = account.fetch(&Guard::default());
        assert_eq!(fetched.without_time, 2);
        assert_eq!((fetched.empty, fetched.cut), (0, 0));
        assert_eq!(only_item(&account).id, format!("{MEETING}/1001"));
    }

    #[test]
    fn the_title_is_the_topic_then_the_short_title_then_the_long_title() {
        let title = |value: Value| Account::title(&conversation(value));
        assert_eq!(
            title(json!({
                "id": MEETING, "type": "Meeting", "threadProperties": {"topic": "주간 동기화"},
                "chatTitle": {"shortTitle": "Dana Example", "longTitle": "Dana Example and Ann Example"},
            }))
            .as_deref(),
            Some("주간 동기화")
        );
        assert_eq!(
            title(json!({
                "id": MEETING, "type": "Chat", "threadProperties": {"topic": " "},
                "chatTitle": {"shortTitle": "Dana Example", "longTitle": "Dana Example and Ann Example", "hasUnknownUserInShortTitle": false},
            }))
            .as_deref(),
            Some("Dana Example")
        );
        assert_eq!(
            title(json!({
                "id": MEETING, "type": "Chat", "threadProperties": {},
                "chatTitle": {"shortTitle": "Unknown user", "longTitle": "Dana Example and Ann Example", "hasUnknownUserInShortTitle": true},
            }))
            .as_deref(),
            Some("Dana Example and Ann Example")
        );
        assert_eq!(
            title(json!({
                "id": MEETING, "threadProperties": null,
                "chatTitle": {"shortTitle": "", "longTitle": "Dana Example and Ann Example"},
            }))
            .as_deref(),
            Some("Dana Example and Ann Example")
        );
        assert_eq!(
            title(json!({"id": "48:notes", "type": "StreamOfNotes", "threadProperties": {}})),
            None
        );
        assert_eq!(
            title(json!({"id": MEETING, "chatTitle": {"shortTitle": " ", "longTitle": ""}})),
            None
        );
    }

    #[test]
    fn a_reply_in_a_channel_points_at_the_root_of_its_chain() {
        let post = message("1790000200001", json!({"conversationId": CHANNEL}));
        let reply = message(
            "1790000200002",
            json!({"conversationId": CHANNEL, "content": "<p>Looks good to me</p>"}),
        );
        let items = items(&account(vec![(
            1,
            chain(CHANNEL, "1790000200001", &[post, reply]),
        )]));
        assert_eq!(
            items
                .iter()
                .map(|item| (item.id.clone(), item.reply_to.clone()))
                .collect::<Vec<_>>(),
            [
                (format!("{CHANNEL}/1790000200001"), None),
                (
                    format!("{CHANNEL}/1790000200002"),
                    Some(format!("{CHANNEL}/1790000200001"))
                ),
            ]
        );
    }

    const QUOTING: &str = "<blockquote itemscope itemtype=\"http://schema.skype.com/Reply\" itemid=\"1790000000002\"><strong itemprop=\"mri\" itemid=\"8:orgid:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\">Ann Example</strong><span itemprop=\"time\" itemid=\"1790000000002\"></span><p itemprop=\"preview\">Sure &amp; thanks</p></blockquote><p>Great, booked a table</p>";

    #[test]
    fn a_message_that_quotes_another_points_at_the_quoted_message() {
        let item = only_item(&posted(message(
            "1790000000003",
            json!({"content": QUOTING}),
        )));
        assert_eq!(item.text, "Great, booked a table");
        assert_eq!(
            item.reply_to,
            Some(format!("{MEETING}/1790000000002")),
            "the root of a chain that quotes"
        );
    }

    #[test]
    fn a_reply_that_quotes_still_points_at_the_root_of_its_chain() {
        let post = message("1790000200001", json!({}));
        let reply = message("1790000200002", json!({"content": QUOTING}));
        let items = items(&account(vec![(
            1,
            chain(MEETING, "1790000200001", &[post, reply]),
        )]));
        assert_eq!(items[1].reply_to, Some(format!("{MEETING}/1790000200001")));
        assert_eq!(items[1].text, "Great, booked a table");
    }

    #[test]
    fn a_message_teams_marked_deleted_is_a_delete() {
        for properties in [
            json!({"deletetime": "1790000910000"}),
            json!({"deletetime": 1790000910000u64}),
            json!({"hardDeleteTime": "1790000910000"}),
            json!({"hardDeleteTime": 1790000910000.0}),
            json!({"deletetime": "0", "hardDeleteTime": "2026-09-21T03:07:00.000Z"}),
        ] {
            let shown = properties.to_string();
            let fetched = posted(message(
                "1790000100004",
                json!({"content": "", "originalArrivalTime": null, "properties": properties}),
            ))
            .fetch(&Guard::default());
            assert_eq!(
                fetched.records,
                [Record::Delete {
                    id: format!("{MEETING}/1790000100004")
                }],
                "{shown}"
            );
            assert_eq!(
                (fetched.without_time, fetched.empty),
                (0, 0),
                "a deleted message is not counted as left out: {shown}"
            );
        }
    }

    #[test]
    fn a_blank_or_zero_deletion_mark_is_none() {
        for properties in [
            json!({"deletetime": "0", "hardDeleteTime": 0}),
            json!({"deletetime": "", "hardDeleteTime": " "}),
            json!({"deletetime": 0.0, "hardDeleteTime": null}),
        ] {
            let shown = properties.to_string();
            let mut properties = properties;
            properties["composetime"] = json!(SENT);
            let account = posted(message("1001", json!({"properties": properties})));
            assert_eq!(only_item(&account).text, "Got it", "{shown}");
        }
    }

    #[test]
    fn a_message_without_text_and_attachment_is_left_out_whatever_its_type() {
        let call = message(
            "1001",
            json!({"messageType": "Event/Call", "content": "<ended/><partlist alt=\"\" count=\"2\"></partlist>"}),
        );
        let blank = message("1002", json!({"content": "<p>&nbsp;</p>"}));
        let plain = message("1003", json!({"messageType": "Text", "content": " \n"}));
        let absent = message("1004", json!({"content": null}));
        let file_only = message(
            "1005",
            json!({"content": "", "properties": {"files": [{"fileName": "notes.txt"}]}}),
        );
        let account = account(vec![
            (1, chain(MEETING, "1001", &[call])),
            (2, chain(MEETING, "1002", &[blank])),
            (3, chain(MEETING, "1003", &[plain])),
            (4, chain(MEETING, "1004", &[absent])),
            (5, chain(MEETING, "1005", &[file_only])),
        ]);
        let fetched = account.fetch(&Guard::default());
        assert_eq!(fetched.empty, 4);
        assert_eq!(fetched.without_time, 0);
        let item = only_item(&account);
        assert_eq!(
            (item.id.as_str(), item.text.as_str()),
            (format!("{MEETING}/1005").as_str(), "")
        );
    }

    #[test]
    fn what_teams_writes_about_a_conversation_is_noise() {
        let category_of = |message_type: Value| {
            only_item(&posted(message(
                "1001",
                json!({
                    "messageType": message_type,
                    "content": "<addmember><eventtime>1790000100006</eventtime><target>8:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd</target></addmember>",
                }),
            )))
            .category
        };
        for system in [
            "ThreadActivity/AddMember",
            "Event/Call",
            "RichText/Media_CallRecording",
        ] {
            assert_eq!(
                category_of(json!(system)).as_deref(),
                Some("noise/system"),
                "{system}"
            );
        }
        for said in [json!("RichText/Html"), json!("Text"), json!(null)] {
            assert_eq!(category_of(said.clone()), None, "{said}");
        }
    }

    #[test]
    fn the_category_reads_the_stored_item_alone() {
        let stored = |extra: Value| -> Item<Value> {
            serde_json::from_value(json!({
                "id": "1", "container": {"id": "c"}, "sender": {"name": "n"},
                "ts": "2026-09-21T04:01:00Z", "text": "t", "extra": extra,
            }))
            .unwrap()
        };
        assert_eq!(
            category(&stored(json!({"message_type": "ThreadActivity/AddMember"}))).as_deref(),
            Some("noise/system")
        );
        assert_eq!(
            category(&stored(json!({"message_type": "RichText/Html"}))),
            None
        );
        assert_eq!(category(&stored(json!({}))), None);
        assert_eq!(category(&stored(json!(null))), None);
        assert!(
            msgarc_protocol::category_parts("noise/system").is_some(),
            "a category the host accepts"
        );
    }

    #[test]
    fn a_system_message_keeps_its_type_in_extra() {
        let item = only_item(&posted(message(
            "1001",
            json!({"messageType": "Event/Call", "content": "<p>Call ended</p>"}),
        )));
        assert_eq!(item.extra, Some(json!({"message_type": "Event/Call"})));
        assert_eq!(category(&item), item.category);
    }

    fn named(names: &[&str]) -> Vec<Attachment> {
        names
            .iter()
            .map(|name| Attachment {
                name: name.to_string(),
                ..Attachment::default()
            })
            .collect()
    }

    #[test]
    fn files_are_attachments_by_name_as_an_array_and_as_json_text() {
        let attachments = |files: Value| {
            only_item(&posted(message(
                "1001",
                json!({"properties": {"composetime": SENT, "files": files}}),
            )))
            .attachments
        };
        let files = json!([
            {"fileName": "주간보고.pptx", "fileInfo": {"fileUrl": "https://example.com/sites/synthetic/report.pptx"}},
            {"title": "plan.docx"},
            {"fileName": " ", "title": "notes.txt"},
            {"fileInfo": {}},
        ]);
        let expected = named(&["주간보고.pptx", "plan.docx", "notes.txt"]);
        assert_eq!(attachments(files.clone()), expected);
        assert_eq!(attachments(json!(files.to_string())), expected);
        for none in [json!([]), json!("[]"), json!(""), json!(" "), json!(null)] {
            assert_eq!(attachments(none.clone()), [], "{none}");
        }
    }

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
    fn a_plain_text_message_is_used_as_written() {
        let written = "a <b> & c &amp; d\n  second   line";
        let item = only_item(&posted(message(
            "1790000000001",
            json!({"messageType": "Text", "content": written}),
        )));
        assert_eq!(item.text, written);
        let html = only_item(&posted(message(
            "1790000000002",
            json!({"messageType": "RichText/Html", "contentType": "text", "content": "<p>a &amp; b</p>"}),
        )));
        assert_eq!(
            html.text, "a & b",
            "contentType is `text` on HTML messages too"
        );
        let untyped = only_item(&posted(message(
            "1790000000003",
            json!({"messageType": null, "content": "<p>a &amp; b</p>"}),
        )));
        assert_eq!(untyped.text, "a & b");
        assert_eq!(untyped.extra, None);
    }

    #[test]
    fn every_item_fits_its_line_whatever_its_fields_hold() {
        // Each character escapes to six bytes in JSON.
        let long = |chars: usize| "\u{1}".repeat(chars);
        // A reply, so that `reply_to` names the root of its chain, with ids at their longest.
        let (container, root, id) = (
            long(MAX_ID_CHARS),
            "\u{2}".repeat(MAX_ID_CHARS),
            long(MAX_ID_CHARS),
        );
        // People who reacted, each one apart in the first characters of the MRI that is kept.
        let mris: Vec<String> = (0..100)
            .map(|i| format!("{i:03}{}", long(2 * MAX_ID_CHARS)))
            .collect();
        let users: Vec<Value> = mris
            .iter()
            .map(|mri| json!({"mri": mri, "time": SENT}))
            .collect();
        let mut account = account(vec![(
            1,
            chain(
                &container,
                &root,
                &[message(
                    &id,
                    json!({
                        "messageType": long(2 * MAX_NAME_CHARS),
                        "content": long(TEXT_CHARS),
                        "imDisplayName": long(2 * MAX_NAME_CHARS),
                        "creator": long(2 * MAX_ID_CHARS),
                        "properties": {
                            "composetime": SENT,
                            "edittime": SENT,
                            "subject": long(2 * MAX_NAME_CHARS),
                            "files": vec![json!({"fileName": long(1_000)}); 3 * MAX_ATTACHMENTS],
                            "emotions": [{"key": long(2 * msgarc_protocol::MAX_REACTION_KEY_CHARS), "users": users}],
                        },
                    }),
                )],
            ),
        )]);
        account.offer_conversation(
            1,
            conversation(
                json!({"id": container, "threadProperties": {"topic": long(2 * MAX_NAME_CHARS)}}),
            ),
        );
        for mri in &mris {
            account.offer_profile(1, profile(mri, &long(2 * MAX_NAME_CHARS)));
        }
        let fetched = account.fetch(&Guard::default());
        let [Record::Item(item)] = <[Record<Value>; 1]>::try_from(fetched.records).unwrap() else {
            panic!("not an item")
        };
        let line = serde_json::to_string(&Record::Item(item.clone())).unwrap();
        assert!(
            line.len() < msgarc_protocol::MAX_LINE_BYTES,
            "{} bytes",
            line.len()
        );
        assert_eq!(item.text.chars().count(), TEXT_CHARS);
        let chars = |text: &str| text.chars().count();
        assert_eq!(chars(&item.id), 2 * MAX_ID_CHARS + 1);
        assert_eq!(chars(&item.container.id), MAX_ID_CHARS);
        assert_eq!(
            chars(item.reply_to.as_deref().unwrap()),
            2 * MAX_ID_CHARS + 1
        );
        assert_eq!(chars(&item.sender.name), MAX_NAME_CHARS);
        assert_eq!(chars(item.sender.id.as_deref().unwrap()), MAX_ID_CHARS);
        assert_eq!(chars(item.title.as_deref().unwrap()), MAX_NAME_CHARS);
        assert_eq!(
            chars(item.container.name.as_deref().unwrap()),
            MAX_NAME_CHARS
        );
        assert_eq!(
            chars(
                item.extra.as_ref().unwrap()["message_type"]
                    .as_str()
                    .unwrap()
            ),
            MAX_NAME_CHARS
        );
        assert_eq!(item.attachments.len(), MAX_ATTACHMENTS);
        assert!(
            item.attachments
                .iter()
                .all(|file| chars(&file.name) == MAX_ATTACHMENT_NAME_CHARS)
        );
        // The reactions that fit, the first in their order, each with its fields at their longest.
        let reactions = item.reactions.as_deref().unwrap();
        assert!(
            (1..mris.len()).contains(&reactions.len()),
            "{}",
            reactions.len()
        );
        for (reaction, mri) in reactions.iter().zip(&mris) {
            assert_eq!(
                chars(&reaction.key),
                msgarc_protocol::MAX_REACTION_KEY_CHARS
            );
            assert_eq!(
                reaction.sender.id.as_deref(),
                Some(&*first(mri, MAX_ID_CHARS))
            );
            assert_eq!(
                chars(reaction.sender.name.as_deref().unwrap()),
                MAX_NAME_CHARS
            );
        }
        assert_eq!(fetched.cut_reactions, 1);
    }

    #[test]
    fn a_message_whose_ids_cannot_name_it_is_left_out_and_counted() {
        let long = "1".repeat(MAX_ID_CHARS + 1);
        let fetched = account(vec![
            (1, chain("", "1001", &[message("1001", json!({}))])),
            (
                2,
                chain(
                    &format!("19:{long}@thread.v2"),
                    "1002",
                    &[message("1002", json!({}))],
                ),
            ),
            (3, chain(MEETING, &long, &[message(&long, json!({}))])),
        ])
        .fetch(&Guard::default());
        assert!(fetched.records.is_empty(), "{:?}", fetched.records);
        assert_eq!(fetched.unnamed, 3);
        let fits = "1".repeat(MAX_ID_CHARS);
        let kept = items(&account(vec![(
            1,
            chain(MEETING, &fits, &[message(&fits, json!({}))]),
        )]));
        assert_eq!(kept.len(), 1);
        // A quote whose id could not name a message points nowhere.
        let quoting = only_item(&posted(message(
            "1003",
            json!({"content": format!(
                "<blockquote itemtype=\"http://schema.skype.com/Reply\" itemid=\"{long}\">x</blockquote><p>y</p>"
            )}),
        )));
        assert_eq!(quoting.reply_to, None);
    }

    #[test]
    fn a_message_of_an_image_alone_is_an_item_of_the_image() {
        // A screenshot pasted alone: Teams writes an `img`, no text and no file.
        let screenshot = only_item(&posted(message(
            "1790000100007",
            json!({"content": "<p><img alt=\"image\" src=\"https://example.com/views/imgo\" itemtype=\"http://schema.skype.com/AMSImage\"></p>"}),
        )));
        assert_eq!(screenshot.text, "[image]");
    }

    #[test]
    fn a_text_over_the_limit_is_cut_and_counted() {
        let text_of = |chars: usize| {
            let account = posted(message(
                "1001",
                json!({"messageType": "Text", "content": "가".repeat(chars)}),
            ));
            (
                only_item(&account).text.chars().count(),
                account.fetch(&Guard::default()).cut,
            )
        };
        assert_eq!(text_of(TEXT_CHARS), (TEXT_CHARS, 0));
        assert_eq!(text_of(TEXT_CHARS + 1), (TEXT_CHARS, 1));
    }

    #[test]
    fn the_message_id_is_read_as_text_or_number_or_from_the_key_of_the_map() {
        let ids = |messages: Value| -> Vec<String> {
            let chain: ReplyChain = serde_json::from_value(json!({
                "conversationId": MEETING, "replyChainId": "1790000100002", "messageMap": messages,
            }))
            .unwrap();
            items(&account(vec![(1, chain)]))
                .into_iter()
                .map(|item| item.id)
                .collect()
        };
        let body = |id: Value| {
            let mut body = message("0", json!({}));
            body["id"] = id;
            body
        };
        let expected = [format!("{MEETING}/1790000100002")];
        assert_eq!(
            ids(json!({"1790000100002": body(json!("1790000100002"))})),
            expected
        );
        assert_eq!(
            ids(json!({"1790000100002": body(json!(1790000100002u64))})),
            expected
        );
        assert_eq!(ids(json!({"1790000100002": body(json!(null))})), expected);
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
    fn records_come_in_the_order_of_conversation_id_and_message_id() {
        let in_channel = |id: &str, more: Value| {
            let mut message = message(id, more);
            message["conversationId"] = json!(CHANNEL);
            message
        };
        let account = account(vec![
            (1, chain(MEETING, "1002", &[message("1002", json!({}))])),
            (
                2,
                chain(
                    CHANNEL,
                    "2001",
                    &[in_channel("2003", json!({})), in_channel("2001", json!({}))],
                ),
            ),
            (
                3,
                chain(
                    MEETING,
                    "1001",
                    &[message(
                        "1001",
                        json!({"properties": {"deletetime": "1790000910000"}}),
                    )],
                ),
            ),
            (4, chain(CHANNEL, "2002", &[in_channel("2002", json!({}))])),
        ]);
        let ids: Vec<String> = account
            .fetch(&Guard::default())
            .records
            .into_iter()
            .map(|record| match record {
                Record::Item(item) => format!("item {}", item.id),
                Record::Delete { id } => format!("delete {id}"),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            ids,
            [
                format!("item {CHANNEL}/2001"),
                format!("item {CHANNEL}/2002"),
                format!("item {CHANNEL}/2003"),
                format!("delete {MEETING}/1001"),
                format!("item {MEETING}/1002"),
            ]
        );
    }

    /// What an account fetches after it read `copies`, each as the chain of its message at the
    /// sequence beside it: once read in this order and once in the reverse order.
    fn merged(copies: &[(u64, Value)]) -> [Vec<Record<Value>>; 2] {
        let read = |copies: &mut dyn Iterator<Item = &(u64, Value)>| {
            account(
                copies
                    .map(|(sequence, copy)| {
                        let id = copy["id"].as_str().unwrap();
                        (*sequence, chain(MEETING, id, std::slice::from_ref(copy)))
                    })
                    .collect(),
            )
            .fetch(&Guard::default())
            .records
        };
        [read(&mut copies.iter()), read(&mut copies.iter().rev())]
    }

    fn texts(records: &[Record<Value>]) -> Vec<&str> {
        records
            .iter()
            .map(|record| match record {
                Record::Item(item) => item.text.as_str(),
                other => panic!("not an item: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn of_two_copies_with_one_version_the_later_record_wins() {
        let draft = message(
            "1790000100003",
            json!({"content": "<p>The draft is ready</p>"}),
        );
        let last = message(
            "1790000100003",
            json!({"content": "<p>The final version is ready</p>"}),
        );
        for records in merged(&[(5, draft), (9, last)]) {
            assert_eq!(texts(&records), ["The final version is ready"]);
        }
    }

    #[test]
    fn an_older_version_in_a_later_record_does_not_undo_an_edit() {
        let draft = message(
            "1790000100003",
            json!({"content": "<p>The draft is ready</p>"}),
        );
        let edited = message(
            "1790000100003",
            json!({
                "version": "1790000900000", "content": "<p>The final version is ready</p>",
                "properties": {"composetime": SENT, "edittime": "1790000900000"},
            }),
        );
        for records in merged(&[(5, edited), (9, draft)]) {
            assert_eq!(texts(&records), ["The final version is ready"]);
        }
    }

    #[test]
    fn an_edit_whose_copy_left_the_cache_is_not_undone_by_an_older_copy() {
        let draft = message(
            "1790000100003",
            json!({"content": "<p>The draft is ready</p>"}),
        );
        let edited = message(
            "1790000100003",
            json!({
                "version": "1790000900000", "content": "<p>The final version is ready</p>",
                "properties": {"composetime": SENT, "edittime": "1790000900000"},
            }),
        );
        let both = account(vec![
            (
                5,
                chain(MEETING, "1790000100003", std::slice::from_ref(&draft)),
            ),
            (9, chain(MEETING, "1790000100003", &[edited])),
        ])
        .fetch(&Guard::default());
        assert_eq!(texts(&both.records), ["The final version is ready"]);
        let id = format!("{MEETING}/1790000100003");
        assert_eq!(both.guard, Guard::from([(id, Newer(1790000900000, false))]));
        // The client dropped the copy of the set it shows; the other set keeps the draft.
        let later =
            account(vec![(12, chain(MEETING, "1790000100003", &[draft]))]).fetch(&both.guard);
        assert!(later.records.is_empty(), "{:?}", later.records);
        assert_eq!(later.older, 1);
        assert_eq!(later.guard, both.guard);
    }

    #[test]
    fn a_deletion_whose_copy_left_the_cache_is_written_again() {
        let posted = message(
            "1790000100004",
            json!({"content": "<p>Wrong window, sorry</p>"}),
        );
        let deleted = message(
            "1790000100004",
            json!({"version": "1790000910000", "content": "", "properties": {"composetime": SENT, "deletetime": "1790000910000"}}),
        );
        let both = account(vec![
            (
                5,
                chain(MEETING, "1790000100004", std::slice::from_ref(&posted)),
            ),
            (9, chain(MEETING, "1790000100004", &[deleted])),
        ])
        .fetch(&Guard::default());
        let id = format!("{MEETING}/1790000100004");
        assert_eq!(both.records, [Record::Delete { id: id.clone() }]);
        assert_eq!(
            both.guard,
            Guard::from([(id.clone(), Newer(1790000910000, true))])
        );
        let later =
            account(vec![(12, chain(MEETING, "1790000100004", &[posted]))]).fetch(&both.guard);
        assert_eq!(later.records, [Record::Delete { id }]);
        assert_eq!(later.older, 0);
    }

    #[test]
    fn copies_that_agree_and_a_newer_copy_than_the_guard_are_written_as_they_are() {
        let note = message("1790000100005", json!({"content": "<p>Noted</p>"}));
        let agreeing = account(vec![
            (
                5,
                chain(MEETING, "1790000100005", std::slice::from_ref(&note)),
            ),
            (
                9,
                chain(MEETING, "1790000100005", std::slice::from_ref(&note)),
            ),
        ])
        .fetch(&Guard::default());
        assert_eq!(texts(&agreeing.records), ["Noted"]);
        assert!(agreeing.guard.is_empty(), "{:?}", agreeing.guard);
        // A guard of a version the cache has passed does not hold the message back.
        let id = format!("{MEETING}/1790000100005");
        let stale = Guard::from([(id, Newer(1, true))]);
        let passed = account(vec![(5, chain(MEETING, "1790000100005", &[note]))]).fetch(&stale);
        assert_eq!(texts(&passed.records), ["Noted"]);
        assert_eq!(
            passed.guard, stale,
            "what earlier runs wrote stays until the cache disputes it"
        );
    }

    #[test]
    fn an_older_version_in_a_later_record_does_not_undo_a_deletion() {
        let said = message(
            "1790000100004",
            json!({"content": "<p>Wrong window, sorry</p>"}),
        );
        let deleted = message(
            "1790000100004",
            json!({
                "version": "1790000910000", "content": "",
                "properties": {"composetime": SENT, "deletetime": "1790000910000"},
            }),
        );
        for records in merged(&[(5, deleted), (9, said)]) {
            assert_eq!(
                records,
                [Record::Delete {
                    id: format!("{MEETING}/1790000100004")
                }]
            );
        }
    }

    #[test]
    fn a_message_without_a_version_is_ordered_by_the_sequence_of_its_record() {
        for absent in [
            json!(null),
            json!(""),
            json!(" "),
            json!("soon"),
            json!(true),
            json!({"major": 2}),
            json!([2]),
            json!(-1),
        ] {
            let first = message(
                "1001",
                json!({"version": absent.clone(), "content": "<p>first</p>"}),
            );
            let second = message(
                "1001",
                json!({"version": absent.clone(), "content": "<p>second</p>"}),
            );
            for records in merged(&[(5, first), (9, second)]) {
                assert_eq!(texts(&records), ["second"], "version {absent}");
            }
        }
        let mut first = message("1001", json!({"content": "<p>first</p>"}));
        let mut second = message("1001", json!({"content": "<p>second</p>"}));
        for message in [&mut first, &mut second] {
            message.as_object_mut().unwrap().remove("version");
        }
        for records in merged(&[(5, first), (9, second)]) {
            assert_eq!(texts(&records), ["second"]);
        }
    }

    #[test]
    fn a_version_is_a_number_or_a_string_of_digits() {
        let older = |version: Value| {
            message(
                "1001",
                json!({"version": version, "content": "<p>older</p>"}),
            )
        };
        let newer = |version: Value| {
            message(
                "1001",
                json!({"version": version, "content": "<p>newer</p>"}),
            )
        };
        for (low, high) in [
            (json!("1790000100003"), json!(1790000900000u64)),
            (json!(1790000100003u64), json!("1790000900000")),
            (json!(1790000100003.0), json!(1790000900000.0)),
            (json!("999"), json!("1000")),
            (json!(null), json!(1)),
        ] {
            let shown = format!("{low} < {high}");
            for records in merged(&[(5, newer(high)), (9, older(low))]) {
                assert_eq!(texts(&records), ["newer"], "{shown}");
            }
        }
    }

    #[test]
    fn copies_in_two_display_languages_and_in_a_numbered_store_become_one_message() {
        let post = message("1790000200001", json!({"content": "<p>Release plan</p>"}));
        let reply = message(
            "1790000200002",
            json!({"content": "<p>Looks good to me</p>"}),
        );
        let only_in_copy = message(
            "1790000200004",
            json!({"content": "<p>Only in the second store</p>"}),
        );
        let english = chain(MEETING, "1790000200001", &[post.clone(), reply.clone()]);
        let korean = chain(MEETING, "1790000200001", &[post.clone(), reply]);
        let numbered = chain(MEETING, "1790000200001", &[post, only_in_copy]);
        let account = account(vec![(3, english), (7, korean), (8, numbered)]);
        let fetched = account.fetch(&Guard::default());
        assert_eq!(
            texts(&fetched.records),
            [
                "Release plan",
                "Looks good to me",
                "Only in the second store"
            ]
        );
        assert!(
            account
                .stats()
                .to_string()
                .lines()
                .any(|line| line == "copies merged away: 3"),
            "{}",
            account.stats()
        );
    }

    #[test]
    fn the_later_record_of_a_conversation_and_of_a_profile_wins() {
        let titled = |topic: &str| {
            conversation(
                json!({"id": MEETING, "type": "Meeting", "threadProperties": {"topic": topic}}),
            )
        };
        let offers: [&dyn Fn(&mut Account); 4] = [
            &|account| account.offer_conversation(4, titled("Old title")),
            &|account| account.offer_conversation(8, titled("New title")),
            &|account| account.offer_profile(3, profile(ANN, "Ann Before")),
            &|account| account.offer_profile(6, profile(ANN, "Ann After")),
        ];
        for order in [[0, 1, 2, 3], [1, 0, 3, 2]] {
            let mut account = posted(message("1001", json!({"imDisplayName": null})));
            for index in order {
                offers[index](&mut account);
            }
            let item = only_item(&account);
            assert_eq!(item.container.name.as_deref(), Some("New title"));
            assert_eq!(item.sender.name, "Ann After");
        }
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

    #[test]
    fn stats_count_the_account_without_showing_its_content() {
        let mut account = Account::default();
        for name in [
            "Teams:replychain-manager:react-web-client:t:u:en-us",
            "Teams:conversation-manager:react-web-client:t:u:en-us",
            "Teams:profiles:react-web-client:t:u:en-us",
            "Teams:replychain-manager:react-web-client:t:u:ko-kr",
        ] {
            account.database(&TeamsDb::parse(name).unwrap());
        }
        account.offer_conversation(
            1,
            conversation(json!({"id": MEETING, "type": "Meeting", "threadProperties": {"topic": "주간 동기화"}})),
        );
        account.offer_conversation(
            2,
            conversation(
                json!({"id": CHANNEL, "type": "Space", "threadProperties": {"topic": "General"}}),
            ),
        );
        account.offer_conversation(3, conversation(json!({"id": "48:notes"})));
        account.offer_profile(4, profile(DANA, "Dana Example"));

        let said = message("1001", json!({}));
        account.offer_chain(5, chain(MEETING, "1001", std::slice::from_ref(&said)));
        account.offer_chain(6, chain(MEETING, "1001", &[said]));
        account.offer_chain(
            7,
            chain(
                MEETING,
                "1002",
                &[message(
                    "1002",
                    json!({"properties": {"deletetime": "1790000910000"}}),
                )],
            ),
        );
        account.offer_chain(
            8,
            chain(
                MEETING,
                "1003",
                &[message(
                    "1003",
                    json!({"messageType": "Event/Call", "content": "<ended/>"}),
                )],
            ),
        );
        account.offer_chain(
            9,
            chain(
                MEETING,
                "1004",
                &[message(
                    "1004",
                    json!({"originalArrivalTime": null, "properties": {}}),
                )],
            ),
        );
        let post = message(
            "2001",
            json!({
                "creator": DANA, "imDisplayName": null,
                "originalArrivalTime": "2026-10-02T09:00:00.000Z",
            }),
        );
        let reply = message(
            "2002",
            json!({
                "messageType": "Text", "content": "Sounds right",
                "originalArrivalTime": "2026-11-01T08:30:00+09:00",
            }),
        );
        account.offer_chain(10, chain(CHANNEL, "2001", &[post, reply]));

        assert_eq!(
            account.stats().to_string(),
            "databases: 4\n\
             display languages: 2\n\
             conversations (none): 1\n\
             conversations Meeting: 1\n\
             conversations Space: 1\n\
             reply chains: 5\n\
             messages: 6\n\
             messages Event/Call: 1\n\
             messages RichText/Html: 4\n\
             messages Text: 1\n\
             copies merged away: 1\n\
             deleted: 1\n\
             without a time: 1\n\
             left out as empty: 1\n\
             left out for their ids: 0\n\
             sender names from a profile: 1\n\
             edited: 0\n\
             with reactions: 0\n\
             reactions: 0\n\
             reactions that do not read: 0\n\
             first day: 2026-09-21\n\
             last day: 2026-10-31\n\
             month 2026-09: 1\n\
             month 2026-10: 2\n"
        );
    }

    #[test]
    fn stats_of_an_account_without_items_have_no_days() {
        assert_eq!(
            Account::default().stats().to_string(),
            "databases: 0\n\
             display languages: 0\n\
             reply chains: 0\n\
             messages: 0\n\
             copies merged away: 0\n\
             deleted: 0\n\
             without a time: 0\n\
             left out as empty: 0\n\
             left out for their ids: 0\n\
             sender names from a profile: 0\n\
             edited: 0\n\
             with reactions: 0\n\
             reactions: 0\n\
             reactions that do not read: 0\n"
        );
    }
}

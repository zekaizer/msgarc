//! What each message of an account becomes: an item, a deletion, or nothing.

use jiff::Timestamp;
use msgarc_protocol::{Attachment, Container, Item, Reaction, Reactor, Sender};
use serde_json::{Value, json};

use super::merge::{Account, MessageKey, Posted};
use super::schema::{Conversation, Emotions, Instant, Lenient, Text, blank};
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

impl Account {
    /// What one message is to the archive.
    ///
    /// `id` is `<conversationId>/<messageId>`: message ids are arrival times in milliseconds, unique
    /// within a conversation only, and conversation ids hold `:` and `@` but never `/`. `reply_to`
    /// is `<conversationId>/<replyChainId>` when the message is not the root of its chain, else
    /// `<conversationId>/<the message its body quotes>`. `sender.name` is `imDisplayName`, else
    /// `fromDisplayNameInToken`, else the profile of `creator`, else `creator`, each when not blank.
    /// `ts` is `originalArrivalTime`, else `properties.composetime`. `extra` is
    /// `{"message_type": …}`, and `category` comes from it.
    pub(super) fn record(&self, key: &MessageKey, posted: &Posted) -> Mapped {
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

/// What a message is to the archive. `Unnamed` is decided first, then `Deleted`, `NoTime` and
/// `Empty`.
pub(super) enum Mapped {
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
    use msgarc_protocol::{Attachment, Container, Record, Sender};
    use serde_json::json;

    use super::*;
    use crate::teams::Guard;
    use crate::teams::testing::{
        ANN, CHANNEL, DANA, MEETING, SENT, account, chain, conversation, items, message, only_item,
        posted, profile,
    };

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
            null,
        ]);
        let expected = named(&["주간보고.pptx", "plan.docx", "notes.txt"]);
        assert_eq!(attachments(files.clone()), expected);
        assert_eq!(attachments(json!(files.to_string())), expected);
        for none in [json!([]), json!("[]"), json!(""), json!(" "), json!(null)] {
            assert_eq!(attachments(none.clone()), [], "{none}");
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
}

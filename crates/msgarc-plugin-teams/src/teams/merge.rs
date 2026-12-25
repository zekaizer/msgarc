//! The merge of an account's copies: over its database sets, over the numbered copies of a store,
//! and over runs through the guard.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use msgarc_protocol::Record;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::mapping::Mapped;
use super::schema::{Conversation, Message, Profile, ReplyChain, TeamsDb, Text, Version, blank};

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
    pub(super) databases: BTreeSet<(String, String)>,
    /// Stamped (`version`, sequence).
    pub(super) messages: Newest<MessageKey, (u64, u64), Posted>,
    /// The messages of which two copies have another `version`: the older copy may be all that is
    /// left once the client drops the newer one.
    disputed: BTreeSet<MessageKey>,
    pub(super) conversations: Newest<String, u64, Conversation>,
    /// Display names by MRI.
    pub(super) profiles: Newest<String, u64, String>,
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
            let version = posted
                .message
                .version
                .as_ref()
                .map_or(0, |Version(stamp)| *stamp);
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

/// Per key, the value with the greatest stamp, and how many copies lost to it.
pub(super) struct Newest<K, S, V> {
    pub(super) map: BTreeMap<K, (S, V)>,
    pub(super) copies: u64,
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
pub(super) struct MessageKey {
    pub(super) conversation: String,
    pub(super) message: String,
}

impl MessageKey {
    /// The `id` of the message's item.
    pub(super) fn id(&self) -> String {
        format!("{}/{}", self.conversation, self.message)
    }
}

/// A message and the reply chain whose record held it.
pub(super) struct Posted {
    pub(super) chain: String,
    pub(super) message: Message,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::teams::testing::{
        ANN, CHANNEL, MEETING, SENT, account, chain, conversation, items, message, only_item,
        posted, profile,
    };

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
}

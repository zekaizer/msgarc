//! Records shaped as `tests/golden/dataset.js` shapes them, and accounts that read them, for the
//! tests of the modules of `teams`.

use msgarc_protocol::{Item, Record};
use serde_json::{Value, json};

use super::schema::{Conversation, Profile, ReplyChain};
use super::{Account, Guard};

pub(super) const MEETING: &str = "19:meeting_synthetic0001@thread.v2";
pub(super) const CHANNEL: &str = "19:channel_synthetic0001@thread.v2";
pub(super) const ANN: &str = "8:orgid:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
pub(super) const DANA: &str = "8:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd";
pub(super) const SENT: &str = "2026-09-21T03:00:00.000Z";

/// A message from Ann as `tests/golden/dataset.js` shapes one, with the fields of `more` in
/// place of its own.
pub(super) fn message(id: &str, more: Value) -> Value {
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

pub(super) fn chain(conversation: &str, id: &str, messages: &[Value]) -> ReplyChain {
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
pub(super) fn account(chains: Vec<(u64, ReplyChain)>) -> Account {
    let mut account = Account::default();
    for (sequence, chain) in chains {
        account.offer_chain(sequence, chain);
    }
    account
}

/// An account whose only message is `message`, the root of its chain in the meeting.
pub(super) fn posted(message: Value) -> Account {
    let id = message["id"].as_str().unwrap().to_string();
    account(vec![(1, chain(MEETING, &id, &[message]))])
}

pub(super) fn conversation(value: Value) -> Conversation {
    serde_json::from_value(value).unwrap()
}

pub(super) fn profile(mri: &str, name: &str) -> Profile {
    serde_json::from_value(json!({"mri": mri, "displayName": name})).unwrap()
}

pub(super) fn items(account: &Account) -> Vec<Item<Value>> {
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

pub(super) fn only_item(account: &Account) -> Item<Value> {
    let [item] = <[Item<Value>; 1]>::try_from(items(account)).expect("one item");
    item
}

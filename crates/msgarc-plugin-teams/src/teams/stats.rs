//! The account's lines of `--stats`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use jiff::tz::Offset;

use super::mapping::Mapped;
use super::merge::Account;

impl Account {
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::teams::TeamsDb;
    use crate::teams::testing::{CHANNEL, DANA, MEETING, chain, conversation, message, profile};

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

//! The line of an item as a tool answer shows it: its text from an offset, recipients, attachments
//! and reactions, each cut to the limits of `docs/design/security.md`, "Limits".

use rusqlite::params;

use super::contract::{
    Line, LineReaction, LineRecipient, MAX_ADDRESS_CHARS, MAX_ATTACHMENT_NAME_CHARS,
    MAX_ATTACHMENTS, MAX_NAME_CHARS, MAX_REACTIONS, MAX_RECIPIENTS, MAX_TEXT_CHARS, QueryResult,
};
use super::excerpt::{cut, cut_at};
use super::{Archive, ItemRow};

impl Archive<'_> {
    /// The line of `row`, whose text starts at its character `start`, which is inside it or 0.
    pub(super) fn line(&self, row: &ItemRow, hit: bool, start: usize) -> QueryResult<Line> {
        let begin = row
            .text
            .char_indices()
            .nth(start)
            .map_or(row.text.len(), |(at, _)| at);
        let (text, more) = cut(&row.text[begin..]);
        let whole = start == 0 && !more;
        let (sender, cut_sender) = cut(row.sender.as_deref().unwrap_or(""));
        let title = row.title.as_deref().map(cut);
        let (source_item_id, cut_id) = cut(&row.src_item_id);
        let folder = row.folder.as_deref().map(cut);
        let mut statement = self.store.conn().prepare_cached(
            "SELECT role, name, address FROM item_recipients WHERE item_id = ?1 ORDER BY pos LIMIT ?2",
        )?;
        let mut cut_recipient = false;
        let mut recipients = statement
            .query_map(params![row.id, MAX_RECIPIENTS as i64 + 1], |r| {
                let role: String = r.get(0)?;
                let mut cut_to = |text: Option<String>, max: usize| {
                    text.map(|text| {
                        let (text, was_cut) = cut_at(&text, max);
                        cut_recipient |= was_cut;
                        text
                    })
                };
                Ok(LineRecipient {
                    // The schema admits to and cc only.
                    role: if role == "cc" {
                        msgarc_protocol::Role::Cc
                    } else {
                        msgarc_protocol::Role::To
                    },
                    name: cut_to(r.get(1)?, MAX_NAME_CHARS),
                    address: cut_to(
                        if self.addresses { r.get(2)? } else { None },
                        MAX_ADDRESS_CHARS,
                    ),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let cut_recipients = cut_recipient || recipients.len() > MAX_RECIPIENTS;
        recipients.truncate(MAX_RECIPIENTS);
        let mut cut_attachments = row.attachments.len() > MAX_ATTACHMENTS;
        let attachments = row
            .attachments
            .iter()
            .take(MAX_ATTACHMENTS)
            .map(|name| {
                let (name, was_cut) = cut_at(name, MAX_ATTACHMENT_NAME_CHARS);
                cut_attachments |= was_cut;
                name
            })
            .collect();
        let mut cut_reactor = false;
        let mut all = 0;
        let mut statement = self.store.conn().prepare_cached(
            "SELECT key, count(*),
                    json_group_array(sender_name ORDER BY coalesce(ts_ms, observed_ms), pos)
                        FILTER (WHERE sender_name IS NOT NULL),
                    min(ts_ms), min(observed_ms) FILTER (WHERE ts_ms IS NULL), count(*) OVER ()
             FROM item_reactions WHERE item_id = ?1 GROUP BY key
             ORDER BY min(coalesce(ts_ms, observed_ms)), min(pos) LIMIT ?2",
        )?;
        let reactions = statement
            .query_map(params![row.id, MAX_REACTIONS as i64], |r| {
                let names: String = r.get(2)?;
                let names: Vec<String> =
                    serde_json::from_str(&names).expect("json_group_array gives an array of texts");
                let by = names
                    .iter()
                    .take(MAX_REACTIONS)
                    .map(|name| {
                        let (name, cut_name) = cut(name);
                        cut_reactor |= cut_name;
                        name
                    })
                    .collect();
                all = r.get::<_, i64>(5)? as usize;
                Ok(LineReaction {
                    key: r.get(0)?,
                    count: r.get::<_, i64>(1)? as usize,
                    by,
                    at: r.get::<_, Option<i64>>(3)?.map(|ms| self.ts(ms)),
                    not_after: r.get::<_, Option<i64>>(4)?.map(|ms| self.ts(ms)),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let reactions_more = all.saturating_sub(reactions.len());
        Ok(Line {
            item_id: row.id,
            source_item_id,
            ts: self.ts(row.ts_ms),
            sender,
            truncated: !whole
                || cut_sender
                || cut_id
                || cut_recipients
                || cut_attachments
                || cut_reactor
                || title.as_ref().is_some_and(|(_, cut)| *cut)
                || folder.as_ref().is_some_and(|(_, cut)| *cut),
            title: title.map(|(title, _)| title),
            text,
            text_offset: start,
            next_offset: more.then_some(start + MAX_TEXT_CHARS),
            text_chars: (!whole).then(|| row.text.chars().count()),
            recipients,
            folder: folder.map(|(folder, _)| folder),
            category: row.category.clone(),
            attachments,
            edited_at: row.edited_ms.map(|ms| self.ts(ms)),
            reactions,
            reactions_more,
            text_unavailable: row.unread,
            hit,
        })
    }
}

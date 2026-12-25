//! The sender names of the visible items: what a `sender` argument resolves to, the words of a query
//! that name senders, and the configured self names that no item carries.

use std::sync::Arc;

use rusqlite::params;

use crate::config::SourceConfig;
use crate::store::Store;

use super::contract::{MAX_NAME_CHARS, SenderWord};
use super::excerpt::cut_at;
use super::scope::{SourceInfo, VISIBLE, Visible, json_ids};

/// The names a `SenderWord` shows at most.
const NAMES_PER_WORD: usize = 5;

/// The sender names of the visible items that are not deleted, of every category, each once as
/// stored and as `text::normalize` leaves it: what a `sender` resolves to, and what
/// `words_in_sender_names` looks words up in. `read` sorts them by the normalized name, then the
/// stored one.
#[derive(Default)]
pub(super) struct SenderNames(Vec<(String, String)>);

/// The sender names that one pass read on a connection, with what they depend on.
pub(crate) struct KeptNames {
    /// `PRAGMA data_version` and `total_changes()` of the connection, read in the snapshot of the
    /// pass: the first changes when another connection commits, the second when this one writes.
    pub(super) archive: (i64, u64),
    /// The visible sources, as `Visible::all` gives them, and the blocked restrictions.
    pub(super) scope: (String, i64),
    pub(super) names: Arc<SenderNames>,
}

impl SenderNames {
    pub(super) fn read(store: &Store, visible: &Visible) -> crate::Result<SenderNames> {
        let mut statement = store.conn().prepare_cached(&format!(
            "SELECT DISTINCT i.sender_name FROM items i WHERE {VISIBLE}"
        ))?;
        let mut rows = statement.query(params![visible.all(), visible.deny])?;
        let mut names = Vec::new();
        while let Some(row) = rows.next()? {
            if let Some(name) = row.get::<_, Option<String>>(0)? {
                let normalized = crate::text::normalize(&name);
                names.push((name, normalized));
            }
        }
        Ok(SenderNames::sorted(names))
    }

    /// These names and those of `more`, each once, in the order of `read`.
    pub(super) fn and(&self, more: &[Arc<SenderNames>]) -> SenderNames {
        let names = self.0.iter().chain(more.iter().flat_map(|names| &names.0));
        SenderNames::sorted(names.cloned().collect())
    }

    fn sorted(mut names: Vec<(String, String)>) -> SenderNames {
        // The order of `SELECT DISTINCT` follows the plan, and `words_in_sender_names` shows names
        // in this order.
        names.sort_by(|(stored, normalized), (other, other_normalized)| {
            (normalized, stored).cmp(&(other_normalized, other))
        });
        names.dedup();
        SenderNames(names)
    }

    /// The names of the items of `sources` that the restrictions `deny` leave visible, by source id,
    /// in one pass. A source without such an item has no entry.
    pub(super) fn read_by_source(
        store: &Store,
        sources: &[i64],
        deny: i64,
    ) -> crate::Result<std::collections::HashMap<i64, SenderNames>> {
        let mut statement = store.conn().prepare_cached(&format!(
            "SELECT DISTINCT i.source_id, i.sender_name FROM items i WHERE {VISIBLE}"
        ))?;
        let mut rows = statement.query(params![json_ids(sources.iter().copied()), deny])?;
        let mut by_source = std::collections::HashMap::<i64, SenderNames>::new();
        while let Some(row) = rows.next()? {
            if let Some(name) = row.get::<_, Option<String>>(1)? {
                let normalized = crate::text::normalize(&name);
                by_source
                    .entry(row.get(0)?)
                    .or_default()
                    .0
                    .push((name, normalized));
            }
        }
        Ok(by_source)
    }

    /// The names, as stored and normalized, that hold `part` as normalized: what a `sender` of
    /// `part` selects.
    pub(super) fn holding<'n>(
        &'n self,
        part: &'n str,
    ) -> impl Iterator<Item = &'n (String, String)> {
        self.0
            .iter()
            .filter(move |(_, normalized)| normalized.contains(part))
    }

    /// The words that a name holds, each with the names that it selects as `sender`.
    pub(super) fn naming_words(&self, words: &[&str]) -> Vec<SenderWord> {
        words
            .iter()
            .filter_map(|word| {
                let normalized = crate::text::normalize(word);
                let (whole, inside): (Vec<_>, Vec<_>) = self
                    .holding(&normalized)
                    .partition(|(_, name)| *name == normalized);
                if whole.is_empty() && inside.is_empty() {
                    return None;
                }
                let more = whole.len() + inside.len() > NAMES_PER_WORD;
                Some(SenderWord {
                    word: word.to_string(),
                    names: whole
                        .into_iter()
                        .chain(inside)
                        .take(NAMES_PER_WORD)
                        .map(|(stored, _)| cut_at(stored, MAX_NAME_CHARS).0)
                        .collect(),
                    more,
                })
            })
            .collect()
    }
}

/// The names of each source's `self_names` that no sender name of an item of the source holds, as
/// `sender` compares them, with the name of the source, in the order of the configuration. Every
/// item counts but a deleted one: `status` speaks for the CLI, which sees everything.
pub fn unmatched_self_names(
    store: &Store,
    configured: &[SourceConfig],
) -> crate::Result<Vec<(String, String)>> {
    let mut unmatched = Vec::new();
    // The senders of a cold source are in its own file, not in `store`.
    for source in configured
        .iter()
        .filter(|source| !source.self_names.is_empty() && !source.cold)
    {
        let names = match store.source(&source.name)? {
            Some(row) => SenderNames::read(
                store,
                &Visible {
                    deny: 0,
                    sources: vec![SourceInfo {
                        id: row.id,
                        name: row.name,
                        kind: row.kind,
                        cold: None,
                    }],
                },
            )?,
            None => SenderNames::default(),
        };
        for name in &source.self_names {
            if names
                .holding(&crate::text::normalize(name))
                .next()
                .is_none()
            {
                unmatched.push((source.name.clone(), name.clone()));
            }
        }
    }
    Ok(unmatched)
}

//! The changes of a request without hits that `search` tries, to say which of them would match
//! (R45).

use crate::search::Mode;

use super::contract::{Change, FilterArg, OneOrMany, SearchArgs};
use super::plan::query_words;

impl Change {
    /// `args` with this change made.
    pub(super) fn applied_to(&self, args: &SearchArgs) -> SearchArgs {
        let mut changed = args.clone();
        for arg in &self.without {
            match arg {
                FilterArg::Source => changed.source = None,
                FilterArg::Kind => changed.kind = None,
                FilterArg::ContainerId => changed.container_id = None,
                FilterArg::Sender => changed.sender = None,
                FilterArg::Recipient => changed.recipient = None,
                FilterArg::Folder => changed.folder = None,
                FilterArg::Category => changed.category = None,
                FilterArg::From => changed.from = None,
                FilterArg::To => changed.to = None,
            }
        }
        if let Some(mode) = self.mode {
            changed.mode = mode;
        }
        if let Some(category) = &self.category {
            changed.category = Some(OneOrMany::One(category.clone()));
        }
        changed
    }
}

/// The changes that `would_match` tries on `args`, a request that found nothing: the single changes, in
/// the order an answer lists them, and the combined changes, in the order they are tried. Together
/// the combined ones search every category without a filter, under `any` where `all` was asked, so
/// that none of them matches only when no word of the query is in a text. A request without a query
/// has no combined change.
pub(super) fn changes(args: &SearchArgs) -> (Vec<Change>, Vec<Change>) {
    let filters = args.filters();
    let words = args
        .query_text()
        .map_or(0, |query| query_words(query).len());
    let any = (args.mode == Mode::All && words >= 2).then_some(Mode::Any);
    let noise = || Some("noise".to_string());
    let mut single = Vec::new();
    if any.is_some() {
        single.push(Change {
            mode: any,
            ..Change::default()
        });
    }
    if args.category.is_none() {
        single.push(Change {
            category: noise(),
            ..Change::default()
        });
    }
    single.extend(filters.iter().map(|arg| Change {
        without: vec![*arg],
        ..Change::default()
    }));
    if args.query_text().is_none() {
        // The filters are the whole of a listing, so a change that leaves out all of them lists
        // items unrelated to it, and one that leaves none makes a request `search` refuses.
        single.retain(|change| !change.applied_to(args).filters().is_empty());
        return (single, Vec::new());
    }
    let mut combined: Vec<Change> = Vec::new();
    for change in [
        Change {
            without: filters.clone(),
            ..Change::default()
        },
        Change {
            mode: any,
            without: filters.clone(),
            ..Change::default()
        },
        Change {
            mode: any,
            category: noise(),
            without: filters
                .iter()
                .copied()
                .filter(|arg| *arg != FilterArg::Category)
                .collect(),
        },
    ] {
        // The request itself and a change already tried found nothing.
        if change != Change::default() && !single.contains(&change) && !combined.contains(&change) {
            combined.push(change);
        }
    }
    (single, combined)
}

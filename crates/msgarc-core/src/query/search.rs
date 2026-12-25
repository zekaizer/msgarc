//! The `search` tool: its plan, the filter of its request, its hits by relevance or in time order,
//! its count, and what the items the scope sees hold of the request (`docs/design/search.md`).

use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::params;

use super::Archive;
use super::budget::fit;
use super::contract::{
    Change, Matched, Matches, OneOrMany, QueryError, QueryResult, SearchArgs, SearchHit,
    SearchResult, Semantic,
};
use super::eval::Ranking;
use super::excerpt::{match_start, match_terms};
use super::plan::{ItemFilter, Plan, Query, categories, query_words};
use super::scope::{Allow, VISIBLE, Visible};
use super::senders::{KeptNames, SenderNames};
use super::would_match::changes;
use crate::search::{self, Direction, Key, Mode};

impl Archive<'_> {
    /// `search`, with a count and a page in time order that each examine at most `bound` rows.
    pub(super) fn search_within(
        &self,
        allow: &Allow,
        args: &SearchArgs,
        bound: usize,
    ) -> QueryResult<SearchResult> {
        let plan = Plan::of(args)?;
        let visible = self.visible(allow)?;
        let query = plan.query();
        let words = query.map_or_else(Vec::new, |query| query_words(query.text));
        let names = self.sender_names(&visible, args, &words)?;
        // `sender` may name someone of a cold source that the search covers; the words of the query
        // are looked up in the names of the archive alone.
        let senders = self.with_cold_senders(allow, &visible, &names, args);
        let filter = self.item_filter(&visible, &senders, args)?;
        let searched = query.map(|query| &query.words);
        let (semantic, hits, page) = match &plan {
            Plan::Relevance { query, limit } => {
                let (semantic, hits) =
                    self.ranked(&visible, &filter, query, args, *limit, Ranking::Hybrid)?;
                (semantic, hits, None)
            }
            Plan::Timeline {
                direction,
                after,
                limit,
                ..
            } => {
                let page = search::page(
                    self.store, searched, &filter, *direction, *after, *limit, bound,
                )?;
                let hits = self.listed(&visible, &page.keys, query)?;
                (Semantic::Disabled, hits, Some((*direction, page)))
            }
        };
        let matches = if args.cursor.is_none() && searched.is_none_or(search::Words::has_terms) {
            // The items the answer shows as selected: by relevance the lines marked `hit`, in time
            // order every hit, which a listing does not mark.
            let shown: HashSet<i64> = match page {
                None => hits
                    .iter()
                    .flat_map(|hit| hit.lines.iter().filter(|line| line.hit))
                    .map(|line| line.item_id)
                    .collect(),
                Some(_) => hits.iter().map(|hit| hit.anchor_item_id).collect(),
            };
            Some(match search::count(self.store, searched, &filter, bound)? {
                Matches::AtLeast(counted) => Matches::AtLeast(counted.max(shown.len())),
                total => total,
            })
        } else {
            None
        };
        // A page that a cursor reached, or that reads on, is part of a read that may select items.
        let found_nothing = hits.is_empty()
            && args.cursor.is_none()
            && page.as_ref().is_none_or(|(_, page)| page.more.is_none());
        let keyword_hit = hits
            .iter()
            .any(|hit| hit.matched.contains(&Matched::Keyword));
        let words_in_no_text = if args.mode == Mode::All && keyword_hit {
            Vec::new()
        } else {
            self.words_in_no_text(&visible, &words, searched)?
        };
        // A name that a text holds as well is still a person, found by `sender`, while a container
        // name that a text holds, such as a mail subject, is found by `query` already.
        let words_in_sender_names = names.naming_words(&words);
        let words_in_container_names =
            self.words_in_container_names(&visible, &words_in_no_text)?;
        let would_match = if found_nothing {
            let listing = match &plan {
                Plan::Timeline {
                    query: None,
                    direction,
                    ..
                } => Some((*direction, bound)),
                _ => None,
            };
            self.would_match(&visible, &senders, args, searched, listing)?
        } else {
            Vec::new()
        };
        let result = SearchResult {
            semantic,
            hits,
            matches,
            order: page.as_ref().map(|(direction, _)| (*direction).into()),
            next_cursor: None,
            words_in_no_text: words_in_no_text.into_iter().map(str::to_string).collect(),
            words_in_sender_names,
            words_in_container_names,
            would_match,
            cold: self.cold_matches(allow, &visible, args),
            hits_too_large: Vec::new(),
            truncated: false,
        };
        Ok(fit(
            result,
            page.as_ref().map(|(direction, page)| (*direction, page)),
        ))
    }

    /// The hits of a page in time order: each item alone, as a match of the words of `query` where
    /// given.
    fn listed(
        &self,
        visible: &Visible,
        keys: &[Key],
        query: Option<&Query>,
    ) -> QueryResult<Vec<SearchHit>> {
        let terms = query.map_or_else(Vec::new, |query| match_terms(query.text));
        let matched = query.map_or_else(Vec::new, |_| vec![Matched::Keyword]);
        keys.iter()
            .map(|key| {
                let row = self.item(visible, key.id)?;
                let (source, kind) = self.source_of(visible, &row);
                Ok(SearchHit {
                    anchor_item_id: row.id,
                    matched: matched.clone(),
                    source,
                    kind,
                    container: self.container_ref(row.container_id)?,
                    ts_start: self.ts(row.ts_ms),
                    ts_end: self.ts(row.ts_ms),
                    lines: vec![self.line(
                        &row,
                        query.is_some(),
                        match_start(&row.text, &terms),
                    )?],
                })
            })
            .collect()
    }

    /// `search` with one ranking or both and nothing but its hits, for the evaluation, which scores
    /// the ranking of the request as sent.
    pub fn search_as(
        &self,
        allow: &Allow,
        args: &SearchArgs,
        ranking: Ranking,
    ) -> QueryResult<SearchResult> {
        let Plan::Relevance { query, limit } = Plan::of(args)? else {
            return Err(QueryError::BadArgument(
                "an evaluation question is ranked by relevance: leave order and cursor out"
                    .to_string(),
            ));
        };
        let visible = self.visible(allow)?;
        let names = self.sender_names(&visible, args, &[])?;
        let filter = self.item_filter(&visible, &names, args)?;
        let (semantic, hits) = self.ranked(&visible, &filter, &query, args, limit, ranking)?;
        let result = SearchResult {
            semantic,
            hits,
            matches: None,
            order: None,
            next_cursor: None,
            words_in_no_text: Vec::new(),
            words_in_sender_names: Vec::new(),
            words_in_container_names: Vec::new(),
            would_match: Vec::new(),
            cold: Vec::new(),
            hits_too_large: Vec::new(),
            truncated: false,
        };
        Ok(fit(result, None))
    }

    /// The sender names that `args` or `words` need: those of `visible` where the request names a
    /// sender or the query has a word to look up, and none otherwise, which then nothing reads. The
    /// names of the last pass on the connection serve while the archive and the scope are the same.
    pub(super) fn sender_names(
        &self,
        visible: &Visible,
        args: &SearchArgs,
        words: &[&str],
    ) -> QueryResult<Arc<SenderNames>> {
        if args.sender.is_none() && words.is_empty() {
            return Ok(Arc::default());
        }
        let conn = self.store.conn();
        let archive = (
            conn.query_row("PRAGMA data_version", [], |row| row.get(0))?,
            conn.total_changes(),
        );
        let scope = (visible.all(), visible.deny);
        let mut kept = self.store.sender_names.borrow_mut();
        if let Some(kept) = kept
            .as_ref()
            .filter(|kept| kept.archive == archive && kept.scope == scope)
        {
            return Ok(kept.names.clone());
        }
        let names = Arc::new(SenderNames::read(self.store, visible)?);
        *kept = Some(KeptNames {
            archive,
            scope,
            names: names.clone(),
        });
        Ok(names)
    }

    /// The filter that the request `args` searches with, `sender` resolved against `names`, or the
    /// tool error of an argument that is malformed or names nothing the scope sees.
    pub(super) fn item_filter(
        &self,
        visible: &Visible,
        names: &SenderNames,
        args: &SearchArgs,
    ) -> QueryResult<ItemFilter> {
        let (from, to) = self.bounds(args.from.as_ref(), args.to.as_ref())?;
        if let (Some(start), Some(end), Some(from_text), Some(to_text)) =
            (from, to, &args.from, &args.to)
            && start >= end
        {
            return Err(QueryError::BadArgument(format!(
                "from {from_text:?} is not earlier than to {to_text:?}, so the time span is empty"
            )));
        }
        for id in args.container_id.iter().flat_map(OneOrMany::to_vec) {
            self.visible_container(visible, id)?;
        }
        let senders = match args.sender.as_deref() {
            None => None,
            Some(sender) => {
                let part = crate::text::normalize(sender.trim());
                // A blank part is part of every name, or of every name with a space, and would
                // select nearly everything under the name of a filter.
                if part.trim().is_empty() {
                    return Err(QueryError::BadArgument(format!(
                        "sender {sender:?} is blank; a sender needs a part of a name, as the lines of hits show it"
                    )));
                }
                let held: Vec<String> =
                    names.holding(&part).map(|(name, _)| name.clone()).collect();
                if held.is_empty() {
                    return Err(QueryError::NotFound(format!(
                        "there is no sender whose name holds {sender:?}; sender matches a part of the name as the lines of hits show it"
                    )));
                }
                Some(held)
            }
        };
        Ok(ItemFilter {
            deny: visible.deny,
            sources: visible.select(args.source.as_ref(), args.kind.as_ref())?,
            containers: args.container_id.as_ref().map(OneOrMany::to_vec),
            from,
            to,
            senders,
            recipient: args.recipient.as_deref().map(crate::text::normalize),
            folder: args.folder.as_deref().map(crate::text::normalize),
            categories: categories(args.category.as_ref())?,
            addresses: self.addresses,
        })
    }

    /// The words that the title, the text and the attachment names of no visible item hold, in any
    /// category. A word that is the whole of `searched`, the words of the request, is looked up with
    /// them, which keep the checks of the request.
    fn words_in_no_text<'w>(
        &self,
        visible: &Visible,
        words: &[&'w str],
        searched: Option<&search::Words>,
    ) -> QueryResult<Vec<&'w str>> {
        let everything = ItemFilter::everything(visible);
        let mut absent = Vec::new();
        for word in words {
            let alone = search::Words::new(word, Mode::All);
            let alone = searched
                .filter(|searched| searched.same_as(&alone))
                .unwrap_or(&alone);
            if !search::has_match(self.store, Some(alone), &everything, None)? {
                absent.push(*word);
            }
        }
        Ok(absent)
    }

    /// The words that are part of the name of a container with a visible item, as the `query` of
    /// `containers` matches a name: both normalized.
    fn words_in_container_names(
        &self,
        visible: &Visible,
        words: &[&str],
    ) -> QueryResult<Vec<String>> {
        let wanted: Vec<String> = words
            .iter()
            .map(|word| crate::text::normalize(word))
            .collect();
        let mut found = vec![false; words.len()];
        let mut statement = self.store.conn().prepare_cached(&format!(
            "SELECT c.name FROM containers c
             WHERE EXISTS (SELECT 1 FROM items i WHERE i.container_id = c.id AND {VISIBLE})"
        ))?;
        let mut names = statement.query(params![visible.all(), visible.deny])?;
        while found.contains(&false) {
            let Some(row) = names.next()? else { break };
            let name: Option<String> = row.get(0)?;
            let name = crate::text::normalize(name.as_deref().unwrap_or(""));
            for (found, wanted) in found.iter_mut().zip(&wanted) {
                *found |= name.contains(wanted.as_str());
            }
        }
        Ok(words
            .iter()
            .zip(found)
            .filter(|(_, found)| *found)
            .map(|(word, _)| word.to_string())
            .collect())
    }

    /// The changes of `args`, a request without hits, that give a keyword match: every single change
    /// that does, or else the first combined change that does. A listing passes the `page` it reads,
    /// and a change matches only where the first page of the changed listing would hold a hit. A
    /// change that keeps the mode looks up `searched`, the words of the request; the others share the
    /// words of the other mode.
    fn would_match(
        &self,
        visible: &Visible,
        names: &SenderNames,
        args: &SearchArgs,
        searched: Option<&search::Words>,
        page: Option<(Direction, usize)>,
    ) -> QueryResult<Vec<Change>> {
        let other_mode = std::cell::OnceCell::new();
        let matches = |change: &Change| -> QueryResult<bool> {
            let changed = change.applied_to(args);
            let filter = self.item_filter(visible, names, &changed)?;
            let words = match changed.query_text() {
                None => None,
                Some(_) if changed.mode == args.mode && searched.is_some() => searched,
                Some(query) => {
                    Some(other_mode.get_or_init(|| search::Words::new(query, changed.mode)))
                }
            };
            Ok(search::has_match(self.store, words, &filter, page)?)
        };
        let (single, combined) = changes(&self.changeable(args));
        let mut matching = Vec::new();
        for change in single {
            if matches(&change)? {
                matching.push(change);
            }
        }
        if matching.is_empty() {
            for change in combined {
                if matches(&change)? {
                    return Ok(vec![change]);
                }
            }
        }
        Ok(matching)
    }
}

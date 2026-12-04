//! How a request is read from its arguments: the plan of a `search`, its query and words, the filter
//! its SQL takes, and the time bounds and the limits of every tool.

use crate::search::{self, Direction, Key};

use super::contract::{
    MAX_QUERY_CHARS, MAX_QUERY_WORDS, OneOrMany, Order, QueryError, QueryResult, SearchArgs,
};
use super::cursor::Cursor;
use super::scope::Visible;

/// The filter of a keyword search, in the form its SQL takes.
pub(crate) struct ItemFilter {
    /// Restrictions the scope blocks, as a mask of `restrictions.id` bits.
    pub deny: i64,
    /// JSON array of the ids of the visible sources the request selects.
    pub sources: String,
    /// None for every container.
    pub containers: Option<Vec<i64>>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// The sender names, as stored, that the `sender` of the request is a part of; None for every
    /// sender.
    pub senders: Option<Vec<String>>,
    /// Normalized with `text::normalize`, as is `folder`.
    pub recipient: Option<String>,
    pub folder: Option<String>,
    /// JSON array of the categories the request wants, as `search::category_sql` takes it.
    pub categories: String,
    /// The request may see recipient addresses.
    pub addresses: bool,
}

/// The `category` argument as a JSON array: `none`, a class, or `class/name`.
pub(super) fn categories(wanted: Option<&OneOrMany<String>>) -> QueryResult<String> {
    let Some(wanted) = wanted else {
        return Ok(search::DEFAULT_CATEGORIES.to_string());
    };
    let wanted = wanted.to_vec();
    if let Some(bad) = wanted.iter().find(|category| {
        *category != "none"
            && !msgarc_protocol::CATEGORY_CLASSES.contains(&category.as_str())
            && msgarc_protocol::category_parts(category).is_none()
    }) {
        return Err(QueryError::BadArgument(format!(
            "{bad:?} is not a category: none, noise, auto, or a class with a name such as auto/gerrit"
        )));
    }
    Ok(serde_json::to_string(&wanted).expect("strings serialize"))
}

impl ItemFilter {
    /// Every item `visible` holds, of every category.
    pub(super) fn everything(visible: &Visible) -> ItemFilter {
        ItemFilter {
            deny: visible.deny,
            sources: visible.all(),
            containers: None,
            from: None,
            to: None,
            senders: None,
            recipient: None,
            folder: None,
            categories: search::EVERY_CATEGORY.to_string(),
            addresses: false,
        }
    }

    pub(crate) fn item(&self) -> search::ItemMatch<'_> {
        search::ItemMatch {
            recipient: self.recipient.as_deref(),
            folder: self.folder.as_deref(),
            addresses: self.addresses,
        }
    }
}

/// A `from` or `to` argument as epoch milliseconds. A date alone stands for the start of that day,
/// or for the end of it when `end` is set.
pub(crate) fn time_bound(tz: &jiff::tz::TimeZone, text: &str, end: bool) -> QueryResult<i64> {
    let bad = || {
        QueryError::BadArgument(format!(
            "{text:?} is not a date (YYYY-MM-DD) or an RFC 3339 datetime"
        ))
    };
    if let Ok(ts) = text.parse::<jiff::Timestamp>() {
        return Ok(ts.as_millisecond());
    }
    let zoned = if text.contains(['T', 't', ' ']) {
        let datetime: jiff::civil::DateTime = text.parse().map_err(|_| bad())?;
        datetime.to_zoned_datetime(tz.clone())
    } else {
        let date: jiff::civil::Date = text.parse().map_err(|_| bad())?;
        let date = if end {
            date.tomorrow().map_err(|_| bad())?
        } else {
            date
        };
        date.to_zoned_datetime(tz.clone())
    };
    Ok(zoned.map_err(|_| bad())?.timestamp().as_millisecond())
}

/// The words of a query that an answer names: whitespace-separated as written, each once, in query
/// order, those that have a term to search.
pub(super) fn query_words(query: &str) -> Vec<&str> {
    let mut words = Vec::new();
    for word in query.split_whitespace() {
        if !words.contains(&word) && !crate::text::translate_query(word).is_empty() {
            words.push(word);
        }
    }
    words
}

/// `value`, or `default` when absent, kept within `min..=max`.
pub(super) fn bounded(value: Option<u32>, default: u32, min: u32, max: u32) -> usize {
    value.unwrap_or(default).clamp(min, max) as usize
}

/// How a `search` request reads the archive, parsed once from its arguments. A combination of them
/// that means nothing is a tool error here and has no variant.
pub(super) enum Plan<'a> {
    /// The best matches of `query`: a sample, without pages.
    Relevance { query: Query<'a>, limit: usize },
    /// Every item that the words of `query`, where given, and the filters select, each once, in time
    /// order after `after` where given, a page of `limit` at most.
    Timeline {
        query: Option<Query<'a>>,
        direction: Direction,
        after: Option<Key>,
        limit: usize,
    },
}

/// The query of a request, as written and as the index searches it.
pub(super) struct Query<'a> {
    pub(super) text: &'a str,
    pub(super) words: search::Words,
}

impl<'a> Plan<'a> {
    pub(super) fn of(args: &'a SearchArgs) -> QueryResult<Plan<'a>> {
        let query = args.query_text();
        match query {
            Some(query) => check_query(query)?,
            None if args.filters().is_empty() => {
                return Err(QueryError::BadArgument(if args.cursor.is_some() {
                    "the request has neither a query nor a filter: pass a cursor with the arguments of the request that returned it"
                } else {
                    "the request has neither a query nor a filter: give at least one search term, or a filter such as sender, container_id, category, from or to to list the items it selects"
                }
                .to_string()));
            }
            None => {}
        }
        let query = query.map(|text| Query {
            text,
            words: search::Words::new(text, args.mode),
        });
        let cursor = args.cursor.as_deref().map(Cursor::parse).transpose()?;
        let order = match (args.order, cursor) {
            (Some(order), Some(cursor)) if order != cursor.direction.into() => {
                let name = match cursor.direction {
                    Direction::Oldest => "oldest",
                    Direction::Newest => "newest",
                };
                return Err(QueryError::BadArgument(format!(
                    "the cursor reads on in order {name}: pass order {name} or leave order out"
                )));
            }
            (Some(order), _) => order,
            (None, Some(cursor)) => cursor.direction.into(),
            (None, None) if query.is_some() => Order::Relevance,
            (None, None) => Order::Newest,
        };
        let direction = match order {
            Order::Relevance => {
                return Ok(Plan::Relevance {
                    query: query.ok_or_else(|| {
                        QueryError::BadArgument(
                            "order relevance ranks the words of a query: give a query, or set order to oldest or newest to list the items the filters select"
                                .to_string(),
                        )
                    })?,
                    limit: bounded(args.limit, 10, 1, 50),
                });
            }
            Order::Oldest => Direction::Oldest,
            Order::Newest => Direction::Newest,
        };
        Ok(Plan::Timeline {
            query,
            direction,
            after: cursor.map(|cursor| cursor.after),
            limit: bounded(args.limit, 50, 1, 200),
        })
    }

    pub(super) fn query(&self) -> Option<&Query<'a>> {
        match self {
            Plan::Relevance { query, .. } => Some(query),
            Plan::Timeline { query, .. } => query.as_ref(),
        }
    }
}

/// The tool error of a query longer than a query can be.
fn check_query(query: &str) -> QueryResult<()> {
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(QueryError::BadArgument(format!(
            "the query is longer than {MAX_QUERY_CHARS} characters"
        )));
    }
    if query.split_whitespace().count() > MAX_QUERY_WORDS {
        return Err(QueryError::BadArgument(format!(
            "the query has more than {MAX_QUERY_WORDS} words"
        )));
    }
    Ok(())
}

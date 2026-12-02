//! The five read operations behind the MCP tools and the CLI (`docs/design/mcp.md`, "Tools"):
//! `search`, `context`, `range`, `sources` and `containers`. Every one applies the scope filter (R26)
//! and the response limits of `docs/design/security.md`, "Limits".

use std::collections::HashSet;
use std::sync::Arc;

use jiff::tz::TimeZone;
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{ScopeConfig, SourceConfig};
use crate::search::{self, Direction, Key, Mode};
use crate::store::Store;

pub const MAX_QUERY_CHARS: usize = 1000;
pub const MAX_QUERY_WORDS: usize = 32;
/// An item body longer than this is cut and marked `truncated`.
pub const MAX_TEXT_CHARS: usize = 4000;
/// Recipients a line shows at most; a line with more is marked truncated.
pub const MAX_RECIPIENTS: usize = 50;
/// A response longer than this, as JSON, loses trailing entries and is marked `truncated`.
pub const MAX_RESPONSE_CHARS: usize = 100_000;

#[derive(Debug)]
pub enum QueryError {
    /// An argument is malformed or out of range. The text is for the caller.
    BadArgument(String),
    /// No visible item or container has this id, or no visible source this name or kind. A hidden one
    /// gets the same answer as a missing one.
    NotFound(String),
    /// The archive could not be read. The caller gets a fixed text; the detail is for the daemon log.
    Archive(crate::Error),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryError::BadArgument(message) | QueryError::NotFound(message) => {
                f.write_str(message)
            }
            QueryError::Archive(_) => f.write_str("the archive could not be read"),
        }
    }
}

impl From<rusqlite::Error> for QueryError {
    fn from(error: rusqlite::Error) -> Self {
        QueryError::Archive(crate::Error::Db(error))
    }
}

impl From<crate::Error> for QueryError {
    fn from(error: crate::Error) -> Self {
        QueryError::Archive(error)
    }
}

pub type QueryResult<T> = std::result::Result<T, QueryError>;

/// The restrictions a request may see: everything for the CLI, the scope's `clearances` over MCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allow {
    All,
    Restrictions(Vec<String>),
}

impl Allow {
    pub fn of(scope: &ScopeConfig) -> Allow {
        Allow::of_restrictions(&scope.clearances)
    }

    fn allows(&self, restriction: &str) -> bool {
        match self {
            Allow::All => true,
            Allow::Restrictions(restrictions) => {
                restrictions.iter().any(|allowed| allowed == restriction)
            }
        }
    }
}

/// A single value is accepted where an array is expected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: Clone> OneOrMany<T> {
    fn to_vec(&self) -> Vec<T> {
        match self {
            OneOrMany::One(value) => vec![value.clone()],
            OneOrMany::Many(values) => values.clone(),
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchArgs {
    /// Search terms separated by whitespace. Leave it out to list the items that the other arguments
    /// select, newest first unless order is oldest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// `all`: every term must match. `any`: at least one term must match; list wording variants.
    #[serde(default)]
    pub mode: Mode,
    /// Also search by meaning when embedding is on.
    #[serde(default = "yes")]
    pub semantic: bool,
    /// Source names; an item of any one of them matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<OneOrMany<String>>,
    /// Source kinds such as `chat` or `email`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<OneOrMany<String>>,
    /// Container ids returned by `containers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<OneOrMany<i64>>,
    /// Part of the sender name, case-insensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Part of the name of a mail's recipient (to or cc), case-insensitive; also of the address
    /// where the scope shows addresses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    /// Part of the mail folder, such as `sent` or `inbox`, case-insensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// What the items are: `none` for messages between people, a class (`auto` for what a machine
    /// sent, `noise` for what nobody looks up again), or a class with a name such as `auto/gerrit`.
    /// An item of any one of them matches. Without it: everything but `noise`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<OneOrMany<String>>,
    /// `YYYY-MM-DD` (from the start of that day) or an RFC 3339 datetime (inclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `YYYY-MM-DD` (to the end of that day) or an RFC 3339 datetime (exclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Hits to return: by relevance 10 by default and at most 50, in time order 50 by default and
    /// at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `relevance`, the default with a query: the best matches, which can be a sample. `oldest` or
    /// `newest`: every item that the words, by keyword alone, and the filters select, each once, in
    /// time order, a page per call. `newest` is the default without a query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Order>,
    /// The next_cursor of the previous answer, to read on in the same time order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// The order of the hits of a `search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    Relevance,
    Oldest,
    Newest,
}

impl SearchArgs {
    /// `query` with every other argument at its default.
    pub fn new(query: impl Into<String>) -> SearchArgs {
        SearchArgs {
            query: Some(query.into()),
            mode: Mode::All,
            semantic: true,
            source: None,
            kind: None,
            container_id: None,
            sender: None,
            recipient: None,
            folder: None,
            category: None,
            from: None,
            to: None,
            limit: None,
            order: None,
            cursor: None,
        }
    }

    /// `query`, where it holds more than whitespace.
    fn query_text(&self) -> Option<&str> {
        self.query
            .as_deref()
            .filter(|query| !query.trim().is_empty())
    }

    /// The filter arguments this request sets, in the order of `FilterArg`.
    fn filters(&self) -> Vec<FilterArg> {
        // No `..`: an argument added to SearchArgs does not compile here until it is classed.
        let SearchArgs {
            query: _,
            mode: _,
            semantic: _,
            limit: _,
            order: _,
            cursor: _,
            source,
            kind,
            container_id,
            sender,
            recipient,
            folder,
            category,
            from,
            to,
        } = self;
        [
            (FilterArg::Source, source.is_some()),
            (FilterArg::Kind, kind.is_some()),
            (FilterArg::ContainerId, container_id.is_some()),
            (FilterArg::Sender, sender.is_some()),
            (FilterArg::Recipient, recipient.is_some()),
            (FilterArg::Folder, folder.is_some()),
            (FilterArg::Category, category.is_some()),
            (FilterArg::From, from.is_some()),
            (FilterArg::To, to.is_some()),
        ]
        .into_iter()
        .filter_map(|(arg, set)| set.then_some(arg))
        .collect()
    }
}

impl Change {
    /// `args` with this change made.
    fn applied_to(&self, args: &SearchArgs) -> SearchArgs {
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
fn changes(args: &SearchArgs) -> (Vec<Change>, Vec<Change>) {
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextArgs {
    /// The reference item, such as the `anchor_item_id` of a search hit.
    pub item_id: i64,
    /// Items before it in the same container, 10 by default, at most 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u32>,
    /// Items after it in the same container, 10 by default, at most 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u32>,
    /// Return the reply ancestors and descendants instead, in time order, at most 200 items.
    #[serde(default)]
    pub thread: bool,
    /// The character of the reference item's text to start from, 0 by default: pass the
    /// next_offset of its line to read a long text on. The other items start at 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RangeArgs {
    /// The container to read.
    pub container_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Items per call, 50 by default, at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The `next_cursor` of the previous answer, to read on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainersArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<OneOrMany<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<OneOrMany<String>>,
    /// Part of the container name, case-insensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Containers per call, 50 by default, at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The `next_cursor` of the previous answer, to read on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `sources` takes no argument.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourcesArgs {}

/// The five operations, by the names of their MCP tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    Search,
    Context,
    Range,
    Sources,
    Containers,
}

impl Tool {
    pub const ALL: [Tool; 5] = [
        Tool::Search,
        Tool::Context,
        Tool::Range,
        Tool::Sources,
        Tool::Containers,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Tool::Search => "search",
            Tool::Context => "context",
            Tool::Range => "range",
            Tool::Sources => "sources",
            Tool::Containers => "containers",
        }
    }
}

/// One item in an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub item_id: i64,
    /// The id the source gave the item, such as a mail's Message-ID: it stays the same when the
    /// archive is built again, so a citation can name it.
    pub source_item_id: String,
    pub ts: String,
    pub sender: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// At most `MAX_TEXT_CHARS` characters of the item's text.
    pub text: String,
    /// Where `text` starts in the item's text, in characters.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub text_offset: usize,
    /// The `offset` of `context` that reads the item's text on after `text`; absent at its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// The length of the item's text in characters, where `text` is not all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_chars: Option<usize>,
    /// The people a mail went to. Addresses only where the scope shows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipients: Vec<LineRecipient>,
    /// The mail folder the item was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// What the item is, as `class/name`, where it is not a message between people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The file names of the item's attachments; their content is not stored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// The item matched the search terms.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hit: bool,
    /// `text` is not all of the item's text, or the title, the sender or the recipients were cut.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRecipient {
    pub role: msgarc_protocol::Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerRef {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Semantic {
    Ok,
    Unavailable,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Matched {
    Keyword,
    Semantic,
}

/// What a search found, and what the items the scope sees hold of the words and the arguments of its
/// request. Every field besides `hits` is decided by visible items alone (R26).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub semantic: Semantic,
    pub hits: Vec<SearchHit>,
    /// How many visible items the words and the filters select, which can be more than the hits
    /// show. Absent where the query has no word that the index searches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<Matches>,
    /// The time order of `hits`; absent by relevance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Order>,
    /// In time order, where more may follow: the `cursor` that reads on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// The words of the query, as written, that the title, the text and the attachment names of no
    /// visible item hold, in any source, container, time and category. Not looked for under `mode`
    /// `all` when a hit matched by keyword, which holds every word.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words_in_no_text: Vec<String>,
    /// The words of the query that the sender name of a visible item holds, as `sender` compares
    /// them, whether or not a text holds them, in query order, each with the names that it selects
    /// as `sender`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words_in_sender_names: Vec<SenderWord>,
    /// The words that are part of the name of a container with a visible item, as the `query` of
    /// `containers` matches it. Looked for among `words_in_no_text` only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words_in_container_names: Vec<String>,
    /// Where `hits` is empty: each change of the request that alone gives a keyword match, or the
    /// first combined change that does when none alone does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub would_match: Vec<Change>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// A word of the query that names visible senders, as written, with their names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderWord {
    pub word: String,
    /// The names, as stored, that the word selects as `sender`, at most `NAMES_PER_WORD`: first those
    /// that the word is, then the others, each group in the order of `SenderNames`.
    pub names: Vec<String>,
    /// The word selects more names than `names` shows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

/// The names a `SenderWord` shows at most.
const NAMES_PER_WORD: usize = 5;

/// How many items the words and the filters of a search select: `{"total": n}`, or `{"at_least": n}`
/// where the count stopped at its bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Matches {
    #[serde(rename = "total")]
    Total(usize),
    /// Never fewer than the items the answer shows as selected: those its lines mark with `hit`, or in
    /// time order its hits.
    #[serde(rename = "at_least")]
    AtLeast(usize),
}

/// A change to a search request: the arguments a client sends next.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// Only ever `any`, for a request of `all` with two words or more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// Only ever `noise`, which a request without `category` leaves out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The filter arguments to leave out, in the order of `FilterArg`. Leaving out `category` searches
    /// everything but `noise`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub without: Vec<FilterArg>,
}

/// A `search` argument that narrows the items searched, by its name. The order is the order in which
/// an answer lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterArg {
    Source,
    Kind,
    ContainerId,
    Sender,
    Recipient,
    Folder,
    Category,
    From,
    To,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub anchor_item_id: i64,
    pub matched: Vec<Matched>,
    pub source: String,
    pub kind: String,
    pub container: ContainerRef,
    pub ts_start: String,
    pub ts_end: String,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextResult {
    pub item_id: i64,
    pub source: String,
    pub kind: String,
    pub container: ContainerRef,
    pub items: Vec<Line>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeResult {
    pub source: String,
    pub kind: String,
    pub container: ContainerRef,
    pub items: Vec<Line>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcesResult {
    pub sources: Vec<SourceSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSummary {
    pub name: String,
    pub kind: String,
    pub items: i64,
    pub containers: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_end: Option<String>,
    /// The sender names under which the user writes in the source, as the configuration gives them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub self_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainersResult {
    pub containers: Vec<ContainerSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSummary {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub source: String,
    pub kind: String,
    pub items: i64,
    pub ts_start: String,
    pub ts_end: String,
}

/// The archive as the query operations see it: a connection, the configured sources (whose restrictions
/// are not stored) and the time zone for dates without an offset and for returned timestamps.
pub struct Archive<'a> {
    pub store: &'a Store,
    pub sources: &'a [SourceConfig],
    pub tz: TimeZone,
    /// Semantic search, when embedding is on.
    pub semantic: Option<&'a dyn SemanticSource>,
    /// Lines show recipient addresses, and the recipient filter matches them.
    pub addresses: bool,
}

/// What the semantic half of a search needs: the vector of the query and the index of the model.
pub trait SemanticSource {
    /// The query's vector and the vector index, or why semantic search cannot run now: the endpoint
    /// did not answer within the query timeout, or the model changed.
    fn prepare(
        &self,
        store: &Store,
        query: &str,
    ) -> std::result::Result<(Vec<f32>, std::sync::Arc<search::vector::VectorIndex>), String>;
}

/// Which rankings a search uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ranking {
    Keyword,
    Semantic,
    Hybrid,
}

/// One question of an evaluation set, in the format of `eval/corpus/queries/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalQuery {
    pub id: String,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    pub search: SearchArgs,
    /// The items that hold the answer.
    #[serde(default)]
    pub relevant: Vec<ItemRef>,
    /// The scope to search in; the CLI's view when absent.
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemRef {
    pub source: String,
    pub id: String,
}

/// How one ranking did on one question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalScore {
    pub ranking: Ranking,
    /// The share of the relevant items among the lines of the hits.
    pub recall_lines: f64,
    /// The share of the relevant items that the hits mark as matched: their anchors and their lines
    /// with `hit`.
    pub recall_matched: f64,
    /// The reciprocal rank of the first hit whose lines hold a relevant item.
    pub reciprocal_rank: f64,
    pub semantic: Semantic,
}

impl Archive<'_> {
    /// The scores of the three rankings on `query`, or None when it has no relevant item that the
    /// archive holds.
    pub fn evaluate(
        &self,
        allow: &Allow,
        query: &EvalQuery,
    ) -> QueryResult<Option<Vec<EvalScore>>> {
        let mut relevant = HashSet::new();
        for item in &query.relevant {
            let id: Option<i64> = self
                .store
                .conn()
                .prepare_cached(
                    "SELECT i.id FROM items i JOIN sources s ON s.id = i.source_id WHERE s.name = ?1 AND i.src_item_id = ?2",
                )?
                .query_row(params![item.source, item.id], |row| row.get(0))
                .optional()?;
            relevant.extend(id);
        }
        if relevant.is_empty() {
            return Ok(None);
        }
        let mut args = query.search.clone();
        args.limit = Some(10);
        let mut scores = Vec::new();
        for ranking in [Ranking::Keyword, Ranking::Semantic, Ranking::Hybrid] {
            let result = self.search_as(allow, &args, ranking)?;
            let lines: HashSet<i64> = result
                .hits
                .iter()
                .flat_map(|hit| hit.lines.iter().map(|line| line.item_id))
                .collect();
            let matched: HashSet<i64> = result
                .hits
                .iter()
                .flat_map(|hit| {
                    hit.lines
                        .iter()
                        .filter(|line| line.hit)
                        .map(|line| line.item_id)
                        .chain([hit.anchor_item_id])
                })
                .collect();
            let first = result.hits.iter().position(|hit| {
                hit.lines
                    .iter()
                    .any(|line| relevant.contains(&line.item_id))
            });
            let share = |found: &HashSet<i64>| {
                relevant.intersection(found).count() as f64 / relevant.len() as f64
            };
            scores.push(EvalScore {
                ranking,
                recall_lines: share(&lines),
                recall_matched: share(&matched),
                reciprocal_rank: first.map_or(0.0, |rank| 1.0 / (rank as f64 + 1.0)),
                semantic: result.semantic,
            });
        }
        Ok(Some(scores))
    }
}

/// Each ranking contributes `1 / (RRF_K + rank)` to a unit's fused score.
const RRF_K: f64 = 60.0;
/// Items and chunks each ranking contributes to the fusion.
const CANDIDATES: usize = 100;

/// What one search hit is made of: a chunk, or a single item that is in no usable chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Unit {
    Chunk(i64),
    Item(i64),
}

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
fn categories(wanted: Option<&OneOrMany<String>>) -> QueryResult<String> {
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
    fn everything(visible: &Visible) -> ItemFilter {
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

/// The sender names of the visible items that are not deleted, of every category, each once as
/// stored and as `text::normalize` leaves it: what a `sender` resolves to, and what
/// `words_in_sender_names` looks words up in. `read` sorts them by the normalized name, then the
/// stored one.
#[derive(Default)]
struct SenderNames(Vec<(String, String)>);

/// The sender names that one pass read on a connection, with what they depend on.
pub(crate) struct KeptNames {
    /// `PRAGMA data_version` and `total_changes()` of the connection, read in the snapshot of the
    /// pass: the first changes when another connection commits, the second when this one writes.
    archive: (i64, u64),
    /// The visible sources, as `Visible::all` gives them, and the blocked restrictions.
    scope: (String, i64),
    names: Arc<SenderNames>,
}

impl SenderNames {
    fn read(store: &Store, visible: &Visible) -> crate::Result<SenderNames> {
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
        // The order of `SELECT DISTINCT` follows the plan, and `words_in_sender_names` shows names
        // in this order.
        names.sort_by(|(stored, normalized), (other, other_normalized)| {
            (normalized, stored).cmp(&(other_normalized, other))
        });
        Ok(SenderNames(names))
    }

    /// The names of the items of `sources` that the restrictions `deny` leave visible, by source id,
    /// in one pass. A source without such an item has no entry.
    fn read_by_source(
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
    fn holding<'n>(&'n self, part: &'n str) -> impl Iterator<Item = &'n (String, String)> {
        self.0
            .iter()
            .filter(move |(_, normalized)| normalized.contains(part))
    }

    /// The words that a name holds, each with the names that it selects as `sender`.
    fn naming_words(&self, words: &[&str]) -> Vec<SenderWord> {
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
                        .map(|(stored, _)| stored.clone())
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
    for source in configured
        .iter()
        .filter(|source| !source.self_names.is_empty())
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

struct SourceInfo {
    id: i64,
    name: String,
    kind: String,
}

/// What a scope may see of the archive at the time of one request.
struct Visible {
    deny: i64,
    /// Sources that no source restriction of the scope's blocked set marks, by name.
    sources: Vec<SourceInfo>,
}

impl Visible {
    fn get(&self, id: i64) -> Option<&SourceInfo> {
        self.sources.iter().find(|source| source.id == id)
    }

    /// The sources whose name and kind are among the given ones, where given. A name or a kind that no
    /// visible source has is an error that lists the visible ones, so that a hidden source reads as a
    /// missing one (R26).
    fn select(
        &self,
        names: Option<&OneOrMany<String>>,
        kinds: Option<&OneOrMany<String>>,
    ) -> QueryResult<String> {
        let names = names.map(OneOrMany::to_vec);
        let kinds = kinds.map(OneOrMany::to_vec);
        let unknown = |what: String, plural: &str, known: &[&str]| {
            QueryError::NotFound(if known.is_empty() {
                format!("{what}; this scope has no source")
            } else {
                format!("{what}; the {plural} are {}", known.join(", "))
            })
        };
        let known_names: Vec<&str> = self.sources.iter().map(|s| s.name.as_str()).collect();
        if let Some(name) = names
            .iter()
            .flatten()
            .find(|name| !known_names.contains(&name.as_str()))
        {
            return Err(unknown(
                format!("there is no source named {name:?}"),
                "sources",
                &known_names,
            ));
        }
        let mut known_kinds: Vec<&str> = self.sources.iter().map(|s| s.kind.as_str()).collect();
        known_kinds.sort();
        known_kinds.dedup();
        if let Some(kind) = kinds
            .iter()
            .flatten()
            .find(|kind| !known_kinds.contains(&kind.as_str()))
        {
            return Err(unknown(
                format!("there is no source of kind {kind:?}"),
                "kinds",
                &known_kinds,
            ));
        }
        Ok(json_ids(
            self.sources
                .iter()
                .filter(|source| {
                    names
                        .as_ref()
                        .is_none_or(|names| names.contains(&source.name))
                })
                .filter(|source| {
                    kinds
                        .as_ref()
                        .is_none_or(|kinds| kinds.contains(&source.kind))
                })
                .map(|source| source.id),
        ))
    }

    fn all(&self) -> String {
        json_ids(self.sources.iter().map(|source| source.id))
    }
}

/// What `allow` may see of the archive now: the mask of blocked restriction bits, which holds every bit
/// that names no allowed restriction, and the sources that no source restriction of the plugin or the
/// configuration hides. A source that is not in the configuration is seen by `Allow::All` alone.
fn visible(store: &Store, configured: &[SourceConfig], allow: &Allow) -> crate::Result<Visible> {
    let conn = store.conn();
    // Every bit that names no allowed restriction is blocked, so a restriction created after this read is too.
    let mut deny = 0;
    if allow != &Allow::All {
        let mut allowed = 0i64;
        let mut statement = conn.prepare_cached("SELECT id, name FROM restrictions")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (bit, name) = row?;
            if allow.allows(&name) {
                allowed |= 1 << bit;
            }
        }
        deny = !allowed;
    }
    let mut statement =
        conn.prepare_cached("SELECT id, name, kind, restriction_mask FROM sources ORDER BY name")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut sources = Vec::new();
    for row in rows {
        let (id, name, kind, mask) = row?;
        // Restrictions of the configuration apply to every item of the source and are not stored: a
        // source gone from the configuration has lost them.
        let hidden = match configured.iter().find(|source| source.name == name) {
            Some(source) => source
                .restrictions
                .iter()
                .any(|restriction| !allow.allows(restriction)),
            None => allow != &Allow::All,
        };
        if mask & deny == 0 && !hidden {
            sources.push(SourceInfo { id, name, kind });
        }
    }
    Ok(Visible { deny, sources })
}

/// The mask of blocked restriction bits and the ids of the configured sources `allow` may see; for the
/// embed stage, which sends only what `embed.clearances` allows (R29). A source gone from the
/// configuration is left out: its configuration restrictions are no longer known.
pub(crate) fn allowed(
    store: &Store,
    configured: &[SourceConfig],
    allow: &Allow,
) -> crate::Result<(i64, Vec<i64>)> {
    let visible = visible(store, configured, allow)?;
    Ok((
        visible.deny,
        visible
            .sources
            .iter()
            .filter(|source| configured.iter().any(|c| c.name == source.name))
            .map(|source| source.id)
            .collect(),
    ))
}

/// Allows the restrictions of a list in which `*` allows every restriction, like a scope's `clearances`.
impl Allow {
    pub fn of_restrictions(restrictions: &[String]) -> Allow {
        if restrictions.iter().any(|restriction| restriction == "*") {
            Allow::All
        } else {
            Allow::Restrictions(restrictions.to_vec())
        }
    }
}

fn json_ids(ids: impl Iterator<Item = i64>) -> String {
    serde_json::to_string(&ids.collect::<Vec<_>>()).expect("integers serialize")
}

/// The columns `ItemRow::read` takes, from `items i`.
const ITEM: &str = concat!(
    "i.id, i.source_id, i.container_id, i.src_item_id, i.ts_ms, i.seq, i.sender_name, i.title, i.text, i.reply_to, ",
    crate::store::attachment_names_sql!(),
    ", i.folder, i.category || '/' || i.category_name"
);

/// The condition every query adds: not deleted, no blocked restriction, a visible source. ?1 is the JSON
/// array of the visible source ids and ?2 the mask of blocked restrictions.
const VISIBLE: &str = "i.deleted_at IS NULL AND (i.restriction_mask & ?2) = 0 AND i.source_id IN (SELECT value FROM json_each(?1))";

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

/// `seq` of an item that has none, as it sorts: before every number.
pub(crate) const NO_SEQ: i64 = i64::MIN;

#[derive(Debug, Clone)]
struct ItemRow {
    id: i64,
    source_id: i64,
    container_id: i64,
    src_item_id: String,
    ts_ms: i64,
    seq: Option<i64>,
    sender: Option<String>,
    title: Option<String>,
    text: String,
    reply_to: Option<String>,
    /// The names of the attachments, in their order.
    attachments: Vec<String>,
    folder: Option<String>,
    /// `class/name`.
    category: Option<String>,
}

impl ItemRow {
    fn read(row: &rusqlite::Row) -> rusqlite::Result<ItemRow> {
        Ok(ItemRow {
            id: row.get(0)?,
            source_id: row.get(1)?,
            container_id: row.get(2)?,
            src_item_id: row.get(3)?,
            ts_ms: row.get(4)?,
            seq: row.get(5)?,
            sender: row.get(6)?,
            title: row.get(7)?,
            text: row.get(8)?,
            reply_to: row.get(9)?,
            attachments: crate::store::attachment_names(row, 10)?,
            folder: row.get(11)?,
            category: row.get(12)?,
        })
    }

    /// The position in the order of a container: `(ts_ms, seq, id)`.
    fn key(&self) -> (i64, i64, i64) {
        (self.ts_ms, self.seq.unwrap_or(NO_SEQ), self.id)
    }
}

/// `text` cut at `MAX_TEXT_CHARS` characters, and whether it was.
fn cut(text: &str) -> (String, bool) {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => (text[..end].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// Characters a search line shows before the first match in a text longer than a line holds.
const LEAD_CHARS: usize = 400;

/// The words of a query that an answer names: whitespace-separated as written, each once, in query
/// order, those that have a term to search.
fn query_words(query: &str) -> Vec<&str> {
    let mut words = Vec::new();
    for word in query.split_whitespace() {
        if !words.contains(&word) && !crate::text::translate_query(word).is_empty() {
            words.push(word);
        }
    }
    words
}

/// The terms of a search query as `text::normalize` leaves them, for finding where a text matched.
fn match_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|term| crate::text::normalize(term.strip_suffix('*').unwrap_or(term)))
        .filter(|term| term.chars().any(char::is_alphanumeric))
        .collect()
}

/// The character of `text` at which a search line starts: `LEAD_CHARS` before the first match of
/// `terms` where the text is longer than a line holds, so that the match is in the line; 0 where the
/// text fits or holds no term.
fn match_start(text: &str, terms: &[String]) -> usize {
    if text.chars().nth(MAX_TEXT_CHARS).is_none() {
        return 0;
    }
    let Some(at) = first_match(text, terms) else {
        return 0;
    };
    at.saturating_sub(LEAD_CHARS)
        .min(text.chars().count() - MAX_TEXT_CHARS)
}

/// The character of `text` where the earliest of `terms` begins in `text::normalize(text)`, the text
/// as the index sees it. A term that does not occur whole is looked for by its runs of letters and
/// digits, which the index matches across any separator.
fn first_match(text: &str, terms: &[String]) -> Option<usize> {
    let (normalized, pieces) = normalized_in_pieces(text);
    let earliest = |needles: &mut dyn Iterator<Item = &str>| {
        needles
            .filter(|needle| !needle.is_empty())
            .filter_map(|needle| normalized.find(needle))
            .min()
    };
    let at = earliest(&mut terms.iter().map(String::as_str)).or_else(|| {
        earliest(
            &mut terms
                .iter()
                .flat_map(|term| term.split(|c: char| !c.is_alphanumeric())),
        )
    })?;
    let index = pieces.partition_point(|piece| piece.normalized <= at) - 1;
    let piece = &pieces[index];
    let end = pieces.get(index + 1).map_or(text.len(), |next| next.byte);
    let mut part = &text[piece.byte..end];
    let mut before = normalized[piece.normalized..at].chars().count();
    // A long piece is counted in parts that start with an ASCII character: nothing composes with one
    // and none is a jamo, so the parts normalize to as many characters as the piece.
    let (mut from, mut skipped) = (0, 0);
    for (char, (byte, c)) in part.char_indices().enumerate() {
        if c.is_ascii() && byte - from >= PIECE_BYTES {
            let count = crate::text::normalize(&part[from..byte]).chars().count();
            if count > before {
                part = &part[..byte];
                break;
            }
            (before, from, skipped) = (before - count, byte, char);
        }
    }
    let part = &part[from..];
    // The normalized length of a prefix of the part never shrinks as the prefix grows, so the match
    // starts at the first character whose prefix normalizes past it.
    let ends: Vec<usize> = part
        .char_indices()
        .skip(1)
        .map(|(byte, _)| byte)
        .chain([part.len()])
        .collect();
    let within =
        ends.partition_point(|&end| crate::text::normalize(&part[..end]).chars().count() <= before);
    Some(piece.char + skipped + within)
}

/// Bytes a piece of `normalized_in_pieces` holds at least before it ends.
const PIECE_BYTES: usize = 256;

/// Where a piece of a text starts: its byte and its character in the text, and its byte in the text
/// normalized.
struct Piece {
    byte: usize,
    char: usize,
    normalized: usize,
}

/// `text::normalize(text)`, made piece by piece, with where each piece starts. A piece ends before
/// whitespace, an ASCII digit, a Hangul syllable or a CJK ideograph, which `text::normalize` does not
/// look past: none composes with what comes before it, none is a jamo of a run, and none is a cased
/// letter or a case-ignorable mark, which decide whether a sigma is final.
fn normalized_in_pieces(text: &str) -> (String, Vec<Piece>) {
    let mut normalized = String::with_capacity(text.len());
    let mut pieces = Vec::new();
    let mut start = Piece {
        byte: 0,
        char: 0,
        normalized: 0,
    };
    for (char, (byte, c)) in text.char_indices().enumerate() {
        let boundary = c.is_whitespace()
            || c.is_ascii_digit()
            || matches!(c, '\u{AC00}'..='\u{D7A3}' | '\u{4E00}'..='\u{9FFF}');
        if boundary && byte - start.byte >= PIECE_BYTES {
            normalized.push_str(&crate::text::normalize(&text[start.byte..byte]));
            pieces.push(start);
            start = Piece {
                byte,
                char,
                normalized: normalized.len(),
            };
        }
    }
    normalized.push_str(&crate::text::normalize(&text[start.byte..]));
    pieces.push(start);
    (normalized, pieces)
}

/// `value`, or `default` when absent, kept within `min..=max`.
fn bounded(value: Option<u32>, default: u32, min: u32, max: u32) -> usize {
    value.unwrap_or(default).clamp(min, max) as usize
}

/// How many leading entries fit in `budget` characters of JSON.
fn fitting<T: Serialize>(entries: &[T], budget: usize) -> usize {
    let mut used = 0;
    for (count, entry) in entries.iter().enumerate() {
        // The separating comma is counted with each entry.
        used += chars(entry) + 1;
        if used > budget {
            return count;
        }
    }
    entries.len()
}

fn chars<T: Serialize>(value: &T) -> usize {
    serde_json::to_string(value)
        .expect("answers serialize")
        .chars()
        .count()
}

/// What remains of `MAX_RESPONSE_CHARS` beside the envelope; the slack covers the `truncated` flag and
/// a cursor, which the envelope may not hold yet.
fn budget<T: Serialize>(envelope: &T) -> usize {
    MAX_RESPONSE_CHARS.saturating_sub(chars(envelope) + 100)
}

/// `result` without the trailing hits that do not fit beside its other fields, marked `truncated`
/// where it lost any. A page in time order keeps one hit at least, as `range` keeps one item, and
/// carries the cursor that reads on after the last hit it keeps.
fn fit(mut result: SearchResult, page: Option<(Direction, &search::Page)>) -> SearchResult {
    let mut hits = std::mem::take(&mut result.hits);
    let mut keep = fitting(&hits, budget(&result));
    if page.is_some() {
        keep = keep.max(1).min(hits.len());
    }
    result.truncated = keep < hits.len();
    if let Some((direction, page)) = page {
        let next = if result.truncated {
            Some(page.keys[keep - 1])
        } else {
            page.more
        };
        result.next_cursor = next.map(|after| Cursor { direction, after }.text());
    }
    hits.truncate(keep);
    result.hits = hits;
    result
}

/// How a `search` request reads the archive, parsed once from its arguments. A combination of them
/// that means nothing is a tool error here and has no variant.
enum Plan<'a> {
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
struct Query<'a> {
    text: &'a str,
    words: search::Words,
}

impl<'a> Plan<'a> {
    fn of(args: &'a SearchArgs) -> QueryResult<Plan<'a>> {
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

    fn query(&self) -> Option<&Query<'a>> {
        match self {
            Plan::Relevance { query, .. } => Some(query),
            Plan::Timeline { query, .. } => query.as_ref(),
        }
    }
}

impl From<Direction> for Order {
    fn from(direction: Direction) -> Order {
        match direction {
            Direction::Oldest => Order::Oldest,
            Direction::Newest => Order::Newest,
        }
    }
}

/// Where a page in time order ended, as its `next_cursor` says: `so:` reads on oldest first and `sn:`
/// newest first, after the item at `ts_ms:seq:id`. `range` and `containers` refuse it, and `search`
/// refuses theirs.
#[derive(Debug, Clone, Copy)]
struct Cursor {
    direction: Direction,
    after: Key,
}

impl Cursor {
    const PREFIXES: [(&'static str, Direction); 2] =
        [("so", Direction::Oldest), ("sn", Direction::Newest)];

    fn parse(text: &str) -> QueryResult<Cursor> {
        Cursor::PREFIXES
            .iter()
            .find_map(|(prefix, direction)| {
                let [ts_ms, seq, id] = parse_cursor::<3>(text, prefix).ok()?;
                Some(Cursor {
                    direction: *direction,
                    after: Key { ts_ms, seq, id },
                })
            })
            .ok_or_else(bad_cursor)
    }

    fn text(&self) -> String {
        let (prefix, _) = Cursor::PREFIXES
            .iter()
            .find(|(_, direction)| *direction == self.direction)
            .expect("every direction has a prefix");
        let Key { ts_ms, seq, id } = self.after;
        format!("{prefix}:{ts_ms}:{seq}:{id}")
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

fn bad_cursor() -> QueryError {
    QueryError::BadArgument("the cursor is not one that this tool returned".to_string())
}

/// `prefix:a:b:...` with as many integers as `N`.
fn parse_cursor<const N: usize>(text: &str, prefix: &str) -> QueryResult<[i64; N]> {
    let rest = text
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(':'))
        .ok_or_else(bad_cursor)?;
    let numbers: Vec<i64> = rest
        .split(':')
        .map(|part| part.parse().map_err(|_| bad_cursor()))
        .collect::<QueryResult<_>>()?;
    numbers.try_into().map_err(|_| bad_cursor())
}

fn arguments<T: serde::de::DeserializeOwned>(args: serde_json::Value) -> QueryResult<T> {
    // A tool without arguments may be called with none at all.
    let args = if args.is_null() {
        serde_json::Value::Object(Default::default())
    } else {
        args
    };
    serde_json::from_value(args).map_err(|error| QueryError::BadArgument(error.to_string()))
}

fn answer<T: Serialize>(result: &T, count: usize) -> QueryResult<(serde_json::Value, usize)> {
    Ok((
        serde_json::to_value(result).expect("answers serialize"),
        count,
    ))
}

impl Archive<'_> {
    /// Runs `tool` with arguments in their JSON form. Returns the answer and the number of hits,
    /// items, sources or containers it holds.
    pub fn call(
        &self,
        allow: &Allow,
        tool: Tool,
        args: serde_json::Value,
    ) -> QueryResult<(serde_json::Value, usize)> {
        // One read transaction: every statement of the call sees the same snapshot of the archive.
        let snapshot = self.store.conn().unchecked_transaction()?;
        let answer = self.dispatch(allow, tool, args);
        snapshot.finish()?;
        answer
    }

    fn dispatch(
        &self,
        allow: &Allow,
        tool: Tool,
        args: serde_json::Value,
    ) -> QueryResult<(serde_json::Value, usize)> {
        match tool {
            Tool::Search => {
                let result = self.search(allow, &arguments(args)?)?;
                answer(&result, result.hits.len())
            }
            Tool::Context => {
                let result = self.context(allow, &arguments(args)?)?;
                answer(&result, result.items.len())
            }
            Tool::Range => {
                let result = self.range(allow, &arguments(args)?)?;
                answer(&result, result.items.len())
            }
            Tool::Sources => {
                let SourcesArgs {} = arguments(args)?;
                let result = self.sources(allow)?;
                answer(&result, result.sources.len())
            }
            Tool::Containers => {
                let result = self.containers(allow, &arguments(args)?)?;
                answer(&result, result.containers.len())
            }
        }
    }

    fn visible(&self, allow: &Allow) -> QueryResult<Visible> {
        Ok(visible(self.store, self.sources, allow)?)
    }

    /// RFC 3339 with the offset of the time zone.
    fn ts(&self, ms: i64) -> String {
        match jiff::Timestamp::from_millisecond(ms) {
            Ok(ts) => ts
                .to_zoned_datetime(self.tz.clone())
                .strftime("%Y-%m-%dT%H:%M:%S%.f%:z")
                .to_string(),
            Err(_) => ms.to_string(),
        }
    }

    fn bound(&self, text: &str, end: bool) -> QueryResult<i64> {
        time_bound(&self.tz, text, end)
    }

    fn bounds(
        &self,
        from: Option<&String>,
        to: Option<&String>,
    ) -> QueryResult<(Option<i64>, Option<i64>)> {
        Ok((
            from.map(|from| self.bound(from, false)).transpose()?,
            to.map(|to| self.bound(to, true)).transpose()?,
        ))
    }

    /// The line of `row`, whose text starts at its character `start`, which is inside it or 0.
    fn line(&self, row: &ItemRow, hit: bool, start: usize) -> QueryResult<Line> {
        let begin = row
            .text
            .char_indices()
            .nth(start)
            .map_or(row.text.len(), |(at, _)| at);
        let (text, more) = cut(&row.text[begin..]);
        let whole = start == 0 && !more;
        let (sender, cut_sender) = cut(row.sender.as_deref().unwrap_or(""));
        let title = row.title.as_deref().map(cut);
        let mut statement = self.store.conn().prepare_cached(
            "SELECT role, name, address FROM item_recipients WHERE item_id = ?1 ORDER BY pos LIMIT ?2",
        )?;
        let mut recipients = statement
            .query_map(params![row.id, MAX_RECIPIENTS as i64 + 1], |r| {
                let role: String = r.get(0)?;
                Ok(LineRecipient {
                    // The schema admits to and cc only.
                    role: if role == "cc" {
                        msgarc_protocol::Role::Cc
                    } else {
                        msgarc_protocol::Role::To
                    },
                    name: r.get(1)?,
                    address: if self.addresses { r.get(2)? } else { None },
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let cut_recipients = recipients.len() > MAX_RECIPIENTS;
        recipients.truncate(MAX_RECIPIENTS);
        Ok(Line {
            item_id: row.id,
            source_item_id: row.src_item_id.clone(),
            ts: self.ts(row.ts_ms),
            sender,
            truncated: !whole
                || cut_sender
                || cut_recipients
                || title.as_ref().is_some_and(|(_, cut)| *cut),
            title: title.map(|(title, _)| title),
            text,
            text_offset: start,
            next_offset: more.then_some(start + MAX_TEXT_CHARS),
            text_chars: (!whole).then(|| row.text.chars().count()),
            recipients,
            folder: row.folder.clone(),
            category: row.category.clone(),
            attachments: row.attachments.clone(),
            hit,
        })
    }

    /// A visible item by id.
    fn item(&self, visible: &Visible, id: i64) -> QueryResult<ItemRow> {
        let sql = format!("SELECT {ITEM} FROM items i WHERE i.id = ?3 AND {VISIBLE}");
        self.store
            .conn()
            .prepare_cached(&sql)?
            .query_row(params![visible.all(), visible.deny, id], ItemRow::read)
            .optional()?
            .ok_or_else(|| QueryError::NotFound(format!("there is no item with id {id}")))
    }

    /// The chunk an item belongs to, the first part of a split item, when no item of it is hidden or
    /// deleted.
    fn chunk_of(&self, item: i64, deny: i64) -> QueryResult<Option<i64>> {
        Ok(self
            .store
            .conn()
            .prepare_cached(
                "SELECT k.id FROM chunk_items ci JOIN chunks k ON k.id = ci.chunk_id
                 WHERE ci.item_id = ?1 AND NOT EXISTS (
                     SELECT 1 FROM chunk_items o JOIN items i ON i.id = o.item_id
                     WHERE o.chunk_id = k.id AND (i.deleted_at IS NOT NULL OR (i.restriction_mask & ?2) != 0))
                 ORDER BY k.part_no, k.id LIMIT 1",
            )?
            .query_row(params![item, deny], |row| row.get(0))
            .optional()?)
    }

    fn text_hash(&self, chunk: i64) -> QueryResult<Vec<u8>> {
        Ok(self
            .store
            .conn()
            .prepare_cached("SELECT text_hash FROM chunks WHERE id = ?1")?
            .query_row([chunk], |row| row.get(0))?)
    }

    /// The visible items of a chunk, in container order.
    fn chunk_rows(&self, visible: &Visible, chunk: i64) -> QueryResult<Vec<ItemRow>> {
        let sql = format!(
            "SELECT {ITEM} FROM chunk_items ci JOIN items i ON i.id = ci.item_id
             WHERE ci.chunk_id = ?3 AND {VISIBLE} ORDER BY i.ts_ms, i.seq, i.id"
        );
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let rows =
            statement.query_map(params![visible.all(), visible.deny, chunk], ItemRow::read)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The name of a container, which the caller knows to exist.
    fn container_ref(&self, id: i64) -> QueryResult<ContainerRef> {
        let name: Option<String> = self
            .store
            .conn()
            .prepare_cached("SELECT name FROM containers WHERE id = ?1")?
            .query_row([id], |row| row.get(0))?;
        Ok(ContainerRef {
            id,
            name: name.as_deref().map(|name| cut(name).0),
        })
    }

    /// Up to `count` visible items next to `row` in its container, nearest first.
    fn neighbours(
        &self,
        visible: &Visible,
        row: &ItemRow,
        before: bool,
        count: usize,
    ) -> QueryResult<Vec<ItemRow>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let (compare, order) = if before { ("<", "DESC") } else { (">", "ASC") };
        let sql = format!(
            "SELECT {ITEM} FROM items i
             WHERE i.container_id = ?3 AND {VISIBLE}
               AND (i.ts_ms, coalesce(i.seq, {NO_SEQ}), i.id) {compare} (?4, ?5, ?6)
             ORDER BY i.ts_ms {order}, i.seq {order}, i.id {order}
             LIMIT ?7"
        );
        let (ts, seq, id) = row.key();
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let rows = statement.query_map(
            params![
                visible.all(),
                visible.deny,
                row.container_id,
                ts,
                seq,
                id,
                count as i64
            ],
            ItemRow::read,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `row` with `around` visible items on each side, in container order.
    fn window(
        &self,
        visible: &Visible,
        row: &ItemRow,
        before: usize,
        after: usize,
    ) -> QueryResult<Vec<ItemRow>> {
        let mut rows = self.neighbours(visible, row, true, before)?;
        rows.reverse();
        rows.push(row.clone());
        rows.extend(self.neighbours(visible, row, false, after)?);
        Ok(rows)
    }

    fn source_of(&self, visible: &Visible, row: &ItemRow) -> (String, String) {
        visible
            .get(row.source_id)
            .map(|source| (source.name.clone(), source.kind.clone()))
            .unwrap_or_default()
    }

    /// The `search` tool: the hits of both rankings, and what the items the scope sees say about the
    /// words and the arguments of the request (R45).
    pub fn search(&self, allow: &Allow, args: &SearchArgs) -> QueryResult<SearchResult> {
        self.search_within(allow, args, search::MAX_EXAMINED)
    }

    /// `search`, with a count and a page in time order that each examine at most `bound` rows.
    fn search_within(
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
        let filter = self.item_filter(&visible, &names, args)?;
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
            self.words_in_no_text(&visible, &words)?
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
            self.would_match(&visible, &names, args, listing)?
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
            truncated: false,
        };
        Ok(fit(result, None))
    }

    /// The sender names that `args` or `words` need: those of `visible` where the request names a
    /// sender or the query has a word to look up, and none otherwise, which then nothing reads. The
    /// names of the last pass on the connection serve while the archive and the scope are the same.
    fn sender_names(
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
    fn item_filter(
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
    /// category.
    fn words_in_no_text<'w>(
        &self,
        visible: &Visible,
        words: &[&'w str],
    ) -> QueryResult<Vec<&'w str>> {
        let everything = ItemFilter::everything(visible);
        let mut absent = Vec::new();
        for word in words {
            if !search::has_match(
                self.store,
                Some(&search::Words::new(word, Mode::All)),
                &everything,
                None,
            )? {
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
    /// and a change matches only where the first page of the changed listing would hold a hit.
    fn would_match(
        &self,
        visible: &Visible,
        names: &SenderNames,
        args: &SearchArgs,
        page: Option<(Direction, usize)>,
    ) -> QueryResult<Vec<Change>> {
        let matches = |change: &Change| -> QueryResult<bool> {
            let changed = change.applied_to(args);
            let filter = self.item_filter(visible, names, &changed)?;
            let words = changed
                .query_text()
                .map(|query| search::Words::new(query, changed.mode));
            Ok(search::has_match(
                self.store,
                words.as_ref(),
                &filter,
                page,
            )?)
        };
        let (single, combined) = changes(args);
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

    /// The `limit` best hits of `query` in `args`, whose filter is `filter`, under `ranking`, before the
    /// size limit.
    fn ranked(
        &self,
        visible: &Visible,
        filter: &ItemFilter,
        query: &Query,
        args: &SearchArgs,
        limit: usize,
        ranking: Ranking,
    ) -> QueryResult<(Semantic, Vec<SearchHit>)> {
        // The semantic ranking, when embedding is on and the request wants it.
        let mut semantic = Semantic::Disabled;
        let mut by_meaning: Vec<i64> = Vec::new();
        if let Some(source) = self
            .semantic
            .filter(|_| args.semantic && ranking != Ranking::Keyword)
        {
            match source.prepare(self.store, query.text) {
                Ok((vector, index)) => {
                    semantic = Semantic::Ok;
                    let sources: Vec<i64> =
                        serde_json::from_str(&filter.sources).expect("ids serialize");
                    let containers = args.container_id.as_ref().map(OneOrMany::to_vec);
                    let chunk_filter = search::vector::ChunkFilter {
                        sources: &sources,
                        containers: containers.as_deref(),
                        from: filter.from,
                        to: filter.to,
                        deny: visible.deny,
                        categories: &filter.categories,
                        senders: filter.senders.as_deref(),
                        item: filter.item(),
                    };
                    // A failing semantic half leaves the keyword hits.
                    match index.search(self.store, &vector, &chunk_filter, CANDIDATES) {
                        Ok(chunks) => {
                            by_meaning = chunks.into_iter().map(|(chunk, _)| chunk).collect()
                        }
                        Err(_) => semantic = Semantic::Unavailable,
                    }
                }
                Err(_) => semantic = Semantic::Unavailable,
            }
        }
        let fusing = semantic == Semantic::Ok;
        // More than `limit` even without fusion: a unit that folds into an earlier hit takes no place.
        let found = if ranking == Ranking::Semantic {
            Vec::new()
        } else {
            search::keyword_search(self.store, &query.words, filter, CANDIDATES)?
        };
        let matched: HashSet<i64> = found.iter().map(|hit| hit.id).collect();
        let terms = match_terms(query.text);

        // Fusion units, each with its best keyword rank and its semantic rank.
        let mut units: Vec<Unit> = Vec::new();
        let mut keyword_rank: std::collections::HashMap<Unit, usize> = Default::default();
        for (rank, hit) in found.iter().enumerate() {
            let unit = if fusing {
                self.chunk_of(hit.id, visible.deny)?
                    .map_or(Unit::Item(hit.id), Unit::Chunk)
            } else {
                Unit::Item(hit.id)
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = keyword_rank.entry(unit) {
                slot.insert(rank);
                units.push(unit);
            }
        }
        let semantic_rank: std::collections::HashMap<Unit, usize> = by_meaning
            .iter()
            .enumerate()
            .map(|(rank, chunk)| (Unit::Chunk(*chunk), rank))
            .collect();
        for chunk in &by_meaning {
            if !keyword_rank.contains_key(&Unit::Chunk(*chunk)) {
                units.push(Unit::Chunk(*chunk));
            }
        }
        let score = |unit: &Unit| {
            let part =
                |rank: Option<&usize>| rank.map_or(0.0, |rank| 1.0 / (RRF_K + *rank as f64 + 1.0));
            part(keyword_rank.get(unit)) + part(semantic_rank.get(unit))
        };
        // Stable: a tie keeps the keyword order, then the semantic order.
        units.sort_by(|a, b| score(b).total_cmp(&score(a)));
        let mut seen_texts = HashSet::new();
        // The hit that shows each item as a line.
        let mut shown: std::collections::HashMap<i64, usize> = Default::default();
        // Where the line of each item that matched starts: once per item, which windows can share.
        let mut starts: std::collections::HashMap<i64, usize> = Default::default();
        let mut hits: Vec<SearchHit> = Vec::new();
        for unit in units {
            if hits.len() == limit {
                break;
            }
            let rows = match unit {
                Unit::Item(id) => {
                    let row = self.item(visible, id)?;
                    self.window(visible, &row, 2, 2)?
                }
                Unit::Chunk(chunk) => {
                    // Units with the same text are one.
                    if !seen_texts.insert(self.text_hash(chunk)?) {
                        continue;
                    }
                    self.chunk_rows(visible, chunk)?
                }
            };
            let Some(first) = rows.first() else { continue };
            let anchor = match unit {
                Unit::Item(id) => rows.iter().find(|row| row.id == id).unwrap_or(first),
                Unit::Chunk(_) => found
                    .iter()
                    .find_map(|hit| rows.iter().find(|row| row.id == hit.id))
                    .unwrap_or(first),
            };
            let mut how = Vec::new();
            if keyword_rank.contains_key(&unit) {
                how.push(Matched::Keyword);
            }
            if semantic_rank.contains_key(&unit) {
                how.push(Matched::Semantic);
            }
            // A unit whose anchor an earlier hit shows adds its rankings to that hit, so that no hit
            // grows past its window and a run of matches does not take every place of the limit.
            if let Some(&earlier) = shown.get(&anchor.id) {
                let matched = &mut hits[earlier].matched;
                matched.extend(how);
                matched.sort();
                matched.dedup();
                continue;
            }
            for row in &rows {
                shown.entry(row.id).or_insert(hits.len());
            }
            let (source, kind) = self.source_of(visible, anchor);
            hits.push(SearchHit {
                anchor_item_id: anchor.id,
                matched: how,
                source,
                kind,
                container: self.container_ref(anchor.container_id)?,
                ts_start: self.ts(first.ts_ms),
                ts_end: self.ts(rows.last().map_or(first.ts_ms, |last| last.ts_ms)),
                lines: rows
                    .iter()
                    .map(|row| {
                        let hit = matched.contains(&row.id);
                        let start = if hit {
                            *starts
                                .entry(row.id)
                                .or_insert_with(|| match_start(&row.text, &terms))
                        } else {
                            0
                        };
                        self.line(row, hit, start)
                    })
                    .collect::<QueryResult<_>>()?,
            });
        }
        Ok((semantic, hits))
    }

    pub fn context(&self, allow: &Allow, args: &ContextArgs) -> QueryResult<ContextResult> {
        let visible = self.visible(allow)?;
        let anchor = self.item(&visible, args.item_id)?;
        let offset = args.offset.unwrap_or(0) as usize;
        if offset > 0 {
            let length = anchor.text.chars().count();
            if offset >= length {
                return Err(QueryError::BadArgument(format!(
                    "offset {offset} is not inside the text of item {}, which has {length} characters: \
                     pass a smaller offset, such as the next_offset of its line, or 0 to read from the start",
                    anchor.id
                )));
            }
        }
        let rows = if args.thread {
            self.thread(&visible, &anchor)?
        } else {
            let before = bounded(args.before, 10, 0, 100);
            let after = bounded(args.after, 10, 0, 100);
            self.window(&visible, &anchor, before, after)?
        };
        let (source, kind) = self.source_of(&visible, &anchor);
        let mut result = ContextResult {
            item_id: anchor.id,
            source,
            kind,
            container: self.container_ref(anchor.container_id)?,
            items: Vec::new(),
            truncated: false,
        };
        let mut lines: Vec<Line> = rows
            .iter()
            .map(|row| self.line(row, false, if row.id == anchor.id { offset } else { 0 }))
            .collect::<QueryResult<_>>()?;
        // Over the limit, the items farthest from the reference item go first.
        let budget = budget(&result);
        let sizes: Vec<usize> = lines.iter().map(|line| chars(line) + 1).collect();
        let at = rows.iter().position(|row| row.id == anchor.id).unwrap_or(0);
        let (mut low, mut high) = (0, lines.len());
        let mut used: usize = sizes.iter().sum();
        while used > budget && high - low > 1 {
            if at - low > high - 1 - at {
                used -= sizes[low];
                low += 1;
            } else {
                used -= sizes[high - 1];
                high -= 1;
            }
        }
        result.truncated = high - low < lines.len();
        lines.truncate(high);
        lines.drain(..low);
        result.items = lines;
        Ok(result)
    }

    /// The reply ancestors and descendants of `anchor` and `anchor` itself, in container order. A
    /// link to an item that is missing, deleted or hidden ends the walk in that direction.
    fn thread(&self, visible: &Visible, anchor: &ItemRow) -> QueryResult<Vec<ItemRow>> {
        const MAX: usize = 200;
        let conn = self.store.conn();
        let parent_sql = format!(
            "SELECT {ITEM} FROM items i WHERE i.source_id = ?3 AND i.src_item_id = ?4 AND {VISIBLE}"
        );
        let children_sql = format!(
            "SELECT {ITEM} FROM items i WHERE i.source_id = ?3 AND i.reply_to = ?4 AND {VISIBLE}
             ORDER BY i.ts_ms, i.seq, i.id LIMIT {MAX}"
        );
        let (sources, deny) = (visible.all(), visible.deny);
        let mut seen = HashSet::from([anchor.id]);
        let mut rows = vec![anchor.clone()];

        let mut current = anchor.clone();
        while rows.len() < MAX {
            let Some(parent) = &current.reply_to else {
                break;
            };
            let parent = conn
                .prepare_cached(&parent_sql)?
                .query_row(
                    params![sources, deny, current.source_id, parent],
                    ItemRow::read,
                )
                .optional()?;
            match parent {
                Some(parent) if seen.insert(parent.id) => {
                    rows.push(parent.clone());
                    current = parent;
                }
                _ => break,
            }
        }

        let mut queue = std::collections::VecDeque::from([anchor.clone()]);
        while let Some(node) = queue.pop_front() {
            let mut statement = conn.prepare_cached(&children_sql)?;
            let children = statement
                .query_map(
                    params![sources, deny, node.source_id, node.src_item_id],
                    ItemRow::read,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for child in children {
                if rows.len() >= MAX {
                    break;
                }
                if seen.insert(child.id) {
                    rows.push(child.clone());
                    queue.push_back(child);
                }
            }
        }
        rows.sort_by_key(ItemRow::key);
        Ok(rows)
    }

    /// A container that holds at least one visible item, with its source.
    fn visible_container<'v>(
        &self,
        visible: &'v Visible,
        id: i64,
    ) -> QueryResult<(ContainerRef, &'v SourceInfo)> {
        let sql = format!(
            "SELECT c.name, c.source_id FROM containers c
             WHERE c.id = ?3 AND EXISTS (SELECT 1 FROM items i WHERE i.container_id = c.id AND {VISIBLE})"
        );
        let found: Option<(Option<String>, i64)> = self
            .store
            .conn()
            .prepare_cached(&sql)?
            .query_row(params![visible.all(), visible.deny, id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let missing = || QueryError::NotFound(format!("there is no container with id {id}"));
        let (name, source_id) = found.ok_or_else(missing)?;
        let source = visible.get(source_id).ok_or_else(missing)?;
        Ok((
            ContainerRef {
                id,
                name: name.as_deref().map(|name| cut(name).0),
            },
            source,
        ))
    }

    pub fn range(&self, allow: &Allow, args: &RangeArgs) -> QueryResult<RangeResult> {
        let visible = self.visible(allow)?;
        let (container, source) = self.visible_container(&visible, args.container_id)?;
        let (from, to) = self.bounds(args.from.as_ref(), args.to.as_ref())?;
        let after = args
            .cursor
            .as_deref()
            .map(|cursor| parse_cursor::<3>(cursor, "r"))
            .transpose()?;
        let limit = bounded(args.limit, 50, 1, 200);
        let sql = format!(
            "SELECT {ITEM} FROM items i
             WHERE i.container_id = ?3 AND {VISIBLE}
               AND (?4 IS NULL OR i.ts_ms >= ?4) AND (?5 IS NULL OR i.ts_ms < ?5)
               AND (?6 IS NULL OR (i.ts_ms, coalesce(i.seq, {NO_SEQ}), i.id) > (?6, ?7, ?8))
             ORDER BY i.ts_ms, i.seq, i.id
             LIMIT ?9"
        );
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let mut rows = statement
            .query_map(
                params![
                    visible.all(),
                    visible.deny,
                    container.id,
                    from,
                    to,
                    after.map(|a| a[0]),
                    after.map(|a| a[1]),
                    after.map(|a| a[2]),
                    limit as i64 + 1
                ],
                ItemRow::read,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let mut result = RangeResult {
            source: source.name.clone(),
            kind: source.kind.clone(),
            container,
            items: Vec::new(),
            next_cursor: None,
            truncated: false,
        };
        let mut lines: Vec<Line> = rows
            .iter()
            .map(|row| self.line(row, false, 0))
            .collect::<QueryResult<_>>()?;
        let keep = fitting(&lines, budget(&result)).max(1).min(lines.len());
        result.truncated = keep < lines.len();
        lines.truncate(keep);
        if more || result.truncated {
            let (ts, seq, id) = rows[keep - 1].key();
            result.next_cursor = Some(format!("r:{ts}:{seq}:{id}"));
        }
        result.items = lines;
        Ok(result)
    }

    pub fn sources(&self, allow: &Allow) -> QueryResult<SourcesResult> {
        let visible = self.visible(allow)?;
        let sql = format!(
            "SELECT i.source_id, count(*), count(DISTINCT i.container_id), min(i.ts_ms), max(i.ts_ms)
             FROM items i WHERE {VISIBLE} GROUP BY i.source_id"
        );
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let counts = statement
            .query_map(params![visible.all(), visible.deny], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    (
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ),
                ))
            })?
            .collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;
        let configured = |source: &SourceInfo| {
            self.sources
                .iter()
                .find(|configured| configured.name == source.name)
                .map_or(&[][..], |configured| configured.self_names.as_slice())
        };
        let named: Vec<i64> = visible
            .sources
            .iter()
            .filter(|source| !configured(source).is_empty())
            .map(|source| source.id)
            .collect();
        // A name only hidden or deleted items carry would fail as `sender` in this scope (R26).
        let names = if named.is_empty() {
            Default::default()
        } else {
            SenderNames::read_by_source(self.store, &named, visible.deny)?
        };
        let sources = visible
            .sources
            .iter()
            .map(|source| {
                let counts = counts.get(&source.id);
                let self_names = configured(source)
                    .iter()
                    .filter(|name| {
                        names.get(&source.id).is_some_and(|names| {
                            names
                                .holding(&crate::text::normalize(name))
                                .next()
                                .is_some()
                        })
                    })
                    .cloned()
                    .collect();
                SourceSummary {
                    name: source.name.clone(),
                    kind: source.kind.clone(),
                    items: counts.map_or(0, |c| c.0),
                    containers: counts.map_or(0, |c| c.1),
                    ts_start: counts.map(|c| self.ts(c.2)),
                    ts_end: counts.map(|c| self.ts(c.3)),
                    self_names,
                }
            })
            .collect();
        Ok(SourcesResult { sources })
    }

    pub fn containers(
        &self,
        allow: &Allow,
        args: &ContainersArgs,
    ) -> QueryResult<ContainersResult> {
        let visible = self.visible(allow)?;
        let after = args
            .cursor
            .as_deref()
            .map(|cursor| parse_cursor::<2>(cursor, "c"))
            .transpose()?;
        let limit = bounded(args.limit, 50, 1, 200);
        let wanted = args.query.as_deref().map(crate::text::normalize);
        // Order, counts and spans come from the visible items alone: `containers.last_ts_ms` also
        // counts hidden and deleted items, and an order or a cursor made from it would show them.
        let sql = format!(
            "SELECT c.id, c.name, c.source_id, count(*), min(i.ts_ms), max(i.ts_ms) AS last
             FROM items i JOIN containers c ON c.id = i.container_id
             WHERE {VISIBLE} AND i.source_id IN (SELECT value FROM json_each(?3))
             GROUP BY c.id
             HAVING ?4 IS NULL OR (max(i.ts_ms), c.id) < (?4, ?5)
             ORDER BY last DESC, c.id DESC"
        );
        let selected = visible.select(args.source.as_ref(), args.kind.as_ref())?;
        let mut statement = self.store.conn().prepare_cached(&sql)?;
        let mut rows = statement.query(params![
            visible.all(),
            visible.deny,
            selected,
            after.map(|a| a[0]),
            after.map(|a| a[1])
        ])?;
        // The latest visible time of each container, for the cursor.
        let mut lasts = Vec::new();
        let mut containers = Vec::new();
        while containers.len() <= limit {
            let Some(row) = rows.next()? else { break };
            let name: Option<String> = row.get(1)?;
            if let Some(wanted) = &wanted
                && !crate::text::normalize(name.as_deref().unwrap_or("")).contains(wanted.as_str())
            {
                continue;
            }
            let source = visible
                .get(row.get(2)?)
                .expect("selected among the visible sources");
            let (first, last): (i64, i64) = (row.get(4)?, row.get(5)?);
            lasts.push(last);
            containers.push(ContainerSummary {
                id: row.get(0)?,
                name: name.as_deref().map(|name| cut(name).0),
                source: source.name.clone(),
                kind: source.kind.clone(),
                items: row.get(3)?,
                ts_start: self.ts(first),
                ts_end: self.ts(last),
            });
        }
        let more = containers.len() > limit;
        containers.truncate(limit);
        let mut result = ContainersResult {
            containers: Vec::new(),
            next_cursor: None,
            truncated: false,
        };
        let keep = fitting(&containers, budget(&result))
            .max(1)
            .min(containers.len());
        result.truncated = keep < containers.len();
        containers.truncate(keep);
        if more || result.truncated {
            result.next_cursor = Some(format!("c:{}:{}", lasts[keep - 1], containers[keep - 1].id));
        }
        result.containers = containers;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::clock::Clock;
    use crate::pipeline::index::index;
    use crate::store::NewItem;
    use std::collections::BTreeSet;

    struct FixedClock;

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            7
        }
    }

    const KST: TimeZone = TimeZone::fixed(jiff::tz::offset(9));

    fn ms(text: &str) -> i64 {
        text.parse::<jiff::Timestamp>().unwrap().as_millisecond()
    }

    /// An item on 2026-11-27 or 2026-11-28 in KST, written as `27T09:05`.
    fn item(id: &str, container: (&str, &str), at: &str, sender: &str, text: &str) -> NewItem {
        let (day, time) = at.split_once('T').unwrap();
        NewItem {
            src_item_id: id.to_string(),
            container_id: container.0.to_string(),
            container_name: Some(container.1.to_string()),
            sender_id: None,
            sender_name: sender.to_string(),
            ts_ms: ms(&format!("2026-11-{day}T{time}:00+09:00")),
            seq: None,
            title: None,
            text: text.to_string(),
            reply_to: None,
            attachments: vec![],
            extra: None,
            recipients: vec![],
            folder: None,
            restriction_mask: 0,
            category: None,
        }
    }

    struct Fixture {
        store: Store,
        configured: Vec<SourceConfig>,
    }

    impl Fixture {
        fn new() -> Fixture {
            Fixture {
                store: Store::open_in_memory().unwrap(),
                configured: vec![],
            }
        }

        /// Adds a configured source with `items`, restricting each item whose id is in `restricted`
        /// with its restriction.
        fn source(
            &mut self,
            name: &str,
            kind: &str,
            items: Vec<NewItem>,
            restricted: &[(&str, &str)],
        ) -> i64 {
            self.configured
                .push(crate::config::tests::source(name, &[]));
            let source = self.store.create_source(name, kind, "fake", 0).unwrap().id;
            let tx = self.store.begin().unwrap();
            for mut item in items {
                if let Some((_, restriction)) =
                    restricted.iter().find(|(id, _)| *id == item.src_item_id)
                {
                    item.restriction_mask =
                        tx.restriction_mask(&[restriction.to_string()]).unwrap();
                }
                tx.upsert_item(source, &item, 0, false).unwrap();
            }
            tx.commit().unwrap();
            source
        }

        /// Gives the configured source `name` these configuration restrictions.
        fn configure(&mut self, name: &str, restrictions: &[&str]) {
            let source = self
                .configured
                .iter_mut()
                .find(|source| source.name == name)
                .unwrap();
            *source = crate::config::tests::source(name, restrictions);
        }

        fn archive(&self) -> Archive<'_> {
            index(&self.store, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
            Archive {
                store: &self.store,
                sources: &self.configured,
                tz: KST,
                semantic: None,
                addresses: true,
            }
        }

        fn id(&self, src_item_id: &str) -> i64 {
            self.store
                .conn()
                .query_row(
                    "SELECT id FROM items WHERE src_item_id = ?1",
                    [src_item_id],
                    |row| row.get(0),
                )
                .unwrap()
        }

        fn container(&self, src_container_id: &str) -> i64 {
            self.store
                .conn()
                .query_row(
                    "SELECT id FROM containers WHERE src_container_id = ?1",
                    [src_container_id],
                    |row| row.get(0),
                )
                .unwrap()
        }

        /// The source item ids of the item ids, in order.
        fn names(&self, ids: impl IntoIterator<Item = i64>) -> Vec<String> {
            ids.into_iter()
                .map(|id| {
                    self.store
                        .conn()
                        .query_row("SELECT src_item_id FROM items WHERE id = ?1", [id], |row| {
                            row.get(0)
                        })
                        .unwrap()
                })
                .collect()
        }
    }

    const FAMILY: (&str, &str) = ("family", "가족방");
    const WORK: (&str, &str) = ("work", "업무방");
    const THREAD: (&str, &str) = ("thread-1", "Re: 회의");

    /// Two chat containers whose items interleave in time, a mail thread with replies, a source whose
    /// configuration restrictions it `hr`, a source whose plugin restrictions it `corp`, and a deleted item.
    fn archive() -> Fixture {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![
                item(
                    "f1",
                    FAMILY,
                    "27T09:00",
                    "홍길동",
                    "주간회의 자료 공유합니다",
                ),
                item("w1", WORK, "27T09:02", "박부장", "회의 준비"),
                item("f2", FAMILY, "27T09:05", "김철수", "점심 뭐 먹지"),
                item("f3", FAMILY, "27T09:10", "홍길동", "회의 끝나고 점심"),
                item("w2", WORK, "27T09:12", "박부장", "보고서 마감"),
                item("f4", FAMILY, "27T09:15", "이영희", "저녁 약속"),
                item("f5", FAMILY, "27T09:20", "김철수", "회의 내일로 미룹시다"),
                item("f6", FAMILY, "27T09:25", "김철수", "회의 취소"),
            ],
            &[("w2", "corp")],
        );
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        assert!(tx.delete_item(chat, "f6", 0).unwrap());
        tx.commit().unwrap();

        let mut m1 = item("m1", THREAD, "28T08:00", "Kim", "안건 정리");
        m1.title = Some("회의 안건".to_string());
        let mut m2 = item("m2", THREAD, "28T09:00", "Lee", "확인했습니다");
        m2.reply_to = Some("m1".to_string());
        let mut m3 = item("m3", THREAD, "28T10:00", "Kim", "회의실 예약");
        m3.reply_to = Some("m2".to_string());
        let mut m4 = item("m4", THREAD, "28T11:00", "Park", "참석합니다");
        m4.reply_to = Some("m1".to_string());
        f.source("mail", "email", vec![m1, m2, m3, m4], &[]);

        f.source(
            "secret",
            "chat",
            vec![item(
                "s1",
                ("hr", "인사방"),
                "27T08:00",
                "인사팀",
                "회의 인사 평가",
            )],
            &[],
        );
        f.configure("secret", &["hr"]);

        let vendor = f.source(
            "vendor",
            "chat",
            vec![item(
                "v1",
                ("v", "협력사방"),
                "27T07:00",
                "협력사",
                "회의 일정",
            )],
            &[],
        );
        let tx = f.store.begin().unwrap();
        let corp = tx.restriction_mask(&["corp".to_string()]).unwrap();
        tx.set_source_restrictions(vendor, corp, false).unwrap();
        tx.commit().unwrap();
        f
    }

    fn none() -> Allow {
        Allow::Restrictions(vec![])
    }

    fn restrictions(names: &[&str]) -> Allow {
        Allow::Restrictions(names.iter().map(|n| n.to_string()).collect())
    }

    fn search_args(query: &str) -> SearchArgs {
        serde_json::from_value(json!({ "query": query })).unwrap()
    }

    /// The items that matched: those of the lines with `hit` set.
    fn found(f: &Fixture, allow: &Allow, args: &SearchArgs) -> Vec<String> {
        let result = f.archive().search(allow, args).unwrap();
        let mut names = f.names(result.hits.iter().flat_map(|hit| {
            hit.lines
                .iter()
                .filter(|line| line.hit)
                .map(|line| line.item_id)
        }));
        names.sort();
        names.dedup();
        names
    }

    fn with(query: &str, extra: serde_json::Value) -> SearchArgs {
        let mut args = json!({ "query": query });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(args).unwrap()
    }

    #[test]
    fn arguments_accept_a_single_value_for_an_array_and_refuse_unknown_keys() {
        let args = with("회의", json!({"source": "chat-main", "container_id": 3}));
        assert_eq!(args.source, Some(OneOrMany::One("chat-main".to_string())));
        assert_eq!(args.container_id, Some(OneOrMany::One(3)));
        assert_eq!(
            (args.mode, args.semantic, args.limit),
            (Mode::All, true, None)
        );
        let any: SearchArgs = serde_json::from_value(json!({"query": "a", "mode": "any"})).unwrap();
        assert_eq!(any.mode, Mode::Any);
        assert!(
            serde_json::from_value::<SearchArgs>(json!({"query": "a", "scope": "all"})).is_err()
        );
        assert!(serde_json::from_value::<ContextArgs>(json!({"item_id": "7"})).is_err());
    }

    #[test]
    fn a_line_carries_the_id_the_source_gave_the_item() {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![item(
                "r1:8812",
                FAMILY,
                "27T09:05",
                "홍길동",
                "주간회의 자료",
            )],
            &[],
        );
        let a = f.archive();
        let found = a.search(&Allow::All, &SearchArgs::new("주간회의")).unwrap();
        assert_eq!(found.hits[0].lines[0].source_item_id, "r1:8812");
        let around = a
            .context(
                &Allow::All,
                &ContextArgs {
                    item_id: f.id("r1:8812"),
                    before: None,
                    after: None,
                    thread: false,
                    offset: None,
                },
            )
            .unwrap();
        assert_eq!(around.items[0].source_item_id, "r1:8812");
    }

    #[test]
    fn a_line_names_the_attachments_of_its_item() {
        let mut f = Fixture::new();
        let mut mail = item("m1", THREAD, "27T09:05", "Park", "자료 첨부합니다");
        mail.attachments = serde_json::from_value(
            json!([{"name": "회의록.pdf", "mime": "application/pdf", "size": 1200}, {"name": "a.png"}]),
        )
        .unwrap();
        f.source(
            "work-mail",
            "email",
            vec![mail, item("m2", THREAD, "27T09:06", "Kim", "확인")],
            &[],
        );
        let found = f
            .archive()
            .search(&Allow::All, &SearchArgs::new("첨부"))
            .unwrap();
        let lines = &found.hits[0].lines;
        assert_eq!(lines[0].attachments, ["회의록.pdf", "a.png"]);
        assert!(lines[1].attachments.is_empty());
        assert!(
            !serde_json::to_string(&lines[1])
                .unwrap()
                .contains("attachments"),
            "an item without attachments has no field"
        );
    }

    fn to(name: Option<&str>, address: &str) -> msgarc_protocol::Recipient {
        msgarc_protocol::Recipient {
            role: msgarc_protocol::Role::To,
            name: name.map(str::to_string),
            address: Some(address.to_string()),
        }
    }

    /// Two mails of one thread: `m1` sent to Kim with Lee copied, `m2` Kim's answer in the inbox.
    fn mails() -> Fixture {
        let mut f = Fixture::new();
        let mut sent = item("m1", THREAD, "27T09:00", "Park", "회의 자료 보냅니다");
        sent.recipients = vec![
            to(Some("Kim Minsu"), "kim@corp.example"),
            msgarc_protocol::Recipient {
                role: msgarc_protocol::Role::Cc,
                name: None,
                address: Some("lee@corp.example".into()),
            },
        ];
        sent.folder = Some("Sent Items".into());
        let mut answer = item(
            "m2",
            THREAD,
            "27T09:10",
            "Kim Minsu",
            "회의 자료 확인했습니다",
        );
        answer.recipients = vec![to(Some("Park"), "park@corp.example")];
        answer.folder = Some("INBOX".into());
        f.source("mail", "email", vec![sent, answer], &[]);
        f
    }

    #[test]
    fn r34_a_mail_line_shows_recipient_addresses_only_where_allowed() {
        let f = mails();
        let lines = |addresses: bool| {
            let archive = Archive {
                addresses,
                ..f.archive()
            };
            let found = archive
                .search(&Allow::All, &SearchArgs::new("보냅니다"))
                .unwrap();
            found.hits[0].lines.clone()
        };
        let shown = lines(true);
        let sent = shown
            .iter()
            .find(|line| line.source_item_id == "m1")
            .unwrap();
        assert_eq!(sent.folder.as_deref(), Some("Sent Items"));
        assert_eq!(
            serde_json::to_value(&sent.recipients).unwrap(),
            json!([
                {"role": "to", "name": "Kim Minsu", "address": "kim@corp.example"},
                {"role": "cc", "address": "lee@corp.example"}
            ])
        );
        let hidden = lines(false);
        let sent = hidden
            .iter()
            .find(|line| line.source_item_id == "m1")
            .unwrap();
        assert_eq!(
            serde_json::to_value(&sent.recipients).unwrap(),
            json!([{"role": "to", "name": "Kim Minsu"}, {"role": "cc"}]),
            "a copied recipient without a name still counts"
        );
        assert!(
            !serde_json::to_string(&hidden).unwrap().contains('@'),
            "{hidden:?}"
        );
    }

    /// Three mails with the word 회의: one between people, one of a review system, one unwanted.
    fn categorized() -> Fixture {
        let mut f = Fixture::new();
        let person = item("m1", THREAD, "27T09:00", "Park", "회의 자료 보냅니다");
        let mut review = item("m2", THREAD, "27T09:10", "Gerrit", "회의 안건 patch set 2");
        review.category = Some("auto/gerrit".into());
        let mut spam = item("m3", THREAD, "27T09:20", "Lotto", "회의 없이 당첨");
        spam.category = Some("noise/spam".into());
        f.source("mail", "email", vec![person, review, spam], &[]);
        f
    }

    #[test]
    fn r43_search_leaves_noise_out_unless_the_request_names_it() {
        let f = categorized();
        let find = |extra| found(&f, &Allow::All, &with("회의", extra));
        assert_eq!(find(json!({})), ["m1", "m2"], "everything but noise");
        assert_eq!(find(json!({"category": "none"})), ["m1"]);
        assert_eq!(find(json!({"category": "auto"})), ["m2"]);
        assert_eq!(find(json!({"category": ["auto/gerrit"]})), ["m2"]);
        assert_eq!(
            find(json!({"category": "auto/ticket"})),
            Vec::<String>::new()
        );
        assert_eq!(find(json!({"category": "noise"})), ["m3"]);
        assert_eq!(
            find(json!({"category": ["noise/spam", "none"]})),
            ["m1", "m3"]
        );
        assert_eq!(
            find(json!({"category": ["none", "auto", "noise"]})),
            ["m1", "m2", "m3"]
        );
        for bad in ["junk", "noise/", "Auto", "auto/Gerrit", "", "none/x"] {
            let refused = f
                .archive()
                .search(&Allow::All, &with("회의", json!({"category": bad})));
            assert!(
                matches!(refused, Err(QueryError::BadArgument(_))),
                "{bad:?}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_line_says_its_category_and_the_lines_around_a_hit_are_all_shown() {
        let f = categorized();
        let result = f
            .archive()
            .search(&Allow::All, &with("자료", json!({})))
            .unwrap();
        let shown: Vec<(&str, Option<&str>, bool)> = result.hits[0]
            .lines
            .iter()
            .map(|line| {
                (
                    line.source_item_id.as_str(),
                    line.category.as_deref(),
                    line.hit,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("m1", None, true),
                ("m2", Some("auto/gerrit"), false),
                ("m3", Some("noise/spam"), false)
            ],
            "noise is no hit, and is shown where it stands"
        );
        assert_eq!(
            serde_json::to_value(&result.hits[0].lines[0]).unwrap()["category"],
            json!(null),
            "absent for a message between people"
        );
    }

    #[test]
    fn r33_search_filters_by_recipient_and_folder() {
        let f = mails();
        let find = |addresses: bool, extra| {
            let archive = Archive {
                addresses,
                ..f.archive()
            };
            let result = archive.search(&Allow::All, &with("회의", extra)).unwrap();
            let mut names = f.names(result.hits.iter().map(|hit| hit.anchor_item_id));
            names.sort();
            names
        };
        assert_eq!(
            find(true, json!({"recipient": "kim"})),
            ["m1"],
            "not the sender"
        );
        assert_eq!(find(true, json!({"recipient": "PARK"})), ["m2"]);
        assert_eq!(find(true, json!({"recipient": "lee@corp"})), ["m1"]);
        assert_eq!(
            find(false, json!({"recipient": "lee@corp"})),
            Vec::<String>::new(),
            "an address that is not shown cannot be probed either"
        );
        assert_eq!(find(false, json!({"recipient": "kim"})), ["m1"]);
        assert_eq!(find(true, json!({"folder": "sent"})), ["m1"]);
        assert_eq!(
            find(true, json!({"folder": "inbox", "recipient": "park"})),
            ["m2"]
        );
        assert_eq!(
            find(true, json!({"folder": "inbox", "recipient": "kim"})),
            Vec::<String>::new()
        );
    }

    #[test]
    fn r6_context_stays_in_the_container_in_time_order_without_deleted_items() {
        let f = archive();
        let a = f.archive();
        let args = |before, after| ContextArgs {
            item_id: f.id("f3"),
            before: Some(before),
            after: Some(after),
            thread: false,
            offset: None,
        };
        let result = a.context(&Allow::All, &args(1, 1)).unwrap();
        assert_eq!(
            f.names(result.items.iter().map(|l| l.item_id)),
            ["f2", "f3", "f4"]
        );
        assert_eq!(
            (result.item_id, result.source.as_str(), result.kind.as_str()),
            (f.id("f3"), "chat-main", "chat")
        );
        assert_eq!(
            result.container,
            ContainerRef {
                id: f.container("family"),
                name: Some("가족방".to_string())
            }
        );
        let result = a.context(&Allow::All, &args(10, 10)).unwrap();
        assert_eq!(
            f.names(result.items.iter().map(|l| l.item_id)),
            ["f1", "f2", "f3", "f4", "f5"],
            "w1 and w2 interleave in time in another container; f6 is deleted"
        );
        let line = &result.items[2];
        assert_eq!(
            (
                line.ts.as_str(),
                line.sender.as_str(),
                line.text.as_str(),
                line.title.as_deref()
            ),
            (
                "2026-11-27T09:10:00+09:00",
                "홍길동",
                "회의 끝나고 점심",
                None
            )
        );
        let default = a
            .context(
                &Allow::All,
                &ContextArgs {
                    item_id: f.id("f1"),
                    before: None,
                    after: None,
                    thread: false,
                    offset: None,
                },
            )
            .unwrap();
        assert_eq!(default.items.len(), 5, "10 before and after by default");
    }

    #[test]
    fn items_with_the_same_time_come_in_seq_order_then_in_id_order() {
        let mut f = Fixture::new();
        let at = |id: &str, seq: Option<i64>| {
            let mut item = item(id, FAMILY, "27T09:00", "a", id);
            item.seq = seq;
            item
        };
        f.source(
            "chat",
            "chat",
            vec![
                at("c", Some(3)),
                at("b", Some(2)),
                at("a", Some(1)),
                at("y", None),
                at("x", None),
            ],
            &[],
        );
        let result = f
            .archive()
            .range(
                &Allow::All,
                &RangeArgs {
                    container_id: f.container("family"),
                    from: None,
                    to: None,
                    limit: None,
                    cursor: None,
                },
            )
            .unwrap();
        assert_eq!(
            f.names(result.items.iter().map(|l| l.item_id)),
            ["y", "x", "a", "b", "c"]
        );
        let middle = ContextArgs {
            item_id: f.id("a"),
            before: Some(1),
            after: Some(1),
            thread: false,
            offset: None,
        };
        assert_eq!(
            f.names(
                f.archive()
                    .context(&Allow::All, &middle)
                    .unwrap()
                    .items
                    .iter()
                    .map(|l| l.item_id)
            ),
            ["x", "a", "b"]
        );
    }

    #[test]
    fn r24_a_thread_has_the_ancestors_and_the_descendants_in_time_order() {
        let f = archive();
        let thread = |id: &str| {
            let args = ContextArgs {
                item_id: f.id(id),
                before: Some(0),
                after: Some(0),
                thread: true,
                offset: None,
            };
            let result = f.archive().context(&Allow::All, &args).unwrap();
            f.names(result.items.iter().map(|l| l.item_id))
        };
        assert_eq!(
            thread("m2"),
            ["m1", "m2", "m3"],
            "the sibling m4 is neither"
        );
        assert_eq!(thread("m1"), ["m1", "m2", "m3", "m4"]);
        assert_eq!(
            thread("f1"),
            ["f1"],
            "an item without replies is alone, not an error"
        );
    }

    #[test]
    fn a_thread_with_a_reply_loop_ends() {
        let mut f = Fixture::new();
        let mut a = item("a", FAMILY, "27T09:00", "x", "a");
        a.reply_to = Some("b".to_string());
        let mut b = item("b", FAMILY, "27T09:01", "x", "b");
        b.reply_to = Some("a".to_string());
        f.source("chat", "chat", vec![a, b], &[]);
        let args = ContextArgs {
            item_id: f.id("a"),
            before: None,
            after: None,
            thread: true,
            offset: None,
        };
        let result = f.archive().context(&Allow::All, &args).unwrap();
        assert_eq!(f.names(result.items.iter().map(|l| l.item_id)), ["a", "b"]);
    }

    #[test]
    fn a_search_hit_carries_the_items_around_it() {
        let f = archive();
        let args = with("회의", json!({"container_id": [f.container("family")]}));
        let result = f.archive().search(&Allow::All, &args).unwrap();
        assert_eq!(
            result.semantic,
            Semantic::Disabled,
            "R23: embedding is not built"
        );
        assert_eq!(
            f.names(result.hits.iter().map(|hit| hit.anchor_item_id)),
            ["f3"],
            "f3 is the best match, and f1 and f5 are lines of its hit"
        );
        let hit = &result.hits[0];
        assert_eq!(hit.matched, [Matched::Keyword]);
        assert_eq!(
            (hit.source.as_str(), hit.kind.as_str()),
            ("chat-main", "chat")
        );
        assert_eq!(
            hit.container,
            ContainerRef {
                id: f.container("family"),
                name: Some("가족방".to_string())
            }
        );
        assert_eq!(
            f.names(hit.lines.iter().map(|l| l.item_id)),
            ["f1", "f2", "f3", "f4", "f5"]
        );
        assert_eq!(
            hit.lines.iter().map(|l| l.hit).collect::<Vec<_>>(),
            [true, false, true, false, true],
            "every line that matched is marked"
        );
        assert_eq!(
            (hit.ts_start.as_str(), hit.ts_end.as_str()),
            ("2026-11-27T09:00:00+09:00", "2026-11-27T09:20:00+09:00")
        );
    }

    #[test]
    fn r7_search_filters() {
        let f = archive();
        let all = |extra| found(&f, &Allow::All, &with("회의", extra));
        assert_eq!(
            all(json!({})),
            ["f1", "f3", "f5", "m1", "m3", "s1", "v1", "w1"],
            "f6 is deleted"
        );
        assert_eq!(
            all(json!({"source": ["mail", "secret"]})),
            ["m1", "m3", "s1"]
        );
        assert_eq!(all(json!({"kind": "email"})), ["m1", "m3"]);
        assert_eq!(
            all(json!({"kind": ["email", "chat"], "source": "mail"})),
            ["m1", "m3"]
        );
        assert_eq!(
            all(json!({"container_id": [f.container("family"), f.container("work")]})),
            ["f1", "f3", "f5", "w1"]
        );
        assert_eq!(all(json!({"sender": "홍"})), ["f1", "f3"]);
        assert_eq!(
            all(json!({"sender": "KIM"})),
            ["m1", "m3"],
            "the sender matches regardless of case"
        );
        assert_eq!(all(json!({"from": "2026-11-28"})), ["m1", "m3"]);
        assert_eq!(
            all(json!({"to": "2026-11-27"})),
            ["f1", "f3", "f5", "s1", "v1", "w1"],
            "a date includes that whole day"
        );
        assert_eq!(
            all(json!({"from": "2026-11-27T09:10:00", "to": "2026-11-27T09:20:00+09:00"})),
            ["f3"],
            "from is inclusive, to exclusive; no offset means the local time zone"
        );
        assert_eq!(
            all(json!({"from": "2026-11-27T00:10:00Z", "to": "2026-11-27T00:15:00Z"})),
            ["f3"]
        );
        assert_eq!(
            all(json!({"source": "mail", "kind": "chat"})),
            Vec::<String>::new(),
            "a source and a kind that share no source"
        );
        let any =
            |query: &str, mode: &str| found(&f, &Allow::All, &with(query, json!({"mode": mode})));
        assert_eq!(any("저녁 보고서", "any"), ["f4", "w2"]);
        assert_eq!(any("저녁 보고서", "all"), Vec::<String>::new());
        assert_eq!(any("회의 점심", "all"), ["f3"]);
    }

    #[test]
    fn a_keyword_hit_that_an_earlier_hit_shows_is_folded_into_it_and_leaves_its_place() {
        // Twelve matches in a row in one chat, then one in each of five other chats.
        let rooms: Vec<String> = (0..5).map(|i| format!("o{i}")).collect();
        let mut items: Vec<NewItem> = (0..12)
            .map(|i| {
                item(
                    &format!("r{i:02}"),
                    FAMILY,
                    &format!("27T09:{i:02}"),
                    "x",
                    "회의",
                )
            })
            .collect();
        items.extend(
            rooms
                .iter()
                .map(|room| item(room, (room, "다른방"), "27T10:00", "x", "회의")),
        );
        let mut f = Fixture::new();
        f.source("chat", "chat", items, &[]);
        let result = f
            .archive()
            .search(&Allow::All, &search_args("회의"))
            .unwrap();

        let mut shown = HashSet::new();
        for hit in &result.hits {
            assert!(
                !shown.contains(&hit.anchor_item_id),
                "{} is a line of an earlier hit",
                f.names([hit.anchor_item_id])[0]
            );
            shown.extend(hit.lines.iter().map(|line| line.item_id));
        }
        assert_eq!(
            found(&f, &Allow::All, &search_args("회의")).len(),
            17,
            "every match is a line with hit set"
        );
        assert_eq!(
            result.hits.len(),
            4 + 5,
            "the twelve take four windows of five, and the other chats are reached"
        );
    }

    #[test]
    fn a_search_of_limit_1_shows_the_matches_next_to_its_anchor() {
        let mut f = Fixture::new();
        f.source(
            "chat",
            "chat",
            vec![
                item("a", FAMILY, "27T09:00", "x", "회의"),
                item("b", FAMILY, "27T09:01", "x", "회의"),
                item("c", FAMILY, "27T09:02", "x", "회의"),
                item("d", WORK, "27T09:03", "x", "회의"),
            ],
            &[],
        );
        let a = f.archive();
        let one = a
            .search(&Allow::All, &with("회의", json!({"limit": 1})))
            .unwrap();
        assert_eq!((one.hits.len(), one.truncated), (1, false));
        let matched = one.hits[0]
            .lines
            .iter()
            .filter(|line| line.hit)
            .map(|line| line.item_id);
        assert_eq!(f.names(matched), ["a", "b", "c"]);

        let all = a.search(&Allow::All, &search_args("회의")).unwrap();
        assert_eq!(
            f.names(all.hits.iter().map(|hit| hit.anchor_item_id)),
            ["a", "d"],
            "b and c fold into the hit of a"
        );
        for hit in &all.hits {
            let args = json!({"item_id": hit.anchor_item_id});
            let (context, _) = a.call(&Allow::All, Tool::Context, args).unwrap();
            assert_eq!(context["item_id"], json!(hit.anchor_item_id));
        }
    }

    #[test]
    fn the_evaluation_counts_a_relevant_item_that_a_hit_marks_as_matched() {
        // `a` and `b` match next to each other and share one hit; `c` is only a line of it.
        let mut f = Fixture::new();
        f.source(
            "chat",
            "chat",
            vec![
                item("a", FAMILY, "27T09:00", "x", "회의 시간"),
                item("b", FAMILY, "27T09:01", "x", "회의 장소"),
                item("c", FAMILY, "27T09:02", "x", "점심"),
            ],
            &[],
        );
        let query: EvalQuery = serde_json::from_value(json!({
            "id": "q",
            "search": {"query": "회의"},
            "relevant": [
                {"source": "chat", "id": "a"},
                {"source": "chat", "id": "b"},
                {"source": "chat", "id": "c"}
            ]
        }))
        .unwrap();
        let a = f.archive();
        assert_eq!(a.search(&Allow::All, &query.search).unwrap().hits.len(), 1);
        let scores = a.evaluate(&Allow::All, &query).unwrap().unwrap();
        let keyword = serde_json::to_value(&scores[0]).unwrap();
        assert_eq!(keyword["ranking"], "keyword");
        assert_eq!(
            (
                keyword["recall_lines"].clone(),
                keyword["recall_matched"].clone()
            ),
            (json!(1.0), json!(2.0 / 3.0)),
            "a and b matched; c is only shown"
        );
    }

    #[test]
    fn any_mode_checks_each_term_against_the_text() {
        // `나가주` is weaker as a phrase than as a term: `나가 가주` holds the same bigrams.
        let mut f = Fixture::new();
        f.source(
            "chat",
            "chat",
            vec![
                item("a", FAMILY, "27T09:00", "x", "나가 가주"),
                item("b", FAMILY, "27T09:01", "x", "나가주세요"),
                item("c", FAMILY, "27T09:02", "x", "저녁"),
            ],
            &[],
        );
        let any = |query: &str| found(&f, &Allow::All, &with(query, json!({"mode": "any"})));
        assert_eq!(any("나가주 저녁"), ["b", "c"]);
        assert_eq!(any("나가주 없음"), ["b"]);
        assert_eq!(any("저녁 나가"), ["a", "b", "c"]);
    }

    #[test]
    fn range_reads_a_container_in_pages_without_gaps() {
        let f = archive();
        let family = f.container("family");
        let mut cursor = None;
        let mut pages = vec![];
        loop {
            let args = RangeArgs {
                container_id: family,
                from: None,
                to: None,
                limit: Some(2),
                cursor: cursor.clone(),
            };
            let result = f.archive().range(&Allow::All, &args).unwrap();
            assert_eq!(
                (result.source.as_str(), result.container.name.as_deref()),
                ("chat-main", Some("가족방"))
            );
            pages.push(f.names(result.items.iter().map(|l| l.item_id)));
            cursor = result.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(pages, [vec!["f1", "f2"], vec!["f3", "f4"], vec!["f5"]]);
        let args = RangeArgs {
            container_id: family,
            from: Some("2026-11-27T09:05:00+09:00".to_string()),
            to: Some("2026-11-27T09:15:00+09:00".to_string()),
            limit: None,
            cursor: None,
        };
        let result = f.archive().range(&Allow::All, &args).unwrap();
        assert_eq!(
            f.names(result.items.iter().map(|l| l.item_id)),
            ["f2", "f3"]
        );
        assert_eq!(result.next_cursor, None);
    }

    #[test]
    fn containers_come_by_recent_activity_in_pages_without_gaps() {
        let f = archive();
        let page = |cursor: Option<String>| {
            let args = ContainersArgs {
                source: None,
                kind: None,
                query: None,
                limit: Some(2),
                cursor,
            };
            f.archive().containers(&Allow::All, &args).unwrap()
        };
        let mut cursor = None;
        let mut names = vec![];
        loop {
            let result = page(cursor);
            names.extend(result.containers.iter().map(|c| c.name.clone().unwrap()));
            cursor = result.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(
            names,
            ["Re: 회의", "가족방", "업무방", "인사방", "협력사방"]
        );

        let args = ContainersArgs {
            source: None,
            kind: Some(OneOrMany::One("chat".into())),
            query: Some("가족".into()),
            limit: None,
            cursor: None,
        };
        let result = f.archive().containers(&Allow::All, &args).unwrap();
        assert_eq!(
            result.containers,
            [ContainerSummary {
                id: f.container("family"),
                name: Some("가족방".to_string()),
                source: "chat-main".to_string(),
                kind: "chat".to_string(),
                items: 5,
                ts_start: "2026-11-27T09:00:00+09:00".to_string(),
                ts_end: "2026-11-27T09:20:00+09:00".to_string(),
            }],
            "the deleted f6 is not counted"
        );
        let args = ContainersArgs {
            source: Some(OneOrMany::One("mail".into())),
            kind: None,
            query: Some("re:".into()),
            limit: None,
            cursor: None,
        };
        assert_eq!(
            f.archive()
                .containers(&Allow::All, &args)
                .unwrap()
                .containers
                .len(),
            1,
            "the name matches regardless of case"
        );
    }

    #[test]
    fn containers_are_ordered_and_paged_by_what_the_scope_sees() {
        let mut f = archive();
        f.source(
            "late",
            "chat",
            vec![
                item("l1", ("late", "늦은방"), "27T08:30", "x", "보이는 것"),
                item("l2", ("late", "늦은방"), "28T23:00", "x", "숨은 것"),
            ],
            &[("l2", "corp")],
        );
        let hidden = [
            ms("2026-11-28T23:00:00+09:00"),
            ms("2026-11-27T09:25:00+09:00"),
            ms("2026-11-27T09:12:00+09:00"),
        ];
        let mut cursor = None;
        let mut names = vec![];
        loop {
            let args = ContainersArgs {
                source: None,
                kind: None,
                query: None,
                limit: Some(1),
                cursor,
            };
            let result = f.archive().containers(&none(), &args).unwrap();
            names.extend(result.containers.iter().map(|c| c.name.clone().unwrap()));
            cursor = result.next_cursor;
            let Some(cursor) = &cursor else { break };
            for ts in hidden {
                assert!(
                    !cursor.contains(&ts.to_string()),
                    "{cursor} holds the time of a hidden or deleted item"
                );
            }
        }
        assert_eq!(
            names,
            ["Re: 회의", "가족방", "업무방", "늦은방"],
            "by the latest visible item"
        );
    }

    #[test]
    fn sources_have_counts_and_time_spans() {
        let f = archive();
        let result = f.archive().sources(&Allow::All).unwrap();
        let mail = result.sources.iter().find(|s| s.name == "mail").unwrap();
        assert_eq!(
            mail,
            &SourceSummary {
                name: "mail".to_string(),
                kind: "email".to_string(),
                items: 4,
                containers: 1,
                ts_start: Some("2026-11-28T08:00:00+09:00".to_string()),
                ts_end: Some("2026-11-28T11:00:00+09:00".to_string()),
                self_names: vec![],
            }
        );
        let chat = result
            .sources
            .iter()
            .find(|s| s.name == "chat-main")
            .unwrap();
        assert_eq!(
            (chat.items, chat.containers),
            (7, 2),
            "the deleted f6 is not counted"
        );
        assert_eq!(result.sources.len(), 4);
    }

    #[test]
    fn r49_sources_tells_the_self_names_of_a_source_to_a_scope_that_sees_it() {
        let mut f = archive();
        for (source, names) in [
            ("chat-main", &["홍길동"][..]),
            ("secret", &["인사팀", "인사"]),
        ] {
            let configured = f.configured.iter_mut().find(|c| c.name == source).unwrap();
            configured.self_names = names.iter().map(|name| name.to_string()).collect();
        }
        let sources = |allow: &Allow| f.archive().call(allow, Tool::Sources, json!({})).unwrap().0;
        let seen = sources(&none());
        assert_eq!(
            seen,
            json!({"sources": [
                {
                    "name": "chat-main", "kind": "chat", "items": 6, "containers": 2,
                    "ts_start": "2026-11-27T09:00:00+09:00", "ts_end": "2026-11-27T09:20:00+09:00",
                    "self_names": ["홍길동"]
                },
                {
                    "name": "mail", "kind": "email", "items": 4, "containers": 1,
                    "ts_start": "2026-11-28T08:00:00+09:00", "ts_end": "2026-11-28T11:00:00+09:00"
                }
            ]}),
            "the source restricted hr is not listed, and with it not its names"
        );
        assert_eq!(
            sources(&restrictions(&["hr"]))["sources"][2],
            json!({
                "name": "secret", "kind": "chat", "items": 1, "containers": 1,
                "ts_start": "2026-11-27T08:00:00+09:00", "ts_end": "2026-11-27T08:00:00+09:00",
                "self_names": ["인사팀", "인사"]
            }),
            "as the configuration writes them"
        );
        let mine = json!({"sender": seen["sources"][0]["self_names"][0]});
        assert_eq!(listed(&[search_answer(&f, mine).0]), ["f3", "f1"]);
    }

    /// chat-main, configured with the user's names 철수, 비밀이, 지운이 and 없는이: 김철수 writes in
    /// items every scope sees, 비밀이, with `hidden`, only in an item restricted corp, 지운이 only in a
    /// deleted item, and 없는이 in no item. mail is configured with a name no item has.
    fn own_names(hidden: bool) -> Fixture {
        let mut f = Fixture::new();
        let mut items = vec![
            item("p1", FAMILY, "27T09:00", "김철수", "회의 자료"),
            item("p2", WORK, "27T09:10", "박부장", "보고서 마감"),
            item("d1", FAMILY, "27T09:20", "지운이", "지울 말"),
        ];
        if hidden {
            items.push(item("h1", WORK, "27T09:05", "비밀이", "기밀 보고"));
        }
        let chat = f.source("chat-main", "chat", items, &[("h1", "corp")]);
        let tx = f.store.begin().unwrap();
        assert!(tx.delete_item(chat, "d1", 0).unwrap());
        tx.commit().unwrap();
        f.source(
            "mail",
            "email",
            vec![item("m1", THREAD, "28T08:00", "Kim", "안건 정리")],
            &[],
        );
        for (source, names) in [
            ("chat-main", &["철수", "비밀이", "지운이", "없는이"][..]),
            ("mail", &["Lee"]),
        ] {
            let configured = f.configured.iter_mut().find(|c| c.name == source).unwrap();
            configured.self_names = names.iter().map(|name| name.to_string()).collect();
        }
        f
    }

    #[test]
    fn r49_r26_sources_tells_only_the_self_names_that_a_visible_item_has_as_sender() {
        let (seen, unseen) = (own_names(false), own_names(true));
        let sources = |f: &Fixture, allow: &Allow| {
            f.archive().call(allow, Tool::Sources, json!({})).unwrap().0
        };
        let self_names = |answer: &serde_json::Value| {
            answer["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|source| source["self_names"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            self_names(&sources(&unseen, &none())),
            [json!(["철수"]), json!(null)],
            "비밀이 only in a hidden item, 지운이 only in a deleted one, 없는이 and Lee in none"
        );
        assert_eq!(
            self_names(&sources(&unseen, &Allow::All)),
            [json!(["철수", "비밀이"]), json!(null)],
            "a scope that sees the restricted item"
        );
        assert_eq!(
            sources(&unseen, &none()),
            sources(&seen, &none()),
            "what only hidden items hold reads as what no item holds"
        );
        for allow in [none(), Allow::All] {
            let answer = sources(&unseen, &allow);
            for name in self_names(&answer)
                .iter()
                .flat_map(|names| names.as_array().into_iter().flatten().cloned())
            {
                let (listing, count) = unseen
                    .archive()
                    .call(&allow, Tool::Search, json!({"sender": name}))
                    .unwrap();
                assert!(count > 0, "{name} as sender in {allow:?}: {listing}");
            }
        }
    }

    #[test]
    fn r26_a_scope_sees_no_item_with_a_restriction_it_does_not_allow() {
        let f = archive();
        let a = f.archive();
        let restricted = none();
        assert_eq!(
            found(&f, &restricted, &search_args("회의")),
            ["f1", "f3", "f5", "m1", "m3", "w1"],
            "s1: its source is restricted in the configuration; v1: its source is restricted by the plugin"
        );
        assert_eq!(
            found(&f, &restricted, &search_args("보고서")),
            Vec::<String>::new(),
            "w2 is restricted corp"
        );
        assert_eq!(
            found(&f, &restrictions(&["corp"]), &search_args("보고서")),
            ["w2"]
        );
        assert_eq!(
            found(&f, &restrictions(&["corp", "hr"]), &search_args("회의")).len(),
            8
        );
        assert_eq!(found(&f, &Allow::All, &search_args("회의")).len(), 8);

        let lines = a
            .search(
                &restricted,
                &with("회의", json!({"container_id": f.container("work")})),
            )
            .unwrap()
            .hits[0]
            .lines
            .iter()
            .map(|l| l.item_id)
            .collect::<Vec<_>>();
        assert_eq!(
            f.names(lines),
            ["w1"],
            "a hidden item is not a context line either"
        );

        let context = |id: i64| {
            a.context(
                &restricted,
                &ContextArgs {
                    item_id: id,
                    before: Some(5),
                    after: Some(5),
                    thread: false,
                    offset: None,
                },
            )
        };
        assert_eq!(
            f.names(context(f.id("w1")).unwrap().items.iter().map(|l| l.item_id)),
            ["w1"]
        );
        let hidden = context(f.id("w2")).unwrap_err().to_string();
        let missing = context(999_999).unwrap_err().to_string();
        assert_eq!(
            hidden.replace(&f.id("w2").to_string(), "N"),
            missing.replace("999999", "N"),
            "a hidden id looks missing"
        );

        let range = |container: &str| {
            a.range(
                &restricted,
                &RangeArgs {
                    container_id: f.container(container),
                    from: None,
                    to: None,
                    limit: None,
                    cursor: None,
                },
            )
        };
        assert_eq!(
            f.names(range("work").unwrap().items.iter().map(|l| l.item_id)),
            ["w1"]
        );
        assert!(matches!(range("hr"), Err(QueryError::NotFound(_))));
        assert!(matches!(range("v"), Err(QueryError::NotFound(_))));

        let containers = a
            .containers(
                &restricted,
                &ContainersArgs {
                    source: None,
                    kind: None,
                    query: None,
                    limit: None,
                    cursor: None,
                },
            )
            .unwrap();
        let listed: Vec<(String, i64)> = containers
            .containers
            .iter()
            .map(|c| (c.name.clone().unwrap(), c.items))
            .collect();
        assert_eq!(
            listed,
            [
                ("Re: 회의".to_string(), 4),
                ("가족방".to_string(), 5),
                ("업무방".to_string(), 1)
            ]
        );

        let sources = a.sources(&restricted).unwrap();
        let listed: Vec<(&str, i64)> = sources
            .sources
            .iter()
            .map(|s| (s.name.as_str(), s.items))
            .collect();
        assert_eq!(listed, [("chat-main", 6), ("mail", 4)]);
    }

    #[test]
    fn a_restriction_that_a_scope_does_not_name_is_blocked_even_when_it_is_new() {
        let mut f = archive();
        f.source(
            "later",
            "chat",
            vec![item("n1", ("n", "새방"), "27T09:00", "x", "회의 새 라벨")],
            &[("n1", "new")],
        );
        assert!(
            !found(&f, &restrictions(&["corp"]), &search_args("회의")).contains(&"n1".to_string())
        );
        assert!(found(&f, &Allow::All, &search_args("회의")).contains(&"n1".to_string()));
    }

    #[test]
    fn a_restriction_bit_the_scope_has_not_seen_named_is_blocked() {
        // A restriction that an ingest commits while a request runs has a bit the request did not read.
        let mut f = Fixture::new();
        let mut unnamed = item("u", FAMILY, "27T09:00", "x", "회의 새 라벨");
        unnamed.restriction_mask = 1 << 40;
        f.source(
            "chat",
            "chat",
            vec![unnamed, item("p", FAMILY, "27T09:01", "x", "회의")],
            &[],
        );
        assert_eq!(
            found(&f, &restrictions(&["corp"]), &search_args("회의")),
            ["p"]
        );
        assert_eq!(found(&f, &none(), &search_args("회의")), ["p"]);
        assert_eq!(found(&f, &Allow::All, &search_args("회의")), ["p", "u"]);
    }

    /// What each of the five tools answers `allow` where the source `secret` would show, as the JSON
    /// of the answer or the text of the tool error.
    fn secret_answers(f: &Fixture, allow: &Allow) -> Vec<String> {
        let a = f.archive();
        [
            (Tool::Search, json!({"query": "평가"})),
            (Tool::Context, json!({"item_id": f.id("s1")})),
            (Tool::Range, json!({"container_id": f.container("hr")})),
            (Tool::Sources, json!(null)),
            (Tool::Containers, json!({})),
        ]
        .into_iter()
        .map(|(tool, args)| match a.call(allow, tool, args) {
            Ok((answer, _)) => answer.to_string(),
            Err(error) => error.to_string(),
        })
        .collect()
    }

    fn shows_secret(answer: &str) -> bool {
        answer.contains("인사") || answer.contains("secret")
    }

    #[test]
    fn r26_a_source_gone_from_the_configuration_is_seen_only_without_a_scope() {
        // `secret` was restricted hr by its block of the configuration, which is gone.
        let mut f = archive();
        f.configured.retain(|source| source.name != "secret");
        for allow in [none(), restrictions(&["hr"]), restrictions(&["corp", "hr"])] {
            let answers = secret_answers(&f, &allow);
            for answer in &answers {
                assert!(!shows_secret(answer), "{allow:?}: {answer}");
            }
            assert_eq!(
                answers[1..3],
                [
                    format!("there is no item with id {}", f.id("s1")),
                    format!("there is no container with id {}", f.container("hr"))
                ],
                "{allow:?}: its ids look missing"
            );
        }
        for answer in secret_answers(&f, &Allow::All) {
            assert!(shows_secret(&answer), "the CLI and `*` see it: {answer}");
        }
    }

    #[test]
    fn r26_a_disabled_source_keeps_its_configuration_restrictions() {
        let mut f = archive();
        let secret = f
            .configured
            .iter_mut()
            .find(|source| source.name == "secret")
            .unwrap();
        secret.enabled = false;
        for answer in secret_answers(&f, &none()) {
            assert!(!shows_secret(&answer), "{answer}");
        }
        for answer in secret_answers(&f, &restrictions(&["hr"])) {
            assert!(shows_secret(&answer), "{answer}");
        }
    }

    #[test]
    fn r26_a_source_gone_from_the_configuration_is_hidden_where_its_plugin_restriction_is_allowed()
    {
        // `vendor` has the plugin restriction corp and no configuration restriction.
        let mut f = archive();
        let vendor = |f: &Fixture, allow: &Allow| found(f, allow, &search_args("일정"));
        assert_eq!(vendor(&f, &restrictions(&["corp"])), ["v1"]);
        f.configured.retain(|source| source.name != "vendor");
        assert!(vendor(&f, &restrictions(&["corp"])).is_empty());
        assert_eq!(vendor(&f, &Allow::All), ["v1"]);
    }

    #[test]
    fn missing_ids_are_errors_not_empty_answers() {
        let f = archive();
        let a = f.archive();
        let context = a.context(
            &Allow::All,
            &ContextArgs {
                item_id: 999_999,
                before: None,
                after: None,
                thread: false,
                offset: None,
            },
        );
        assert!(matches!(context, Err(QueryError::NotFound(m)) if m.contains("999999")));
        let deleted = a.context(
            &Allow::All,
            &ContextArgs {
                item_id: f.id("f6"),
                before: None,
                after: None,
                thread: true,
                offset: None,
            },
        );
        assert!(matches!(deleted, Err(QueryError::NotFound(_))));
        let range = a.range(
            &Allow::All,
            &RangeArgs {
                container_id: 999_999,
                from: None,
                to: None,
                limit: None,
                cursor: None,
            },
        );
        assert!(matches!(range, Err(QueryError::NotFound(m)) if m.contains("999999")));
    }

    /// The text of the `NotFound` tool error that `tool` answers `args` with.
    fn not_found(f: &Fixture, allow: &Allow, tool: Tool, args: serde_json::Value) -> String {
        match f.archive().call(allow, tool, args) {
            Err(QueryError::NotFound(message)) => message,
            other => panic!("expected a NotFound tool error, got {other:?}"),
        }
    }

    /// `filter` as the arguments of `tool`: with a query for `search`.
    fn filtered(tool: Tool, filter: serde_json::Value) -> serde_json::Value {
        let mut args = filter;
        if tool == Tool::Search {
            args["query"] = json!("회의");
        }
        args
    }

    #[test]
    fn a_filter_value_that_names_nothing_is_a_tool_error_that_says_what_exists() {
        let f = archive();
        let scope = none();
        let no_work = r#"there is no source named "work"; the sources are chat-main, mail"#;
        let no_mail = r#"there is no source of kind "mail"; the kinds are chat, email"#;
        for tool in [Tool::Search, Tool::Containers] {
            let error = |filter| not_found(&f, &scope, tool, filtered(tool, filter));
            assert_eq!(error(json!({"source": "work"})), no_work, "{tool:?}");
            assert_eq!(
                error(json!({"source": ["chat-main", "work"]})),
                no_work,
                "{tool:?}: one element names nothing"
            );
            assert_eq!(error(json!({"kind": "mail"})), no_mail, "{tool:?}");
            assert_eq!(
                error(json!({"kind": ["email", "mail"]})),
                no_mail,
                "{tool:?}: one element names nothing"
            );
            let (answer, count) = f
                .archive()
                .call(
                    &scope,
                    tool,
                    filtered(tool, json!({"source": "mail", "kind": "chat"})),
                )
                .unwrap();
            assert_eq!(
                count, 0,
                "{tool:?}: a source and a kind that share no source: {answer}"
            );
        }
        let search = |container_id| {
            not_found(
                &f,
                &scope,
                Tool::Search,
                json!({"query": "회의", "container_id": container_id}),
            )
        };
        assert_eq!(search(json!(99999)), "there is no container with id 99999");
        assert_eq!(
            search(json!([f.container("family"), 99999])),
            "there is no container with id 99999"
        );

        let mut only = Fixture::new();
        only.source(
            "only",
            "chat",
            vec![item("o1", FAMILY, "27T09:00", "x", "회의")],
            &[],
        );
        only.configure("only", &["hr"]);
        for tool in [Tool::Search, Tool::Containers] {
            let error = |filter| not_found(&only, &scope, tool, filtered(tool, filter));
            assert_eq!(
                error(json!({"source": "only"})),
                r#"there is no source named "only"; this scope has no source"#,
                "{tool:?}"
            );
            assert_eq!(
                error(json!({"kind": "chat"})),
                r#"there is no source of kind "chat"; this scope has no source"#,
                "{tool:?}"
            );
        }
    }

    #[test]
    fn r26_a_hidden_source_kind_or_container_gets_the_error_of_a_missing_one() {
        // `secret` is hidden by its configuration restriction hr, `gone` by the loss of its entry, and
        // `sms`, the only source of its kind, by the configuration restriction hr.
        let mut f = archive();
        f.source(
            "gone",
            "chat",
            vec![item("g1", ("g", "떠난방"), "27T08:10", "x", "회의")],
            &[],
        );
        f.configured.retain(|source| source.name != "gone");
        f.source(
            "sms",
            "sms",
            vec![item("t1", ("t", "문자방"), "27T08:20", "x", "회의")],
            &[],
        );
        f.configure("sms", &["hr"]);
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        let mut corp_only = item("x1", ("x", "숨은방"), "27T08:30", "x", "회의");
        corp_only.restriction_mask = tx.restriction_mask(&["corp".to_string()]).unwrap();
        tx.upsert_item(chat, &corp_only, 0, false).unwrap();
        tx.commit().unwrap();

        for (allow, hidden) in [
            (none(), &["secret", "vendor", "gone", "sms"][..]),
            (restrictions(&["corp"]), &["secret", "gone", "sms"][..]),
        ] {
            for tool in [Tool::Search, Tool::Containers] {
                let error = |key: &str, value: &str| {
                    not_found(&f, &allow, tool, filtered(tool, json!({ key: value })))
                        .replace(&format!("{value:?}"), "\"N\"")
                };
                let missing = error("source", "nope");
                for name in hidden {
                    assert_eq!(error("source", name), missing, "{allow:?} {tool:?}: {name}");
                }
                let missing_kind = error("kind", "fax");
                assert_eq!(error("kind", "sms"), missing_kind, "{allow:?} {tool:?}");
                for name in hidden {
                    assert!(
                        !missing.contains(name) && !missing_kind.contains(name),
                        "{allow:?} {tool:?}: {missing} / {missing_kind} lists {name}"
                    );
                }
            }
        }

        let in_search = |id: i64| {
            not_found(
                &f,
                &none(),
                Tool::Search,
                json!({"query": "회의", "container_id": id}),
            )
            .replace(&id.to_string(), "N")
        };
        let missing = in_search(999_999);
        for container in ["hr", "v", "g", "x"] {
            assert_eq!(
                in_search(f.container(container)),
                missing,
                "the container {container}"
            );
        }
    }

    #[test]
    fn r48_a_request_with_neither_a_query_nor_a_filter_is_a_tool_error() {
        let f = archive();
        for args in [
            json!({}),
            json!({"query": ""}),
            json!({"query": " \t\n　"}),
            json!({"limit": 3, "mode": "any", "semantic": false}),
            json!({"order": "oldest"}),
        ] {
            match f.archive().call(&Allow::All, Tool::Search, args.clone()) {
                Err(QueryError::BadArgument(message)) => assert_eq!(
                    message,
                    "the request has neither a query nor a filter: give at least one search term, or a filter such as sender, container_id, category, from or to to list the items it selects",
                    "{args}"
                ),
                other => panic!("{args}: expected a bad argument, got {other:?}"),
            }
        }
        assert_eq!(
            answer(&f, Tool::Search, json!({"order": "relevance", "sender": "홍길동"})),
            Err("order relevance ranks the words of a query: give a query, or set order to oldest or newest to list the items the filters select".to_string())
        );
        let first = answer(
            &f,
            Tool::Search,
            json!({"query": "회의", "order": "oldest", "limit": 1}),
        )
        .unwrap();
        for args in [
            json!({"cursor": first["next_cursor"]}),
            json!({"cursor": first["next_cursor"], "order": "oldest", "limit": 5}),
        ] {
            assert_eq!(
                answer(&f, Tool::Search, args.clone()),
                Err("the request has neither a query nor a filter: pass a cursor with the arguments of the request that returned it".to_string()),
                "{args}"
            );
        }
        for query in ["?!", "…", "🙂"] {
            let answer = f
                .archive()
                .call(&Allow::All, Tool::Search, json!({ "query": query }));
            assert!(answer.is_ok(), "{query:?}: {answer:?}");
        }
    }

    #[test]
    fn a_from_not_earlier_than_to_is_a_tool_error_that_names_both() {
        let f = archive();
        let search = |from: &str, to: &str| {
            f.archive().call(
                &Allow::All,
                Tool::Search,
                json!({"query": "회의", "from": from, "to": to}),
            )
        };
        for (from, to) in [
            ("2026-11-28", "2026-11-27"),
            ("2026-11-27T09:20:00+09:00", "2026-11-27T09:10:00+09:00"),
            ("2026-11-27T09:10:00+09:00", "2026-11-27T09:10:00+09:00"),
            ("2026-11-28", "2026-11-27T15:00:00Z"),
        ] {
            match search(from, to) {
                Err(QueryError::BadArgument(message)) => assert_eq!(
                    message,
                    format!(
                        "from {from:?} is not earlier than to {to:?}, so the time span is empty"
                    )
                ),
                other => panic!("{from} to {to}: expected a bad argument, got {other:?}"),
            }
        }
        assert_eq!(
            found(
                &f,
                &Allow::All,
                &with("회의", json!({"from": "2026-11-27", "to": "2026-11-27"}))
            ),
            ["f1", "f3", "f5", "s1", "v1", "w1"],
            "one day: from its start to its end"
        );
    }

    /// One chat source with a team room and a family room, a noise item and a deleted item: the
    /// words, senders and rooms of the empty answers measured on the evaluation corpus.
    fn office() -> Fixture {
        let mut f = Fixture::new();
        let team = ("team", "팀방");
        let mut spam = item("e7", team, "27T10:30", "Lotto", "경품 당첨 안내");
        spam.category = Some("noise/spam".into());
        f.source(
            "chat-main",
            "chat",
            vec![
                item("e1", team, "27T09:00", "정하은", "다음 주 연차 쓰겠습니다"),
                item("e2", team, "27T09:10", "박부장", "회식 장소 정했습니다"),
                item("e3", team, "27T09:20", "김철수", "예약 인원 알려주세요"),
                item("e4", team, "27T09:30", "이영희", "메뉴는 고기로"),
                item("e5", team, "27T09:40", "홍길동", "주간 회의 자료"),
                item("e6", FAMILY, "27T19:00", "엄마", "저녁 먹자"),
                item("e8", team, "27T19:10", "정하은", "저녁 회식 어때요"),
                spam,
                item("e9", ("old", "지난방"), "27T08:00", "퇴사자", "환불 요청"),
            ],
            &[],
        );
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        assert!(tx.delete_item(chat, "e9", 0).unwrap());
        tx.commit().unwrap();
        f
    }

    /// The answer of `search` to `args` in a scope without clearances, as its JSON, and the count the
    /// audit log records.
    fn search_answer(f: &Fixture, args: serde_json::Value) -> (serde_json::Value, usize) {
        f.archive().call(&none(), Tool::Search, args).unwrap()
    }

    #[test]
    fn r45_an_empty_answer_says_what_would_match_and_which_words_no_text_holds() {
        let f = office();
        for (args, expected) in [
            (
                json!({"query": "회식 장소 예약 인원 메뉴"}),
                json!({"would_match": [{"mode": "any"}]}),
            ),
            (
                json!({"query": "연차", "sender": "박부장"}),
                json!({"would_match": [{"without": ["sender"]}]}),
            ),
            (
                json!({"query": "정하은 연차"}),
                json!({
                    "words_in_no_text": ["정하은"],
                    "words_in_sender_names": [{"word": "정하은", "names": ["정하은"]}],
                    "would_match": [{"mode": "any"}]
                }),
            ),
            (
                json!({"query": "정하은"}),
                json!({
                    "words_in_no_text": ["정하은"],
                    "words_in_sender_names": [{"word": "정하은", "names": ["정하은"]}]
                }),
            ),
            (
                json!({"query": "가족방 저녁"}),
                json!({
                    "words_in_no_text": ["가족방"],
                    "words_in_container_names": ["가족방"],
                    "would_match": [{"mode": "any"}]
                }),
            ),
            (
                json!({"query": "\"주간 회의\" OR 회식"}),
                json!({"words_in_no_text": ["OR"], "would_match": [{"mode": "any"}]}),
            ),
            (
                json!({"query": "당첨"}),
                json!({"would_match": [{"category": "noise"}]}),
            ),
            (
                json!({"query": "휴가 출장"}),
                json!({"words_in_no_text": ["휴가", "출장"]}),
            ),
        ] {
            let mut expected = expected;
            expected["semantic"] = json!("disabled");
            expected["hits"] = json!([]);
            expected["matches"] = json!({"total": 0});
            let (answer, count) = search_answer(&f, args.clone());
            assert_eq!(answer, expected, "{args}");
            assert_eq!(count, 0, "{args}: the audit log counts hits");
        }
    }

    #[test]
    fn r45_each_change_that_alone_matches_is_listed_in_the_order_of_the_arguments() {
        let f = office();
        let team = f.container("team");
        let family = f.container("family");
        let would_match = |args| search_answer(&f, args).0["would_match"].clone();
        assert_eq!(
            would_match(json!({"query": "저녁", "sender": "엄마", "container_id": team})),
            json!([{"without": ["container_id"]}, {"without": ["sender"]}])
        );
        assert_eq!(
            would_match(json!({"query": "저녁 회식", "container_id": family})),
            json!([{"mode": "any"}, {"without": ["container_id"]}])
        );
        assert_eq!(
            would_match(json!({"query": "당첨", "category": "auto"})),
            json!([{"category": "noise"}]),
            "noise replaces the category the request named"
        );
        assert_eq!(
            would_match(json!({"query": "연차", "sender": "박부장", "container_id": family})),
            json!([{"without": ["container_id", "sender"]}]),
            "two filters that each exclude the matches"
        );
        assert_eq!(
            would_match(json!({"query": "연차 휴가", "sender": "박부장"})),
            json!([{"mode": "any", "without": ["sender"]}])
        );
        assert_eq!(
            would_match(json!({"query": "당첨", "sender": "박부장"})),
            json!([{"category": "noise", "without": ["sender"]}])
        );
        assert_eq!(
            would_match(json!({"query": "휴가", "sender": "박부장", "to": "2026-11-28"})),
            json!(null),
            "no word is in a text"
        );
    }

    #[test]
    fn r45_container_names_are_looked_up_only_for_the_words_no_text_holds() {
        let mut f = Fixture::new();
        let team = ("team", "팀방");
        f.source(
            "chat-main",
            "chat",
            vec![
                item("c1", team, "27T09:00", "박부장", "회식 장소 정했습니다"),
                item("c2", team, "27T09:10", "김철수", "예약 인원 알려주세요"),
                item("c3", team, "27T09:20", "박부장", "김철수 씨 연락 주세요"),
            ],
            &[],
        );
        let mut mail = item(
            "m1",
            ("thread-2", "예약 확인"),
            "27T10:00",
            "Park",
            "내일 갑니다",
        );
        mail.title = Some("예약 확인".to_string());
        f.source("mail", "email", vec![mail], &[]);
        for (args, expected) in [
            (
                json!({"query": "회식 예약 메뉴"}),
                json!({"words_in_no_text": ["메뉴"], "would_match": [{"mode": "any"}]}),
            ),
            (
                json!({"query": "확인 메뉴"}),
                json!({"words_in_no_text": ["메뉴"], "would_match": [{"mode": "any"}]}),
            ),
            (
                json!({"query": "팀방 메뉴"}),
                json!({
                    "words_in_no_text": ["팀방", "메뉴"],
                    "words_in_container_names": ["팀방"]
                }),
            ),
            (
                json!({"query": "김철수 메뉴"}),
                json!({
                    "words_in_no_text": ["메뉴"],
                    "words_in_sender_names": [{"word": "김철수", "names": ["김철수"]}],
                    "would_match": [{"mode": "any"}]
                }),
            ),
        ] {
            let mut expected = expected;
            expected["semantic"] = json!("disabled");
            expected["hits"] = json!([]);
            expected["matches"] = json!({"total": 0});
            assert_eq!(search_answer(&f, args.clone()).0, expected, "{args}");
        }
    }

    #[test]
    fn r45_an_answer_without_hits_lacks_would_match_only_when_no_text_holds_a_word() {
        let f = office();
        let team = f.container("team");
        let in_some_text = ["연차", "저녁", "당첨"];
        let queries = [
            "연차 휴가",
            "저녁 정하은",
            "당첨 팀방",
            "연차 저녁",
            "휴가 출장",
            "정하은 팀방",
            "환불",
            "휴가",
        ];
        let requests = [
            json!({}),
            json!({"mode": "any"}),
            json!({"sender": "박부장"}),
            json!({"container_id": team, "category": "auto"}),
            json!({"source": "chat-main", "from": "2026-11-28"}),
            json!({"category": "noise", "mode": "any", "sender": "엄마"}),
        ];
        let mut with_hits = Vec::new();
        for query in queries {
            for request in &requests {
                let mut args = request.clone();
                args["query"] = json!(query);
                let (answer, _) = search_answer(&f, args.clone());
                if !answer["hits"].as_array().unwrap().is_empty() {
                    with_hits.push(args);
                    continue;
                }
                let words: Vec<&str> = query.split(' ').collect();
                let held = words.iter().any(|word| in_some_text.contains(word));
                assert_eq!(answer["would_match"].is_array(), held, "{args}: {answer}");
                if !held {
                    assert_eq!(answer["words_in_no_text"], json!(words), "{args}");
                }
            }
        }
        assert_eq!(
            with_hits,
            [
                json!({"query": "연차 휴가", "mode": "any"}),
                json!({"query": "저녁 정하은", "mode": "any"}),
                json!({"query": "연차 저녁", "mode": "any"}),
            ],
            "the other 45 requests find nothing"
        );
        assert_eq!(
            search_answer(&f, json!({"query": "?! …"})).0,
            json!({"semantic": "disabled", "hits": []}),
            "a query with no word that the index searches"
        );
    }

    #[test]
    fn r45_leaving_out_a_category_that_excludes_the_matches_would_match() {
        let f = office();
        assert_eq!(
            search_answer(&f, json!({"query": "연차", "category": "auto"})).0,
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "would_match": [{"without": ["category"]}]
            })
        );
    }

    #[test]
    fn r45_leaving_out_each_filter_alone_would_match() {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![item("c1", FAMILY, "27T09:00", "홍길동", "출장 일정 공유")],
            &[],
        );
        let mut mail = item("m1", THREAD, "28T09:00", "Park", "보고서 보냅니다");
        mail.folder = Some("Sent Items".into());
        mail.recipients = vec![to(Some("Kim Minsu"), "kim@corp.example")];
        f.source("mail", "email", vec![mail], &[]);
        for (args, without) in [
            (json!({"query": "출장", "kind": "email"}), "kind"),
            (json!({"query": "출장", "source": "mail"}), "source"),
            (json!({"query": "보고서", "folder": "INBOX"}), "folder"),
            (json!({"query": "보고서", "to": "2026-11-27"}), "to"),
            (
                json!({"query": "보고서", "recipient": "lee@corp.example"}),
                "recipient",
            ),
        ] {
            assert_eq!(
                search_answer(&f, args.clone()).0,
                json!({
                    "semantic": "disabled",
                    "hits": [],
                    "matches": {"total": 0},
                    "would_match": [{"without": [without]}]
                }),
                "{args}"
            );
        }
    }

    #[test]
    fn r45_an_answer_whose_hits_were_all_cut_names_no_change() {
        let mut f = Fixture::new();
        // A quote takes two characters of JSON, so five lines of them pass the size limit.
        let quotes = "\"".repeat(MAX_TEXT_CHARS);
        let items = (0..5)
            .map(|i| {
                let text = if i == 2 {
                    format!("회의 {quotes}")
                } else {
                    quotes.clone()
                };
                let mut line = item(
                    &format!("q{i}"),
                    FAMILY,
                    &format!("27T09:0{i}"),
                    &quotes,
                    &text,
                );
                line.title = Some(quotes.clone());
                line
            })
            .collect();
        f.source("chat-main", "chat", items, &[]);
        for (args, words_in_no_text) in [
            (json!({"query": "회의", "source": "chat-main"}), json!(null)),
            (
                json!({"query": "회의 휴가", "mode": "any", "source": "chat-main"}),
                json!(["휴가"]),
            ),
        ] {
            let mut expected = json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 1},
                "truncated": true
            });
            if !words_in_no_text.is_null() {
                expected["words_in_no_text"] = words_in_no_text;
            }
            let (answer, count) = search_answer(&f, args.clone());
            assert_eq!(answer, expected, "{args}");
            assert_eq!(count, 0, "{args}");
        }
    }

    #[test]
    fn r45_the_evaluation_ranking_computes_none_of_the_fields() {
        let f = office();
        let a = f.archive();
        for args in [
            json!({"query": "정하은 가족방 휴가"}),
            json!({"query": "연차 휴가 정하은", "mode": "any"}),
            json!({"query": "연차", "sender": "박부장"}),
        ] {
            let args: SearchArgs = serde_json::from_value(args).unwrap();
            let searched = a.search(&none(), &args).unwrap();
            assert!(
                !searched.words_in_no_text.is_empty() || !searched.would_match.is_empty(),
                "{searched:?}"
            );
            let ranked = a.search_as(&none(), &args, Ranking::Keyword).unwrap();
            assert_eq!(
                ranked,
                SearchResult {
                    words_in_no_text: vec![],
                    words_in_sender_names: vec![],
                    words_in_container_names: vec![],
                    would_match: vec![],
                    matches: None,
                    ..searched
                },
                "{args:?}"
            );
        }
    }

    #[test]
    fn r45_a_word_without_a_term_is_named_nowhere() {
        let f = office();
        for (args, expected) in [
            (
                json!({"query": "회식 ?! 휴가"}),
                json!({"words_in_no_text": ["휴가"], "would_match": [{"mode": "any"}]}),
            ),
            (
                json!({"query": "?! 휴가"}),
                json!({"words_in_no_text": ["휴가"]}),
            ),
            (
                json!({"query": "— 정하은 …", "mode": "any"}),
                json!({
                    "words_in_no_text": ["정하은"],
                    "words_in_sender_names": [{"word": "정하은", "names": ["정하은"]}]
                }),
            ),
        ] {
            let mut expected = expected;
            expected["semantic"] = json!("disabled");
            expected["hits"] = json!([]);
            expected["matches"] = json!({"total": 0});
            assert_eq!(search_answer(&f, args.clone()).0, expected, "{args}");
        }
    }

    #[test]
    fn r45_a_word_that_differs_from_a_text_only_in_case_or_form_is_in_a_text() {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![
                item("a1", FAMILY, "27T09:00", "홍길동", "Meeting notes"),
                item("a2", FAMILY, "27T09:10", "김철수", "회의 끝"),
            ],
            &[],
        );
        use unicode_normalization::UnicodeNormalization;

        let decomposed: String = "회의".nfd().collect();
        assert_ne!(decomposed, "회의");
        for word in ["MEETING", "meeting", "Ｍｅｅｔｉｎｇ", decomposed.as_str()] {
            let (answer, _) =
                search_answer(&f, json!({"query": format!("{word} 휴가"), "mode": "any"}));
            assert_eq!(
                answer["hits"].as_array().unwrap().len(),
                1,
                "{word}: {answer}"
            );
            assert_eq!(answer["words_in_no_text"], json!(["휴가"]), "{word}");
            let (alone, _) = search_answer(&f, json!({"query": format!("{word} 휴가")}));
            assert_eq!(
                alone,
                json!({
                    "semantic": "disabled",
                    "hits": [],
                    "matches": {"total": 0},
                    "words_in_no_text": ["휴가"],
                    "would_match": [{"mode": "any"}]
                }),
                "{word}"
            );
        }
    }

    #[test]
    fn r45_the_same_request_gives_the_same_answer_in_query_order() {
        let f = office();
        let team = f.container("team");
        let answer = |query: &str| {
            let args =
                json!({"query": query, "mode": "any", "sender": "엄마", "container_id": team});
            let first = search_answer(&f, args.clone()).0.to_string();
            assert_eq!(search_answer(&f, args).0.to_string(), first, "{query}");
            first
        };
        assert_eq!(
            answer("저녁 정하은 팀방 엄마 가족방"),
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "words_in_no_text": ["정하은", "팀방", "엄마", "가족방"],
                "words_in_sender_names": [{"word": "정하은", "names": ["정하은"]}, {"word": "엄마", "names": ["엄마"]}],
                "words_in_container_names": ["팀방", "가족방"],
                "would_match": [{"without": ["container_id"]}, {"without": ["sender"]}]
            })
            .to_string()
        );
        assert_eq!(
            answer("가족방 엄마 팀방 정하은 저녁"),
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "words_in_no_text": ["가족방", "엄마", "팀방", "정하은"],
                "words_in_sender_names": [{"word": "엄마", "names": ["엄마"]}, {"word": "정하은", "names": ["정하은"]}],
                "words_in_container_names": ["가족방", "팀방"],
                "would_match": [{"without": ["container_id"]}, {"without": ["sender"]}]
            })
            .to_string()
        );
    }

    #[test]
    fn r45_an_answer_with_hits_says_which_words_no_text_holds_and_names_no_change() {
        let f = office();
        let (all, count) = search_answer(&f, json!({"query": "연차"}));
        assert_eq!(count, 1);
        let keys: Vec<&String> = all.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["hits", "matches", "semantic"], "{all}");

        let (any, count) = search_answer(&f, json!({"query": "연차 휴가 정하은", "mode": "any"}));
        assert_eq!(count, 1);
        assert_eq!(any["words_in_no_text"], json!(["휴가", "정하은"]));
        assert_eq!(
            any["words_in_sender_names"],
            json!([{"word": "정하은", "names": ["정하은"]}])
        );
        assert_eq!(any["words_in_container_names"], json!(null));
        assert_eq!(any["would_match"], json!(null));
    }

    #[test]
    fn r45_a_word_of_a_sender_name_is_named_beside_the_hits_of_a_text_that_holds_it() {
        let mut f = Fixture::new();
        f.source(
            "mail",
            "email",
            vec![
                item(
                    "m1",
                    ("m1", "m1"),
                    "27T09:00",
                    "정하은",
                    "이사 날짜 정했습니다. 정하은 드림",
                ),
                item(
                    "m2",
                    ("m2", "m2"),
                    "27T10:00",
                    "정하은",
                    "이사 업체 견적 보냅니다",
                ),
                item("m3", ("m3", "m3"), "27T11:00", "박부장", "이사 축하해요"),
            ],
            &[],
        );
        for request in [
            json!({"query": "정하은 이사"}),
            json!({"query": "정하은 이사", "order": "oldest"}),
            json!({"query": "정하은 휴가", "mode": "any"}),
            json!({"query": "드림 하은"}),
        ] {
            let (answer, count) = search_answer(&f, request.clone());
            assert_eq!(count, 1, "{request}: {answer}");
            let named = if request["query"] == "드림 하은" {
                json!([{"word": "하은", "names": ["정하은"]}])
            } else {
                json!([{"word": "정하은", "names": ["정하은"]}])
            };
            assert_eq!(answer["words_in_sender_names"], named, "{request}");
        }
        assert_eq!(
            hit_ids(&f, &none(), json!({"query": "이사", "sender": "정하은"})),
            ["m1", "m2"],
            "the name named in sender"
        );
        assert_eq!(
            search_answer(&f, json!({"sender": "정하은"})).0["words_in_sender_names"],
            json!(null),
            "a listing has no word"
        );
    }

    #[test]
    fn r45_a_word_inside_a_part_of_a_sender_name_names_that_sender_beside_a_text_that_holds_it() {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![
                item("t1", WORK, "27T09:00", "구태민과장", "도면 1차 올렸습니다"),
                item("t2", WORK, "27T09:10", "구태민과장", "도면 수정본입니다"),
                item(
                    "o1",
                    WORK,
                    "27T09:20",
                    "윤서연",
                    "태민 과장님 도면 받았어요",
                ),
                item("s1", WORK, "27T09:30", "한서준2", "모양 괜찮네요"),
                item("j1", WORK, "27T09:40", "박지성B", "모양 그대로 가죠"),
                item("n1", WORK, "27T09:50", "이민준님", "모양 수정했습니다"),
            ],
            &[],
        );
        let (answer, _) = search_answer(&f, json!({"query": "태민 도면"}));
        assert_eq!(
            hit_ids(&f, &none(), json!({"query": "태민 도면"})),
            ["o1"],
            "{answer}"
        );
        assert_eq!(answer["words_in_no_text"], json!(null), "{answer}");
        assert_eq!(
            answer["words_in_sender_names"],
            json!([{"word": "태민", "names": ["구태민과장"]}]),
            "{answer}"
        );
        assert_eq!(
            hit_ids(&f, &none(), json!({"query": "도면", "sender": "태민"})),
            ["t1", "t2"]
        );
        for (word, name, id) in [
            ("서준", "한서준2", "s1"),
            ("지성", "박지성B", "j1"),
            ("민준", "이민준님", "n1"),
        ] {
            let (answer, _) = search_answer(&f, json!({"query": format!("{word} 모양")}));
            assert_eq!(answer["words_in_no_text"], json!([word]), "{word}");
            assert_eq!(
                answer["words_in_sender_names"],
                json!([{"word": word, "names": [name]}]),
                "{word}"
            );
            assert_eq!(
                hit_ids(&f, &none(), json!({"query": "모양", "sender": word})),
                [id],
                "{word}"
            );
        }
    }

    #[test]
    fn r45_a_word_that_a_text_holds_in_the_middle_of_a_part_of_a_sender_name_names_that_sender() {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![
                item(
                    "p1",
                    FAMILY,
                    "27T09:00",
                    "박서연",
                    "이사 날짜 잡았어요. 박서연 드림",
                ),
                item(
                    "c1",
                    WORK,
                    "27T09:10",
                    "한빛이사센터",
                    "이사 견적 보내드립니다",
                ),
                item("k1", WORK, "27T09:20", "Kim Minsu", "이사 도와줄게"),
                item("j1", FAMILY, "27T09:30", "정하은", "이사 축하해"),
            ],
            &[],
        );
        let mover = json!({"word": "이사", "names": ["한빛이사센터"]});
        for (request, named) in [
            (json!({"query": "이사"}), json!([mover.clone()])),
            (
                json!({"query": "이사", "sender": "서연"}),
                json!([mover.clone()]),
            ),
            (
                json!({"query": "박서연 이사"}),
                json!([{"word": "박서연", "names": ["박서연"]}, mover.clone()]),
            ),
            (
                json!({"query": "서연 박 정 Minsu kim 이사 빛이 센터", "mode": "any"}),
                json!([
                    {"word": "서연", "names": ["박서연"]},
                    {"word": "박", "names": ["박서연"]},
                    {"word": "정", "names": ["정하은"]},
                    {"word": "Minsu", "names": ["Kim Minsu"]},
                    {"word": "kim", "names": ["Kim Minsu"]},
                    mover,
                    {"word": "빛이", "names": ["한빛이사센터"]},
                    {"word": "센터", "names": ["한빛이사센터"]}
                ]),
            ),
        ] {
            let (answer, count) = search_answer(&f, request.clone());
            assert!(count > 0, "{request}: {answer}");
            assert_eq!(answer["words_in_sender_names"], named, "{request}");
        }
        for (sender, expected) in [
            ("박서연", ["p1"]),
            ("서연", ["p1"]),
            ("박", ["p1"]),
            ("정", ["j1"]),
            ("Minsu", ["k1"]),
            ("kim", ["k1"]),
            ("센터", ["c1"]),
            ("이사", ["c1"]),
        ] {
            assert_eq!(
                hit_ids(&f, &none(), json!({"query": "이사", "sender": sender})),
                expected,
                "{sender}: sender matches any part of a name"
            );
        }
    }

    #[test]
    fn r45_a_word_of_a_sender_name_comes_with_at_most_five_of_the_names_it_names() {
        let mut f = Fixture::new();
        let senders = [
            "박서연",
            "바른이사 견적팀",
            "고김순",
            "김철수",
            "김영희",
            "김민수",
            "김하늘",
            "김도윤",
            "김서준",
        ];
        f.source(
            "chat-main",
            "chat",
            senders
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    item(
                        &format!("s{i}"),
                        FAMILY,
                        &format!("27T09:0{i}"),
                        name,
                        "이사 날짜",
                    )
                })
                .collect(),
            &[],
        );
        let (answer, _) = search_answer(&f, json!({"query": "박서연 이사 김 김철 견적팀"}));
        assert_eq!(
            answer["words_in_sender_names"],
            json!([
                {"word": "박서연", "names": ["박서연"]},
                {"word": "이사", "names": ["바른이사 견적팀"]},
                {
                    "word": "김",
                    "names": ["고김순", "김도윤", "김민수", "김서준", "김영희"],
                    "more": true
                },
                {"word": "김철", "names": ["김철수"]},
                {"word": "견적팀", "names": ["바른이사 견적팀"]}
            ]),
            "in query order, each by name; 김철수 and 김하늘 are the sixth and the seventh"
        );
    }

    #[test]
    fn r45_a_query_of_32_words_that_name_senders_names_at_most_five_senders_for_each() {
        let words: Vec<String> = ['가', '나', '다', '라']
            .iter()
            .flat_map(|first| {
                ['마', '바', '사', '아', '자', '차', '카', '타']
                    .iter()
                    .map(move |second| format!("{first}{second}"))
            })
            .collect();
        assert_eq!(words.len(), MAX_QUERY_WORDS);
        let prefixes = ["고", "노", "도", "로", "모", "보"];
        let mut items = Vec::new();
        for word in &words {
            for prefix in prefixes {
                let at = items.len();
                items.push(item(
                    &format!("s{at}"),
                    WORK,
                    &format!("27T{:02}:{:02}", 9 + at / 60, at % 60),
                    &format!("{prefix}{word}팀장"),
                    &format!("회의 자료 {word}"),
                ));
            }
        }
        let mut f = Fixture::new();
        f.source("chat-main", "chat", items, &[]);
        let (answer, _) = search_answer(&f, json!({"query": words.join(" "), "mode": "any"}));
        let expected: Vec<serde_json::Value> = words
            .iter()
            .map(|word| {
                json!({
                    "word": word,
                    "names": prefixes[..5]
                        .iter()
                        .map(|prefix| format!("{prefix}{word}팀장"))
                        .collect::<Vec<_>>(),
                    "more": true
                })
            })
            .collect();
        assert_eq!(answer["words_in_sender_names"], json!(expected));
    }

    #[test]
    fn r45_a_word_that_ends_a_part_before_a_parenthesis_names_that_sender_too() {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![
                item("y1", WORK, "27T09:00", "영업팀 한지훈", "다음 주 회의 일정"),
                item("y2", WORK, "27T09:10", "영업팀 한지훈", "회의록 공유합니다"),
                item(
                    "g1",
                    WORK,
                    "27T09:20",
                    "윤지훈(바다물산)",
                    "견적 보내드립니다",
                ),
                item(
                    "g2",
                    WORK,
                    "27T09:30",
                    "윤지훈(바다물산)",
                    "견적 수정본입니다",
                ),
            ],
            &[],
        );
        let (answer, _) = search_answer(&f, json!({"query": "지훈 견적"}));
        assert_eq!(
            answer["words_in_sender_names"],
            json!([{"word": "지훈", "names": ["영업팀 한지훈", "윤지훈(바다물산)"]}])
        );
        for (sender, expected) in [
            ("영업팀 한지훈", vec![]),
            ("윤지훈(바다물산)", vec!["g1", "g2"]),
            ("지훈", vec!["g1", "g2"]),
        ] {
            assert_eq!(
                hit_ids(&f, &none(), json!({"query": "견적", "sender": sender})),
                expected,
                "{sender}"
            );
        }
    }

    /// Senders of mixed shapes that every scope sees, in the order of their items' times.
    const PEOPLE: [&str; 20] = [
        "지민",
        "김지민",
        "지민호",
        "서준",
        "박서준",
        "한빛상사/영업팀",
        "최지민(한빛상사)",
        "John Q. Park",
        "바른이사 견적팀",
        "한빛이사센터",
        "고김순",
        "김하늘",
        "김도윤",
        "김민수",
        "김영호",
        "김서윤",
        "김민수팀장",
        "한서준2",
        "박지성B",
        "이민준님",
    ];

    /// Senders with an item in a source configured `hr`, which a scope without clearances does not
    /// see: two only there, and one that has a visible item too.
    const HIDDEN_PEOPLE: [&str; 3] = ["지민 비서", "김비밀", "김지민"];

    /// An item of each of `PEOPLE` and, in the source `secret`, of each of `HIDDEN_PEOPLE`, whose
    /// text holds its sender's name, the sources and the items stored in the order of their times
    /// or, with `reversed`, in the opposite order.
    fn senders_of_every_shape(reversed: bool) -> Fixture {
        let mut f = Fixture::new();
        let in_order = |prefix: &str, names: &[&str]| {
            let mut items: Vec<NewItem> = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    item(
                        &format!("{prefix}{i}"),
                        WORK,
                        &format!("27T09:{i:02}"),
                        name,
                        &format!("회의 자료 {name}"),
                    )
                })
                .collect();
            if reversed {
                items.reverse();
            }
            items
        };
        let mut sources = [
            ("chat-main", "p", &PEOPLE[..]),
            ("secret", "h", &HIDDEN_PEOPLE),
        ];
        if reversed {
            sources.reverse();
        }
        for (name, prefix, senders) in sources {
            f.source(name, "chat", in_order(prefix, senders), &[]);
        }
        f.configure("secret", &["hr"]);
        f
    }

    /// The distinct sender names of every page of `{"sender": word, "order": "oldest"}`.
    fn senders_selected(archive: &Archive, allow: &Allow, word: &str) -> BTreeSet<String> {
        let mut args = json!({"sender": word, "order": "oldest"});
        let mut senders = BTreeSet::new();
        for _ in 0..100 {
            let (page, _) = archive.call(allow, Tool::Search, args.clone()).unwrap();
            for hit in page["hits"].as_array().unwrap() {
                senders.insert(hit["lines"][0]["sender"].as_str().unwrap().to_string());
            }
            if page["next_cursor"].is_null() {
                return senders;
            }
            args["cursor"] = page["next_cursor"].clone();
        }
        panic!("the read of {word} ends");
    }

    #[test]
    fn r45_r26_the_names_of_a_sender_word_are_the_names_that_sender_selects_with_it() {
        let f = senders_of_every_shape(false);
        let archive = f.archive();
        // Every run of characters inside a part of every name, and each name without spaces whole.
        let mut words = BTreeSet::new();
        for name in PEOPLE.iter().chain(&HIDDEN_PEOPLE) {
            for part in name.split(|c: char| !c.is_alphanumeric()) {
                let chars: Vec<char> = part.chars().collect();
                for start in 0..chars.len() {
                    for end in start + 1..=chars.len() {
                        words.insert(chars[start..end].iter().collect::<String>());
                    }
                }
            }
            words.extend(name.split_whitespace().map(str::to_string));
        }
        for allow in [Allow::All, none()] {
            let mut listed = BTreeSet::new();
            for word in &words {
                let (answer, _) = archive
                    .call(&allow, Tool::Search, json!({"query": word}))
                    .unwrap();
                for entry in answer["words_in_sender_names"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    let named = entry["word"].as_str().unwrap();
                    let shown: Vec<&str> = entry["names"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|name| name.as_str().unwrap())
                        .collect();
                    let shown_set: BTreeSet<String> =
                        shown.iter().map(|name| name.to_string()).collect();
                    assert_eq!(shown.len(), shown_set.len(), "{named}: {shown:?}");
                    let selected = senders_selected(&archive, &allow, named);
                    if entry["more"] == json!(true) {
                        assert_eq!(shown.len(), 5, "{named} in {allow:?}");
                        assert!(selected.len() > 5, "{named} in {allow:?}");
                        assert!(shown_set.is_subset(&selected), "{named} in {allow:?}");
                    } else {
                        assert_eq!(shown_set, selected, "{named} in {allow:?}");
                    }
                    if allow == none() {
                        assert!(
                            shown.iter().all(|name| PEOPLE.contains(name)),
                            "{named}: {shown:?}"
                        );
                    }
                    listed.insert(named.to_string());
                }
            }
            // Each text holds its sender's name, and a word is listed all the same.
            let hidden: &[&str] = if allow == Allow::All {
                &HIDDEN_PEOPLE
            } else {
                &[]
            };
            let seen: Vec<String> = PEOPLE
                .iter()
                .chain(hidden)
                .map(|name| crate::text::normalize(name))
                .collect();
            let held: BTreeSet<String> = words
                .iter()
                .filter(|word| {
                    let word = crate::text::normalize(word);
                    seen.iter().any(|name| name.contains(&word))
                })
                .cloned()
                .collect();
            assert_eq!(listed, held, "{allow:?}");
            for word in ["민수", "서준", "지성", "민준", "빛이", "oh"] {
                assert!(listed.contains(word), "{word} in {allow:?}");
            }
        }
        let named = |allow: &Allow, query: &str| {
            archive
                .call(allow, Tool::Search, json!({"query": query, "mode": "any"}))
                .unwrap()
                .0["words_in_sender_names"]
                .clone()
        };
        assert_eq!(
            named(&none(), "지민 김 이사 상사 빛이"),
            json!([
                {"word": "지민", "names": ["지민", "김지민", "지민호", "최지민(한빛상사)"]},
                {
                    "word": "김",
                    "names": ["고김순", "김도윤", "김민수", "김민수팀장", "김서윤"],
                    "more": true
                },
                {"word": "이사", "names": ["바른이사 견적팀", "한빛이사센터"]},
                {"word": "상사", "names": ["최지민(한빛상사)", "한빛상사/영업팀"]},
                {"word": "빛이", "names": ["한빛이사센터"]}
            ]),
            "the name that the word is first, then the others by name"
        );
        assert_eq!(
            named(&Allow::All, "지민 김"),
            json!([
                {"word": "지민", "names": ["지민", "김지민", "지민 비서", "지민호", "최지민(한빛상사)"]},
                {
                    "word": "김",
                    "names": ["고김순", "김도윤", "김민수", "김민수팀장", "김비밀"],
                    "more": true
                }
            ]),
            "a scope that sees the hidden senders"
        );
    }

    #[test]
    fn r45_the_names_of_a_sender_word_do_not_depend_on_the_order_of_ingest() {
        let (forward, backward) = (senders_of_every_shape(false), senders_of_every_shape(true));
        let query = json!({"query": "지민 김 이사 Park", "mode": "any"});
        for allow in [Allow::All, none()] {
            let named = |f: &Fixture| {
                f.archive()
                    .call(&allow, Tool::Search, query.clone())
                    .unwrap()
                    .0["words_in_sender_names"]
                    .clone()
            };
            let expected = named(&forward);
            assert_eq!(expected.as_array().map(Vec::len), Some(4), "{expected}");
            assert_eq!(named(&backward), expected, "{allow:?}");
        }
    }

    #[test]
    fn r45_a_deleted_item_counts_for_nothing() {
        let f = office();
        let (answer, _) = f
            .archive()
            .call(
                &Allow::All,
                Tool::Search,
                json!({"query": "환불 퇴사자 지난방"}),
            )
            .unwrap();
        assert_eq!(
            answer,
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "words_in_no_text": ["환불", "퇴사자", "지난방"]
            })
        );
    }

    /// Two items every scope sees and, with `hidden`, the word 기밀, the sender 기밀요원 and the room
    /// 기밀방 in items that a scope without clearances does not see: a noise item restricted corp, by
    /// 홍길동 기밀요원, whose name holds a visible sender's, a source restricted hr by its
    /// configuration and a source gone from the configuration.
    fn twin(hidden: bool) -> Fixture {
        let mut f = Fixture::new();
        let room = ("x", "기밀방");
        let mut items = vec![
            item("p1", FAMILY, "27T09:00", "홍길동", "회의 자료"),
            item("p2", WORK, "27T09:10", "박부장", "보고서 마감"),
        ];
        if !hidden {
            f.source("chat-main", "chat", items, &[]);
            return f;
        }
        let mut noise = item("h1", room, "27T08:00", "홍길동 기밀요원", "기밀 회의 자료");
        noise.category = Some("noise/spam".into());
        items.push(noise);
        f.source("chat-main", "chat", items, &[("h1", "corp")]);
        f.source(
            "secret",
            "chat",
            vec![item("h2", room, "27T08:10", "기밀요원", "기밀 회의 자료")],
            &[],
        );
        f.configure("secret", &["hr"]);
        f.source(
            "gone",
            "chat",
            vec![item("h3", room, "27T08:20", "기밀요원", "기밀 회의 자료")],
            &[],
        );
        f.configured.retain(|source| source.name != "gone");
        f
    }

    #[test]
    fn r45_r26_what_only_hidden_items_hold_reads_as_what_no_item_holds() {
        let (seen, unseen) = (twin(false), twin(true));
        let family = seen.container("family");
        assert_eq!(family, unseen.container("family"));
        for args in [
            json!({"query": "기밀"}),
            json!({"query": "기밀요원"}),
            json!({"query": "기밀방"}),
            json!({"query": "기밀 기밀요원 기밀방", "mode": "any"}),
            json!({"query": "회의 기밀"}),
            json!({"query": "회의 기밀 기밀요원", "mode": "any"}),
            json!({"query": "홍길동 회의"}),
            json!({"query": "홍길동 기밀요원 회의", "mode": "any", "order": "oldest"}),
            json!({"query": "회의", "sender": "기밀요원"}),
            json!({"query": "기밀", "sender": "홍길동"}),
            json!({"query": "자료", "container_id": family, "sender": "박부장"}),
        ] {
            let answer = |f: &Fixture| {
                f.archive()
                    .call(&none(), Tool::Search, args.clone())
                    .map(|(answer, _)| answer)
                    .map_err(|error| error.to_string())
            };
            assert_eq!(answer(&unseen), answer(&seen), "{args}");
        }
        assert_eq!(
            search_answer(&unseen, json!({"query": "홍길동 회의"})).0["words_in_sender_names"],
            json!([{"word": "홍길동", "names": ["홍길동"]}]),
            "not the hidden 홍길동 기밀요원"
        );
        for word in ["기밀", "기밀요원", "기밀방"] {
            assert_eq!(
                search_answer(&unseen, json!({"query": word})).0,
                json!({
                    "semantic": "disabled",
                    "hits": [],
                    "matches": {"total": 0},
                    "words_in_no_text": [word]
                }),
            );
        }
        let (everything, _) = unseen
            .archive()
            .call(
                &Allow::All,
                Tool::Search,
                json!({"query": "기밀요원 기밀방"}),
            )
            .unwrap();
        assert_eq!(
            everything,
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "words_in_no_text": ["기밀요원", "기밀방"],
                "words_in_sender_names": [
                    {"word": "기밀요원", "names": ["기밀요원", "홍길동 기밀요원"]}
                ],
                "words_in_container_names": ["기밀방"]
            }),
            "a scope that sees them"
        );
    }

    /// A sender every scope sees whose name holds 민수 inside a part and, with `hidden`, a source
    /// restricted hr by its configuration whose sender holds 민수 and 비서 inside a part and whose
    /// text holds 민수.
    fn joined_twin(hidden: bool) -> Fixture {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![
                item("p1", WORK, "27T09:00", "김민수팀장", "회의 자료"),
                item("p2", WORK, "27T09:10", "박부장", "보고서 마감"),
            ],
            &[],
        );
        if hidden {
            f.source(
                "secret",
                "chat",
                vec![item(
                    "h1",
                    ("x", "인사방"),
                    "27T08:00",
                    "이민수비서실장",
                    "민수 씨 회의 자료",
                )],
                &[],
            );
            f.configure("secret", &["hr"]);
        }
        f
    }

    #[test]
    fn r45_r26_a_word_that_only_hidden_items_hold_names_only_visible_senders() {
        let (seen, unseen) = (joined_twin(false), joined_twin(true));
        for args in [
            json!({"query": "민수"}),
            json!({"query": "비서"}),
            json!({"query": "민수 비서 회의", "mode": "any"}),
            json!({"query": "회의", "sender": "민수"}),
        ] {
            let answer = |f: &Fixture| {
                f.archive()
                    .call(&none(), Tool::Search, args.clone())
                    .map(|(answer, _)| answer)
                    .map_err(|error| error.to_string())
            };
            assert_eq!(answer(&unseen), answer(&seen), "{args}");
        }
        let any = json!({"query": "민수 비서 회의", "mode": "any"});
        let restricted = search_answer(&unseen, any.clone()).0;
        assert_eq!(restricted["words_in_no_text"], json!(["민수", "비서"]));
        assert_eq!(
            restricted["words_in_sender_names"],
            json!([{"word": "민수", "names": ["김민수팀장"]}]),
            "not the hidden 이민수비서실장, and not 비서, which only that name holds"
        );
        let (everything, _) = unseen
            .archive()
            .call(&Allow::All, Tool::Search, any)
            .unwrap();
        assert_eq!(everything["words_in_no_text"], json!(["비서"]));
        assert_eq!(
            everything["words_in_sender_names"],
            json!([
                {"word": "민수", "names": ["김민수팀장", "이민수비서실장"]},
                {"word": "비서", "names": ["이민수비서실장"]}
            ]),
            "a scope that sees the hidden name, whose text holds 민수"
        );
    }

    #[test]
    fn r45_r34_an_address_in_recipient_is_probed_only_where_addresses_are_shown() {
        let f = mails();
        let answer = |addresses: bool, recipient: &str| {
            Archive {
                addresses,
                ..f.archive()
            }
            .call(
                &none(),
                Tool::Search,
                json!({"query": "회의", "recipient": recipient}),
            )
            .unwrap()
            .0
        };
        let (sent_to, nobody) = ("kim@corp.example", "nobody@corp.example");
        assert_eq!(answer(false, sent_to), answer(false, nobody));
        assert_eq!(
            answer(false, nobody),
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "would_match": [{"without": ["recipient"]}]
            })
        );
        assert_eq!(answer(true, nobody), answer(false, nobody));
        let shown = answer(true, sent_to);
        assert_eq!(shown["hits"].as_array().unwrap().len(), 1, "{shown}");
        assert_eq!(shown["would_match"], json!(null));
    }

    /// A mail by Kim with `attachments` as its plugin sends them.
    fn attached(id: &str, at: &str, text: &str, attachments: serde_json::Value) -> NewItem {
        let mut mail = item(id, (id, id), at, "Kim", text);
        mail.attachments = serde_json::from_value(attachments).unwrap();
        mail
    }

    /// m1 carries a contract and m2 a quote, by name alone; m3, by Lee, says 계약 in its text.
    fn attachments() -> Fixture {
        let mut f = Fixture::new();
        f.source(
            "mail",
            "email",
            vec![
                attached(
                    "m1",
                    "27T09:00",
                    "말씀하신 서류 첨부해 드립니다",
                    json!([{"name": "임대차계약서_최종.pdf", "mime": "application/pdf"}]),
                ),
                attached(
                    "m2",
                    "27T10:00",
                    "요청하신 자료입니다",
                    json!([{"name": "견적서_2026.xlsx"}]),
                ),
                item(
                    "m3",
                    ("m3", "m3"),
                    "27T11:00",
                    "Lee",
                    "계약 일정 확인 부탁드립니다",
                ),
            ],
            &[],
        );
        f
    }

    /// The source item ids of the lines that the answer of `search` to `args` marks as hits, sorted.
    fn hit_ids(f: &Fixture, allow: &Allow, args: serde_json::Value) -> Vec<String> {
        let (answer, _) = f.archive().call(allow, Tool::Search, args).unwrap();
        let mut ids: Vec<String> = answer["hits"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|hit| hit["lines"].as_array().unwrap().clone())
            .filter(|line| line["hit"] == json!(true))
            .map(|line| line["source_item_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    #[test]
    fn r46_a_word_of_an_attachment_name_finds_its_item() {
        let f = attachments();
        for (args, expected) in [
            (json!({"query": "임대차계약서_최종.pdf"}), vec!["m1"]),
            (json!({"query": "계약서"}), vec!["m1"]),
            (json!({"query": "pdf"}), vec!["m1"]),
            (json!({"query": "견적서"}), vec!["m2"]),
            (json!({"query": "xlsx"}), vec!["m2"]),
            (json!({"query": "계약"}), vec!["m1", "m3"]),
            (json!({"query": "계약서 첨부"}), vec!["m1"]),
            (json!({"query": "계약서 pdf"}), vec!["m1"]),
            (
                json!({"query": "계약서 견적서", "mode": "any"}),
                vec!["m1", "m2"],
            ),
            (json!({"query": "계약서", "sender": "Kim"}), vec!["m1"]),
            (json!({"query": "계약서", "sender": "Lee"}), vec![]),
            (
                json!({"query": "견적서", "to": "2026-11-27T09:30:00+09:00"}),
                vec![],
            ),
        ] {
            assert_eq!(hit_ids(&f, &Allow::All, args.clone()), expected, "{args}");
        }
        assert_eq!(
            search_answer(&f, json!({"query": "계약서 견적서"})).0,
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "would_match": [{"mode": "any"}]
            }),
            "each word is in a name, so neither is in no text"
        );
    }

    #[test]
    fn r46_a_line_found_by_an_attachment_name_is_a_hit_that_shows_the_name_and_its_text_from_0() {
        let text = "말씀하신 서류 첨부해 드립니다. ".repeat(300);
        let mut f = Fixture::new();
        f.source(
            "mail",
            "email",
            vec![attached(
                "m1",
                "27T09:00",
                &text,
                json!([{"name": "임대차계약서_최종.pdf"}]),
            )],
            &[],
        );
        let (answer, _) = f
            .archive()
            .call(&Allow::All, Tool::Search, json!({"query": "계약서"}))
            .unwrap();
        let line = &answer["hits"][0]["lines"][0];
        assert_eq!(
            (
                line["source_item_id"].clone(),
                line["hit"].clone(),
                line["attachments"].clone(),
                line["text_offset"].clone(),
                line["next_offset"].clone(),
            ),
            (
                json!("m1"),
                json!(true),
                json!(["임대차계약서_최종.pdf"]),
                json!(null),
                json!(MAX_TEXT_CHARS)
            ),
            "{answer}"
        );
        assert_eq!(line["text"], chars_of(&text, 0, MAX_TEXT_CHARS));
    }

    #[test]
    fn r46_a_search_finds_an_item_by_exactly_the_names_its_line_shows() {
        let mut f = Fixture::new();
        let mut draft = attached(
            "m2",
            "27T10:00",
            "초안 보냅니다",
            json!([{"name": "초안메모.docx"}]),
        );
        let mail = f.source(
            "mail",
            "email",
            vec![
                attached(
                    "m1",
                    "27T09:00",
                    "서류 첨부합니다",
                    json!([
                        {"name": "임대차계약서_최종.pdf"},
                        {"name": "회사로고.png", "inline": true, "content_id": "logo@example.com"},
                        {"name": "견적서.xlsx", "stored": "referenced", "ref": "files/견적서.xlsx"}
                    ]),
                ),
                draft.clone(),
            ],
            &[],
        );
        let tx = f.store.begin().unwrap();
        tx.remove_attachments(&[(f.id("m1"), 2)], 5, "space")
            .unwrap();
        draft.attachments.clear();
        tx.upsert_item(mail, &draft, 6, false).unwrap();
        tx.commit().unwrap();

        let shown_by = |name: &str| {
            ["m1", "m2"]
                .into_iter()
                .filter(|id| {
                    let around = answer(
                        &f,
                        Tool::Context,
                        json!({"item_id": f.id(id), "before": 0, "after": 0}),
                    )
                    .unwrap();
                    around["items"][0]["attachments"]
                        .as_array()
                        .is_some_and(|names| names.contains(&json!(name)))
                })
                .collect::<Vec<_>>()
        };
        for (name, expected) in [
            ("임대차계약서_최종.pdf", vec!["m1"]),
            ("회사로고.png", vec!["m1"]),
            ("견적서.xlsx", vec!["m1"]),
            ("초안메모.docx", vec![]),
        ] {
            assert_eq!(shown_by(name), expected, "the lines that show {name}");
            assert_eq!(
                hit_ids(&f, &Allow::All, json!({"query": name})),
                expected,
                "the items that {name} finds"
            );
        }
    }

    #[test]
    fn r46_r26_a_name_that_only_a_hidden_item_has_reads_as_a_word_nobody_wrote() {
        let archive_of = |hidden: bool| {
            let mut f = Fixture::new();
            let mut items = vec![
                item("p1", FAMILY, "27T09:00", "홍길동", "회의 자료"),
                item("p2", WORK, "27T09:10", "박부장", "보고서 마감"),
            ];
            if hidden {
                items.push(attached(
                    "h1",
                    "27T08:00",
                    "첨부합니다",
                    json!([{"name": "인사평가표.xlsx"}]),
                ));
            }
            f.source("chat-main", "chat", items, &[("h1", "corp")]);
            f
        };
        let (seen, unseen) = (archive_of(false), archive_of(true));
        for args in [
            json!({"query": "평가표"}),
            json!({"query": "xlsx"}),
            json!({"query": "회의 평가표"}),
            json!({"query": "회의 평가표", "mode": "any"}),
        ] {
            assert_eq!(
                search_answer(&unseen, args.clone()).0,
                search_answer(&seen, args.clone()).0,
                "{args}"
            );
        }
        assert_eq!(
            search_answer(&unseen, json!({"query": "평가표"})).0,
            json!({
                "semantic": "disabled",
                "hits": [],
                "matches": {"total": 0},
                "words_in_no_text": ["평가표"]
            })
        );
        assert_eq!(
            hit_ids(&unseen, &Allow::All, json!({"query": "평가표"})),
            ["h1"],
            "a scope that sees it"
        );
    }

    #[test]
    fn r46_a_deleted_or_removed_item_is_not_found_by_its_attachment_name() {
        let f = attachments();
        let mail = f.store.source("mail").unwrap().unwrap().id;
        assert_eq!(
            hit_ids(
                &f,
                &Allow::All,
                json!({"query": "계약서 견적서", "mode": "any"})
            ),
            ["m1", "m2"]
        );
        let tx = f.store.begin().unwrap();
        assert!(tx.delete_item(mail, "m1", 5).unwrap());
        tx.remove_items(&[f.id("m2")], 5, "space").unwrap();
        tx.commit().unwrap();
        for word in ["계약서", "견적서"] {
            assert_eq!(
                search_answer(&f, json!({"query": word})).0,
                json!({
                    "semantic": "disabled",
                    "hits": [],
                    "matches": {"total": 0},
                    "words_in_no_text": [word]
                }),
                "{word}"
            );
        }
    }

    #[test]
    fn malformed_arguments_are_refused() {
        let f = archive();
        let a = f.archive();
        let bad = |result: QueryResult<SearchResult>, expected: &str| match result {
            Err(QueryError::BadArgument(message)) => {
                assert!(message.contains(expected), "{message}")
            }
            other => panic!("expected a bad argument, got {other:?}"),
        };
        bad(
            a.search(&Allow::All, &search_args(&"가".repeat(MAX_QUERY_CHARS + 1))),
            "1000",
        );
        bad(
            a.search(
                &Allow::All,
                &search_args(&vec!["a"; MAX_QUERY_WORDS + 1].join(" ")),
            ),
            "32",
        );
        bad(
            a.search(&Allow::All, &with("회의", json!({"from": "yesterday"}))),
            "yesterday",
        );
        bad(
            a.search(&Allow::All, &with("회의", json!({"to": "2026-13-01"}))),
            "2026-13-01",
        );
        assert!(
            a.search(&Allow::All, &search_args(&"가".repeat(MAX_QUERY_CHARS)))
                .is_ok()
        );
        let range = a.range(
            &Allow::All,
            &RangeArgs {
                container_id: f.container("family"),
                from: None,
                to: None,
                limit: None,
                cursor: Some("garbage".into()),
            },
        );
        assert!(matches!(range, Err(QueryError::BadArgument(_))));
        let containers = a.containers(
            &Allow::All,
            &ContainersArgs {
                source: None,
                kind: None,
                query: None,
                limit: None,
                cursor: Some("1:2:3".into()),
            },
        );
        assert!(matches!(containers, Err(QueryError::BadArgument(_))));
    }

    #[test]
    fn limits_are_clamped_to_their_maximum() {
        let mut f = Fixture::new();
        let mut items: Vec<NewItem> = (0..250)
            .map(|i| item(&format!("i{i:03}"), FAMILY, "27T09:00", "x", "회의"))
            .collect();
        // Matches in rooms of their own, so that no hit holds another.
        let rooms: Vec<String> = (0..60).map(|i| format!("s{i:02}")).collect();
        items.extend(
            rooms
                .iter()
                .map(|room| item(room, (room, "방"), "27T09:00", "x", "보고서")),
        );
        f.source("chat", "chat", items, &[]);
        let a = f.archive();
        assert_eq!(
            a.search(&Allow::All, &with("보고서", json!({"limit": 500})))
                .unwrap()
                .hits
                .len(),
            50
        );
        assert_eq!(
            a.search(&Allow::All, &search_args("보고서"))
                .unwrap()
                .hits
                .len(),
            10
        );
        let range = |limit| {
            a.range(
                &Allow::All,
                &RangeArgs {
                    container_id: f.container("family"),
                    from: None,
                    to: None,
                    limit,
                    cursor: None,
                },
            )
            .unwrap()
        };
        assert_eq!(range(Some(1000)).items.len(), 200);
        assert_eq!(range(None).items.len(), 50);
        assert_eq!(range(Some(0)).items.len(), 1, "at least one item per call");
        for order in ["oldest", "newest"] {
            let listed = |limit: serde_json::Value| {
                let mut args = json!({"query": "회의", "order": order});
                if order == "newest" {
                    args = json!({"category": "none"});
                }
                if !limit.is_null() {
                    args["limit"] = limit;
                }
                a.search(&Allow::All, &serde_json::from_value(args).unwrap())
                    .unwrap()
                    .hits
                    .len()
            };
            assert_eq!(listed(json!(1000)), 200, "{order}");
            assert_eq!(listed(json!(null)), 50, "{order}");
            assert_eq!(listed(json!(0)), 1, "{order}");
        }
        let context = a
            .context(
                &Allow::All,
                &ContextArgs {
                    item_id: f.id("i125"),
                    before: Some(1000),
                    after: Some(1000),
                    thread: false,
                    offset: None,
                },
            )
            .unwrap();
        assert_eq!(context.items.len(), 201);
    }

    #[test]
    fn long_titles_senders_and_container_names_are_cut_too() {
        let mut f = Fixture::new();
        let long = "가".repeat(300_000);
        let mut huge = item("h", ("c", &long), "27T09:00", &long, "회의");
        huge.title = Some(long.clone());
        f.source("mail", "email", vec![huge], &[]);
        let a = f.archive();
        let range = a
            .range(
                &Allow::All,
                &RangeArgs {
                    container_id: f.container("c"),
                    from: None,
                    to: None,
                    limit: None,
                    cursor: None,
                },
            )
            .unwrap();
        assert!(serde_json::to_string(&range).unwrap().chars().count() <= MAX_RESPONSE_CHARS);
        let line = &range.items[0];
        assert!(line.truncated);
        assert_eq!(line.title.as_ref().unwrap().chars().count(), MAX_TEXT_CHARS);
        assert_eq!(line.sender.chars().count(), MAX_TEXT_CHARS);
        assert_eq!(
            range.container.name.as_ref().unwrap().chars().count(),
            MAX_TEXT_CHARS
        );
        let found = a.search(&Allow::All, &search_args("회의")).unwrap();
        assert_eq!(found.hits.len(), 1, "the hit fits once its fields are cut");
        let containers = a
            .containers(
                &Allow::All,
                &ContainersArgs {
                    source: None,
                    kind: None,
                    query: None,
                    limit: None,
                    cursor: None,
                },
            )
            .unwrap();
        assert_eq!(
            containers.containers[0]
                .name
                .as_ref()
                .unwrap()
                .chars()
                .count(),
            MAX_TEXT_CHARS
        );
    }

    #[test]
    fn long_bodies_are_cut_and_long_answers_lose_trailing_items_without_gaps() {
        let mut f = Fixture::new();
        let long = "가".repeat(MAX_TEXT_CHARS + 500);
        let items = (0..40)
            .map(|i| {
                item(
                    &format!("i{i:02}"),
                    FAMILY,
                    &format!("27T09:{i:02}"),
                    "x",
                    &format!("회의 {long}"),
                )
            })
            .collect();
        f.source("chat", "chat", items, &[]);
        let a = f.archive();
        let context = a
            .context(
                &Allow::All,
                &ContextArgs {
                    item_id: f.id("i00"),
                    before: Some(0),
                    after: Some(0),
                    thread: false,
                    offset: None,
                },
            )
            .unwrap();
        let line = &context.items[0];
        assert!(line.truncated);
        assert_eq!(line.text.chars().count(), MAX_TEXT_CHARS);

        let mut cursor = None;
        let mut read = vec![];
        let mut pages = 0;
        loop {
            let args = RangeArgs {
                container_id: f.container("family"),
                from: None,
                to: None,
                limit: Some(200),
                cursor,
            };
            let result = a.range(&Allow::All, &args).unwrap();
            let size = serde_json::to_string(&result).unwrap().chars().count();
            assert!(size <= MAX_RESPONSE_CHARS, "{size}");
            assert!(result.truncated || result.next_cursor.is_none());
            read.extend(f.names(result.items.iter().map(|l| l.item_id)));
            pages += 1;
            cursor = result.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(pages >= 2);
        assert_eq!(
            read,
            (0..40).map(|i| format!("i{i:02}")).collect::<Vec<_>>(),
            "no gap and no repeat"
        );

        let result = a
            .search(&Allow::All, &with("회의", json!({"limit": 50})))
            .unwrap();
        assert!(result.truncated);
        assert!(serde_json::to_string(&result).unwrap().chars().count() <= MAX_RESPONSE_CHARS);
    }

    /// Mails each alone in a thread of their own, as `(id, title, text)`.
    fn mails_of(mails: &[(&str, Option<&str>, &str)]) -> Fixture {
        let mut f = Fixture::new();
        let items = mails
            .iter()
            .map(|(id, title, text)| {
                let mut mail = item(id, (id, id), "27T09:00", "Kim", text);
                mail.title = title.map(str::to_string);
                mail
            })
            .collect();
        f.source("mail", "email", items, &[]);
        f
    }

    /// The JSON answer of `tool`, or the text of its error.
    fn answer(
        f: &Fixture,
        tool: Tool,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        f.archive()
            .call(&Allow::All, tool, args)
            .map(|(answer, _)| answer)
            .map_err(|error| error.to_string())
    }

    /// The characters `from..from + count` of `text`.
    fn chars_of(text: &str, from: usize, count: usize) -> String {
        text.chars().skip(from).take(count).collect()
    }

    /// The search line of the item `id`, as JSON.
    fn search_line(f: &Fixture, query: &str, id: &str) -> serde_json::Value {
        search_line_of(f, json!({"query": query}), id)
    }

    /// The line of the item `id` in the answer of `search` to `args`, as JSON.
    fn search_line_of(f: &Fixture, args: serde_json::Value, id: &str) -> serde_json::Value {
        let found = answer(f, Tool::Search, args).unwrap();
        found["hits"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|hit| hit["lines"].as_array().unwrap().clone())
            .find(|line| line["source_item_id"] == id)
            .unwrap_or_else(|| panic!("{id} is no line of {found}"))
    }

    #[test]
    fn r44_a_search_line_shows_where_a_long_text_matched() {
        // 20,000 characters with the term at 9,000; a title that matches over a text that does not.
        let text = format!(
            "{}분기실적 {}",
            "가나다라 ".repeat(1800),
            "마바사아 ".repeat(2199)
        );
        let plain = "가나다라 ".repeat(1000);
        let f = mails_of(&[
            ("deep", None, &text),
            ("titled", Some("분기실적 요약"), &plain),
        ]);

        let line = search_line(&f, "분기실적", "deep");
        let shown = line["text"].as_str().unwrap();
        let offset = line["text_offset"].as_u64().unwrap_or(0) as usize;
        assert!(shown.contains("분기실적"), "from {offset}");
        assert_eq!(shown, chars_of(&text, offset, MAX_TEXT_CHARS));
        assert_eq!(line["next_offset"], json!(offset + MAX_TEXT_CHARS));
        assert_eq!(line["text_chars"], json!(20_000));
        assert_eq!(
            (line["hit"].clone(), line["truncated"].clone()),
            (json!(true), json!(true))
        );
        let line = search_line(&f, "분기실적,", "deep");
        assert!(
            line["text"].as_str().unwrap().contains("분기실적"),
            "a term is found by its letters where its punctuation is not in the text"
        );

        let line = search_line(&f, "분기실적", "titled");
        assert_eq!(
            (
                line["text_offset"].clone(),
                line["next_offset"].clone(),
                line["text_chars"].clone()
            ),
            (json!(null), json!(MAX_TEXT_CHARS), json!(5000)),
            "a text without the term shows its start"
        );
        assert_eq!(line["text"], chars_of(&plain, 0, MAX_TEXT_CHARS));
    }

    #[test]
    fn r44_the_match_is_shown_behind_text_that_normalization_shortens_or_lengthens() {
        use unicode_normalization::UnicodeNormalization;

        // Decomposed Hangul takes 9 characters for 5 normalized ones; ㎞ takes 1 for 2 (km); a run of
        // one jamo is kept to two.
        let decomposed: String = "가나다라 ".nfd().collect::<String>().repeat(1200);
        let expanded = "㎞ ".repeat(4000);
        let plain = "가나다라 ".repeat(2000);
        let tail = "마바사아 ".repeat(1000);
        let f = mails_of(&[
            (
                "decomposed",
                None,
                &format!("{decomposed}ＵＳＢ케이블 {tail}"),
            ),
            ("expanded", None, &format!("{expanded}분기실적 {tail}")),
            ("jamo", None, &format!("{plain}웃겨ㅋㅋㅋㅋ진짜 {tail}")),
        ]);
        for (query, id, stored) in [
            ("usb케이블", "decomposed", "ＵＳＢ케이블"),
            ("분기실적", "expanded", "분기실적"),
            ("웃겨ㅋㅋ진짜", "jamo", "웃겨ㅋㅋㅋㅋ진짜"),
        ] {
            let line = search_line(&f, query, id);
            assert!(
                line["text"].as_str().unwrap().contains(stored),
                "{id}: from {}",
                line["text_offset"]
            );
        }
    }

    #[test]
    fn r44_the_match_is_shown_where_normalization_depends_on_the_characters_around_it() {
        // A capital sigma at the end of a word becomes a final sigma; a Bengali vowel sign written as
        // two characters composes into one.
        let filler = "가나다라 ".repeat(1800);
        let tail = "마바사아 ".repeat(1000);
        let f = mails_of(&[
            ("greek", None, &format!("{filler}ΟΔΟΣ {tail}")),
            (
                "bengali",
                None,
                &format!("{filler}\u{995}\u{9C7}\u{9BE}\u{9A8} {tail}"),
            ),
            ("digit", None, &format!("{filler}ΟΔΟΣ1 {tail}계약 {tail}")),
        ]);
        for (query, id, stored) in [
            ("οδος", "greek", "ΟΔΟΣ"),
            (
                "\u{995}\u{9CB}\u{9A8}",
                "bengali",
                "\u{995}\u{9C7}\u{9BE}\u{9A8}",
            ),
        ] {
            let line = search_line(&f, query, id);
            assert!(
                line["text"].as_str().unwrap().contains(stored),
                "{id}: from {}",
                line["text_offset"]
            );
        }
        // The index holds `οδος1`, so `οδοσ1` is no match there, and the line shows the term that is.
        let line = search_line_of(&f, json!({"query": "οδοσ1 계약", "mode": "any"}), "digit");
        assert!(
            line["text"].as_str().unwrap().contains("계약"),
            "digit: from {}",
            line["text_offset"]
        );
    }

    /// Bits of text that normalization shortens, lengthens, drops or changes by what stands next to
    /// them, and whitespace.
    fn awkward_bit() -> impl proptest::strategy::Strategy<Value = &'static str> {
        proptest::sample::select(vec![
            "가나다라",
            "\u{1100}\u{1161}\u{1102}\u{1161}",
            "\u{1100}\u{1161}\u{11A8}",
            "東京",
            "12",
            "ΟΔΟΣ",
            "ΣΑ",
            "\u{995}\u{9C7}\u{9BE}",
            "㎞",
            "ﬁ",
            "ㅋㅋㅋㅋ",
            "e\u{301}",
            "\u{200B}",
            "İ",
            "Ａ",
            "x",
            " ",
            "\n",
            "\u{3000}",
            "\u{A0}",
        ])
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        /// R44: whatever text stands around a term, its line starts 400 characters before it, or
        /// shows the last 4,000 characters, or the whole text.
        #[test]
        fn r44_a_term_behind_any_text_is_shown_from_400_characters_before_it(
            before in proptest::collection::vec(awkward_bit(), 0..2500),
            after in proptest::collection::vec(awkward_bit(), 0..2500),
        ) {
            let before = before.concat();
            let text = format!("{before}계약서{}", after.concat());
            let at = before.chars().count();
            let length = text.chars().count();
            let line = search_line(&mails_of(&[("m", None, &text)]), "계약서", "m");
            let start = if length > MAX_TEXT_CHARS {
                at.saturating_sub(LEAD_CHARS).min(length - MAX_TEXT_CHARS)
            } else {
                0
            };
            proptest::prop_assert_eq!(
                line["text_offset"].as_u64().unwrap_or(0),
                start as u64
            );
            proptest::prop_assert_eq!(
                line["text"].as_str().unwrap(),
                chars_of(&text, start, MAX_TEXT_CHARS)
            );
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        /// R44: the match is looked for in the text as the index normalizes it, made piece by piece.
        #[test]
        fn r44_the_pieces_of_a_text_normalize_as_the_whole_text(
            bits in proptest::collection::vec(awkward_bit(), 0..4000),
        ) {
            let text = bits.concat();
            proptest::prop_assert_eq!(normalized_in_pieces(&text).0, crate::text::normalize(&text));
        }
    }

    /// `text_offset`, `next_offset` and `text_chars` of a line, as JSON.
    fn offsets(line: &serde_json::Value) -> serde_json::Value {
        json!([line["text_offset"], line["next_offset"], line["text_chars"]])
    }

    #[test]
    fn r44_a_line_holds_4000_characters_and_the_4001st_is_read_on() {
        // The term ends a text of exactly 4,000 characters and one of 4,001, and starts a third.
        let fits = format!("{}분기실적", "가".repeat(MAX_TEXT_CHARS - 4));
        let over = format!("{}분기실적", "가".repeat(MAX_TEXT_CHARS - 3));
        let first = format!("분기실적 {}", "가나다라 ".repeat(2000));
        let f = mails_of(&[
            ("fits", None, &fits),
            ("over", None, &over),
            ("first", None, &first),
        ]);

        let line = search_line(&f, "분기실적", "fits");
        assert_eq!(
            (
                offsets(&line),
                line["truncated"].clone(),
                line["text"].clone()
            ),
            (json!([null, null, null]), json!(null), json!(fits))
        );
        let line = search_line(&f, "분기실적", "over");
        assert_eq!(offsets(&line), json!([1, null, 4001]), "the last 4,000");
        assert_eq!(line["text"], chars_of(&over, 1, MAX_TEXT_CHARS));
        let line = search_line(&f, "분기실적", "first");
        assert_eq!(
            offsets(&line),
            json!([null, 4000, 10_005]),
            "the first 4,000"
        );

        let read = |id: &str, offset: Option<u32>| {
            let mut args = json!({"item_id": f.id(id), "before": 0, "after": 0});
            if let Some(offset) = offset {
                args["offset"] = json!(offset);
            }
            answer(&f, Tool::Context, args)
        };
        let start = read("over", None).unwrap();
        assert_eq!(
            start,
            read("over", Some(0)).unwrap(),
            "offset 0 is the default"
        );
        assert_eq!(offsets(&start["items"][0]), json!([null, 4000, 4001]));
        let last = &read("over", Some(4000)).unwrap()["items"][0];
        assert_eq!(
            (offsets(last), last["text"].clone()),
            (json!([4000, null, 4001]), json!("적"))
        );
        assert!(
            read("over", Some(4001))
                .unwrap_err()
                .contains("4001 characters")
        );
        let whole = &read("fits", None).unwrap()["items"][0];
        assert_eq!(offsets(whole), json!([null, null, null]));
        assert!(
            read("fits", Some(4000))
                .unwrap_err()
                .contains("4000 characters")
        );
    }

    #[test]
    fn r44_lines_read_on_are_whole_characters_and_lose_none() {
        use unicode_normalization::UnicodeNormalization;

        // Characters of one to four bytes and decomposed syllables; the line at 8,000 starts inside
        // one.
        let text: String = "한글 e\u{301}a😀z ".nfd().collect::<String>().repeat(900);
        let f = mails_of(&[("m", None, &text)]);
        let mut pages = Vec::new();
        let mut offset = 0;
        loop {
            let context = answer(
                &f,
                Tool::Context,
                json!({"item_id": f.id("m"), "offset": offset}),
            )
            .unwrap();
            let line = context["items"][0].clone();
            pages.push(line["text"].as_str().unwrap().to_string());
            let Some(next) = line["next_offset"].as_u64() else {
                break;
            };
            assert_eq!(next, offset + MAX_TEXT_CHARS as u64);
            offset = next;
        }
        assert_eq!(pages.concat(), text);
        assert!(
            pages[..pages.len() - 1]
                .iter()
                .all(|page| page.chars().count() == MAX_TEXT_CHARS)
        );
        assert_eq!(pages.len(), text.chars().count().div_ceil(MAX_TEXT_CHARS));
    }

    #[test]
    fn r44_an_offset_does_not_tell_a_missing_deleted_or_hidden_item_apart() {
        let f = archive();
        let missing = |id: i64| format!("there is no item with id {id}");
        for (allow, id) in [
            (none(), 999_999),
            (none(), f.id("f6")),
            (none(), f.id("w2")),
            (Allow::All, f.id("f6")),
        ] {
            for offset in [json!(null), json!(0), json!(1), json!(u32::MAX)] {
                let error = f
                    .archive()
                    .call(
                        &allow,
                        Tool::Context,
                        json!({"item_id": id, "offset": offset}),
                    )
                    .unwrap_err()
                    .to_string();
                assert_eq!(error, missing(id), "{allow:?} {offset}");
            }
        }
    }

    #[test]
    fn r44_a_search_line_shows_the_earliest_term_of_any_mode_and_of_a_prefix() {
        let filler = |n| "가나다라 ".repeat(n);
        let text = format!(
            "{}계약서 {}분기실적 {}",
            filler(1500),
            filler(1000),
            filler(1000)
        );
        let contract = 7500;
        let quarter = contract + 4 + 5000;
        let f = mails_of(&[("m", None, &text)]);
        for (args, at, term) in [
            (
                json!({"query": "분기실적 계약서", "mode": "any"}),
                contract,
                "계약서",
            ),
            (
                json!({"query": "없는말 분기실적", "mode": "any"}),
                quarter,
                "분기실적",
            ),
            (json!({"query": "분기*"}), quarter, "분기실적"),
            (json!({"query": "약"}), contract + 1, "계약서"),
        ] {
            let line = search_line_of(&f, args.clone(), "m");
            assert_eq!(line["text_offset"], json!(at - LEAD_CHARS), "{args}");
            assert!(line["text"].as_str().unwrap().contains(term), "{args}");
        }
    }

    #[test]
    fn r44_a_match_deep_in_a_long_word_is_shown_from_400_characters_before_it() {
        // A word of 14,004 characters with no space, digit or syllable, and `kern` 7,000 characters
        // into it; `kern*` makes a hit of the word `kernel` after it.
        let unit = "Αβγδ\u{301}eﬁ";
        let word = format!("{}kern{}", unit.repeat(1000), unit.repeat(1000));
        let text = format!("{}{word} kernel 끝", "가나다라 ".repeat(200));
        let f = mails_of(&[("m", None, &text)]);
        let line = search_line(&f, "kern*", "m");
        let at = 1000 + unit.chars().count() * 1000;
        assert_eq!(line["text_offset"], json!(at - LEAD_CHARS));
        assert_eq!(
            line["text"],
            chars_of(&text, at - LEAD_CHARS, MAX_TEXT_CHARS)
        );
    }

    #[test]
    fn r44_range_pages_of_long_texts_say_where_each_line_reads_on() {
        let text = "가나다라 ".repeat(1000);
        let mut f = Fixture::new();
        let items = (0..30)
            .map(|i| {
                item(
                    &format!("m{i:02}"),
                    THREAD,
                    &format!("27T09:{i:02}"),
                    "Kim",
                    &text,
                )
            })
            .collect();
        f.source("mail", "email", items, &[]);
        let mut read = Vec::new();
        let mut cursor = json!(null);
        loop {
            let mut args = json!({"container_id": f.container("thread-1")});
            if !cursor.is_null() {
                args["cursor"] = cursor;
            }
            let page = answer(&f, Tool::Range, args).unwrap();
            assert!(page.to_string().chars().count() <= MAX_RESPONSE_CHARS);
            for line in page["items"].as_array().unwrap() {
                assert_eq!(offsets(line), json!([null, 4000, 5000]));
                read.push(line["source_item_id"].as_str().unwrap().to_string());
            }
            cursor = page["next_cursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        let all: Vec<String> = (0..30).map(|i| format!("m{i:02}")).collect();
        assert_eq!(read, all, "every item once, in order");
    }

    #[test]
    fn r44_context_reads_a_long_text_on_from_next_offset_without_gap_or_repeat() {
        let text: String = (0..1750).map(|i| format!("{i:04}가 ")).collect();
        let mut f = Fixture::new();
        let mut reply = item("b", THREAD, "27T09:10", "Lee", &text);
        reply.reply_to = Some("a".into());
        f.source(
            "mail",
            "email",
            vec![item("a", THREAD, "27T09:00", "Kim", &text), reply],
            &[],
        );

        let mut read = String::new();
        let mut offset = json!(null);
        let mut pages = 0;
        loop {
            let mut args = json!({"item_id": f.id("b"), "before": 1, "after": 0});
            if !offset.is_null() {
                args["offset"] = offset;
            }
            let context = answer(&f, Tool::Context, args).unwrap();
            let (before, line) = (&context["items"][0], &context["items"][1]);
            assert_eq!(
                (before["text_offset"].clone(), before["next_offset"].clone()),
                (json!(null), json!(MAX_TEXT_CHARS)),
                "the offset applies to the reference item only"
            );
            assert_eq!(
                line["text_offset"],
                if read.is_empty() {
                    json!(null)
                } else {
                    json!(read.chars().count())
                }
            );
            assert_eq!(line["text_chars"], json!(10_500));
            read.push_str(line["text"].as_str().unwrap());
            pages += 1;
            offset = line["next_offset"].clone();
            if offset.is_null() {
                break;
            }
        }
        assert_eq!((pages, read == text), (3, true), "no gap and no repeat");

        let thread = answer(
            &f,
            Tool::Context,
            json!({"item_id": f.id("b"), "thread": true, "offset": 8000}),
        )
        .unwrap();
        let offsets: Vec<serde_json::Value> = thread["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["text_offset"].clone())
            .collect();
        assert_eq!(offsets, [json!(null), json!(8000)]);

        let range = answer(
            &f,
            Tool::Range,
            json!({"container_id": f.container("thread-1")}),
        )
        .unwrap();
        let line = &range["items"][0];
        assert_eq!(
            (
                line["text_offset"].clone(),
                line["next_offset"].clone(),
                line["text_chars"].clone()
            ),
            (json!(null), json!(MAX_TEXT_CHARS), json!(10_500)),
            "range lines say where to read on with context"
        );
    }

    #[test]
    fn r44_a_short_text_has_no_offsets() {
        let f = mails_of(&[("short", None, "분기실적 짧은 메일")]);
        let line = search_line(&f, "분기실적", "short");
        for field in ["text_offset", "next_offset", "text_chars", "truncated"] {
            assert_eq!(line[field], json!(null), "{field}: {line}");
        }
    }

    #[test]
    fn r44_an_offset_outside_the_text_is_a_tool_error_that_gives_its_length() {
        let text = "가".repeat(5000);
        let mut f = mails_of(&[("long", None, &text)]);
        f.source(
            "hidden",
            "email",
            vec![item("h", ("h", "h"), "27T09:00", "Kim", &text)],
            &[("h", "corp")],
        );
        let id = f.id("long");
        let at = |offset: u32| answer(&f, Tool::Context, json!({"item_id": id, "offset": offset}));
        let last = at(4999).unwrap();
        assert_eq!(
            (
                last["items"][0]["text"].clone(),
                last["items"][0]["next_offset"].clone()
            ),
            (json!("가"), json!(null))
        );
        let past = at(5000).unwrap_err();
        assert!(
            past.contains("5000 characters") && past.contains("offset"),
            "{past}"
        );
        assert!(at(70_000).unwrap_err().contains("5000 characters"));
        assert!(answer(&f, Tool::Context, json!({"item_id": id, "offset": -1})).is_err());

        let hidden = f
            .archive()
            .call(
                &none(),
                Tool::Context,
                json!({"item_id": f.id("h"), "offset": 9_999}),
            )
            .unwrap_err()
            .to_string();
        assert_eq!(
            hidden,
            format!("there is no item with id {}", f.id("h")),
            "a hidden id looks missing"
        );
    }

    /// 150 items that say 예약, one a minute from 2026-11-27 00:00 KST, in the rooms r0, r1 and r2 in
    /// turn, every fifth by 김철수 and the others by 박부장. The first and the last 25 say more
    /// besides, so that BM25 ranks them below the 100 between. Among them in time, added after them:
    /// an item without the word, and three with it that a request finds only where it says so: a
    /// noise item, a deleted item and an item restricted `corp`.
    fn bookings() -> Fixture {
        let mut f = Fixture::new();
        let rooms = [("r0", "방0"), ("r1", "방1"), ("r2", "방2")];
        let mut items: Vec<NewItem> = (0..150)
            .map(|i| {
                let text = if (25..125).contains(&i) {
                    "예약".to_string()
                } else {
                    format!("예약 {}", "다른 이야기도 했다 ".repeat(10))
                };
                let sender = if i % 5 == 0 { "김철수" } else { "박부장" };
                let at = format!("27T{:02}:{:02}", i / 60, i % 60);
                item(&format!("b{i:03}"), rooms[i % 3], &at, sender, &text)
            })
            .collect();
        items.push(item("x1", rooms[0], "27T00:30", "박부장", "점심 메뉴"));
        let mut noise = item("x2", rooms[1], "27T01:00", "Lotto", "예약 당첨");
        noise.category = Some("noise/spam".into());
        items.push(noise);
        items.push(item("x3", rooms[2], "27T01:30", "박부장", "예약 취소"));
        items.push(item("x4", rooms[0], "27T02:00", "박부장", "예약 기밀"));
        f.source("chat-main", "chat", items, &[("x4", "corp")]);
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        assert!(tx.delete_item(chat, "x3", 0).unwrap());
        tx.commit().unwrap();
        f
    }

    /// The items that the answer `answer` marks with `hit`, each once.
    fn marked(answer: &serde_json::Value) -> usize {
        answer["hits"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|hit| hit["lines"].as_array().unwrap())
            .filter(|line| line["hit"] == json!(true))
            .map(|line| line["item_id"].as_i64().unwrap())
            .collect::<HashSet<_>>()
            .len()
    }

    /// The answer of `search` to `args` in a scope without clearances, whose count and page examine
    /// at most `bound` rows.
    fn within(f: &Fixture, args: serde_json::Value, bound: usize) -> serde_json::Value {
        let args: SearchArgs = serde_json::from_value(args).unwrap();
        let result = f.archive().search_within(&none(), &args, bound).unwrap();
        serde_json::to_value(result).unwrap()
    }

    #[test]
    fn r47_matches_counts_every_item_that_the_words_and_the_filters_select() {
        let f = bookings();
        let matches = |args| search_answer(&f, args).0["matches"].clone();
        let (all, _) = search_answer(&f, json!({"query": "예약", "limit": 50}));
        assert_eq!(
            all["matches"],
            json!({"total": 150}),
            "past the 100 candidates of the ranking"
        );
        assert!(marked(&all) < 150, "{all}");
        for (args, total) in [
            (json!({"query": "예약", "sender": "김철수"}), 30),
            (
                json!({"query": "예약", "container_id": f.container("r0")}),
                50,
            ),
            (
                json!({"query": "예약", "to": "2026-11-27T01:00:00+09:00"}),
                60,
            ),
            (json!({"query": "예약", "category": "noise"}), 1),
            (json!({"query": "예약 점심", "mode": "any"}), 151),
            (json!({"query": "예약 점심"}), 0),
            (json!({"query": "휴가"}), 0),
        ] {
            assert_eq!(matches(args.clone()), json!({"total": total}), "{args}");
        }
        assert_eq!(
            matches(json!({"query": "?! …"})),
            json!(null),
            "no word that the index searches"
        );
        let (everything, _) = f
            .archive()
            .call(&Allow::All, Tool::Search, json!({"query": "예약"}))
            .unwrap();
        assert_eq!(
            everything["matches"],
            json!({"total": 151}),
            "a scope that sees the restricted item"
        );
    }

    #[test]
    fn r47_a_count_that_stops_at_its_bound_says_at_least_and_never_fewer_than_the_answer_marks() {
        let f = bookings();
        assert_eq!(
            within(&f, json!({"query": "예약", "limit": 1}), 150)["matches"],
            json!({"total": 150})
        );
        assert_eq!(
            within(&f, json!({"query": "예약", "limit": 1}), 149)["matches"],
            json!({"at_least": 149})
        );
        assert_eq!(
            within(
                &f,
                json!({"query": "예약", "limit": 1, "sender": "김철수"}),
                50
            )["matches"],
            json!({"total": 30}),
            "the rows of another sender do not count toward the bound"
        );
        let wide = within(&f, json!({"query": "예약", "limit": 50}), 40);
        assert!(marked(&wide) > 40, "{wide}");
        assert_eq!(wide["matches"], json!({"at_least": marked(&wide)}));
    }

    /// Every page of the read in time order that `args` starts, as answers, each page examining at
    /// most `bound` rows.
    fn pages(f: &Fixture, args: serde_json::Value, bound: usize) -> Vec<serde_json::Value> {
        let mut args = args;
        let mut pages = Vec::new();
        loop {
            let page = within(f, args.clone(), bound);
            let next = page["next_cursor"].clone();
            pages.push(page);
            if next.is_null() {
                return pages;
            }
            assert!(pages.len() < 500, "the read ends");
            args["cursor"] = next;
        }
    }

    /// The source item ids of the hits of `pages`, in order.
    fn listed(pages: &[serde_json::Value]) -> Vec<String> {
        pages
            .iter()
            .flat_map(|page| page["hits"].as_array().unwrap())
            .map(|hit| {
                hit["lines"][0]["source_item_id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// `b000` to `b149` of `bookings`, as `range` gives the indices.
    fn bookings_from(range: impl Iterator<Item = usize>) -> Vec<String> {
        range.map(|i| format!("b{i:03}")).collect()
    }

    #[test]
    fn r47_oldest_and_newest_reach_the_first_and_the_last_match_past_the_ranking() {
        let f = bookings();
        let (ranked, _) = search_answer(&f, json!({"query": "예약", "limit": 50}));
        let ranked = ranked.to_string();
        assert!(
            !ranked.contains("\"b000\"") || !ranked.contains("\"b149\""),
            "the ranking does not reach both"
        );
        for (order, first) in [("oldest", "b000"), ("newest", "b149")] {
            let (answer, count) =
                search_answer(&f, json!({"query": "예약", "order": order, "limit": 1}));
            assert_eq!(count, 1, "{order}");
            let hit = &answer["hits"][0];
            assert_eq!(
                (
                    answer["order"].clone(),
                    answer["semantic"].clone(),
                    answer["matches"].clone(),
                    hit["matched"].clone(),
                    hit["anchor_item_id"].clone(),
                    hit["lines"].as_array().unwrap().len(),
                    hit["lines"][0]["source_item_id"].clone(),
                    hit["lines"][0]["hit"].clone(),
                    hit["ts_start"].clone(),
                ),
                (
                    json!(order),
                    json!("disabled"),
                    json!({"total": 150}),
                    json!(["keyword"]),
                    json!(f.id(first)),
                    1,
                    json!(first),
                    json!(true),
                    hit["ts_end"].clone(),
                ),
                "{order}: {answer}"
            );
            assert!(answer["next_cursor"].is_string(), "{order}");
        }
        assert_eq!(
            search_answer(&f, json!({"query": "예약"})).0["order"],
            json!(null),
            "absent by relevance"
        );
    }

    #[test]
    fn r47_reading_on_with_next_cursor_gives_every_match_once_in_time_order() {
        let f = bookings();
        let oldest = pages(
            &f,
            json!({"query": "예약", "order": "oldest", "limit": 7}),
            search::MAX_EXAMINED,
        );
        assert_eq!(listed(&oldest), bookings_from(0..150));
        assert_eq!(oldest[0]["matches"], json!({"total": 150}));
        assert!(
            oldest[1..].iter().all(|page| page["matches"].is_null()),
            "a page read with a cursor carries no count"
        );
        assert!(oldest.iter().all(|page| page["order"] == json!("oldest")));
        let newest = pages(
            &f,
            json!({"query": "예약", "order": "newest", "limit": 50}),
            search::MAX_EXAMINED,
        );
        assert_eq!(listed(&newest), bookings_from((0..150).rev()));
        assert_eq!(
            newest.len(),
            3,
            "the last page holds the last match and says so"
        );
        let read_on = pages(
            &f,
            json!({"query": "예약", "order": "newest", "limit": 50}),
            search::MAX_EXAMINED,
        );
        let cursor = read_on[0]["next_cursor"].clone();
        assert_eq!(
            within(
                &f,
                json!({"query": "예약", "cursor": cursor}),
                search::MAX_EXAMINED
            )["order"],
            json!("newest"),
            "the cursor gives the order"
        );
    }

    #[test]
    fn r47_matches_equals_the_items_a_whole_read_returns() {
        let f = bookings();
        for request in [
            json!({"query": "예약"}),
            json!({"query": "예약", "sender": "김철수"}),
            json!({"query": "예약", "container_id": f.container("r1")}),
            json!({"query": "예약 점심", "mode": "any"}),
            json!({"query": "예약", "category": "noise"}),
            json!({"query": "예약", "from": "2026-11-27T00:45:00+09:00", "to": "2026-11-27T01:15:00+09:00"}),
        ] {
            let (ranked, _) = search_answer(&f, request.clone());
            let mut read = request.clone();
            read["order"] = json!("oldest");
            let items = listed(&pages(&f, read, search::MAX_EXAMINED));
            assert_eq!(
                ranked["matches"],
                json!({"total": items.len()}),
                "{request}"
            );
        }
    }

    #[test]
    fn r47_an_ingest_between_two_pages_repeats_and_skips_nothing_that_was_there() {
        let f = bookings();
        let first = within(
            &f,
            json!({"query": "예약", "order": "oldest", "limit": 50}),
            search::MAX_EXAMINED,
        );
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        for new in [
            item("n1", ("r0", "방0"), "27T00:10", "박부장", "예약 추가"),
            item("n2", ("r1", "방1"), "27T00:49", "박부장", "예약 같은 시각"),
            item("n3", ("r2", "방2"), "27T02:40", "박부장", "예약 나중"),
        ] {
            tx.upsert_item(chat, &new, 0, false).unwrap();
        }
        tx.commit().unwrap();
        let mut rest = json!({"query": "예약", "order": "oldest", "limit": 50});
        rest["cursor"] = first["next_cursor"].clone();
        let mut read = listed(&[first]);
        read.extend(listed(&pages(&f, rest, search::MAX_EXAMINED)));
        let mut expected = bookings_from(0..150);
        expected.insert(50, "n2".to_string());
        expected.push("n3".to_string());
        assert_eq!(
            read, expected,
            "an item before the cursor is not read; one at its time and one after it are"
        );
    }

    #[test]
    fn r47_an_ingest_between_two_pages_newest_first_repeats_and_skips_nothing_that_was_there() {
        let f = bookings();
        let request = json!({"query": "예약", "order": "newest", "limit": 50});
        let first = within(&f, request.clone(), search::MAX_EXAMINED);
        assert_eq!(
            listed(std::slice::from_ref(&first)),
            bookings_from((100..150).rev())
        );
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        for new in [
            item("n1", ("r0", "방0"), "27T02:40", "박부장", "예약 나중"),
            item("n2", ("r1", "방1"), "27T01:40", "박부장", "예약 같은 시각"),
            item("n3", ("r2", "방2"), "27T00:10", "박부장", "예약 추가"),
        ] {
            tx.upsert_item(chat, &new, 0, false).unwrap();
        }
        tx.commit().unwrap();
        let mut rest = request;
        rest["cursor"] = first["next_cursor"].clone();
        let mut read = listed(&[first]);
        read.extend(listed(&pages(&f, rest, search::MAX_EXAMINED)));
        let mut expected = bookings_from((0..150).rev());
        let b010 = expected.iter().position(|id| id == "b010").unwrap();
        expected.insert(b010, "n3".to_string());
        assert_eq!(
            read, expected,
            "newer than the cursor, or at its time with a later id, is behind the read; older is read in its place"
        );
    }

    #[test]
    fn r47_a_page_that_stops_at_its_bound_reads_on_and_the_read_still_returns_every_match_once() {
        let f = bookings();
        let request = json!({"query": "예약", "sender": "김철수", "order": "oldest", "limit": 50});
        let read = pages(&f, request.clone(), 3);
        assert_eq!(listed(&read), bookings_from((0..150).step_by(5)));
        assert_eq!(read[0]["matches"], json!({"at_least": 3}));
        let sizes: Vec<usize> = read
            .iter()
            .map(|page| page["hits"].as_array().unwrap().len())
            .collect();
        assert_eq!(sizes, [3; 10], "three rows a page");
        let mut newest = request;
        newest["order"] = json!("newest");
        assert_eq!(
            listed(&pages(&f, newest, 3)),
            bookings_from((0..150).step_by(5).rev())
        );
        // No item is in a folder, so the check of each row refuses every row a page examines.
        let empty = pages(
            &f,
            json!({"query": "예약", "folder": "sent", "order": "oldest", "limit": 50}),
            3,
        );
        assert_eq!(empty.len(), 50);
        assert!(
            empty[2]["hits"] == json!([])
                && empty[2]["next_cursor"].is_string()
                && empty[2]["would_match"].is_null(),
            "an empty page that reads on says nothing would match: {}",
            empty[2]
        );
    }

    #[test]
    fn r47_a_request_in_time_order_that_selects_nothing_says_what_would_match() {
        let f = bookings();
        let (answer, count) = search_answer(
            &f,
            json!({"query": "예약", "sender": "김철수", "from": "2026-11-28", "order": "newest"}),
        );
        assert_eq!(count, 0);
        assert_eq!(
            answer,
            json!({
                "semantic": "disabled",
                "order": "newest",
                "hits": [],
                "matches": {"total": 0},
                "would_match": [{"without": ["from"]}]
            })
        );
    }

    #[test]
    fn r47_a_cursor_that_does_not_fit_the_request_is_a_tool_error() {
        let f = bookings();
        let first = search_answer(&f, json!({"query": "예약", "order": "oldest"})).0;
        let oldest = first["next_cursor"].as_str().unwrap().to_string();
        let range_cursor = answer(
            &f,
            Tool::Range,
            json!({"container_id": f.container("r0"), "limit": 1}),
        )
        .unwrap()["next_cursor"]
            .clone();
        let foreign = "the cursor is not one that this tool returned";
        let contradicts =
            "the cursor reads on in order oldest: pass order oldest or leave order out";
        for (args, message) in [
            (json!({"query": "예약", "cursor": range_cursor}), foreign),
            (json!({"query": "예약", "cursor": "garbage"}), foreign),
            (
                json!({"query": "예약", "order": "oldest", "cursor": "c:1:2"}),
                foreign,
            ),
            (
                json!({"query": "예약", "order": "relevance", "cursor": oldest}),
                contradicts,
            ),
            (
                json!({"query": "예약", "order": "newest", "cursor": oldest}),
                contradicts,
            ),
        ] {
            assert_eq!(
                answer(&f, Tool::Search, args.clone()),
                Err(message.to_string()),
                "{args}"
            );
        }
        let range_cursor =
            search_answer(&f, json!({"query": "예약", "order": "newest"})).0["next_cursor"].clone();
        assert_eq!(
            answer(
                &f,
                Tool::Range,
                json!({"container_id": f.container("r0"), "cursor": range_cursor})
            ),
            Err(foreign.to_string()),
            "range refuses the cursor of search"
        );
    }

    #[test]
    fn r47_a_cursor_passed_with_other_arguments_reads_on_from_its_place_under_them() {
        let f = bookings();
        let first = search_answer(&f, json!({"query": "예약", "order": "oldest", "limit": 50})).0;
        let cursor = first["next_cursor"].clone();
        assert_eq!(listed(&[first]).last().unwrap(), "b049");
        let by_kim = bookings_from((50..150).step_by(5));
        for (args, expected) in [
            (json!({"query": "예약", "sender": "김철수"}), by_kim.clone()),
            (json!({"sender": "김철수"}), by_kim),
            (
                json!({"query": "예약", "container_id": f.container("r0")}),
                bookings_from((51..150).step_by(3)),
            ),
        ] {
            let mut args = args;
            args["cursor"] = cursor.clone();
            let read = pages(&f, args.clone(), 3);
            assert_eq!(listed(&read), expected, "{args}");
            assert!(
                read.iter().all(|page| page["order"] == json!("oldest")
                    && page["matches"].is_null()
                    && page["would_match"].is_null()),
                "{args}"
            );
        }
        assert_eq!(
            search_answer(&f, json!({"query": "메뉴", "cursor": cursor})).0,
            json!({"semantic": "disabled", "order": "oldest", "hits": []}),
            "the one item that says it comes before the place"
        );
    }

    #[test]
    fn two_equal_requests_give_byte_equal_answers() {
        let f = bookings();
        let second_page = {
            let first =
                search_answer(&f, json!({"query": "예약", "order": "newest", "limit": 7})).0;
            json!({"query": "예약", "limit": 7, "cursor": first["next_cursor"]})
        };
        for args in [
            json!({"query": "예약"}),
            json!({"query": "예약 점심", "mode": "any", "limit": 20}),
            json!({"query": "예약", "order": "oldest", "limit": 7}),
            second_page,
            json!({"query": "예약", "sender": "김철수", "order": "newest"}),
            json!({"sender": "김철수", "from": "2026-11-27"}),
            json!({"query": "예약 휴가", "sender": "김철수"}),
            json!({"sender": "김철수", "container_id": f.container("r0"), "from": "2026-11-28"}),
        ] {
            let call = || {
                let (answer, count) = search_answer(&f, args.clone());
                (answer.to_string(), count)
            };
            assert_eq!(call(), call(), "{args}");
        }
    }

    #[test]
    fn r47_r44_a_long_text_found_in_time_order_shows_the_part_that_matched() {
        let text = format!(
            "{}분기실적 {}",
            "가나다라 ".repeat(1800),
            "마바사아 ".repeat(2199)
        );
        let f = mails_of(&[("deep", None, &text)]);
        let line = search_line_of(&f, json!({"query": "분기실적", "order": "oldest"}), "deep");
        let offset = line["text_offset"].as_u64().unwrap() as usize;
        assert_eq!(line["text"], chars_of(&text, offset, MAX_TEXT_CHARS));
        assert!(
            line["text"].as_str().unwrap().contains("분기실적"),
            "from {offset}"
        );
    }

    /// Visible items v0 to v9, two rooms in turn, one every six minutes from 09:00, each saying 예약,
    /// the even ones by 김철수 in INBOX and the odd ones by 박부장 in Sent; with `hidden`, after them,
    /// items that say it too between them in time, which a scope without clearances does not see:
    /// restricted `corp`, of a source restricted `hr` by its configuration, of a source gone from the
    /// configuration, and deleted.
    fn interleaved(hidden: bool) -> Fixture {
        let mut f = Fixture::new();
        let rooms = [("r0", "방0"), ("r1", "방1")];
        let visible: Vec<NewItem> = (0..10)
            .map(|i| {
                let (sender, folder) = if i % 2 == 0 {
                    ("김철수", "INBOX")
                } else {
                    ("박부장", "Sent")
                };
                let mut visible = item(
                    &format!("v{i}"),
                    rooms[i % 2],
                    &format!("27T09:{:02}", i * 6),
                    sender,
                    "예약 확인",
                );
                visible.folder = Some(folder.into());
                visible
            })
            .collect();
        if !hidden {
            f.source("chat-main", "chat", visible, &[]);
            return f;
        }
        let hidden_at = |id: &str, at: &str| item(id, rooms[0], at, "김철수", "예약 기밀");
        let mut items = visible;
        items.extend([
            hidden_at("h1", "27T09:03"),
            hidden_at("h2", "27T09:09"),
            hidden_at("h3", "27T09:15"),
        ]);
        f.source(
            "chat-main",
            "chat",
            items,
            &[("h1", "corp"), ("h2", "corp"), ("h3", "corp")],
        );
        f.source(
            "secret",
            "chat",
            vec![hidden_at("h4", "27T09:21"), hidden_at("h5", "27T09:27")],
            &[],
        );
        f.configure("secret", &["hr"]);
        f.source("gone", "chat", vec![hidden_at("h6", "27T09:33")], &[]);
        f.configured.retain(|source| source.name != "gone");
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        tx.upsert_item(chat, &hidden_at("h7", "27T09:39"), 0, false)
            .unwrap();
        assert!(tx.delete_item(chat, "h7", 0).unwrap());
        tx.commit().unwrap();
        f
    }

    #[test]
    fn r47_r26_hidden_items_between_the_matches_change_no_page_cursor_or_count() {
        let (seen, unseen) = (interleaved(false), interleaved(true));
        for request in [
            json!({"query": "예약", "order": "oldest", "limit": 2}),
            json!({"query": "예약", "order": "newest", "limit": 4}),
            json!({"query": "예약 기밀", "mode": "any", "order": "oldest", "limit": 3}),
            json!({"query": "예약", "sender": "김철수", "order": "oldest", "limit": 1}),
            json!({"query": "예약", "sender": "김철수", "order": "newest"}),
            json!({"sender": "김철수", "order": "oldest", "limit": 1}),
            json!({"sender": "김철수"}),
            json!({"from": "2026-11-27", "limit": 4}),
            json!({"container_id": seen.container("r0"), "order": "oldest", "limit": 2}),
        ] {
            let expected = pages(&seen, request.clone(), 3);
            assert_eq!(pages(&unseen, request.clone(), 3), expected, "{request}");
            assert_eq!(
                listed(&expected).len(),
                if request.get("sender").is_some() || request.get("container_id").is_some() {
                    5
                } else {
                    10
                },
                "{request}"
            );
        }
        assert_eq!(
            within(&unseen, json!({"query": "기밀"}), 3),
            within(&seen, json!({"query": "기밀"}), 3)
        );
    }

    #[test]
    fn r48_r26_a_listing_probes_would_match_within_the_bound_of_a_page_on_visible_items_alone() {
        let (seen, unseen) = (interleaved(false), interleaved(true));
        // Oldest first without from, the first item in Sent, v1, is the second visible row, after v0
        // in INBOX and, in the other archive, after hidden items between them.
        let request =
            json!({"folder": "sent", "order": "oldest", "from": "2026-11-27T10:00:00+09:00"});
        let nothing = json!({
            "semantic": "disabled",
            "order": "oldest",
            "hits": [],
            "matches": {"total": 0}
        });
        let mut found = nothing.clone();
        found["would_match"] = json!([{"without": ["from"]}]);
        for (bound, expected) in [(1, nothing), (2, found)] {
            assert_eq!(within(&seen, request.clone(), bound), expected, "{bound}");
            assert_eq!(within(&unseen, request.clone(), bound), expected, "{bound}");
        }
    }

    #[test]
    fn r47_r34_an_address_in_recipient_lists_alike_whether_a_mail_went_to_it_where_addresses_are_not_shown()
     {
        let f = mails();
        let answer = |recipient: &str| {
            Archive {
                addresses: false,
                ..f.archive()
            }
            .call(
                &none(),
                Tool::Search,
                json!({"query": "회의", "recipient": recipient, "order": "oldest"}),
            )
            .unwrap()
            .0
        };
        assert_eq!(answer("kim@corp.example"), answer("nobody@corp.example"));
        assert_eq!(answer("kim@corp.example")["hits"], json!([]));
        let listing = |recipient: &str| {
            Archive {
                addresses: false,
                ..f.archive()
            }
            .call(
                &none(),
                Tool::Search,
                json!({"recipient": recipient, "from": "2026-11-27"}),
            )
            .unwrap()
            .0
        };
        assert_eq!(
            listing("kim@corp.example"),
            listing("nobody@corp.example"),
            "a listing"
        );
        assert_eq!(
            listing("nobody@corp.example"),
            json!({
                "semantic": "disabled",
                "order": "newest",
                "hits": [],
                "matches": {"total": 0},
                "would_match": [{"without": ["recipient"]}]
            })
        );
    }

    /// 정하은's items in the rooms team and family on 11-27 and one on 11-28, with others' items between
    /// them, and of hers on 11-27 a noise item and a deleted item.
    fn people() -> Fixture {
        let mut f = Fixture::new();
        let team = ("team", "팀방");
        let mut spam = item("p7", team, "27T10:00", "정하은", "경품 당첨 안내");
        spam.category = Some("noise/spam".into());
        f.source(
            "chat-main",
            "chat",
            vec![
                item("p1", team, "27T09:00", "정하은", "다음 주 연차 쓰겠습니다"),
                item("p2", FAMILY, "27T09:05", "엄마", "저녁 먹자"),
                item("p3", FAMILY, "27T09:10", "정하은", "네 갈게요"),
                item("p4", team, "27T09:20", "박부장", "회식 장소 정했습니다"),
                spam,
                item("p8", FAMILY, "27T11:00", "정하은", "지울 메시지"),
                item("p5", team, "27T18:00", "정하은", "회식 어디예요"),
                item("p6", team, "28T09:00", "정하은", "출근했습니다"),
            ],
            &[],
        );
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        assert!(tx.delete_item(chat, "p8", 0).unwrap());
        tx.commit().unwrap();
        f
    }

    #[test]
    fn r48_a_request_without_a_query_lists_what_the_filters_select_in_time_order() {
        let f = people();
        let her_day = json!({"sender": "정하은", "from": "2026-11-27", "to": "2026-11-27"});
        let (newest, count) = search_answer(&f, her_day.clone());
        assert_eq!(count, 3);
        assert_eq!(
            listed(std::slice::from_ref(&newest)),
            ["p5", "p3", "p1"],
            "newest first by default, across rooms"
        );
        assert_eq!(
            (
                newest["order"].clone(),
                newest["matches"].clone(),
                newest["semantic"].clone(),
                newest["next_cursor"].clone()
            ),
            (
                json!("newest"),
                json!({"total": 3}),
                json!("disabled"),
                json!(null)
            )
        );
        let hit = &newest["hits"][0];
        assert_eq!(
            (
                hit["matched"].clone(),
                hit["anchor_item_id"].clone(),
                hit["lines"][0]["hit"].clone()
            ),
            (json!([]), json!(f.id("p5")), json!(null)),
            "nothing was searched by word"
        );
        let mut oldest = her_day;
        oldest["order"] = json!("oldest");
        assert_eq!(listed(&[search_answer(&f, oldest).0]), ["p1", "p3", "p5"]);
        for (args, expected) in [
            (json!({"sender": "정하은", "category": "noise"}), vec!["p7"]),
            (
                json!({"container_id": f.container("family")}),
                vec!["p3", "p2"],
            ),
            (json!({"from": "2026-11-28"}), vec!["p6"]),
            (json!({"query": " ", "sender": "엄마"}), vec!["p2"]),
            (json!({"sender": "정하은", "limit": 2}), vec!["p6", "p5"]),
        ] {
            assert_eq!(
                listed(&[search_answer(&f, args.clone()).0]),
                expected,
                "{args}"
            );
        }
        assert_eq!(
            within(&f, json!({"sender": "정하은"}), 2)["matches"],
            json!({"at_least": 2}),
            "no fewer than the hits of the page, which a listing does not mark"
        );
        let (first, _) = search_answer(&f, json!({"sender": "정하은", "limit": 2}));
        let mut rest = json!({"sender": "정하은", "limit": 2});
        rest["cursor"] = first["next_cursor"].clone();
        assert_eq!(listed(&[search_answer(&f, rest).0]), ["p3", "p1"]);
    }

    #[test]
    fn r48_r45_a_listing_by_a_sender_names_the_single_changes_that_find_items() {
        let f = people();
        assert_eq!(
            search_answer(&f, json!({"sender": "정하은", "folder": "sent"})).0["would_match"],
            json!([{"without": ["folder"]}])
        );
        assert_eq!(
            search_answer(
                &f,
                json!({"sender": "엄마", "from": "2026-11-28", "folder": "sent"})
            )
            .0,
            json!({
                "semantic": "disabled",
                "order": "newest",
                "hits": [],
                "matches": {"total": 0}
            }),
            "no single change matches, and no combined change is offered"
        );
    }

    /// 김철수 and 김영희, who share a family name, and 박부장 in two rooms on 11-27, 정하은 on 11-28
    /// under a name stored decomposed, and Kim Minsu; besides them a sender whose one item a scope
    /// without clearances does not see, one whose one item is deleted, and one who sent only noise.
    fn team() -> Fixture {
        use unicode_normalization::UnicodeNormalization;

        let mut f = Fixture::new();
        let team = ("team", "팀방");
        let decomposed: String = "정하은".nfd().collect();
        let mut spam = item("n1", team, "27T09:50", "Lotto", "회의 경품 당첨");
        spam.category = Some("noise/spam".into());
        f.source(
            "chat-main",
            "chat",
            vec![
                item("s1", team, "27T09:00", "김철수", "회의 자료 공유합니다"),
                item("s2", FAMILY, "27T09:05", "김영희", "저녁 회의 몇 시"),
                item("s3", team, "27T09:10", "박부장", "회의 준비"),
                item("s4", FAMILY, "27T09:20", "김철수", "회의 끝"),
                item("h1", team, "27T09:30", "기밀요원", "회의 기밀"),
                item("d1", team, "27T09:40", "퇴사자", "회의 불참"),
                spam,
                item("s5", team, "27T10:00", "김영희", "회의록 올렸어요"),
                item("s6", FAMILY, "28T09:00", &decomposed, "회의 공지"),
                item("s7", team, "28T09:30", "Kim Minsu", "회의 일정 확인"),
            ],
            &[("h1", "corp")],
        );
        let chat = f.store.source("chat-main").unwrap().unwrap().id;
        let tx = f.store.begin().unwrap();
        assert!(tx.delete_item(chat, "d1", 0).unwrap());
        tx.commit().unwrap();
        f
    }

    /// `request` with `sender` set to `sender`.
    fn by(request: &serde_json::Value, sender: &str) -> serde_json::Value {
        let mut args = request.clone();
        args["sender"] = json!(sender);
        args
    }

    #[test]
    fn r45_r26_a_sender_that_no_visible_name_holds_is_a_tool_error_alike_for_hidden_deleted_and_missing_senders()
     {
        let f = team();
        let requests = [
            json!({}),
            json!({"query": "회의"}),
            json!({"from": "2026-11-27", "to": "2026-11-27"}),
            json!({"query": "회의", "from": "2026-11-27", "to": "2026-11-27"}),
            json!({"query": "회의", "order": "oldest"}),
            json!({"order": "oldest", "from": "2026-11-27"}),
            json!({"query": "회의 기밀", "mode": "any", "order": "newest", "to": "2026-11-28"}),
        ];
        let expected = r#"there is no sender whose name holds "N"; sender matches a part of the name as the lines of hits show it"#;
        for request in &requests {
            for sender in ["아무개", "기밀요원", "퇴사자", "요원", "김철수씨"] {
                let error = not_found(&f, &none(), Tool::Search, by(request, sender))
                    .replace(&format!("{sender:?}"), "\"N\"");
                assert_eq!(error, expected, "{sender}: {request}");
            }
        }
        assert_eq!(
            not_found(&f, &none(), Tool::Search, json!({"sender": "요원"})),
            r#"there is no sender whose name holds "요원"; sender matches a part of the name as the lines of hits show it"#,
            "the error names no sender"
        );
        let (seen, _) = f
            .archive()
            .call(&Allow::All, Tool::Search, json!({"sender": "요원"}))
            .unwrap();
        assert_eq!(listed(&[seen]), ["h1"], "a scope that sees the item");
        assert_eq!(
            search_answer(&f, json!({"sender": "Lotto"})).0["would_match"],
            json!([{"category": "noise"}]),
            "a sender of noise alone is a sender; leaving the sender out alone is refused"
        );
    }

    #[test]
    fn r48_r45_a_sender_who_sent_nothing_in_the_span_names_the_changes_and_each_finds_items() {
        let f = team();
        for (args, expected) in [
            (
                json!({"sender": "김영희", "from": "2026-11-28"}),
                json!([{"without": ["sender"]}, {"without": ["from"]}]),
            ),
            (
                json!({"query": "회의", "sender": "김영희", "to": "2026-11-27T09:00:00+09:00"}),
                json!([{"without": ["to"]}]),
            ),
            (
                json!({"query": "회의", "sender": "박부장", "order": "oldest", "from": "2026-11-28"}),
                json!([{"without": ["sender"]}, {"without": ["from"]}]),
            ),
        ] {
            let (answer, count) = search_answer(&f, args.clone());
            assert_eq!(
                (count, answer["would_match"].clone()),
                (0, expected),
                "{args}"
            );
            for change in answer["would_match"].as_array().unwrap() {
                let mut changed = args.clone();
                for without in change["without"].as_array().unwrap() {
                    changed
                        .as_object_mut()
                        .unwrap()
                        .remove(without.as_str().unwrap());
                }
                let (_, count) = search_answer(&f, changed.clone());
                assert!(count > 0, "{args} changed by {change}: {changed}");
            }
        }
    }

    /// 60 items that say 예약, one a minute from 2026-11-27 09:00 KST in two rooms in turn: 엄마's
    /// at 09:05, 09:25 and 09:45, and 박부장's in between.
    fn mostly_one_sender() -> Fixture {
        let mut f = Fixture::new();
        let items = (0..60)
            .map(|i| {
                let sender = if i % 20 == 5 { "엄마" } else { "박부장" };
                let room = [FAMILY, WORK][i % 2];
                item(
                    &format!("o{i:02}"),
                    room,
                    &format!("27T09:{i:02}"),
                    sender,
                    "예약",
                )
            })
            .collect();
        f.source("chat-main", "chat", items, &[]);
        f
    }

    #[test]
    fn r47_r48_the_items_of_another_sender_do_not_count_toward_the_bound_of_a_page_or_a_count() {
        let f = mostly_one_sender();
        for (args, expected) in [
            (
                json!({"sender": "엄마", "order": "oldest"}),
                ["o05", "o25", "o45"],
            ),
            (json!({"sender": "엄마"}), ["o45", "o25", "o05"]),
            (
                json!({"query": "예약", "sender": "엄마", "order": "oldest"}),
                ["o05", "o25", "o45"],
            ),
        ] {
            let page = within(&f, args.clone(), 3);
            assert_eq!(listed(std::slice::from_ref(&page)), expected, "{args}");
            assert_eq!(
                (page["matches"].clone(), page["next_cursor"].clone()),
                (json!({"total": 3}), json!(null)),
                "{args}: {page}"
            );
        }
        assert_eq!(
            within(&f, json!({"query": "예약", "sender": "엄마"}), 3)["matches"],
            json!({"total": 3}),
            "by relevance"
        );
    }

    #[test]
    fn r7_a_sender_that_two_names_hold_selects_the_items_of_both_across_containers() {
        let f = team();
        assert_eq!(
            listed(&[search_answer(&f, json!({"sender": "김"})).0]),
            ["s5", "s4", "s2", "s1"]
        );
        assert_eq!(
            listed(&[search_answer(
                &f,
                json!({"query": "회의", "sender": "김", "order": "oldest"})
            )
            .0]),
            ["s1", "s2", "s4", "s5"]
        );
        assert_eq!(
            found(&f, &none(), &with("회의", json!({"sender": "김"}))),
            ["s1", "s2", "s4", "s5"]
        );
    }

    #[test]
    fn r7_r45_a_sender_name_with_quotes_backslashes_control_characters_or_astral_characters_is_found()
     {
        // The id of each sender's item, the name, and a part of it that holds the character.
        let senders = [
            ("q1", "\"Q\" Kim", "\"Q\""),
            ("b1", "Back\\slash", "k\\s"),
            ("c1", "Bell\u{7}Ring", "l\u{7}R"),
            ("n1", "Nul\u{0}Byte", "l\u{0}B"),
            ("x1", "𠮷田 Kenji", "𠮷"),
            ("e1", "🦊여우", "🦊"),
        ];
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            senders
                .iter()
                .enumerate()
                .map(|(i, (id, name, _))| {
                    item(id, FAMILY, &format!("27T09:0{i}"), name, "회의 자료")
                })
                .collect(),
            &[],
        );
        for (id, name, part) in senders {
            assert_eq!(
                listed(&[search_answer(&f, json!({"sender": part})).0]),
                [id],
                "{name:?}"
            );
            assert_eq!(
                hit_ids(&f, &none(), json!({"query": "회의", "sender": name})),
                [id],
                "{name:?}"
            );
        }
        let words = "\"Q\" Back\\slash Bell\u{7}Ring Nul\u{0}Byte 𠮷田 🦊여우";
        assert_eq!(
            search_answer(&f, json!({"query": words, "mode": "any"})).0["words_in_sender_names"],
            json!(
                words
                    .split(' ')
                    .zip(senders)
                    .map(|(word, (_, name, _))| json!({"word": word, "names": [name]}))
                    .collect::<Vec<_>>()
            )
        );
    }

    #[test]
    fn r7_the_case_width_and_form_of_a_sender_do_not_change_the_answer() {
        use unicode_normalization::UnicodeNormalization;

        let f = team();
        let decomposed: String = "하은".nfd().collect();
        for (written, variants) in [
            ("kim", vec!["KIM", "Kim", "ｋｉｍ", "ＫＩＭ"]),
            ("하은", vec![decomposed.as_str()]),
        ] {
            for request in [
                json!({}),
                json!({"query": "회의"}),
                json!({"query": "회의", "order": "newest"}),
            ] {
                let (expected, count) = search_answer(&f, by(&request, written));
                assert!(count > 0, "{written}: {request}");
                for variant in &variants {
                    assert_eq!(
                        search_answer(&f, by(&request, variant)).0,
                        expected,
                        "{variant}: {request}"
                    );
                }
            }
        }
    }

    #[test]
    fn r7_spaces_around_a_sender_do_not_change_the_answer() {
        let mut f = Fixture::new();
        f.source(
            "chat-main",
            "chat",
            vec![
                item("p1", FAMILY, "27T09:00", "박서연", "회의 자료"),
                item("p2", FAMILY, "27T09:10", "박서연", "회의 일정"),
                item("t1", WORK, "27T09:20", "팀장 서연", "회의 준비"),
                item("k1", WORK, "27T09:30", "김철수", "회의 끝"),
            ],
            &[],
        );
        for request in [
            json!({}),
            json!({"query": "회의"}),
            json!({"query": "회의", "order": "oldest"}),
        ] {
            let (expected, _) = search_answer(&f, by(&request, "서연"));
            assert_eq!(
                expected["matches"],
                json!({"total": 3}),
                "박서연 and 팀장 서연: {request}"
            );
            for spaced in [" 서연", "서연 ", "\u{3000}서연\t"] {
                assert_eq!(
                    search_answer(&f, by(&request, spaced)).0,
                    expected,
                    "{spaced:?}: {request}"
                );
            }
        }
    }

    #[test]
    fn r7_a_sender_without_a_part_of_a_name_is_a_bad_argument() {
        let f = team();
        for blank in ["", " ", "\u{3000}", "\u{200B}", " \u{200B} "] {
            for request in [
                json!({"query": "회의", "sender": blank}),
                json!({"query": "회의", "sender": blank, "order": "oldest"}),
                json!({"sender": blank}),
                json!({"sender": blank, "order": "oldest", "from": "2026-11-27"}),
            ] {
                match f.archive().call(&none(), Tool::Search, request.clone()) {
                    Err(QueryError::BadArgument(message)) => assert_eq!(
                        message,
                        format!(
                            "sender {blank:?} is blank; a sender needs a part of a name, as the lines of hits show it"
                        ),
                        "{request}"
                    ),
                    other => panic!("{request}: {other:?}"),
                }
            }
        }
    }

    /// The answer of `search` to `args` through `archive` in the scope `allow`, or its tool error.
    fn searched_in(
        archive: &Archive,
        allow: &Allow,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        archive
            .call(allow, Tool::Search, args)
            .map(|(answer, _)| answer)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn r7_r45_a_search_sees_the_senders_that_an_ingest_adds_and_a_delete_removes() {
        let scenario = |writer: &Store, reader: &Store| {
            let configured = [crate::config::tests::source("chat-main", &[])];
            let source = writer
                .create_source("chat-main", "chat", "fake", 0)
                .unwrap()
                .id;
            let write = |items: &[NewItem], deleted: &[&str]| {
                let tx = writer.begin().unwrap();
                for item in items {
                    tx.upsert_item(source, item, 0, false).unwrap();
                }
                for id in deleted {
                    assert!(tx.delete_item(source, id, 0).unwrap());
                }
                tx.commit().unwrap();
                index(writer, &FixedClock, &crate::pipeline::Job::cli()).unwrap();
            };
            let archive = Archive {
                store: reader,
                sources: &configured,
                tz: KST,
                semantic: None,
                addresses: true,
            };
            let search = |args: serde_json::Value| searched_in(&archive, &none(), args);
            let words = json!({"query": "회의 이서준", "mode": "any"});
            let nobody = Err(r#"there is no sender whose name holds "이서준"; sender matches a part of the name as the lines of hits show it"#.to_string());

            write(
                &[item("a1", FAMILY, "27T09:00", "김철수", "회의 자료")],
                &[],
            );
            assert_eq!(search(json!({"sender": "이서준"})), nobody);
            assert_eq!(
                search(words.clone()).unwrap()["words_in_sender_names"],
                json!(null)
            );

            write(
                &[item("b1", WORK, "27T10:00", "이서준", "회의 시간 바꿔요")],
                &[],
            );
            assert_eq!(
                listed(&[search(json!({"sender": "이서준"})).unwrap()]),
                ["b1"],
                "the sender of an item ingested since the last search"
            );
            assert_eq!(
                search(words.clone()).unwrap()["words_in_sender_names"],
                json!([{"word": "이서준", "names": ["이서준"]}])
            );

            write(&[], &["b1"]);
            assert_eq!(
                search(json!({"sender": "이서준"})),
                nobody,
                "the sender of the deleted last item"
            );
            assert_eq!(search(words).unwrap()["words_in_sender_names"], json!(null));
        };
        let one = Store::open_in_memory().unwrap();
        scenario(&one, &one);
        // The daemon reads on connections beside the one that writes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let writer = Store::open(&path).unwrap();
        scenario(&writer, &Store::open_read(&path).unwrap());
    }

    #[test]
    fn r26_a_scope_never_gets_the_sender_names_that_a_wider_scope_read() {
        let requests = [
            json!({"sender": "인사팀"}),
            json!({"sender": "협력사"}),
            json!({"sender": "기밀요원"}),
            json!({"query": "회의 인사팀 협력사 기밀요원", "mode": "any"}),
        ];
        // `hr` restricts a source by its configuration alone and leaves the mask that `none` blocks;
        // `corp` is a stored restriction and leaves the sources that `none` sees.
        for (fixture, wider) in [
            (archive as fn() -> Fixture, restrictions(&["hr"])),
            (archive, Allow::All),
            (team, restrictions(&["corp"])),
            (team, Allow::All),
        ] {
            let used = fixture();
            let used = used.archive();
            let fresh = fixture();
            let fresh = fresh.archive();
            assert_ne!(
                searched_in(&used, &wider, requests[3].clone()),
                searched_in(&fresh, &none(), requests[3].clone()),
                "the wider scope sees a sender that none does not"
            );
            for request in &requests {
                let _ = searched_in(&used, &wider, request.clone());
                assert_eq!(
                    searched_in(&used, &none(), request.clone()),
                    searched_in(&fresh, &none(), request.clone()),
                    "{request}"
                );
            }
        }
    }
}

#[cfg(test)]
mod hybrid_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::clock::Clock;
    use crate::config::{ChunkConfig, Config};
    use crate::embed::{EmbedError, Embedder, Endpoint};
    use crate::pipeline::embed::{EmbedOptions, embed};
    use crate::pipeline::index::index;
    use crate::search::vector::VectorIndex;
    use crate::store::NewItem;

    const KST: TimeZone = TimeZone::fixed(jiff::tz::offset(9));
    const DAY: i64 = 1_795_705_200_000;
    const HOUR: i64 = 3_600_000;

    const TOPICS: [&[&str]; 4] = [
        &["병원", "정형외과", "진료", "치과", "검진"],
        &["저녁", "점심", "식당", "밥"],
        &["회의", "미팅", "안건"],
        &["여행", "비행기", "숙소"],
    ];

    /// A vector per topic word found, plus a little noise from the text so that no two texts tie.
    fn topical(text: &str) -> Vec<f32> {
        let mut vector = vec![0.0f32; 12];
        for (topic, words) in TOPICS.iter().enumerate() {
            if words.iter().any(|word| text.contains(word)) {
                vector[topic] += 1.0;
            }
        }
        for (i, byte) in blake3::hash(text.as_bytes()).as_bytes()[..8]
            .iter()
            .enumerate()
        {
            vector[4 + i] = f32::from(*byte) / 2550.0;
        }
        vector
    }

    struct Topics;

    impl Endpoint for Topics {
        fn post(
            &self,
            inputs: &[String],
            _timeout: Duration,
        ) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
            Ok(inputs.iter().map(|input| topical(input)).collect())
        }
    }

    struct Source {
        embedder: Embedder,
        down: bool,
    }

    impl SemanticSource for Source {
        fn prepare(
            &self,
            store: &Store,
            query: &str,
        ) -> std::result::Result<(Vec<f32>, Arc<VectorIndex>), String> {
            if self.down {
                return Err("the endpoint did not answer".to_string());
            }
            let model = store
                .meta("embed.model_id")
                .map_err(|e| e.to_string())?
                .ok_or("no vectors yet")?;
            let index = VectorIndex::load(store, &model).map_err(|e| e.to_string())?;
            Ok((
                self.embedder
                    .embed_query(query)
                    .map_err(|e| e.to_string())?,
                Arc::new(index),
            ))
        }
    }

    struct Fixed;

    impl Clock for Fixed {
        fn now_ms(&self) -> i64 {
            DAY
        }
    }

    struct World {
        store: Store,
        config: Config,
        source: Source,
    }

    /// Items an hour apart, so that each is a chunk of its own, except `with_next`, which is a minute
    /// before the following item.
    fn world(items: &[(&str, &str, bool, bool)]) -> World {
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        let tx = store.begin().unwrap();
        let corp = tx.restriction_mask(&["corp".to_string()]).unwrap();
        let mut ts = DAY;
        for (id, text, restricted, with_next) in items {
            tx.upsert_item(
                source,
                &NewItem {
                    src_item_id: id.to_string(),
                    container_id: "room".into(),
                    container_name: Some("가족방".into()),
                    sender_id: None,
                    sender_name: "홍길동".into(),
                    ts_ms: ts,
                    seq: None,
                    title: None,
                    text: text.to_string(),
                    reply_to: None,
                    attachments: vec![],
                    extra: None,
                    recipients: vec![],
                    folder: None,
                    restriction_mask: if *restricted { corp } else { 0 },
                    category: None,
                },
                0,
                false,
            )
            .unwrap();
            ts += if *with_next { 60_000 } else { HOUR };
        }
        tx.commit().unwrap();
        let settings = crate::embed::tests::config("http://127.0.0.1:1/v1");
        let config = Config {
            file: None,
            data_dir: "/d".into(),
            db: "/d/a.db".into(),
            sources: vec![crate::config::tests::source("chat-main", &[])],
            schedules: vec![],
            mcp: Default::default(),
            audit: Default::default(),
            embed: Some(EmbedConfig {
                clearances: vec!["*".into()],
                ..settings.clone()
            }),
            chunk: ChunkConfig {
                session_gap: Duration::from_secs(1800),
                max_chars: 1200,
            },
        };
        index(&store, &Fixed, &crate::pipeline::Job::cli()).unwrap();
        let embedder = Embedder::new(Box::new(Topics), &settings);
        embed(
            &store,
            &config,
            &embedder,
            &Fixed,
            &KST,
            EmbedOptions::default(),
            &crate::pipeline::Job::cli(),
        )
        .unwrap();
        World {
            store,
            config,
            source: Source {
                embedder: Embedder::new(Box::new(Topics), &settings),
                down: false,
            },
        }
    }

    use crate::config::EmbedConfig;

    impl World {
        fn archive(&self) -> Archive<'_> {
            Archive {
                store: &self.store,
                sources: &self.config.sources,
                tz: KST,
                semantic: Some(&self.source),
                addresses: true,
            }
        }

        fn search(&self, allow: &Allow, args: serde_json::Value) -> SearchResult {
            self.archive()
                .search(allow, &serde_json::from_value(args).unwrap())
                .unwrap()
        }

        /// The answer of the `search` tool to `args` in a scope that sees everything.
        fn call(&self, args: serde_json::Value) -> serde_json::Value {
            self.archive()
                .call(&Allow::All, Tool::Search, args)
                .unwrap()
                .0
        }

        fn text(&self, id: i64) -> String {
            self.store
                .conn()
                .query_row("SELECT text FROM items WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .unwrap()
        }
    }

    fn plain(id: &str, text: &str) -> (String, String, bool, bool) {
        (id.to_string(), text.to_string(), false, false)
    }

    fn of(items: &[(String, String, bool, bool)]) -> Vec<(&str, &str, bool, bool)> {
        items
            .iter()
            .map(|(a, b, c, d)| (a.as_str(), b.as_str(), *c, *d))
            .collect()
    }

    #[test]
    fn r43_semantic_hits_meet_the_category_of_the_request() {
        let items = [
            plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
            plain("b", "주말에 저녁 같이 먹자"),
        ];
        let w = world(&of(&items));
        // Whether the chunk of `a` answers a search by meaning.
        let found = |category: Option<&str>| -> bool {
            let mut args = json!({"query": "병원 진료"});
            if let Some(category) = category {
                args["category"] = json!(category);
            }
            w.search(&Allow::All, args)
                .hits
                .iter()
                .any(|hit| w.text(hit.anchor_item_id) == items[0].1)
        };
        let set = |class: &str, name: &str| {
            w.store
                .conn()
                .execute(
                    "UPDATE items SET category = ?1, category_name = ?2 WHERE src_item_id = 'a'",
                    [class, name],
                )
                .unwrap();
        };
        assert!(found(None));
        assert!(found(Some("none")));
        assert!(!found(Some("auto")));

        set("auto", "calendar");
        assert!(found(None));
        assert!(found(Some("auto/calendar")));
        assert!(!found(Some("auto/ticket")));
        assert!(!found(Some("none")));

        // A chunk made before its item became noise is left out until it is chunked again.
        set("noise", "spam");
        assert!(!found(None));
        assert!(
            found(Some("noise")),
            "only a request that names noise sees it"
        );
    }

    #[test]
    fn r7_a_sender_that_two_names_hold_selects_the_chunks_of_both_and_no_other() {
        let items = [
            plain("a", "정형외과 예약함"),
            plain("b", "치과 다녀옴"),
            plain("c", "검진 결과 나옴"),
            plain("d", "저녁 뭐 먹지"),
        ];
        let w = world(&of(&items));
        w.store
            .conn()
            .execute_batch(
                "UPDATE items SET sender_name = '김철수' WHERE src_item_id = 'a';
                 UPDATE items SET sender_name = '김영희' WHERE src_item_id = 'b';
                 UPDATE items SET sender_name = '박부장' WHERE src_item_id = 'c';
                 UPDATE items SET sender_name = '이영희' WHERE src_item_id = 'd';",
            )
            .unwrap();
        // `진료` is in no text, so every hit is found by meaning.
        let found = |args: serde_json::Value| -> Vec<String> {
            let answer = w.call(args);
            assert_eq!(answer["semantic"], json!("ok"), "{answer}");
            let mut ids: Vec<String> = answer["hits"]
                .as_array()
                .unwrap()
                .iter()
                .inspect(|hit| assert_eq!(hit["matched"], json!(["semantic"]), "{hit}"))
                .flat_map(|hit| hit["lines"].as_array().unwrap().clone())
                .map(|line| line["source_item_id"].as_str().unwrap().to_string())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(found(json!({"query": "진료"})), ["a", "b", "c", "d"]);
        assert_eq!(found(json!({"query": "진료", "sender": "김"})), ["a", "b"]);
        assert_eq!(
            found(json!({"query": "진료", "sender": "영희"})),
            ["b", "d"]
        );
    }

    #[test]
    fn r33_semantic_hits_meet_the_recipient_and_folder_filters() {
        let items = [
            plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
            plain("b", "주말에 저녁 같이 먹자"),
        ];
        let w = world(&of(&items));
        w.store
            .conn()
            .execute_batch(
                "UPDATE items SET folder = 'Sent' WHERE src_item_id = 'a';
                 INSERT INTO item_recipients (item_id, pos, role, name)
                 SELECT id, 0, 'to', '엄마' FROM items WHERE src_item_id = 'a';",
            )
            .unwrap();
        let anchors = |args: serde_json::Value| -> Vec<String> {
            w.search(&Allow::All, args)
                .hits
                .iter()
                .map(|hit| w.text(hit.anchor_item_id))
                .collect()
        };
        assert_eq!(
            anchors(json!({"query": "병원 진료", "recipient": "엄마"})),
            ["아빠 정형외과 예약 화요일 4시로 바꿨어"]
        );
        assert!(anchors(json!({"query": "병원 진료", "recipient": "아빠"})).is_empty());
        assert!(anchors(json!({"query": "병원 진료", "folder": "inbox"})).is_empty());
    }

    #[test]
    fn r5_a_question_in_other_words_is_found_by_meaning() {
        let items = [
            plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
            plain("b", "주말에 저녁 같이 먹자"),
            plain("c", "여행 숙소 예약했어"),
        ];
        let w = world(&of(&items));
        let result = w.search(&Allow::All, json!({"query": "병원 진료"}));
        assert_eq!(result.semantic, Semantic::Ok);
        assert_eq!(
            w.text(result.hits[0].anchor_item_id),
            "아빠 정형외과 예약 화요일 4시로 바꿨어"
        );
        assert_eq!(
            result.hits[0].matched,
            [Matched::Semantic],
            "no word of the query is in it"
        );
        let keyword_only = w.search(
            &Allow::All,
            json!({"query": "병원 진료", "semantic": false}),
        );
        assert_eq!(
            (keyword_only.semantic, keyword_only.hits.len()),
            (Semantic::Disabled, 0)
        );
    }

    #[test]
    fn r45_a_hit_found_by_meaning_alone_comes_with_the_words_no_text_holds() {
        let items = [
            plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
            plain("b", "주말에 저녁 같이 먹자"),
        ];
        let w = world(&of(&items));
        let by_meaning = w.search(&Allow::All, json!({"query": "정형외과 병원 진료"}));
        assert_eq!(by_meaning.semantic, Semantic::Ok);
        assert!(
            !by_meaning.hits.is_empty()
                && by_meaning
                    .hits
                    .iter()
                    .all(|hit| hit.matched == [Matched::Semantic]),
            "{by_meaning:?}"
        );
        assert_eq!(by_meaning.words_in_no_text, ["병원", "진료"]);
        assert_eq!(
            by_meaning.would_match,
            [],
            "an answer with hits names no change"
        );
        let by_keyword = w.search(&Allow::All, json!({"query": "정형외과 예약"}));
        assert!(by_keyword.hits[0].matched.contains(&Matched::Keyword));
        assert_eq!(by_keyword.words_in_no_text, Vec::<String>::new());
    }

    #[test]
    fn r47_matches_counts_keyword_matches_beside_hits_found_by_meaning_alone() {
        let items = [
            plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
            plain("b", "주말에 저녁 같이 먹자"),
        ];
        let w = world(&of(&items));
        let answer = w.call(json!({"query": "병원 진료"}));
        assert_eq!(answer["semantic"], json!("ok"));
        let hits = answer["hits"].as_array().unwrap();
        assert!(
            !hits.is_empty() && hits.iter().all(|hit| hit["matched"] == json!(["semantic"])),
            "{answer}"
        );
        assert_eq!(answer["matches"], json!({"total": 0}), "{answer}");
    }

    #[test]
    fn r47_semantic_true_in_time_order_is_disabled_and_changes_no_hit() {
        let items = [
            plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
            plain("b", "주말에 저녁 같이 먹자"),
            plain("c", "여행 숙소 예약했어"),
        ];
        let w = world(&of(&items));
        assert_eq!(
            w.call(json!({"query": "예약 병원", "mode": "any"}))["semantic"],
            json!("ok"),
            "embedding is on"
        );
        for order in ["oldest", "newest"] {
            let asked = w.call(json!({"query": "예약", "order": order, "semantic": true}));
            assert_eq!(asked["semantic"], json!("disabled"), "{order}");
            assert_eq!(
                asked["hits"].as_array().unwrap().len(),
                2,
                "{order}: {asked}"
            );
            assert_eq!(
                asked,
                w.call(json!({"query": "예약", "order": order})),
                "{order}"
            );
        }
    }

    #[test]
    fn r45_the_evaluation_rankings_with_embedding_compute_none_of_the_fields() {
        let items = [
            plain("a", "아빠 정형외과 예약 화요일 4시로 바꿨어"),
            plain("b", "주말에 저녁 같이 먹자"),
        ];
        let w = world(&of(&items));
        let archive = Archive {
            store: &w.store,
            sources: &w.config.sources,
            tz: KST,
            semantic: Some(&w.source),
            addresses: true,
        };
        let args: SearchArgs = serde_json::from_value(json!({"query": "정형외과 병원"})).unwrap();
        let searched = w.search(&Allow::All, json!({"query": "정형외과 병원"}));
        assert_eq!(searched.words_in_no_text, ["병원"]);
        for ranking in [Ranking::Semantic, Ranking::Keyword] {
            let ranked = archive.search_as(&Allow::All, &args, ranking).unwrap();
            assert_eq!(
                (
                    ranked.words_in_no_text,
                    ranked.words_in_sender_names,
                    ranked.words_in_container_names,
                    ranked.would_match
                ),
                (vec![], vec![], vec![], vec![]),
                "{ranking:?}"
            );
        }
        let by_meaning = archive
            .search_as(&Allow::All, &args, Ranking::Semantic)
            .unwrap();
        assert!(!by_meaning.hits.is_empty(), "{by_meaning:?}");
    }

    #[test]
    fn a_hit_of_both_rankings_comes_first() {
        let items = [
            plain("a", "다음 미팅 일정 잡자"),
            plain("b", "회의 안건 정리해서 공유할게"),
            plain("c", "회의실 청소 담당 정하자"),
            plain("d", "점심 뭐 먹지"),
        ];
        let w = world(&of(&items));
        let result = w.search(&Allow::All, json!({"query": "회의 안건"}));
        assert_eq!(
            w.text(result.hits[0].anchor_item_id),
            "회의 안건 정리해서 공유할게"
        );
        assert_eq!(
            result.hits[0].matched,
            [Matched::Keyword, Matched::Semantic]
        );
        let found: Vec<String> = result
            .hits
            .iter()
            .map(|hit| w.text(hit.anchor_item_id))
            .collect();
        assert!(
            found.contains(&"다음 미팅 일정 잡자".to_string()),
            "found by meaning: {found:?}"
        );
    }

    #[test]
    fn a_chunk_is_one_hit_with_its_items_as_lines() {
        let items = [
            (
                "a".to_string(),
                "내일 회의 몇 시야".to_string(),
                false,
                true,
            ),
            ("b".to_string(), "3시".to_string(), false, true),
            ("c".to_string(), "회의실은 2층".to_string(), false, false),
            plain("d", "점심 메뉴"),
        ];
        let w = world(&of(&items));
        let result = w.search(&Allow::All, json!({"query": "회의"}));
        let first = &result.hits[0];
        let lines: Vec<String> = first
            .lines
            .iter()
            .map(|line| w.text(line.item_id))
            .collect();
        assert_eq!(lines, ["내일 회의 몇 시야", "3시", "회의실은 2층"]);
        assert_eq!(
            first.lines.iter().map(|line| line.hit).collect::<Vec<_>>(),
            [true, false, true]
        );
        assert_eq!(
            result
                .hits
                .iter()
                .filter(|hit| hit.lines.len() == 3)
                .count(),
            1,
            "two keyword items, one unit"
        );
    }

    #[test]
    fn r26_a_hidden_item_is_left_out_of_semantic_search_but_not_its_neighbours() {
        let items = [
            (
                "a".to_string(),
                "사내 병원 검진 일정".to_string(),
                true,
                true,
            ),
            ("b".to_string(), "정형외과 예약함".to_string(), false, false),
            plain("c", "저녁 뭐 먹지"),
        ];
        let w = world(&of(&items));
        let restricted = w.search(&Allow::Restrictions(vec![]), json!({"query": "진료"}));
        assert!(
            restricted.hits.iter().all(|hit| hit
                .lines
                .iter()
                .all(|line| !w.text(line.item_id).contains("사내"))),
            "{restricted:?}"
        );
        assert!(
            restricted.hits.iter().any(|hit| {
                w.text(hit.anchor_item_id) == "정형외과 예약함"
                    && hit.matched == [Matched::Semantic]
            }),
            "a chunk ends where restrictions change, so the hidden item has a chunk of its own: {restricted:?}"
        );
        let everything = w.search(&Allow::All, json!({"query": "진료"}));
        assert!(everything.hits.iter().any(|hit| {
            hit.lines
                .iter()
                .any(|line| w.text(line.item_id).contains("사내"))
        }));
    }

    #[test]
    fn r26_a_source_gone_from_the_configuration_is_left_out_of_semantic_search() {
        // `진료` is in no text, so every hit is a semantic one.
        let mut w = world(&of(&[
            plain("a", "정형외과 예약함"),
            plain("b", "저녁 뭐 먹지"),
        ]));
        let found = |w: &World, allow: &Allow| {
            let result = w.search(allow, json!({"query": "진료"}));
            assert_eq!(result.semantic, Semantic::Ok);
            result.hits.len()
        };
        let cleared = Allow::Restrictions(vec!["corp".into()]);
        assert_eq!(found(&w, &cleared), 2);
        w.config.sources.clear();
        assert_eq!(found(&w, &cleared), 0);
        assert_eq!(found(&w, &Allow::All), 2);
    }

    #[test]
    fn the_pieces_of_a_long_item_are_one_hit() {
        let long = (0..40)
            .map(|i| format!("병원 검진 안내 {i}번째 문단입니다. 금식은 전날 밤부터."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let items = [
            plain("a", &long),
            plain("b", "저녁 뭐 먹지"),
            plain("c", "여행 숙소"),
        ];
        let w = world(&of(&items));
        let pieces: i64 = w
            .store
            .conn()
            .query_row(
                "SELECT count(*) FROM chunk_items WHERE item_id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pieces > 1, "the item is split: {pieces}");
        let result = w.search(&Allow::All, json!({"query": "진료"}));
        let repeats = result
            .hits
            .iter()
            .filter(|hit| hit.anchor_item_id == 1)
            .count();
        assert_eq!(repeats, 1, "{} hits", result.hits.len());
    }

    #[test]
    fn an_endpoint_that_does_not_answer_leaves_the_keyword_hits() {
        let items = [plain("a", "주간회의 자료"), plain("b", "정형외과 예약")];
        let mut w = world(&of(&items));
        w.source.down = true;
        let result = w.search(&Allow::All, json!({"query": "회의"}));
        assert_eq!(result.semantic, Semantic::Unavailable);
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].matched, [Matched::Keyword]);
    }

    #[test]
    fn a_fused_hit_that_an_earlier_hit_shows_is_folded_into_it() {
        // Twelve matches in a row that arrived after the embed stage ran, so that no chunk holds them.
        let w = world(&of(&[plain("a", "점심 메뉴"), plain("b", "여행 숙소")]));
        let source = w.store.source("chat-main").unwrap().unwrap().id;
        let tx = w.store.begin().unwrap();
        for i in 0..12 {
            let late = NewItem {
                src_item_id: format!("r{i:02}"),
                container_id: "room".into(),
                container_name: Some("가족방".into()),
                sender_id: None,
                sender_name: "홍길동".into(),
                ts_ms: DAY + 10 * HOUR + i * 60_000,
                seq: None,
                title: None,
                text: "회의 안건".into(),
                reply_to: None,
                attachments: vec![],
                extra: None,
                recipients: vec![],
                folder: None,
                restriction_mask: 0,
                category: None,
            };
            tx.upsert_item(source, &late, 0, false).unwrap();
        }
        tx.commit().unwrap();
        index(&w.store, &Fixed, &crate::pipeline::Job::cli()).unwrap();

        let result = w.search(&Allow::All, json!({"query": "회의"}));
        assert_eq!(result.semantic, Semantic::Ok);
        let mut shown = HashSet::new();
        for hit in &result.hits {
            assert!(
                !shown.contains(&hit.anchor_item_id),
                "{} is a line of an earlier hit",
                w.text(hit.anchor_item_id)
            );
            shown.extend(hit.lines.iter().map(|line| line.item_id));
        }
        let matched: HashSet<i64> = result
            .hits
            .iter()
            .flat_map(|hit| hit.lines.iter().filter(|line| line.hit))
            .map(|line| line.item_id)
            .collect();
        assert_eq!(matched.len(), 12, "every match is a line with hit set");
        let both = result
            .hits
            .iter()
            .find(|hit| {
                hit.lines
                    .iter()
                    .any(|line| w.text(line.item_id) == "여행 숙소")
            })
            .unwrap();
        assert_eq!(
            both.matched,
            [Matched::Keyword, Matched::Semantic],
            "the chunk of 여행 숙소 is folded into the window that shows it"
        );
    }
}

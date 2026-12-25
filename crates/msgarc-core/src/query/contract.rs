//! The arguments and the answers of the five tools as their callers see them, with the limits and
//! the tool errors that apply to them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::search::{Direction, Mode};

pub const MAX_QUERY_CHARS: usize = 1000;
pub const MAX_QUERY_WORDS: usize = 32;
/// An item body longer than this is cut and marked `truncated`.
pub const MAX_TEXT_CHARS: usize = 4000;
/// Recipients a line shows at most; a line with more is marked truncated.
pub const MAX_RECIPIENTS: usize = 50;
/// A recipient's name, and a name of `words_in_sender_names`, longer than this is cut; a line with
/// a cut name is marked truncated.
pub const MAX_NAME_CHARS: usize = 200;
/// A recipient's address longer than this is cut, the length RFC 3696 gives an address at most.
pub const MAX_ADDRESS_CHARS: usize = 320;
/// Attachment names a line shows at most, each cut at `MAX_ATTACHMENT_NAME_CHARS`; a line with more
/// or with a cut name is marked truncated.
pub const MAX_ATTACHMENTS: usize = 50;
pub const MAX_ATTACHMENT_NAME_CHARS: usize = 255;

/// The most keys of reactions a line lists, and the most names it lists of one key;
/// `reactions_more` counts the keys left out, and `count` the people of a key.
pub const MAX_REACTIONS: usize = 20;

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

/// A single value is accepted where an array is expected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: Clone> OneOrMany<T> {
    pub(super) fn to_vec(&self) -> Vec<T> {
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
    pub(super) fn query_text(&self) -> Option<&str> {
        self.query
            .as_deref()
            .filter(|query| !query.trim().is_empty())
    }

    /// The filter arguments this request sets, in the order of `FilterArg`.
    pub(super) fn filters(&self) -> Vec<FilterArg> {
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
    /// When the source last edited the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<String>,
    /// The reactions to the item by key, earliest key first, at most `MAX_REACTIONS` keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<LineReaction>,
    /// How many keys `reactions` leaves out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reactions_more: usize,
    /// The item matched the search terms.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hit: bool,
    /// The item is in a cold source and its text cannot be read from there now; `text` is empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text_unavailable: bool,
    /// `text` is not all of the item's text, or another field or list of the line was cut.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// The reactions of one key. At least one of `at` and `not_after` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineReaction {
    pub key: String,
    /// How many people reacted with the key.
    pub count: usize,
    /// The names of the first `MAX_REACTIONS` of them that the source named, earliest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<String>,
    /// The earliest time the source gave for a reaction of the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// When the archive first stored the earliest stored reaction of the key that has no time of
    /// its own: that reaction was made before then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after: Option<String>,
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
    /// The cold sources that the request did not search and that may hold matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cold: Vec<ColdMatches>,
    /// By relevance: the hits left out because each alone is larger than an answer may be, in the
    /// order of the ranking. `context` reads each from its `anchor_item_id`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hits_too_large: Vec<HitTooLarge>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// A hit that no answer can hold, by the item that `context` reads it from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitTooLarge {
    pub anchor_item_id: i64,
}

/// What the index of a cold source says of a request that did not search it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdMatches {
    pub source: String,
    /// The items the index takes for matches, counted up to `search::MAX_EXAMINED`: without their
    /// texts, some may turn out not to be.
    pub up_to: usize,
}

/// A word of the query that names visible senders, as written, with their names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderWord {
    pub word: String,
    /// The names, as stored and cut at `MAX_NAME_CHARS`, that the word selects as `sender`, at most
    /// `NAMES_PER_WORD`: first those that the word is, then the others, each group in the order of
    /// `SenderNames`.
    pub names: Vec<String>,
    /// The word selects more names than `names` shows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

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
    /// The texts of the source are read from its files; `search` covers it only where `source` names it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cold: bool,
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

impl From<Direction> for Order {
    fn from(direction: Direction) -> Order {
        match direction {
            Direction::Oldest => Order::Oldest,
            Direction::Newest => Order::Newest,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::query::tests::with;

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
}

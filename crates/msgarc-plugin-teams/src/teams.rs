//! The Teams schema and its mapping to records of protocol v2: what a reply chain, a conversation
//! and a profile hold, how the copies of one account merge, and what each message becomes.
//! Nothing here knows how the cache stores a value: the read decodes the records of the stores
//! that `schema` names and offers them to an `Account`. `schema` holds the types the records
//! decode to, `merge` the merge of an account's copies, `mapping` what each message becomes, and
//! `stats` the account's lines of `--stats`.

mod mapping;
mod merge;
mod schema;
mod stats;
#[cfg(test)]
mod testing;

pub use self::mapping::{ANNOTATOR, category};
pub(crate) use self::merge::{Account, Guard, Newer};
#[cfg(test)]
pub(crate) use self::schema::ReplyChain;
pub(crate) use self::schema::{CHAINS, CONVERSATIONS, PROFILES, TeamsDb, in_family};

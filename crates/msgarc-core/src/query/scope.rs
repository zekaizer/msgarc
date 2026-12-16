//! What a scope may see of the archive (R26): the restrictions it allows, the restriction bits and
//! the sources that it may see, and the SQL condition that keeps every read to the visible items.

use crate::config::{ScopeConfig, SourceConfig};
use crate::store::Store;

use super::contract::{OneOrMany, QueryError, QueryResult};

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

pub(super) struct SourceInfo {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) kind: String,
    /// The number of the index file of a cold source.
    pub(super) cold: Option<i64>,
}

/// What a scope may see of the archive at the time of one request.
pub(super) struct Visible {
    pub(super) deny: i64,
    /// Sources that no source restriction of the scope's blocked set marks, by name.
    pub(super) sources: Vec<SourceInfo>,
}

impl Visible {
    pub(super) fn get(&self, id: i64) -> Option<&SourceInfo> {
        self.sources.iter().find(|source| source.id == id)
    }

    /// The sources whose name and kind are among the given ones, where given. A name or a kind that no
    /// visible source has is an error that lists the visible ones, so that a hidden source reads as a
    /// missing one (R26).
    pub(super) fn select(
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

    pub(super) fn all(&self) -> String {
        json_ids(self.sources.iter().map(|source| source.id))
    }
}

/// What `allow` may see of the archive now: the mask of blocked restriction bits, which holds every bit
/// that names no allowed restriction, and the sources that no source restriction of the plugin or the
/// configuration hides. A source that is not in the configuration is seen by `Allow::All` alone.
pub(super) fn visible(
    store: &Store,
    configured: &[SourceConfig],
    allow: &Allow,
) -> crate::Result<Visible> {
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
    let mut statement = conn.prepare_cached(
        "SELECT id, name, kind, restriction_mask, cold_no FROM sources ORDER BY name",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut sources = Vec::new();
    for row in rows {
        let (id, name, kind, mask, cold) = row?;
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
            sources.push(SourceInfo {
                id,
                name,
                kind,
                cold,
            });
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

pub(super) fn json_ids(ids: impl Iterator<Item = i64>) -> String {
    serde_json::to_string(&ids.collect::<Vec<_>>()).expect("integers serialize")
}

/// The condition every query adds: not deleted, no blocked restriction, a visible source. ?1 is the JSON
/// array of the visible source ids and ?2 the mask of blocked restrictions.
pub(super) const VISIBLE: &str = "i.deleted_at IS NULL AND (i.restriction_mask & ?2) = 0 AND i.source_id IN (SELECT value FROM json_each(?1))";

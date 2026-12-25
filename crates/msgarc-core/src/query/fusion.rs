//! The fusion of the keyword and the semantic rankings of a search (`docs/design/search.md`): its
//! units, their reciprocal rank scores, the chunks of one text as one unit, and the anchor of a hit.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, params};

use super::contract::{Matched, OneOrMany, QueryResult, SearchArgs, SearchHit, Semantic};
use super::eval::Ranking;
use super::excerpt::{match_start, match_terms};
use super::plan::{ItemFilter, Query};
use super::scope::{VISIBLE, Visible};
use super::{Archive, ITEM, ItemRow};
use crate::search;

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

impl Archive<'_> {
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
        self.rows(rows)
    }

    /// The `limit` best hits of `query` in `args`, whose filter is `filter`, under `ranking`, before the
    /// size limit.
    pub(super) fn ranked(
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
        // Each chunk with its first item that meets the filter.
        let mut by_meaning: Vec<(i64, i64)> = Vec::new();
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
                            by_meaning = chunks
                                .into_iter()
                                .map(|(chunk, _, item)| (chunk, item))
                                .collect();
                            source.report(None);
                        }
                        Err(error) => {
                            semantic = Semantic::Unavailable;
                            source.report(Some(&error.to_string()));
                        }
                    }
                }
                Err(why) => {
                    semantic = Semantic::Unavailable;
                    source.report(Some(&why));
                }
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

        // Fusion units, each with its semantic rank and its keyword rank: its place among the units in
        // the order of their best items, so that the items of one chunk take one rank. Chunks of one
        // text are one unit, the first of them in keyword order and then in semantic order, and take
        // one rank in each ranking.
        let mut by_text: std::collections::HashMap<Vec<u8>, Unit> = Default::default();
        let mut one = |unit: Unit| -> QueryResult<Unit> {
            match unit {
                Unit::Chunk(chunk) => Ok(*by_text.entry(self.text_hash(chunk)?).or_insert(unit)),
                Unit::Item(_) => Ok(unit),
            }
        };
        let mut units: Vec<Unit> = Vec::new();
        let mut keyword_rank: std::collections::HashMap<Unit, usize> = Default::default();
        for hit in &found {
            let unit = if fusing {
                one(self
                    .chunk_of(hit.id, visible.deny)?
                    .map_or(Unit::Item(hit.id), Unit::Chunk))?
            } else {
                Unit::Item(hit.id)
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = keyword_rank.entry(unit) {
                slot.insert(units.len());
                units.push(unit);
            }
        }
        let mut semantic_rank: std::collections::HashMap<Unit, usize> = Default::default();
        for (chunk, _) in &by_meaning {
            let unit = one(Unit::Chunk(*chunk))?;
            let rank = semantic_rank.len();
            if let std::collections::hash_map::Entry::Vacant(slot) = semantic_rank.entry(unit) {
                slot.insert(rank);
                if !keyword_rank.contains_key(&unit) {
                    units.push(unit);
                }
            }
        }
        let meets: std::collections::HashMap<i64, i64> = by_meaning.iter().copied().collect();
        let score = |unit: &Unit| {
            let part =
                |rank: Option<&usize>| rank.map_or(0.0, |rank| 1.0 / (RRF_K + *rank as f64 + 1.0));
            part(keyword_rank.get(unit)) + part(semantic_rank.get(unit))
        };
        // Stable: a tie keeps the keyword order, then the semantic order.
        units.sort_by(|a, b| score(b).total_cmp(&score(a)));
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
                Unit::Chunk(chunk) => self.chunk_rows(visible, chunk)?,
            };
            let Some(first) = rows.first() else { continue };
            let anchor = match unit {
                Unit::Item(id) => rows.iter().find(|row| row.id == id).unwrap_or(first),
                Unit::Chunk(chunk) => found
                    .iter()
                    .find_map(|hit| rows.iter().find(|row| row.id == hit.id))
                    .or_else(|| rows.iter().find(|row| meets.get(&chunk) == Some(&row.id)))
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
}

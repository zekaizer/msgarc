//! The vector index (`docs/design/embedding.md`, "Vector index"): every vector of one model reduced to
//! int8 in memory to pick candidates, which are checked in the archive and scored again with f32.

use rusqlite::{OptionalExtension, params};

use crate::Result;
use crate::store::Store;

/// One chunk: where its vector is, and what the filters need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    chunk_id: i64,
    vector: u32,
    source_id: i64,
    container_id: i64,
    ts_start: i64,
    ts_end: i64,
}

pub struct VectorIndex {
    pub model_id: String,
    dim: usize,
    /// `dim` values per vector, each the f32 value divided by its vector's scale.
    values: Vec<i8>,
    scales: Vec<f32>,
    entries: Vec<Entry>,
}

/// What a semantic search may return, as the keyword search's filter has it.
pub struct ChunkFilter<'a> {
    /// The visible sources the request selects.
    pub sources: &'a [i64],
    pub containers: Option<&'a [i64]>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// Restrictions the scope blocks; a chunk with an item that has one is left out.
    pub deny: i64,
    /// The categories the request wants, as `search::category_sql` takes them; a chunk with an item
    /// of another one is left out.
    pub categories: &'a str,
    /// A chunk needs one item that meets `from`, `to`, `senders` where given, and `item`, all at once.
    pub senders: Option<&'a [String]>,
    pub item: crate::search::ItemMatch<'a>,
}

impl ChunkFilter<'_> {
    fn admits(&self, entry: &Entry) -> bool {
        self.sources.contains(&entry.source_id)
            && self
                .containers
                .is_none_or(|containers| containers.contains(&entry.container_id))
            && self.from.is_none_or(|from| entry.ts_end >= from)
            && self.to.is_none_or(|to| entry.ts_start < to)
    }
}

/// Candidates checked in the archive at a time.
const CANDIDATES: usize = 200;

fn vector_of(blob: &[u8]) -> Vec<f32> {
    blob.as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect()
}

impl VectorIndex {
    /// Every vector of `model_id` and every chunk whose text has one.
    pub fn load(store: &Store, model_id: &str) -> Result<VectorIndex> {
        let conn = store.conn();
        let mut statement =
            conn.prepare("SELECT text_hash, dim, vec FROM vecs WHERE model_id = ?1")?;
        let mut rows = statement.query([model_id])?;
        let mut positions = std::collections::HashMap::new();
        let mut values = Vec::new();
        let mut scales = Vec::new();
        let mut dim = 0;
        while let Some(row) = rows.next()? {
            let hash: Vec<u8> = row.get(0)?;
            let width: i64 = row.get(1)?;
            let vector = vector_of(&row.get::<_, Vec<u8>>(2)?);
            if dim == 0 {
                dim = width as usize;
            }
            if vector.len() != dim {
                continue;
            }
            let largest = vector.iter().fold(0f32, |m, v| m.max(v.abs()));
            let scale = if largest > 0.0 { largest / 127.0 } else { 1.0 };
            values.extend(
                vector
                    .iter()
                    .map(|v| (v / scale).round().clamp(-127.0, 127.0) as i8),
            );
            positions.insert(hash, scales.len() as u32);
            scales.push(scale);
        }
        let mut statement = conn.prepare(
            "SELECT k.id, k.text_hash, c.source_id, k.container_id, k.ts_start, k.ts_end
             FROM chunks k JOIN containers c ON c.id = k.container_id",
        )?;
        let mut rows = statement.query([])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let hash: Vec<u8> = row.get(1)?;
            if let Some(vector) = positions.get(&hash) {
                entries.push(Entry {
                    chunk_id: row.get(0)?,
                    vector: *vector,
                    source_id: row.get(2)?,
                    container_id: row.get(3)?,
                    ts_start: row.get(4)?,
                    ts_end: row.get(5)?,
                });
            }
        }
        Ok(VectorIndex {
            model_id: model_id.to_string(),
            dim,
            values,
            scales,
            entries,
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The dimension of its vectors; 0 when it holds none.
    pub fn dim(&self) -> usize {
        self.dim
    }

    fn int8_score(&self, query: &[f32], vector: u32) -> f32 {
        let start = vector as usize * self.dim;
        let values = &self.values[start..start + self.dim];
        let dot: f32 = values
            .iter()
            .zip(query)
            .map(|(v, q)| f32::from(*v) * q)
            .sum();
        dot * self.scales[vector as usize]
    }

    /// Up to `want` chunks for `query`, best first, each as its id, its f32 cosine and its first item
    /// in container order that meets the item conditions of `filter`. The filters apply before
    /// scoring; candidates are then checked in `store` 200 at a time, and a chunk with a hidden or
    /// deleted item, or without an item that meets the item conditions, is left out.
    pub fn search(
        &self,
        store: &Store,
        query: &[f32],
        filter: &ChunkFilter,
        want: usize,
    ) -> Result<Vec<(i64, f32, i64)>> {
        if query.len() != self.dim || want == 0 {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(f32, &Entry)> = self
            .entries
            .iter()
            .filter(|entry| filter.admits(entry))
            .map(|entry| (self.int8_score(query, entry.vector), entry))
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.chunk_id.cmp(&b.1.chunk_id)));

        let conn = store.conn();
        // A chunk has one category; one made before a category changed is judged by its items.
        let mut check = conn.prepare_cached(&format!(
            "SELECT count(*), sum(i.deleted_at IS NOT NULL OR (i.restriction_mask & ?2) != 0 OR NOT {})
             FROM chunk_items ci JOIN items i ON i.id = ci.item_id WHERE ci.chunk_id = ?1",
            crate::search::category_sql(3)
        ))?;
        let mut members = conn.prepare_cached(
            "SELECT i.id, i.sender_name, i.folder, i.ts_ms FROM chunk_items ci JOIN items i ON i.id = ci.item_id
             WHERE ci.chunk_id = ?1 ORDER BY i.ts_ms, i.seq, i.id",
        )?;
        // The index may be older than the archive: the embed stage re-chunks while searches run, and a
        // chunk id can come back for another chunk. Each candidate is judged as the chunk is now.
        let mut current = conn.prepare_cached(
            "SELECT c.source_id, k.container_id, k.ts_start, k.ts_end, v.vec FROM chunks k
             JOIN containers c ON c.id = k.container_id
             JOIN vecs v ON v.text_hash = k.text_hash AND v.model_id = ?2 WHERE k.id = ?1",
        )?;
        let mut passed = Vec::new();
        for window in scored.chunks(CANDIDATES) {
            for (_, entry) in window {
                let (items, blocked): (i64, Option<i64>) = check.query_row(
                    params![entry.chunk_id, filter.deny, filter.categories],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                if items == 0 || blocked.unwrap_or(0) > 0 {
                    continue;
                }
                let items: Vec<(i64, Option<String>, Option<String>, i64)> = members
                    .query_map([entry.chunk_id], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                let mut meets = None;
                for (id, sender, folder, ts) in &items {
                    let within = filter.from.is_none_or(|from| *ts >= from)
                        && filter.to.is_none_or(|to| *ts < to);
                    let by = filter
                        .senders
                        .is_none_or(|names| sender.as_ref().is_some_and(|s| names.contains(s)));
                    if within && by && filter.item.holds(conn, *id, folder.as_deref())? {
                        meets = Some(*id);
                        break;
                    }
                }
                let Some(item) = meets else {
                    continue;
                };
                let now: Option<(i64, i64, i64, i64, Vec<u8>)> = current
                    .query_row(params![entry.chunk_id, self.model_id], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })
                    .optional()?;
                let Some((source, container, ts_start, ts_end, blob)) = now else {
                    continue;
                };
                let still = Entry {
                    source_id: source,
                    container_id: container,
                    ts_start,
                    ts_end,
                    ..**entry
                };
                if !filter.admits(&still) {
                    continue;
                }
                let vector = vector_of(&blob);
                let score: f32 = vector.iter().zip(query).map(|(v, q)| v * q).sum();
                passed.push((entry.chunk_id, score, item));
            }
            if passed.len() >= want {
                break;
            }
        }
        passed.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        passed.truncate(want);
        Ok(passed)
    }
}

/// The share of the exact top ten that the index's top ten holds for `query`: texts ranked by an f32
/// scan of every vector of the model, against the int8 scan with f32 rescoring, without filters.
pub fn agreement(store: &Store, index: &VectorIndex, query: &[f32]) -> Result<f64> {
    const TOP: usize = 10;
    let conn = store.conn();
    let mut statement = conn.prepare_cached(
        "SELECT v.text_hash, v.vec FROM vecs v WHERE v.model_id = ?1
         AND EXISTS (SELECT 1 FROM chunks k WHERE k.text_hash = v.text_hash)",
    )?;
    let mut exact: Vec<(f32, Vec<u8>)> = statement
        .query_map([&index.model_id], |row| {
            let hash: Vec<u8> = row.get(0)?;
            let vector = vector_of(&row.get::<_, Vec<u8>>(1)?);
            Ok((vector.iter().zip(query).map(|(v, q)| v * q).sum(), hash))
        })?
        .collect::<rusqlite::Result<_>>()?;
    exact.sort_by(|a, b| b.0.total_cmp(&a.0));
    let expected: std::collections::HashSet<Vec<u8>> =
        exact.into_iter().take(TOP).map(|(_, hash)| hash).collect();
    if expected.is_empty() {
        return Ok(1.0);
    }
    let sources: Vec<i64> = conn
        .prepare_cached("SELECT id FROM sources")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let filter = ChunkFilter {
        sources: &sources,
        containers: None,
        from: None,
        to: None,
        deny: 0,
        categories: crate::search::EVERY_CATEGORY,
        senders: None,
        item: Default::default(),
    };
    let mut hash_of = conn.prepare_cached("SELECT text_hash FROM chunks WHERE id = ?1")?;
    let mut found = std::collections::HashSet::new();
    // Chunks of the same text are one; ask for more to get ten texts.
    for (chunk, _, _) in index.search(store, query, &filter, TOP * 4)? {
        let hash: Vec<u8> = hash_of.query_row([chunk], |row| row.get(0))?;
        if found.len() < TOP {
            found.insert(hash);
        }
    }
    Ok(expected.intersection(&found).count() as f64 / expected.len() as f64)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::NewItem;

    /// A deterministic unit vector.
    pub(crate) fn random_unit(seed: u64, dim: usize) -> Vec<f32> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut vector: Vec<f32> = (0..dim)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % 20_000) as f32 / 10_000.0 - 1.0
            })
            .collect();
        let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
        vector.iter_mut().for_each(|v| *v /= norm);
        vector
    }

    /// `n` chunks of one item each in one container, with a random vector per chunk; every tenth
    /// item unrestricted and the others restricted with bit 0 when `hide` is set.
    pub(crate) fn archive(n: usize, dim: usize, hide: bool) -> (Store, Vec<Vec<f32>>) {
        let store = Store::open_in_memory().unwrap();
        let source = store.create_source("s", "chat", "fake", 0).unwrap().id;
        let tx = store.begin().unwrap();
        let mut vectors = Vec::new();
        for i in 0..n {
            let item = NewItem {
                container_aliases: Vec::new(),
                reference: None,
                src_item_id: i.to_string(),
                container_id: "c".into(),
                container_name: None,
                sender_id: None,
                sender_name: if i % 2 == 0 {
                    "홍길동".into()
                } else {
                    "김철수".into()
                },
                ts_ms: i as i64 * 1000,
                seq: None,
                title: None,
                text: format!("t{i}"),
                reply_to: None,
                attachments: vec![],
                extra: None,
                recipients: vec![],
                folder: None,
                restriction_mask: if hide && i % 10 != 0 { 1 } else { 0 },
                category: None,
                edited_ms: None,
                reactions: None,
            };
            tx.upsert_item(source, &item, 0, false).unwrap();
            let hash = blake3::hash(i.to_string().as_bytes());
            let chunk: i64 = tx.conn().query_row(
                "INSERT INTO chunks (container_id, ts_start, ts_end, part_no, text_hash, chunker_version)
                 VALUES (1, ?1, ?1, 0, ?2, 1) RETURNING id",
                params![i as i64 * 1000, hash.as_bytes().as_slice()],
                |row| row.get(0),
            ).unwrap();
            tx.conn()
                .execute(
                    "INSERT INTO chunk_items VALUES (?1, ?2)",
                    params![chunk, i as i64 + 1],
                )
                .unwrap();
            let vector = random_unit(i as u64, dim);
            let blob: Vec<u8> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
            tx.conn()
                .execute(
                    "INSERT INTO vecs VALUES (?1, 'm', ?2, ?3)",
                    params![hash.as_bytes().as_slice(), dim as i64, blob],
                )
                .unwrap();
            vectors.push(vector);
        }
        tx.commit().unwrap();
        (store, vectors)
    }

    fn everything(sources: &[i64]) -> ChunkFilter<'_> {
        ChunkFilter {
            sources,
            containers: None,
            from: None,
            to: None,
            deny: 0,
            categories: crate::search::DEFAULT_CATEGORIES,
            senders: None,
            item: Default::default(),
        }
    }

    #[test]
    fn int8_candidates_rescored_with_f32_give_the_exact_top_ten() {
        let dim = 256;
        let (store, vectors) = archive(3000, dim, false);
        let index = VectorIndex::load(&store, "m").unwrap();
        assert_eq!(index.len(), 3000);
        for q in 0..20 {
            let query = random_unit(10_000 + q, dim);
            let mut exact: Vec<(i64, f32)> = vectors
                .iter()
                .enumerate()
                .map(|(i, v)| (i as i64 + 1, v.iter().zip(&query).map(|(a, b)| a * b).sum()))
                .collect();
            exact.sort_by(|a, b| b.1.total_cmp(&a.1));
            let found = index.search(&store, &query, &everything(&[1]), 10).unwrap();
            let ids: Vec<i64> = found.iter().map(|(id, _, _)| *id).collect();
            let expected: Vec<i64> = exact[..10].iter().map(|(id, _)| *id).collect();
            assert_eq!(ids, expected, "query {q}");
            assert!((found[0].1 - exact[0].1).abs() < 1e-5, "scores are f32");
        }
    }

    #[test]
    fn a_stale_index_checks_each_candidate_against_the_chunk_as_it_is_now() {
        let (store, _) = archive(50, 32, false);
        let index = VectorIndex::load(&store, "m").unwrap();
        let query = random_unit(5, 32);
        let best = index.search(&store, &query, &everything(&[1]), 1).unwrap()[0].0;
        // Re-chunking gave the id to a chunk of another container, at another time.
        let tx = store.begin().unwrap();
        tx.conn()
            .execute(
                "INSERT INTO containers (source_id, src_container_id) VALUES (1, 'other')",
                [],
            )
            .unwrap();
        tx.conn().execute("UPDATE chunks SET container_id = 2, ts_start = 9000000, ts_end = 9000000 WHERE id = ?1", [best]).unwrap();
        tx.commit().unwrap();
        let here = ChunkFilter {
            containers: Some(&[1]),
            ..everything(&[1])
        };
        let found: Vec<i64> = index
            .search(&store, &query, &here, 50)
            .unwrap()
            .iter()
            .map(|(id, _, _)| *id)
            .collect();
        assert!(
            !found.contains(&best),
            "the container filter holds for the chunk as it is now"
        );
        let early = ChunkFilter {
            to: Some(100_000),
            ..everything(&[1])
        };
        assert!(
            !index
                .search(&store, &query, &early, 50)
                .unwrap()
                .iter()
                .any(|(id, _, _)| *id == best)
        );
        // --reembed deleted the vectors.
        store.conn().execute("DELETE FROM vecs", []).unwrap();
        assert!(
            index
                .search(&store, &query, &everything(&[1]), 10)
                .unwrap()
                .is_empty(),
            "no error, no hit"
        );
    }

    #[test]
    fn agreement_compares_the_index_with_an_exact_scan() {
        let (store, _) = archive(500, 64, false);
        let index = VectorIndex::load(&store, "m").unwrap();
        let share = agreement(&store, &index, &random_unit(99, 64)).unwrap();
        assert_eq!(share, 1.0);
    }

    #[test]
    fn a_scope_that_hides_nine_chunks_in_ten_still_gets_a_hundred() {
        let (store, _) = archive(3000, 64, true);
        let index = VectorIndex::load(&store, "m").unwrap();
        let filter = ChunkFilter {
            deny: !0,
            categories: crate::search::DEFAULT_CATEGORIES,
            ..everything(&[1])
        };
        let found = index
            .search(&store, &random_unit(7, 64), &filter, 100)
            .unwrap();
        assert_eq!(found.len(), 100);
        assert!(
            found.iter().all(|(id, _, _)| (id - 1) % 10 == 0),
            "only the unrestricted ones"
        );
    }

    #[test]
    fn filters_apply_before_scoring() {
        let (store, _) = archive(200, 32, false);
        let index = VectorIndex::load(&store, "m").unwrap();
        let query = random_unit(1, 32);
        assert!(
            index
                .search(&store, &query, &everything(&[]), 10)
                .unwrap()
                .is_empty(),
            "no visible source"
        );
        let span = ChunkFilter {
            from: Some(50_000),
            to: Some(60_000),
            ..everything(&[1])
        };
        let ids: Vec<i64> = index
            .search(&store, &query, &span, 100)
            .unwrap()
            .iter()
            .map(|(id, _, _)| *id)
            .collect();
        assert_eq!(ids.len(), 10);
        assert!(ids.iter().all(|id| (51..=60).contains(id)), "{ids:?}");
        let senders = ["김철수".to_string()];
        let only = ChunkFilter {
            senders: Some(&senders),
            ..everything(&[1])
        };
        assert!(
            index
                .search(&store, &query, &only, 100)
                .unwrap()
                .iter()
                .all(|(id, _, _)| (id - 1) % 2 == 1)
        );
        let tx = store.begin().unwrap();
        tx.delete_item(1, "0", 0).unwrap();
        tx.commit().unwrap();
        let found: Vec<i64> = index
            .search(&store, &query, &everything(&[1]), 200)
            .unwrap()
            .iter()
            .map(|(id, _, _)| *id)
            .collect();
        assert!(
            !found.contains(&1),
            "a chunk with a deleted item is left out"
        );
        assert!(
            index
                .search(&store, &[0.0; 8], &everything(&[1]), 10)
                .unwrap()
                .is_empty(),
            "another dimension"
        );
    }
}

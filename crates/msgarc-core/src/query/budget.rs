//! The size limit of an answer: how many of its entries fit beside its other fields in
//! `MAX_RESPONSE_CHARS` characters of JSON.

use serde::Serialize;

use crate::search::{self, Direction};

use super::contract::{HitTooLarge, SearchHit, SearchResult};
use super::cursor::Cursor;

/// A response longer than this, as JSON, loses trailing entries and is marked `truncated`.
pub const MAX_RESPONSE_CHARS: usize = 100_000;

/// How many leading entries fit in `budget` characters of JSON.
pub(super) fn fitting<T: Serialize>(entries: &[T], budget: usize) -> usize {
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

pub(super) fn chars<T: Serialize>(value: &T) -> usize {
    serde_json::to_string(value)
        .expect("answers serialize")
        .chars()
        .count()
}

/// What remains of `MAX_RESPONSE_CHARS` beside the envelope; the slack covers the `truncated` flag and
/// a cursor, which the envelope may not hold yet.
pub(super) fn budget<T: Serialize>(envelope: &T) -> usize {
    MAX_RESPONSE_CHARS.saturating_sub(chars(envelope) + 100)
}

/// `result` without the trailing hits that do not fit beside its other fields, marked `truncated`
/// where it lost any. By relevance a hit that is larger than the answer may be, even as its only hit,
/// is named in `hits_too_large` instead, and the hits after it are kept as far as they fit. A page in
/// time order keeps one hit at least, as `range` keeps one item, and carries the cursor that reads on
/// after the last hit it keeps.
pub(super) fn fit(
    mut result: SearchResult,
    page: Option<(Direction, &search::Page)>,
) -> SearchResult {
    let mut hits = std::mem::take(&mut result.hits);
    let Some((direction, page)) = page else {
        let ranked = hits.len();
        result.hits = relevant(&mut result, hits);
        result.truncated = result.hits.len() < ranked;
        return result;
    };
    let keep = fitting(&hits, budget(&result)).max(1).min(hits.len());
    result.truncated = keep < hits.len();
    let next = if result.truncated {
        Some(page.keys[keep - 1])
    } else {
        page.more
    };
    result.next_cursor = next.map(|after| Cursor { direction, after }.text());
    hits.truncate(keep);
    result.hits = hits;
    result
}

/// The leading `hits` that fit beside the other fields of `result`, but for each that does not fit
/// beside them and the hits named so far alone, which goes to `hits_too_large`.
fn relevant(result: &mut SearchResult, hits: Vec<SearchHit>) -> Vec<SearchHit> {
    // The name, the brackets and the comma of `hits_too_large`, which the envelope does not hold yet.
    let room = budget(result).saturating_sub(r#","hits_too_large":[]"#.len());
    // The characters of the hits kept and of the names, and of the names alone.
    let (mut used, mut named) = (0, 0);
    let mut kept = Vec::new();
    for hit in hits {
        let size = chars(&hit) + 1;
        if named + size > room {
            let left_out = HitTooLarge {
                anchor_item_id: hit.anchor_item_id,
            };
            let name = chars(&left_out) + 1;
            if used + name > room {
                break;
            }
            used += name;
            named += name;
            result.hits_too_large.push(left_out);
        } else if used + size > room {
            break;
        } else {
            used += size;
            kept.push(hit);
        }
    }
    kept
}

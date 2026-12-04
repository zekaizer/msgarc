//! The size limit of an answer: how many of its entries fit beside its other fields in
//! `MAX_RESPONSE_CHARS` characters of JSON.

use serde::Serialize;

use crate::search::{self, Direction};

use super::contract::SearchResult;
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
/// where it lost any. A page in time order keeps one hit at least, as `range` keeps one item, and
/// carries the cursor that reads on after the last hit it keeps.
pub(super) fn fit(
    mut result: SearchResult,
    page: Option<(Direction, &search::Page)>,
) -> SearchResult {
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

//! The cursors that `next_cursor` carries: the time order cursor of `search` and the reading of
//! every cursor a tool is passed back.

use crate::search::{Direction, Key};

use super::contract::{QueryError, QueryResult};

/// Where a page in time order ended, as its `next_cursor` says: `so:` reads on oldest first and `sn:`
/// newest first, after the item at `ts_ms:seq:id`. `range` and `containers` refuse it, and `search`
/// refuses theirs.
#[derive(Debug, Clone, Copy)]
pub(super) struct Cursor {
    pub(super) direction: Direction,
    pub(super) after: Key,
}

impl Cursor {
    const PREFIXES: [(&'static str, Direction); 2] =
        [("so", Direction::Oldest), ("sn", Direction::Newest)];

    pub(super) fn parse(text: &str) -> QueryResult<Cursor> {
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

    pub(super) fn text(&self) -> String {
        let (prefix, _) = Cursor::PREFIXES
            .iter()
            .find(|(_, direction)| *direction == self.direction)
            .expect("every direction has a prefix");
        let Key { ts_ms, seq, id } = self.after;
        format!("{prefix}:{ts_ms}:{seq}:{id}")
    }
}

fn bad_cursor() -> QueryError {
    QueryError::BadArgument("the cursor is not one that this tool returned".to_string())
}

/// `prefix:a:b:...` with as many integers as `N`.
pub(super) fn parse_cursor<const N: usize>(text: &str, prefix: &str) -> QueryResult<[i64; N]> {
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

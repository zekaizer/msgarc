//! The part of an item's text that a line shows: where the first match of the query's terms is in the
//! text as the index normalizes it, and the cut at `MAX_TEXT_CHARS`.

use super::contract::MAX_TEXT_CHARS;

/// `text` cut at `MAX_TEXT_CHARS` characters, and whether it was.
pub(super) fn cut(text: &str) -> (String, bool) {
    cut_at(text, MAX_TEXT_CHARS)
}

/// `text` cut at `max` characters, and whether it was.
pub(super) fn cut_at(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => (text[..end].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// Characters a search line shows before the first match in a text longer than a line holds.
pub(super) const LEAD_CHARS: usize = 400;

/// The terms of a search query as `text::normalize` leaves them, for finding where a text matched.
pub(super) fn match_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|term| crate::text::normalize(term.strip_suffix('*').unwrap_or(term)))
        .filter(|term| term.chars().any(char::is_alphanumeric))
        .collect()
}

/// The character of `text` at which a search line starts: `LEAD_CHARS` before the first match of
/// `terms` where the text is longer than a line holds, so that the match is in the line; 0 where the
/// text fits or holds no term.
pub(super) fn match_start(text: &str, terms: &[String]) -> usize {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::tests::awkward_bit;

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
}

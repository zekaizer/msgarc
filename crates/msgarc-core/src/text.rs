//! Normalization, tokenization and query translation for the FTS index (`docs/design/indexing.md`),
//! and the characters that change how the text around them is shown.
//!
//! Pure functions. The index stores the tokens produced here. The FTS5 table uses the `ascii` tokenizer,
//! which splits only at ASCII separators, so the tokens reach the index unchanged.

/// Changing what an item's FTS row holds, or the rules that normalize and tokenize it, requires a new
/// value; the index stage then rebuilds FTS. Version 2 added the attachment names.
pub const TOKENIZER_VERSION: i64 = 2;

/// Stands between the text and each attachment name in the `body` column. A query token holds only
/// letters and digits, so no phrase matches across it.
const FIELD_BREAK: char = '§';

/// One whitespace-separated search term, translated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    /// An FTS5 phrase, quoted, with `*` appended for a prefix match.
    pub phrase: String,
    /// Normalized strings that the normalized title or body must contain. The phrase alone is weaker
    /// than the term in two cases: FTS5 has no suffix match, and the bigrams of two adjacent words can
    /// form the phrase of a longer word (`나가 가주` matches `"나가 가주"`, the phrase of `나가주`).
    pub must_contain: Vec<String>,
}

/// Whether `c` changes how a terminal or a file manager shows the text around it: a control
/// character (C0, DEL, C1), a line or paragraph separator (U+2028, U+2029) or a bidirectional
/// control (U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069).
pub fn is_display_control(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}'
                | '\u{2029}'
                | '\u{61c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

pub fn normalize(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    let mut folded = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}') {
            continue;
        }
        if is_compat_jamo(c) {
            // NFKC would turn compatibility jamo into conjoining jamo, and NFC would then merge them.
            folded.push(c);
        } else {
            folded.extend(std::iter::once(c).nfkc());
        }
    }
    let lowered = folded.nfc().collect::<String>().to_lowercase();

    let mut out = String::with_capacity(lowered.len());
    let mut previous = None;
    let mut repeats = 0;
    for c in lowered.chars() {
        repeats = if previous == Some(c) { repeats + 1 } else { 1 };
        previous = Some(c);
        if repeats <= 2 || !is_compat_jamo(c) {
            out.push(c);
        }
    }
    out
}

fn is_compat_jamo(c: char) -> bool {
    matches!(c, '\u{3130}'..='\u{318F}')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Hangul syllables, compatibility jamo, Han characters, kana: indexed as overlapping bigrams.
    Cjk,
    /// Every other letter or digit: indexed as whole words.
    Word,
}

fn class(c: char) -> Option<Class> {
    if !c.is_alphanumeric() {
        return None;
    }
    let cjk = matches!(c,
        '\u{AC00}'..='\u{D7A3}'      // Hangul syllables
        | '\u{3130}'..='\u{318F}'    // Hangul compatibility jamo
        | '\u{3040}'..='\u{30FF}'    // hiragana, katakana
        | '\u{31F0}'..='\u{31FF}'    // katakana phonetic extensions
        | '\u{3400}'..='\u{4DBF}'    // Han extension A
        | '\u{4E00}'..='\u{9FFF}'    // Han
        | '\u{F900}'..='\u{FAFF}'    // Han compatibility ideographs
        | '\u{20000}'..='\u{3FFFF}'  // Han extensions B and later
    );
    Some(if cjk { Class::Cjk } else { Class::Word })
}

/// The runs of consecutive characters of one class, in order.
fn runs(normalized: &str) -> Vec<(Class, Vec<char>)> {
    let mut runs: Vec<(Class, Vec<char>)> = Vec::new();
    let mut open = false;
    for c in normalized.chars() {
        match class(c) {
            None => open = false,
            Some(class) => {
                match runs.last_mut() {
                    Some((last, chars)) if open && *last == class => chars.push(c),
                    _ => runs.push((class, vec![c])),
                }
                open = true;
            }
        }
    }
    runs
}

fn push_tokens((class, chars): &(Class, Vec<char>), tokens: &mut Vec<String>) {
    match class {
        Class::Cjk if chars.len() >= 2 => {
            tokens.extend(chars.windows(2).map(|pair| pair.iter().collect::<String>()))
        }
        _ => tokens.push(chars.iter().collect()),
    }
}

/// The tokens to store in `items_fts`, joined with spaces.
pub fn index_tokens(text: &str) -> String {
    let mut tokens = Vec::new();
    for run in runs(&normalize(text)) {
        push_tokens(&run, &mut tokens);
    }
    tokens.join(" ")
}

/// The tokens to store in the `body` column of `items_fts`: those of the text, then those of each
/// attachment name.
pub fn body_tokens(text: &str, names: &[String]) -> String {
    let mut body = index_tokens(text);
    for name in names {
        body.extend([' ', FIELD_BREAK, ' ']);
        body.push_str(&index_tokens(name));
    }
    body
}

/// Translates a search query. Terms that contain no letter, digit or CJK character are dropped.
pub fn translate_query(query: &str) -> Vec<Term> {
    query
        .split_whitespace()
        .filter_map(translate_term)
        .collect()
}

fn translate_term(raw: &str) -> Option<Term> {
    let (body, explicit_prefix) = match raw.strip_suffix('*') {
        Some(body) => (body, true),
        None => (raw, false),
    };
    let normalized = normalize(body);
    let mut runs = runs(&normalized);
    let is_single_cjk = |run: &(Class, Vec<char>)| run.0 == Class::Cjk && run.1.len() == 1;

    let mut must_contain = Vec::new();
    if runs.len() > 1 && is_single_cjk(&runs[0]) {
        // A leading single CJK character is the tail of a bigram in the index, which FTS5 cannot match.
        runs.remove(0);
        must_contain.push(normalized.clone());
    } else {
        // Two or more bigrams in a row only prove that each pair occurs, not that the run does.
        let long_cjk = runs
            .iter()
            .filter(|(class, chars)| *class == Class::Cjk && chars.len() >= 3);
        must_contain.extend(long_cjk.map(|(_, chars)| chars.iter().collect::<String>()));
    }
    // A trailing single CJK character is the head of a bigram in the index.
    let prefix = is_single_cjk(runs.last()?) || explicit_prefix;

    let mut tokens = Vec::new();
    for run in &runs {
        push_tokens(run, &mut tokens);
    }
    // Tokens hold only letters, digits and CJK characters, so the phrase cannot be closed from inside.
    Some(Term {
        phrase: format!("\"{}\"{}", tokens.join(" "), if prefix { "*" } else { "" }),
        must_contain,
    })
}

/// The FTS5 MATCH expression that requires every term.
pub fn match_expr(terms: &[Term]) -> String {
    terms
        .iter()
        .map(|t| t.phrase.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_steps() {
        assert_eq!(
            normalize("a\u{200B}b\u{200C}c\u{200D}d\u{FEFF}e"),
            "abcde",
            "zero-width characters are removed"
        );
        assert_eq!(
            normalize("ＵＳＢ　３"),
            "usb 3",
            "NFKC folds fullwidth forms, then lowercase"
        );
        assert_eq!(
            normalize("ㅇㅏ"),
            "ㅇㅏ",
            "compatibility jamo are not composed into a syllable"
        );
        assert_eq!(
            normalize("\u{1112}\u{1161}\u{11AB}"),
            "한",
            "conjoining jamo are composed"
        );
        assert_eq!(normalize("e\u{0301}"), "é");
        assert_eq!(
            normalize("ㅋㅋㅋㅋ ㅎㅎㅎ ㅋㅋ ㅠ"),
            "ㅋㅋ ㅎㅎ ㅋㅋ ㅠ",
            "a run of one jamo is collapsed to two"
        );
        assert_eq!(
            normalize("ㅋㅎㅋㅎ"),
            "ㅋㅎㅋㅎ",
            "only a run of the same jamo is collapsed"
        );
        assert_eq!(normalize("Hello WORLD"), "hello world");
    }

    #[test]
    fn index_tokens_of_the_design_table() {
        for (text, tokens) in [
            (
                "주간회의 자료 공유합니다",
                "주간 간회 회의 자료 공유 유합 합니 니다",
            ),
            (
                "내일 회의를 3시에 합시다",
                "내일 회의 의를 3 시에 합시 시다",
            ),
            ("USB케이블 가져와", "usb 케이 이블 가져 져와"),
            ("ㅋㅋㅋㅋ 알겠어", "ㅋㅋ 알겠 겠어"),
        ] {
            assert_eq!(index_tokens(text), tokens, "{text}");
        }
    }

    #[test]
    fn index_tokens_of_other_scripts_and_edges() {
        assert_eq!(index_tokens(""), "");
        assert_eq!(index_tokens("  ...!? "), "");
        assert_eq!(
            index_tokens("네"),
            "네",
            "a CJK run of length one yields that character"
        );
        assert_eq!(
            index_tokens("usb3 kernel-doc"),
            "usb3 kernel doc",
            "letters and digits form one word"
        );
        assert_eq!(
            index_tokens("東京タワーへ行く"),
            "東京 京タ タワ ワー ーへ へ行 行く",
            "Han and kana are bigrammed together"
        );
        assert_eq!(index_tokens("café déjà"), "café déjà");
        assert_eq!(
            index_tokens("회의,자료"),
            "회의 자료",
            "punctuation separates runs"
        );
        assert_eq!(index_tokens("a회b"), "a 회 b");
    }

    /// The MATCH expression and, flattened over the terms, the strings the text must contain.
    fn translated(query: &str) -> (String, Vec<String>) {
        let terms = translate_query(query);
        (
            match_expr(&terms),
            terms.into_iter().flat_map(|t| t.must_contain).collect(),
        )
    }

    #[test]
    fn query_translation_of_the_design_table() {
        for (query, expr, checks) in [
            ("회의", r#""회의""#, vec![]),
            ("주간회의", r#""주간 간회 회의""#, vec!["주간회의"]),
            ("주간 회의", r#""주간" "회의""#, vec![]),
            ("USB케이블", r#""usb 케이 이블""#, vec!["케이블"]),
            ("회", r#""회"*"#, vec![]),
            ("3시", r#""3 시"*"#, vec![]),
            ("시30분", r#""30 분"*"#, vec!["시30분"]),
            ("kern*", r#""kern"*"#, vec![]),
        ] {
            let (got, got_checks) = translated(query);
            assert_eq!(got, expr, "{query}");
            assert_eq!(got_checks, checks, "{query}");
        }
    }

    #[test]
    fn long_cjk_runs_are_confirmed_against_the_text() {
        assert_eq!(
            translated("주간회의록 kernel 東京タワー 회의").1,
            ["주간회의록", "東京タワー"]
        );
        assert_eq!(
            translated("가나-다라마").1,
            ["다라마"],
            "each run is checked on its own"
        );
        assert_eq!(translated("에가나다").1, ["에가나다"]);
        assert_eq!(
            translated("ㅋㅋㅋㅋ").1,
            Vec::<String>::new(),
            "collapsed to a run of two"
        );
    }

    #[test]
    fn query_translation_edges() {
        assert_eq!(translate_query(""), vec![]);
        assert_eq!(
            translate_query("  \" * ( ) : ^ -  "),
            vec![],
            "terms without any token are dropped"
        );
        assert_eq!(
            translated("회*").0,
            r#""회"*"#,
            "an explicit prefix on a single syllable is one star"
        );
        assert_eq!(
            translated("회의 AND 자료 OR NOT NEAR").0,
            r#""회의" "and" "자료" "or" "not" "near""#
        );
        assert_eq!(
            translated(r#"회의" OR "x"#).0,
            r#""회의" "or" "x""#,
            "quotes cannot close the phrase"
        );
        assert_eq!(translated("col:회의 (자료)").0, r#""col 회의" "자료""#);
        assert_eq!(
            translated("ＵＳＢ").0,
            r#""usb""#,
            "the query is normalized like the text"
        );
        assert_eq!(translated("ㅋㅋㅋㅋㅋ").0, r#""ㅋㅋ""#);
        assert_eq!(translated("에usb").0, r#""usb""#);
        assert_eq!(translate_query("에usb")[0].must_contain, ["에usb"]);
        assert_eq!(
            translate_query("에").len(),
            1,
            "a single syllable alone is kept"
        );
        assert!(translate_query("에")[0].must_contain.is_empty());
    }
}

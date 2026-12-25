//! Jira wiki markup, the notation of `description` and comment `body` in REST v2, as plain text.

/// The words of `wiki` without its markup, for search and citation.
///
/// Total and pure: every input gives an output, the same input the same output, with no lookup.
/// Markup it does not know, or an opener without its closer, stays as written. The content of
/// `{code}` and `{noformat}` stays as written but for the line breaks right after the opener and
/// right before the closer, on lines of its own after the block's title. Outside such a block a
/// run of empty lines is one empty line, and no empty line starts or ends the text. Every line
/// between a `{quote}` and the next one starts with `> `, and so does a `bq.` line.
pub(crate) fn plain(wiki: &str) -> String {
    let text = wiki.replace("\r\n", "\n").replace('\r', "\n");
    let chars: Vec<char> = text.chars().collect();
    let segments = segments(&chars);
    let marks: Vec<Vec<(usize, usize)>> = segments.iter().map(quotes).collect();
    // The first `{quote}` pairs with the second, the third with the fourth. One left over
    // quotes nothing and stays in its prose, where it is dropped as a macro.
    let mut pairs = marks.iter().map(Vec::len).sum::<usize>() / 2;
    let mut quoted = false;
    let mut out = Lines::default();
    for (at, (segment, marks)) in segments.iter().zip(marks).enumerate() {
        match segment {
            Segment::Prose(text) => {
                // The neighbors of a stretch of prose are blocks.
                let mut after = at > 0;
                let before = at + 1 < segments.len();
                let mut from = 0;
                for (start, end) in marks {
                    if !quoted && pairs == 0 {
                        break;
                    }
                    out.prose(prose(&text[from..start], after, false), quoted);
                    after = false;
                    if !quoted {
                        pairs -= 1;
                    }
                    quoted = !quoted;
                    from = end;
                }
                out.prose(prose(&text[from..], after, before), quoted);
            }
            Segment::Verbatim { title, body } => {
                let body = body.strip_prefix('\n').unwrap_or(body);
                let body = body.strip_suffix('\n').unwrap_or(body);
                for part in title.iter().map(String::as_str).chain([body]) {
                    if !part.is_empty() {
                        out.verbatim(part, quoted);
                    }
                }
            }
        }
    }
    out.text()
}

/// The lines of the text so far.
#[derive(Default)]
struct Lines {
    lines: Vec<String>,
    /// Whether the last line is an empty line of prose.
    blank: bool,
}

impl Lines {
    /// Adds lines of prose: an empty one neither starts the text nor follows another.
    fn prose(&mut self, lines: Vec<String>, quoted: bool) {
        for line in lines {
            if line.is_empty() && (self.blank || self.lines.is_empty()) {
                continue;
            }
            self.blank = line.is_empty();
            self.push(&line, quoted);
        }
    }

    /// Adds the lines of a block or of its title as they are.
    fn verbatim(&mut self, text: &str, quoted: bool) {
        for line in text.split('\n') {
            self.push(line, quoted);
        }
        self.blank = false;
    }

    /// The quote mark stands before a line inside a quote.
    fn push(&mut self, line: &str, quoted: bool) {
        self.lines.push(match (quoted, line) {
            (false, line) => line.to_string(),
            (true, "") => ">".to_string(),
            (true, line) => format!("> {line}"),
        });
    }

    fn text(mut self) -> String {
        if self.blank {
            self.lines.pop();
        }
        self.lines.join("\n")
    }
}

/// The lines of a stretch of prose, each without its markup and its trailing spaces. A run of
/// empty lines is one. The empty lines at its start and at its end go, but for one where a block
/// stands: the stretch lies `after` a block, `before` one or both. There only what is left of
/// the line of the block's macro goes, when it holds nothing.
///
/// A table row that does not end with a `|` and the lines that continue it are one row, as Jira
/// reads them, with a space for each line break. A line continues such a row when it is not
/// empty and starts with neither a `|` nor block markup.
fn prose(chars: &[char], after: bool, before: bool) -> Vec<String> {
    let text: String = chars.iter().collect();
    let mut rows: Vec<String> = vec![];
    // Whether the last of `rows` is a table row that does not end with a `|`.
    let mut open = false;
    for text in text.split('\n').map(str::trim) {
        let shape = shape(text);
        let continues =
            open && !text.is_empty() && !text.starts_with('|') && matches!(shape, Shape::Plain);
        match rows.last_mut() {
            Some(row) if continues => {
                row.push(' ');
                row.push_str(text);
            }
            _ => rows.push(text.to_string()),
        }
        open = (continues || matches!(shape, Shape::Row(_))) && !text.ends_with('|');
    }
    // A line of wiki text may give several: `\\` is a line break.
    let text = rows
        .iter()
        .map(|row| line(row))
        .collect::<Vec<_>>()
        .join("\n");
    let mut lines: Vec<&str> = text.split('\n').map(str::trim_end).collect();
    let blank = |line: Option<&&str>| line == Some(&"");
    if after && blank(lines.first()) {
        lines.remove(0);
    }
    if before && blank(lines.last()) {
        lines.pop();
    }
    lines.dedup_by(|line, last| line.is_empty() && last.is_empty());
    if !after && blank(lines.first()) {
        lines.remove(0);
    }
    if !before && blank(lines.last()) {
        lines.pop();
    }
    if let Some(first) = lines.iter_mut().find(|line| !line.is_empty()) {
        *first = first.trim_start();
    }
    lines.into_iter().map(str::to_string).collect()
}

/// The stretch that each `{quote}` of a stretch of prose takes out of it, where the quote opens
/// or closes. A `{quote}` in a line that block markup starts leaves the line whole: its stretch
/// is the empty one at the end of that line, and `inline` drops the macro. One that `inline`
/// reads as text or inside a link is none: after a `\`, inside `{{...}}`, a link or the braces
/// of another macro.
fn quotes(segment: &Segment) -> Vec<(usize, usize)> {
    let Segment::Prose(chars) = segment else {
        return vec![];
    };
    let mut found = vec![];
    let mut start = 0;
    for line in chars.split(|c| *c == '\n') {
        let end = start + line.len();
        let mut whole = None;
        let mut i = 0;
        while i < line.len() {
            if let Some(used) = literal(line, i) {
                i += used;
                continue;
            }
            i += match macro_at(&line[i..]) {
                Some(("quote", used)) => {
                    let whole = *whole.get_or_insert_with(|| {
                        let text: String = line.iter().collect();
                        !matches!(shape(text.trim()), Shape::Plain)
                    });
                    found.push(match whole {
                        true => (end, end),
                        false => (start + i, start + i + used),
                    });
                    used
                }
                Some((_, used)) => used,
                None => 1,
            };
        }
        start = end + 1;
    }
    found
}

/// How many characters at `line[i]` `inline` reads as text or as a link whatever macro they
/// hold: an escaped character or a line break, a link, `{{...}}` or a `{{` without its closer.
/// None when `inline` may read a macro there.
fn literal(line: &[char], i: usize) -> Option<usize> {
    let next = line.get(i + 1);
    match line[i] {
        '\\' if next.is_some_and(|n| *n == '\\' || ESCAPABLE.contains(*n)) => Some(2),
        '[' => link(&line[i..]).map(|(_, used)| used),
        '{' if next == Some(&'{') => {
            Some(span(line, i + 2, ['}', '}']).map_or(1, |close| close + 2 - i))
        }
        _ => None,
    }
}

/// How far an inline closer, a link or an image may lie from its opener: bounds the work per
/// character on hostile input.
const SPAN: usize = 500;
/// One character a bounded scan looked at, counted in tests to bound the work.
fn look(found: bool) -> bool {
    #[cfg(test)]
    tests::LOOKED.with(|looked| looked.set(looked.get() + 1));
    found
}

/// The macros the converter knows. `{name}` of any other name is prose, such as `{x}` or JSON.
const MACROS: [&str; 9] = [
    "code", "noformat", "quote", "panel", "color", "anchor", "toc", "section", "column",
];
/// The macros whose name counts in any letter case, as Jira reads `{CODE}` and `{NOFORMAT}`.
const ANY_CASE: [&str; 3] = ["code", "noformat", "quote"];
/// The characters that `\` makes literal.
const ESCAPABLE: &str = "*_+-^~?{}[]|!#";

enum Segment {
    Prose(Vec<char>),
    /// A `{code}` or `{noformat}` block.
    Verbatim {
        title: Option<String>,
        body: String,
    },
}

/// `{code}` and `{noformat}` blocks and the prose around them. A block runs from such a macro to
/// the next one of its name, and one without that closer is prose. A macro that `inline` reads
/// as text or inside a link is neither: after a `\`, inside `{{...}}` or a link.
fn segments(chars: &[char]) -> Vec<Segment> {
    // The start, the length and the name of each block macro. One pass reads the whole text as
    // prose, so a macro is a block macro or not whichever block is open: the cost stays linear.
    let mut found: Vec<(usize, usize, &str)> = vec![];
    let mut start: usize = 0;
    // A macro may end after its line.
    let mut next: usize = 0;
    for line in chars.split(|c| *c == '\n') {
        let mut i = next.saturating_sub(start);
        while i < line.len() {
            i += match literal(line, i) {
                Some(used) => used,
                None => match macro_at(&chars[start + i..]) {
                    Some((name @ ("code" | "noformat"), used)) => {
                        found.push((start + i, used, name));
                        used
                    }
                    _ => 1,
                },
            };
        }
        next = start + i;
        start += line.len() + 1;
    }
    let mut out = vec![];
    let mut prose = 0;
    let mut k = 0;
    while k < found.len() {
        let (open, used, name) = found[k];
        // A search that fails is the last one for its name: no later macro has it.
        let Some(close) = (k + 1..found.len()).find(|j| found[*j].2 == name) else {
            k += 1;
            continue;
        };
        if open > prose {
            out.push(Segment::Prose(chars[prose..open].to_vec()));
        }
        out.push(Segment::Verbatim {
            title: title(&chars[open..open + used]),
            body: chars[open + used..found[close].0].iter().collect(),
        });
        prose = found[close].0 + found[close].1;
        k = close + 1;
    }
    if prose < chars.len() {
        out.push(Segment::Prose(chars[prose..].to_vec()));
    }
    out
}

/// `{name}` or `{name:parameters}` of a known name at the start of `s`: the name as `MACROS`
/// writes it and the characters it takes.
fn macro_at(s: &[char]) -> Option<(&'static str, usize)> {
    if s.first() != Some(&'{') {
        return None;
    }
    let end = s.iter().take(300).position(|c| look(*c == '}'))?;
    let inner: String = s[1..end].iter().collect();
    let name = inner.split(':').next().unwrap_or_default();
    MACROS
        .into_iter()
        .find(|known| is_name(known, name.chars()))
        .map(|known| (known, end + 1))
}

/// Whether `written` is the name `known` of `MACROS`.
fn is_name(known: &str, written: impl Iterator<Item = char>) -> bool {
    let any_case = ANY_CASE.contains(&known);
    written
        .map(|c| if any_case { c.to_ascii_lowercase() } else { c })
        .eq(known.chars())
}

/// A line of prose by the block markup at its start.
enum Shape<'a> {
    /// A `----` line.
    Rule,
    Heading(&'a str),
    /// A `bq.` line.
    Quoted(&'a str),
    Item {
        /// 1 for the outermost list.
        level: usize,
        text: &'a str,
    },
    /// A table row: it starts with a separator and holds a cell.
    Row(&'a str),
    Plain,
}

/// `text` is trimmed.
fn shape(text: &str) -> Shape<'_> {
    if text.len() >= 4 && text.chars().all(|c| c == '-') {
        return Shape::Rule;
    }
    for level in 1..=6 {
        if let Some(rest) = text.strip_prefix(&format!("h{level}. ")) {
            return Shape::Heading(rest);
        }
    }
    // Jira quotes the line whatever follows the mark, a letter as well as a space.
    if let Some(rest) = text.strip_prefix("bq.").map(str::trim_start)
        && !rest.is_empty()
    {
        return Shape::Quoted(rest);
    }
    let marks = text
        .chars()
        .take_while(|c| matches!(c, '*' | '#' | '-'))
        .count();
    if marks > 0 && text[marks..].starts_with(' ') {
        return Shape::Item {
            level: marks,
            text: text[marks + 1..].trim_start(),
        };
    }
    // Decided without a scan of the row: `quotes` asks for the shape of a line too.
    if text.starts_with('|') && !matches!(text, "|" | "||") {
        return Shape::Row(text);
    }
    Shape::Plain
}

/// One line of prose: block markup at its start, then inline markup.
fn line(text: &str) -> String {
    let text = text.trim();
    match shape(text) {
        Shape::Rule => String::new(),
        Shape::Heading(rest) => inline(rest),
        Shape::Quoted(rest) => {
            let lines: Vec<String> = inline(rest)
                .split('\n')
                .map(|line| format!("> {line}"))
                .collect();
            lines.join("\n")
        }
        Shape::Item { level, text } => format!("{}- {}", "  ".repeat(level - 1), inline(text)),
        Shape::Row(row) => {
            let mut cells = pieces(&row.chars().collect::<Vec<_>>());
            // The row starts with a separator and may end with one. Every piece between two
            // separators is a cell, an empty one too: dropping it would shift the cells after it
            // under the wrong header.
            cells.remove(0);
            if cells.last().is_some_and(String::is_empty) {
                cells.pop();
            }
            // The row stays one line whatever a cell gives: the alias of a link may hold a
            // `\\`, and the title of a panel ends its line.
            let cells: Vec<String> = cells
                .iter()
                .map(|cell| inline(cell.trim()).replace('\n', " "))
                .collect();
            cells.join(" | ").trim().to_string()
        }
        Shape::Plain => inline(text),
    }
}

/// A table row split at each separator, `|` or the `||` of a header row, that is not escaped and
/// lies outside a link, a macro's braces and `{{...}}`. A forced line break `\\` outside those is
/// a space: the row stays one line.
fn pieces(row: &[char]) -> Vec<String> {
    let mut pieces = vec![];
    let mut piece = String::new();
    let mut i = 0;
    while i < row.len() {
        let through = match row[i] {
            '|' => {
                pieces.push(std::mem::take(&mut piece));
                i += if row.get(i + 1) == Some(&'|') { 2 } else { 1 };
                continue;
            }
            '\\' if row.get(i + 1) == Some(&'\\') => {
                piece.push(' ');
                i += 2;
                continue;
            }
            '\\' if i + 1 < row.len() => Some(1),
            '[' => link(&row[i..]).map(|(_, used)| used - 1),
            '{' if row.get(i + 1) == Some(&'{') => {
                span(row, i + 2, ['}', '}']).map(|end| end + 1 - i)
            }
            '{' => macro_at(&row[i..]).map(|(_, used)| used - 1),
            _ => None,
        };
        let next = i + through.unwrap_or(0) + 1;
        piece.extend(&row[i..next]);
        i = next;
    }
    pieces.push(piece);
    pieces
}

fn inline(text: &str) -> String {
    inline_chars(&text.chars().collect::<Vec<_>>())
}

fn inline_chars(s: &[char]) -> String {
    let mut out = String::new();
    let mut i = 0;
    // The index after the last line break or macro: emphasis may open there.
    let mut edge = 0;
    while i < s.len() {
        let c = s[i];
        let next = s.get(i + 1).copied();
        if let Some((text, used)) = braced(&s[i..]) {
            out.push_str(&text);
            i += used;
            edge = i;
            continue;
        }
        let replaced = match c {
            '\\' if next == Some('\\') => {
                edge = i + 2;
                Some(("\n".to_string(), 2))
            }
            '\\' => next
                .filter(|n| ESCAPABLE.contains(*n))
                .map(|n| (n.to_string(), 2)),
            '[' => link(&s[i..]),
            '!' if boundary(s, i) => image(&s[i..]),
            '{' if next == Some('{') => {
                span(s, i + 2, ['}', '}']).map(|end| (s[i + 2..end].iter().collect(), end + 2 - i))
            }
            '{' => macro_at(&s[i..])
                .filter(|(name, _)| *name != "code" && *name != "noformat")
                .map(|(name, used)| {
                    edge = i + used;
                    let title = (name == "panel").then(|| title(&s[i..i + used])).flatten();
                    (title.map(|t| t + "\n").unwrap_or_default(), used)
                }),
            // `__init__` and `**` are words, not emphasis.
            '*' | '_' if next == Some(c) => {
                let run = s[i..].iter().take_while(|m| **m == c).count();
                Some((s[i..i + run].iter().collect(), run))
            }
            '?' if next == Some('?') && opener(s, i, 2, edge) => (i + 2..s.len().min(i + SPAN))
                .find(|&j| look(s[j] == '?') && s.get(j + 1) == Some(&'?') && closes(s, j + 2))
                .map(|end| (inline_chars(&s[i + 2..end]), end + 2 - i)),
            '*' | '_' if opener(s, i, 1, edge) => {
                closer(s, i).map(|end| (inline_chars(&s[i + 1..end]), end + 1 - i))
            }
            _ => None,
        };
        match replaced {
            Some((text, used)) => {
                out.push_str(&text);
                i += used;
            }
            None => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// What Jira's visual editor stores for a mark that does not stand at the edge of a word: the
/// mark in braces before and after the words, and `{{{}words{}}}` for monospace.
const BRACED: [(&str, &str); 8] = [
    ("{*}", "{*}"),
    ("{_}", "{_}"),
    ("{-}", "{-}"),
    ("{+}", "{+}"),
    ("{^}", "{^}"),
    ("{~}", "{~}"),
    ("{??}", "{??}"),
    (MONOSPACE_OPEN, "{}}}"),
];
const MONOSPACE_OPEN: &str = "{{{}";

/// A brace form at the start of `s`: its words and the characters it takes. A braced mark
/// without its pair is taken alone, as written, so that the mark opens no emphasis.
fn braced(s: &[char]) -> Option<(String, usize)> {
    let starts = |s: &[char], form: &str| s.iter().copied().take(form.len()).eq(form.chars());
    let (open, close) = BRACED.into_iter().find(|(open, _)| starts(s, open))?;
    let from = open.len();
    let end =
        (from..s.len().min(from + SPAN)).find(|&j| look(s[j] == '{') && starts(&s[j..], close));
    match end {
        Some(end) if open == MONOSPACE_OPEN => {
            Some((s[from..end].iter().collect(), end + close.len()))
        }
        Some(end) => Some((inline_chars(&s[from..end]), end + close.len())),
        None if open == MONOSPACE_OPEN => None,
        None => Some((open.to_string(), from)),
    }
}

/// An image may open at the start or after a character that is not a letter or a digit.
fn boundary(s: &[char], i: usize) -> bool {
    i == 0 || !s[i - 1].is_alphanumeric()
}

/// What emphasis may follow, besides the start of its text, whitespace, a line break and a macro.
const BEFORE_EMPHASIS: &str = "([{\"'";
/// What emphasis may precede, besides the end of its text, whitespace, a line break and a macro.
const AFTER_EMPHASIS: &str = ".,;:!?)]}\"'";

/// An emphasis opener of `width` characters at `i`: at the edge of a word, so that the `_` of a
/// path or an address opens nothing, and before neither a space, itself nor `)`, as in `(*)`.
fn opener(s: &[char], i: usize, width: usize, edge: usize) -> bool {
    (i == edge || s[i - 1].is_whitespace() || BEFORE_EMPHASIS.contains(s[i - 1]))
        && s.get(i + width)
            .is_some_and(|c| !c.is_whitespace() && *c != s[i] && *c != ')')
}

/// The closer of the one-character opener at `i`: after a non-space, at the edge of a word, and
/// not the mark of a brace form, so that `*{*}words{*}*` closes at its last `*`.
fn closer(s: &[char], i: usize) -> Option<usize> {
    (i + 2..s.len().min(i + SPAN)).find(|&j| {
        look(s[j] == s[i])
            && !s[j - 1].is_whitespace()
            && !(s[j - 1] == '{' && s.get(j + 1) == Some(&'}'))
            && closes(s, j + 1)
    })
}

/// Whether emphasis may close before `s[at..]`.
fn closes(s: &[char], at: usize) -> bool {
    let rest = &s[at..];
    match rest.first() {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || AFTER_EMPHASIS.contains(*c)
                || rest.starts_with(&['\\', '\\'])
                || macro_starts(rest)
        }
    }
}

/// Whether `s` starts as a known macro does. It does not look for the `}`, which `macro_at`
/// does: this runs for each closer a scan tries.
fn macro_starts(s: &[char]) -> bool {
    s.first() == Some(&'{')
        && MACROS.iter().any(|name| {
            let after = 1 + name.len();
            s.len() > after
                && is_name(name, s[1..after].iter().copied())
                && matches!(s[after], ':' | '}')
        })
}

fn span(s: &[char], from: usize, close: [char; 2]) -> Option<usize> {
    (from..s.len().min(from + SPAN))
        .find(|&j| look(s[j] == close[0]) && s.get(j + 1) == Some(&close[1]))
}

/// The `title=` parameter of the macro opener `m`: `{name:p1|title=...|p3}`.
fn title(m: &[char]) -> Option<String> {
    let inner: String = m[1..m.len() - 1].iter().collect();
    let (_, parameters) = inner.split_once(':')?;
    parameters
        .split('|')
        .find_map(|part| part.strip_prefix("title="))
        .map(str::to_string)
}

/// `[target]`, `[alias|target]` or `[alias|target|tooltip]`, where the target is `~user`,
/// `^file`, `#anchor` or an address. Other brackets, such as `a[0]` or `[a|b|c]`, are prose.
/// The alias is inline text; the target stays as written.
fn link(s: &[char]) -> Option<(String, usize)> {
    let end = s.iter().take(SPAN).position(|c| look(*c == ']'))?;
    let inner: String = s[1..end].iter().collect();
    if inner.contains(['\n', '[']) {
        return None;
    }
    let parts: Vec<&str> = inner.split('|').map(str::trim).collect();
    let (alias, target) = match parts[..] {
        [target] => (None, target),
        [alias, target] | [alias, target, _] => (Some(alias), target),
        _ => return None,
    };
    let named = |mark: char| target.strip_prefix(mark).filter(|rest| !rest.is_empty());
    let shown = if let Some(name) = named('~') {
        format!("@{name}")
    } else if let Some(file) = named('^') {
        format!("[attachment: {file}]")
    } else if let Some(anchor) = named('#') {
        anchor.to_string()
    } else if is_url(target) {
        target.to_string()
    } else {
        return None;
    };
    // The alias holds no `[`, so its markup opens no link inside this one.
    let text = match alias {
        Some(alias) => format!("{} ({target})", inline(alias)),
        None => shown,
    };
    Some((text, end + 1))
}

/// `scheme://...`, `mailto:...` or `file:...`.
fn is_url(text: &str) -> bool {
    let scheme_rest = text.split_once("://").filter(|(scheme, rest)| {
        !rest.is_empty()
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    scheme_rest.is_some() || text.starts_with("mailto:") || text.starts_with("file:")
}

/// `!name!` or `!name|parameters!`, where the name holds no whitespace and the parameters are
/// `key=value` or `thumbnail` apart by commas, with whitespace only after a comma. Anything else
/// between two `!` is prose, such as `!git|tail -f!`.
fn image(s: &[char]) -> Option<(String, usize)> {
    let end = 1 + s[1..].iter().take(SPAN).position(|c| look(*c == '!'))?;
    let inner: String = s[1..end].iter().collect();
    let (name, parameters) = match inner.split_once('|') {
        Some((name, parameters)) => (name, Some(parameters)),
        None => (inner.as_str(), None),
    };
    let parameter = |part: &str| {
        part == "thumbnail"
            || part.split_once('=').is_some_and(|(key, value)| {
                !key.is_empty() && key.chars().all(char::is_alphanumeric) && !value.is_empty()
            })
    };
    let parameters = parameters.is_none_or(|parameters| {
        parameters.split(',').enumerate().all(|(at, part)| {
            let part = if at == 0 { part } else { part.trim_start() };
            !part.contains(char::is_whitespace) && parameter(part)
        })
    });
    (!name.is_empty() && !name.contains(char::is_whitespace) && parameters)
        .then(|| (format!("[image: {name}]"), end + 1))
}

#[cfg(test)]
mod tests;

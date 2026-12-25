//! The text of a Teams message body. Teams writes `content` as HTML for every message type but
//! `Text`, from a narrow set of elements: paragraphs and divs, line breaks, lists, tables, code
//! blocks, links, emoji images, mention spans and the blockquote of a quoted reply.

use std::borrow::Cow;

/// What a reader sees of `html`, as lines, and the message the body quotes.
///
/// - `br` breaks a line, and `p`, `div`, `li`, `tr`, `h1`…`h6`, `ul`, `ol`, `table`, `blockquote`,
///   `pre` and Teams' `codeblock` start and end one; a run of blank lines becomes one blank line,
///   except inside `pre` and `codeblock`, whose blank lines stay.
/// - Whitespace outside `pre` and `codeblock` collapses to one space, as a browser shows it; inside
///   them it stays, line breaks included, but for a line feed right after the start tag of `pre`,
///   which a browser drops. A table cell is set off from the cell before it by a space.
/// - An emoji, an `img` whose `itemtype` is `http://schema.skype.com/Emoji` or an `emoji` element, is
///   its `alt` text; any other image is `[image]`.
/// - A mention, a `span` whose `itemtype` is `http://schema.skype.com/Mention`, is its text.
/// - A quoted reply, a `blockquote` whose `itemtype` is `http://schema.skype.com/Reply`, goes with
///   everything it holds: the quoted message is an item of its own when the cache has it, and its
///   author and time are markup of the quote. One that does not end takes the rest of the body.
///   Any other `blockquote` stays.
/// - A link is its text. Comments, `script` and `style` are nothing.
/// - Character references (named: `amp`, `lt`, `gt`, `quot`, `apos`, `nbsp`; decimal and hex) are
///   decoded in text and in attribute values, after the tags are found, so that `&lt;b&gt;` stays
///   text. An unknown named reference stays as written.
/// - Tags are found as a browser finds them: not in a comment, not inside a quoted attribute value.
///   Markup that does not close is text to the end.
///
/// The text has no blank line at its start or its end, and each line, one of `pre` too, is trimmed
/// at its end. The second value is the `itemid` of the first quoted reply that has one that is not
/// blank: the id of the quoted message within the conversation.
pub(crate) fn text(html: &str) -> (String, Option<String>) {
    let mut page = Page::default();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        let (before, markup) = rest.split_at(at);
        let after = match Markup::parse(markup) {
            Markup::Text => {
                page.text(before);
                page.text("<");
                1
            }
            // The rest is scanned once and never again, so a body of open markup costs its length.
            Markup::Unclosed => break,
            Markup::Hidden(len) => {
                page.text(before);
                page.after_pre = false;
                len
            }
            Markup::Tag(tag, len) => {
                page.text(before);
                page.tag(&tag);
                len
            }
        };
        rest = &markup[after..];
    }
    page.text(rest);
    page.finish()
}

const EMOJI: &str = "http://schema.skype.com/Emoji";
/// What any image but an emoji stands as: a screenshot sent alone is a message too, and its `alt`
/// is a word such as `image` that Teams writes for every one.
const IMAGE: &str = "[image]";
const REPLY: &str = "http://schema.skype.com/Reply";

/// What stands at a `<`.
enum Markup<'a> {
    /// The `<` is text: no tag starts here.
    Text,
    /// A tag or a comment starts here and does not end.
    Unclosed,
    /// A comment, a doctype or a processing instruction of this many bytes.
    Hidden(usize),
    /// A tag of this many bytes.
    Tag(Tag<'a>, usize),
}

struct Tag<'a> {
    /// In lowercase.
    name: String,
    end: bool,
    /// Names and values as written, a value without its quotes.
    attributes: Vec<(&'a str, &'a str)>,
}

impl<'a> Markup<'a> {
    /// Reads `html`, which starts with `<`. Every byte that ends a name or a value is ASCII, so
    /// each slice below ends at a character boundary.
    fn parse(html: &'a str) -> Markup<'a> {
        let bytes = html.as_bytes();
        let hidden = |end: &str| match html.find(end) {
            Some(at) => Markup::Hidden(at + end.len()),
            None => Markup::Unclosed,
        };
        let end = match bytes.get(1) {
            Some(b'!') if html.starts_with("<!--") => return hidden("-->"),
            Some(b'!' | b'?') => return hidden(">"),
            Some(b'/') if bytes.get(2).is_some_and(u8::is_ascii_alphabetic) => true,
            Some(first) if first.is_ascii_alphabetic() => false,
            _ => return Markup::Text,
        };
        let named = if end { 2 } else { 1 };
        let mut at = named;
        while at < bytes.len()
            && !matches!(bytes[at], b'>' | b'/')
            && !bytes[at].is_ascii_whitespace()
        {
            at += 1;
        }
        let mut tag = Tag {
            name: html[named..at].to_ascii_lowercase(),
            end,
            attributes: Vec::new(),
        };
        loop {
            while at < bytes.len() && (bytes[at] == b'/' || bytes[at].is_ascii_whitespace()) {
                at += 1;
            }
            match bytes.get(at) {
                None => return Markup::Unclosed,
                Some(b'>') => return Markup::Tag(tag, at + 1),
                Some(_) => {}
            }
            // A name takes at least one byte, whatever it is, so that the loop moves on.
            let name = at;
            at += 1;
            while at < bytes.len()
                && !matches!(bytes[at], b'=' | b'>' | b'/')
                && !bytes[at].is_ascii_whitespace()
            {
                at += 1;
            }
            let name = &html[name..at];
            let mut value = "";
            let space = bytes[at..]
                .iter()
                .take_while(|byte| byte.is_ascii_whitespace())
                .count();
            if bytes.get(at + space) == Some(&b'=') {
                at += space + 1;
                while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                    at += 1;
                }
                let start = at;
                match bytes.get(at) {
                    Some(&quote @ (b'"' | b'\'')) => {
                        let Some(len) = html[start + 1..].find(char::from(quote)) else {
                            return Markup::Unclosed;
                        };
                        value = &html[start + 1..start + 1 + len];
                        at = start + len + 2;
                    }
                    _ => {
                        while at < bytes.len()
                            && bytes[at] != b'>'
                            && !bytes[at].is_ascii_whitespace()
                        {
                            at += 1;
                        }
                        value = &html[start..at];
                    }
                }
            }
            tag.attributes.push((name, value));
        }
    }
}

impl Tag<'_> {
    fn attribute(&self, name: &str) -> Option<Cow<'_, str>> {
        self.attributes
            .iter()
            .find(|(written, _)| written.eq_ignore_ascii_case(name))
            .map(|(_, value)| decode(value))
    }
}

/// The text as it grows, and where in the markup the reader is.
#[derive(Default)]
struct Page {
    /// Lines as written so far: blank lines not yet merged, line ends not yet trimmed.
    out: String,
    /// Whitespace was read since the last character of the current line.
    space: bool,
    /// How many `pre` and `codeblock` elements are open.
    verbatim: usize,
    /// Where in `out` the outermost open `pre` or `codeblock` began.
    opened: usize,
    /// The ranges of `out` that `pre` and `codeblock` hold, in order.
    kept: Vec<(usize, usize)>,
    /// The last token was the start tag of a `pre`.
    after_pre: bool,
    /// The element whose content is left out, and how many elements of its name are open in it.
    hidden: Option<(&'static str, usize)>,
    quoted: Option<String>,
}

impl Page {
    fn tag(&mut self, tag: &Tag<'_>) {
        self.after_pre = false;
        if let Some((name, open)) = &mut self.hidden {
            if tag.name == *name {
                *open = if tag.end { *open - 1 } else { *open + 1 };
                if *open == 0 {
                    self.hidden = None;
                }
            }
            return;
        }
        match tag.name.as_str() {
            "br" => {
                self.out.push('\n');
                self.space = false;
            }
            "script" if !tag.end => self.hidden = Some(("script", 1)),
            "style" if !tag.end => self.hidden = Some(("style", 1)),
            "blockquote" if !tag.end && tag.attribute("itemtype").as_deref() == Some(REPLY) => {
                self.end_line();
                self.hidden = Some(("blockquote", 1));
                if self.quoted.is_none() {
                    self.quoted = tag
                        .attribute("itemid")
                        .filter(|id| !id.trim().is_empty())
                        .map(Cow::into_owned);
                }
            }
            "img" | "emoji" if !tag.end => {
                if tag.name == "emoji" || tag.attribute("itemtype").as_deref() == Some(EMOJI) {
                    self.shown(&tag.attribute("alt").unwrap_or_default());
                } else {
                    self.shown(IMAGE);
                }
            }
            "td" | "th" => self.space = true,
            "pre" | "codeblock" => {
                self.end_line();
                if tag.end {
                    if self.verbatim == 1 {
                        self.kept.push((self.opened, self.out.len()));
                    }
                    self.verbatim = self.verbatim.saturating_sub(1);
                } else {
                    if self.verbatim == 0 {
                        self.opened = self.out.len();
                    }
                    self.verbatim += 1;
                    self.after_pre = tag.name == "pre";
                }
            }
            "p" | "div" | "li" | "tr" | "ul" | "ol" | "table" | "blockquote" | "h1" | "h2"
            | "h3" | "h4" | "h5" | "h6" => self.end_line(),
            _ => {}
        }
    }

    /// Text between tags, with its character references still in it.
    fn text(&mut self, raw: &str) {
        if self.hidden.is_none() {
            self.shown(&decode(raw));
        }
    }

    fn shown(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.verbatim > 0 {
            let text = if std::mem::take(&mut self.after_pre) {
                text.strip_prefix("\r\n")
                    .or_else(|| text.strip_prefix('\n'))
                    .unwrap_or(text)
            } else {
                text
            };
            self.out.push_str(text);
            return;
        }
        for c in text.chars() {
            if c.is_ascii_whitespace() {
                self.space = true;
                continue;
            }
            if self.space && self.in_line() {
                self.out.push(' ');
            }
            self.space = false;
            self.out.push(c);
        }
    }

    fn in_line(&self) -> bool {
        !self.out.is_empty() && !self.out.ends_with('\n')
    }

    fn end_line(&mut self) {
        if self.in_line() {
            self.out.push('\n');
        }
        self.space = false;
    }

    /// A blank line is one of `pre` or `codeblock` when the line feed that ends it is.
    fn finish(mut self) -> (String, Option<String>) {
        if self.verbatim > 0 {
            self.kept.push((self.opened, self.out.len()));
        }
        let mut text = String::with_capacity(self.out.len());
        let mut kept = self.kept.iter().peekable();
        let mut blanks = 0;
        let mut at = 0;
        for line in self.out.split('\n') {
            let end = at + line.len();
            at = end + 1;
            let line = line.trim_end();
            if !line.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                    text.extend(std::iter::repeat_n('\n', blanks));
                }
                blanks = 0;
                text.push_str(line);
                continue;
            }
            while kept.next_if(|(_, last)| *last <= end).is_some() {}
            if kept.peek().is_some_and(|(first, _)| *first <= end) {
                blanks += 1;
            } else {
                blanks = blanks.max(1);
            }
        }
        (text, self.quoted)
    }
}

/// `text` with its character references decoded.
fn decode(text: &str) -> Cow<'_, str> {
    let Some(first) = text.find('&') else {
        return Cow::Borrowed(text);
    };
    let mut decoded = String::with_capacity(text.len());
    decoded.push_str(&text[..first]);
    let mut rest = &text[first..];
    while let Some(at) = rest.find('&') {
        decoded.push_str(&rest[..at]);
        rest = &rest[at..];
        let (c, len) = reference(rest).unwrap_or(('&', 1));
        decoded.push(c);
        rest = &rest[len..];
    }
    decoded.push_str(rest);
    Cow::Owned(decoded)
}

/// The character of the reference that `text` starts with, and the bytes the reference takes.
/// None when `text`, which starts with `&`, starts with no reference to a character.
fn reference(text: &str) -> Option<(char, usize)> {
    // The longest reference read, `&#x10FFFF;`, has its `;` as the tenth byte.
    let end = text.bytes().take(10).position(|byte| byte == b';')?;
    let c = match &text[1..end] {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        name => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?).filter(|&c| c != '\0')?
        }
    };
    Some((c, end + 1))
}

#[cfg(test)]
mod tests {
    use super::text;

    fn shown(html: &str) -> String {
        text(html).0
    }

    #[test]
    fn character_references_are_decoded_and_never_make_a_tag() {
        assert_eq!(
            shown(
                "a &amp; b &lt;b&gt;c&lt;/b&gt; &quot;q&quot; &apos;s&apos; &#44608;&#xAE40;&#Xae40;"
            ),
            "a & b <b>c</b> \"q\" 's' 김김김"
        );
        assert_eq!(shown("x&nbsp;y"), "x\u{a0}y");
        assert_eq!(
            shown("&bogus; &amp &#; &#xZZ; &#1114112; &#55296; & end"),
            "&bogus; &amp &#; &#xZZ; &#1114112; &#55296; & end",
            "what is not a reference stays as written"
        );
    }

    #[test]
    fn paragraphs_and_line_breaks_become_lines() {
        assert_eq!(
            shown("<p>one</p><p>two<br>three</p><div>four</div><ul><li>five</li><li>six</li></ul>"),
            "one\ntwo\nthree\nfour\nfive\nsix"
        );
        assert_eq!(shown("<h1>Title</h1>body<BR/>more"), "Title\nbody\nmore");
    }

    #[test]
    fn a_run_of_blank_lines_becomes_one_blank_line() {
        assert_eq!(
            shown("<p>a</p><p>&nbsp;</p><p>&nbsp;</p><p>b</p>"),
            "a\n\nb"
        );
        assert_eq!(shown("a<br><br><br><br>b"), "a\n\nb");
        assert_eq!(shown("<p>&nbsp;</p><p>a</p><p><br></p>"), "a");
    }

    #[test]
    fn whitespace_collapses_as_a_browser_shows_it() {
        assert_eq!(
            shown("<p>  one \n\t two  <b> three</b> </p>\n<p> four</p>"),
            "one two three\nfour"
        );
    }

    #[test]
    fn a_mention_is_its_text_and_an_emoji_image_its_alt() {
        assert_eq!(
            shown(
                "<p>Sure &amp; thanks, <span itemtype=\"http://schema.skype.com/Mention\" itemscope itemid=\"0\">Dana Example</span>!</p><p>See you <img itemtype=\"http://schema.skype.com/Emoji\" alt=\"🙂\" src=\"https://example.com/e.png\"><br>at the door</p>"
            ),
            "Sure & thanks, Dana Example!\nSee you 🙂\nat the door"
        );
    }

    #[test]
    fn an_emoji_element_is_its_alt_and_another_image_stands_as_one() {
        assert_eq!(
            shown(
                "<p>ok <emoji id=\"1f642_slightlysmilingface\" alt=\"🙂\" title=\"Slightly smiling face\"></emoji> done</p>"
            ),
            "ok 🙂 done"
        );
        assert_eq!(
            shown("<p>see <img src=\"https://example.com/chart.png\" alt=\"chart\"> this</p>"),
            "see [image] this"
        );
        assert_eq!(
            shown("<IMG ItemType='http://schema.skype.com/Emoji' ALT='&#x1F642;'>"),
            "🙂",
            "names without regard to case, a single-quoted value, a reference in a value"
        );
    }

    #[test]
    fn a_quoted_reply_is_dropped_and_its_message_id_returned() {
        assert_eq!(
            text(
                "<blockquote itemscope itemtype=\"http://schema.skype.com/Reply\" itemid=\"1790000000002\"><strong itemprop=\"mri\" itemid=\"8:orgid:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\">Ann Example</strong><span itemprop=\"time\" itemid=\"1790000000002\"></span><p itemprop=\"preview\">Sure &amp; thanks</p></blockquote><p>Great, booked a table</p>"
            ),
            (
                "Great, booked a table".to_string(),
                Some("1790000000002".to_string())
            )
        );
    }

    #[test]
    fn a_quoted_reply_ends_at_its_own_end_tag() {
        assert_eq!(
            text(
                "<p>before</p><blockquote itemtype=\"http://schema.skype.com/Reply\" itemid=\"7\"><blockquote>inner</blockquote>still quoted</blockquote><p>after</p>"
            ),
            ("before\nafter".to_string(), Some("7".to_string()))
        );
    }

    #[test]
    fn the_first_of_two_quoted_replies_names_the_quoted_message() {
        assert_eq!(
            text(
                "<blockquote itemtype=\"http://schema.skype.com/Reply\" itemid=\"11\">one</blockquote><blockquote itemtype=\"http://schema.skype.com/Reply\" itemid=\"12\">two</blockquote>answer"
            ),
            ("answer".to_string(), Some("11".to_string()))
        );
    }

    #[test]
    fn a_quoted_reply_without_an_id_names_no_message() {
        for quote in [
            "<blockquote itemtype=\"http://schema.skype.com/Reply\">one</blockquote>answer",
            "<blockquote itemtype=\"http://schema.skype.com/Reply\" itemid=\" \">one</blockquote>answer",
            "<blockquote itemtype=\"http://schema.skype.com/Reply\" itemid>one</blockquote>answer",
        ] {
            assert_eq!(text(quote), ("answer".to_string(), None), "{quote}");
        }
    }

    #[test]
    fn a_quoted_reply_that_does_not_end_takes_the_rest() {
        assert_eq!(
            text(
                "<p>before</p><blockquote itemtype=\"http://schema.skype.com/Reply\" itemid=\"5\">quoted<p>and the rest</p>"
            ),
            ("before".to_string(), Some("5".to_string()))
        );
    }

    #[test]
    fn another_blockquote_stays() {
        assert_eq!(
            text("<blockquote><p>quoted words</p></blockquote><p>my answer</p>"),
            ("quoted words\nmy answer".to_string(), None)
        );
    }

    #[test]
    fn a_link_is_its_text() {
        assert_eq!(
            shown(
                "<p>See <a href=\"https://example.com/plan?a=1&amp;b=2\" title=\"x > y\">the plan</a> today</p>"
            ),
            "See the plan today",
            "a `>` inside a quoted attribute value does not end the tag"
        );
    }

    #[test]
    fn pre_and_codeblock_keep_their_whitespace() {
        assert_eq!(
            shown("<p>Code:</p><pre>fn main() {\n    let a  =  1;\n}</pre><p>end</p>"),
            "Code:\nfn main() {\n    let a  =  1;\n}\nend"
        );
        assert_eq!(
            shown(
                "<codeblock class=\"Rust\"><code>if a {<br>&nbsp;&nbsp;b();<br>}</code></codeblock>"
            ),
            "if a {\n\u{a0}\u{a0}b();\n}"
        );
        assert_eq!(
            shown("a</pre>  b   c"),
            "a\nb c",
            "an end tag without its start keeps nothing verbatim"
        );
    }

    #[test]
    fn the_blank_lines_of_pre_and_codeblock_stay_and_a_line_break_after_pre_is_not_shown() {
        assert_eq!(
            shown("<pre>def a():\n    pass\n\n\ndef b():  \n</pre><p>after</p>"),
            "def a():\n    pass\n\n\ndef b():\nafter"
        );
        assert_eq!(
            shown("<codeblock><code>a<br><br><br>b<br><br></code></codeblock><p>c</p>"),
            "a\n\n\nb\n\nc"
        );
        // A browser drops a line feed that follows the start tag of `pre` and nothing else.
        assert_eq!(shown("<p>Code:</p><pre>\ncode</pre>"), "Code:\ncode");
        assert_eq!(shown("<p>Code:</p><pre>&#10;\ncode</pre>"), "Code:\n\ncode");
        assert_eq!(
            shown("<p>Code:</p><pre><code>\ncode</code></pre>"),
            "Code:\n\ncode"
        );
        assert_eq!(
            shown("<pre>\n\n\na\n\n\n</pre>"),
            "a",
            "no blank line at either end"
        );
    }

    #[test]
    fn table_rows_are_lines_and_cells_are_set_apart() {
        assert_eq!(
            shown(
                "<table><tr><th>name</th><th>day</th></tr><tr><td>Dana</td><td>Monday</td></tr></table>"
            ),
            "name day\nDana Monday"
        );
    }

    #[test]
    fn comments_script_and_style_are_nothing() {
        assert_eq!(
            shown(
                "a<!-- hidden > <p>not a paragraph</p> --><script>var x = \"<p>\";</script><style>p { color: red }</style>b"
            ),
            "ab"
        );
        assert_eq!(shown("<!DOCTYPE html><?xml version=\"1.0\"?>c"), "c");
    }

    #[test]
    fn markup_that_does_not_close_is_text() {
        assert_eq!(shown("a < b and 1<2 <i>c</i>"), "a < b and 1<2 c");
        assert_eq!(shown("x <!-- an open note"), "x <!-- an open note");
        assert_eq!(
            shown("y <p class=\"a &amp; b"),
            "y <p class=\"a & b",
            "an attribute value whose quote never closes"
        );
        assert_eq!(shown("z <em"), "z <em");
    }

    #[test]
    fn elements_teams_writes_for_events_leave_their_text() {
        assert_eq!(
            shown("<ended/><partlist alt=\"\" count=\"2\"></partlist>"),
            ""
        );
        assert_eq!(
            shown(
                "<addmember><eventtime>1790000100006</eventtime><target>8:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd</target></addmember>"
            ),
            "17900001000068:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd"
        );
    }
}

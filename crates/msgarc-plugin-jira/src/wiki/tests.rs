use std::cell::Cell;

use super::*;

thread_local! {
    pub(super) static LOOKED: Cell<usize> = const { Cell::new(0) };
}

#[test]
fn each_kind_of_markup_becomes_its_words() {
    let cases: &[(&str, &str)] = &[
        (
            "*bold* and _em_ and ??cite?? and {{mono}}",
            "bold and em and cite and mono",
        ),
        ("-del- +ins+ ^sup^ ~sub~", "-del- +ins+ ^sup^ ~sub~"),
        (
            "snake_case_name and a-b-c and 2 * 3 * 4 and 1+1+1 and C:\\temp",
            "snake_case_name and a-b-c and 2 * 3 * 4 and 1+1+1 and C:\\temp",
        ),
        ("*bold _and em_ inside*", "bold and em inside"),
        ("ping [~ada] now", "ping @ada now"),
        (
            "see [the docs|https://example.com/x] and [https://example.com/y]",
            "see the docs (https://example.com/x) and https://example.com/y",
        ),
        (
            "[the docs|https://example.com/x|a tip]",
            "the docs (https://example.com/x)",
        ),
        (
            "!shot.png! and !a.png|width=100! and Wow! Really!",
            "[image: shot.png] and [image: a.png] and Wow! Really!",
        ),
        ("[^report.pdf]", "[attachment: report.pdf]"),
        ("line one\\\\line two", "line one\nline two"),
        ("h2. Title here\ntext", "Title here\ntext"),
        ("h6. Small", "Small"),
        ("bq. quoted words", "> quoted words"),
        ("* a\n** b\n# c\n- d\n#* e", "- a\n  - b\n- c\n- d\n  - e"),
        ("||h1||h2||\n|c1|*c2*|", "h1 | h2\nc1 | c2"),
        (
            "before {code:java}if (a*b*c) { x_y_z }{code} after",
            "before\nif (a*b*c) { x_y_z }\nafter",
        ),
        ("{code}[~ada] *not bold*{code}", "[~ada] *not bold*"),
        ("{noformat}*not bold*{noformat}", "*not bold*"),
        ("{quote}said it{quote}", "> said it"),
        ("{panel:title=Note|bgColor=#eee}body{panel}", "Note\nbody"),
        ("{color:red}warn{color} text", "warn text"),
        ("{anchor:top}{toc} start", "start"),
        ("{jira:DEMO-1} stays", "{jira:DEMO-1} stays"),
        (
            "unterminated *bold and {code} open",
            "unterminated *bold and {code} open",
        ),
        ("{\"json\": 1} stays", "{\"json\": 1} stays"),
        ("\\*literal\\* and \\[x\\]", "*literal* and [x]"),
        ("above\n----\nbelow", "above\n\nbelow"),
        ("a\n\n\n\n\nb", "a\n\nb"),
        ("a\r\nb\rc", "a\nb\nc"),
        ("  padded line   \nnext", "padded line\nnext"),
        ("한글 *굵게* 입니다", "한글 굵게 입니다"),
        ("日本語 _斜体_ 😀 *🙂*", "日本語 斜体 😀 🙂"),
    ];
    for (wiki, text) in cases {
        assert_eq!(plain(wiki), *text, "{wiki:?}");
    }
}

#[test]
fn the_title_of_a_panel_code_or_noformat_block_is_kept_whole() {
    for (wiki, text) in [
        (
            "{panel:title=Release: notes|bgColor=#eee}body{panel}",
            "Release: notes\nbody",
        ),
        (
            "{code:title=Example.java|borderStyle=solid}int x;{code}",
            "Example.java\nint x;",
        ),
        ("{code:java}int x;{code}", "int x;"),
        ("{noformat:title=Log: run 2}ok{noformat}", "Log: run 2\nok"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_code_block_keeps_its_blank_lines_trailing_spaces_and_indentation() {
    for (wiki, text) in [
        ("{code}\n  a\n\n\n\n  b  \n{code}", "  a\n\n\n\n  b  "),
        (
            "text  \n\n\n{noformat}\n\tx\n\n\ny\n{noformat}\n\n\nmore",
            "text\n\n\tx\n\n\ny\n\nmore",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn an_empty_line_before_or_after_a_code_block_is_kept_as_one() {
    for (wiki, text) in [
        ("say\n\n{code}\nx=1\n{code}", "say\n\nx=1"),
        ("{code}\nx=1\n{code}\n\nafter", "x=1\n\nafter"),
        (
            "say\n\n \n\n{code}x{code}\n\n\n\nafter",
            "say\n\nx\n\nafter",
        ),
        ("say\n\n{code:title=run.sh}x{code}", "say\n\nrun.sh\nx"),
        ("say\n{code}x{code}\nafter", "say\nx\nafter"),
        ("say {code}x{code} after", "say\nx\nafter"),
        (
            "{quote}\nsay\n\n{code}\nx=1\n{code}\n{quote}\nafter",
            "> say\n>\n> x=1\nafter",
        ),
        (
            "{quote}\n{noformat}x{noformat}\n\nsaid\n{quote}",
            "> x\n>\n> said",
        ),
        ("{code}a{code}\n\n\n{noformat}b{noformat}", "a\n\nb"),
        ("{code}a{code}\n{noformat}b{noformat}", "a\nb"),
        ("{code}a{code} {noformat}b{noformat}", "a\nb"),
        // No empty line starts or ends the text, and none stands twice around no block.
        ("\n\n{code}x{code}\n\n", "x"),
        ("a\n\n{code}{code}\n\nb", "a\n\nb"),
        ("{code}{code}\n\nb", "b"),
        ("a\n\n{code}{code}", "a"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn brackets_that_are_no_link_stay() {
    for (wiki, text) in [
        ("a[0] = b[i]", "a[0] = b[i]"),
        ("[ERROR] disk full", "[ERROR] disk full"),
        ("see [DEMO-1]", "see [DEMO-1]"),
        ("[#Setup steps]", "Setup steps"),
        ("[mailto:ada@example.com]", "mailto:ada@example.com"),
        ("[file:///srv/share/x.txt]", "file:///srv/share/x.txt"),
        ("[ftp://example.com/a]", "ftp://example.com/a"),
        ("[a://]", "[a://]"),
        ("levels [ERROR||WARN] ok", "levels [ERROR||WARN] ok"),
        ("[a|b|c] and [a|b]", "[a|b|c] and [a|b]"),
        (
            "[x|https://example.com|tip|more]",
            "[x|https://example.com|tip|more]",
        ),
        ("see a[b ||c d[#x] end", "see a[b ||c dx end"),
        (
            "see [a [b|https://example.com] c",
            "see [a b (https://example.com) c",
        ),
        ("[~] [^] [#] [|]", "[~] [^] [#] [|]"),
        (
            "[ops|#Setup] [log|^run.txt] [ask|~ada]",
            "ops (#Setup) log (^run.txt) ask (~ada)",
        ),
        (
            "[docs | https://example.com ]",
            "docs (https://example.com)",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn the_alias_of_a_link_loses_its_markup() {
    for (wiki, text) in [
        (
            "[*Release notes*|https://example.com/r]",
            "Release notes (https://example.com/r)",
        ),
        (
            "[_notes_|https://example.com/r]",
            "notes (https://example.com/r)",
        ),
        (
            "[{{run.sh}}|https://example.com/r]",
            "run.sh (https://example.com/r)",
        ),
        (
            "[the *new* docs|https://example.com/x|a tip]",
            "the new docs (https://example.com/x)",
        ),
        (
            "[*ops*|#Setup] [??log??|^run.txt]",
            "ops (#Setup) log (^run.txt)",
        ),
        (
            "|[*docs*|https://example.com]|ok|",
            "docs (https://example.com) | ok",
        ),
        (
            "[snake_case_name|https://example.com/_x_]",
            "snake_case_name (https://example.com/_x_)",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_table_cell_holds_its_links_and_monospace_whole() {
    for (wiki, text) in [
        (
            "|[docs|https://example.com]|ok|",
            "docs (https://example.com) | ok",
        ),
        ("|{{a|b}}|c|", "a|b | c"),
        ("|a[|b|", "a[ | b"),
        ("|a\\|b|c|", "a|b | c"),
        ("|a[0|b|c]|d|", "a[0 | b | c] | d"),
        ("|{panel:title=A|bgColor=red}text|b|", "A text | b"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_table_row_keeps_the_position_of_its_cells() {
    for (wiki, text) in [
        (
            "||Case||Threads||With cache||Without cache||Ratio||\n\
             |warm start| |640.5 ops/s|0.32 ops/s|2001x|",
            "Case | Threads | With cache | Without cache | Ratio\n\
             warm start |  | 640.5 ops/s | 0.32 ops/s | 2001x",
        ),
        ("|a| |b|", "a |  | b"),
        ("|a|\u{a0}|b|", "a |  | b"),
        (
            "|| ||Plan A||Plan B||\n||Search|ok|fails|",
            "| Plan A | Plan B\nSearch | ok | fails",
        ),
        (
            "above\n|| ||Plan A||Plan B||\n| |ok| |",
            "above\n| Plan A | Plan B\n| ok |",
        ),
        ("|a|b| |", "a | b |"),
        ("x\n| | |\ny", "x\n|\ny"),
        ("x\n| | | |\ny", "x\n|  |\ny"),
        ("|a|b", "a | b"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_forced_line_break_in_a_table_row_is_a_space() {
    for (wiki, text) in [
        (
            "||Name||Steps||Owner||\n|deploy|build\\\\push|ops|",
            "Name | Steps | Owner\ndeploy | build push | ops",
        ),
        ("|*Steps:*\\\\_first_|x|", "Steps: first | x"),
        ("|{*}a\\\\b{*}|c|", "a b | c"),
        ("|a\\\\|b|", "a | b"),
        ("|a\\\\\\|b|c|", "a |b | c"),
        // The words of monospace stay as written, in a row too.
        ("|{{a\\\\b}}|c|", "a\\\\b | c"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_line_break_that_the_content_of_a_cell_gives_is_a_space() {
    for (wiki, text) in [
        (
            "||Name||Steps||Owner||\n|deploy|[build\\\\push|https://example.com/y]|ops|",
            "Name | Steps | Owner\ndeploy | build push (https://example.com/y) | ops",
        ),
        (
            "|[first\\\\second|^run.txt]|x|",
            "first second (^run.txt) | x",
        ),
        (
            "|deploy|{panel:title=Note}build, then push|ops|",
            "deploy | Note build, then push | ops",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_table_row_runs_on_over_the_lines_that_continue_it() {
    for (wiki, text) in [
        (
            "||Name||Steps||\n|deploy|build\npush|\n|test|run|",
            "Name | Steps\ndeploy | build push\ntest | run",
        ),
        // A line that continues a row splits into cells as the row does.
        (
            "||Name||Steps (in\norder)||Owner||\n|deploy|build|ops|",
            "Name | Steps (in order) | Owner\ndeploy | build | ops",
        ),
        ("|a|one\ntwo\nthree|b|", "a | one two three | b"),
        ("|a|b  \n   c  |d|", "a | b c | d"),
        ("|a|*b*\n_c_|d|", "a | b c | d"),
        ("|a|b\nc\nd", "a | b c d"),
        ("{quote}\n|a|b\nc|\n{quote}\nafter", "> a | b c\nafter"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_table_row_ends_at_a_closing_bar_an_empty_line_the_next_row_or_block_markup() {
    for (wiki, text) in [
        // The paragraph right after a table is no cell of its last row.
        ("||h1||h2||\n|a|b|\nafter", "h1 | h2\na | b\nafter"),
        ("|a|b|  \nafter", "a | b\nafter"),
        ("|a|b\nc|\nafter", "a | b c\nafter"),
        ("|a|b\n\nafter", "a | b\n\nafter"),
        ("|a|b\n \t\nafter", "a | b\n\nafter"),
        ("|a|b\n|c|d|", "a | b\nc | d"),
        ("|a|b\n  |c|d", "a | b\nc | d"),
        ("|a|b\n|\nc", "a | b\n|\nc"),
        // Not measured on Jira: such a line stays a line of its own.
        ("|a|b\n* c\nd", "a | b\n- c\nd"),
        ("|a|b\nh2. c", "a | b\nc"),
        ("|a|b\nbq. c", "a | b\n> c"),
        ("|a|b\n----\nc", "a | b\n\nc"),
        // Only a table row runs on.
        ("x |a|b\nc", "x |a|b\nc"),
        ("* |a|b\nc", "- |a|b\nc"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn the_brace_forms_of_the_visual_editor_give_their_words() {
    for (wiki, text) in [
        (
            "It is {*}not yet reproduced{*}.",
            "It is not yet reproduced.",
        ),
        (
            "See {_}this{_}, un{*}believ{*}able",
            "See this, unbelievable",
        ),
        ("{-}old{-} {+}new{+} x{^}2{^} H{~}2{~}O", "old new x2 H2O"),
        ("{??}a source{??}", "a source"),
        ("{{{}run.sh{}}} and {{{}a_b_c{}}}", "run.sh and a_b_c"),
        (
            "{*}[docs|https://example.com]{*}",
            "docs (https://example.com)",
        ),
        ("{*}{_}both{_}{*} {*}one{*} {*}two{*}", "both one two"),
        ("{*}a{*}*b*", "ab"),
        ("|{*}head{*}|{{{}a|b{}}}|", "head | a|b"),
        // The words of monospace stay as written, in this form too.
        ("run {{{}*args*{}}} now", "run *args* now"),
        // `{{...}}` whose words start with `{}`.
        ("{{{}x}}", "{}x"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_brace_form_inside_the_mark_it_repeats_gives_its_words() {
    for (wiki, text) in [
        ("*{*}Summary:{*}*", "Summary:"),
        (
            "holds three *{*}separately{*}* optional lists",
            "holds three separately optional lists",
        ),
        ("a *{*}bold{*}* b *{*}more{*}* c", "a bold b more c"),
        ("_{_}slanted words{_}_ here", "slanted words here"),
        ("a _{_}one{_}_ b _{_}two{_}_ c", "a one b two c"),
        ("*{*}bold{*}* and _{_}slanted{_}_", "bold and slanted"),
        ("(*{*}bold{*}*)", "(bold)"),
        ("*a {*}b{*} c*", "a b c"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_brace_form_without_its_pair_on_the_line_stays_as_written() {
    for wiki in [
        "{*}x",
        "a {*} b",
        "{*}b* c",
        "a {_}b_ c",
        "{??}b?? c",
        "x{-}y {+}z",
        "{*}a\n{*}b",
        "{*}a{_}",
        "{{{}x",
    ] {
        assert_eq!(plain(wiki), wiki, "{wiki:?}");
    }
}

#[test]
fn every_quoted_line_starts_with_a_mark() {
    for (wiki, text) in [
        (
            "I disagree.\n{quote}\nIt works on my machine.\n\nAlways has.\n{quote}\nNot on mine.",
            "I disagree.\n> It works on my machine.\n>\n> Always has.\nNot on mine.",
        ),
        (
            "before {quote}said *it*{quote} after",
            "before\n> said it\nafter",
        ),
        (
            "{quote}a\n{code:title=run.sh}x = 1\n\ny = 2{code}\nb{quote}c",
            "> a\n> run.sh\n> x = 1\n>\n> y = 2\n> b\nc",
        ),
        ("{quote}\n* one\nbq. inner\n{quote}", "> - one\n> > inner"),
        ("{quote}one{quote}{quote}two{quote}", "> one\n> two"),
        ("{quote}{code}a  \n\n  b{code}{quote}", "> a  \n>\n>   b"),
        ("{quote}{quote}", ""),
        ("{code}{quote}x{quote}{code}", "{quote}x{quote}"),
        // Block markup right after the `{quote}` that opens is read.
        ("{quote}* one{quote}", "> - one"),
        ("{quote}h2. Title{quote} after", "> Title\nafter"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_line_that_starts_with_bq_and_a_full_stop_is_quoted_whatever_follows() {
    for (wiki, text) in [
        ("bq.Why not sooner?", "> Why not sooner?"),
        ("bq.but why", "> but why"),
        (
            "bq.\u{a0} It works on my machine.",
            "> It works on my machine.",
        ),
        ("bq.   said *it*", "> said it"),
        ("bq.. and so on", "> . and so on"),
        ("bq.{{run.sh}} fails", "> run.sh fails"),
        ("bq.{quote}x{quote}", "> x"),
        (
            "I disagree.\nbq.It works.\nNot here.",
            "I disagree.\n> It works.\nNot here.",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
    for wiki in [
        "bqx is no mark",
        "bq is no mark",
        "bq,Text",
        "see abq.Text",
        "a bq.b c",
        "bq.",
    ] {
        assert_eq!(plain(wiki), wiki, "{wiki:?}");
    }
}

#[test]
fn every_line_that_a_bq_line_gives_starts_with_a_mark() {
    for (wiki, text) in [
        (
            "bq. first part\\\\second part",
            "> first part\n> second part",
        ),
        ("bq.a\\\\\\\\b\nc", "> a\n>\n> b\nc"),
        ("{quote}\nbq. a\\\\b\n{quote}\nc", "> > a\n> > b\nc"),
        ("bq. {panel:title=Note}body{panel}", "> Note\n> body"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_quote_that_is_nested_or_not_closed_loses_no_word() {
    for (wiki, text) in [
        ("{quote}zebra quokka", "zebra quokka"),
        ("zebra {quote}quokka\nnumbat", "zebra quokka\nnumbat"),
        (
            "{quote}zebra{quote} quokka {quote}numbat",
            "> zebra\nquokka numbat",
        ),
        (
            "{quote}zebra {quote}quokka{quote} numbat{quote} wombat",
            "> zebra\nquokka\n> numbat\nwombat",
        ),
        ("{quote}zebra{code}quokka{code}", "zebra\nquokka"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn an_escaped_quote_macro_is_text_and_quotes_nothing() {
    for (wiki, text) in [
        (
            "Write \\{quote} on a line, the quoted words, then \\{quote} again.",
            "Write {quote} on a line, the quoted words, then {quote} again.",
        ),
        (
            "see {{\\{quote}}} and {{\\{quote}}}",
            "see \\{quote} and \\{quote}",
        ),
        ("\\{quote} {quote}said{quote}", "{quote}\n> said"),
        ("{quote}said \\{quote} too{quote}", "> said {quote} too"),
        ("zebra\\\\{quote}quokka{quote}", "zebra\n> quokka"),
        ("zebra\\\\\\{quote}quokka", "zebra\n{quote}quokka"),
        ("{{a {quote} b}} {quote}c{quote}", "a {quote} b\n> c"),
        // Inside the braces of another macro, `{quote` is that macro's.
        (
            "{panel:title=a{quote}b}body{panel} {quote}said{quote} after",
            "a{quote\nb}body\n> said\nafter",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn an_escaped_code_or_noformat_macro_is_text_and_opens_or_closes_no_block() {
    for (wiki, text) in [
        ("Type \\{code} then {code}x{code}", "Type {code} then\nx"),
        (
            "Write \\{code:zebra} then {code}x{code}",
            "Write {code:zebra} then\nx",
        ),
        (
            "Use \\{noformat} here, then {noformat}raw *x*{noformat}",
            "Use {noformat} here, then\nraw *x*",
        ),
        (
            "Use \\{noformat} and \\{noformat} as written.",
            "Use {noformat} and {noformat} as written.",
        ),
        (
            "{quote}\nI typed \\{code} here.\n{quote}\nMy answer: use {code}x{code}",
            "> I typed {code} here.\nMy answer: use\nx",
        ),
        (
            "Set \\{code:java} first.\n{quote}\nquoted words\n{quote}\nthen {code}y{code}",
            "Set {code:java} first.\n> quoted words\nthen\ny",
        ),
        (
            "|a|\\{code}|b|\n|c|{code}|d|",
            "a | {code} | b\nc | {code} | d",
        ),
        ("{code}a \\{code} b{code}", "a \\{code} b"),
        ("zebra\\\\{code}x{code}", "zebra\nx"),
        ("zebra\\\\\\{code}x{code}", "zebra\n{code}x{code}"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_code_or_noformat_macro_in_monospace_or_in_a_link_is_text_and_opens_or_closes_no_block() {
    for (wiki, text) in [
        (
            "see {{\\{code}}} then {code}x{code}",
            "see \\{code} then\nx",
        ),
        ("see {{{code}}} and {{{code}}}", "see {code} and {code}"),
        ("{{code}} or {code}x{code}", "code or\nx"),
        (
            "see [a{code}b|https://example.com] and {code}x{code}",
            "see a{code}b (https://example.com) and\nx",
        ),
        (
            "{noformat}a {{{noformat}}} b{noformat}",
            "a {{{noformat}}} b",
        ),
        (
            "{code}see [a{code}b|https://example.com]{code}",
            "see [a{code}b|https://example.com]",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn the_name_of_a_code_noformat_or_quote_macro_is_read_in_any_letter_case() {
    for (wiki, text) in [
        ("{CODE}\n  a_b_c *x* _y_\n{CODE}", "  a_b_c *x* _y_"),
        ("{NoFormat}*raw*{NOFORMAT}", "*raw*"),
        ("{code:java}x *y*{Code}", "x *y*"),
        ("{CODE:title=run.sh|borderStyle=solid}x{code}", "run.sh\nx"),
        ("{QUOTE}said it{quote}", "> said it"),
        (
            "{Quote}\nline one\nline two\n{QUOTE}\nafter",
            "> line one\n> line two\nafter",
        ),
        // A block closes on its own name, in any case, and on no other.
        (
            "{CODE}\n{NOFORMAT}\n*x*\n{NoFormat}\n{code}",
            "{NOFORMAT}\n*x*\n{NoFormat}",
        ),
        ("Type \\{CODE} then {Code}x{code}", "Type {CODE} then\nx"),
        ("say {CODE} and no more", "say {CODE} and no more"),
        // Emphasis closes before such a macro.
        ("* *bold*{QUOTE}x{QUOTE}", "- boldx"),
        // Not measured for the other macros: only the name as the converter knows it is one.
        (
            "{COLOR:red}warn{COLOR} {Panel}x{Panel}",
            "{COLOR:red}warn{COLOR} {Panel}x{Panel}",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_double_brace_without_its_closer_hides_no_macro_right_after_its_first_brace() {
    for (wiki, text) in [
        (
            "Remove the {noformat}if (x) {{noformat} check, then *stop*.",
            "Remove the\nif (x) {\ncheck, then stop.",
        ),
        ("{code}fn f() {{code} done *now*", "fn f() {\ndone now"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_block_closes_at_the_next_macro_of_its_own_name_and_holds_the_other_as_written() {
    for (wiki, text) in [
        (
            "{code}\n{noformat}\nlog *line* one\n{noformat}\n{code}",
            "{noformat}\nlog *line* one\n{noformat}",
        ),
        (
            "{noformat}\n{code:java}\nint *x*;\n{code}\n{noformat}",
            "{code:java}\nint *x*;\n{code}",
        ),
        (
            "{code}see {noformat} *here*{code} and {noformat}raw *x*{noformat}",
            "see {noformat} *here*\nand\nraw *x*",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn a_quote_macro_breaks_no_list_item_heading_table_row_or_link() {
    for (wiki, text) in [
        ("* {quote}alpha{quote}", "- alpha"),
        ("h2. {quote}title{quote}", "title"),
        ("bq. {quote}x{quote}", "> x"),
        (
            "[{quote}x{quote}|https://example.com]",
            "x (https://example.com)",
        ),
        (
            "see [{quote}x{quote}|https://example.com] now",
            "see x (https://example.com) now",
        ),
        ("|{quote}alpha{quote}|beta|", "alpha | beta"),
        // A line that lies in the quote whole keeps its mark.
        (
            "{quote}\n* one\n|a|b|\nh2. t\n{quote}\nafter",
            "> - one\n> a | b\n> t\nafter",
        ),
        // The quote opens or closes at the end of such a line.
        (
            "* {quote}alpha\nbeta\n{quote}\ngamma",
            "- alpha\n> beta\ngamma",
        ),
        (
            "{quote}\nalpha\n* beta{quote}\ngamma",
            "> alpha\n> - beta\ngamma",
        ),
        ("|a|{quote}|\nb\n{quote}c", "a |\n> b\nc"),
        // A `{quote}` in a link pairs with none outside it.
        (
            "{quote}a [b{quote}|https://example.com] c{quote} d",
            "> a b (https://example.com) c\nd",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn an_image_takes_only_parameters_of_their_form() {
    for (wiki, text) in [
        ("!x.png|thumbnail! ok", "[image: x.png] ok"),
        ("!x.png|width=10,height=20!", "[image: x.png]"),
        ("!x.png|width=10, height=20,thumbnail!", "[image: x.png]"),
        (
            "run !git|tail the log then stop! ok",
            "run !git|tail the log then stop! ok",
        ),
        (
            "!x.png|alt=Login failure,width=10!",
            "!x.png|alt=Login failure,width=10!",
        ),
        ("!x.png|width =10!", "!x.png|width =10!"),
        ("!x.png|width!", "!x.png|width!"),
        ("!x.png|=10!", "!x.png|=10!"),
        ("!x.png|width=!", "!x.png|width=!"),
        ("!x.png|width=1,!", "!x.png|width=1,!"),
        ("!x.png|!", "!x.png|!"),
        ("!a b.png|width=1!", "!a b.png|width=1!"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn an_image_opens_only_at_the_start_or_after_what_is_no_letter_or_digit() {
    for (wiki, text) in [
        ("Hello!world! and v2!beta!", "Hello!world! and v2!beta!"),
        (
            "!shot.png! (!a.png!) and:!b.png!",
            "[image: shot.png] ([image: a.png]) and:[image: b.png]",
        ),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn emphasis_opens_and_closes_only_at_the_edge_of_a_word() {
    for (wiki, text) in [
        ("/var/log/_app_/x.log", "/var/log/_app_/x.log"),
        (
            "https://example.com/_foo_/bar",
            "https://example.com/_foo_/bar",
        ),
        ("Bar$Inner._init_(", "Bar$Inner._init_("),
        ("5*3*2=30 and a*b*c", "5*3*2=30 and a*b*c"),
        ("x *bold*-not and not-_em_ y", "x *bold*-not and not-_em_ y"),
        ("x ??cite??y", "x ??cite??y"),
        ("(*) note *bold*", "(*) note bold"),
        ("(_) and _em_ or (??) ??cite??", "(_) and em or (??) cite"),
        ("(*bold*) [_em_] {??cite??}", "(bold) [em] {cite}"),
        ("\"*bold*\" '_em_'", "\"bold\" 'em'"),
        (
            "*bold*, _em_; ??cite??: *b*! _e_? *x*.",
            "bold, em; cite: b! e? x.",
        ),
        (
            "{color:red}*warn*{color} and {quote}_said_{quote}",
            "warn and\n> said",
        ),
        ("*Steps:*\\\\_first_\\\\??last??", "Steps:\nfirst\nlast"),
        ("*a* *b*", "a b"),
        // A macro is an edge, a brace before the start of its name is not.
        ("*bold*{color:red}x{color}", "boldx"),
        ("*bold*{colorful} x", "*bold*{colorful} x"),
    ] {
        assert_eq!(plain(wiki), text, "{wiki:?}");
    }
}

#[test]
fn every_neighbor_of_a_marked_word_keeps_or_drops_its_markers_by_the_rule() {
    const AROUND: [&str; 7] = ["", "/", ".", ":", "$", "(", ")"];
    for mark in ["*", "_", "??"] {
        for before in AROUND {
            for after in AROUND {
                let wiki = format!("zebra {before}{mark}quokka{mark}{after} numbat");
                let opens = matches!(before, "" | "(");
                let closes = matches!(after, "" | "." | ":" | ")");
                let text = if opens && closes {
                    format!("zebra {before}quokka{after} numbat")
                } else {
                    wiki.clone()
                };
                assert_eq!(plain(&wiki), text, "{wiki:?}");
            }
        }
    }
}

#[test]
fn a_run_of_markers_opens_no_emphasis() {
    for wiki in ["__init__", "**not bold**", "a __b__ c"] {
        assert_eq!(plain(wiki), wiki, "{wiki:?}");
    }
}

#[test]
fn a_lone_markup_character_stays() {
    for wiki in [
        "-", "*", "_", "[", "]", "!", "{", "{{", "??", "|", "||", "\\", "h1.", "bq.",
    ] {
        assert_eq!(plain(wiki), wiki, "{wiki:?}");
    }
}

/// xorshift64: the same seed gives the same inputs on every machine.
fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn damaged_markup_never_panics() {
    let corpus = "h1. T\n* a *b* _c_ [~ada] [x|https://example.com] !i.png! [^f.pdf]\n\
                  ||h||h||\n|c|c|\n{code:rust}x{code} {noformat}y{noformat} {quote}q{quote}\n\
                  {panel:title=P}p{panel} {color:red}r{color} ??c?? {{m}} \\\\ \\* 한글 😀";
    let marks = [
        '{', '}', '[', ']', '!', '|', '\\', '*', '_', '?', '\n', '~', '^', '한',
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..300 {
        let mut chars: Vec<char> = corpus.chars().collect();
        for _ in 0..1 + next(&mut state) % 8 {
            let at = (next(&mut state) as usize) % (chars.len() + 1);
            let mark = marks[(next(&mut state) as usize) % marks.len()];
            chars.insert(at, mark);
        }
        for cut in 0..=chars.len() {
            let prefix: String = chars[..cut].iter().collect();
            plain(&prefix);
        }
        // Damage before or after a line of plain words takes none of them. A damaged line
        // that is a table row without its last `|` holds the line after it in its last cell.
        let text = format!(
            "zebra quokka\n{}\nnumbat wombat",
            chars.iter().collect::<String>()
        );
        let out = plain(&text);
        assert!(
            out.starts_with("zebra quokka\n")
                && (out.ends_with("\nnumbat wombat") || out.ends_with(" numbat wombat")),
            "{text:?} gave {out:?}"
        );
        // `[^f]` gives `[attachment: f]`: 12 characters, the most an opener adds.
        let openers = text.chars().filter(|c| matches!(c, '[' | '!')).count();
        assert!(
            out.chars().count() <= text.chars().count() + 12 * openers,
            "{text:?} gave {out:?}"
        );
    }
}

/// The count of `word` in `text`.
fn count(text: &str, word: &str) -> usize {
    text.matches(word).count()
}

/// The words of the tooltip of each `[alias|target|tip]` whose target is an address, an
/// anchor, an attachment or a user: the only words a link may drop.
fn tooltips(text: &str) -> String {
    let mut tips = String::new();
    for (open, _) in text.match_indices('[') {
        let Some(inner) = text[open + 1..].split(']').next() else {
            continue;
        };
        if inner.contains(['[', '\n']) || open + 1 + inner.len() == text.len() {
            continue;
        }
        let parts: Vec<&str> = inner.split('|').collect();
        let target = parts.get(1).map(|t| t.trim()).unwrap_or_default();
        let linked = target.starts_with("https://")
            || target.len() > 1 && target.starts_with(['#', '^', '~']);
        if parts.len() == 3 && linked {
            tips.push_str(parts[2]);
            tips.push(' ');
        }
    }
    tips
}

/// The words after each `=` of a `!name|parameters!` whose parameters are `key=value` pairs
/// or `thumbnail` apart by commas: the only words an image may drop.
fn image_values(text: &str) -> String {
    let mut values = String::new();
    for (open, _) in text.match_indices('!') {
        let Some(inner) = text[open + 1..].split('!').next() else {
            continue;
        };
        let Some((name, parameters)) = inner.split_once('|') else {
            continue;
        };
        let pairs: Vec<Option<(&str, &str)>> = parameters
            .split(',')
            .map(|part| match part.trim_start() {
                "thumbnail" => Some(("", "")),
                part => part
                    .split_once('=')
                    .filter(|_| !part.contains(char::is_whitespace)),
            })
            .collect();
        if name.is_empty() || name.contains(char::is_whitespace) || pairs.contains(&None) {
            continue;
        }
        for (_, value) in pairs.into_iter().flatten() {
            values.push_str(value);
            values.push(' ');
        }
    }
    values
}

/// The parameters of each `{code:...}` and `{noformat:...}` that is a macro: after no `\`,
/// outside `{{...}}` and outside a link. The only words a block may drop. It reads the text
/// by itself and not through `segments`, whose losses it must not excuse.
fn block_parameters(text: &str) -> String {
    let mut words = String::new();
    for line in text.split('\n') {
        let line: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < line.len() {
            let rest = &line[i..];
            let starts = |with: &str| rest.iter().copied().take(with.len()).eq(with.chars());
            let closed =
                || (2..rest.len().min(2 + SPAN)).find(|j| rest[*j..].starts_with(&['}', '}']));
            i += if rest[0] == '\\' {
                2
            } else if starts("{{") {
                closed().map_or(1, |close| close + 2)
            } else if rest[0] == '[' {
                link(rest).map_or(1, |(_, used)| used)
            } else if let Some(open) = ["{code:", "{noformat:"]
                .into_iter()
                .find(|open| starts(open))
            {
                let parameters = rest[open.len()..].iter().take_while(|c| **c != '}');
                words.extend(parameters);
                words.push(' ');
                open.len()
            } else {
                1
            };
        }
    }
    words
}

#[test]
fn punctuation_around_words_takes_none_of_them() {
    const WORDS: [&str; 6] = ["zebra", "quokka", "numbat", "wombat", "dingo", "koala"];
    let marks = [
        "!",
        "[",
        "]",
        "|",
        "||",
        "{",
        "}",
        "{{",
        "}}",
        "*",
        "_",
        "??",
        "~",
        "^",
        "#",
        "\\",
        "-",
        "+",
        "/",
        ".",
        ":",
        "$",
        "(",
        ")",
        " ",
        " ",
        " ",
        "\n",
        "|",
        "https://example.com/p",
        "{quote}",
        "{*}",
        "{_}",
        "{??}",
        "{{{}",
        "{}}}",
        "{code}",
        "{noformat}",
    ];
    const AROUND: [&str; 7] = ["", "/", ".", ":", "$", "(", ")"];
    const EMPHASIS: [&str; 3] = ["*", "_", "??"];
    const BRACES: [(&str, &str); 8] = [
        ("{*}", "{*}"),
        ("{_}", "{_}"),
        ("{-}", "{-}"),
        ("{+}", "{+}"),
        ("{^}", "{^}"),
        ("{~}", "{~}"),
        ("{??}", "{??}"),
        ("{{{}", "{}}}"),
    ];
    let mut state = 0x2545_f491_4f6c_dd1d;
    for _ in 0..20_000 {
        let mut wiki = String::new();
        for _ in 0..1 + next(&mut state) % 30 {
            let word = WORDS[(next(&mut state) as usize) % WORDS.len()];
            let other = WORDS[(next(&mut state) as usize) % WORDS.len()];
            let token = match next(&mut state) % 15 {
                0..=2 => word.to_string(),
                14 => match next(&mut state) % 9 {
                    0 => "\\{quote}".to_string(),
                    1 => "\\{code}".to_string(),
                    2 => format!("\\{{code:{word}}}"),
                    3 => "\\{noformat}".to_string(),
                    4 => format!("\\{{noformat:{word}}}"),
                    5 => format!("{{{{{{code:{word}}}}}}}"),
                    6 => format!("[{other}{{code:{word}}}|https://example.com/p]"),
                    7 => format!("{{noformat:{word}}}"),
                    _ => "{{{code}}}".to_string(),
                },
                13 => {
                    let mark = ["*", "_"][(next(&mut state) % 2) as usize];
                    format!("{mark}{{{mark}}}{word} {other}{{{mark}}}{mark}")
                }
                12 => {
                    let (open, close) = BRACES[(next(&mut state) as usize) % BRACES.len()];
                    format!("{open}{word} {other}{close}")
                }
                10 | 11 => {
                    let mut pick =
                        |from: &[&'static str]| from[(next(&mut state) as usize) % from.len()];
                    let (before, mark, after) = (pick(&AROUND), pick(&EMPHASIS), pick(&AROUND));
                    format!("{before}{mark}{word}{mark}{after}")
                }
                3 => format!("[{word}|https://example.com/p|{other}]"),
                4 => format!("[{word}|{other}|{word}]"),
                5 => format!(
                    "[{}{word}]",
                    ["~", "^", "#", "", "https://example.com/"][(next(&mut state) % 5) as usize]
                ),
                6 => format!("!{word}.png|width=10, alt={other}!"),
                7 => format!("!{word}|{other}!"),
                _ => marks[(next(&mut state) as usize) % marks.len()].to_string(),
            };
            wiki.push_str(&token);
        }
        let text = plain(&wiki);
        let tips = tooltips(&wiki) + &image_values(&wiki) + &block_parameters(&wiki);
        for word in WORDS {
            assert!(
                count(&text, word) + count(&tips, word) >= count(&wiki, word),
                "{word} lost: {wiki:?} gave {text:?}"
            );
        }
        // A macro after an odd count of `\` is escaped: its name is text.
        for name in ["quote", "code", "noformat"] {
            let escaped = wiki
                .match_indices(&format!("{{{name}"))
                .filter(|(at, _)| {
                    wiki[..*at].chars().rev().take_while(|c| *c == '\\').count() % 2 == 1
                })
                .count();
            assert!(
                count(&text, name) + count(&tips, name) >= escaped,
                "an escaped {{{name}}} lost: {wiki:?} gave {text:?}"
            );
        }
    }
}

#[test]
fn the_work_per_character_is_bounded() {
    for run in [
        "*a ".repeat(30_000),
        "[".repeat(50_000),
        "{{".repeat(20_000),
        "!".repeat(50_000),
        format!("|{}", "[".repeat(50_000)),
        "{".repeat(20_000),
        format!("{{code}}{}", "{".repeat(20_000)),
        format!("|{}", "{".repeat(20_000)),
        "{code}".repeat(4_000),
        format!("[{}|https://example.com/x] ", "*a ".repeat(150)).repeat(200),
        format!("{{*}}{}", "a ".repeat(300)).repeat(100),
        "{*}{_}{-}{+}{^}{~}{??}".repeat(3_000),
        "{{{}".repeat(20_000),
        "\\{code}".repeat(8_000),
        "{{{code}}} ".repeat(5_000),
        "[a{code}b|https://example.com] ".repeat(2_000),
        format!("{{code}}{}", "\\{code}".repeat(8_000)),
        format!("{{code}}{}", "[".repeat(50_000)),
        format!("{{code}}{}", "{{".repeat(20_000)),
        format!("{{noformat}}{}", "{code}x".repeat(8_000)),
        "{code:[}".repeat(6_000),
        // A row that holds a `{quote}`: `quotes` asks for the shape of its line.
        format!("|{{quote}}{}", "[".repeat(20_000)),
        format!("|{{QUOTE}}{}", "{".repeat(20_000)),
        format!("|{{quote}}{}", "{{{}".repeat(5_000)),
        format!("|{{quote}}{}\n", "[".repeat(450)).repeat(40),
        format!("|{}", "{{{}".repeat(5_000)),
        format!("|[{}|https://example.com] ", "{".repeat(470)).repeat(40),
        // Cells whose content gives line breaks.
        "|[a\\\\b|https://example.com] ".repeat(2_000),
        format!("|[{}|https://example.com]\n", "\\\\".repeat(230)).repeat(40),
        "|{panel:title=T}x".repeat(4_000),
        // A row that every line after it continues.
        format!("|a{}", "\nb [".repeat(10_000)),
        format!("|a{}", "\n[".repeat(25_000)),
        format!("|a{}", "\n{".repeat(10_000)),
        format!("|{{quote}}{}", "\n{{{}".repeat(5_000)),
        format!("|[{}\nx|https://example.com] ", "{".repeat(470)).repeat(40),
        format!("|a{}", format!("\n*_??{}??_* ", "[".repeat(480)).repeat(40)),
        "|a\n*b\n".repeat(10_000),
    ] {
        LOOKED.with(|looked| looked.set(0));
        plain(&run);
        let looked = LOOKED.with(Cell::get);
        let chars = run.chars().count();
        // `segments`, `quotes`, `pieces` and `inline` each read a character once and start
        // at most one scan of SPAN characters there. `inline` starts a second at a `{{{}`
        // without its closer, whose last two characters start none. A row and the lines
        // that continue it are one line to `pieces` and `inline`, joined without a scan.
        assert!(
            looked <= 4 * chars * SPAN,
            "{looked} looks for {chars} characters of {:?}",
            &run[..6]
        );
    }
}

#[test]
fn long_runs_of_openers_stay_as_written() {
    for run in [
        "*a ".repeat(30_000),
        "[".repeat(50_000),
        "{{".repeat(20_000),
        "!".repeat(50_000),
    ] {
        assert_eq!(plain(&run), run.trim_end());
    }
    let blocks = "{code}x{code}".repeat(5_000);
    assert_eq!(plain(&blocks), vec!["x"; 5_000].join("\n"));
}

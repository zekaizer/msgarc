//! How answers of the daemon read for people: the lines of a job report, of search hits and items,
//! of an evaluation, and the printable form of a text.

use std::io::Write;

use msgarc_core::control::Report;
use msgarc_core::{Error, query};

pub(crate) fn print_report(report: &Report) -> Result<(), Error> {
    for line in &report.ingest {
        let warnings = if line.warnings > 0 {
            format!(
                ", {} warnings (see plugin-{}.log in logs in the data folder)",
                line.warnings, line.source
            )
        } else {
            String::new()
        };
        match &line.error {
            None => out!("ingest {}: {} items{warnings}", line.source, line.items),
            Some(error) => out!(
                "ingest {}: failed, {} items kept{warnings}: {}",
                line.source,
                line.items,
                printable(error)
            ),
        }
    }
    if let Some(indexed) = report.indexed {
        out!("index: {indexed} items");
    }
    if let Some(embed) = &report.embed {
        match &embed.error {
            Some(error) => out!(
                "embed: failed, {} chunks embedded: {}",
                embed.embedded,
                printable(error)
            ),
            None => out!(
                "embed: {} chunks{}{}{}",
                embed.embedded,
                if embed.skipped > 0 {
                    format!(", {} refused by the endpoint", embed.skipped)
                } else {
                    String::new()
                },
                if embed.remaining > 0 {
                    format!(", {} remaining", embed.remaining)
                } else {
                    String::new()
                },
                if embed.limited {
                    ", stopped at max_runtime_minutes"
                } else {
                    ""
                }
            ),
        }
    }
    if report.cancelled {
        out!("cancelled: the daemon stopped the job at its last commit");
    }
    Ok(())
}

/// A table per ranking and question type: recall@10 over lines and over matched items, and MRR.
pub(crate) fn print_eval(result: &serde_json::Value) -> Result<(), Error> {
    let questions = result["questions"].as_array().cloned().unwrap_or_default();
    let mut types: Vec<String> = questions
        .iter()
        .map(|q| q["type"].as_str().unwrap_or("-").to_string())
        .collect();
    types.sort();
    types.dedup();
    types.push("all".to_string());
    out!(
        "{:<12} {:<9} {:>9} {:>14} {:>16} {:>7}",
        "type",
        "ranking",
        "questions",
        "recall@10 lines",
        "recall@10 matched",
        "MRR"
    );
    for kind in &types {
        let group: Vec<&serde_json::Value> = questions
            .iter()
            .filter(|q| kind == "all" || q["type"].as_str().unwrap_or("-") == kind)
            .collect();
        for ranking in ["keyword", "semantic", "hybrid"] {
            let scores: Vec<&serde_json::Value> = group
                .iter()
                .filter_map(|q| {
                    q["scores"]
                        .as_array()?
                        .iter()
                        .find(|s| s["ranking"] == ranking)
                })
                .collect();
            let mean = |key: &str| {
                scores.iter().filter_map(|s| s[key].as_f64()).sum::<f64>()
                    / scores.len().max(1) as f64
            };
            out!(
                "{kind:<12} {ranking:<9} {:>9} {:>14.3} {:>16.3} {:>7.3}",
                scores.len(),
                mean("recall_lines"),
                mean("recall_matched"),
                mean("reciprocal_rank")
            );
        }
    }
    let unavailable = questions
        .iter()
        .filter(|q| {
            q["scores"].as_array().is_some_and(|scores| {
                scores
                    .iter()
                    .any(|s| s["ranking"] == "semantic" && s["semantic"] != "ok")
            })
        })
        .count();
    if unavailable > 0 {
        out!("semantic search was not available for {unavailable} questions");
    }
    if let Some(skipped) = result["skipped"]
        .as_array()
        .filter(|skipped| !skipped.is_empty())
    {
        out!(
            "{} questions without a relevant item in the archive were left out",
            skipped.len()
        );
    }
    if let Some(agreement) = result["index"]["agreement"].as_f64() {
        out!(
            "vector index: the int8 scan with f32 rescoring holds {:.3} of the exact top 10, over {} query vectors",
            agreement,
            result["index"]["queries"]
        );
    }
    Ok(())
}

/// The answer of a tool as the daemon gave it, on one line.
pub(crate) fn print_json(result: serde_json::Value) -> Result<(), Error> {
    out!("{result}");
    Ok(())
}

/// One line per item that matched, with its id, time, container and sender: hit by hit, the anchor
/// first, then the other items of the hit that matched; each item once. Then a line for each hit too
/// large for an answer, for the number of matches where it is not the number of lines, for the cursor of the next page, for each list of
/// words the answer names and for each change that would match.
pub(crate) fn print_hits(result: &query::SearchResult) -> Result<(), Error> {
    let mut printed = std::collections::HashSet::new();
    for hit in &result.hits {
        let anchor = hit
            .lines
            .iter()
            .filter(|line| line.item_id == hit.anchor_item_id);
        let others = hit
            .lines
            .iter()
            .filter(|line| line.hit && line.item_id != hit.anchor_item_id);
        for line in anchor.chain(others) {
            if printed.insert(line.item_id) {
                print_line(line, hit.container.name.as_deref().unwrap_or_default())?;
            }
        }
    }
    for left_out in &result.hits_too_large {
        let item = left_out.anchor_item_id;
        out!(
            "(the hit at item {item} is too large for one answer: read it with msgarc context {item})"
        );
    }
    if result.truncated {
        out!("(more hits than fit in one answer)");
    }
    if let Some(note) = matches_note(result.matches, printed.len()) {
        out!("{note}");
    }
    if let Some(cursor) = &result.next_cursor {
        out!("(more with --cursor {cursor})");
    }
    if !result.words_in_no_text.is_empty() {
        out!("(in no text: {})", result.words_in_no_text.join(" "));
    }
    if !result.words_in_sender_names.is_empty() {
        let named: Vec<String> = result
            .words_in_sender_names
            .iter()
            .map(|named| {
                let more = if named.more { " and more" } else { "" };
                let names: Vec<String> = named.names.iter().map(|name| printable(name)).collect();
                format!("{} in {}{more}", named.word, names.join(", "))
            })
            .collect();
        out!("(in sender names: {})", named.join("; "));
    }
    if !result.words_in_container_names.is_empty() {
        out!(
            "(in container names: {})",
            result.words_in_container_names.join(" ")
        );
    }
    for change in &result.would_match {
        out!("(would match {})", change_flags(change));
    }
    for cold in &result.cold {
        out!(
            "(up to {} more in the cold source {}: search it with --source {})",
            cold.up_to,
            cold.source,
            cold.source
        );
    }
    Ok(())
}

/// The line for `matches` under `lines` printed lines, where it says more than the lines do.
fn matches_note(matches: Option<query::Matches>, lines: usize) -> Option<String> {
    match matches? {
        query::Matches::Total(count) if count != lines => Some(format!("(matches: {count})")),
        query::Matches::AtLeast(count) => Some(format!("(matches: at least {count})")),
        query::Matches::Total(_) => None,
    }
}

/// A change of `would_match` in the flags of `msgarc search`: `with --any, without --sender`.
fn change_flags(change: &query::Change) -> String {
    let mut with = Vec::new();
    if change.mode == Some(msgarc_core::search::Mode::Any) {
        with.push("--any".to_string());
    }
    if let Some(category) = &change.category {
        with.push(format!("--category {category}"));
    }
    let without: Vec<&str> = change
        .without
        .iter()
        .map(|arg| match arg {
            query::FilterArg::Source => "--source",
            query::FilterArg::Kind => "--kind",
            query::FilterArg::ContainerId => "--container",
            query::FilterArg::Sender => "--sender",
            query::FilterArg::Recipient => "--recipient",
            query::FilterArg::Folder => "--folder",
            query::FilterArg::Category => "--category",
            query::FilterArg::From => "--from",
            query::FilterArg::To => "--to",
        })
        .collect();
    let mut parts = Vec::new();
    if !with.is_empty() {
        parts.push(format!("with {}", with.join(" ")));
    }
    if !without.is_empty() {
        parts.push(format!("without {}", without.join(" ")));
    }
    parts.join(", ")
}

pub(crate) fn print_line(line: &query::Line, container: &str) -> Result<(), Error> {
    let title = line
        .title
        .as_ref()
        .map(|title| format!("[{}] ", printable(title)))
        .unwrap_or_default();
    let category = line
        .category
        .as_ref()
        .map(|category| format!("({category}) "))
        .unwrap_or_default();
    let edited = if line.edited_at.is_some() {
        " (edited)"
    } else {
        ""
    };
    let mut keys: Vec<String> = line
        .reactions
        .iter()
        .map(|reaction| match reaction.by.as_slice() {
            [] => format!("{} {}", reaction.key, reaction.count),
            by => format!("{} {}: {}", reaction.key, reaction.count, by.join(", ")),
        })
        .collect();
    if line.reactions_more > 0 {
        keys.push(format!("{} more keys", line.reactions_more));
    }
    let reactions = if keys.is_empty() {
        String::new()
    } else {
        format!(" {{{}}}", printable(&keys.join("; ")))
    };
    let text = if line.text_unavailable {
        "(text not readable now)".to_string()
    } else {
        printable(&line.text)
    };
    out!(
        "{} | {} | {} | {} | {category}{title}{text}{edited}{reactions}",
        line.item_id,
        line.ts,
        printable(container),
        printable(&line.sender)
    );
    Ok(())
}

/// `text` on one line that a terminal shows as written: each control character, line or paragraph
/// separator and bidirectional control becomes a space, and each run of whitespace one space. Every
/// string of the archive or of a plugin, and every error message of the daemon, goes through it
/// before it is printed for people; `--json` prints the strings as stored.
pub(crate) fn printable(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || msgarc_core::text::is_display_control(c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r47_the_note_on_matches_says_at_least_where_the_count_stopped() {
        use query::Matches::{AtLeast, Total};
        for (matches, lines, note) in [
            (Some(AtLeast(3)), 3, Some("(matches: at least 3)")),
            (Some(AtLeast(10_000)), 50, Some("(matches: at least 10000)")),
            (Some(Total(12)), 3, Some("(matches: 12)")),
            (Some(Total(3)), 3, None),
            (Some(Total(0)), 0, None),
            (None, 2, None),
        ] {
            assert_eq!(
                matches_note(matches, lines).as_deref(),
                note,
                "{matches:?} under {lines} lines"
            );
        }
    }
}

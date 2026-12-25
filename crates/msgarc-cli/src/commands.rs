//! The subcommands that work on the archive through the running daemon: one request each, its
//! answer printed, and the exit code the answer calls for.

use std::io::Write;
use std::process::ExitCode;

use msgarc_core::control::{self, Answer, Data, Request};
use msgarc_core::{Error, query};

use crate::args::{
    AttachmentCommand, ContextOptions, ItemConditions, PruneCommand, RunOptions, SearchOptions,
    SearchOrder, StageName, UsageBy,
};
use crate::client::{ask, ask_result, call};
use crate::output::{print_eval, print_hits, print_json, print_line, print_report, printable};

pub(crate) fn status(json: bool) -> Result<ExitCode, Error> {
    let mut failed = false;
    let code = call(&Request::Status, &mut |answer| {
        match answer {
            Answer::Ok {
                data: Data::Status(status),
                ..
            } if json => out!(
                "{}",
                serde_json::to_string(&status).expect("a status serializes")
            ),
            Answer::Ok {
                data: Data::Status(status),
                ..
            } => {
                out!("daemon: running, pid {}", status.pid);
                if let Some(embed) = &status.embed {
                    let rate = embed
                        .per_minute
                        .map(|rate| format!(", last run {rate:.1} chunks per minute"))
                        .unwrap_or_default();
                    out!(
                        "embed: {}, {} chunks without a vector{rate}",
                        embed.model_id.as_deref().unwrap_or("not run yet"),
                        embed.remaining
                    );
                    if let Some(problem) = &embed.problem {
                        out!(
                            "warning: semantic search is unavailable: {}",
                            printable(problem)
                        );
                    }
                }
                if let Some(http) = &status.http {
                    out!("mcp: http://{}/mcp", http.address);
                    if let Some(warning) = &http.warning {
                        out!("warning: {warning}");
                    }
                }
                for unmatched in &status.unmatched_self_names {
                    out!(
                        "warning: self_names of source {:?}: no item has a sender whose name holds {:?}",
                        unmatched.source,
                        unmatched.name
                    );
                }
                match &status.running {
                    Some(job) => {
                        let source = job
                            .source
                            .as_deref()
                            .map(|source| format!(" {source}"))
                            .unwrap_or_default();
                        let total = job
                            .total
                            .map(|total| format!(" of {total}"))
                            .unwrap_or_default();
                        out!("running: {}{source}, {}{total} items", job.stage, job.done)
                    }
                    None => out!("running: nothing"),
                }
                if status.queued > 0 {
                    out!("queued: {} jobs", status.queued);
                }
                for last in &status.last {
                    let source = last
                        .source
                        .as_deref()
                        .map(|source| format!(" {source}"))
                        .unwrap_or_default();
                    // The embed stage counts the chunks it embedded.
                    let unit = if last.stage == "embed" {
                        "chunks"
                    } else {
                        "items"
                    };
                    let items = last
                        .items
                        .map(|items| format!(", {items} {unit}"))
                        .unwrap_or_default();
                    let warnings = if last.warnings > 0 {
                        format!(", {} warnings", last.warnings)
                    } else {
                        String::new()
                    };
                    let error = last
                        .error
                        .as_deref()
                        .map(|error| format!(": {}", printable(error)))
                        .unwrap_or_default();
                    out!(
                        "last: {}{source} {} ({}) at {}{items}{warnings}{error}",
                        last.stage,
                        last.status,
                        last.trigger,
                        last.finished_at
                    );
                }
                for next in &status.next {
                    out!("next: {} at {}", next.entry, next.at);
                }
            }
            Answer::Error { error, .. } => {
                eprintln!("error: {}", printable(&error.message));
                failed = true;
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(code.unwrap_or(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }))
}

pub(crate) fn run(options: RunOptions) -> Result<ExitCode, Error> {
    let RunOptions {
        stages,
        source,
        full,
        reset_restrictions,
        reannotate,
        reembed,
        wait,
    } = options;
    let stages = stages
        .into_iter()
        .map(|stage| match stage {
            StageName::Ingest => control::StageName::Ingest,
            StageName::Index => control::StageName::Index,
            StageName::Embed => control::StageName::Embed,
        })
        .collect();
    let request = Request::Run {
        stages,
        source,
        full,
        reset_restrictions,
        reannotate,
        reembed,
        wait,
    };
    let mut failed = false;
    let code = call(&request, &mut |answer| {
        match answer {
            Answer::Progress { progress } => {
                let source = progress
                    .source
                    .map(|source| format!(" {source}"))
                    .unwrap_or_default();
                let total = progress
                    .total
                    .map(|total| format!(" of {total}"))
                    .unwrap_or_default();
                eprintln!("{}{source}: {}{total}", progress.stage, progress.done);
            }
            Answer::Ok {
                data: Data::Report { report },
                ..
            } => {
                print_report(&report)?;
                failed = report.failed();
            }
            Answer::Ok {
                data: Data::Queued { .. },
                ..
            } => out!("queued"),
            Answer::Ok { .. } => {}
            Answer::Error { error, .. } => {
                eprintln!("error: {}", printable(&error.message));
                failed = true;
            }
        }
        Ok(())
    })?;
    Ok(code.unwrap_or(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }))
}

pub(crate) fn search(options: SearchOptions) -> Result<ExitCode, Error> {
    let SearchOptions {
        query,
        limit,
        order,
        cursor,
        source,
        kind,
        container,
        sender,
        recipient,
        folder,
        category,
        from,
        to,
        any,
        json,
    } = options;
    // A search without words sends a blank query, which lists what the filters select.
    let mut args = query::SearchArgs::new(query.unwrap_or_default());
    args.order = order.map(|order| match order {
        SearchOrder::Relevance => query::Order::Relevance,
        SearchOrder::Oldest => query::Order::Oldest,
        SearchOrder::Newest => query::Order::Newest,
    });
    args.cursor = cursor;
    args.category = (!category.is_empty()).then_some(query::OneOrMany::Many(category));
    args.limit = limit;
    args.source = (!source.is_empty()).then_some(query::OneOrMany::Many(source));
    args.kind = (!kind.is_empty()).then_some(query::OneOrMany::Many(kind));
    args.container_id = (!container.is_empty()).then_some(query::OneOrMany::Many(container));
    args.sender = sender;
    args.recipient = recipient;
    args.folder = folder;
    args.from = from;
    args.to = to;
    if any {
        args.mode = msgarc_core::search::Mode::Any;
    }
    if json {
        return ask(query::Tool::Search, &args, print_json);
    }
    ask(query::Tool::Search, &args, |result: query::SearchResult| {
        print_hits(&result)
    })
}

pub(crate) fn context(options: ContextOptions) -> Result<ExitCode, Error> {
    let ContextOptions {
        item_id,
        before,
        after,
        thread,
        offset,
        json,
    } = options;
    let args = query::ContextArgs {
        item_id,
        before,
        after,
        thread,
        offset,
    };
    if json {
        return ask(query::Tool::Context, &args, print_json);
    }
    ask(
        query::Tool::Context,
        &args,
        |result: query::ContextResult| {
            let container = result.container.name.as_deref().unwrap_or_default();
            for line in &result.items {
                print_line(line, container)?;
            }
            if result.truncated {
                out!("(more items than fit in one answer)");
            }
            Ok(())
        },
    )
}

pub(crate) fn eval(queries: &[std::path::PathBuf]) -> Result<ExitCode, Error> {
    let mut list = Vec::new();
    for path in queries {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Io(format!("reading {}", path.display()), e))?;
        for (number, line) in text
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty())
        {
            match serde_json::from_str::<query::EvalQuery>(line) {
                Ok(question) => list.push(question),
                Err(error) => {
                    eprintln!("error: {}:{}: {error}", path.display(), number + 1);
                    return Ok(ExitCode::from(2));
                }
            }
        }
    }
    let mut code = ExitCode::SUCCESS;
    let sent = call(&Request::Eval { queries: list }, &mut |answer| {
        match answer {
            Answer::Ok {
                data: Data::Result { result },
                ..
            } => print_eval(&result)?,
            Answer::Error { error, .. } => {
                eprintln!("error: {}", printable(&error.message));
                code = ExitCode::FAILURE;
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(sent.unwrap_or(code))
}

pub(crate) fn usage(
    by: UsageBy,
    items: ItemConditions,
    limit: u32,
    json: bool,
) -> Result<ExitCode, Error> {
    let request = Request::Usage {
        selector: items.into(),
        by: match by {
            UsageBy::Source => msgarc_core::prune::By::Source,
            UsageBy::Sender => msgarc_core::prune::By::Sender,
            UsageBy::Folder => msgarc_core::prune::By::Folder,
            UsageBy::Mime => msgarc_core::prune::By::Mime,
            UsageBy::Month => msgarc_core::prune::By::Month,
        },
        limit,
    };
    ask_result(&request, |result| {
        if json {
            out!("{result}");
            return Ok(());
        }
        let usage: msgarc_core::prune::Usage = serde_json::from_value(result)
            .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
        for row in usage.rows.iter().chain(std::iter::once(&usage.total)) {
            out!(
                "{} | {} | {} | {} | {}",
                printable(&row.key),
                row.items,
                row.attachments,
                row.kept,
                row.bytes
            );
        }
        Ok(())
    })
}

pub(crate) fn prune(command: PruneCommand) -> Result<ExitCode, Error> {
    let (target, selector, how) = match command {
        PruneCommand::Items { items, how } => {
            (msgarc_core::prune::Target::Items, items.into(), how)
        }
        PruneCommand::Attachments { items, files, how } => (
            msgarc_core::prune::Target::Attachments(files.into()),
            items.into(),
            how,
        ),
    };
    let request = Request::Prune {
        request: Box::new(msgarc_core::prune::Request {
            target,
            selector,
            reason: how.reason,
            dry_run: how.dry_run,
        }),
    };
    let mut incomplete = false;
    let code = ask_result(&request, |result| {
        let report: msgarc_core::prune::Report = serde_json::from_value(result.clone())
            .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
        incomplete = !report.problems.is_empty();
        if how.json {
            out!("{result}");
            return Ok(());
        }
        out!(
            "{}: {} items, {} attachments",
            if report.dry_run {
                "would remove"
            } else {
                "removed"
            },
            report.items,
            report.attachments
        );
        out!(
            "originals: {} to delete ({} bytes), {} still needed by other attachments, {} in files of yours",
            report.originals,
            report.bytes,
            report.shared,
            report.referenced
        );
        if let Some(freed) = report.freed {
            out!("freed: {freed} bytes");
        }
        if report.pending > 0 {
            out!(
                "pending: {} originals wait for their plugin",
                report.pending
            );
        }
        for problem in &report.problems {
            out!("problem: {}", printable(problem));
        }
        Ok(())
    })?;
    Ok(if incomplete { ExitCode::FAILURE } else { code })
}

pub(crate) fn attachment(command: AttachmentCommand) -> Result<ExitCode, Error> {
    use msgarc_core::attachment::{CheckReport, Row};
    use msgarc_core::control::AttachmentCommand as Ask;

    #[derive(serde::Deserialize)]
    struct Found {
        attachments: Vec<Row>,
    }
    let print_rows = |json: bool| {
        move |result: serde_json::Value| -> Result<(), Error> {
            if json {
                out!("{result}");
                return Ok(());
            }
            let found: Found = serde_json::from_value(result)
                .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
            for row in found.attachments {
                out!(
                    "{} | {} | {} | {} | {} | {} | {} | {} | {}",
                    row.item_id,
                    row.pos,
                    row.ts,
                    printable(&row.source),
                    printable(row.sender.as_deref().unwrap_or_default()),
                    printable(&row.name),
                    row.mime.as_deref().map_or("-".to_string(), printable),
                    row.size.map_or("-".to_string(), |size| size.to_string()),
                    match (row.stored.as_deref(), row.inline) {
                        (Some(stored), true) => format!("{stored}, inline"),
                        (Some(stored), false) => stored.to_string(),
                        (None, true) => "not kept, inline".to_string(),
                        (None, false) => "not kept".to_string(),
                    }
                );
            }
            Ok(())
        }
    };
    match command {
        AttachmentCommand::List { item_id, json } => {
            let selector = msgarc_core::attachment::Selector {
                item: vec![item_id],
                ..Default::default()
            };
            let find = Ask::Find {
                selector,
                filter: Default::default(),
                limit: u32::MAX,
            };
            ask_attachment(find, print_rows(json))
        }
        AttachmentCommand::Find {
            items,
            files,
            limit,
            json,
        } => {
            let find = Ask::Find {
                selector: items.into(),
                filter: files.into(),
                limit,
            };
            ask_attachment(find, print_rows(json))
        }
        AttachmentCommand::Get { item_id, pos, out } => {
            // The daemon writes the file; it must not read the path against its own folder.
            let dir = std::path::absolute(&out)
                .map_err(|e| Error::Io(format!("resolving {}", out.display()), e))?;
            let Some(dir) = dir.to_str() else {
                eprintln!("error: {} is not valid Unicode", dir.display());
                return Ok(ExitCode::from(2));
            };
            let get = Ask::Get {
                item: item_id,
                pos,
                dir: dir.to_string(),
            };
            ask_attachment(get, |result| {
                out!(
                    "wrote {} ({} bytes)",
                    result["path"].as_str().unwrap_or_default(),
                    result["size"]
                );
                Ok(())
            })
        }
        AttachmentCommand::Check { items, json } => {
            let mut problems = false;
            let code = ask_attachment(
                Ask::Check {
                    selector: items.into(),
                },
                |result| {
                    let report: CheckReport = serde_json::from_value(result.clone())
                        .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
                    problems = !report.problems.is_empty();
                    if json {
                        out!("{result}");
                        return Ok(());
                    }
                    for problem in &report.problems {
                        out!(
                            "{} | {} | {} | {} | {}",
                            problem.item_id,
                            problem.pos,
                            printable(&problem.name),
                            problem.problem,
                            printable(&problem.detail)
                        );
                    }
                    out!("{} checked, {} ok", report.checked, report.ok);
                    Ok(())
                },
            )?;
            Ok(if problems { ExitCode::FAILURE } else { code })
        }
    }
}

/// Sends one attachment command to the daemon and hands its result to `print`.
fn ask_attachment(
    command: msgarc_core::control::AttachmentCommand,
    print: impl FnMut(serde_json::Value) -> Result<(), Error>,
) -> Result<ExitCode, Error> {
    let request = Request::Attachment {
        command: Box::new(command),
    };
    ask_result(&request, print)
}

//! The control channel: one request per connection, answered from the job queue, the query backend
//! or the state of the daemon.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::OptionalExtension;
use tokio::sync::{Notify, mpsc};

use crate::clock::Clock;
use crate::config::Config;
use crate::control::{
    Answer, Data, ErrorBody, LastLine, NextLine, Request, StageName, Status, Via,
};
use crate::pipeline::{self, IngestOptions, RunOptions, Stage};
use crate::platform::control;
use crate::scheduler;
use crate::store::Store;
use crate::{Error, Result};

use super::jobs::{Event, Outcome, Pending, Shared, Work, run_work};
use super::log::Log;
use super::queries::Queries;
use super::timestamp;

/// A client has this long to send its request line after it connected.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

async fn answer(connection: &mut control::Connection, answer: Answer) -> std::io::Result<()> {
    connection.send(&answer.line()).await
}

pub(super) async fn serve(
    mut connection: control::Connection,
    shared: Arc<Shared>,
    config: Arc<Config>,
    clock: Arc<dyn Clock + Send + Sync>,
    stop: Arc<Notify>,
    log: Arc<Log>,
    queries: Arc<Queries>,
) {
    // A client that connects and sends nothing does not hold its connection open.
    let Ok(Ok(line)) = tokio::time::timeout(REQUEST_TIMEOUT, connection.read_request()).await
    else {
        connection.finish().await;
        return;
    };
    if !connection.peer_is_same_user() {
        let _ = answer(
            &mut connection,
            Answer::error("peer", "the client runs as another user"),
        )
        .await;
        connection.finish().await;
        return;
    }
    let request: Request = match std::str::from_utf8(&line)
        .map_err(|_| "the request is not UTF-8".to_string())
        .and_then(|line| serde_json::from_str(line).map_err(|error| error.to_string()))
    {
        Ok(request) => request,
        Err(message) => {
            let _ = answer(&mut connection, Answer::error("bad_request", message)).await;
            connection.finish().await;
            return;
        }
    };
    match request {
        Request::Status => {
            let status = status(&shared, &config, clock.as_ref()).await;
            let reply = match status {
                Ok(status) => Answer::ok(Data::Status(Box::new(status))),
                Err(error) => Answer::error("failed", error.to_string()),
            };
            let _ = answer(&mut connection, reply).await;
        }
        Request::Query {
            tool,
            args,
            scope,
            via,
        } => {
            let reply = if via == Via::Http {
                Answer::error(
                    "bad_request",
                    "http is not an access path of the control channel",
                )
            } else {
                match queries.answer(via, scope.as_deref(), tool, args).await {
                    Ok(result) => Answer::ok(Data::Result { result }),
                    Err(error) => Answer::Error {
                        ok: crate::control::monostate::False,
                        error,
                    },
                }
            };
            let _ = answer(&mut connection, reply).await;
        }
        Request::Usage {
            selector,
            by,
            limit,
        } => {
            let reply = match queries.usage(selector, by, limit).await {
                Ok(result) => Answer::ok(Data::Result { result }),
                Err(error) => Answer::Error {
                    ok: crate::control::monostate::False,
                    error,
                },
            };
            let _ = answer(&mut connection, reply).await;
        }
        Request::Prune { request } => {
            let reason = request.reason.clone();
            let tool = match (&request.target, request.dry_run) {
                (_, true) => "prune_dry_run",
                (crate::prune::Target::Items, false) => "prune_items",
                (crate::prune::Target::Attachments(_), false) => "prune_attachments",
            };
            let outcome = run_work(&shared, Work::Prune(request)).await;
            // Before the answer: a client that went away still leaves its line.
            queries.audit.line(&match &outcome {
                Ok(report) => format!(
                    "via=cli scope=(unrestricted) tool={tool} items={} attachments={} originals={} freed={} reason={reason:?}",
                    report["items"], report["attachments"], report["originals"], report["freed"]
                ),
                Err(error) => format!(
                    "via=cli scope=(unrestricted) tool={tool} error={} reason={reason:?}",
                    error.code
                ),
            });
            let _ = answer(&mut connection, work_answer(outcome)).await;
        }
        Request::Compact => {
            let outcome = run_work(&shared, Work::Compact).await;
            let _ = answer(&mut connection, work_answer(outcome)).await;
        }
        Request::Attachment { command } => {
            let reply = match queries.attachments(*command).await {
                Ok(result) => Answer::ok(Data::Result { result }),
                Err(error) => Answer::Error {
                    ok: crate::control::monostate::False,
                    error,
                },
            };
            let _ = answer(&mut connection, reply).await;
        }
        Request::Eval { queries: list } => {
            let reply = match queries.evaluate(list).await {
                Ok(result) => Answer::ok(Data::Result { result }),
                Err(error) => Answer::Error {
                    ok: crate::control::monostate::False,
                    error,
                },
            };
            let _ = answer(&mut connection, reply).await;
        }
        Request::Stop => {
            let _ = answer(
                &mut connection,
                Answer::ok(Data::Stopping { stopping: true }),
            )
            .await;
            stop.notify_one();
        }
        Request::Run {
            stages,
            source,
            full,
            reset_restrictions,
            reannotate,
            reembed,
            wait,
        } => {
            if let Some(name) = &source {
                let problem = match config
                    .sources
                    .iter()
                    .find(|candidate| &candidate.name == name)
                {
                    None => Some(format!("there is no source named {name:?}")),
                    Some(candidate) if !candidate.enabled => {
                        Some(format!("source {name:?} is disabled"))
                    }
                    Some(_) => None,
                };
                if let Some(problem) = problem {
                    let _ = answer(&mut connection, Answer::error("unknown_source", problem)).await;
                    connection.finish().await;
                    return;
                }
            }
            if config.embed.is_none() && (reembed || stages.contains(&StageName::Embed)) {
                let problem = "embedding is off; add [embed] to the configuration";
                let _ = answer(&mut connection, Answer::error("embedding_off", problem)).await;
                connection.finish().await;
                return;
            }
            if reset_restrictions {
                // Restrictions that a run resets can make hidden items visible.
                queries.audit.line(&format!(
                    "via=cli run reset_restrictions source={}",
                    source.as_deref().unwrap_or("*")
                ));
            }
            let mut stages: Vec<Stage> = stages.into_iter().map(Stage::from).collect();
            stages.sort_by_key(|stage| *stage as u8);
            stages.dedup();
            let options = RunOptions {
                stages,
                source,
                ingest: IngestOptions {
                    full,
                    reset_restrictions,
                    reannotate,
                },
                embed: pipeline::embed::EmbedOptions { reembed },
            };
            let (sender, mut receiver) = mpsc::unbounded_channel();
            let pending = Pending {
                work: Work::Run(options),
                trigger: "cli",
                entries: vec![],
                waiters: if wait { vec![sender] } else { vec![] },
            };
            let submitted = shared.submit(pending);
            if matches!(submitted, Ok(true)) {
                log.line("run request joined an identical job that is queued or running");
            }
            if submitted.is_err() {
                let _ = answer(
                    &mut connection,
                    Answer::error("stopping", "the daemon is stopping"),
                )
                .await;
            } else if !wait {
                let _ = answer(&mut connection, Answer::ok(Data::Queued { queued: true })).await;
            } else {
                while let Some(event) = receiver.recv().await {
                    let (reply, last) = match event {
                        Event::Progress(progress) => (Answer::Progress { progress }, false),
                        Event::Done(Ok(Outcome::Report(report))) => {
                            (Answer::ok(Data::Report { report }), true)
                        }
                        Event::Done(Ok(Outcome::Result(result))) => {
                            (Answer::ok(Data::Result { result }), true)
                        }
                        Event::Done(Err(error)) => (
                            Answer::Error {
                                ok: crate::control::monostate::False,
                                error,
                            },
                            true,
                        ),
                    };
                    if answer(&mut connection, reply).await.is_err() || last {
                        break;
                    }
                }
            }
        }
    }
    connection.finish().await;
}

fn work_answer(outcome: std::result::Result<serde_json::Value, ErrorBody>) -> Answer {
    match outcome {
        Ok(result) => Answer::ok(Data::Result { result }),
        Err(error) => Answer::Error {
            ok: crate::control::monostate::False,
            error,
        },
    }
}

/// The embedding line of `status`, read from the archive.
fn embed_status(
    store: &Store,
    config: &Config,
    known: Option<String>,
) -> Result<crate::control::EmbedStatus> {
    let model_id = store.meta("embed.model_id")?;
    let (remaining, problem) = match &model_id {
        Some(model) => (
            pipeline::embed::pending(store, config, model)?.len() as i64,
            store
                .meta(&pipeline::embed::meta_key("changed", model))?
                .or(known),
        ),
        None => (0, None),
    };
    let per_minute = store
        .conn()
        .query_row(
            "SELECT items_in, finished_at - started_at FROM job_runs
             WHERE stage = 'embed' AND items_in > 0 AND finished_at > started_at ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
        .map(|(items, ms)| items as f64 * 60_000.0 / ms as f64);
    Ok(crate::control::EmbedStatus {
        model_id,
        remaining,
        problem,
        per_minute,
    })
}

async fn status(
    shared: &Shared,
    config: &Config,
    clock: &(dyn Clock + Send + Sync),
) -> Result<Status> {
    let (running, queued) = shared.activity();
    // A connection of its own, so that status answers while a job holds the write connection.
    let reading = {
        let config = config.clone();
        let known = shared.semantic.as_ref().and_then(|semantic| {
            semantic
                .known_problem()
                .or_else(|| semantic.last_fallback())
        });
        move || -> Result<_> {
            let store = Store::open(&config.db)?;
            let last = store.last_runs()?;
            let embed = match &config.embed {
                None => None,
                Some(_) => Some(embed_status(&store, &config, known)?),
            };
            let unmatched = crate::query::unmatched_self_names(&store, &config.sources)?;
            Ok((last, embed, unmatched))
        }
    };
    let (last, embed, unmatched) = tokio::task::spawn_blocking(reading).await.map_err(|e| {
        Error::Io(
            "reading the last runs".to_string(),
            std::io::Error::other(e),
        )
    })??;
    let now = timestamp(clock.now_ms());
    let tz = clock.time_zone();
    let entries = shared
        .entries
        .lock()
        .expect("the entries lock is not poisoned");
    let next = config
        .schedules
        .iter()
        .filter(|entry| config.runs(entry))
        .filter_map(|entry| {
            let at = scheduler::next_wake(
                entries.state.get(&entry.name).copied(),
                &entry.when,
                &tz,
                now,
                entry.retry_after,
            )?;
            Some(NextLine {
                entry: entry.name.clone(),
                at: crate::control::local_time(at.as_millisecond(), &tz),
            })
        })
        .collect();
    Ok(Status {
        pid: std::process::id(),
        http: shared.http.clone(),
        embed,
        running,
        queued,
        last: last
            .into_iter()
            .map(|run| LastLine::from_run(run, &tz))
            .collect(),
        next,
        unmatched_self_names: unmatched
            .into_iter()
            .map(|(source, name)| crate::control::SelfNameLine { source, name })
            .collect(),
    })
}

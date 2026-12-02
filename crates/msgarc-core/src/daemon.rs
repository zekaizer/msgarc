//! The daemon (`docs/design/daemon.md`): one per user, the only process that writes the archive.
//!
//! Threads: the job runner owns the write connection and runs one job at a time. A tokio runtime on
//! the calling thread serves the control channel and runs the scheduler.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusqlite::OptionalExtension;
use tokio::sync::{Notify, mpsc};

use crate::clock::Clock;
use crate::config::Config;
use crate::control::{
    Answer, Data, ErrorBody, LastLine, NextLine, ProgressLine, Report, Request, StageName, Status,
    Via,
};
use crate::embed::{Embedder, Pace};
use crate::pipeline::{self, IngestOptions, Job, Progress, RunOptions, Stage, run_stages};
use crate::platform::control::{self, ListenError};
use crate::query::{Allow, Archive, QueryError, Tool};
use crate::scheduler::{self, Decision};
use crate::search::semantic::SemanticService;
use crate::store::{ScheduleState, Store};
use crate::{Error, Result};

/// The scheduler wakes at least this often and reads the wall clock again, so that a missed time is
/// noticed soon after the computer wakes from sleep or the clock is set.
const MAX_SLEEP: Duration = Duration::from_secs(60);

/// A client has this long to send its request line after it connected.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Progress lines go out at most this often to a client that waits.
const PROGRESS_EVERY: Duration = Duration::from_millis(500);

/// Appends timestamped lines to a file in `<data folder>/logs/`. Item bodies never go there.
pub struct Log(Mutex<std::fs::File>);

impl Log {
    /// `daemon.log`.
    pub fn open(config: &Config) -> Result<Log> {
        Log::open_file(config, "daemon.log")
    }

    pub fn open_file(config: &Config, name: &str) -> Result<Log> {
        let folder = config.data_dir.join("logs");
        std::fs::create_dir_all(&folder)
            .map_err(|e| Error::Io(format!("creating {}", folder.display()), e))?;
        let path = folder.join(name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| Error::Io(format!("opening {}", path.display()), e))?;
        Ok(Log(Mutex::new(file)))
    }

    pub fn line(&self, message: &str) {
        let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
        let stamp = now.strftime("%Y-%m-%dT%H:%M:%S%.3f%:z");
        if let Ok(mut file) = self.0.lock() {
            // The log is diagnostics; a full disk must not stop the daemon.
            let _ = writeln!(file, "{stamp} {message}");
        }
    }
}

/// The read connections of the query operations. Each query takes one; at most `READERS` run at once
/// and the others wait.
struct Readers {
    db: std::path::PathBuf,
    idle: Mutex<Vec<Store>>,
    permits: Arc<tokio::sync::Semaphore>,
}

const READERS: usize = 4;

impl Readers {
    fn new(db: std::path::PathBuf) -> Readers {
        Readers {
            db,
            idle: Mutex::new(Vec::new()),
            permits: Arc::new(tokio::sync::Semaphore::new(READERS)),
        }
    }

    /// Runs `work` on a read connection, off the runtime thread.
    async fn with<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Store) -> T + Send + 'static,
    ) -> Result<T> {
        // The permit moves into the work: a caller that stops waiting does not free it early.
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .expect("never closed");
        let readers = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let pooled = readers
                .idle
                .lock()
                .expect("the reader lock is not poisoned")
                .pop();
            let store = match pooled {
                Some(store) => store,
                None => Store::open_read(&readers.db)?,
            };
            let out = work(&store);
            readers
                .idle
                .lock()
                .expect("the reader lock is not poisoned")
                .push(store);
            Ok(out)
        })
        .await
        .map_err(|e| Error::Io("running a query".to_string(), std::io::Error::other(e)))?
    }
}

/// Refused requests logged per minute at most; a flood of them must not fill the disk.
const REFUSALS_PER_MINUTE: u32 = 60;

/// Decides which refused requests get an audit line.
#[derive(Default)]
struct Throttle {
    window_start: i64,
    logged: u32,
    suppressed: u64,
}

impl Throttle {
    /// None when the refusal at `now_ms` is not logged; otherwise how many refusals of the previous
    /// window were not logged.
    fn admit(&mut self, now_ms: i64) -> Option<u64> {
        let elapsed = now_ms - self.window_start;
        if !(0..60_000).contains(&elapsed) {
            let dropped = std::mem::take(&mut self.suppressed);
            *self = Throttle {
                window_start: now_ms,
                logged: 1,
                suppressed: 0,
            };
            return Some(dropped);
        }
        if self.logged < REFUSALS_PER_MINUTE {
            self.logged += 1;
            Some(0)
        } else {
            self.suppressed += 1;
            None
        }
    }
}

/// Answers the query operations for every access path.
struct Queries {
    config: Arc<Config>,
    readers: Arc<Readers>,
    log: Arc<Log>,
    /// `audit.log` (R27): one line per query and per refused HTTP request, without item bodies.
    audit: Arc<Log>,
    clock: Arc<dyn Clock + Send + Sync>,
    refusals: Mutex<Throttle>,
    semantic: Option<Arc<SemanticService>>,
}

impl Queries {
    /// The scope a request gets: its own when it names one, everything for the CLI, and the default
    /// scope of stdio MCP, which allows no restriction when the configuration names none.
    fn resolve(
        &self,
        via: Via,
        scope: Option<&str>,
    ) -> std::result::Result<(String, Allow, bool), ErrorBody> {
        let named = |name: &str| {
            self.config
                .mcp
                .scopes
                .iter()
                .find(|scope| scope.name == name)
                .map(|scope| (scope.name.clone(), Allow::of(scope), scope.show_addresses))
                .ok_or_else(|| ErrorBody {
                    code: "unknown_scope".to_string(),
                    message: format!("there is no scope named {name:?} in the configuration"),
                })
        };
        match (scope, via) {
            (Some(name), _) => named(name),
            (None, Via::Cli) => Ok(("(unrestricted)".to_string(), Allow::All, true)),
            (None, _) => match &self.config.mcp.stdio_default_scope {
                Some(name) => named(name),
                None => Ok((
                    "(default)".to_string(),
                    Allow::Restrictions(Vec::new()),
                    false,
                )),
            },
        }
    }

    async fn answer(
        &self,
        via: Via,
        scope: Option<&str>,
        tool: Tool,
        args: serde_json::Value,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        // The query text is personal data; it is logged only when the configuration asks.
        let query = match (&args, tool) {
            (serde_json::Value::Object(args), Tool::Search) if self.config.audit.log_queries => {
                args.get("query").map(|query| format!(" query={query}"))
            }
            _ => None,
        }
        .unwrap_or_default();
        let audit = |name: &str, outcome: &str| {
            self.audit.line(&format!(
                "via={} scope={name} tool={} {outcome}{query}",
                via.as_str(),
                tool.as_str()
            ));
        };
        let (name, allow, addresses) = match self.resolve(via, scope) {
            Ok(resolved) => resolved,
            Err(error) => {
                // A name that no scope has may hold any character; quoted, it stays on its line.
                audit(
                    &scope.map_or("?".to_string(), |name| format!("{name:?}")),
                    &format!("error={}", error.code),
                );
                return Err(error);
            }
        };
        let sources = self.config.clone();
        let semantic = self.semantic.clone();
        let outcome = self
            .readers
            .with(move |store| {
                let archive = Archive {
                    store,
                    sources: &sources.sources,
                    tz: jiff::tz::TimeZone::system(),
                    semantic: semantic
                        .as_deref()
                        .map(|s| s as &dyn crate::query::SemanticSource),
                    addresses,
                };
                archive.call(&allow, tool, args)
            })
            .await;
        let error = |code: &str, message: String| ErrorBody {
            code: code.to_string(),
            message,
        };
        let result = match outcome {
            Ok(Ok((result, count))) => {
                audit(&name, &format!("results={count}"));
                return Ok(result);
            }
            Ok(Err(QueryError::BadArgument(message))) => error("bad_argument", message),
            Ok(Err(QueryError::NotFound(message))) => error("not_found", message),
            Ok(Err(failure @ QueryError::Archive(_))) => {
                if let QueryError::Archive(detail) = &failure {
                    self.log
                        .line(&format!("query {} failed: {detail}", tool.as_str()));
                }
                error("failed", failure.to_string())
            }
            Err(detail) => {
                self.log
                    .line(&format!("query {} failed: {detail}", tool.as_str()));
                error("failed", QueryError::Archive(detail).to_string())
            }
        };
        audit(&name, &format!("error={}", result.code));
        Err(result)
    }
}

impl Queries {
    /// The three rankings on every question of `list`, in its scope, and the index's agreement with an
    /// exact scan on the questions' query vectors.
    async fn evaluate(
        &self,
        list: Vec<crate::query::EvalQuery>,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        let mut scoped = Vec::new();
        for query in list {
            let (_, allow, _) = self.resolve(Via::Cli, query.scope.as_deref())?;
            scoped.push((query, allow));
        }
        let config = self.config.clone();
        let semantic = self.semantic.clone();
        let count = scoped.len();
        let outcome = self
            .readers
            .with(
                move |store| -> std::result::Result<serde_json::Value, String> {
                    let archive = Archive {
                        store,
                        sources: &config.sources,
                        tz: jiff::tz::TimeZone::system(),
                        semantic: semantic
                            .as_deref()
                            .map(|s| s as &dyn crate::query::SemanticSource),
                        // An evaluation scores rankings and returns no line.
                        addresses: false,
                    };
                    let mut questions = Vec::new();
                    let mut skipped = Vec::new();
                    let mut agreements = Vec::new();
                    for (query, allow) in &scoped {
                        match archive.evaluate(allow, query).map_err(|e| e.to_string())? {
                            Some(scores) => questions.push(serde_json::json!({
                                "id": query.id, "type": query.kind, "scores": scores,
                            })),
                            None => skipped.push(query.id.clone()),
                        }
                        if let Some(service) = &semantic
                            && let Some(text) = query.search.query.as_deref()
                            && let Ok((vector, index)) =
                                crate::query::SemanticSource::prepare(service.as_ref(), store, text)
                        {
                            agreements.push(
                                crate::search::vector::agreement(store, &index, &vector)
                                    .map_err(|e| e.to_string())?,
                            );
                        }
                    }
                    let agreement = (!agreements.is_empty())
                        .then(|| agreements.iter().sum::<f64>() / agreements.len() as f64);
                    Ok(serde_json::json!({
                        "questions": questions,
                        "skipped": skipped,
                        "index": {"queries": agreements.len(), "agreement": agreement},
                    }))
                },
            )
            .await;
        let failed = |message: String| ErrorBody {
            code: "failed".to_string(),
            message,
        };
        match outcome {
            Ok(Ok(result)) => {
                self.audit.line(&format!(
                    "via=cli scope=(per question) tool=eval results={count}"
                ));
                Ok(result)
            }
            Ok(Err(message)) => Err(failed(message)),
            Err(error) => Err(failed(error.to_string())),
        }
    }
}

impl Queries {
    /// Answers the attachment commands of the CLI. Reading an original starts its plugin, off the
    /// runtime thread and outside the job queue: it writes nothing to the archive.
    async fn attachments(
        &self,
        command: crate::control::AttachmentCommand,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        use crate::attachment::{self, AttachmentError};
        use crate::control::AttachmentCommand;

        let tool = command.tool();
        let config = self.config.clone();
        let blocking = |error: tokio::task::JoinError| {
            AttachmentError::Failed(Error::Io(
                "reading an original".to_string(),
                std::io::Error::other(error),
            ))
        };
        let tz = jiff::tz::TimeZone::system();
        let outcome: attachment::Result<(serde_json::Value, usize)> = async {
            match command {
                AttachmentCommand::Find {
                    selector,
                    filter,
                    limit,
                } => {
                    let rows = self
                        .readers
                        .with(move |store| {
                            attachment::find(store, &tz, &selector, &filter, limit as usize)
                        })
                        .await??;
                    Ok((serde_json::json!({"attachments": rows}), rows.len()))
                }
                AttachmentCommand::Get { item, pos, dir } => {
                    let dir = std::path::PathBuf::from(dir);
                    if !dir.is_absolute() {
                        return Err(AttachmentError::BadArgument(
                            "the folder to write to must be an absolute path".to_string(),
                        ));
                    }
                    let original = self
                        .readers
                        .with(move |store| attachment::original(store, item, pos))
                        .await??;
                    let (path, size) = tokio::task::spawn_blocking(move || {
                        let plugin = attachment::plugin_of(&config, &original.source)?;
                        attachment::export(&plugin, &original, &dir)
                    })
                    .await
                    .map_err(blocking)??;
                    Ok((serde_json::json!({"path": path, "size": size}), 1))
                }
                AttachmentCommand::Check { selector } => {
                    let list = self
                        .readers
                        .with(move |store| attachment::originals(store, &tz, &selector))
                        .await??;
                    let report = tokio::task::spawn_blocking(move || {
                        attachment::check(&list, &|source| attachment::plugin_of(&config, source))
                    })
                    .await
                    .map_err(blocking)?;
                    let ok = report.ok;
                    Ok((
                        serde_json::to_value(report).expect("a report serializes"),
                        ok,
                    ))
                }
            }
        }
        .await;
        let audit = |outcome: &str| {
            self.audit.line(&format!(
                "via=cli scope=(unrestricted) tool={tool} {outcome}"
            ));
        };
        match outcome {
            Ok((result, count)) => {
                audit(&format!("results={count}"));
                Ok(result)
            }
            Err(error) => {
                if let AttachmentError::Failed(detail) = &error {
                    self.log.line(&format!("{tool} failed: {detail}"));
                }
                audit(&format!("error={}", error.code()));
                Err(ErrorBody {
                    code: error.code().to_string(),
                    message: error.to_string(),
                })
            }
        }
    }
}

impl Queries {
    /// The attachments of the selected items by group (ADR 0009).
    async fn usage(
        &self,
        selector: crate::attachment::Selector,
        by: crate::prune::By,
        limit: u32,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        let outcome = self
            .readers
            .with(move |store| {
                crate::prune::usage(
                    store,
                    &jiff::tz::TimeZone::system(),
                    &selector,
                    by,
                    limit as usize,
                )
            })
            .await
            .map_err(crate::attachment::AttachmentError::Failed)
            .and_then(|usage| usage);
        let audit = |outcome: &str| {
            self.audit.line(&format!(
                "via=cli scope=(unrestricted) tool=usage {outcome}"
            ));
        };
        match outcome {
            Ok(usage) => {
                audit(&format!("results={}", usage.rows.len()));
                Ok(serde_json::to_value(usage).expect("usage serializes"))
            }
            Err(error) => {
                if let crate::attachment::AttachmentError::Failed(detail) = &error {
                    self.log.line(&format!("usage failed: {detail}"));
                }
                audit(&format!("error={}", error.code()));
                Err(ErrorBody {
                    code: error.code().to_string(),
                    message: error.to_string(),
                })
            }
        }
    }
}

impl crate::mcp::Backend for Queries {
    fn call(
        &self,
        caller: crate::mcp::Caller,
        tool: Tool,
        args: serde_json::Value,
    ) -> crate::mcp::BoxFuture<'_, std::result::Result<serde_json::Value, String>> {
        Box::pin(async move {
            self.answer(caller.via, caller.scope.as_deref(), tool, args)
                .await
                .map_err(|error| error.message)
        })
    }

    fn refused(&self, reason: &str, peer: std::net::SocketAddr) {
        let admitted = self
            .refusals
            .lock()
            .expect("the throttle lock is not poisoned")
            .admit(self.clock.now_ms());
        let Some(dropped) = admitted else { return };
        let dropped = if dropped > 0 {
            format!(" unlogged_before={dropped}")
        } else {
            String::new()
        };
        self.audit.line(&format!(
            "via=http refused=\"{reason}\" peer={peer}{dropped}"
        ));
    }
}

/// What waits in the queue or runs.
/// What a job does. Every job runs on the one connection that writes the archive.
#[derive(Debug, Clone, PartialEq)]
enum Work {
    Run(RunOptions),
    Prune(Box<crate::prune::Request>),
    Compact,
}

impl Work {
    /// The name `status` shows while the job has reported no progress.
    fn stage(&self) -> &'static str {
        match self {
            Work::Run(options) => options
                .stages
                .first()
                .map_or("ingest", |stage| stage.as_str()),
            Work::Prune(_) => "prune",
            Work::Compact => "compact",
        }
    }

    fn source(&self) -> Option<String> {
        match self {
            Work::Run(options) => options.source.clone(),
            Work::Prune(_) | Work::Compact => None,
        }
    }
}

/// How a job ended, for those who wait for it.
#[derive(Debug, Clone)]
enum Outcome {
    Report(Report),
    Result(serde_json::Value),
}

struct Pending {
    work: Work,
    trigger: &'static str,
    /// Schedule entries this job completes, with the scheduled instant (ms) of each.
    entries: Vec<(String, i64)>,
    waiters: Vec<mpsc::UnboundedSender<Event>>,
}

enum Event {
    Progress(ProgressLine),
    Done(std::result::Result<Outcome, ErrorBody>),
}

struct Running {
    pending: Pending,
    progress: Option<ProgressLine>,
    last_sent: Option<Instant>,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Pending>,
    running: Option<Running>,
    stopping: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    cancel: AtomicBool,
    schedule: Mutex<HashMap<String, ScheduleState>>,
    /// Entries whose job is queued or running.
    in_flight: Mutex<HashSet<String>>,
    /// The scheduler looks again when a job ends: a failure starts a retry wait.
    job_ended: Notify,
    /// Where MCP over HTTP listens, for `status`.
    http: Option<crate::control::HttpLine>,
    /// Semantic search, when embedding is on.
    semantic: Option<Arc<SemanticService>>,
}

impl Shared {
    /// Queues a job, or attaches its waiters to an identical one that is queued or running (the stages
    /// are idempotent, so the result is the same).
    /// Returns whether the job joined one that was already queued or running.
    fn submit(&self, pending: Pending) -> std::result::Result<bool, Pending> {
        let mut queue = self.queue.lock().expect("the queue lock is not poisoned");
        if queue.stopping {
            return Err(pending);
        }
        if let Some(running) = queue
            .running
            .as_mut()
            .filter(|running| running.pending.work == pending.work)
        {
            running.pending.waiters.extend(pending.waiters);
            running.pending.entries.extend(pending.entries);
            return Ok(true);
        }
        if let Some(queued) = queue
            .waiting
            .iter_mut()
            .find(|queued| queued.work == pending.work)
        {
            queued.waiters.extend(pending.waiters);
            queued.entries.extend(pending.entries);
            return Ok(true);
        }
        queue.waiting.push_back(pending);
        self.wake.notify_all();
        Ok(false)
    }
}

fn progress_line(progress: &Progress) -> ProgressLine {
    match progress {
        Progress::Ingest { source, items } => ProgressLine {
            stage: "ingest".into(),
            source: Some(source.clone()),
            done: *items,
            total: None,
        },
        Progress::Index { done, total } => ProgressLine {
            stage: "index".into(),
            source: None,
            done: *done,
            total: Some(*total),
        },
        Progress::Embed { done, total } => ProgressLine {
            stage: "embed".into(),
            source: None,
            done: *done,
            total: Some(*total),
        },
    }
}

/// The job runner: takes jobs from the queue until the daemon stops.
fn run_jobs(
    shared: &Shared,
    store: &Store,
    config: &Config,
    clock: &dyn Clock,
    log: &Log,
    pace: &Arc<Pace>,
) {
    loop {
        let (work, trigger, entries) = {
            let mut queue = shared.queue.lock().expect("the queue lock is not poisoned");
            while queue.waiting.is_empty() && !queue.stopping {
                queue = shared
                    .wake
                    .wait(queue)
                    .expect("the queue lock is not poisoned");
            }
            if queue.stopping {
                return;
            }
            let pending = queue.waiting.pop_front().expect("checked above");
            let picked = (
                pending.work.clone(),
                pending.trigger,
                pending.entries.clone(),
            );
            queue.running = Some(Running {
                pending,
                progress: None,
                last_sent: None,
            });
            picked
        };
        // The attempt is recorded before the work, so that a crash during it still starts a retry wait.
        let now = clock.now_ms();
        for (entry, _) in &entries {
            let mut schedule = shared
                .schedule
                .lock()
                .expect("the schedule lock is not poisoned");
            let state = schedule.entry(entry.clone()).or_default();
            state.last_attempt_at = Some(now);
            if let Err(error) = store.save_schedule_state(entry, *state) {
                log.line(&format!("saving the state of schedule {entry:?}: {error}"));
            }
        }
        log.line(&format!(
            "job started: trigger={trigger} {}",
            match &work {
                Work::Run(options) => {
                    format!("stages={:?} source={:?}", options.stages, options.source)
                }
                Work::Prune(request) => format!("prune dry_run={}", request.dry_run),
                Work::Compact => "compact".to_string(),
            }
        ));

        let report_progress = |progress: Progress| {
            let line = progress_line(&progress);
            let mut queue = shared.queue.lock().expect("the queue lock is not poisoned");
            let Some(running) = queue.running.as_mut() else {
                return;
            };
            running.progress = Some(line.clone());
            if running
                .last_sent
                .is_none_or(|sent| sent.elapsed() >= PROGRESS_EVERY)
            {
                running.last_sent = Some(Instant::now());
                running
                    .pending
                    .waiters
                    .retain(|waiter| waiter.send(Event::Progress(line.clone())).is_ok());
            }
        };
        let job = Job {
            trigger,
            cancel: &shared.cancel,
            progress: &report_progress,
        };
        let failed = |error: &dyn std::fmt::Display| {
            log.line(&format!("job failed: {error}"));
            ErrorBody {
                code: "failed".to_string(),
                message: error.to_string(),
            }
        };
        let result = match &work {
            Work::Run(options) => match run_stages(store, config, clock, options, &job, pace) {
                Ok(report) => {
                    let report = Report::from(&report);
                    log.line(&format!(
                        "job ended: failed={} cancelled={} indexed={:?} sources={}",
                        report.failed(),
                        report.cancelled,
                        report.indexed,
                        report
                            .ingest
                            .iter()
                            .map(|line| format!(
                                "{}:{}{}",
                                line.source,
                                line.items,
                                if line.error.is_some() { ":failed" } else { "" }
                            ))
                            .collect::<Vec<_>>()
                            .join(",")
                    ));
                    Ok(Outcome::Report(report))
                }
                Err(error) => Err(failed(&error)),
            },
            Work::Prune(request) => {
                let pruned = crate::prune::prune(
                    store,
                    clock,
                    &jiff::tz::TimeZone::system(),
                    request,
                    &|source| crate::attachment::discarder_of(config, source),
                );
                // The words of removed items leave the index now, not with the next scheduled run.
                let pruned = pruned.and_then(|report| {
                    if report.items > 0 && !report.dry_run {
                        pipeline::index::index(store, clock, &job)?;
                    }
                    Ok(report)
                });
                match pruned {
                    Ok(report) => {
                        log.line(&format!(
                            "job ended: prune items={} attachments={} originals={} freed={:?} pending={}",
                            report.items,
                            report.attachments,
                            report.originals,
                            report.freed,
                            report.pending
                        ));
                        Ok(Outcome::Result(
                            serde_json::to_value(report).expect("a report serializes"),
                        ))
                    }
                    Err(error @ crate::attachment::AttachmentError::Failed(_)) => {
                        Err(failed(&error))
                    }
                    Err(error) => Err(ErrorBody {
                        code: error.code().to_string(),
                        message: error.to_string(),
                    }),
                }
            }
            Work::Compact => {
                let size = || {
                    let mut wal = config.db.clone().into_os_string();
                    wal.push("-wal");
                    [config.db.as_path(), std::path::Path::new(&wal)]
                        .iter()
                        .filter_map(|path| std::fs::metadata(path).ok())
                        .map(|meta| meta.len())
                        .sum::<u64>()
                };
                let before = size();
                match store.compact() {
                    Ok(()) => {
                        let after = size();
                        log.line(&format!("job ended: compact before={before} after={after}"));
                        Ok(Outcome::Result(
                            serde_json::json!({"before": before, "after": after}),
                        ))
                    }
                    Err(error) => Err(failed(&error)),
                }
            }
        };

        let finished = {
            let mut queue = shared.queue.lock().expect("the queue lock is not poisoned");
            queue.running.take().expect("the runner set it").pending
        };
        let succeeded = match &result {
            Ok(Outcome::Report(report)) => !report.failed(),
            Ok(Outcome::Result(_)) => true,
            Err(_) => false,
        };
        for (entry, due) in &finished.entries {
            if succeeded {
                let mut schedule = shared
                    .schedule
                    .lock()
                    .expect("the schedule lock is not poisoned");
                let state = schedule.entry(entry.clone()).or_default();
                state.done_due_at = Some(state.done_due_at.map_or(*due, |done| done.max(*due)));
                if let Err(error) = store.save_schedule_state(entry, *state) {
                    log.line(&format!("saving the state of schedule {entry:?}: {error}"));
                }
            }
            shared
                .in_flight
                .lock()
                .expect("the in-flight lock is not poisoned")
                .remove(entry);
        }
        let embedded = matches!(&work, Work::Run(options)
            if options.stages.is_empty() || options.stages.contains(&Stage::Embed));
        if let Some(semantic) = shared.semantic.as_ref().filter(|_| embedded) {
            // The next semantic search loads the vectors as they are now and checks the model again.
            semantic.drop_index();
            semantic.forget_check();
        }
        for waiter in finished.waiters {
            let _ = waiter.send(Event::Done(result.clone()));
        }
        shared.job_ended.notify_one();
    }
}

/// Runs the daemon at the address of `MSGARC_CONTROL` or the default one, until a `stop` request or,
/// on Unix, SIGTERM or SIGINT. Returns when the job in progress has stopped at its last commit.
pub fn run(config: Config, clock: Arc<dyn Clock + Send + Sync>) -> Result<()> {
    crate::platform::restrict_new_files();
    run_at(config, clock, control::address(), true)
}

/// `run` at `address`. Without `signals` only a `stop` request ends it, so that a daemon inside a
/// test process leaves the process's signal handling alone.
pub fn run_at(
    config: Config,
    clock: Arc<dyn Clock + Send + Sync>,
    address: control::Address,
    signals: bool,
) -> Result<()> {
    let log = Arc::new(Log::open(&config)?);
    let result = serve_until_stopped(config, clock, log.clone(), address, signals);
    if let Err(error) = &result {
        // `msgarc start` shows this line when the detached daemon exits before it answers.
        log.line(&format!("daemon failed: {error}"));
    }
    result
}

fn serve_until_stopped(
    config: Config,
    clock: Arc<dyn Clock + Send + Sync>,
    log: Arc<Log>,
    address: control::Address,
    signals: bool,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Io("starting the runtime".to_string(), e))?;
    // The control address first: a second `msgarc daemon` is told that one is already running.
    let mut listener =
        runtime
            .block_on(control::listen(&address))
            .map_err(|error| match error {
                ListenError::AlreadyRunning => {
                    Error::Config(format!("a daemon is already running at {address}"))
                }
                ListenError::Other(message) => Error::Config(message),
            })?;
    let _archive = pipeline::lock_archive(&config)?;
    for warning in check_permissions(&config)? {
        log.line(&format!("warning: {warning}"));
    }
    let store = pipeline::open_store(&config)?;
    let interrupted = store.fail_interrupted_jobs(clock.now_ms())?;

    // A new entry is done up to its latest scheduled time: it runs from the next one on.
    let now = timestamp(clock.now_ms());
    let tz = jiff::tz::TimeZone::system();
    let mut schedule = HashMap::new();
    for entry in config.schedules.iter() {
        if !config.runs(entry) {
            log.line(&format!(
                "schedule {:?} is left out: its source {:?} is disabled",
                entry.name, entry.source
            ));
            continue;
        }
        let state = match store.schedule_state(&entry.name)? {
            Some(state) => state,
            None => {
                let done = scheduler::latest_due(&entry.when, &tz, now)
                    .map(jiff::Timestamp::as_millisecond);
                let state = ScheduleState {
                    done_due_at: done,
                    last_attempt_at: None,
                };
                store.save_schedule_state(&entry.name, state)?;
                state
            }
        };
        schedule.insert(entry.name.clone(), state);
    }

    log.line(&format!(
        "daemon started: pid={} control={address} archive={} interrupted_runs={interrupted}",
        std::process::id(),
        config.db.display()
    ));

    let http_listener = match &config.mcp.http {
        None => None,
        Some(http) => {
            let listener = runtime
                .block_on(tokio::net::TcpListener::bind(http.bind))
                .map_err(|e| Error::Io(format!("listening on mcp.http.bind {}", http.bind), e))?;
            let bound = listener
                .local_addr()
                .map_err(|e| Error::Io("reading the HTTP address".to_string(), e))?;
            let warning = (!bound.ip().is_loopback()).then(|| {
                format!(
                    "MCP over HTTP listens on {bound}, beyond loopback: tokens and answers cross the network in plaintext"
                )
            });
            log.line(&format!("mcp http listening on {bound}"));
            if let Some(warning) = &warning {
                log.line(&format!("warning: {warning}"));
            }
            Some((
                listener,
                crate::control::HttpLine {
                    address: bound.to_string(),
                    warning,
                },
            ))
        }
    };

    // One for the daemon: the embed stage and the searches together keep to `requests_per_minute`.
    let pace = Arc::new(Pace::new(
        config
            .embed
            .as_ref()
            .map_or(0, |settings| settings.requests_per_minute),
    ));
    let semantic = match &config.embed {
        None => None,
        Some(settings) => {
            if settings.base_url.starts_with("http://")
                && !crate::embed::is_loopback(&settings.base_url)
            {
                log.line(&format!(
                    "warning: the embedding endpoint {} is plaintext HTTP beyond loopback: chunks and queries cross the network unencrypted",
                    settings.base_url
                ));
            }
            Some(Arc::new(SemanticService::new(Embedder::sharing(
                settings,
                pace.clone(),
            )?)))
        }
    };
    let shared = Arc::new(Shared {
        queue: Mutex::new(Queue::default()),
        wake: Condvar::new(),
        cancel: AtomicBool::new(false),
        schedule: Mutex::new(schedule),
        in_flight: Mutex::new(HashSet::new()),
        job_ended: Notify::new(),
        http: http_listener.as_ref().map(|(_, line)| line.clone()),
        semantic: semantic.clone(),
    });
    let config = Arc::new(config);
    let runner = {
        let (shared, config, clock, log) =
            (shared.clone(), config.clone(), clock.clone(), log.clone());
        std::thread::Builder::new()
            .name("job runner".to_string())
            .spawn(move || run_jobs(&shared, &store, &config, clock.as_ref(), &log, &pace))
            .map_err(|e| Error::Io("starting the job runner".to_string(), e))?
    };

    let queries = Arc::new(Queries {
        config: config.clone(),
        readers: Arc::new(Readers::new(config.db.clone())),
        log: log.clone(),
        audit: Arc::new(Log::open_file(&config, "audit.log")?),
        clock: clock.clone(),
        refusals: Mutex::new(Throttle::default()),
        semantic: semantic.clone(),
    });
    let stop = Arc::new(Notify::new());
    let http_stop = Arc::new(Notify::new());
    let mut connections = tokio::task::JoinSet::new();
    runtime.block_on(async {
        let http_server = http_listener.map(|(listener, _)| {
            let http = config
                .mcp
                .http
                .as_ref()
                .expect("bound because it is configured");
            let backend: Arc<dyn crate::mcp::Backend> = queries.clone();
            let router = crate::mcp::http_router(backend, http, &config.mcp.scopes);
            let http_stop = http_stop.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let served = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(async move { http_stop.notified().await })
                .await;
                if let Err(error) = served {
                    log.line(&format!("mcp http server failed: {error}"));
                }
            })
        });
        let scheduler = tokio::spawn(schedule_loop(
            shared.clone(),
            config.clone(),
            clock.clone(),
            log.clone(),
        ));
        let server = async {
            loop {
                match listener.accept().await {
                    Ok(connection) => {
                        connections.spawn(serve(
                            connection,
                            shared.clone(),
                            config.clone(),
                            clock.clone(),
                            stop.clone(),
                            log.clone(),
                            queries.clone(),
                        ));
                        // Forget the connections that are done, so that the set does not grow.
                        while connections.try_join_next().is_some() {}
                    }
                    Err(error) => log.line(&format!("accepting a control connection: {error}")),
                }
            }
        };
        tokio::select! {
            () = server => {}
            () = stop.notified() => log.line("stop requested"),
            () = signalled(signals) => log.line("stop signal received"),
        }
        scheduler.abort();

        // Stop at the last commit: the runner sees the flag between records and between batches.
        {
            let mut queue = shared.queue.lock().expect("the queue lock is not poisoned");
            queue.stopping = true;
            shared.cancel.store(true, Ordering::Relaxed);
            for pending in queue.waiting.drain(..) {
                for waiter in pending.waiters {
                    let _ = waiter.send(Event::Done(Err(ErrorBody {
                        code: "failed".to_string(),
                        message: "the daemon stopped before the job started".to_string(),
                    })));
                }
            }
            shared.wake.notify_all();
        }
        // The runtime keeps running meanwhile, so that waiting clients get the end of their job.
        http_stop.notify_one();
        let _ = tokio::task::spawn_blocking(move || runner.join()).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while connections.join_next().await.is_some() {}
            if let Some(http_server) = http_server {
                let _ = http_server.await;
            }
        })
        .await;
    });
    listener.close();
    log.line("daemon stopped");
    Ok(())
}

/// Refuses to start when another user can change the configuration, the data folder or the archive,
/// and returns a warning for each of them another user can read.
fn check_permissions(config: &Config) -> Result<Vec<String>> {
    use crate::platform::{Exposure, exposure};

    let mut warnings = Vec::new();
    let checked = [
        ("the configuration", config.file.clone()),
        ("the data folder", Some(config.data_dir.clone())),
        ("the archive", Some(config.db.clone())),
    ];
    for (what, path) in checked {
        let Some(path) = path else { continue };
        match exposure(&path) {
            Ok(Exposure::Private) => {}
            Ok(Exposure::Readable(how)) => warnings.push(format!(
                "another user can read {what} {}: {how}",
                path.display()
            )),
            Ok(Exposure::Writable(how)) => {
                return Err(Error::Config(format!(
                    "another user can change {what} {}: {how}; make it yours alone",
                    path.display()
                )));
            }
            // The archive of a first start does not exist yet.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(format!("checking {}", path.display()), error)),
        }
    }
    Ok(warnings)
}

fn timestamp(ms: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

#[cfg(unix)]
async fn signalled(enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(mut terminate), Ok(mut interrupt)) => {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        }
        _ => std::future::pending().await,
    }
}

#[cfg(windows)]
async fn signalled(enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Submits each entry whose scheduled time has come, then sleeps until the next one can be due.
async fn schedule_loop(
    shared: Arc<Shared>,
    config: Arc<Config>,
    clock: Arc<dyn Clock + Send + Sync>,
    log: Arc<Log>,
) {
    let tz = jiff::tz::TimeZone::system();
    let mut first = true;
    loop {
        if let (Some(semantic), Some(settings)) = (&shared.semantic, &config.embed)
            && semantic.drop_if_idle(Instant::now(), settings.index_idle)
        {
            log.line("vector index released after index_idle_minutes without a semantic search");
        }
        let now = timestamp(clock.now_ms());
        let mut wake = now
            .checked_add(jiff::SignedDuration::try_from(MAX_SLEEP).expect("fits"))
            .unwrap_or(now);
        for entry in config.schedules.iter().filter(|entry| config.runs(entry)) {
            let state = shared
                .schedule
                .lock()
                .expect("the schedule lock is not poisoned")
                .get(&entry.name)
                .copied();
            let busy = shared
                .in_flight
                .lock()
                .expect("the in-flight lock is not poisoned")
                .contains(&entry.name);
            if !busy
                && let Decision::Run { due } = scheduler::decide(
                    state,
                    scheduler::latest_due(&entry.when, &tz, now),
                    now,
                    entry.retry_after,
                )
            {
                // Right after startup a due run was missed while the daemon was down (R16).
                let trigger = if first { "catchup" } else { "schedule" };
                let options = RunOptions {
                    stages: entry.stages.clone(),
                    source: entry.source.clone(),
                    ingest: IngestOptions::default(),
                    embed: Default::default(),
                };
                let pending = Pending {
                    work: Work::Run(options),
                    trigger,
                    entries: vec![(entry.name.clone(), due.as_millisecond())],
                    waiters: vec![],
                };
                shared
                    .in_flight
                    .lock()
                    .expect("the in-flight lock is not poisoned")
                    .insert(entry.name.clone());
                if shared.submit(pending).is_err() {
                    return;
                }
                log.line(&format!(
                    "schedule {:?} due at {due} submitted ({trigger})",
                    entry.name
                ));
            }
            if let Some(next) =
                scheduler::next_wake(state, &entry.when, &tz, now, entry.retry_after)
            {
                wake = wake.min(next);
            }
        }
        first = false;
        let sleep = wake
            .duration_since(now)
            .try_into()
            .unwrap_or(Duration::ZERO)
            .min(MAX_SLEEP);
        let jumped = async {
            match clock.changed() {
                Some(changed) => changed.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = tokio::time::sleep(sleep + Duration::from_millis(5)) => {}
            () = shared.job_ended.notified() => {}
            () = jumped => {}
        }
    }
}

async fn answer(connection: &mut control::Connection, answer: Answer) -> std::io::Result<()> {
    connection.send(&answer.line()).await
}

async fn serve(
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
    let request: Request = match serde_json::from_str(&line) {
        Ok(request) => request,
        Err(error) => {
            let _ = answer(
                &mut connection,
                Answer::error("bad_request", error.to_string()),
            )
            .await;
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

/// Queues `work` and waits for its end. A job that reports like `run` does not come this way.
async fn run_work(
    shared: &Shared,
    work: Work,
) -> std::result::Result<serde_json::Value, ErrorBody> {
    let failed = |message: &str| ErrorBody {
        code: "failed".to_string(),
        message: message.to_string(),
    };
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let pending = Pending {
        work,
        trigger: "cli",
        entries: vec![],
        waiters: vec![sender],
    };
    if shared.submit(pending).is_err() {
        return Err(ErrorBody {
            code: "stopping".to_string(),
            message: "the daemon is stopping".to_string(),
        });
    }
    while let Some(event) = receiver.recv().await {
        match event {
            Event::Progress(_) => {}
            Event::Done(Ok(Outcome::Result(result))) => return Ok(result),
            Event::Done(Ok(Outcome::Report(_))) => return Err(failed("the job answered as a run")),
            Event::Done(Err(error)) => return Err(error),
        }
    }
    Err(failed("the daemon stopped before the job ended"))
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
    let (running, queued) = {
        let queue = shared.queue.lock().expect("the queue lock is not poisoned");
        let running = queue.running.as_ref().map(|running| {
            running.progress.clone().unwrap_or_else(|| ProgressLine {
                stage: running.pending.work.stage().to_string(),
                source: running.pending.work.source(),
                done: 0,
                total: None,
            })
        });
        (running, queue.waiting.len())
    };
    // A connection of its own, so that status answers while a job holds the write connection.
    let reading = {
        let config = config.clone();
        let known = shared
            .semantic
            .as_ref()
            .and_then(|semantic| semantic.known_problem());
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
    let tz = jiff::tz::TimeZone::system();
    let schedule = shared
        .schedule
        .lock()
        .expect("the schedule lock is not poisoned");
    let next = config
        .schedules
        .iter()
        .filter(|entry| config.runs(entry))
        .filter_map(|entry| {
            let at = scheduler::next_wake(
                schedule.get(&entry.name).copied(),
                &entry.when,
                &tz,
                now,
                entry.retry_after,
            )?;
            Some(NextLine {
                entry: entry.name.clone(),
                at: crate::control::local_time(at.as_millisecond()),
            })
        })
        .collect();
    Ok(Status {
        pid: std::process::id(),
        http: shared.http.clone(),
        embed,
        running,
        queued,
        last: last.into_iter().map(LastLine::from_run).collect(),
        next,
        unmatched_self_names: unmatched
            .into_iter()
            .map(|(source, name)| crate::control::SelfNameLine { source, name })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use jiff::Timestamp;
    use jiff::civil::{Date, Time};
    use jiff::tz::TimeZone;
    use rusqlite::{Connection, OpenFlags};

    use super::*;
    use crate::clock::ManualClock;
    use crate::config::{ScheduleConfig, SourceConfig, When};
    use crate::control::{Request, send_at};

    static DAEMONS: AtomicUsize = AtomicUsize::new(0);

    /// The daemon tests run one at a time. A daemon that stops and starts again in this process takes
    /// its lock files again, and a process that another test forks in that moment holds copies of the
    /// old descriptors until it execs, so the new daemon finds the lock taken. A daemon in its own
    /// process, as `msgarc daemon` runs, never takes its locks twice.
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A daemon in a thread of this test, with an archive of its own and a clock that only moves when
    /// the test sets it.
    struct Fixture {
        _dir: tempfile::TempDir,
        config: Config,
        clock: Arc<ManualClock>,
        address: control::Address,
        thread: Option<std::thread::JoinHandle<Result<()>>>,
        // Declared last, so that it is released after the daemon has stopped.
        _turn: std::sync::MutexGuard<'static, ()>,
    }

    /// `HH:MM:SS` on `date` in the system time zone, the one the scheduler reads `at` in.
    fn local(date: Date, hour: i8, minute: i8, second: i8) -> Timestamp {
        TimeZone::system()
            .to_timestamp(date.at(hour, minute, second, 0))
            .unwrap()
    }

    fn today() -> Date {
        Timestamp::now()
            .to_zoned_datetime(TimeZone::system())
            .date()
    }

    fn day(date: Date, offset: i32) -> Date {
        date.checked_add(jiff::Span::new().days(offset)).unwrap()
    }

    fn entry(name: &str, stages: Vec<Stage>) -> ScheduleConfig {
        ScheduleConfig {
            name: name.to_string(),
            when: When::At(vec![Time::constant(12, 0, 0, 0)]),
            source: None,
            stages,
            retry_after: Duration::from_secs(30 * 60),
        }
    }

    fn every(name: &str, minutes: u64, source: Option<&str>, stages: Vec<Stage>) -> ScheduleConfig {
        ScheduleConfig {
            name: name.to_string(),
            when: When::Every(Duration::from_secs(minutes * 60)),
            source: source.map(str::to_string),
            stages,
            retry_after: Duration::from_secs(30 * 60),
        }
    }

    fn utc(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    impl Fixture {
        fn new(
            schedules: Vec<ScheduleConfig>,
            sources: Vec<SourceConfig>,
            now: Timestamp,
        ) -> Fixture {
            let turn = ONE_AT_A_TIME
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let n = DAEMONS.fetch_add(1, Ordering::SeqCst);
            let address = if cfg!(windows) {
                control::address_from(&format!("msgarc-core-test-{}-{n}", std::process::id()))
            } else {
                control::address_from(dir.path().join("c.sock").to_str().unwrap())
            };
            let config = Config {
                file: None,
                data_dir: dir.path().join("data"),
                db: dir.path().join("data").join("archive.db"),
                sources,
                schedules,
                mcp: Default::default(),
                audit: Default::default(),
                embed: None,
                chunk: Default::default(),
            };
            Fixture {
                _dir: dir,
                config,
                clock: Arc::new(ManualClock::at(now)),
                address,
                thread: None,
                _turn: turn,
            }
        }

        /// A source whose plugin does not exist, so that every ingest fails.
        fn failing_source(&self) -> SourceConfig {
            self.failing_source_named("broken")
        }

        fn failing_source_named(&self, name: &str) -> SourceConfig {
            SourceConfig {
                name: name.to_string(),
                plugin: PathBuf::from(self.config.data_dir.parent().unwrap())
                    .join("no-such-plugin"),
                args: vec![],
                restrictions: vec![],
                self_names: vec![],
                enabled: true,
                idle_timeout: Duration::from_secs(60),
                state_dir: None,
                env: vec![],
                config: serde_json::json!({}),
            }
        }

        fn start(&mut self) {
            let (config, clock, address) = (
                self.config.clone(),
                self.clock.clone(),
                self.address.clone(),
            );
            self.thread = Some(std::thread::spawn(move || {
                run_at(config, clock, address, false)
            }));
            // The daemon answers only once it has registered its schedule entries.
            let deadline = Instant::now() + Duration::from_secs(60);
            while !crate::control::reachable_at(&self.address) {
                if self.thread.as_ref().unwrap().is_finished() {
                    let outcome = self.thread.take().unwrap().join().unwrap();
                    panic!("the daemon exited: {outcome:?}");
                }
                assert!(Instant::now() < deadline, "the daemon did not answer");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn stop(&mut self) {
            send_at(self.address.clone(), &Request::Stop, &mut |_| {}).unwrap();
            self.thread.take().unwrap().join().unwrap().unwrap();
        }

        fn db(&self) -> Connection {
            let db = Connection::open_with_flags(&self.config.db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            db
        }

        fn count(&self, sql: &str) -> i64 {
            self.db().query_row(sql, [], |row| row.get(0)).unwrap()
        }

        /// Waits until `sql` counts `expected`. Jobs run on the daemon's own thread, so the test can
        /// only observe their end.
        fn wait_for(&self, sql: &str, expected: i64) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while self.count(sql) != expected {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {sql} = {expected}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn done_due_at(&self, name: &str) -> Option<i64> {
            self.db()
                .query_row(
                    "SELECT done_due_at FROM schedule_state WHERE entry = ?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.thread.is_some() {
                let _ = send_at(self.address.clone(), &Request::Stop, &mut |_| {});
                let _ = self.thread.take().unwrap().join();
            }
        }
    }

    const INDEX_RUNS: &str = "SELECT count(*) FROM job_runs WHERE stage = 'index'";

    #[test]
    fn refusals_are_logged_up_to_a_limit_per_minute_and_the_rest_are_counted() {
        let mut throttle = Throttle::default();
        let start = 1_000_000;
        for n in 0..REFUSALS_PER_MINUTE {
            assert_eq!(throttle.admit(start + i64::from(n)), Some(0), "{n}");
        }
        assert_eq!(throttle.admit(start + 100), None);
        assert_eq!(throttle.admit(start + 59_999), None);
        assert_eq!(
            throttle.admit(start + 60_000),
            Some(2),
            "the next window reports what was dropped"
        );
        assert_eq!(throttle.admit(start + 60_001), Some(0));
        assert_eq!(
            throttle.admit(start - 5_000),
            Some(0),
            "a clock set back starts a new window"
        );
    }

    #[test]
    fn r11_a_scheduled_time_runs_its_entry_once() {
        let date = today();
        let mut daemon = Fixture::new(
            vec![entry("nightly", vec![Stage::Index])],
            vec![],
            local(date, 10, 0, 0),
        );
        daemon.start();
        // A new entry is done up to its latest time, yesterday at 12:00, and waits for the next one.
        assert_eq!(
            daemon.done_due_at("nightly"),
            Some(local(day(date, -1), 12, 0, 0).as_millisecond())
        );
        assert_eq!(daemon.count(INDEX_RUNS), 0);

        daemon.clock.set(local(date, 12, 0, 1));
        daemon.wait_for("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'schedule' AND status = 'ok'", 1);
        assert_eq!(
            daemon.done_due_at("nightly"),
            Some(local(date, 12, 0, 0).as_millisecond())
        );

        // The next run comes with the next day's time; nothing ran for today's time a second time.
        daemon.clock.set(local(date, 18, 0, 0));
        daemon.clock.set(local(day(date, 1), 12, 0, 1));
        // A row appears when a job starts; its status is set when it ends.
        daemon.wait_for(
            "SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'",
            2,
        );
        daemon.stop();
        assert_eq!(daemon.count(INDEX_RUNS), 2);
        assert_eq!(
            daemon.done_due_at("nightly"),
            Some(local(day(date, 1), 12, 0, 0).as_millisecond())
        );
    }

    #[test]
    fn r16_times_missed_while_the_daemon_was_down_run_once_at_the_next_start() {
        let date = today();
        let mut daemon = Fixture::new(
            vec![entry("nightly", vec![Stage::Index])],
            vec![],
            local(date, 10, 0, 0),
        );
        daemon.start();
        daemon.stop();

        // Down for three scheduled times.
        daemon.clock.set(local(day(date, 3), 12, 0, 1));
        daemon.start();
        daemon.wait_for("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'catchup' AND status = 'ok'", 1);
        daemon.stop();
        assert_eq!(daemon.count(INDEX_RUNS), 1, "caught up once");
        assert_eq!(
            daemon.done_due_at("nightly"),
            Some(local(day(date, 3), 12, 0, 0).as_millisecond())
        );
    }

    #[test]
    fn a_failed_scheduled_run_is_tried_again_after_the_retry_wait_and_stays_undone() {
        let date = today();
        let mut daemon = Fixture::new(
            vec![entry("nightly", vec![Stage::Ingest])],
            vec![],
            local(date, 10, 0, 0),
        );
        daemon.config.sources = vec![daemon.failing_source()];
        daemon.start();
        let failed = "SELECT count(*) FROM job_runs WHERE stage = 'ingest' AND trigger = 'schedule' AND status = 'failed'";

        daemon.clock.set(local(date, 12, 0, 1));
        daemon.wait_for(failed, 1);
        let undone = Some(local(day(date, -1), 12, 0, 0).as_millisecond());
        assert_eq!(
            daemon.done_due_at("nightly"),
            undone,
            "a failed run does not mark the time as done"
        );

        // The scheduler rules decide when within the wait nothing runs (scheduler tests); here the
        // retry after the wait.
        daemon.clock.set(local(date, 12, 30, 2));
        daemon.wait_for(failed, 2);
        daemon.stop();
        assert_eq!(daemon.done_due_at("nightly"), undone);
    }

    #[test]
    fn an_interval_entry_runs_once_per_multiple_and_once_for_those_it_missed() {
        let mut daemon = Fixture::new(
            vec![every("poll", 15, None, vec![Stage::Index])],
            vec![],
            utc("2026-11-28T01:07:00Z"),
        );
        daemon.start();
        // A new entry is done up to the latest multiple and waits for the next one.
        assert_eq!(
            daemon.done_due_at("poll"),
            Some(utc("2026-11-28T01:00:00Z").as_millisecond())
        );
        assert_eq!(daemon.count(INDEX_RUNS), 0);

        daemon.clock.set(utc("2026-11-28T01:15:01Z"));
        daemon.wait_for("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'schedule' AND status = 'ok'", 1);
        assert_eq!(
            daemon.done_due_at("poll"),
            Some(utc("2026-11-28T01:15:00Z").as_millisecond())
        );

        // Asleep over three multiples: one run, for the latest of them.
        daemon.clock.set(utc("2026-11-28T02:05:00Z"));
        daemon.wait_for(
            "SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'",
            2,
        );
        daemon.stop();
        assert_eq!(daemon.count(INDEX_RUNS), 2);
        assert_eq!(
            daemon.done_due_at("poll"),
            Some(utc("2026-11-28T02:00:00Z").as_millisecond())
        );
    }

    #[test]
    fn an_entry_with_a_source_ingests_only_that_source() {
        let mut daemon = Fixture::new(
            vec![every(
                "poll",
                15,
                Some("mail"),
                vec![Stage::Ingest, Stage::Index],
            )],
            vec![],
            utc("2026-11-28T01:07:00Z"),
        );
        daemon.config.sources = vec![
            daemon.failing_source_named("chat"),
            daemon.failing_source_named("mail"),
        ];
        daemon.start();

        daemon.clock.set(utc("2026-11-28T01:15:01Z"));
        // The index stage follows the ingest of every selected source, failed or not.
        daemon.wait_for(
            "SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'",
            1,
        );
        daemon.stop();
        assert_eq!(
            daemon.count("SELECT count(*) FROM job_runs WHERE stage = 'ingest'"),
            1,
            "one of the two sources"
        );
    }

    #[test]
    fn an_entry_whose_source_is_disabled_does_not_run() {
        let mut daemon = Fixture::new(
            vec![
                every("poll", 15, Some("mail"), vec![Stage::Ingest]),
                every("index", 15, None, vec![Stage::Index]),
            ],
            vec![],
            utc("2026-11-28T01:07:00Z"),
        );
        let mut mail = daemon.failing_source_named("mail");
        mail.enabled = false;
        daemon.config.sources = vec![mail];
        daemon.start();

        // The scheduler looks at the entries in order, so "poll" was looked at when "index" ran.
        daemon.clock.set(utc("2026-11-28T01:15:01Z"));
        daemon.wait_for(
            "SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'",
            1,
        );
        let mut next = vec![];
        send_at(daemon.address.clone(), &Request::Status, &mut |answer| {
            if let Answer::Ok {
                data: Data::Status(status),
                ..
            } = answer
            {
                next = status.next;
            }
        })
        .unwrap();
        assert_eq!(
            next,
            [NextLine {
                entry: "index".to_string(),
                at: crate::control::local_time(utc("2026-11-28T01:30:00Z").as_millisecond()),
            }],
            "status shows the entries that run"
        );
        daemon.stop();
        assert_eq!(daemon.count("SELECT count(*) FROM job_runs"), 1);
        assert_eq!(
            daemon.count("SELECT count(*) FROM schedule_state WHERE entry = 'poll'"),
            0,
            "not registered either"
        );
    }
}

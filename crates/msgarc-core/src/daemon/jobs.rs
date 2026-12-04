//! The job queue and the job runner: jobs that write the archive run one at a time on the runner's
//! connection, and those who wait for a job get its progress and its end.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc};

use crate::clock::Clock;
use crate::config::Config;
use crate::control::{ErrorBody, ProgressLine, Report};
use crate::embed::Pace;
use crate::pipeline::{self, Job, Progress, RunOptions, Stage, run_stages};
use crate::search::semantic::SemanticService;
use crate::store::{ScheduleState, Store};

use super::log::Log;

/// Progress lines go out at most this often to a client that waits.
const PROGRESS_EVERY: Duration = Duration::from_millis(500);

/// What waits in the queue or runs.
/// What a job does. Every job runs on the one connection that writes the archive.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Work {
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
pub(super) enum Outcome {
    Report(Report),
    Result(serde_json::Value),
}

pub(super) struct Pending {
    pub(super) work: Work,
    pub(super) trigger: &'static str,
    /// Schedule entries this job completes, with the scheduled instant (ms) of each.
    pub(super) entries: Vec<(String, i64)>,
    pub(super) waiters: Vec<mpsc::UnboundedSender<Event>>,
}

pub(super) enum Event {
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

pub(super) struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    cancel: AtomicBool,
    pub(super) schedule: Mutex<HashMap<String, ScheduleState>>,
    /// Entries whose job is queued or running.
    pub(super) in_flight: Mutex<HashSet<String>>,
    /// The scheduler looks again when a job ends: a failure starts a retry wait.
    pub(super) job_ended: Notify,
    /// Where MCP over HTTP listens, for `status`.
    pub(super) http: Option<crate::control::HttpLine>,
    /// Semantic search, when embedding is on.
    pub(super) semantic: Option<Arc<SemanticService>>,
}

impl Shared {
    pub(super) fn new(
        schedule: HashMap<String, ScheduleState>,
        http: Option<crate::control::HttpLine>,
        semantic: Option<Arc<SemanticService>>,
    ) -> Shared {
        Shared {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            cancel: AtomicBool::new(false),
            schedule: Mutex::new(schedule),
            in_flight: Mutex::new(HashSet::new()),
            job_ended: Notify::new(),
            http,
            semantic,
        }
    }

    /// Queues a job, or attaches its waiters to an identical one that is queued or running (the stages
    /// are idempotent, so the result is the same).
    /// Returns whether the job joined one that was already queued or running.
    pub(super) fn submit(&self, pending: Pending) -> std::result::Result<bool, Pending> {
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

    /// The job that runs, as `status` shows it, and the number of jobs that wait.
    pub(super) fn activity(&self) -> (Option<ProgressLine>, usize) {
        let queue = self.queue.lock().expect("the queue lock is not poisoned");
        let running = queue.running.as_ref().map(|running| {
            running.progress.clone().unwrap_or_else(|| ProgressLine {
                stage: running.pending.work.stage().to_string(),
                source: running.pending.work.source(),
                done: 0,
                total: None,
            })
        });
        (running, queue.waiting.len())
    }

    /// Stops at the last commit: the runner sees the flag between records and between batches. The
    /// jobs that wait fail, and no job is queued any more.
    pub(super) fn stop(&self) {
        let mut queue = self.queue.lock().expect("the queue lock is not poisoned");
        queue.stopping = true;
        self.cancel.store(true, Ordering::Relaxed);
        for pending in queue.waiting.drain(..) {
            for waiter in pending.waiters {
                let _ = waiter.send(Event::Done(Err(ErrorBody {
                    code: "failed".to_string(),
                    message: "the daemon stopped before the job started".to_string(),
                })));
            }
        }
        self.wake.notify_all();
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
pub(super) fn run_jobs(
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

/// Queues `work` and waits for its end. A job that reports like `run` does not come this way.
pub(super) async fn run_work(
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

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
    /// Set on a stop: the runner and the plugins of queries see it.
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) entries: Mutex<Entries>,
    /// The scheduler looks again when a job ends: a failure starts a retry wait.
    pub(super) job_ended: Notify,
    /// Where MCP over HTTP listens, for `status`.
    pub(super) http: Option<crate::control::HttpLine>,
    /// Semantic search, when embedding is on.
    pub(super) semantic: Option<Arc<SemanticService>>,
}

/// The schedule entries, as the scheduler and the runner share them.
#[derive(Default)]
pub(super) struct Entries {
    pub(super) state: HashMap<String, ScheduleState>,
    /// Entries whose job is queued or running.
    pub(super) in_flight: HashSet<String>,
}

/// What the runner records of a job for its schedule entries.
#[derive(Debug, Clone, Copy)]
enum Record {
    /// The job starts at this instant (ms), before its work, so that a crash during it still starts
    /// a retry wait.
    Attempt(i64),
    /// The job ended; when it succeeded, the scheduled time of each entry is completed.
    End { succeeded: bool },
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
            cancel: Arc::new(AtomicBool::new(false)),
            entries: Mutex::new(Entries {
                state: schedule,
                in_flight: HashSet::new(),
            }),
            job_ended: Notify::new(),
            http,
            semantic,
        }
    }

    /// The state of `entry`, and the scheduled time that `due` gives for it unless its job is queued
    /// or running; the entry is then marked as in flight. `due` runs under the lock that the runner
    /// records the end of a job under, so an entry that is not in flight has the state its last job
    /// left.
    pub(super) fn claim<T>(
        &self,
        entry: &str,
        due: impl FnOnce(Option<ScheduleState>) -> Option<T>,
    ) -> (Option<ScheduleState>, Option<T>) {
        let mut entries = self
            .entries
            .lock()
            .expect("the entries lock is not poisoned");
        let state = entries.state.get(entry).copied();
        if entries.in_flight.contains(entry) {
            return (state, None);
        }
        let claimed = due(state);
        if claimed.is_some() {
            entries.in_flight.insert(entry.to_string());
        }
        (state, claimed)
    }

    /// Records `what` for each of `entries`, with the scheduled instant of each, under the entries
    /// lock, then saves the states it changed with `save` in the order of `entries`, after the lock
    /// is released: `status` and the scheduler take it on the runtime thread, and a save waits for
    /// the disk. Only the runner changes the states, so those saved are the latest.
    fn record(&self, entries: &[(String, i64)], what: Record, save: &dyn Fn(&str, ScheduleState)) {
        let changed: Vec<(&str, ScheduleState)> = {
            let mut schedule = self
                .entries
                .lock()
                .expect("the entries lock is not poisoned");
            entries
                .iter()
                .filter_map(|(entry, due)| {
                    let changed = match what {
                        Record::Attempt(now) => {
                            let state = schedule.state.entry(entry.clone()).or_default();
                            state.last_attempt_at = Some(now);
                            Some(*state)
                        }
                        Record::End { succeeded } => {
                            // The completed time and the end of the flight under one lock, as
                            // `claim` reads them.
                            schedule.in_flight.remove(entry);
                            succeeded.then(|| {
                                let state = schedule.state.entry(entry.clone()).or_default();
                                state.done_due_at =
                                    Some(state.done_due_at.map_or(*due, |done| done.max(*due)));
                                *state
                            })
                        }
                    };
                    changed.map(|state| (entry.as_str(), state))
                })
                .collect()
        };
        for (entry, state) in changed {
            save(entry, state);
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
        let save = |entry: &str, state| {
            if let Err(error) = store.save_schedule_state(entry, state) {
                log.line(&format!("saving the state of schedule {entry:?}: {error}"));
            }
        };
        shared.record(&entries, Record::Attempt(clock.now_ms()), &save);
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
        // A panic ends the job, not the runner. The transaction it had open rolls back as it is
        // dropped, and the store holds no other state of the job.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &work {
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
                    &clock.time_zone(),
                    request,
                    &|source| crate::attachment::discarder_of(config, source, &shared.cancel),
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
        }))
        .unwrap_or_else(|panic| {
            let message = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
            let reason = match message {
                Some(message) => format!("the job panicked: {message}"),
                None => "the job panicked".to_string(),
            };
            // Only the runner writes `job_runs`, so a run still marked running is this job's.
            if let Err(error) = store.fail_running_jobs(clock.now_ms(), &reason) {
                log.line(&format!("recording the end of the job's runs: {error}"));
            }
            Err(failed(&reason))
        });

        let finished = {
            let mut queue = shared.queue.lock().expect("the queue lock is not poisoned");
            queue.running.take().expect("the runner set it").pending
        };
        let succeeded = match &result {
            Ok(Outcome::Report(report)) => !report.failed(),
            Ok(Outcome::Result(_)) => true,
            Err(_) => false,
        };
        shared.record(&finished.entries, Record::End { succeeded }, &save);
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// A clock that panics on its `at`th reading and on no other.
    struct PanicsOnce {
        readings: AtomicUsize,
        at: usize,
    }

    impl Clock for PanicsOnce {
        fn now_ms(&self) -> i64 {
            if self.readings.fetch_add(1, Ordering::SeqCst) + 1 == self.at {
                panic!("the clock broke");
            }
            1_000
        }
    }

    /// Ends the wait with an error when the runner thread ends, so that a runner that dies fails the
    /// test instead of leaving it waiting.
    struct RunnerEnded(mpsc::UnboundedSender<Event>);

    impl Drop for RunnerEnded {
        fn drop(&mut self) {
            let _ = self.0.send(Event::Done(Err(ErrorBody {
                code: "runner_ended".to_string(),
                message: "the job runner thread ended".to_string(),
            })));
        }
    }

    fn index_job(
        entries: Vec<(String, i64)>,
    ) -> (
        Pending,
        mpsc::UnboundedSender<Event>,
        mpsc::UnboundedReceiver<Event>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let pending = Pending {
            work: Work::Run(RunOptions {
                stages: vec![Stage::Index],
                ..RunOptions::default()
            }),
            trigger: "schedule",
            entries,
            waiters: vec![sender.clone()],
        };
        (pending, sender, receiver)
    }

    fn outcome(
        receiver: &mut mpsc::UnboundedReceiver<Event>,
    ) -> std::result::Result<Outcome, ErrorBody> {
        loop {
            match receiver.blocking_recv().expect("the job ends") {
                Event::Progress(_) => {}
                Event::Done(done) => return done,
            }
        }
    }

    #[test]
    fn the_scheduler_decides_on_an_entry_under_the_lock_that_the_runner_ends_its_job_under() {
        let attempted = ScheduleState {
            done_due_at: Some(0),
            last_attempt_at: Some(5),
        };
        let shared = Shared::new(
            HashMap::from([("nightly".to_string(), attempted)]),
            None,
            None,
        );
        let (state, claimed) = shared.claim("nightly", |state| {
            // A job that ended in between would leave the entry free with the state from before it.
            assert!(
                shared.entries.try_lock().is_err(),
                "the runner cannot end a job of the entry while the scheduler decides"
            );
            assert_eq!(state, Some(attempted));
            Some(10)
        });
        assert_eq!((state, claimed), (Some(attempted), Some(10)));
        let (_, again) = shared.claim("nightly", |_| -> Option<i64> {
            panic!("an entry in flight is not decided on")
        });
        assert_eq!(again, None);
    }

    #[test]
    fn the_state_of_the_entries_of_a_job_is_saved_in_order_outside_the_entries_lock() {
        let earlier = ScheduleState {
            done_due_at: Some(0),
            last_attempt_at: None,
        };
        let shared = Shared::new(
            HashMap::from([("nightly".to_string(), earlier)]),
            None,
            None,
        );
        let entries = vec![("nightly".to_string(), 10), ("weekly".to_string(), 20)];
        shared
            .entries
            .lock()
            .unwrap()
            .in_flight
            .extend(entries.iter().map(|(entry, _)| entry.clone()));
        let saved = Mutex::new(Vec::new());
        let save = |entry: &str, state| {
            // `status` and the scheduler take the lock on the runtime thread while a save waits for
            // the disk.
            let free = shared.entries.try_lock().is_ok();
            saved.lock().unwrap().push((entry.to_string(), state, free));
        };

        shared.record(&entries, Record::Attempt(5), &save);
        shared.record(&entries, Record::End { succeeded: true }, &save);
        let state = |done_due_at| ScheduleState {
            done_due_at,
            last_attempt_at: Some(5),
        };
        assert_eq!(
            saved.into_inner().unwrap(),
            [
                ("nightly".to_string(), state(Some(0)), true),
                ("weekly".to_string(), state(None), true),
                ("nightly".to_string(), state(Some(10)), true),
                ("weekly".to_string(), state(Some(20)), true),
            ]
        );
        assert!(shared.entries.lock().unwrap().in_flight.is_empty());
    }

    #[test]
    fn a_job_that_panics_fails_and_the_runner_goes_on_with_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            file: None,
            data_dir: dir.path().join("data"),
            db: dir.path().join("data").join("archive.db"),
            sources: vec![],
            schedules: vec![],
            mcp: Default::default(),
            audit: Default::default(),
            embed: None,
            chunk: Default::default(),
        };
        let store = pipeline::open_store(&config).unwrap();
        let log = Log::open(&config).unwrap();
        let pace = Arc::new(Pace::new(0));
        let shared = Shared::new(HashMap::new(), None, None);
        // Readings: the attempt of the job, the start of its index run, the end of that run.
        let clock = PanicsOnce {
            readings: AtomicUsize::new(0),
            at: 3,
        };
        shared
            .entries
            .lock()
            .unwrap()
            .in_flight
            .insert("nightly".to_string());
        let (first, first_waiter, mut first_events) = index_job(vec![("nightly".to_string(), 0)]);
        let ended = RunnerEnded(first_waiter);

        std::thread::scope(|scope| {
            let (shared, config, clock, log, pace) = (&shared, &config, &clock, &log, &pace);
            let runner = scope.spawn(move || {
                let _ended = ended;
                run_jobs(shared, &store, config, clock, log, pace);
            });

            assert!(matches!(shared.submit(first), Ok(false)));
            let failure = outcome(&mut first_events).unwrap_err();
            assert_eq!(failure.code, "failed");
            assert_eq!(failure.message, "the job panicked: the clock broke");
            assert!(shared.activity().0.is_none(), "nothing runs");
            assert!(shared.entries.lock().unwrap().in_flight.is_empty());

            let (second, _, mut second_events) = index_job(vec![]);
            assert!(matches!(shared.submit(second), Ok(false)));
            match outcome(&mut second_events) {
                Ok(Outcome::Report(report)) => assert!(!report.failed()),
                other => panic!("the next job did not run: {other:?}"),
            }
            assert!(
                matches!(shared.activity(), (None, 0)),
                "nothing runs or waits"
            );

            shared.stop();
            runner.join().unwrap();
        });

        let archive = rusqlite::Connection::open(&config.db).unwrap();
        let mut runs = archive
            .prepare("SELECT status, error FROM job_runs ORDER BY id")
            .unwrap();
        let runs = runs
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            runs,
            vec![
                (
                    "failed".to_string(),
                    Some("the job panicked: the clock broke".to_string())
                ),
                ("ok".to_string(), None),
            ]
        );
        let logged =
            std::fs::read_to_string(config.data_dir.join("logs").join("daemon.log")).unwrap();
        assert!(
            logged.contains("job failed: the job panicked: the clock broke"),
            "{logged}"
        );
    }
}

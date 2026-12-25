//! The schedule entries of the daemon: their state at startup and the loop that submits each entry
//! when its time has come.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::Result;
use crate::clock::Clock;
use crate::config::Config;
use crate::pipeline::{IngestOptions, RunOptions};
use crate::scheduler::{self, Decision};
use crate::store::{ScheduleState, Store};

use super::jobs::{Pending, Shared, Work};
use super::log::Log;
use super::timestamp;

/// The scheduler wakes at least this often and reads the wall clock again, so that a missed time is
/// noticed soon after the computer wakes from sleep or the clock is set.
const MAX_SLEEP: Duration = Duration::from_secs(60);

/// The state of each entry that runs, read from the archive; a new entry is saved first.
pub(super) fn register(
    store: &Store,
    config: &Config,
    clock: &dyn Clock,
    log: &Log,
) -> Result<HashMap<String, ScheduleState>> {
    // A new entry is done up to its latest scheduled time: it runs from the next one on.
    let now = timestamp(clock.now_ms());
    let tz = clock.time_zone();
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
    Ok(schedule)
}

/// Submits each entry whose scheduled time has come, then sleeps until the next one can be due.
pub(super) async fn schedule_loop(
    shared: Arc<Shared>,
    config: Arc<Config>,
    clock: Arc<dyn Clock + Send + Sync>,
    log: Arc<Log>,
) {
    let mut first = true;
    loop {
        if let (Some(semantic), Some(settings)) = (&shared.semantic, &config.embed)
            && semantic.drop_if_idle(Instant::now(), settings.index_idle)
        {
            log.line("vector index released after index_idle_minutes without a semantic search");
        }
        let now = timestamp(clock.now_ms());
        // At every look: the time zone of the system can change while the daemon runs.
        let tz = clock.time_zone();
        let mut wake = now
            .checked_add(jiff::SignedDuration::try_from(MAX_SLEEP).expect("fits"))
            .unwrap_or(now);
        for entry in config.schedules.iter().filter(|entry| config.runs(entry)) {
            let latest = scheduler::latest_due(&entry.when, &tz, now);
            let (state, due) = shared.claim(&entry.name, |state| {
                match scheduler::decide(state, latest, now, entry.retry_after) {
                    Decision::Run { due } => Some(due),
                    Decision::Register { .. } | Decision::Wait => None,
                }
            });
            if let Some(due) = due {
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use jiff::Timestamp;
    use jiff::civil::{Date, Time};
    use jiff::tz::TimeZone;
    use rusqlite::{Connection, OpenFlags};

    use super::*;
    use crate::clock::ManualClock;
    use crate::config::{ScheduleConfig, SourceConfig, When};
    use crate::control::{Answer, Data, NextLine, Request, send_at};
    use crate::daemon::run_at;
    use crate::pipeline::Stage;
    use crate::platform::control;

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
            let address = crate::platform::testing::control_address(dir.path());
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
                cold: false,
                idle_timeout: Duration::from_secs(60),
                state_dir: None,
                env: vec![],
                secrets: vec![],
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

        /// Waits until the entry `name` is done up to `due`. The runner saves that after the runs of
        /// the job have their status, so it is the end of the job.
        fn wait_done(&self, name: &str, due: Timestamp) {
            self.wait_for(
                &format!(
                    "SELECT count(*) FROM schedule_state WHERE entry = '{name}' AND done_due_at = {}",
                    due.as_millisecond()
                ),
                1,
            );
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
        daemon.wait_done("nightly", local(date, 12, 0, 0));
        assert_eq!(
            daemon.count("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'schedule' AND status = 'ok'"),
            1
        );

        // The next run comes with the next day's time; nothing ran for today's time a second time.
        daemon.clock.set(local(date, 18, 0, 0));
        daemon.clock.set(local(day(date, 1), 12, 0, 1));
        daemon.wait_done("nightly", local(day(date, 1), 12, 0, 0));
        daemon.stop();
        assert_eq!(daemon.count(INDEX_RUNS), 2);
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
        daemon.wait_done("nightly", local(day(date, 3), 12, 0, 0));
        daemon.stop();
        assert_eq!(
            daemon.count("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'catchup' AND status = 'ok'"),
            1
        );
        assert_eq!(daemon.count(INDEX_RUNS), 1, "caught up once");
    }

    #[test]
    fn at_times_follow_a_change_of_the_time_zone_while_the_daemon_runs() {
        let mut daemon = Fixture::new(
            vec![
                entry("noon", vec![Stage::Index]),
                every("poll", 15, None, vec![Stage::Index]),
            ],
            vec![],
            utc("2026-11-28T01:00:00Z"),
        );
        daemon.clock.set_zone(TimeZone::UTC);
        daemon.start();
        assert_eq!(
            daemon.done_due_at("noon"),
            Some(utc("2026-11-27T12:00:00Z").as_millisecond())
        );

        // In Seoul noon is 03:00 UTC, and yesterday's is older than the one done.
        daemon
            .clock
            .set_zone(TimeZone::fixed(jiff::tz::Offset::constant(9)));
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
        let noon = utc("2026-11-28T03:00:00Z").as_millisecond();
        assert_eq!(
            next[0].at,
            crate::control::local_time(noon, &TimeZone::system())
        );

        // The scheduler looks at "noon" before "poll", which comes due at the same time.
        daemon.clock.set(utc("2026-11-28T03:00:01Z"));
        daemon.wait_done("poll", utc("2026-11-28T03:00:00Z"));
        assert_eq!(daemon.done_due_at("noon"), Some(noon), "noon in Seoul ran");
        daemon.stop();
    }

    #[test]
    fn an_at_time_that_a_clock_change_repeats_runs_at_its_first_occurrence() {
        let mut fold = entry("fold", vec![Stage::Index]);
        fold.when = When::At(vec![Time::constant(1, 30, 0, 0)]);
        let mut daemon = Fixture::new(vec![fold], vec![], utc("2026-11-01T04:00:00Z"));
        // On 2026-11-01 New York goes from 02:00 EDT back to 01:00 EST: 01:30 comes twice.
        daemon
            .clock
            .set_zone(TimeZone::get("America/New_York").unwrap());
        daemon.start();
        assert_eq!(
            daemon.done_due_at("fold"),
            Some(utc("2026-10-31T05:30:00Z").as_millisecond())
        );

        daemon.clock.set(utc("2026-11-01T05:30:01Z"));
        daemon.wait_done("fold", utc("2026-11-01T05:30:00Z"));

        // At the second 01:30 the entry is done, and its next time is the one of the next day.
        daemon.clock.set(utc("2026-11-01T06:30:01Z"));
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
        let tomorrow = utc("2026-11-02T06:30:00Z");
        assert_eq!(
            next[0].at, "2026-11-02T01:30:00-05:00",
            "in the zone of the clock"
        );

        daemon.clock.set(utc("2026-11-02T06:30:01Z"));
        daemon.wait_done("fold", tomorrow);
        daemon.stop();
        assert_eq!(
            daemon.count(INDEX_RUNS),
            2,
            "01:30 ran once on the day of the change"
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
        daemon.wait_done("poll", utc("2026-11-28T01:15:00Z"));
        assert_eq!(
            daemon.count("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'schedule' AND status = 'ok'"),
            1
        );

        // Asleep over three multiples: one run, for the latest of them.
        daemon.clock.set(utc("2026-11-28T02:05:00Z"));
        daemon.wait_done("poll", utc("2026-11-28T02:00:00Z"));
        daemon.stop();
        assert_eq!(daemon.count(INDEX_RUNS), 2);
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
                at: crate::control::local_time(
                    utc("2026-11-28T01:30:00Z").as_millisecond(),
                    &TimeZone::system(),
                ),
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

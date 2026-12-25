//! When a schedule entry is due (`docs/design/daemon.md`, "Scheduler"). Pure functions over a clock
//! reading and the stored state, so that tests can move time freely.

use std::time::Duration;

use jiff::Timestamp;
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;

use crate::config::When;
use crate::store::ScheduleState;

/// The latest instant at or before `now` at which `when` was due. Local times are read in `tz`.
pub fn latest_due(when: &When, tz: &TimeZone, now: Timestamp) -> Option<Timestamp> {
    match when {
        When::At(times) => candidates(times, tz, now, -2..=0)
            .filter(|due| *due <= now)
            .max(),
        When::Every(every) => multiple(*every, now, 0),
    }
}

/// The earliest instant after `now` at which `when` is due. Local times are read in `tz`.
pub fn next_due(when: &When, tz: &TimeZone, now: Timestamp) -> Option<Timestamp> {
    match when {
        When::At(times) => candidates(times, tz, now, 0..=2)
            .filter(|due| *due > now)
            .min(),
        When::Every(every) => multiple(*every, now, 1),
    }
}

/// The latest multiple of `every` since the Unix epoch at or before `now`, moved `steps` multiples
/// on. None for a length under a millisecond.
fn multiple(every: Duration, now: Timestamp, steps: i64) -> Option<Timestamp> {
    let every = i64::try_from(every.as_millis()).ok()?;
    let now = now.as_millisecond();
    let latest = now - now.checked_rem_euclid(every)?;
    Timestamp::from_millisecond(latest.checked_add(every.checked_mul(steps)?)?).ok()
}

/// Each of `times` on the local dates around `now`. A time that a clock change skips falls on the
/// instant right after the gap; a repeated time falls on its first occurrence.
fn candidates<'a>(
    times: &'a [Time],
    tz: &'a TimeZone,
    now: Timestamp,
    days: std::ops::RangeInclusive<i32>,
) -> impl Iterator<Item = Timestamp> + 'a {
    let today = now.to_zoned_datetime(tz.clone()).date();
    days.filter_map(move |offset| today.checked_add(jiff::Span::new().days(offset)).ok())
        .flat_map(move |date| {
            times
                .iter()
                .filter_map(move |time| on_date(tz, date, *time))
        })
}

fn on_date(tz: &TimeZone, date: Date, time: Time) -> Option<Timestamp> {
    tz.to_timestamp(date.to_datetime(time)).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The entry is new. It is recorded as done up to `due` and runs from the next scheduled time on.
    Register { due: Timestamp },
    /// The entry has a run that is due and not done.
    Run { due: Timestamp },
    /// Nothing to do now.
    Wait,
}

/// What to do with one entry at `now`. `due` is `latest_due` for that instant.
pub fn decide(
    state: Option<ScheduleState>,
    due: Option<Timestamp>,
    now: Timestamp,
    retry_after: Duration,
) -> Decision {
    let Some(due) = due else {
        return Decision::Wait;
    };
    let Some(state) = state else {
        return Decision::Register { due };
    };
    if state
        .done_due_at
        .is_some_and(|done| done >= due.as_millisecond())
    {
        return Decision::Wait;
    }
    match retry_at(state, due, retry_after) {
        Some(retry) if now < retry => Decision::Wait,
        _ => Decision::Run { due },
    }
}

/// The end of the wait after a failed attempt at `due`. None when no attempt at `due` was made. A wait
/// that ends past the last instant jiff holds ends there, so the next scheduled time comes first.
fn retry_at(state: ScheduleState, due: Timestamp, retry_after: Duration) -> Option<Timestamp> {
    let attempt = Timestamp::from_millisecond(state.last_attempt_at?).ok()?;
    let wait = jiff::SignedDuration::try_from(retry_after).unwrap_or(jiff::SignedDuration::MAX);
    (attempt >= due).then(|| attempt.checked_add(wait).unwrap_or(Timestamp::MAX))
}

/// When `decide` can next change its answer for an entry: the next scheduled time, or the end of the
/// retry wait after a failed attempt, whichever comes first.
pub fn next_wake(
    state: Option<ScheduleState>,
    when: &When,
    tz: &TimeZone,
    now: Timestamp,
    retry_after: Duration,
) -> Option<Timestamp> {
    let next = next_due(when, tz, now);
    let retry = state
        .zip(latest_due(when, tz, now))
        .and_then(|(state, due)| {
            let undone = state
                .done_due_at
                .is_none_or(|done| done < due.as_millisecond());
            undone
                .then(|| retry_at(state, due, retry_after))
                .flatten()
                .filter(|retry| *retry > now)
        });
    match (next, retry) {
        (Some(next), Some(retry)) => Some(next.min(retry)),
        (next, retry) => next.or(retry),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use jiff::tz::Offset;

    use super::*;

    fn seoul() -> TimeZone {
        TimeZone::fixed(Offset::constant(9))
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn ms(text: &str) -> i64 {
        at(text).as_millisecond()
    }

    static NIGHTLY: LazyLock<When> = LazyLock::new(|| When::At(vec![Time::constant(2, 30, 0, 0)]));
    static TWICE: LazyLock<When> = LazyLock::new(|| {
        When::At(vec![
            Time::constant(13, 0, 0, 0),
            Time::constant(2, 30, 0, 0),
        ])
    });
    const RETRY: Duration = Duration::from_secs(30 * 60);

    #[test]
    fn latest_and_next_due_in_local_time() {
        let tz = seoul();
        // 2026-11-28 10:00 in Seoul.
        let now = at("2026-11-28T01:00:00Z");
        assert_eq!(
            latest_due(&NIGHTLY, &tz, now),
            Some(at("2026-11-27T17:30:00Z")),
            "02:30 today in Seoul"
        );
        assert_eq!(
            next_due(&NIGHTLY, &tz, now),
            Some(at("2026-11-28T17:30:00Z")),
            "02:30 tomorrow"
        );
        assert_eq!(
            latest_due(&TWICE, &tz, now),
            Some(at("2026-11-27T17:30:00Z"))
        );
        assert_eq!(
            next_due(&TWICE, &tz, now),
            Some(at("2026-11-28T04:00:00Z")),
            "13:00 today"
        );

        // Before 02:30 the latest one is yesterday's.
        let early = at("2026-11-27T16:00:00Z");
        assert_eq!(
            latest_due(&NIGHTLY, &tz, early),
            Some(at("2026-11-26T17:30:00Z"))
        );
        // Exactly at the time it is due, and the next one is a day later.
        let exact = at("2026-11-27T17:30:00Z");
        assert_eq!(latest_due(&NIGHTLY, &tz, exact), Some(exact));
        assert_eq!(
            next_due(&NIGHTLY, &tz, exact),
            Some(at("2026-11-28T17:30:00Z"))
        );
        assert_eq!(latest_due(&When::At(vec![]), &tz, now), None);
        assert_eq!(next_due(&When::At(vec![]), &tz, now), None);
    }

    #[test]
    fn a_time_that_a_clock_change_skips_runs_once_on_that_day() {
        // On 2026-03-08, 02:30 does not exist in New York; the run takes place once, an hour later.
        let tz = TimeZone::get("America/New_York").unwrap();
        let before = at("2026-03-08T06:00:00Z");
        let due = next_due(&NIGHTLY, &tz, before).unwrap();
        assert_eq!(due, at("2026-03-08T07:30:00Z"));
        assert_eq!(
            next_due(&NIGHTLY, &tz, due),
            Some(at("2026-03-09T06:30:00Z"))
        );
    }

    const QUARTER: When = When::Every(Duration::from_secs(15 * 60));

    #[test]
    fn an_interval_is_due_at_its_multiples_since_the_epoch() {
        // An interval does not read the time zone.
        let tz = TimeZone::get("America/New_York").unwrap();
        let now = at("2026-11-28T01:07:30Z");
        assert_eq!(
            latest_due(&QUARTER, &tz, now),
            Some(at("2026-11-28T01:00:00Z"))
        );
        assert_eq!(
            next_due(&QUARTER, &tz, now),
            Some(at("2026-11-28T01:15:00Z"))
        );
        // Exactly on a multiple it is due, and the next one is an interval later.
        let exact = at("2026-11-28T01:15:00Z");
        assert_eq!(latest_due(&QUARTER, &tz, exact), Some(exact));
        assert_eq!(
            next_due(&QUARTER, &tz, exact),
            Some(at("2026-11-28T01:30:00Z"))
        );
        // A length that does not divide the day keeps counting across midnight.
        let seven_hours = When::Every(Duration::from_secs(7 * 3600));
        assert_eq!(
            latest_due(&seven_hours, &tz, at("1970-01-02T05:00:00Z")),
            Some(at("1970-01-02T04:00:00Z"))
        );
        assert_eq!(
            next_due(&seven_hours, &tz, at("1970-01-02T05:00:00Z")),
            Some(at("1970-01-02T11:00:00Z"))
        );
    }

    #[test]
    fn an_interval_under_a_millisecond_is_never_due() {
        let now = at("2026-11-28T01:07:30Z");
        for every in [Duration::ZERO, Duration::from_micros(999)] {
            let when = When::Every(every);
            assert_eq!(latest_due(&when, &seoul(), now), None);
            assert_eq!(next_due(&when, &seoul(), now), None);
            assert_eq!(next_wake(None, &when, &seoul(), now, RETRY), None);
        }
    }

    #[test]
    fn an_interval_runs_once_per_multiple_and_once_for_all_it_missed() {
        let tz = seoul();
        let registered = ScheduleState {
            done_due_at: Some(ms("2026-11-28T01:00:00Z")),
            last_attempt_at: None,
        };
        let before = at("2026-11-28T01:14:59Z");
        assert_eq!(
            decide(
                Some(registered),
                latest_due(&QUARTER, &tz, before),
                before,
                RETRY
            ),
            Decision::Wait
        );
        let after = at("2026-11-28T01:15:01Z");
        assert_eq!(
            decide(
                Some(registered),
                latest_due(&QUARTER, &tz, after),
                after,
                RETRY
            ),
            Decision::Run {
                due: at("2026-11-28T01:15:00Z")
            }
        );
        // Down for a day: 96 multiples passed, one run.
        let late = at("2026-11-29T01:20:00Z");
        assert_eq!(
            decide(
                Some(registered),
                latest_due(&QUARTER, &tz, late),
                late,
                RETRY
            ),
            Decision::Run {
                due: at("2026-11-29T01:15:00Z")
            }
        );
    }

    #[test]
    fn a_failed_interval_run_is_tried_again_at_the_retry_or_the_next_multiple_whichever_is_first() {
        let tz = seoul();
        let failed = ScheduleState {
            done_due_at: Some(ms("2026-11-28T01:00:00Z")),
            last_attempt_at: Some(ms("2026-11-28T01:15:05Z")),
        };
        let now = at("2026-11-28T01:16:00Z");
        // The retry wait of 30 minutes is longer than the interval: the next multiple comes first.
        assert_eq!(
            next_wake(Some(failed), &QUARTER, &tz, now, RETRY),
            Some(at("2026-11-28T01:30:00Z"))
        );
        let next = at("2026-11-28T01:30:01Z");
        assert_eq!(
            decide(Some(failed), latest_due(&QUARTER, &tz, next), next, RETRY),
            Decision::Run {
                due: at("2026-11-28T01:30:00Z")
            }
        );
        // A retry wait shorter than the interval: the retry comes first.
        let short = Duration::from_secs(5 * 60);
        assert_eq!(
            next_wake(Some(failed), &QUARTER, &tz, now, short),
            Some(at("2026-11-28T01:20:05Z"))
        );
        assert_eq!(
            decide(Some(failed), latest_due(&QUARTER, &tz, now), now, short),
            Decision::Wait
        );
        let retry = at("2026-11-28T01:20:05Z");
        assert_eq!(
            decide(Some(failed), latest_due(&QUARTER, &tz, retry), retry, short),
            Decision::Run {
                due: at("2026-11-28T01:15:00Z")
            }
        );
    }

    #[test]
    fn a_new_entry_registers_without_running() {
        let now = at("2026-11-28T01:00:00Z");
        let due = latest_due(&NIGHTLY, &seoul(), now);
        assert_eq!(
            decide(None, due, now, RETRY),
            Decision::Register { due: due.unwrap() }
        );
    }

    #[test]
    fn r11_passing_a_scheduled_time_runs_the_entry_once() {
        let tz = seoul();
        let registered = ScheduleState {
            done_due_at: Some(ms("2026-11-27T17:30:00Z")),
            last_attempt_at: None,
        };
        let before = at("2026-11-28T17:29:00Z");
        assert_eq!(
            decide(
                Some(registered),
                latest_due(&NIGHTLY, &tz, before),
                before,
                RETRY
            ),
            Decision::Wait
        );
        let after = at("2026-11-28T17:30:30Z");
        let due = latest_due(&NIGHTLY, &tz, after);
        assert_eq!(
            decide(Some(registered), due, after, RETRY),
            Decision::Run {
                due: at("2026-11-28T17:30:00Z")
            }
        );
        let done = ScheduleState {
            done_due_at: Some(ms("2026-11-28T17:30:00Z")),
            last_attempt_at: Some(ms("2026-11-28T17:30:30Z")),
        };
        assert_eq!(
            decide(Some(done), due, at("2026-11-28T18:00:00Z"), RETRY),
            Decision::Wait,
            "done is done"
        );
    }

    #[test]
    fn r16_missed_runs_are_caught_up_once_whatever_their_number() {
        let tz = seoul();
        // The daemon was down for five days.
        let stale = ScheduleState {
            done_due_at: Some(ms("2026-11-22T17:30:00Z")),
            last_attempt_at: None,
        };
        let start = at("2026-11-28T01:00:00Z");
        let due = latest_due(&NIGHTLY, &tz, start);
        assert_eq!(
            decide(Some(stale), due, start, RETRY),
            Decision::Run {
                due: at("2026-11-27T17:30:00Z")
            }
        );
        let caught_up = ScheduleState {
            done_due_at: due.map(Timestamp::as_millisecond),
            last_attempt_at: Some(start.as_millisecond()),
        };
        assert_eq!(
            decide(Some(caught_up), due, at("2026-11-28T01:01:00Z"), RETRY),
            Decision::Wait
        );
    }

    #[test]
    fn a_failed_attempt_is_retried_after_the_wait_and_the_next_time_moves_on() {
        let tz = seoul();
        let due = at("2026-11-28T17:30:00Z");
        let failed = ScheduleState {
            done_due_at: Some(ms("2026-11-27T17:30:00Z")),
            last_attempt_at: Some(ms("2026-11-28T17:30:05Z")),
        };
        let soon = at("2026-11-28T17:50:00Z");
        assert_eq!(
            decide(Some(failed), Some(due), soon, RETRY),
            Decision::Wait,
            "within the retry wait"
        );
        let later = at("2026-11-28T18:00:05Z");
        assert_eq!(
            decide(Some(failed), Some(due), later, RETRY),
            Decision::Run { due }
        );
        assert_eq!(
            next_wake(Some(failed), &NIGHTLY, &tz, soon, RETRY),
            Some(at("2026-11-28T18:00:05Z"))
        );

        // Failing until the next day: the next scheduled time takes over.
        let still_failing = ScheduleState {
            last_attempt_at: Some(ms("2026-11-29T17:20:00Z")),
            ..failed
        };
        let next_day = at("2026-11-29T17:30:01Z");
        let next_due = latest_due(&NIGHTLY, &tz, next_day);
        assert_eq!(
            decide(Some(still_failing), next_due, next_day, RETRY),
            Decision::Run {
                due: at("2026-11-29T17:30:00Z")
            }
        );
    }

    #[test]
    fn a_retry_wait_past_the_last_instant_waits_for_the_next_time() {
        let tz = seoul();
        let due = at("2026-11-28T17:30:00Z");
        let failed = ScheduleState {
            done_due_at: Some(ms("2026-11-27T17:30:00Z")),
            last_attempt_at: Some(ms("2026-11-28T17:30:05Z")),
        };
        let soon = at("2026-11-28T17:31:00Z");
        // 1e10 minutes go past 9999, and the longest Duration past what a signed one holds.
        for wait in [Duration::from_secs(600_000_000_000), Duration::MAX] {
            assert_eq!(
                decide(Some(failed), Some(due), soon, wait),
                Decision::Wait,
                "{wait:?}"
            );
            assert_eq!(
                next_wake(Some(failed), &NIGHTLY, &tz, soon, wait),
                Some(at("2026-11-29T17:30:00Z"))
            );
        }
    }

    #[test]
    fn an_attempt_for_an_older_time_does_not_delay_a_newer_one() {
        let failed_yesterday = ScheduleState {
            done_due_at: Some(ms("2026-11-26T17:30:00Z")),
            last_attempt_at: Some(ms("2026-11-28T17:29:00Z")),
        };
        let due = at("2026-11-28T17:30:00Z");
        let now = at("2026-11-28T17:30:01Z");
        assert_eq!(
            decide(Some(failed_yesterday), Some(due), now, RETRY),
            Decision::Run { due }
        );
    }

    #[test]
    fn the_next_wake_is_the_next_time_when_nothing_failed() {
        let tz = seoul();
        let done = ScheduleState {
            done_due_at: Some(ms("2026-11-27T17:30:00Z")),
            last_attempt_at: Some(ms("2026-11-27T17:31:00Z")),
        };
        let now = at("2026-11-28T01:00:00Z");
        assert_eq!(
            next_wake(Some(done), &NIGHTLY, &tz, now, RETRY),
            Some(at("2026-11-28T17:30:00Z"))
        );
        assert_eq!(
            next_wake(None, &NIGHTLY, &tz, now, RETRY),
            Some(at("2026-11-28T17:30:00Z"))
        );
    }
}

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use serde_json::json;

use super::plan::{Seen, Sweep};
use super::*;
use crate::jira::{Comment, Comments, Stamp};

/// 2026-12-01T03:00:20Z.
const T: i64 = 1_796_094_020_000;
/// The end of the runs whose clock stands still.
const U: i64 = T + 3_600_000;

fn stamp(ms: i64) -> Stamp {
    let at = jiff::Timestamp::from_millisecond(ms).unwrap();
    Stamp::parse(&at.to_string()).unwrap()
}

fn issue(id: u64, updated: i64) -> Issue {
    Issue {
        id: IssueId(id),
        key: format!("DEMO-{id}"),
        summary: "v0".to_string(),
        description: None,
        created: stamp(T - 86_400_000),
        updated: stamp(updated),
        creator: None,
        security: None,
        comments: Comments::default(),
        history: vec![],
        history_missing: 0,
    }
}

fn page(total: u32, issues: &[(u64, i64)]) -> Page {
    page_with_left_out(total, issues, 0)
}

/// A page that also held `left_out` issues it could not read.
fn page_with_left_out(total: u32, issues: &[(u64, i64)], left_out: usize) -> Page {
    Page {
        total,
        issues: issues.iter().map(|(id, at)| issue(*id, *at)).collect(),
        left_out: vec!["an issue cannot be read".to_string(); left_out],
    }
}

/// The end of the run in the transition tests, with an index lag of 5 minutes.
const H: Horizon = Horizon {
    until: Ms(U),
    lag: LAG,
};
const LAG: Duration = Duration::from_secs(300);

fn config(page_size: u32) -> Config {
    config_with_lag(page_size, Some(LAG.as_secs()))
}

/// Without `lag`, the configuration leaves `index_lag_seconds` out.
fn config_with_lag(page_size: u32, lag: Option<u64>) -> Config {
    let mut config = json!({
        "base_url": "https://jira.example.com",
        "jql": "project = DEMO",
        "page_size": page_size,
    });
    if let Some(lag) = lag {
        config["index_lag_seconds"] = json!(lag);
    }
    Config::parse(config).unwrap()
}

fn ids(issues: &[Issue]) -> Vec<u64> {
    issues.iter().map(|issue| issue.id.0).collect()
}

fn sweep(at: i64, start_at: u32, seen: Option<(u32, &[u64])>, restarts: u8) -> Plan {
    Plan::Sweep(Sweep {
        at: Ms(at),
        width: 1000,
        found: false,
        start_at,
        seen: seen.map(|(total, ids)| Seen {
            total,
            ids: ids.iter().map(|id| IssueId(*id)).collect(),
        }),
        restarts,
    })
}

fn climb(from: Option<i64>) -> Plan {
    Plan::Climb {
        from: from.map(Ms),
        width: 1000,
    }
}

/// `plan`, a sweep, with its window `width` ms wide and `found` set.
fn widened(plan: Plan, width: i64, found: bool) -> Plan {
    match plan {
        Plan::Sweep(sweep) => Plan::Sweep(Sweep {
            width,
            found,
            ..sweep
        }),
        Plan::Climb { from, .. } => Plan::Climb { from, width },
        plan => plan,
    }
}

fn done(frontier: Option<i64>) -> Plan {
    Plan::Done {
        frontier: frontier.map(Ms),
    }
}

// --- The plan, one transition at a time ---

#[test]
fn a_run_starts_the_index_lag_before_its_cursor() {
    assert_eq!(Plan::start(Resume::Fresh, LAG), climb(None));
    assert_eq!(Plan::start(Resume::Foreign, LAG), climb(None));
    assert_eq!(
        Plan::start(Resume::At(Ms(T)), LAG),
        climb(Some(T - 300_000))
    );
    assert_eq!(Plan::start(Resume::At(Ms(299_000)), LAG), climb(None));
    let quarter = Duration::from_secs(900);
    assert_eq!(
        Plan::start(Resume::At(Ms(T)), quarter),
        climb(Some(T - 900_000))
    );
    assert_eq!(
        Plan::start(Resume::At(Ms(T)), Duration::ZERO),
        climb(Some(T))
    );
}

#[test]
fn an_issue_edited_within_the_index_lag_of_the_end_does_not_move_the_frontier() {
    let quarter = Horizon {
        until: Ms(U),
        lag: Duration::from_secs(900),
    };
    let advance = climb(Some(T))
        .advance(
            page(9, &[(1, T), (2, T + 1000), (3, U - 300_001)]),
            quarter,
            50,
        )
        .unwrap();
    assert_eq!(advance.next, climb(Some(T + 1000)));
    let advance = climb(Some(T))
        .advance(page(9, &[(1, T), (2, U - 900_001)]), quarter, 50)
        .unwrap();
    assert_eq!(advance.next, climb(Some(U - 900_001)));
}

#[test]
fn each_plan_asks_its_own_search() {
    let config = config(50);
    let jql = &config.jql;
    let text = |plan: Plan| {
        plan.query(jql, 50, Ms(U))
            .unwrap()
            .map(|q| (q.text(), q.start_at))
    };
    assert_eq!(
        text(climb(None)),
        Some((
            format!("(project = DEMO) AND updated < {U} ORDER BY updated ASC, id ASC"),
            0
        ))
    );
    assert_eq!(
        text(climb(Some(T))),
        Some((
            format!(
                "(project = DEMO) AND updated >= {T} AND updated < {U} ORDER BY updated ASC, id ASC"
            ),
            0
        ))
    );
    assert_eq!(
        text(sweep(T, 4, Some((9, &[1])), 0)),
        Some((
            format!(
                "(project = DEMO) AND updated >= {T} AND updated < {} ORDER BY updated ASC, id ASC",
                T + 1000
            ),
            4
        ))
    );
    assert_eq!(
        text(sweep(U - 500, 0, None, 0)),
        Some((
            format!(
                "(project = DEMO) AND updated >= {} AND updated < {U} ORDER BY updated ASC, id ASC",
                U - 500
            ),
            0
        ))
    );
    assert_eq!(text(done(Some(T))), None);
    let query = climb(None).query(jql, 50, Ms(U)).unwrap().unwrap();
    assert_eq!(query.max_results, 50);
}

#[test]
fn a_second_is_not_read_past_the_ten_thousandth_issue() {
    let config = config(100);
    let at = |start_at: u32| sweep(T, start_at, Some((20_000, &[1])), 0);
    let query = at(9_900).query(&config.jql, 100, Ms(U)).unwrap().unwrap();
    assert_eq!(query.start_at, 9_900);
    let error = at(10_000).query(&config.jql, 100, Ms(U)).unwrap_err();
    assert!(error.contains("10,000 issues"), "{error}");
    assert!(at(9_901).query(&config.jql, 100, Ms(U)).is_err());
}

#[test]
fn a_wide_window_is_halved_as_soon_as_its_last_page_could_start_past_the_limit() {
    // A server that answers fewer issues than asked leaves the offsets anywhere: the last page
    // of a window of 9,902 issues may start at 9,901, and 9,901 + 100 passes 10,000.
    let wide = || widened(sweep(T, 0, None, 0), 8000, false);
    let advance = wide()
        .advance(page(9_902, &[(1, T - 9000)]), H, 100)
        .unwrap();
    assert_eq!(advance.next, widened(sweep(T, 0, None, 0), 4000, false));
    assert_eq!(ids(&advance.emit), [1]);
    let advance = wide()
        .advance(page(9_901, &[(1, T - 9000)]), H, 100)
        .unwrap();
    assert_eq!(
        advance.next,
        widened(sweep(T, 1, Some((9_901, &[1])), 0), 8000, false)
    );
}

#[test]
fn an_empty_search_ends_the_run_at_until() {
    let advance = climb(Some(T)).advance(page(0, &[]), H, 50).unwrap();
    assert!(advance.emit.is_empty());
    assert_eq!(advance.next, done(Some(U)));
    assert_eq!(advance.next.frontier(), Some(Ms(U)));
    assert!(climb(Some(T)).advance(page(3, &[]), H, 50).is_err());
}

#[test]
fn the_last_page_ends_the_run_at_until() {
    let advance = climb(None)
        .advance(page(2, &[(1, T), (2, T + 5000)]), H, 50)
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2]);
    assert_eq!(advance.next, done(Some(U)));
}

#[test]
fn a_full_page_climbs_to_its_last_issue() {
    let advance = climb(Some(T))
        .advance(page(9, &[(1, T), (2, T + 1000), (3, T + 7000)]), H, 50)
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2, 3]);
    assert_eq!(advance.next, climb(Some(T + 7000)));
    assert_eq!(advance.next.frontier(), Some(Ms(T + 7000)));
}

#[test]
fn a_full_page_of_one_second_turns_to_reading_that_second_by_offset() {
    let advance = climb(Some(T - 5000))
        .advance(page(9, &[(1, T), (2, T), (3, T)]), H, 50)
        .unwrap();
    assert!(advance.emit.is_empty());
    assert_eq!(advance.next, sweep(T, 0, None, 0));
    assert_eq!(advance.next.frontier(), Some(Ms(T)));
    assert!(advance.note.is_some());
}

#[test]
fn an_issue_updated_less_than_five_minutes_before_until_is_written_but_moves_nothing() {
    // Jira sorts by its index and answers with the time of its database: issue 3 was edited
    // during the run, or just before it while the index had not caught up.
    for edited in [U + 4000, U, U - 2000, U - 299_000] {
        let advance = climb(Some(T))
            .advance(page(9, &[(1, T), (2, T + 1000), (3, edited)]), H, 50)
            .unwrap();
        assert_eq!(ids(&advance.emit), [1, 2, 3]);
        assert_eq!(advance.next, climb(Some(T + 1000)));
    }
    let advance = climb(Some(T))
        .advance(page(9, &[(1, T), (2, U - 300_001)]), H, 50)
        .unwrap();
    assert_eq!(advance.next, climb(Some(U - 300_001)));

    let advance = climb(Some(T))
        .advance(page(9, &[(1, T), (2, U), (3, T)]), H, 50)
        .unwrap();
    assert!(advance.emit.is_empty());
    assert_eq!(advance.next, sweep(T, 0, None, 0));
}

#[test]
fn a_returned_time_before_from_moves_nothing() {
    // Issue 2 sorts after `from` by its index but answers with an earlier database time, as
    // after a restore without a reindex.
    let advance = climb(Some(T + 3000))
        .advance(page(9, &[(1, T + 3000), (2, T + 1000)]), H, 50)
        .unwrap();
    assert_eq!(advance.next, sweep(T + 3000, 0, None, 0));
    assert_eq!(ids(&advance.emit), [2]);

    let advance = climb(Some(T + 3000))
        .advance(
            page(9, &[(1, T + 3000), (2, T + 1000), (3, T + 6000)]),
            H,
            50,
        )
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2, 3]);
    assert_eq!(advance.next, climb(Some(T + 6000)));

    let advance = climb(Some(T + 3500))
        .advance(page(9, &[(1, T + 1000), (2, T + 2000)]), H, 50)
        .unwrap();
    assert_eq!(advance.next, sweep(T + 3000, 0, None, 0));
}

#[test]
fn a_full_page_of_issues_updated_during_the_run_ends_it_where_it_was() {
    let advance = climb(Some(T))
        .advance(page(9, &[(1, U), (2, U + 1000)]), H, 50)
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2]);
    assert_eq!(advance.next, done(Some(T)));
    assert!(matches!(advance.note, Some(Note::Warn(_))));
}

#[test]
fn a_second_is_read_page_by_page_and_then_the_climb_goes_on() {
    let advance = sweep(T, 0, None, 0)
        .advance(page(5, &[(1, T), (2, T)]), H, 50)
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2]);
    assert_eq!(
        advance.next,
        widened(sweep(T, 2, Some((5, &[1, 2])), 0), 1000, true)
    );
    assert_eq!(advance.next.frontier(), Some(Ms(T)));

    let advance = sweep(T, 2, Some((5, &[1, 2])), 1)
        .advance(page(5, &[(3, T), (4, T + 999), (5, T + 999)]), H, 50)
        .unwrap();
    assert_eq!(ids(&advance.emit), [3, 4, 5]);
    assert_eq!(advance.next, climb(Some(T + 1000)));
}

#[test]
fn a_window_without_a_usable_time_makes_the_next_one_twice_as_wide() {
    // Issues 1 and 2 answer with times before the search: their place in the index is unknown.
    let stray = page(9, &[(1, T - 9000), (2, T - 8000)]);
    let advance = widened(climb(Some(T + 2500)), 4000, false)
        .advance(stray.clone(), H, 50)
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2]);
    assert_eq!(
        advance.next,
        widened(sweep(T + 2000, 0, None, 0), 4000, false)
    );
    let config = config(2);
    let query = advance.next.query(&config.jql, 2, Ms(U)).unwrap().unwrap();
    assert_eq!(
        (query.from, query.until),
        (Some(Ms(T + 2000)), Ms(T + 6000))
    );
    // A wide window ends 5 minutes before `until`; one that starts later ends at `until`.
    for (from, width) in [
        (U - 302_000, 2000),
        (U - 300_000, 300_000),
        (U - 9000, 9000),
    ] {
        let advance = widened(climb(Some(from)), 8000, false)
            .advance(stray.clone(), H, 50)
            .unwrap();
        assert_eq!(
            advance.next,
            widened(sweep(from, 0, None, 0), width, false),
            "{from}"
        );
    }

    let wide = |width: i64| widened(sweep(T, 0, None, 0), width, false);
    for (width, next) in [(1000, 2000), (4000, 8000), (64_000_000, 86_400_000)] {
        let advance = wide(width)
            .advance(
                page(2, &[(1, T - 9000), (2, T - 8000)]),
                Horizon {
                    until: Ms(U + 86_400_000 * 2),
                    lag: LAG,
                },
                50,
            )
            .unwrap();
        assert_eq!(ids(&advance.emit), [1, 2]);
        assert_eq!(
            advance.next,
            widened(climb(Some(T + width)), next, false),
            "{width}"
        );
    }
    let advance = wide(1000).advance(page(0, &[]), H, 50).unwrap();
    assert_eq!(advance.next, widened(climb(Some(T + 1000)), 2000, false));
    let advance = widened(sweep(T, 2, Some((3, &[1, 2])), 0), 1000, true)
        .advance(page(3, &[(3, T - 9000)]), H, 50)
        .unwrap();
    assert_eq!(
        advance.next,
        climb(Some(T + 1000)),
        "a page before held a usable time"
    );
}

#[test]
fn a_usable_time_in_a_wide_window_climbs_on_from_it() {
    let advance = widened(sweep(T, 0, None, 0), 8000, false)
        .advance(
            page(
                9,
                &[(1, T - 9000), (2, T + 3000), (3, T + 5000), (4, T + 8000)],
            ),
            H,
            50,
        )
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2, 3, 4]);
    assert_eq!(advance.next, climb(Some(T + 5000)));
    assert_eq!(advance.next.frontier(), Some(Ms(T + 5000)));
    // A time after the window moves nothing: the index put the issue there.
    let advance = widened(sweep(T, 0, None, 0), 8000, false)
        .advance(page(9, &[(1, T - 9000), (2, U - 1000)]), H, 50)
        .unwrap();
    assert_eq!(
        advance.next,
        widened(sweep(T, 2, Some((9, &[1, 2])), 0), 8000, false)
    );
}

#[test]
fn a_second_that_changes_while_read_is_read_again() {
    let restarted = sweep(T, 0, None, 1);
    for (why, page) in [
        ("count changed", page(4, &[(3, T), (4, T)])),
        ("id repeated", page(5, &[(2, T), (3, T)])),
    ] {
        let advance = sweep(T, 2, Some((5, &[1, 2])), 0)
            .advance(page, H, 50)
            .unwrap();
        assert!(advance.emit.is_empty(), "{why}");
        assert_eq!(advance.next, restarted, "{why}");
        assert!(advance.note.is_some(), "{why}");
        assert_eq!(advance.wait, Duration::from_secs(1), "{why}");
    }
}

#[test]
fn an_issue_whose_returned_time_lies_outside_the_second_belongs_to_it() {
    // The index put it in the second; only its database time lies elsewhere.
    for outside in [T - 1, T + 1000, U - 300_001, U - 1000, U + 1] {
        let advance = sweep(T, 2, Some((5, &[1, 2])), 0)
            .advance(page(5, &[(3, outside), (4, T)]), H, 50)
            .unwrap();
        assert_eq!(ids(&advance.emit), [3, 4], "{outside}");
        assert_eq!(
            advance.next,
            widened(sweep(T, 4, Some((5, &[1, 2, 3, 4])), 0), 1000, true),
            "{outside}"
        );
    }
}

#[test]
fn a_second_that_keeps_changing_or_a_short_count_fails() {
    let error = sweep(T, 2, Some((5, &[1, 2])), MAX_RESTARTS)
        .advance(page(4, &[(3, T)]), H, 50)
        .unwrap_err();
    assert!(error.contains("4 times"), "{error}");
    assert!(
        sweep(T, 2, Some((5, &[1, 2])), 0)
            .advance(page(5, &[]), H, 50)
            .is_err()
    );
}

#[test]
fn an_issue_left_out_counts_as_received_and_moves_nothing() {
    let advance = climb(None)
        .advance(page_with_left_out(3, &[(1, T), (2, T + 5000)], 1), H, 50)
        .unwrap();
    assert_eq!(ids(&advance.emit), [1, 2]);
    assert_eq!(advance.next, done(Some(U)), "the last page");

    let advance = climb(Some(T))
        .advance(page_with_left_out(9, &[(1, T), (2, T + 1000)], 1), H, 50)
        .unwrap();
    assert_eq!(advance.next, climb(Some(T + 1000)));

    let advance = sweep(T, 2, Some((5, &[1, 2])), 0)
        .advance(page_with_left_out(5, &[(3, T)], 1), H, 50)
        .unwrap();
    assert_eq!(
        advance.next,
        widened(sweep(T, 4, Some((5, &[1, 2, 3])), 0), 1000, true),
        "the offset passes the issue left out"
    );
    let advance = sweep(T, 2, Some((5, &[1, 2])), 0)
        .advance(page_with_left_out(5, &[], 3), H, 50)
        .unwrap();
    assert_eq!(advance.next, widened(climb(Some(T + 1000)), 2000, false));
    let advance = climb(Some(T))
        .advance(page_with_left_out(1, &[], 1), H, 50)
        .unwrap();
    assert_eq!(advance.next, done(Some(U)));
}

#[test]
fn a_full_page_without_a_time_but_with_an_issue_left_out_reads_the_window_after_the_search() {
    // The place of an issue that cannot be read is unknown, as that of a stray.
    for readable in [&[][..], &[(1, U - 1000)][..]] {
        let advance = climb(Some(T + 2500))
            .advance(page_with_left_out(9, readable, 2), H, 50)
            .unwrap();
        assert!(advance.emit.is_empty());
        assert_eq!(advance.next, sweep(T + 2000, 0, None, 0), "{readable:?}");
        // Without a start, one window holds every time that may move the search.
        let advance = climb(None)
            .advance(page_with_left_out(9, readable, 2), H, 50)
            .unwrap();
        assert_eq!(
            advance.next,
            widened(sweep(0, 0, None, 0), U - 300_000, false),
            "{readable:?}"
        );
    }
}

// --- The cursor ---

#[test]
fn a_cursor_resumes_only_its_own_scope() {
    assert_eq!(resume(None, "abc").unwrap(), Resume::Fresh);
    assert_eq!(resume(Some(Value::Null), "abc").unwrap(), Resume::Fresh);
    assert_eq!(
        resume(Some(json!({"v": 1, "scope": "abc", "since": T})), "abc").unwrap(),
        Resume::At(Ms(T))
    );
    assert_eq!(
        resume(Some(json!({"v": 1, "scope": "xyz", "since": T})), "abc").unwrap(),
        Resume::Foreign
    );
    for bad in [
        json!({"v": 2, "scope": "abc", "since": T}),
        json!({"v": 1, "scope": "abc"}),
        json!({"v": 1, "scope": "abc", "since": T, "more": 1}),
        json!("since"),
    ] {
        let error = resume(Some(bad.clone()), "abc").unwrap_err();
        assert!(error.contains("--full"), "{bad}: {error}");
    }
}

// --- Lines, requests and sleeps on one timeline ---

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Line(Value),
    Request(String),
    Sleep(Duration),
    /// The model after a request: the id, the index time and whether the index caught up, of
    /// each issue the plugin can read.
    World(Vec<(u64, i64, bool)>),
}

type Timeline = Rc<RefCell<Vec<Event>>>;

/// Stdout that records each line on the timeline and fails from line `die_at` on: a host that
/// ended the run.
struct Lines {
    timeline: Timeline,
    partial: String,
    written: usize,
    die_at: Option<usize>,
}

impl Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.die_at.is_some_and(|die| self.written >= die) {
            return Err(std::io::Error::other("the host ended the run"));
        }
        self.partial.push_str(std::str::from_utf8(buf).unwrap());
        while let Some(end) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=end).collect();
            let value = serde_json::from_str(line.trim_end()).unwrap();
            self.timeline.borrow_mut().push(Event::Line(value));
            self.written += 1;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Recorder(Timeline);

impl Sleeper for Recorder {
    fn sleep(&mut self, wait: Duration) {
        self.0.borrow_mut().push(Event::Sleep(wait));
    }
}

fn lines(timeline: &Timeline) -> Vec<Value> {
    timeline
        .borrow()
        .iter()
        .filter_map(|event| match event {
            Event::Line(value) => Some(value.clone()),
            _ => None,
        })
        .collect()
}

fn sleeps(timeline: &Timeline) -> Vec<u64> {
    timeline
        .borrow()
        .iter()
        .filter_map(|event| match event {
            Event::Sleep(wait) => Some(wait.as_secs()),
            _ => None,
        })
        .collect()
}

/// No two blocking operations follow each other without a line between them.
fn assert_lively(timeline: &Timeline) {
    let events: Vec<Event> = timeline
        .borrow()
        .iter()
        .filter(|event| !matches!(event, Event::World(_)))
        .cloned()
        .collect();
    for pair in events.windows(2) {
        assert!(
            matches!(pair[0], Event::Line(_)) || matches!(pair[1], Event::Line(_)),
            "{pair:?} in {events:?}"
        );
    }
}

fn out(timeline: &Timeline, die_at: Option<usize>) -> Out<Lines> {
    Out::new(Lines {
        timeline: timeline.clone(),
        partial: String::new(),
        written: 0,
        die_at,
    })
}

#[test]
fn a_blocking_operation_follows_a_line() {
    let timeline = Timeline::default();
    let mut out = out(&timeline, None);
    out.before_blocking(|| "first".to_string()).unwrap();
    assert!(lines(&timeline).is_empty());
    out.before_blocking(|| "second".to_string()).unwrap();
    out.before_blocking(|| "third".to_string()).unwrap();
    out.log("info", "progress").unwrap();
    out.before_blocking(|| "fourth".to_string()).unwrap();
    let msgs: Vec<String> = lines(&timeline)
        .iter()
        .map(|line| line["msg"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(msgs.len(), 3);
    assert!(msgs[0].contains("second") && msgs[1].contains("third"));
    assert_eq!(msgs[2], "progress");
}

#[test]
fn no_log_record_holds_the_token_or_the_start_of_it_that_a_cut_left() {
    let timeline = Timeline::default();
    let token = "pat-6f1d0e2c9b8a";
    let mut out = out(&timeline, None).hiding(Some(token.to_string()));
    out.log(
        "warn",
        &format!("403: Authorization: Bearer {token}; again {token}{token}, cut pat-6f, short pat-6 stays"),
    )
    .unwrap();
    assert_eq!(
        lines(&timeline)[0]["msg"],
        "403: Authorization: Bearer ***; again ******, cut ***, short pat-6 stays"
    );
    assert_eq!(
        out.hide(&format!("{token} at the start")),
        "*** at the start"
    );
    assert_eq!(out.hide("한글 pat-6f1d0e 끝"), "한글 *** 끝");
    out.record(&json!({"type": "item", "text": token})).unwrap();
    assert_eq!(lines(&timeline)[1]["text"], token, "an item is Jira's data");

    let plain = Out::new(Vec::new());
    assert_eq!(plain.hide("pat-6f1d0e2c9b8a"), "pat-6f1d0e2c9b8a");
}

/// A request that answers from a script and records itself on the timeline.
fn scripted<T: Clone>(
    timeline: &Timeline,
    answers: Vec<Result<T, Failure>>,
) -> impl FnMut() -> Result<T, Failure> {
    let timeline = timeline.clone();
    let mut answers = VecDeque::from(answers);
    move || {
        timeline
            .borrow_mut()
            .push(Event::Request("scripted".to_string()));
        answers.pop_front().expect("no request after the script")
    }
}

#[test]
fn a_transient_failure_is_tried_again_after_one_two_and_four_seconds() {
    let timeline = Timeline::default();
    let transient = || {
        Err(Failure::Transient(
            "GET /x: the server answered 502".to_string(),
        ))
    };
    let request = scripted(&timeline, vec![transient(), transient(), Ok(7)]);
    let got = call(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        request,
    );
    assert_eq!(got, Ok(7));
    assert_eq!(sleeps(&timeline), [1, 2]);
    assert_lively(&timeline);

    let timeline = Timeline::default();
    let request = scripted(&timeline, vec![transient(); 4]);
    let error = call::<u8, _>(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        request,
    )
    .unwrap_err();
    assert!(
        error.contains("502") && error.contains("4 tries"),
        "{error}"
    );
    assert_eq!(sleeps(&timeline), [1, 2, 4]);
}

#[test]
fn a_throttle_is_waited_out_in_pieces_with_a_line_before_each() {
    let timeline = Timeline::default();
    let request = scripted(
        &timeline,
        vec![
            Err(Failure::Throttled(Some(Duration::from_secs(150)))),
            Err(Failure::Throttled(None)),
            Err(Failure::Throttled(Some(Duration::ZERO))),
            Ok("page"),
        ],
    );
    let got = call(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        request,
    );
    assert_eq!(got, Ok("page"));
    assert_eq!(sleeps(&timeline), [60, 60, 30, 10, 2]);
    assert_lively(&timeline);
}

#[test]
fn a_throttle_that_names_no_wait_still_backs_off() {
    let timeline = Timeline::default();
    let mut answers = vec![Err(Failure::Throttled(Some(Duration::ZERO))); 6];
    answers.push(Ok("page"));
    let got = call(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        scripted(&timeline, answers),
    );
    assert_eq!(got, Ok("page"));
    assert_eq!(sleeps(&timeline), [1, 2, 4, 8, 8]);
    assert_lively(&timeline);
}

#[test]
fn a_throttle_too_long_or_too_often_fails_the_run_and_keeps_the_cursor() {
    // Ten minutes are waited out, a second more is not.
    let timeline = Timeline::default();
    let ten_minutes = Err(Failure::Throttled(Some(Duration::from_secs(600))));
    let got = call(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        scripted(&timeline, vec![ten_minutes, Ok(7)]),
    );
    assert_eq!(got, Ok(7));
    assert_eq!(sleeps(&timeline), [60; 10]);

    let timeline = Timeline::default();
    let request = scripted(
        &timeline,
        vec![Err::<u8, _>(Failure::Throttled(Some(Duration::from_secs(
            601,
        ))))],
    );
    let error = call(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        request,
    )
    .unwrap_err();
    assert!(error.contains("601") && error.contains("cursor"), "{error}");
    assert!(sleeps(&timeline).is_empty());

    let timeline = Timeline::default();
    let request = scripted(&timeline, vec![Err::<u8, _>(Failure::Throttled(None)); 11]);
    let error = call(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        request,
    )
    .unwrap_err();
    assert!(error.contains("10 waits"), "{error}");
    assert_eq!(sleeps(&timeline), [10; 10]);
}

#[test]
fn a_fatal_failure_ends_at_once() {
    let timeline = Timeline::default();
    let request = scripted(
        &timeline,
        vec![Err::<u8, _>(Failure::Fatal(
            "GET /x: 401: refused".to_string(),
        ))],
    );
    let error = call(
        &mut out(&timeline, None),
        &mut Recorder(timeline.clone()),
        "GET /x",
        request,
    )
    .unwrap_err();
    assert_eq!(error, "GET /x: 401: refused");
    assert!(sleeps(&timeline).is_empty());
}

// --- A model of Jira ---

#[derive(Debug, Clone)]
struct Entry {
    id: u64,
    /// The time the index sorts and filters by.
    idx: i64,
    /// The time the database answers with.
    db: i64,
    version: u32,
    /// When the index catches up with an edit.
    heals_at: Option<i64>,
    comments: Vec<Comment>,
}

impl Entry {
    fn new(id: u64, at: i64) -> Entry {
        Entry {
            id,
            idx: at,
            db: at,
            version: 0,
            heals_at: None,
            comments: vec![],
        }
    }

    /// An edit at `now`: the index sees it at once, or after `lag`.
    fn edit(&mut self, now: i64, lag: Option<i64>) {
        let at = now - now.rem_euclid(1000);
        self.version += 1;
        self.db = at;
        match lag {
            Some(lag) => self.heals_at = Some(now + lag),
            None => {
                self.idx = at;
                self.heals_at = None;
            }
        }
    }
}

/// Which comments of an issue a search answer holds.
#[derive(Debug, Clone, Copy)]
enum Embedded {
    Oldest,
    Newest,
    /// The ones from this offset on.
    From(usize),
    /// The second, the fifth and so on.
    EveryThird,
}

type Hook = Box<dyn FnMut(&SearchCall, &mut Vec<Entry>, i64)>;
/// Changes an issue at the time given.
type CommentEdit = Box<dyn FnOnce(&mut Entry, i64)>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchCall {
    from: Option<i64>,
    until: i64,
    start_at: u32,
    max_results: u32,
    total: u32,
}

/// Jira's search over an index that may lag its database, with offset paging and a page cap.
struct Model {
    entries: Vec<Entry>,
    now: i64,
    /// How far the clock moves at each request.
    step: Box<dyn FnMut() -> i64>,
    cap: u32,
    /// The most issues a search answer holds before it is too large: a search for more fails as
    /// `Fewer`.
    fits: usize,
    /// How many comments a search answer embeds of an issue, at most.
    embed: usize,
    /// Which ones.
    embedded: Embedded,
    comment_page: usize,
    /// Whether a comment request gets the first page whatever its `startAt`.
    ignores_start_at: bool,
    /// The offset from which a comment page is empty, though the count says more.
    empty_from: Option<usize>,
    timeline: Timeline,
    searches: Vec<SearchCall>,
    comment_calls: Vec<(u64, u32)>,
    /// Each comment request first applies the next of these to its issue.
    comment_edits: VecDeque<CommentEdit>,
    /// The issue whose last comment request found another count of comments than the one before.
    recounted: Option<u64>,
    /// Counts the comment pagings that started again from offset 0 after such a request.
    comment_restarts: Rc<Cell<usize>>,
    /// Issues whose comment requests find them gone.
    gone: Vec<u64>,
    /// Runs before a search selects its issues.
    before: Option<Hook>,
    /// Runs after a search selected its issues and before it reads them from the database.
    during: Option<Hook>,
    failures: VecDeque<Failure>,
    requests: usize,
    /// The `until` of the last run.
    until: i64,
    version: String,
    /// Changes every issue the model answers with.
    dress: Option<fn(&mut Issue)>,
    /// Counts the searches of windows wider than a second.
    wide: Rc<Cell<usize>>,
    /// The issues whose JSON the plugin cannot read.
    unreadable: BTreeSet<u64>,
}

impl Model {
    fn new(entries: Vec<Entry>) -> Model {
        Model {
            entries,
            now: U,
            step: Box::new(|| 0),
            cap: 1000,
            fits: usize::MAX,
            embed: 1000,
            embedded: Embedded::Oldest,
            comment_page: 1000,
            ignores_start_at: false,
            empty_from: None,
            timeline: Timeline::default(),
            searches: vec![],
            comment_calls: vec![],
            comment_edits: VecDeque::new(),
            recounted: None,
            comment_restarts: Rc::default(),
            gone: vec![],
            before: None,
            during: None,
            failures: VecDeque::new(),
            requests: 0,
            until: 0,
            version: "10.3.26".to_string(),
            dress: None,
            wide: Rc::default(),
            unreadable: BTreeSet::new(),
        }
    }

    fn of(spec: &[(u64, i64)]) -> Model {
        Model::new(spec.iter().map(|(id, at)| Entry::new(*id, *at)).collect())
    }

    fn tick(&mut self, what: &str) -> Result<(), Failure> {
        self.requests += 1;
        if self.requests > 10_000 {
            return Err(Failure::Fatal("the run does not end".to_string()));
        }
        self.timeline
            .borrow_mut()
            .push(Event::Request(what.to_string()));
        self.now += (self.step)();
        for entry in &mut self.entries {
            if entry.heals_at.is_some_and(|at| at <= self.now) {
                entry.idx = entry.db;
                entry.heals_at = None;
            }
        }
        match self.failures.pop_front() {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }

    fn record_world(&self) {
        let world = self
            .entries
            .iter()
            .filter(|e| !self.unreadable.contains(&e.id))
            .map(|e| (e.id, e.idx, e.heals_at.is_none()))
            .collect();
        self.timeline.borrow_mut().push(Event::World(world));
    }

    fn issue(&self, entry: &Entry) -> Issue {
        let mut issue = issue(entry.id, entry.db);
        issue.summary = format!("v{}", entry.version);
        let (before, step) = match self.embedded {
            Embedded::Oldest => (0, 1),
            Embedded::Newest => (entry.comments.len().saturating_sub(self.embed), 1),
            Embedded::From(offset) => (offset, 1),
            Embedded::EveryThird => (1, 3),
        };
        issue.comments = Comments {
            total: entry.comments.len() as u32,
            list: entry
                .comments
                .iter()
                .skip(before)
                .step_by(step)
                .take(self.embed)
                .cloned()
                .collect(),
        };
        if let Some(dress) = self.dress {
            dress(&mut issue);
        }
        issue
    }
}

impl Source for Model {
    fn server_info(&mut self) -> Result<ServerInfo, Failure> {
        self.tick("serverInfo")?;
        self.until = self.now - self.now.rem_euclid(1000);
        self.record_world();
        Ok(ServerInfo {
            version: self.version.clone(),
            deployment: "Server".to_string(),
            until: Ms(self.until),
        })
    }

    fn search(&mut self, query: &Query) -> Result<Page, Failure> {
        self.tick("search")?;
        if query.from.is_some_and(|from| query.until.0 - from.0 > 1000)
            && query.until.0 < self.until
        {
            self.wide.set(self.wide.get() + 1);
        }
        let mut call = SearchCall {
            from: query.from.map(|from| from.0),
            until: query.until.0,
            start_at: query.start_at,
            max_results: query.max_results,
            total: 0,
        };
        if let Some(mut hook) = self.before.take() {
            hook(&call, &mut self.entries, self.now);
            self.before = Some(hook);
        }
        let mut hits: Vec<(i64, u64, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| call.from.is_none_or(|from| e.idx >= from) && e.idx < call.until)
            .map(|(at, e)| (e.idx, e.id, at))
            .collect();
        hits.sort();
        call.total = hits.len() as u32;
        let take = query.max_results.min(self.cap) as usize;
        let chosen: Vec<usize> = hits
            .iter()
            .skip(query.start_at as usize)
            .take(take)
            .map(|(_, _, at)| *at)
            .collect();
        if chosen.len() > self.fits {
            self.searches.push(call);
            return Err(Failure::Fewer(
                "GET /rest/api/2/search: the answer is larger than 128 MiB".to_string(),
            ));
        }
        if let Some(mut hook) = self.during.take() {
            hook(&call, &mut self.entries, self.now);
            self.during = Some(hook);
        }
        let (unreadable, readable): (Vec<&Entry>, Vec<&Entry>) = chosen
            .iter()
            .map(|at| &self.entries[*at])
            .partition(|entry| self.unreadable.contains(&entry.id));
        let page = Page {
            total: call.total,
            issues: readable.iter().map(|entry| self.issue(entry)).collect(),
            left_out: unreadable
                .iter()
                .map(|entry| format!("issue DEMO-{} cannot be read", entry.id))
                .collect(),
        };
        self.searches.push(call);
        self.record_world();
        Ok(page)
    }

    fn comments(&mut self, issue: IssueId, start_at: u32) -> Result<Option<CommentPage>, Failure> {
        self.tick("comments")?;
        self.comment_calls.push((issue.0, start_at));
        if self.recounted.take() == Some(issue.0) && start_at == 0 {
            self.comment_restarts.set(self.comment_restarts.get() + 1);
        }
        if self.gone.contains(&issue.0) {
            return Ok(None);
        }
        let entry = self.entries.iter_mut().find(|e| e.id == issue.0).unwrap();
        if let Some(edit) = self.comment_edits.pop_front() {
            let count = entry.comments.len();
            edit(entry, self.now);
            if entry.comments.len() != count {
                self.recounted = Some(issue.0);
            }
        }
        let page = CommentPage {
            total: entry.comments.len() as u32,
            comments: entry
                .comments
                .iter()
                .skip(match self.ignores_start_at {
                    true => 0,
                    false => start_at as usize,
                })
                .take(match self.empty_from {
                    Some(from) if start_at as usize >= from => 0,
                    _ => self.comment_page,
                })
                .cloned()
                .collect(),
        };
        self.record_world();
        Ok(Some(page))
    }
}

/// What the host keeps: the items up to the last cursor of a run that failed, all of a run that
/// ended, and the cursor.
#[derive(Default)]
struct Host {
    /// Skips the checks of each cursor line, for worlds whose index lags more than the
    /// configuration says.
    lenient: bool,
    cursor: Option<Value>,
    cursors: Vec<i64>,
    /// Item id to the container name it was last written with.
    items: BTreeMap<String, String>,
}

struct Fetched {
    lines: Vec<Value>,
    result: Result<(), String>,
}

impl Fetched {
    fn ids(&self) -> Vec<String> {
        self.lines
            .iter()
            .filter(|line| line["type"] == "item")
            .map(|line| line["id"].as_str().unwrap().to_string())
            .collect()
    }

    fn cursors(&self) -> Vec<i64> {
        self.lines
            .iter()
            .filter(|line| line["type"] == "cursor")
            .map(|line| line["value"]["since"].as_i64().unwrap())
            .collect()
    }

    fn logs(&self) -> Vec<String> {
        self.lines
            .iter()
            .filter(|line| line["type"] == "log")
            .map(|line| line["msg"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Host {
    fn fetch(&mut self, model: &mut Model, config: &Config, die_at: Option<usize>) -> Fetched {
        let timeline = model.timeline.clone();
        let start = timeline.borrow().len();
        let incoming = self.cursor.as_ref().and_then(|c| c["since"].as_i64());
        let mut out = out(&timeline, die_at);
        let result = resume(self.cursor.clone(), &config.scope()).and_then(|resume| {
            run(
                model,
                &mut Recorder(timeline.clone()),
                config,
                resume,
                &mut out,
            )
        });
        let result = result.and_then(|()| out.record(&Record::<Value>::Done));
        if !self.lenient {
            let horizon = Horizon {
                until: Ms(model.until),
                lag: config.index_lag,
            };
            check_cursor_lines(&timeline.borrow()[start..], incoming, horizon);
        }
        let lines: Vec<Value> = timeline.borrow()[start..]
            .iter()
            .filter_map(|event| match event {
                Event::Line(value) => Some(value.clone()),
                _ => None,
            })
            .collect();
        let kept = if result.is_ok() {
            lines.len()
        } else {
            lines
                .iter()
                .rposition(|line| line["type"] == "cursor")
                .map_or(0, |at| at + 1)
        };
        for line in &lines[..kept] {
            match line["type"].as_str().unwrap() {
                "item" => {
                    let name = line["container"]["name"].as_str().unwrap().to_string();
                    self.items
                        .insert(line["id"].as_str().unwrap().to_string(), name);
                }
                "cursor" => {
                    self.cursors.push(line["value"]["since"].as_i64().unwrap());
                    self.cursor = Some(line["value"].clone());
                }
                _ => {}
            }
        }
        Fetched { lines, result }
    }

    /// The issues of `model` that the host does not hold in their last version with their
    /// comments, and the unreadable ones it does hold.
    fn missing(&self, model: &Model) -> Vec<String> {
        model
            .entries
            .iter()
            .filter(|entry| {
                let held = self.items.get(&format!("i:{}", entry.id));
                if model.unreadable.contains(&entry.id) {
                    return held.is_some();
                }
                held != Some(&format!("DEMO-{} v{}", entry.id, entry.version))
                    || entry
                        .comments
                        .iter()
                        .any(|c| !self.items.contains_key(&format!("c:{}", c.id)))
            })
            .map(|entry| format!("{entry:?}"))
            .collect()
    }
}

/// Each cursor line of one run claims only what was written: every issue that the index holds
/// caught up, more than the index lag before `until`, with a time below the cursor was written in
/// this run before that line or lies below the cursor the run started from. And every item of a
/// page comes before the cursor that follows the page.
fn check_cursor_lines(events: &[Event], incoming: Option<i64>, horizon: Horizon) {
    let until = horizon.until.0;
    let settled_before = until - horizon.lag.as_millis() as i64;
    let mut written = BTreeSet::new();
    let mut world: &[(u64, i64, bool)] = &[];
    let mut closed = false;
    for event in events {
        match event {
            Event::World(now) => world = now,
            Event::Request(what) if what == "search" => closed = false,
            Event::Line(line) if line["type"] == "item" => {
                assert!(!closed, "an item after its page's cursor: {line}");
                let id = line["id"].as_str().unwrap();
                if let Some(issue) = id.strip_prefix("i:") {
                    written.insert(issue.parse::<u64>().unwrap());
                }
            }
            Event::Line(line) if line["type"] == "cursor" => {
                closed = true;
                let since = line["value"]["since"].as_i64().unwrap();
                for (id, idx, caught_up) in world {
                    let claimed = *caught_up && *idx < since && *idx < settled_before;
                    assert!(
                        !claimed || written.contains(id) || incoming.is_some_and(|c| *idx < c),
                        "the cursor {since} claims issue {id} at {idx}, not written; started from {incoming:?}, until {until}"
                    );
                }
            }
            _ => {}
        }
    }
}

fn spread(n: u64) -> Vec<(u64, i64)> {
    (1..=n).map(|id| (id, T + id as i64 * 1000)).collect()
}

// --- Runs against the model ---

#[test]
fn every_issue_is_written_with_a_cursor_after_every_page() {
    let mut model = Model::of(&spread(12));
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(5), None);
    assert_eq!(run.result, Ok(()));
    // The last issue of a page starts the next page, so it comes twice.
    let ids: Vec<String> = [1, 2, 3, 4, 5, 5, 6, 7, 8, 9, 9, 10, 11, 12]
        .map(|id| format!("i:{id}"))
        .to_vec();
    assert_eq!(run.ids(), ids);
    assert_eq!(run.cursors(), [T + 5000, T + 9000, U]);
    assert_eq!(run.logs(), ["Jira 10.3.26 (Server)"]);
    assert_eq!(run.lines.last().unwrap(), &json!({"type": "done"}));
    let starts: Vec<(Option<i64>, u32)> = model
        .searches
        .iter()
        .map(|s| (s.from, s.start_at))
        .collect();
    assert_eq!(
        starts,
        [(None, 0), (Some(T + 5000), 0), (Some(T + 9000), 0)]
    );
    assert!(
        model
            .searches
            .iter()
            .all(|s| s.until == U && s.max_results == 5)
    );
    let cursor = host.cursor.unwrap();
    assert_eq!(cursor["v"], 1);
    assert_eq!(cursor["scope"], config(5).scope());
}

#[test]
fn a_search_whose_answer_is_too_large_is_asked_for_half_as_many_issues_down_to_one() {
    let mut model = Model::of(&spread(12));
    model.fits = 3;
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    let asked: Vec<u32> = model.searches.iter().map(|s| s.max_results).collect();
    assert_eq!(asked[..2], [10, 5]);
    assert!(asked[2..].iter().all(|asked| *asked == 2), "{asked:?}");
    assert_eq!(
        warnings(&run),
        [
            "GET /rest/api/2/search: the answer is larger than 128 MiB; asking for 5 issues a page for the rest of the run",
            "GET /rest/api/2/search: the answer is larger than 128 MiB; asking for 2 issues a page for the rest of the run",
        ]
    );

    // A search of one issue that is still too large fails the run.
    let mut model = Model::of(&spread(12));
    model.fits = 0;
    let run = Host::default().fetch(&mut model, &config(4), None);
    assert_eq!(
        run.result,
        Err("GET /rest/api/2/search: the answer is larger than 128 MiB".to_string())
    );
    let asked: Vec<u32> = model.searches.iter().map(|s| s.max_results).collect();
    assert_eq!(asked, [4, 2, 1]);
}

#[test]
fn the_next_run_reads_again_five_minutes_and_never_moves_the_cursor_back() {
    let mut model = Model::of(&spread(3));
    let mut host = Host::default();
    host.fetch(&mut model, &config(10), None);
    for later in 1..=5 {
        model.now = U + later * 1000;
        let run = host.fetch(&mut model, &config(10), None);
        assert_eq!(run.result, Ok(()));
        assert!(run.ids().is_empty());
        assert_eq!(
            model.searches.last().unwrap().from,
            Some(U + (later - 1) * 1000 - 300_000)
        );
        assert_eq!(run.cursors(), [U + later * 1000]);
    }
    let mut model = Model::of(&[]);
    model.now = T;
    let run = host.fetch(&mut model, &config(10), None);
    assert_eq!(
        run.cursors(),
        [U + 5000],
        "a server clock behind the cursor"
    );
}

#[test]
fn a_long_version_is_cut_in_the_log() {
    let mut model = Model::of(&[]);
    model.version = "9".repeat(5_000);
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.logs()[0], format!("Jira {} (Server)", "9".repeat(300)));
}

#[test]
fn a_cut_text_and_a_short_changelog_are_logged_without_their_content() {
    let mut model = Model::of(&[(1, T)]);
    model.dress = Some(|issue| {
        issue.description = Some("x".repeat(item::MAX_TEXT_CHARS + 1));
        issue.history_missing = 2;
    });
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    let logs = run.logs();
    assert!(
        logs.contains(&"the text of i:1 was cut at 1000000 characters".to_string()),
        "{logs:?}"
    );
    assert!(
        logs.contains(&"the changelog of issue 1 lacks 2 entries".to_string()),
        "{logs:?}"
    );
}

#[test]
fn a_cursor_of_another_jql_reads_from_the_start() {
    let mut model = Model::of(&spread(2));
    let mut host = Host {
        cursor: Some(json!({"v": 1, "scope": "0123456789abcdef", "since": U})),
        ..Host::default()
    };
    let run = host.fetch(&mut model, &config(10), None);
    assert_eq!(run.ids(), ["i:1", "i:2"]);
    assert_eq!(model.searches[0].from, None);
    assert!(
        run.logs()
            .iter()
            .any(|log| log.contains("another base_url or jql"))
    );
}

#[test]
fn more_issues_in_one_second_than_a_page_are_read_by_offset() {
    let mut model = Model::of(&(1..=5).map(|id| (id, T)).collect::<Vec<_>>());
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(2), None);
    assert_eq!(run.result, Ok(()));
    let starts: Vec<(Option<i64>, i64, u32)> = model
        .searches
        .iter()
        .map(|s| (s.from, s.until, s.start_at))
        .collect();
    assert_eq!(
        starts,
        [
            (None, U, 0),
            (Some(T), T + 1000, 0),
            (Some(T), T + 1000, 2),
            (Some(T), T + 1000, 4),
            (Some(T + 1000), U, 0),
        ]
    );
    assert_eq!(run.ids(), ["i:1", "i:2", "i:3", "i:4", "i:5"]);
    assert_eq!(run.cursors(), [T, T, T, T + 1000, U]);
}

#[test]
fn a_second_whose_last_page_ends_at_its_count_climbs_on() {
    let mut spec: Vec<(u64, i64)> = (1..=6).map(|id| (id, T)).collect();
    spec.push((7, T + 4000));
    let mut model = Model::of(&spec);
    let run = Host::default().fetch(&mut model, &config(3), None);
    assert_eq!(run.ids().len(), 7);
    let starts: Vec<u32> = model.searches.iter().map(|s| s.start_at).collect();
    assert_eq!(starts, [0, 0, 3, 0]);
}

#[test]
fn an_issue_leaving_its_second_while_it_is_read_restarts_that_second() {
    let mut model = Model::of(&(1..=5).map(|id| (id, T)).collect::<Vec<_>>());
    model.before = Some(Box::new(|call, entries, now| {
        if call.until == T + 1000 && call.start_at == 2 && entries[0].version == 0 {
            entries[0].edit(now, None);
        }
    }));
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(2), None);
    assert_eq!(run.result, Ok(()));
    let window: Vec<u32> = model
        .searches
        .iter()
        .filter(|s| s.until == T + 1000)
        .map(|s| s.start_at)
        .collect();
    assert_eq!(window, [0, 2, 0, 2]);
    assert_eq!(sleeps(&model.timeline), [1]);
    for id in 2..=5 {
        assert!(run.ids().contains(&format!("i:{id}")), "{id}");
    }
    model.now = U + 60_000;
    host.fetch(&mut model, &config(2), None);
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
}

#[test]
fn a_second_whose_count_keeps_changing_fails_the_run() {
    let mut model = Model::of(&(1..=6).map(|id| (id, T)).collect::<Vec<_>>());
    model.before = Some(Box::new(|call, entries, now| {
        if call.until == T + 1000
            && call.start_at > 0
            && let Some(entry) = entries.iter_mut().find(|e| e.idx == T)
        {
            entry.edit(now, None);
        }
    }));
    let run = Host::default().fetch(&mut model, &config(2), None);
    let error = run.result.unwrap_err();
    assert!(error.contains("4 times"), "{error}");
    assert_eq!(sleeps(&model.timeline), [1, 2, 4]);
    assert_lively(&model.timeline);
}

#[test]
fn an_issue_edited_while_its_page_is_read_moves_no_cursor_past_others() {
    // Issue 5 sorts by its old index time but comes back with its new database time.
    let mut model = Model::of(&spread(9));
    model.during = Some(Box::new(|call, entries, now| {
        if call.from.is_none() {
            entries[4].edit(now + 30_000, None);
        }
    }));
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(5), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.cursors()[0], T + 4000);
    let ids: Vec<String> = (1..=9).map(|id| format!("i:{id}")).collect();
    for id in &ids {
        assert!(run.ids().contains(id), "{id}");
    }
}

#[test]
fn an_issue_whose_index_lags_its_edit_moves_no_cursor_past_others() {
    // Issue 5 was edited 2 s before the run; the index still sorts it at its old time.
    let mut model = Model::of(&spread(9));
    model.entries[4].db = U - 2000;
    model.entries[4].version = 1;
    model.entries[4].heals_at = Some(U + 30_000);
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(5), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.cursors(), [T + 4000, T + 8000, U]);
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
}

#[test]
fn an_issue_whose_database_time_is_before_its_index_time_ends_the_run_and_is_written() {
    // Issue 3 sorts at T + 5 s by its index and answers with T + 1 s from its database.
    let mut model = Model::of(&[
        (1, T),
        (2, T + 3000),
        (3, T + 5000),
        (4, T + 6000),
        (5, T + 7000),
    ]);
    model.entries[2].db = T + 1000;
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(2), None);
    assert_eq!(run.result, Ok(()));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    assert!(model.searches.len() < 20, "{:?}", model.searches);
}

#[test]
fn a_gap_after_pages_of_strays_costs_searches_of_its_logarithm() {
    // Issues 3 to 5 sort a day after the others by their index and answer with T from their
    // database: each full page from issue 2 on holds no time that may move the search.
    const DAY: i64 = 86_400_000;
    let mut model = Model::of(&[
        (1, T),
        (2, T + 1000),
        (3, T + DAY),
        (4, T + DAY),
        (5, T + DAY),
        (6, T + DAY + 5000),
        (7, T + DAY + 9000),
    ]);
    for entry in &mut model.entries[2..5] {
        entry.db = T;
    }
    model.now = T + 2 * DAY;
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(2), None);
    assert!(
        model.searches.len() < 50,
        "{} searches",
        model.searches.len()
    );
    assert_eq!(run.result, Ok(()));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    assert_eq!(host.cursors.last(), Some(&model.until));
}

#[test]
fn strays_within_the_index_lag_cost_searches_by_their_pages_not_by_the_seconds_of_the_lag() {
    for lag in [3_600, 86_400] {
        // 12 issues sort inside the last `lag` seconds by their index and answer with a time two
        // days before. The run resumes at `until`, so its first search starts `lag` before it.
        let zone = lag as i64 * 1000;
        let entries = (1..=12)
            .map(|id| Entry {
                db: U - 2 * 86_400_000,
                ..Entry::new(id, U - zone + id as i64 * zone / 13)
            })
            .collect();
        let mut model = Model::new(entries);
        let config = config_with_lag(2, Some(lag));
        let mut host = Host {
            cursor: Some(json!({"v": 1, "scope": config.scope(), "since": U})),
            ..Host::default()
        };
        let run = host.fetch(&mut model, &config, None);
        assert_eq!(run.result, Ok(()), "lag {lag}");
        let windows: Vec<(Option<i64>, i64, u32)> = model
            .searches
            .iter()
            .map(|s| (s.from, s.until, s.start_at))
            .collect();
        // The search that finds the strays, the 6 pages of one window up to `until`, and the
        // search that finds no more.
        let mut expected = vec![(Some(U - zone), U, 0)];
        expected.extend((0..6).map(|page| (Some(U - zone), U, page * 2)));
        expected.push((Some(U), U, 0));
        assert_eq!(windows, expected, "lag {lag}");
        assert!(
            host.missing(&model).is_empty(),
            "lag {lag}: {:?}",
            host.missing(&model)
        );
        assert_eq!(host.cursors.last(), Some(&U), "lag {lag}");
    }
}

#[test]
fn a_wide_window_of_more_than_ten_thousand_strays_is_narrowed_instead_of_paged_past_the_limit() {
    // 10,500 issues sort over less than 3 hours by their index and answer with a time an hour
    // before the run's cursor: the windows widen until one holds them all.
    let entries = (1..=10_500)
        .map(|id| Entry {
            db: T - 3_600_000,
            ..Entry::new(id, T + 20_000_000 + id as i64 * 900)
        })
        .collect();
    let mut model = Model::new(entries);
    model.now = T + 86_400_000;
    let config = config(100);
    let mut host = Host {
        cursor: Some(json!({"v": 1, "scope": config.scope(), "since": T + 300_000})),
        ..Host::default()
    };
    let run = host.fetch(&mut model, &config, None);
    assert_eq!(run.result, Ok(()));
    let reach = model.searches.iter().map(|s| s.start_at + s.max_results);
    assert!(reach.max() <= Some(10_000));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    assert!(model.searches.len() < 400, "{}", model.searches.len());
}

#[test]
fn a_window_halved_four_times_is_read_without_a_restart() {
    // 10,050 strays sort within 4 seconds, 64 s after the start of the search: the window that
    // first holds them is 64 s wide and is halved 4 times, to 4 s. A halving is no change of
    // the window, which the run would wait for and bear only 3 times.
    let entries = (1..=10_050)
        .map(|id| Entry {
            db: T - 3_600_000,
            ..Entry::new(id, T + 64_000 + (id as i64 * 4_000) / 10_051)
        })
        .collect();
    let mut model = Model::new(entries);
    model.now = T + 86_400_000;
    let config = config(100);
    let mut host = Host {
        cursor: Some(json!({"v": 1, "scope": config.scope(), "since": T + 300_000})),
        ..Host::default()
    };
    let run = host.fetch(&mut model, &config, None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(sleeps(&model.timeline), [0; 0]);
    let widths: BTreeSet<i64> = model
        .searches
        .iter()
        .filter(|s| s.until < model.until && s.total > 9_900)
        .map(|s| s.until - s.from.unwrap())
        .collect();
    assert_eq!(widths, BTreeSet::from([64_000, 32_000, 16_000, 8_000]));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    assert!(model.searches.len() < 200, "{}", model.searches.len());
}

#[test]
fn one_second_of_ten_thousand_issues_is_read_and_one_of_more_fails_the_run() {
    // The last page of 10,000 issues starts at 9,900 and ends at the limit, which Jira answers.
    // One issue more and the paging would pass it: the run fails instead of searching on. A
    // run that does not end is stopped by the model, at 10,000 requests.
    for (count, ends) in [(10_000, true), (10_001, false)] {
        let mut model = Model::new((1..=count).map(|id| Entry::new(id, T)).collect());
        let run = Host::default().fetch(&mut model, &config(100), None);
        match ends {
            true => {
                assert_eq!(run.result, Ok(()), "{count}");
                assert_eq!(run.ids().len() as u64, count);
            }
            false => {
                let error = run.result.clone().unwrap_err();
                assert!(
                    error.starts_with("more than 10,000 issues lie in one window of 1 s"),
                    "{count}: {error}"
                );
                assert_eq!(run.cursors().last(), Some(&T), "{count}");
            }
        }
        let reach = model.searches.iter().map(|s| s.start_at + s.max_results);
        assert_eq!(reach.max(), Some(10_000), "{count}");
        assert!(
            model.searches.len() <= 102,
            "{count}: {}",
            model.searches.len()
        );
    }
}

#[test]
fn an_issue_whose_index_catches_up_while_a_wide_window_is_read_shifts_no_other_out() {
    // From 1,000 s before `until`, pages of two strays at 0, 1, 3, ..., 255 s widen the windows
    // to 512 s from 511 s. Issue 20 sorts at 511 s by an index that lags its edit 60 s before
    // `until`, and catches up after the first page of that window: issue 21 then moves onto
    // the page already read.
    let from = U - 1_000_000;
    let mut entries: Vec<Entry> = (0..9)
        .flat_map(|k| [2 * k + 1, 2 * k + 2].map(|id| (id, from + ((1 << k) - 1) * 1000)))
        .chain([(19, from + 511_000), (20, from + 511_000)])
        .map(|(id, at)| Entry {
            db: from - 3_600_000,
            ..Entry::new(id, at)
        })
        .collect();
    entries[19].db = U - 60_000;
    entries[19].version = 1;
    entries[19].heals_at = Some(U + 600_000);
    entries.extend([
        Entry::new(21, from + 600_000),
        Entry::new(22, from + 650_000),
        Entry::new(23, from + 680_000),
    ]);
    let mut model = Model::new(entries);
    model.before = Some(Box::new(move |call, entries, _| {
        let lagging = &mut entries[19];
        if call.from == Some(from + 511_000) && call.start_at == 2 && lagging.heals_at.is_some() {
            lagging.idx = lagging.db;
            lagging.heals_at = None;
        }
    }));
    let config = config(2);
    let mut host = Host {
        cursor: Some(json!({"v": 1, "scope": config.scope(), "since": from + 300_000})),
        ..Host::default()
    };
    let run = host.fetch(&mut model, &config, None);
    assert_eq!(run.result, Ok(()));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
}

#[test]
fn a_page_of_issues_all_edited_during_the_run_ends_the_run_where_it_was() {
    let mut model = Model::of(&spread(4));
    model.during = Some(Box::new(|call, entries, now| {
        if call.from == Some(T + 2000) {
            for entry in entries.iter_mut().skip(1).take(2) {
                entry.edit(now + 10_000, None);
            }
        }
    }));
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(2), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.cursors(), [T + 2000, T + 2000]);
    assert!(run.logs().iter().any(|log| log.contains("index")));
    model.now = U + 60_000;
    host.fetch(&mut model, &config(2), None);
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
}

#[test]
fn an_unreadable_issue_is_left_out_with_a_warning_and_the_run_goes_on() {
    for page_size in [1, 2, 3, 100] {
        for unreadable in [1, 4, 7] {
            let mut model = Model::of(&spread(7));
            model.unreadable = BTreeSet::from([unreadable]);
            let mut host = Host::default();
            let run = host.fetch(&mut model, &config(page_size), None);
            let label = format!("page {page_size}, issue {unreadable}");
            assert_eq!(run.result, Ok(()), "{label}");
            assert!(
                host.missing(&model).is_empty(),
                "{label}: {:?}",
                host.missing(&model)
            );
            assert_eq!(host.items.len(), 6, "{label}");
            assert_eq!(host.cursors.last(), Some(&U), "{label}");
            let warning = json!({
                "type": "log", "level": "warn",
                "msg": format!("issue DEMO-{unreadable} cannot be read"),
            });
            assert!(run.lines.contains(&warning), "{label}: {:?}", run.logs());
            // A page of one issue costs two searches for each issue as it is.
            assert!(model.searches.len() <= 18, "{label}: {:?}", model.searches);
        }
    }
}

#[test]
fn a_run_without_a_position_leaves_a_cursor_when_its_first_page_moves_nothing() {
    // Five issues edited about a minute before the run: none is older than the index lag.
    let recent: Vec<(u64, i64)> = (1..=5)
        .map(|id| (id, U - 70_000 + id as i64 * 1000))
        .collect();
    let config = config(2);
    let mut model = Model::of(&recent);
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config, None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.ids(), ["i:1", "i:2"]);
    assert_eq!(run.cursors(), [0], "a cursor that claims nothing");
    assert_eq!(run.lines.last().unwrap(), &json!({"type": "done"}));
    // The source lacks issues until a later run: a warning, not a note.
    assert_eq!(
        warnings(&run),
        [
            "a full page holds only issues edited within index_lag_seconds of the end of the run; a later run reads on once they are older"
        ]
    );
    host.fetch(&mut model, &config, None);
    assert_eq!(model.searches.last().unwrap().from, None);

    // The cursor of another scope does not outlive such a run.
    let mut host = Host {
        cursor: Some(json!({"v": 1, "scope": "0123456789abcdef", "since": U})),
        ..Host::default()
    };
    let run = host.fetch(&mut Model::of(&recent), &config, None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(
        host.cursor,
        Some(json!({"v": 1, "scope": config.scope(), "since": 0}))
    );
}

fn comment(id: u64, at: i64) -> Comment {
    Comment {
        id,
        author: None,
        body: format!("comment {id}"),
        created: stamp(at),
        visibility: None,
    }
}

#[test]
fn comments_beyond_the_search_answer_are_paged() {
    let mut model = Model::of(&[(1, T)]);
    model.entries[0].comments = (1..=5)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 2;
    model.comment_page = 2;
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls, [(1, 0), (1, 2), (1, 4)]);
    assert_eq!(run.ids(), ["i:1", "c:1", "c:2", "c:3", "c:4", "c:5"]);
    assert_lively(&model.timeline);
}

/// The lines of a run that warn.
fn warnings(run: &Fetched) -> Vec<String> {
    run.lines
        .iter()
        .filter(|line| line["type"] == "log" && line["level"] == "warn")
        .map(|line| line["msg"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn every_comment_is_read_whichever_of_them_the_search_answer_holds() {
    // Which comments a search answer holds of an issue with more than it embeds was not
    // measured, and neither was their order.
    for (count, embed, embedded, page) in [
        (7, 2, Embedded::Newest, 5),
        (2_500, 500, Embedded::Newest, 1_000),
        (1_400, 500, Embedded::Newest, 1_000),
        (2_000, 1_000, Embedded::From(500), 1_000),
        (2_600, 1_000, Embedded::From(800), 1_000),
        (2_500, 1_000, Embedded::Newest, 1_000),
        (2_000, 1_000, Embedded::Newest, 1_000),
        (1_001, 1_000, Embedded::Newest, 1_000),
        (3_001, 1_000, Embedded::Newest, 1_000),
        (3_001, 1_000, Embedded::Oldest, 1_000),
        (3_001, 1_000, Embedded::EveryThird, 1_000),
        (30, 4, Embedded::EveryThird, 7),
        (5, 2, Embedded::Oldest, 1),
    ] {
        let mut model = Model::of(&[(1, T)]);
        model.entries[0].comments = (1..=count)
            .map(|id| comment(id, T - 10_000 + id as i64))
            .collect();
        model.embed = embed;
        model.embedded = embedded;
        model.comment_page = page;
        let run = Host::default().fetch(&mut model, &config(10), None);
        let shape = format!(
            "{count} comments, {embed} in the search answer ({embedded:?}), pages of {page}"
        );
        assert_eq!(run.result, Ok(()), "{shape}");
        let written: BTreeSet<String> = run.ids().into_iter().collect();
        let missing: Vec<u64> = (1..=count)
            .filter(|id| !written.contains(&format!("c:{id}")))
            .collect();
        assert!(missing.is_empty(), "{shape}: {missing:?} are missing");
        assert_eq!(written.len() as u64, 1 + count, "{shape}");
        let pages: Vec<(u64, u32)> = (0..count as u32).step_by(page).map(|at| (1, at)).collect();
        assert_eq!(model.comment_calls, pages, "{shape}");
        assert_eq!(warnings(&run), [""; 0], "{shape}");
    }
}

#[test]
fn a_search_answer_with_every_comment_asks_for_none() {
    let mut model = Model::of(&[(1, T)]);
    model.entries[0].comments = (1..=3)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls, []);
    assert_eq!(run.ids(), ["i:1", "c:1", "c:2", "c:3"]);
}

#[test]
fn the_comments_of_an_issue_that_comes_again_in_a_run_are_paged_once() {
    // Pages of 2 over four issues a second apart: the last issue of a page starts the next one,
    // so issues 2 and 3 come twice.
    let make = || {
        let mut model = Model::of(&spread(4));
        for entry in &mut model.entries[1..3] {
            let base = entry.id * 100;
            entry.comments = (base + 1..=base + 5)
                .map(|id| comment(id, T - 10_000 + id as i64))
                .collect();
        }
        model.embed = 1;
        model.comment_page = 2;
        model
    };
    let mut model = make();
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(2), None);
    assert_eq!(run.result, Ok(()));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    let starts = |id: u64| -> Vec<u32> {
        let calls = model.comment_calls.iter().filter(|(issue, _)| *issue == id);
        calls.map(|(_, start_at)| *start_at).collect()
    };
    assert_eq!((starts(2), starts(3)), (vec![0, 2, 4], vec![0, 2, 4]));
    let commented = |run: &Fetched, id: u64| {
        run.ids()
            .iter()
            .filter(|item| item.starts_with(&format!("c:{id}")))
            .count()
    };
    // The second time an issue comes, its items hold the comments of its search answer.
    assert_eq!((commented(&run, 2), commented(&run, 3)), (6, 6));

    // An issue that comes again with another count of comments is paged again.
    let mut model = make();
    model.before = Some(Box::new(|call, entries, _| {
        if call.from == Some(T + 2000) {
            entries[1].comments.push(comment(206, T - 9_000));
        }
    }));
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config(2), None);
    assert_eq!(run.result, Ok(()));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    assert_eq!(
        model
            .comment_calls
            .iter()
            .filter(|(id, _)| *id == 2)
            .count(),
        6
    );
}

#[test]
fn a_server_that_ignores_start_at_is_asked_a_bounded_number_of_times_and_warned_of() {
    // A proxy that caches the answer without its query does the same.
    let mut model = Model::of(&[(1, T), (2, T + 1000)]);
    model.entries[0].comments = (1..=5)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 2;
    model.comment_page = 2;
    model.ignores_start_at = true;
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls, [(1, 0), (1, 2), (1, 4)]);
    assert_eq!(run.ids(), ["i:1", "c:1", "c:2", "i:2"]);
    assert_eq!(
        warnings(&run),
        [
            "the comments of issue 1 may not all be read: the paging ended with 2 read and a count of 5; the ones read are kept"
        ]
    );
}

#[test]
fn an_empty_comment_page_before_the_count_ends_the_paging_with_a_warning() {
    // The count says three, and the page after the first holds none.
    let mut model = Model::of(&[(1, T)]);
    model.entries[0].comments = (1..=3)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 1;
    model.comment_page = 1;
    model.empty_from = Some(1);
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls, [(1, 0), (1, 1)]);
    assert_eq!(run.ids(), ["i:1", "c:1"]);
    assert_eq!(
        warnings(&run),
        [
            "the comments of issue 1 may not all be read: the paging ended with 1 read and a count of 3; the ones read are kept"
        ]
    );
}

#[test]
fn comments_whose_count_changes_while_paged_are_read_again_from_the_start() {
    // Before the first comment page, comment 1 is deleted and comments 6 and 7 are added: the
    // offsets shift by one and comment 3 would fall between two pages.
    let mut model = Model::of(&[(1, T)]);
    model.entries[0].comments = (1..=5)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 2;
    model.comment_page = 2;
    model.comment_edits.push_back(Box::new(|entry, _| {
        entry.comments.remove(0);
        entry
            .comments
            .extend([6, 7].map(|id| comment(id, T - 10_000 + id as i64)));
    }));
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls, [(1, 0), (1, 0), (1, 2), (1, 4)]);
    assert_eq!(
        run.ids(),
        ["i:1", "c:1", "c:2", "c:3", "c:4", "c:5", "c:6", "c:7"]
    );
}

#[test]
fn a_comment_deleted_between_two_later_pages_starts_the_paging_again_from_offset_0() {
    // The first comment page holds comments 1 and 2 of 5. Before the second page, comment 1 is
    // deleted: offset 2 now starts at comment 4, and comment 3 lies before it.
    let mut model = Model::of(&[(1, T)]);
    model.entries[0].comments = (1..=5)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 2;
    model.comment_page = 2;
    model.comment_edits.push_back(Box::new(|_, _| {}));
    model.comment_edits.push_back(Box::new(|entry, _| {
        entry.comments.remove(0);
    }));
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls, [(1, 0), (1, 2), (1, 0), (1, 2)]);
    assert_eq!(run.ids(), ["i:1", "c:1", "c:2", "c:3", "c:4", "c:5"]);
    assert_eq!(warnings(&run), [""; 0]);
    assert_eq!(model.comment_restarts.get(), 1);
}

#[test]
fn comments_whose_count_keeps_changing_are_kept_as_read() {
    let mut model = Model::of(&[(1, T)]);
    model.entries[0].comments = (1..=3)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 1;
    model.comment_page = 1;
    for id in 10..20 {
        model.comment_edits.push_back(Box::new(move |entry, _| {
            entry.comments.push(comment(id, T - 5_000 + id as i64));
        }));
    }
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls.len(), 4, "{:?}", model.comment_calls);
    assert_eq!(
        warnings(&run),
        [
            "the comments of issue 1 may not all be read: the paging ended with 1 read and a count of 7; the ones read are kept"
        ]
    );
    assert_eq!(run.ids(), ["i:1", "c:1"]);
}

#[test]
fn a_count_whose_4th_change_is_a_deletion_ends_the_paging_with_a_warning() {
    // Eight comments, 1 and 2 in the search answer, pages of two. The oldest comment is deleted
    // before each of the first four requests. The comments read, the deleted ones among them,
    // are then more than the last count, and comments 7 and 8 were never read.
    let mut model = Model::of(&[(1, T)]);
    model.entries[0].comments = (1..=8)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 2;
    model.comment_page = 2;
    for _ in 0..4 {
        model.comment_edits.push_back(Box::new(|entry, _| {
            entry.comments.remove(0);
        }));
    }
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(model.comment_calls, [(1, 0); 4]);
    assert_eq!(run.ids(), ["i:1", "c:1", "c:2", "c:3", "c:4", "c:5", "c:6"]);
    assert_eq!(
        warnings(&run),
        [
            "the comments of issue 1 may not all be read: the paging ended with 6 read and a count of 4; the ones read are kept"
        ]
    );
}

#[test]
fn comments_of_an_issue_gone_since_the_search_are_kept_as_read() {
    let mut model = Model::of(&[(1, T), (2, T + 1000)]);
    model.entries[0].comments = (1..=3)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 1;
    model.gone = vec![1];
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.ids(), ["i:1", "c:1", "i:2"]);
    assert!(
        run.logs()
            .iter()
            .any(|log| log.contains("issue 1") && log.contains("gone")),
        "{:?}",
        run.logs()
    );
}

#[test]
fn a_run_that_waits_keeps_a_line_between_blocking_operations() {
    let mut model = Model::of(&[(1, T), (2, T + 1000)]);
    model.entries[0].comments = (1..=6)
        .map(|id| comment(id, T - 10_000 + id as i64))
        .collect();
    model.embed = 1;
    model.comment_page = 1;
    model.failures = VecDeque::from([
        Failure::Throttled(Some(Duration::from_secs(200))),
        Failure::Transient("GET /x: the server answered 503".to_string()),
    ]);
    let run = Host::default().fetch(&mut model, &config(10), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(sleeps(&model.timeline), [60, 60, 60, 20, 1]);
    assert_lively(&model.timeline);
}

// --- Killed runs and edits during runs ---

/// Runs from an empty host, killed at each line of the first run, then resumed until a run ends.
/// With `exact`, the host ends with the last version of every issue. Returns the count of lines
/// a run was killed at, and the most requests one such world took until it was at rest.
fn killed_at_every_line(
    label: &str,
    make: &dyn Fn() -> Model,
    config: &Config,
    exact: bool,
) -> (usize, usize) {
    // An edit, or an index behind one, is settled when the index lag has passed.
    let apart = 120_000.max(config.index_lag.as_millis() as i64 - 180_000);
    let mut most_requests = 0;
    let mut whole = make();
    let lines = Host::default().fetch(&mut whole, config, None).lines.len();
    for die in 0..=lines {
        let mut model = make();
        let mut host = Host {
            lenient: !exact,
            ..Host::default()
        };
        host.fetch(&mut model, config, Some(die));
        // Runs follow until one reads up to its end with the world at rest: no edit during it,
        // none unseen by the index when it starts or ends. Runs after the first that ends start
        // two minutes apart, or 3 minutes less than an index lag of more than 5 minutes.
        let mut runs = 0;
        let mut gap = 1000;
        loop {
            let versions: Vec<u32> = model.entries.iter().map(|e| e.version).collect();
            let behind = |model: &Model| model.entries.iter().any(|e| e.heals_at.is_some());
            let lagged = behind(&model);
            model.now += gap;
            let run = host.fetch(&mut model, config, None);
            runs += 1;
            assert!(runs < 50, "{label}, die at {die}: the runs do not end");
            let edited = model.entries.iter().map(|e| e.version).ne(versions);
            let lagging = lagged || behind(&model);
            let caught_up = run.cursors().last() == Some(&model.until);
            if run.result.is_ok() && !edited && !lagging && caught_up {
                break;
            }
            if run.result.is_ok() {
                gap = apart;
            }
        }
        most_requests = most_requests.max(model.requests);
        assert!(
            !exact || host.missing(&model).is_empty(),
            "{label}, die at {die}: {:?}",
            host.missing(&model)
        );
        assert!(
            host.cursors.windows(2).all(|w| w[0] <= w[1]),
            "{label}, die at {die}: {:?}",
            host.cursors
        );
    }
    (lines + 1, most_requests)
}

#[test]
fn a_run_killed_at_any_line_loses_nothing() {
    let worlds: Vec<Vec<(u64, i64)>> = vec![
        spread(12),
        (1..=7).map(|id| (id, T)).collect(),
        vec![
            (1, T),
            (2, T + 2000),
            (3, T + 2000),
            (4, T + 2000),
            (5, T + 2000),
            (6, T + 2000),
            (7, T + 3000),
            (8, T + 3000),
            (9, T + 4000),
            (10, T + 4000),
            (11, T + 4000),
        ],
        (1..=9)
            .map(|id| (id, if id <= 5 { T } else { T + 1000 }))
            .collect(),
    ];
    let mut points = 0;
    for world in &worlds {
        for page_size in [1, 2, 3, 4, 100] {
            for cap in [1000, 2] {
                let make = || {
                    let mut model = Model::of(world);
                    model.cap = cap;
                    model
                };
                let label = format!("{world:?}, page {page_size}, cap {cap}");
                points += killed_at_every_line(&label, &make, &config(page_size), true).0;
            }
        }
    }
    assert!(points > 800, "{points}");
}

/// xorshift64: the same seed gives the same world on every machine.
fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// How far Jira departs from what the design takes for granted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Disorder {
    /// The database time is never before the index time, and the index catches up a second
    /// before the index lag has passed, or at once when there is no lag.
    None,
    /// Some issues answer with a database time up to 10 s before their index time.
    Restored,
    /// The index catches up with an edit within 3 times the index lag.
    SlowIndex,
    /// Most issues answer with a database time hours and the index lag before their index time,
    /// as after a restore without a reindex, so that windows widen up to the issues, 10 to 30
    /// minutes before the run. Some issues were edited in the minutes before the run, and the
    /// index catches up within its first minute.
    Strays,
    /// As `None`, and the plugin cannot read one issue in four.
    Unreadable,
    /// As `None`, with comments on every second issue, and a comment is added or deleted before
    /// some of the first comment requests. Each such change is an edit of its issue.
    Comments,
}

/// A world of clustered seconds where issues are edited between pages and while a page is read,
/// some edits seen late by the index, and a clock that moves with every request. `lag` is the
/// index lag of the configuration the world is read with.
fn world(seed: u64, disorder: Disorder, lag: Duration) -> (Model, u32) {
    let lag = lag.as_millis() as i64;
    let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    // Up to 6 crowded seconds within 4 hours, far apart beside the 5 minutes a run reads again.
    let clusters: Vec<i64> = (0..1 + next(&mut rng) % 6)
        .map(|_| match disorder {
            Disorder::Strays => (17_400 - next(&mut rng) % 1200) as i64 * 1000,
            _ => (next(&mut rng) % 14_400) as i64 * 1000,
        })
        .collect();
    let count = 3 + next(&mut rng) % 20;
    let spec: Vec<(u64, i64)> = (1..=count)
        .map(|id| {
            let cluster = clusters[(next(&mut rng) % clusters.len() as u64) as usize];
            (id, T + cluster)
        })
        .collect();
    let mut model = Model::of(&spec);
    // Comments beyond what the search answer and one comment page hold.
    model.embed = 2;
    model.comment_page = 2;
    let commented = if disorder == Disorder::Comments { 2 } else { 6 };
    for entry in &mut model.entries {
        if next(&mut rng).is_multiple_of(commented) {
            entry.comments = (1..=3 + next(&mut rng) % 3)
                .map(|k| comment(entry.id * 100 + k, T - 10_000 + k as i64))
                .collect();
        }
    }
    if disorder == Disorder::Restored {
        for entry in &mut model.entries {
            if next(&mut rng).is_multiple_of(3) {
                entry.db = entry.idx - (1 + next(&mut rng) % 10) as i64 * 1000;
            }
        }
    }
    if disorder == Disorder::Strays {
        for entry in &mut model.entries {
            if !next(&mut rng).is_multiple_of(4) {
                entry.db = entry.idx - (1 + next(&mut rng) % 5) as i64 * 3_600_000 - lag;
            }
        }
    }
    let max_lag = if disorder == Disorder::SlowIndex {
        3 * lag
    } else {
        (lag - 2000).max(0)
    } as u64;
    // The first run starts when every issue is settled: an hour after the last crowded second,
    // or 10 minutes more than the index lag. The strays lie 10 to 30 minutes before it instead.
    model.now = T + match disorder {
        Disorder::Strays => 18_000_000,
        _ => 14_400_000 + 3_600_000.max(lag + 600_000),
    };
    if disorder == Disorder::Strays {
        let second = model.now - model.now.rem_euclid(1000);
        for entry in &mut model.entries {
            if next(&mut rng).is_multiple_of(4) {
                entry.db = second - (1 + next(&mut rng) % 200) as i64 * 1000;
                entry.version += 1;
                entry.heals_at = Some(model.now + (next(&mut rng) % 60_000) as i64);
            }
        }
    }
    model.cap = [1000, 1, 2, 3][(next(&mut rng) % 4) as usize];
    let page_size = 1 + (next(&mut rng) % 5) as u32;
    if disorder == Disorder::Unreadable {
        model.unreadable = (1..=count)
            .filter(|_| next(&mut rng).is_multiple_of(4))
            .collect();
    }
    if disorder == Disorder::Comments {
        for change in 0..next(&mut rng) % 16 {
            let (kind, pick) = (next(&mut rng) % 3, next(&mut rng) as usize);
            let lag = (next(&mut rng).is_multiple_of(2) && max_lag > 0)
                .then(|| 1000 + (next(&mut rng) % max_lag) as i64);
            model.comment_edits.push_back(Box::new(move |entry, now| {
                match kind {
                    0 => entry.comments.push(comment(1_000_000 + change, now)),
                    1 if !entry.comments.is_empty() => {
                        entry.comments.remove(pick % entry.comments.len());
                    }
                    _ => return,
                }
                entry.edit(now, lag);
            }));
        }
    }
    let edits = Rc::new(RefCell::new(next(&mut rng) % 6));
    let state = Rc::new(RefCell::new(rng));
    let roll = {
        let state = state.clone();
        move |n: u64| next(&mut state.borrow_mut()) % n
    };
    let clock = roll.clone();
    model.step = Box::new(move || (clock(3) * 1000 + clock(1000)) as i64);
    let edit = move |entries: &mut Vec<Entry>, now: i64| {
        if *edits.borrow() == 0 || roll(3) != 0 {
            return;
        }
        *edits.borrow_mut() -= 1;
        let at = roll(entries.len() as u64) as usize;
        let lag = (roll(2) == 0 && max_lag > 0).then(|| 1000 + roll(max_lag) as i64);
        entries[at].edit(now, lag);
    };
    let during = edit.clone();
    model.before = Some(Box::new(move |_, entries, now| edit(entries, now)));
    model.during = Some(Box::new(move |_, entries, now| during(entries, now)));
    (model, page_size)
}

#[test]
fn seeded_runs_with_edits_and_kills_write_every_issue_in_its_last_state() {
    let mut points = 0;
    for seed in 1..=300 {
        let (_, page_size) = world(seed, Disorder::None, LAG);
        let make = || world(seed, Disorder::None, LAG).0;
        let label = format!("seed {seed}");
        points += killed_at_every_line(&label, &make, &config(page_size), true).0;
    }
    assert!(points > 3000, "{points}");
}

/// What the seeded runs of one kind of world took.
struct Seeded {
    /// The searches of windows wider than a second.
    wide: usize,
    /// The most requests one world took until it was at rest.
    most_requests: usize,
    /// The comment pagings that started again after a count that changed.
    comment_restarts: usize,
}

fn seeded_runs_end(disorder: Disorder, exact: bool, seeds: u64) -> usize {
    seeded_runs_end_with_lag(disorder, LAG, exact, seeds).wide
}

fn seeded_runs_end_with_lag(disorder: Disorder, lag: Duration, exact: bool, seeds: u64) -> Seeded {
    let wide = Rc::new(Cell::new(0));
    let comment_restarts = Rc::new(Cell::new(0));
    let mut most_requests = 0;
    for seed in 1..=seeds {
        let (_, page_size) = world(seed, disorder, lag);
        let make = || {
            let (mut model, _) = world(seed, disorder, lag);
            model.wide = wide.clone();
            model.comment_restarts = comment_restarts.clone();
            model
        };
        let label = format!("seed {seed}, lag {} s, exact {exact}", lag.as_secs());
        let config = config_with_lag(page_size, Some(lag.as_secs()));
        let (_, requests) = killed_at_every_line(&label, &make, &config, exact);
        most_requests = most_requests.max(requests);
    }
    Seeded {
        wide: wide.get(),
        most_requests,
        comment_restarts: comment_restarts.get(),
    }
}

#[test]
fn seeded_runs_with_a_database_behind_its_index_end_and_lose_nothing() {
    seeded_runs_end(Disorder::Restored, true, 150);
}

#[test]
fn seeded_runs_through_dense_strays_read_wide_windows_and_lose_nothing() {
    let wide = seeded_runs_end(Disorder::Strays, true, 40);
    assert!(wide > 10_000, "{wide} searches of wide windows");
}

#[test]
fn seeded_runs_leave_out_unreadable_issues_and_lose_no_other() {
    let unreadable: usize = (1..=100)
        .map(|seed| world(seed, Disorder::Unreadable, LAG).0.unreadable.len())
        .sum();
    assert!(unreadable > 200, "{unreadable} unreadable issues");
    seeded_runs_end(Disorder::Unreadable, true, 100);
}

#[test]
fn seeded_runs_with_comments_added_and_deleted_between_pages_lose_none() {
    let seeded = seeded_runs_end_with_lag(Disorder::Comments, LAG, true, 60);
    assert!(
        seeded.comment_restarts > 10_000,
        "{} comment pagings started again",
        seeded.comment_restarts
    );
}

#[test]
fn seeded_runs_without_an_index_lag_lose_nothing_when_the_index_is_never_behind() {
    seeded_runs_end_with_lag(Disorder::None, Duration::ZERO, true, 100);
}

const DAY: Duration = Duration::from_secs(86_400);

#[test]
fn seeded_runs_with_an_index_lag_of_a_day_end_and_lose_nothing() {
    let seeded = seeded_runs_end_with_lag(Disorder::None, DAY, true, 60);
    // A world of at most 22 issues takes 85 requests with a lag of 5 minutes.
    assert!(seeded.most_requests < 200, "{}", seeded.most_requests);
}

#[test]
fn seeded_runs_through_strays_within_an_index_lag_of_a_day_end_and_lose_nothing() {
    // Every stray sorts within the day before the run, where one window reads them: a window
    // of a second there would cost 86,400 searches or more.
    let seeded = seeded_runs_end_with_lag(Disorder::Strays, DAY, true, 20);
    assert!(seeded.most_requests < 1000, "{}", seeded.most_requests);
}

#[test]
fn without_index_lag_seconds_an_issue_edited_ten_minutes_before_the_end_moves_no_cursor() {
    let world = [
        (1, T),
        (2, T + 1000),
        (3, U - 600_000),
        (4, U - 500_000),
        (5, U - 400_000),
    ];
    // The default is 15 minutes.
    let mut model = Model::of(&world);
    let mut host = Host::default();
    let run = host.fetch(&mut model, &config_with_lag(3, None), None);
    assert_eq!(run.result, Ok(()));
    assert_eq!(run.cursors()[0], T + 1000);
    assert_eq!(run.cursors().last(), Some(&U));
    assert!(
        host.missing(&model).is_empty(),
        "{:?}",
        host.missing(&model)
    );
    let run = Host::default().fetch(&mut Model::of(&world), &config(3), None);
    assert_eq!(run.cursors()[0], U - 600_000, "with 5 minutes");
}

#[test]
fn seeded_runs_end_when_the_index_lags_more_than_five_minutes() {
    // That may cost issues, a documented limit.
    seeded_runs_end(Disorder::SlowIndex, false, 150);
}

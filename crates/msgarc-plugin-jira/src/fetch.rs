//! The incremental read: the paging plan, the cursor, retries and waits, and the loop that writes
//! the records. `docs/design/plugins.md`, "Incremental reading", is the contract.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::time::Duration;

use msgarc_protocol::Record;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, Jql};
use crate::item;
use crate::jira::{CommentPage, Issue, IssueId, Ms, Page, ServerInfo, shown};

const SECOND_MS: i64 = 1000;
/// The widest window a sweep reads: one that follows sweeps that found no usable time doubles.
const MAX_WIDTH_MS: i64 = 86_400_000;
/// How many times a read whose offsets moved starts again: a second of issues, then fails the
/// run; the comments of an issue, then keeps what was read.
const MAX_RESTARTS: u8 = 3;
/// Waits of 1, 2 and 4 seconds.
const TRANSIENT_RETRIES: u32 = 3;
const THROTTLE_RETRIES: u32 = 10;
const DEFAULT_THROTTLE_WAIT: Duration = Duration::from_secs(10);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(600);
/// The longest sleep between two lines on stdout, which the host's no-output timeout watches.
const PAUSE_SLICE: Duration = Duration::from_secs(60);
const CURSOR_VERSION: u32 = 1;
/// Jira 11.2 and later answer no search whose `startAt` and `maxResults` pass this.
const MAX_OFFSET: u32 = 10_000;

/// What the loop needs from Jira: `Http` in the plugin, an in-memory model in the tests.
pub(crate) trait Source {
    fn server_info(&mut self) -> Result<ServerInfo, Failure>;
    fn search(&mut self, query: &Query) -> Result<Page, Failure>;
    /// None when the issue is gone, or hidden from this account, since the search.
    fn comments(&mut self, issue: IssueId, start_at: u32) -> Result<Option<CommentPage>, Failure>;
}

/// One search: `updated >= from` (no bound when None) and `updated < until`, from `start_at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Query<'a> {
    pub jql: &'a Jql,
    pub from: Option<Ms>,
    pub until: Ms,
    pub start_at: u32,
    pub max_results: u32,
}

impl Query<'_> {
    pub(crate) fn text(&self) -> String {
        let from = self
            .from
            .map(|from| format!(" AND updated >= {}", from.0))
            .unwrap_or_default();
        format!(
            "({}){from} AND updated < {} ORDER BY updated ASC, id ASC",
            self.jql.as_str(),
            self.until.0
        )
    }
}

/// How a request failed: decided where the status is known, acted on here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The server asks to wait; None when it names no time.
    Throttled(Option<Duration>),
    /// Worth a few more tries: a timeout, a reset, a 5xx.
    Transient(String),
    /// The answer to a search of more than one issue was too large or did not arrive in time:
    /// `run` asks again for fewer issues, and `call` fails with the text.
    Fewer(String),
    /// The text is the message the run fails with.
    Fatal(String),
}

pub(crate) trait Sleeper {
    fn sleep(&mut self, wait: Duration);
}

/// Sleeps the wait and up to a tenth more, so that clients told the same `Retry-After` do not
/// come back together.
pub(crate) struct ThreadSleeper;

impl Sleeper for ThreadSleeper {
    fn sleep(&mut self, wait: Duration) {
        use std::hash::{BuildHasher, Hasher};
        // std seeds each `RandomState` at random: a fraction without a crate for one number.
        let fraction = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish() as f64
            / u64::MAX as f64;
        std::thread::sleep(wait + wait.mul_f64(fraction / 10.0));
    }
}

/// The plugin's stdout. It writes a line before a blocking operation that would otherwise follow
/// another without one, so that the host's no-output timeout does not end a run that waits.
pub(crate) struct Out<W: Write> {
    w: W,
    lines: u64,
    /// `lines` when the previous blocking operation began.
    mark: Option<u64>,
    /// The token: a server may send it back, and no `log` record may hold it.
    secret: Option<String>,
}

impl<W: Write> Out<W> {
    pub(crate) fn new(w: W) -> Out<W> {
        Out {
            w,
            lines: 0,
            mark: None,
            secret: None,
        }
    }

    pub(crate) fn hiding(self, secret: Option<String>) -> Out<W> {
        Out { secret, ..self }
    }

    /// `message` without the secret, for a text that leaves the plugin another way than `log`.
    pub(crate) fn hide(&self, message: &str) -> String {
        match self.secret.as_deref() {
            Some(secret) if !secret.is_empty() => hide(message, secret),
            _ => message.to_string(),
        }
    }

    pub(crate) fn record(&mut self, value: &impl Serialize) -> Result<(), String> {
        msgarc_protocol::write(&mut self.w, value)?;
        self.lines += 1;
        Ok(())
    }

    pub(crate) fn log(&mut self, level: &str, msg: &str) -> Result<(), String> {
        self.record(&Record::<Value>::Log {
            level: level.to_string(),
            msg: self.hide(msg),
        })
    }

    /// Call right before a request or a piece of a pause; `doing` names it.
    pub(crate) fn before_blocking(&mut self, doing: impl FnOnce() -> String) -> Result<(), String> {
        if self.mark == Some(self.lines) {
            self.log("info", &format!("still working: {}", doing()))?;
        }
        self.mark = Some(self.lines);
        Ok(())
    }
}

/// The shortest start of a secret that is hidden: a text cut for a message may end inside it.
const HIDDEN_START_CHARS: usize = 6;

/// `message` with `***` for each `secret` in it and for each start of `secret` of at least
/// `HIDDEN_START_CHARS` characters.
fn hide(message: &str, secret: &str) -> String {
    let whole = secret.chars().count();
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(first) = rest.chars().next() {
        let same = rest
            .chars()
            .zip(secret.chars())
            .take_while(|(here, there)| here == there);
        let (chars, bytes) = same.fold((0, 0), |(chars, bytes), (c, _)| {
            (chars + 1, bytes + c.len_utf8())
        });
        if chars == whole || chars >= HIDDEN_START_CHARS {
            out.push_str("***");
            rest = &rest[bytes..];
        } else {
            out.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    out
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    v: u32,
    scope: String,
    /// Every issue the search matches with `updated` before this has been written.
    since: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resume {
    Fresh,
    /// A cursor of another `base_url` or `jql`.
    Foreign,
    At(Ms),
}

/// The position a cursor gives; a value this plugin did not write fails.
pub(crate) fn resume(value: Option<Value>, scope: &str) -> Result<Resume, String> {
    let value = match value {
        None | Some(Value::Null) => return Ok(Resume::Fresh),
        Some(value) => value,
    };
    let cursor = serde_json::from_value::<Cursor>(value)
        .ok()
        .filter(|cursor| cursor.v == CURSOR_VERSION)
        .ok_or("the cursor is not one this plugin wrote; run a full re-ingest (--full)")?;
    Ok(if cursor.scope == scope {
        Resume::At(Ms(cursor.since))
    } else {
        Resume::Foreign
    })
}

/// The paging of one run. The cursor is the high-water mark of `frontier()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Read from `updated >= from` at `startAt` 0; the next page starts at the last issue's time.
    Climb {
        from: Option<Ms>,
        /// The width of the sweep a page without a usable time starts, in milliseconds.
        width: i64,
    },
    /// A full page held one second only, or no usable time: read a window by offset.
    Sweep(Sweep),
    Done {
        frontier: Option<Ms>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sweep {
    at: Ms,
    /// The window is `[at, at + width)`, in milliseconds.
    width: i64,
    /// Whether a page of this window held a usable time.
    found: bool,
    start_at: u32,
    /// The count and the ids of this pass; None before its first page.
    seen: Option<Seen>,
    restarts: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    total: u32,
    ids: BTreeSet<IssueId>,
}

/// A line for the log about the page a plan advanced over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Note {
    Info(&'static str),
    /// The run leaves issues unread that a later run reads.
    Warn(&'static str),
}

#[derive(Debug)]
pub(crate) struct Advance {
    pub emit: Vec<Issue>,
    pub next: Plan,
    pub note: Option<Note>,
    /// How long to wait before the next search.
    pub wait: Duration,
}

/// Where a run ends, and how far Jira's index may be behind an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Horizon {
    pub until: Ms,
    pub lag: Duration,
}

impl Horizon {
    /// An issue last edited before this time is in the index by that edit.
    fn settled_before(self) -> i64 {
        self.until.0 - self.lag.as_millis() as i64
    }
}

impl Plan {
    /// A run starts `lag` before its cursor, to read what the index had not caught up with.
    pub(crate) fn start(resume: Resume, lag: Duration) -> Plan {
        let from = match resume {
            Resume::At(cursor) => {
                Some(Ms(cursor.0 - lag.as_millis() as i64)).filter(|from| from.0 > 0)
            }
            Resume::Fresh | Resume::Foreign => None,
        };
        Plan::Climb {
            from,
            width: SECOND_MS,
        }
    }

    pub(crate) fn query<'a>(
        &self,
        jql: &'a Jql,
        max_results: u32,
        until: Ms,
    ) -> Result<Option<Query<'a>>, String> {
        let (from, until, start_at) = match self {
            Plan::Climb { from, .. } => (*from, until, 0),
            Plan::Sweep(sweep) if sweep.start_at + max_results > MAX_OFFSET => {
                return Err(format!(
                    "more than 10,000 issues lie in one window of {} s read by offset; Jira 11.2 and later cannot page past that",
                    sweep.width / SECOND_MS
                ));
            }
            Plan::Sweep(sweep) => (Some(sweep.at), sweep.end(until), sweep.start_at),
            Plan::Done { .. } => return Ok(None),
        };
        Ok(Some(Query {
            jql,
            from,
            until,
            start_at,
            max_results,
        }))
    }

    /// What a cursor may claim after the page that led here.
    pub(crate) fn frontier(&self) -> Option<Ms> {
        match self {
            Plan::Climb { from, .. } => *from,
            Plan::Sweep(sweep) => Some(sweep.at),
            Plan::Done { frontier } => *frontier,
        }
    }

    /// Pure: the plan and the page it asked for give the issues to write and the next plan.
    pub(crate) fn advance(
        self,
        page: Page,
        horizon: Horizon,
        max_results: u32,
    ) -> Result<Advance, String> {
        match self {
            Plan::Done { .. } => Err("a finished plan asks for no page".to_string()),
            Plan::Climb { from, width } => climb(from, width, page, horizon),
            Plan::Sweep(sweep) => sweep.advance(page, horizon, max_results),
        }
    }
}

/// Whether an issue's time may move the frontier. Jira filters and sorts by its index but answers
/// with the time in its database, so an issue whose index entry lags its last edit sorts by its
/// old time. That is an issue edited during the run, at or after `until`, or shortly before it;
/// the configuration says how long the index takes to catch up.
fn settled(issue: &Issue, horizon: Horizon) -> bool {
    issue.updated.ms.0 < horizon.settled_before()
}

fn climb(from: Option<Ms>, width: i64, page: Page, horizon: Horizon) -> Result<Advance, String> {
    let until = horizon.until;
    let got = page.received();
    if got == 0 {
        return if page.total == 0 {
            Ok(Advance {
                emit: vec![],
                next: Plan::Done {
                    frontier: Some(until),
                },
                note: None,
                wait: Duration::ZERO,
            })
        } else {
            Err(format!(
                "the search counts {} issues and returned none",
                page.total
            ))
        };
    }
    if got >= page.total {
        // Every issue with `updated < until` from `from` on is on this page.
        return Ok(Advance {
            emit: page.issues,
            next: Plan::Done {
                frontier: Some(until),
            },
            note: None,
            wait: Duration::ZERO,
        });
    }
    // A settled time before `from` comes from a database behind its index, as after a restore
    // without a reindex: the issue matched by its index time, which the answer does not give.
    let (usable, stray): (Vec<&Issue>, Vec<&Issue>) = page
        .issues
        .iter()
        .filter(|issue| settled(issue, horizon))
        .partition(|issue| from.is_none_or(|from| issue.updated.ms >= from));
    // An issue left out has no time at all: its place in the index is unknown, as a stray's.
    if usable.is_empty() && stray.is_empty() && page.left_out.is_empty() {
        return Ok(Advance {
            emit: page.issues,
            next: Plan::Done { frontier: from },
            note: Some(Note::Warn(
                "a full page holds only issues edited within index_lag_seconds of the end of the run; a later run reads on once they are older",
            )),
            wait: Duration::ZERO,
        });
    }
    // The next search must drop an issue of this page and start later than this one.
    if let Some(last) = usable.last().map(|issue| issue.updated.ms)
        && from.is_none_or(|from| last > from)
        && usable.iter().any(|issue| issue.updated.ms < last)
    {
        return Ok(Advance {
            emit: page.issues,
            next: Plan::Climb {
                from: Some(last),
                width: SECOND_MS,
            },
            note: None,
            wait: Duration::ZERO,
        });
    }
    // Asking `updated >= last` again would return this page again. The sweep reads that second
    // from its start, so this page is not written now, except the issues whose place in the
    // index is unknown and may lie before that second. Without a usable time, the place of the
    // page is unknown: the sweep reads the window after the start of this search, wider after
    // each sweep that found no usable time either, so a long run of such issues costs searches
    // of the logarithm of its length.
    let (at, width, note) = match usable.last() {
        Some(last) => (
            last.updated.ms,
            SECOND_MS,
            "more issues than one page share one second; reading that second by offset",
        ),
        None => {
            let (at, width) = match from {
                Some(from) => (Ms(from.0 - from.0.rem_euclid(SECOND_MS)), width),
                // Only issues left out on a first page: no time is known, so one window holds
                // every time that may move the search.
                None => (Ms(0), i64::MAX),
            };
            // A wide window ends where issues are settled, so that one whose index catches up
            // while the window is read leaves it and changes its count. Past that, one window
            // reaches `until`: the next run reads that stretch again, and a window of a second
            // there would cost a search for each second of the lag.
            let room = horizon.settled_before() - at.0;
            (
                at,
                if room > 0 {
                    width.min(room)
                } else {
                    horizon.until.0 - at.0
                }
                .max(SECOND_MS),
                "a full page held no time that may move the search; reading the window after it by offset",
            )
        }
    };
    let stray: BTreeSet<IssueId> = stray.iter().map(|issue| issue.id).collect();
    Ok(Advance {
        emit: page
            .issues
            .into_iter()
            .filter(|issue| stray.contains(&issue.id))
            .collect(),
        next: Plan::Sweep(Sweep {
            at,
            width,
            found: false,
            start_at: 0,
            seen: None,
            restarts: 0,
        }),
        note: Some(Note::Info(note)),
        wait: Duration::ZERO,
    })
}

impl Sweep {
    fn end(&self, until: Ms) -> Ms {
        Ms((self.at.0 + self.width).min(until.0))
    }

    fn advance(
        mut self,
        page: Page,
        horizon: Horizon,
        max_results: u32,
    ) -> Result<Advance, String> {
        let end = self.end(horizon.until);
        // The window moved under the offset: its count changed or an id came twice. An issue
        // whose returned time lies outside the window is in it by its index time.
        let moved = self.seen.as_ref().is_some_and(|seen| {
            seen.total != page.total || page.issues.iter().any(|issue| seen.ids.contains(&issue.id))
        });
        if moved {
            if self.restarts >= MAX_RESTARTS {
                return Err(format!(
                    "the issues of one window changed {} times while being read",
                    MAX_RESTARTS + 1
                ));
            }
            // What was written stays written; the host drops repeats.
            return Ok(Advance {
                emit: vec![],
                next: Plan::Sweep(Sweep {
                    start_at: 0,
                    seen: None,
                    restarts: self.restarts + 1,
                    ..self
                }),
                note: Some(Note::Info(
                    "the issues of that window changed while being read; reading it again",
                )),
                wait: Duration::from_secs(1 << self.restarts),
            });
        }
        let got = page.received();
        if got == 0 && self.start_at < page.total {
            return Err(
                "the search returned an empty page inside one window although its count says more"
                    .to_string(),
            );
        }
        let seen = self.seen.get_or_insert_with(|| Seen {
            total: page.total,
            ids: BTreeSet::new(),
        });
        seen.ids.extend(page.issues.iter().map(|issue| issue.id));
        let usable = page
            .issues
            .iter()
            .filter(|issue| settled(issue, horizon) && (self.at..end).contains(&issue.updated.ms))
            .map(|issue| issue.updated.ms)
            .max();
        let reached = self.start_at + got;
        let next = if let Some(last) = usable
            && self.width > SECOND_MS
        {
            // The window was wide only because no usable time was known; every issue before
            // this one has been read.
            Plan::Climb {
                from: Some(last),
                width: SECOND_MS,
            }
        } else if reached >= page.total {
            let found = self.found || usable.is_some();
            Plan::Climb {
                from: Some(end),
                width: if found {
                    SECOND_MS
                } else {
                    (self.width * 2).min(MAX_WIDTH_MS)
                },
            }
        } else if self.width > SECOND_MS && page.total - 1 + max_results > MAX_OFFSET {
            // The last page may start at the window's last issue, past what Jira answers.
            Plan::Sweep(Sweep {
                width: (self.width / 2).max(SECOND_MS),
                start_at: 0,
                seen: None,
                ..self
            })
        } else {
            Plan::Sweep(Sweep {
                start_at: reached,
                found: self.found || usable.is_some(),
                ..self
            })
        };
        Ok(Advance {
            emit: page.issues,
            next,
            note: None,
            wait: Duration::ZERO,
        })
    }
}

/// Writes the items of every issue `config.jql` selects that changed since `resume`, with a cursor
/// after each page. The caller writes `done`.
pub(crate) fn run<S: Source, W: Write>(
    source: &mut S,
    sleeper: &mut impl Sleeper,
    config: &Config,
    resume: Resume,
    out: &mut Out<W>,
) -> Result<(), String> {
    let info = call(out, sleeper, "GET /rest/api/2/serverInfo", || {
        source.server_info()
    })?;
    out.log(
        "info",
        &format!(
            "Jira {} ({})",
            shown(&info.version),
            shown(&info.deployment)
        ),
    )?;
    // Cloud answers the same paths with another search, text format and user ids.
    if info.deployment.eq_ignore_ascii_case("cloud") {
        return Err("Jira Cloud is not supported; this plugin reads Jira Data Center".to_string());
    }
    if resume == Resume::Foreign {
        out.log(
            "info",
            "the cursor belongs to another base_url or jql; reading from the start",
        )?;
    }
    let scope = config.scope();
    // A run without a position starts from a cursor that claims nothing, so that it leaves one
    // even when no page moves it: the host then drops the cursor it held before a `--full` run.
    let mut written = match resume {
        Resume::At(since) => since,
        Resume::Fresh | Resume::Foreign => Ms(0),
    };
    let horizon = Horizon {
        until: info.until,
        lag: config.index_lag,
    };
    let mut plan = Plan::start(resume, config.index_lag);
    // Halved for the rest of the run by each answer that asks for fewer issues: the plan follows
    // a page shorter than the one of `config`, as that of a server that caps it.
    let mut page_size = config.page_size;
    // The time and the count of comments, as the search answer gave them, of each issue whose
    // comments this run paged and read whole. An issue that comes again with the same ones keeps
    // the comments of its search answer: an earlier page wrote the others, before its cursor.
    let mut paged: BTreeMap<IssueId, (Ms, u32)> = BTreeMap::new();
    while let Some(query) = plan.query(&config.jql, page_size, horizon.until)? {
        let answer = call(out, sleeper, "GET /rest/api/2/search", || {
            match source.search(&query) {
                Err(Failure::Fewer(message)) if query.max_results > 1 => Ok(Err(message)),
                other => other.map(Ok),
            }
        })?;
        let page = match answer {
            Ok(page) => page,
            Err(message) => {
                page_size = query.max_results / 2;
                out.log(
                    "warn",
                    &format!(
                        "{message}; asking for {page_size} issues a page for the rest of the run"
                    ),
                )?;
                continue;
            }
        };
        for left_out in &page.left_out {
            out.log("warn", left_out)?;
        }
        let Advance {
            emit,
            next,
            note,
            wait,
        } = plan.advance(page, horizon, page_size)?;
        match note {
            Some(Note::Info(note)) => out.log("info", note)?,
            Some(Note::Warn(note)) => out.log("warn", note)?,
            None => {}
        }
        for mut issue in emit {
            let answered = (issue.updated.ms, issue.comments.total);
            if paged.get(&issue.id) != Some(&answered)
                && complete(source, sleeper, out, &mut issue)?
            {
                paged.insert(issue.id, answered);
            }
            if issue.history_missing > 0 {
                out.log(
                    "warn",
                    &format!(
                        "the changelog of issue {} lacks {} entries",
                        issue.id.0, issue.history_missing
                    ),
                )?;
            }
            let built = item::items(&issue, &config.kept);
            for item in built.items {
                out.record(&Record::<Value>::Item(Box::new(item)))?;
            }
            for id in built.cut {
                out.log(
                    "warn",
                    &format!(
                        "the text of {id} was cut at {} characters",
                        item::MAX_TEXT_CHARS
                    ),
                )?;
            }
        }
        // A cursor never claims less than the one the run started from.
        written = written.max(next.frontier().unwrap_or(written));
        out.record(&Record::Cursor {
            value: Cursor {
                v: CURSOR_VERSION,
                scope: scope.clone(),
                since: written.0,
            },
        })?;
        pause(out, sleeper, wait)?;
        plan = next;
    }
    Ok(())
}

/// Reads every comment of an issue whose search answer holds fewer than its count, from offset 0
/// and merged by id: which of them that answer holds, and in which order, is not relied on. A
/// count that changes between pages moved the offsets, so the paging starts again from 0, up to
/// `MAX_RESTARTS` times. Whether it paged the comments and read them whole.
fn complete<S: Source, W: Write>(
    source: &mut S,
    sleeper: &mut impl Sleeper,
    out: &mut Out<W>,
    issue: &mut Issue,
) -> Result<bool, String> {
    let id = issue.id;
    if issue.comments.list.len() as u32 >= issue.comments.total {
        return Ok(false);
    }
    let what = format!("GET /rest/api/2/issue/{}/comment", id.0);
    let mut start_at = 0;
    let mut restarts = 0;
    // Whether the paging ended before its offset reached the count.
    let cut = loop {
        if start_at >= issue.comments.total {
            break false;
        }
        let Some(page) = call(out, sleeper, &what, || source.comments(id, start_at))? else {
            out.log(
                "warn",
                &format!(
                    "issue {} is gone or hidden since the search; the comments read so far are kept",
                    id.0
                ),
            )?;
            return Ok(false);
        };
        let got = page.comments.len() as u32;
        let moved = page.total != issue.comments.total;
        issue.comments.absorb(page);
        if moved && restarts < MAX_RESTARTS {
            restarts += 1;
            start_at = 0;
            continue;
        }
        if moved || got == 0 {
            break true;
        }
        start_at += got;
    };
    // The comments read may be as many as the last count and still lack some: a comment deleted
    // after it was read is among them.
    let read = issue.comments.list.len() as u32;
    let whole = !cut && read >= issue.comments.total;
    if !whole {
        out.log(
            "warn",
            &format!(
                "the comments of issue {} may not all be read: the paging ended with {read} read and a count of {}; the ones read are kept",
                id.0, issue.comments.total
            ),
        )?;
    }
    Ok(whole)
}

/// The one retry path: a request is tried again after a transient failure and after a throttle.
fn call<T, W: Write>(
    out: &mut Out<W>,
    sleeper: &mut impl Sleeper,
    what: &str,
    mut request: impl FnMut() -> Result<T, Failure>,
) -> Result<T, String> {
    let (mut transient, mut throttled) = (0, 0);
    loop {
        out.before_blocking(|| what.to_string())?;
        match request() {
            Ok(value) => return Ok(value),
            Err(Failure::Fatal(message) | Failure::Fewer(message)) => return Err(message),
            Err(Failure::Transient(message)) => {
                if transient == TRANSIENT_RETRIES {
                    return Err(format!("{message} (after {} tries)", transient + 1));
                }
                let wait = Duration::from_secs(1 << transient);
                out.log(
                    "warn",
                    &format!("{message}; trying again in {} s", wait.as_secs()),
                )?;
                pause(out, sleeper, wait)?;
                transient += 1;
            }
            Err(Failure::Throttled(after)) => {
                // A server that names no wait, or one gone by, still gets fewer requests.
                let backoff = match throttled {
                    0 => Duration::ZERO,
                    n => Duration::from_secs(1 << (n - 1).min(3)),
                };
                let wait = after.unwrap_or(DEFAULT_THROTTLE_WAIT).max(backoff);
                if wait > MAX_RETRY_AFTER {
                    return Err(format!(
                        "{what}: the server asks to wait {} s, longer than this plugin waits; the cursor is kept, so a later run continues",
                        wait.as_secs()
                    ));
                }
                if throttled == THROTTLE_RETRIES {
                    return Err(format!(
                        "{what}: the server still limits the rate after {THROTTLE_RETRIES} waits; the cursor is kept, so a later run continues"
                    ));
                }
                out.log(
                    "warn",
                    &format!(
                        "{what}: the server limits the rate; waiting {} s",
                        wait.as_secs()
                    ),
                )?;
                pause(out, sleeper, wait)?;
                throttled += 1;
            }
        }
    }
}

/// Sleeps `total` in pieces of at most `PAUSE_SLICE`, each a blocking operation of its own.
fn pause<W: Write>(
    out: &mut Out<W>,
    sleeper: &mut impl Sleeper,
    total: Duration,
) -> Result<(), String> {
    let mut left = total;
    while !left.is_zero() {
        let slice = left.min(PAUSE_SLICE);
        out.before_blocking(|| format!("waiting, {} s left", left.as_secs()))?;
        sleeper.sleep(slice);
        left -= slice;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

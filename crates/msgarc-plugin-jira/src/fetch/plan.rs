//! The paging plan of a run, and how each page it asked for advances it.

use std::collections::BTreeSet;
use std::time::Duration;

use super::{MAX_RESTARTS, Query, Resume};
use crate::config::Jql;
use crate::jira::{Issue, IssueId, Ms, Page};

const SECOND_MS: i64 = 1000;
/// The widest window a sweep reads: one that follows sweeps that found no usable time doubles.
const MAX_WIDTH_MS: i64 = 86_400_000;
/// Jira 11.2 and later answer no search whose `startAt` and `maxResults` pass this.
const MAX_OFFSET: u32 = 10_000;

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
    pub(super) at: Ms,
    /// The window is `[at, at + width)`, in milliseconds.
    pub(super) width: i64,
    /// Whether a page of this window held a usable time.
    pub(super) found: bool,
    pub(super) start_at: u32,
    /// The count and the ids of this pass; None before its first page.
    pub(super) seen: Option<Seen>,
    pub(super) restarts: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Seen {
    pub(super) total: u32,
    pub(super) ids: BTreeSet<IssueId>,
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

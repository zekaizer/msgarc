//! The incremental read: the paging plan, the cursor, retries and waits, and the loop that writes
//! the records. `docs/design/plugins.md`, "Incremental reading", is the contract.

mod plan;
mod retry;

use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use msgarc_protocol::Record;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, Jql};
use crate::item;
use crate::jira::{CommentPage, Issue, IssueId, Ms, Page, ServerInfo, cut_server_text};
use crate::out::Out;
use plan::{Advance, Horizon, Note, Plan};
pub(crate) use retry::{Sleeper, ThreadSleeper};
use retry::{call, pause};

/// How many times a read whose offsets moved starts again: a second of issues, then fails the
/// run; the comments of an issue, then keeps what was read.
const MAX_RESTARTS: u8 = 3;
const CURSOR_VERSION: u32 = 1;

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
            cut_server_text(&info.version),
            cut_server_text(&info.deployment)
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

#[cfg(test)]
mod tests;

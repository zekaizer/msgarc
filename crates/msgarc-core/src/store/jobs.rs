//! The runs of the stages (`job_runs`) and the state of the schedule entries (`schedule_state`).

use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Ingest,
    Index,
    Embed,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Ingest => "ingest",
            Stage::Index => "index",
            Stage::Embed => "embed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Ok,
    Failed,
    /// Stopped on request before it finished (R15).
    Cancelled,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            JobStatus::Ok => "ok",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

/// What `schedule_state` holds for one schedule entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScheduleState {
    /// The latest scheduled instant whose run completed.
    pub done_due_at: Option<i64>,
    pub last_attempt_at: Option<i64>,
}

/// The latest finished run of one stage and source, for `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastRun {
    pub stage: String,
    pub source: Option<String>,
    pub status: String,
    pub trigger: String,
    pub finished_at: i64,
    pub items: Option<i64>,
    /// The `log` records of level `warn` that the plugin of the run wrote.
    pub warnings: i64,
    pub error: Option<String>,
}

/// The latest finished run of every stage and source: one lookup through `job_runs_last` for each
/// stage of [`Stage`] and each source, and for no source.
const LAST_RUNS: &str =
    "SELECT j.stage, s.name, j.status, j.trigger, j.finished_at, j.items_in, j.warnings, j.error
     FROM (VALUES ('ingest'), ('index'), ('embed')) AS stages
     CROSS JOIN (SELECT id FROM sources UNION ALL SELECT NULL) AS keys
     JOIN job_runs j ON j.id = (
         SELECT id FROM job_runs
         WHERE stage = stages.column1 AND source_id IS keys.id AND status != 'running'
         ORDER BY id DESC LIMIT 1)
     LEFT JOIN sources s ON s.id = j.source_id
     ORDER BY j.stage, s.name";

impl Store {
    /// Sets the source of a run that started before the source row existed.
    pub fn set_job_source(&self, id: i64, source_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE job_runs SET source_id = ?2 WHERE id = ?1",
            params![id, source_id],
        )?;
        Ok(())
    }

    /// Records the start of a run and returns its id.
    pub fn start_job(
        &self,
        stage: Stage,
        source_id: Option<i64>,
        trigger: &str,
        now_ms: i64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO job_runs (stage, source_id, trigger, started_at, status) VALUES (?1, ?2, ?3, ?4, 'running')",
            params![stage.as_str(), source_id, trigger, now_ms],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_job(
        &self,
        id: i64,
        status: JobStatus,
        items_in: i64,
        warnings: i64,
        error: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE job_runs SET status = ?2, items_in = ?3, warnings = ?4, error = ?5, finished_at = ?6 WHERE id = ?1",
            params![id, status.as_str(), items_in, warnings, error, now_ms],
        )?;
        Ok(())
    }

    /// Marks runs left in `running` as failed with `error`. Returns how many there were.
    pub fn fail_running_jobs(&self, now_ms: i64, error: &str) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE job_runs SET status = 'failed', error = ?2, finished_at = ?1 WHERE status = 'running'",
            params![now_ms, error],
        )?)
    }

    pub fn schedule_state(&self, entry: &str) -> Result<Option<ScheduleState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT done_due_at, last_attempt_at FROM schedule_state WHERE entry = ?1",
                [entry],
                |row| {
                    Ok(ScheduleState {
                        done_due_at: row.get(0)?,
                        last_attempt_at: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn save_schedule_state(&self, entry: &str, state: ScheduleState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO schedule_state (entry, done_due_at, last_attempt_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (entry) DO UPDATE SET done_due_at = excluded.done_due_at,
                                               last_attempt_at = excluded.last_attempt_at",
            params![entry, state.done_due_at, state.last_attempt_at],
        )?;
        Ok(())
    }

    /// The latest finished run of every stage and source, ordered by stage name and source name.
    pub fn last_runs(&self) -> Result<Vec<LastRun>> {
        let mut statement = self.conn.prepare_cached(LAST_RUNS)?;
        let rows = statement.query_map([], |row| {
            Ok(LastRun {
                stage: row.get(0)?,
                source: row.get(1)?,
                status: row.get(2)?,
                trigger: row.get(3)?,
                finished_at: row.get(4)?,
                items: row.get(5)?,
                warnings: row.get(6)?,
                error: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests;

//! The index stage: brings `items_fts` up to date with `items` (`docs/design/indexing.md`).

use super::{Job, Progress};
use crate::clock::Clock;
use crate::store::{JobStatus, Stage, Store};
use crate::text::{TOKENIZER_VERSION, body_tokens, index_tokens};
use crate::{Error, Result};

/// Items handled per transaction. A killed run loses at most one batch of work.
pub const BATCH: usize = 1000;

/// The titles, texts and attachment names of one batch, in bytes. A batch holds at least one item.
pub const BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Indexes every item that is new, edited or deleted since its FTS row was written, and records the
/// run in `job_runs`. Returns how many items were handled.
pub fn index(store: &Store, clock: &dyn Clock, job: &Job<'_>) -> Result<i64> {
    let id = store.start_job(Stage::Index, None, job.trigger, clock.now_ms())?;
    let mut handled = 0;
    let outcome = run(store, job, &mut handled);
    let status = match &outcome {
        Ok(()) => JobStatus::Ok,
        Err(Error::Cancelled) => JobStatus::Cancelled,
        Err(_) => JobStatus::Failed,
    };
    let error = outcome.as_ref().err().map(|error| error.to_string());
    store.finish_job(id, status, handled, 0, error.as_deref(), clock.now_ms())?;
    outcome.map(|()| handled)
}

fn run(store: &Store, job: &Job<'_>, handled: &mut i64) -> Result<()> {
    let version = TOKENIZER_VERSION.to_string();
    if store.meta("tokenizer_version")?.as_deref() != Some(version.as_str()) {
        // Rows written by other rules cannot be matched by today's queries; start over.
        let tx = store.begin()?;
        tx.reset_fts()?;
        tx.set_meta("tokenizer_version", &version)?;
        tx.commit()?;
    }
    let total = store.pending_fts_count()?;
    loop {
        job.check()?;
        let batch = store.pending_fts(BATCH, BATCH_BYTES)?;
        if batch.is_empty() {
            return Ok(());
        }
        let tx = store.begin()?;
        for item in &batch {
            let tokens = (!item.deleted).then(|| {
                (
                    index_tokens(item.title.as_deref().unwrap_or("")),
                    body_tokens(&item.text, &item.attachments),
                )
            });
            tx.write_fts(
                item.id,
                tokens
                    .as_ref()
                    .map(|(title, body)| (title.as_str(), body.as_str())),
                TOKENIZER_VERSION,
            )?;
        }
        tx.commit()?;
        *handled += batch.len() as i64;
        (job.progress)(Progress::Index {
            done: *handled,
            total,
        });
    }
}

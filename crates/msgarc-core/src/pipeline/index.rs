//! The index stage: brings `items_fts` up to date with `items` (`docs/design/indexing.md`).

use crate::Result;
use crate::clock::Clock;
use crate::store::{JobStatus, Stage, Store};
use crate::text::{TOKENIZER_VERSION, index_tokens};

/// Items handled per transaction. A killed run loses at most one batch of work.
pub const BATCH: usize = 1000;

/// Indexes every item that is new, edited or deleted since its FTS row was written, and records the
/// run in `job_runs`. Returns how many items were handled.
pub fn index(store: &Store, clock: &dyn Clock) -> Result<i64> {
    let job = store.start_job(Stage::Index, None, "cli", clock.now_ms())?;
    let mut handled = 0;
    let outcome = run(store, &mut handled);
    let error = outcome.as_ref().err().map(|error| error.to_string());
    let status = if error.is_none() {
        JobStatus::Ok
    } else {
        JobStatus::Failed
    };
    store.finish_job(job, status, handled, error.as_deref(), clock.now_ms())?;
    outcome.map(|()| handled)
}

fn run(store: &Store, handled: &mut i64) -> Result<()> {
    let version = TOKENIZER_VERSION.to_string();
    if store.meta("tokenizer_version")?.as_deref() != Some(version.as_str()) {
        // Rows written by other rules cannot be matched by today's queries; start over.
        let tx = store.begin()?;
        tx.reset_fts()?;
        tx.set_meta("tokenizer_version", &version)?;
        tx.commit()?;
    }
    loop {
        let batch = store.pending_fts(BATCH)?;
        if batch.is_empty() {
            return Ok(());
        }
        let tx = store.begin()?;
        for item in &batch {
            let tokens = (!item.deleted).then(|| {
                (
                    index_tokens(item.title.as_deref().unwrap_or("")),
                    index_tokens(&item.text),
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
    }
}

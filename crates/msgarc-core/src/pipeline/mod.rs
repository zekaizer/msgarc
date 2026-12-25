//! The stages that move data through the archive: ingest, then index.

pub mod chunk;
pub mod embed;
pub mod index;
pub mod ingest;

use std::sync::Arc;

use crate::clock::Clock;
use crate::config::Config;
use crate::embed::{Embedder, Pace};
use crate::plugin::ProcessPlugin;
use crate::store::{JobStatus, Store};
use crate::{Error, Result};

pub use crate::store::Stage;
pub use ingest::{IngestOptions, IngestReport};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// The stages to run, in pipeline order whatever order they are named in. Empty means all.
    pub stages: Vec<Stage>,
    /// Ingest only this source.
    pub source: Option<String>,
    pub ingest: IngestOptions,
    pub embed: embed::EmbedOptions,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReport {
    /// One entry per source that was ingested, in configuration order.
    pub ingest: Vec<(String, IngestReport)>,
    /// How many items the index stage handled. None when the stage did not run to its end.
    pub indexed: Option<i64>,
    /// The embed stage's outcome. None when it did not run: embedding is off, or it was not asked for.
    pub embed: Option<std::result::Result<embed::EmbedReport, String>>,
    /// The job was asked to stop before it finished.
    pub cancelled: bool,
}

impl RunReport {
    pub fn failed(&self) -> bool {
        self.cancelled
            || self.ingest.iter().any(|(_, report)| report.error.is_some())
            || matches!(self.embed, Some(Err(_)))
    }
}

/// Opens the archive of `config`, creating its folder when it does not exist yet.
pub fn open_store(config: &Config) -> Result<Store> {
    if let Some(folder) = config.db.parent() {
        std::fs::create_dir_all(folder)
            .map_err(|e| Error::Io(format!("creating {}", folder.display()), e))?;
    }
    Store::open(&config.db)
}

/// Takes the lock file next to the archive, which the daemon holds for as long as it runs. The
/// operating system releases it when the process ends, so a killed daemon leaves no stale lock behind.
pub fn lock_archive(config: &Config) -> Result<std::fs::File> {
    let mut path = config.db.clone().into_os_string();
    path.push(".lock");
    let path = std::path::PathBuf::from(path);
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)
            .map_err(|e| Error::Io(format!("creating {}", folder.display()), e))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| Error::Io(format!("opening {}", path.display()), e))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::InUse(config.db.clone())),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(Error::Io(format!("locking {}", path.display()), e))
        }
    }
}

/// How a stage is run: who asked, whether to stop, and where to report progress.
pub struct Job<'a> {
    /// `cli`, `schedule` or `catchup`, as recorded in `job_runs.trigger`.
    pub trigger: &'a str,
    /// Set to stop the job. Stages check it between records and between batches.
    pub cancel: &'a std::sync::atomic::AtomicBool,
    pub progress: &'a (dyn Fn(Progress) + Sync),
}

/// What a running stage has done so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Ingest { source: String, items: i64 },
    Index { done: i64, total: i64 },
    Embed { done: i64, total: i64 },
}

static NEVER_CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Job<'static> {
    /// A job that a person started from the command line, never cancelled and reporting nothing.
    pub fn cli() -> Job<'static> {
        Job {
            trigger: "cli",
            cancel: &NEVER_CANCELLED,
            progress: &|_| {},
        }
    }
}

impl Job<'_> {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Fails with `Error::Cancelled` once the job is asked to stop.
    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Runs the stages on `store`. A source whose ingest fails does not stop the other sources or the
/// index stage; the failure is in the report and in `job_runs`. A cancelled job stops after the source
/// or batch in progress and skips what is left. The embed stage sends its requests in the slots of
/// `pace`, which the daemon's searches share.
pub fn run_stages(
    store: &Store,
    config: &Config,
    clock: &dyn Clock,
    options: &RunOptions,
    job: &Job<'_>,
    pace: &Arc<Pace>,
) -> Result<RunReport> {
    let wants = |stage: Stage| options.stages.is_empty() || options.stages.contains(&stage);
    if let Some(name) = &options.source {
        match config.sources.iter().find(|source| &source.name == name) {
            None => return Err(Error::Config(format!("there is no source named {name:?}"))),
            Some(source) if !source.enabled => {
                return Err(Error::Config(format!("source {name:?} is disabled")));
            }
            Some(_) => {}
        }
    }
    let mut report = RunReport::default();
    if wants(Stage::Ingest) {
        let selected = config.sources.iter().filter(|source| {
            source.enabled
                && options
                    .source
                    .as_ref()
                    .is_none_or(|name| name == &source.name)
        });
        for source in selected {
            if job.cancelled() {
                report.cancelled = true;
                return Ok(report);
            }
            let outcome = match ProcessPlugin::for_source(config, source) {
                Ok(plugin) if source.cold => crate::cold::ingest(
                    store,
                    &config.data_dir,
                    clock,
                    &source.name,
                    &plugin.cancelled_by(job.cancel),
                    options.ingest,
                    job,
                )?,
                Ok(plugin) => ingest::ingest_source(
                    store,
                    clock,
                    &source.name,
                    &plugin.cancelled_by(job.cancel),
                    options.ingest,
                    job,
                )?,
                // A plugin that cannot start fails its source's run, as one that fails while it runs.
                Err(error) => {
                    let known = store.source(&source.name)?.map(|row| row.id);
                    let run = store.start_job(Stage::Ingest, known, job.trigger, clock.now_ms())?;
                    let error = error.to_string();
                    store.finish_job(run, JobStatus::Failed, 0, 0, Some(&error), clock.now_ms())?;
                    IngestReport {
                        items: 0,
                        warnings: 0,
                        error: Some(error),
                    }
                }
            };
            report.ingest.push((source.name.clone(), outcome));
            // What the plugin kept again of removed items, and what an earlier removal could not
            // have deleted (ADR 0009). What fails again stays on the list.
            if !store.discards()?.is_empty() {
                crate::prune::drain(store, Some(&source.name), &|name| {
                    crate::attachment::discarder_of(config, name, job.cancel)
                })?;
            }
        }
    }
    if wants(Stage::Index) && !job.cancelled() {
        match index::index(store, clock, job) {
            Ok(indexed) => report.indexed = Some(indexed),
            Err(Error::Cancelled) => {}
            Err(error) => return Err(error),
        }
    }
    if wants(Stage::Embed)
        && !job.cancelled()
        && let Some(settings) = &config.embed
    {
        let outcome = Embedder::sharing(settings, pace.clone()).and_then(|embedder| {
            embed::embed(
                store,
                config,
                &embedder,
                clock,
                &jiff::tz::TimeZone::system(),
                options.embed,
                job,
            )
        });
        match outcome {
            Ok(done) => report.embed = Some(Ok(done)),
            Err(Error::Cancelled) => {}
            // Ingest and index keep what they did; the stage failed, and the report says why.
            Err(error) => report.embed = Some(Err(error.to_string())),
        }
    }
    report.cancelled = job.cancelled();
    Ok(report)
}

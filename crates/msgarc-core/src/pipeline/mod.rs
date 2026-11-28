//! The stages that move data through the archive: ingest, then index.

pub mod index;
pub mod ingest;

use crate::clock::Clock;
use crate::config::Config;
use crate::plugin::ProcessPlugin;
use crate::store::Store;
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReport {
    /// One entry per source that was ingested, in configuration order.
    pub ingest: Vec<(String, IngestReport)>,
    /// How many items the index stage handled. None when the stage did not run.
    pub indexed: Option<i64>,
}

impl RunReport {
    pub fn failed(&self) -> bool {
        self.ingest.iter().any(|(_, report)| report.error.is_some())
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

/// Takes the lock file next to the archive. The operating system releases it when the process ends,
/// so a killed run leaves no stale lock behind.
fn lock_archive(config: &Config) -> Result<std::fs::File> {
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

/// Runs the stages in this process. A source whose ingest fails does not stop the other sources or
/// the index stage; the failure is in the report and in `job_runs`.
pub fn run(config: &Config, clock: &dyn Clock, options: &RunOptions) -> Result<RunReport> {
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
    let _lock = lock_archive(config)?;
    let store = open_store(config)?;
    // The lock makes this the only process working on the archive, so a run still marked as running was killed.
    store.fail_interrupted_jobs(clock.now_ms())?;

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
            let plugin = ProcessPlugin::for_source(config, source)?;
            let outcome =
                ingest::ingest_source(&store, clock, &source.name, &plugin, options.ingest)?;
            report.ingest.push((source.name.clone(), outcome));
        }
    }
    if wants(Stage::Index) {
        report.indexed = Some(index::index(&store, clock)?);
    }
    Ok(report)
}

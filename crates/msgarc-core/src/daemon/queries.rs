//! The query operations the daemon answers for the CLI and MCP: scopes, the pool of read connections
//! and the audit lines of queries.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::attachment::{self, AttachmentError, Selector};
use crate::clock::Clock;
use crate::cold::{self, Texts};
use crate::config::Config;
use crate::control::{ErrorBody, Via};
use crate::platform::FileId;
use crate::plugin::{PluginTexts, ProcessPlugin};
use crate::query::{Allow, Archive, ColdFiles, QueryError, Tool};
use crate::search::semantic::SemanticService;
use crate::store::Store;
use crate::{Error, Result};

use super::log::Log;

/// The read connections of the query operations. Each query takes one; at most `READERS` run at once
/// and the others wait.
struct Readers {
    db: std::path::PathBuf,
    /// By file: the archive and the index files of the cold sources.
    idle: Mutex<std::collections::HashMap<std::path::PathBuf, Vec<Pooled>>>,
    permits: Arc<tokio::sync::Semaphore>,
}

const READERS: usize = 4;

/// An idle connection with the identity of the file it opened.
type Pooled = (Store, Option<FileId>);

impl Readers {
    fn new(db: std::path::PathBuf) -> Readers {
        Readers {
            db,
            idle: Mutex::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(READERS)),
        }
    }

    /// Runs `work` on a read connection to `file`, which goes back to the idle ones.
    fn on<T>(&self, file: &std::path::Path, work: impl FnOnce(&Store) -> T) -> Result<T> {
        // A connection reads the file it opened also after that file is deleted, or another took its
        // path. Such connections close on every path, also one that is not asked for again, as that
        // of an index file built again under another number.
        let current = crate::platform::file_id(file).ok();
        let pooled = {
            let mut idle = self.idle.lock().expect("the reader lock is not poisoned");
            idle.retain(|path, kept| {
                let now = if path == file {
                    current
                } else {
                    crate::platform::file_id(path).ok()
                };
                kept.retain(|(_, opened)| now.is_some() && *opened == now);
                !kept.is_empty()
            });
            idle.get_mut(file).and_then(Vec::pop)
        };
        let (store, opened) = match pooled {
            Some(pooled) => pooled,
            // The identity is taken before the open: a file that takes the path in between costs
            // another open later, not a stale answer.
            None => (Store::open_read(file)?, current),
        };
        let out = work(&store);
        self.idle
            .lock()
            .expect("the reader lock is not poisoned")
            .entry(file.to_path_buf())
            .or_default()
            .push((store, opened));
        Ok(out)
    }

    /// Runs `work` on a read connection, off the runtime thread.
    async fn with<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Store) -> T + Send + 'static,
    ) -> Result<T> {
        // The permit moves into the work: a caller that stops waiting does not free it early.
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .expect("never closed");
        let readers = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            readers.on(&readers.db, |store| work(store))
        })
        .await
        .map_err(|e| Error::Io("running a query".to_string(), std::io::Error::other(e)))?
    }
}

/// The index files of the cold sources for one query, which holds a permit already.
struct Files<'a> {
    readers: &'a Readers,
    config: &'a Config,
    /// The texts the plugins were asked for.
    asked: Arc<AtomicUsize>,
    /// The daemon's stop, which ends the plugins.
    stop: &'a Arc<AtomicBool>,
    /// `daemon.log`, which names an index file that the query could not read.
    log: &'a Log,
    /// The index files that `log` named for this query.
    reported: RefCell<HashSet<i64>>,
}

/// How long the plugin of a cold source may take for the texts of one query.
const TEXTS_LIMIT: Duration = Duration::from_secs(10);

impl ColdFiles for Files<'_> {
    fn with(&self, number: i64, work: &mut dyn FnMut(&Store)) -> Result<()> {
        let file = cold::file(&self.config.data_dir, number);
        self.readers.on(&file, |store| work(store))
    }

    fn unreadable(&self, number: i64, error: &Error) {
        if self.reported.borrow_mut().insert(number) {
            let file = cold::file(&self.config.data_dir, number);
            self.log.line(&format!(
                "the index file {} is left out of a query: {error}",
                file.display()
            ));
        }
    }

    fn texts(&self, name: &str) -> Result<Box<dyn Texts>> {
        let source = self.config.sources.iter().find(|s| s.name == name);
        let plugin = source
            .map(|source| ProcessPlugin::for_source(self.config, source))
            .transpose()?
            .map(|plugin| plugin.cancelled_by_shared(self.stop.clone()));
        Ok(Box::new(Counted {
            // Without its block in the configuration a source has no plugin to ask.
            texts: plugin.map(|plugin| plugin.texts(TEXTS_LIMIT)),
            asked: self.asked.clone(),
        }))
    }
}

struct Counted {
    texts: Option<PluginTexts<'static>>,
    asked: Arc<AtomicUsize>,
}

impl Texts for Counted {
    fn text(&mut self, reference: &str) -> Option<String> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.texts.as_mut()?.text(reference)
    }
}

/// Refused requests logged per minute at most; a flood of them must not fill the disk.
const REFUSALS_PER_MINUTE: u32 = 60;

/// Decides which refused requests get an audit line.
#[derive(Default)]
struct Throttle {
    window_start: i64,
    logged: u32,
    suppressed: u64,
}

impl Throttle {
    /// None when the refusal at `now_ms` is not logged; otherwise how many refusals of the previous
    /// window were not logged.
    fn admit(&mut self, now_ms: i64) -> Option<u64> {
        let elapsed = now_ms - self.window_start;
        if !(0..60_000).contains(&elapsed) {
            let dropped = std::mem::take(&mut self.suppressed);
            *self = Throttle {
                window_start: now_ms,
                logged: 1,
                suppressed: 0,
            };
            return Some(dropped);
        }
        if self.logged < REFUSALS_PER_MINUTE {
            self.logged += 1;
            Some(0)
        } else {
            self.suppressed += 1;
            None
        }
    }
}

/// Answers the query operations for every access path.
pub(super) struct Queries {
    config: Arc<Config>,
    readers: Arc<Readers>,
    log: Arc<Log>,
    /// `audit.log` (R27): one line per query and per refused HTTP request, without item bodies.
    pub(super) audit: Arc<Log>,
    clock: Arc<dyn Clock + Send + Sync>,
    refusals: Mutex<Throttle>,
    semantic: Option<Arc<SemanticService>>,
    /// The daemon's stop: the plugins that queries start end with it, as those of jobs do.
    stop: Arc<AtomicBool>,
}

impl Queries {
    pub(super) fn new(
        config: Arc<Config>,
        log: Arc<Log>,
        audit: Arc<Log>,
        clock: Arc<dyn Clock + Send + Sync>,
        semantic: Option<Arc<SemanticService>>,
        stop: Arc<AtomicBool>,
    ) -> Queries {
        Queries {
            readers: Arc::new(Readers::new(config.db.clone())),
            config,
            log,
            audit,
            clock,
            refusals: Mutex::new(Throttle::default()),
            semantic,
            stop,
        }
    }

    /// The scope a request gets: its own when it names one, everything for the CLI, and the default
    /// scope of stdio MCP, which allows no restriction when the configuration names none.
    fn resolve(
        &self,
        via: Via,
        scope: Option<&str>,
    ) -> std::result::Result<(String, Allow, bool), ErrorBody> {
        let named = |name: &str| {
            self.config
                .mcp
                .scopes
                .iter()
                .find(|scope| scope.name == name)
                .map(|scope| (scope.name.clone(), Allow::of(scope), scope.show_addresses))
                .ok_or_else(|| ErrorBody {
                    code: "unknown_scope".to_string(),
                    message: format!("there is no scope named {name:?} in the configuration"),
                })
        };
        match (scope, via) {
            (Some(name), _) => named(name),
            (None, Via::Cli) => Ok(("(unrestricted)".to_string(), Allow::All, true)),
            (None, _) => match &self.config.mcp.stdio_default_scope {
                Some(name) => named(name),
                None => Ok((
                    "(default)".to_string(),
                    Allow::Restrictions(Vec::new()),
                    false,
                )),
            },
        }
    }

    pub(super) async fn answer(
        &self,
        via: Via,
        scope: Option<&str>,
        tool: Tool,
        args: serde_json::Value,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        // The query text is personal data; it is logged only when the configuration asks.
        let query = match (&args, tool) {
            (serde_json::Value::Object(args), Tool::Search) if self.config.audit.log_queries => {
                args.get("query").map(|query| format!(" query={query}"))
            }
            _ => None,
        }
        .unwrap_or_default();
        let audit = |name: &str, outcome: &str| {
            self.audit.line(&format!(
                "via={} scope={name} tool={} {outcome}{query}",
                via.as_str(),
                tool.as_str()
            ));
        };
        let (name, allow, addresses) = match self.resolve(via, scope) {
            Ok(resolved) => resolved,
            Err(error) => {
                // A name that no scope has may hold any character; quoted, it stays on its line.
                audit(
                    &scope.map_or("?".to_string(), |name| format!("{name:?}")),
                    &format!("error={}", error.code),
                );
                return Err(error);
            }
        };
        let sources = self.config.clone();
        let semantic = self.semantic.clone();
        let readers = self.readers.clone();
        let stop = self.stop.clone();
        let log = self.log.clone();
        let tz = self.clock.time_zone();
        let asked = Arc::new(AtomicUsize::new(0));
        let read = asked.clone();
        let outcome = self
            .readers
            .with(move |store| {
                let files = Files {
                    readers: &readers,
                    config: &sources,
                    asked,
                    stop: &stop,
                    log: &log,
                    reported: RefCell::default(),
                };
                // Before the call opens its read transaction.
                let searching = semantic.as_deref().map(SemanticService::searching);
                let archive = Archive {
                    store,
                    sources: &sources.sources,
                    tz,
                    semantic: searching
                        .as_ref()
                        .map(|s| s as &dyn crate::query::SemanticSource),
                    addresses,
                    cold: Some(&files),
                };
                archive.call(&allow, tool, args)
            })
            .await;
        self.log_fallback();
        let error = |code: &str, message: String| ErrorBody {
            code: code.to_string(),
            message,
        };
        let result = match outcome {
            Ok(Ok((result, count))) => {
                let read = match read.load(Ordering::Relaxed) {
                    0 => String::new(),
                    texts => format!(" read={texts}"),
                };
                audit(&name, &format!("results={count}{read}"));
                return Ok(result);
            }
            Ok(Err(QueryError::BadArgument(message))) => error("bad_argument", message),
            Ok(Err(QueryError::NotFound(message))) => error("not_found", message),
            Ok(Err(failure @ QueryError::Archive(_))) => {
                if let QueryError::Archive(detail) = &failure {
                    self.log
                        .line(&format!("query {} failed: {detail}", tool.as_str()));
                }
                error("failed", failure.to_string())
            }
            Err(detail) => {
                self.log
                    .line(&format!("query {} failed: {detail}", tool.as_str()));
                error("failed", QueryError::Archive(detail).to_string())
            }
        };
        audit(&name, &format!("error={}", result.code));
        Err(result)
    }
}

impl Queries {
    /// Logs why semantic search answered with keyword results only, once for a reason that repeats.
    fn log_fallback(&self) {
        if let Some(why) = self
            .semantic
            .as_deref()
            .and_then(SemanticService::unlogged_fallback)
        {
            self.log.line(&format!(
                "semantic search answered with keyword results: {why}"
            ));
        }
    }

    /// The three rankings on every question of `list`, in its scope, and the index's agreement with an
    /// exact scan on the questions' query vectors.
    pub(super) async fn evaluate(
        &self,
        list: Vec<crate::query::EvalQuery>,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        let mut scoped = Vec::new();
        for query in list {
            let (_, allow, _) = self.resolve(Via::Cli, query.scope.as_deref())?;
            scoped.push((query, allow));
        }
        let config = self.config.clone();
        let semantic = self.semantic.clone();
        let tz = self.clock.time_zone();
        let count = scoped.len();
        let outcome = self
            .readers
            .with(
                move |store| -> std::result::Result<serde_json::Value, String> {
                    // Before the questions open their read transactions.
                    let searching = semantic.as_deref().map(SemanticService::searching);
                    let archive = Archive {
                        store,
                        sources: &config.sources,
                        tz,
                        semantic: searching
                            .as_ref()
                            .map(|s| s as &dyn crate::query::SemanticSource),
                        // An evaluation scores rankings and returns no line.
                        addresses: false,
                        cold: None,
                    };
                    let mut questions = Vec::new();
                    let mut skipped = Vec::new();
                    let mut agreements = Vec::new();
                    for (query, allow) in &scoped {
                        match archive.evaluate(allow, query).map_err(|e| e.to_string())? {
                            Some(scores) => questions.push(serde_json::json!({
                                "id": query.id, "type": query.kind, "scores": scores,
                            })),
                            None => skipped.push(query.id.clone()),
                        }
                        if let Some(searching) = &searching
                            && let Some(text) = query.search.query.as_deref()
                            && let Ok((vector, index)) =
                                crate::query::SemanticSource::prepare(searching, store, text)
                        {
                            agreements.push(
                                crate::search::vector::agreement(store, &index, &vector)
                                    .map_err(|e| e.to_string())?,
                            );
                        }
                    }
                    let agreement = (!agreements.is_empty())
                        .then(|| agreements.iter().sum::<f64>() / agreements.len() as f64);
                    Ok(serde_json::json!({
                        "questions": questions,
                        "skipped": skipped,
                        "index": {"queries": agreements.len(), "agreement": agreement},
                    }))
                },
            )
            .await;
        self.log_fallback();
        let failed = |message: String| ErrorBody {
            code: "failed".to_string(),
            message,
        };
        match outcome {
            Ok(Ok(result)) => {
                self.audit.line(&format!(
                    "via=cli scope=(per question) tool=eval results={count}"
                ));
                Ok(result)
            }
            Ok(Err(message)) => Err(failed(message)),
            Err(error) => Err(failed(error.to_string())),
        }
    }
}

impl Queries {
    /// Runs `work` on the file that holds what `selector` selects: the archive, or the index of the
    /// cold source that it names or whose ids it holds.
    async fn selected<T: Send + 'static>(
        &self,
        selector: Selector,
        work: impl FnOnce(&Store, &Selector) -> attachment::Result<T> + Send + 'static,
    ) -> attachment::Result<T> {
        let readers = self.readers.clone();
        let data_dir = self.config.data_dir.clone();
        self.readers
            .with(move |store| match cold::selected(store, &selector)? {
                None => work(store, &selector),
                Some((number, name)) => readers.on(&cold::file(&data_dir, number), |store| {
                    store.check_cold(number, &name)?;
                    work(store, &selector)
                })?,
            })
            .await?
    }

    /// Answers the attachment commands of the CLI. Reading an original starts its plugin, off the
    /// runtime thread and outside the job queue: it writes nothing to the archive.
    pub(super) async fn attachments(
        &self,
        command: crate::control::AttachmentCommand,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        use crate::control::AttachmentCommand;

        let tool = command.tool();
        let config = self.config.clone();
        let blocking = |error: tokio::task::JoinError| {
            AttachmentError::Failed(Error::Io(
                "reading an original".to_string(),
                std::io::Error::other(error),
            ))
        };
        let tz = self.clock.time_zone();
        let stop = self.stop.clone();
        let outcome: attachment::Result<(serde_json::Value, usize)> = async {
            match command {
                AttachmentCommand::Find {
                    selector,
                    filter,
                    limit,
                } => {
                    let rows = self
                        .selected(selector, move |store, selector| {
                            attachment::find(store, &tz, selector, &filter, false, limit as usize)
                        })
                        .await?;
                    Ok((serde_json::json!({"attachments": rows}), rows.len()))
                }
                AttachmentCommand::Get { item, pos, dir } => {
                    let dir = std::path::PathBuf::from(dir);
                    if !dir.is_absolute() {
                        return Err(AttachmentError::BadArgument(
                            "the folder to write to must be an absolute path".to_string(),
                        ));
                    }
                    let selector = attachment::Selector {
                        item: vec![item],
                        ..Default::default()
                    };
                    let original = self
                        .selected(selector, move |store, _| {
                            attachment::original(store, item, pos)
                        })
                        .await?;
                    let (path, size) = tokio::task::spawn_blocking(move || {
                        let plugin = attachment::plugin_of(&config, &original.source, &stop)?;
                        attachment::export(&plugin, &original, &dir)
                    })
                    .await
                    .map_err(blocking)??;
                    Ok((serde_json::json!({"path": path, "size": size}), 1))
                }
                AttachmentCommand::Check { selector } => {
                    let list = self
                        .selected(selector, move |store, selector| {
                            attachment::originals(store, &tz, selector)
                        })
                        .await?;
                    let report = tokio::task::spawn_blocking(move || {
                        attachment::check(&list, &|source| {
                            attachment::plugin_of(&config, source, &stop)
                        })
                    })
                    .await
                    .map_err(blocking)?;
                    let ok = report.ok;
                    Ok((
                        serde_json::to_value(report).expect("a report serializes"),
                        ok,
                    ))
                }
            }
        }
        .await;
        let audit = |outcome: &str| {
            self.audit.line(&format!(
                "via=cli scope=(unrestricted) tool={tool} {outcome}"
            ));
        };
        match outcome {
            Ok((result, count)) => {
                audit(&format!("results={count}"));
                Ok(result)
            }
            Err(error) => {
                if let AttachmentError::Failed(detail) = &error {
                    self.log.line(&format!("{tool} failed: {detail}"));
                }
                audit(&format!("error={}", error.code()));
                Err(ErrorBody {
                    code: error.code().to_string(),
                    message: error.to_string(),
                })
            }
        }
    }
}

impl Queries {
    /// The attachments of the selected items by group (ADR 0009).
    pub(super) async fn usage(
        &self,
        selector: crate::attachment::Selector,
        by: crate::prune::By,
        limit: u32,
    ) -> std::result::Result<serde_json::Value, ErrorBody> {
        let tz = self.clock.time_zone();
        let outcome = self
            .selected(selector, move |store, selector| {
                crate::prune::usage(store, &tz, selector, by, limit as usize)
            })
            .await;
        let audit = |outcome: &str| {
            self.audit.line(&format!(
                "via=cli scope=(unrestricted) tool=usage {outcome}"
            ));
        };
        match outcome {
            Ok(usage) => {
                audit(&format!("results={}", usage.rows.len()));
                Ok(serde_json::to_value(usage).expect("usage serializes"))
            }
            Err(error) => {
                if let crate::attachment::AttachmentError::Failed(detail) = &error {
                    self.log.line(&format!("usage failed: {detail}"));
                }
                audit(&format!("error={}", error.code()));
                Err(ErrorBody {
                    code: error.code().to_string(),
                    message: error.to_string(),
                })
            }
        }
    }
}

impl crate::mcp::Backend for Queries {
    fn call(
        &self,
        caller: crate::mcp::Caller,
        tool: Tool,
        args: serde_json::Value,
    ) -> crate::mcp::BoxFuture<'_, std::result::Result<serde_json::Value, String>> {
        Box::pin(async move {
            self.answer(caller.via, caller.scope.as_deref(), tool, args)
                .await
                .map_err(|error| error.message)
        })
    }

    fn refused(&self, reason: &str, peer: std::net::SocketAddr) {
        let admitted = self
            .refusals
            .lock()
            .expect("the throttle lock is not poisoned")
            .admit(self.clock.now_ms());
        let Some(dropped) = admitted else { return };
        let dropped = if dropped > 0 {
            format!(" unlogged_before={dropped}")
        } else {
            String::new()
        };
        self.audit.line(&format!(
            "via=http refused=\"{reason}\" peer={peer}{dropped}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_shows_its_times_in_the_time_zone_of_the_clock() {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(Config {
            file: None,
            data_dir: dir.path().join("data"),
            db: dir.path().join("data").join("archive.db"),
            sources: vec![crate::config::tests::source("mail", &[])],
            schedules: vec![],
            mcp: Default::default(),
            audit: Default::default(),
            embed: None,
            chunk: Default::default(),
        });
        let store = crate::pipeline::open_store(&config).unwrap();
        let source = store.create_source("mail", "email", "fake", 0).unwrap().id;
        let at: jiff::Timestamp = "2026-11-30T20:00:00Z".parse().unwrap();
        let item = crate::store::NewItem {
            src_item_id: "m1".to_string(),
            reference: None,
            container_id: "thread-1".to_string(),
            container_aliases: vec![],
            container_name: None,
            sender_id: None,
            sender_name: "Kim Minsu".to_string(),
            ts_ms: at.as_millisecond(),
            seq: None,
            title: None,
            text: "the plan".to_string(),
            reply_to: None,
            attachments: vec![],
            extra: None,
            recipients: vec![],
            folder: None,
            restriction_mask: 0,
            category: None,
            edited_ms: None,
            reactions: None,
        };
        let tx = store.begin().unwrap();
        tx.upsert_item(source, &item, 0, false).unwrap();
        tx.commit().unwrap();
        drop(store);
        let clock = Arc::new(crate::clock::ManualClock::at(at));
        // An offset that no system zone of a test machine is likely to have.
        let kathmandu = jiff::tz::Offset::from_seconds(5 * 3600 + 45 * 60).unwrap();
        clock.set_zone(jiff::tz::TimeZone::fixed(kathmandu));
        let queries = Queries::new(
            config.clone(),
            Arc::new(Log::open(&config).unwrap()),
            Arc::new(Log::open_file(&config, "audit.log").unwrap()),
            clock,
            None,
            Arc::new(AtomicBool::new(false)),
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let answer = runtime
            .block_on(queries.answer(Via::Cli, None, Tool::Sources, serde_json::json!({})))
            .unwrap();
        assert_eq!(
            answer["sources"][0]["ts_start"], "2026-12-01T01:45:00+05:45",
            "{answer}"
        );
    }

    #[test]
    fn an_index_file_a_query_cannot_read_is_named_in_daemon_log_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            file: None,
            data_dir: dir.path().join("data"),
            db: dir.path().join("data").join("archive.db"),
            sources: vec![],
            schedules: vec![],
            mcp: Default::default(),
            audit: Default::default(),
            embed: None,
            chunk: Default::default(),
        };
        let log = Log::open(&config).unwrap();
        let readers = Readers::new(config.db.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let files = Files {
            readers: &readers,
            config: &config,
            asked: Arc::new(AtomicUsize::new(0)),
            stop: &stop,
            log: &log,
            reported: RefCell::default(),
        };
        let broken = Error::Io(
            "reading the index file".to_string(),
            std::io::Error::other("file is not a database"),
        );

        files.unreadable(1, &broken);
        files.unreadable(1, &broken);
        files.unreadable(2, &broken);

        let logged =
            std::fs::read_to_string(config.data_dir.join("logs").join("daemon.log")).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2, "{logged}");
        for (line, number) in lines.iter().zip([1, 2]) {
            let file = cold::file(&config.data_dir, number);
            assert!(line.contains(&file.display().to_string()), "{line}");
            assert!(line.contains("file is not a database"), "{line}");
        }
    }

    #[test]
    fn the_cli_commands_on_a_cold_source_refuse_an_index_file_of_another_source() {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(Config {
            file: None,
            data_dir: dir.path().join("data"),
            db: dir.path().join("data").join("archive.db"),
            sources: vec![],
            schedules: vec![],
            mcp: Default::default(),
            audit: Default::default(),
            embed: None,
            chunk: Default::default(),
        });
        let archive = crate::pipeline::open_store(&config).unwrap();
        let source = archive
            .create_source("cold-a", "email", "fake", 0)
            .unwrap()
            .id;
        assert_eq!(archive.make_cold(source).unwrap(), 1);
        drop(archive);
        // As an archive restored from a backup older than its cold sources.
        let path = cold::file(&config.data_dir, 1);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let index = Store::open_cold(&path, 1).unwrap();
        index.create_source("cold-b", "email", "fake", 0).unwrap();
        drop(index);
        let queries = Queries::new(
            config.clone(),
            Arc::new(Log::open(&config).unwrap()),
            Arc::new(Log::open_file(&config, "audit.log").unwrap()),
            Arc::new(crate::clock::ManualClock::at(jiff::Timestamp::UNIX_EPOCH)),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let selector = || attachment::Selector {
            source: vec!["cold-a".to_string()],
            ..Default::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let usage = runtime.block_on(queries.usage(selector(), crate::prune::By::Source, 10));
        let find = runtime.block_on(
            queries.attachments(crate::control::AttachmentCommand::Find {
                selector: selector(),
                filter: Default::default(),
                limit: 10,
            }),
        );

        for refused in [usage.map(|_| ()), find.map(|_| ())] {
            let error = refused.unwrap_err();
            assert_eq!(error.code, "failed", "{}", error.message);
            assert!(error.message.contains("\"cold-b\""), "{}", error.message);
        }
    }

    #[test]
    fn the_pooled_connections_of_a_deleted_file_close_at_the_next_use_of_any_file() {
        let dir = tempfile::tempdir().unwrap();
        let build = |path: &std::path::Path| {
            let writer = Store::open_cold(path, 1).unwrap();
            let tx = writer.begin().unwrap();
            tx.set_meta("built", "yes").unwrap();
            tx.commit().unwrap();
        };
        let (deleted, other) = (dir.path().join("1.db"), dir.path().join("2.db"));
        build(&deleted);
        build(&other);
        let readers = Readers::new(dir.path().join("archive.db"));
        readers.on(&deleted, |_| ()).unwrap();
        let removed = std::fs::remove_file(&deleted);
        if !crate::platform::testing::OPEN_DATABASES_CAN_BE_REMOVED {
            assert!(removed.is_err(), "the pooled connection keeps the file");
            return;
        }
        removed.unwrap();

        // As an index file built again under another number: its old path is not asked for again.
        readers.on(&other, |_| ()).unwrap();
        let idle = readers.idle.lock().unwrap();
        assert!(
            !idle.contains_key(&deleted),
            "{:?}",
            idle.keys().collect::<Vec<_>>()
        );
        assert_eq!(idle[&other].len(), 1);
    }

    #[test]
    fn a_pooled_connection_is_not_served_once_its_file_is_deleted_or_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.db");
        let build = |value: &str| {
            let writer = Store::open_cold(&path, 1).unwrap();
            let tx = writer.begin().unwrap();
            tx.set_meta("built", value).unwrap();
            tx.commit().unwrap();
        };
        let built = |store: &Store| store.meta("built").unwrap();
        build("first");
        let readers = Readers::new(dir.path().join("archive.db"));
        assert_eq!(readers.on(&path, built).unwrap().as_deref(), Some("first"));

        let removed = std::fs::remove_file(&path);
        if !crate::platform::testing::OPEN_DATABASES_CAN_BE_REMOVED {
            assert!(removed.is_err(), "the pooled connection keeps the file");
            assert_eq!(readers.on(&path, built).unwrap().as_deref(), Some("first"));
            return;
        }
        removed.unwrap();
        for suffix in ["-wal", "-shm"] {
            let mut name = path.clone().into_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }
        assert!(readers.on(&path, built).is_err(), "the file is gone");
        build("second");
        assert_eq!(readers.on(&path, built).unwrap().as_deref(), Some("second"));
    }

    #[test]
    fn refusals_are_logged_up_to_a_limit_per_minute_and_the_rest_are_counted() {
        let mut throttle = Throttle::default();
        let start = 1_000_000;
        for n in 0..REFUSALS_PER_MINUTE {
            assert_eq!(throttle.admit(start + i64::from(n)), Some(0), "{n}");
        }
        assert_eq!(throttle.admit(start + 100), None);
        assert_eq!(throttle.admit(start + 59_999), None);
        assert_eq!(
            throttle.admit(start + 60_000),
            Some(2),
            "the next window reports what was dropped"
        );
        assert_eq!(throttle.admit(start + 60_001), Some(0));
        assert_eq!(
            throttle.admit(start - 5_000),
            Some(0),
            "a clock set back starts a new window"
        );
    }
}

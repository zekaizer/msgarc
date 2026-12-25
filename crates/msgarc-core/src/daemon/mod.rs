//! The daemon (`docs/design/daemon.md`): one per user, the only process that writes the archive.
//!
//! Threads: the job runner owns the write connection and runs one job at a time. A tokio runtime on
//! the calling thread serves the control channel and runs the scheduler.

mod http;
mod jobs;
mod log;
mod queries;
mod schedule;
mod server;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::clock::Clock;
use crate::config::Config;
use crate::embed::{Embedder, Pace};
use crate::pipeline;
use crate::platform::control::{self, ListenError};
use crate::search::semantic::SemanticService;
use crate::{Error, Result};

use jobs::{Shared, run_jobs};
use log::Log;
use queries::Queries;

/// Runs the daemon at the address of `MSGARC_CONTROL` or the default one, until a `stop` request or,
/// on Unix, SIGTERM or SIGINT. Returns when the job in progress has stopped at its last commit and
/// the open connections have ended, or three seconds after the stop; a job still running then keeps
/// the archive locked until it stops. A job runner that ends without a stop request, by a panic
/// outside a job, stops the daemon the same way, and the daemon returns an error.
pub fn run(config: Config, clock: Arc<dyn Clock + Send + Sync>) -> Result<()> {
    crate::platform::restrict_new_files();
    run_at(config, clock, control::address(), true)
}

/// `run` at `address`. Without `owns_process` only a `stop` request ends it and its panics are not
/// logged, so that a daemon inside a test process leaves the process's signal handling and panic
/// hook alone.
pub fn run_at(
    config: Config,
    clock: Arc<dyn Clock + Send + Sync>,
    address: control::Address,
    owns_process: bool,
) -> Result<()> {
    let log = Arc::new(Log::open(&config)?);
    if owns_process {
        std::panic::set_hook(panic_hook(log.clone(), std::panic::take_hook()));
    }
    let result = serve_until_stopped(config, clock, log.clone(), address, owns_process);
    if let Err(error) = &result {
        // `msgarc start` shows this line when the detached daemon exits before it answers.
        log.line(&format!("daemon failed: {error}"));
    }
    result
}

fn serve_until_stopped(
    config: Config,
    clock: Arc<dyn Clock + Send + Sync>,
    log: Arc<Log>,
    address: control::Address,
    signals: bool,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Io("starting the runtime".to_string(), e))?;
    // The control address first: a second `msgarc daemon` is told that one is already running.
    let mut listener =
        runtime
            .block_on(control::listen(&address))
            .map_err(|error| match error {
                ListenError::AlreadyRunning => {
                    Error::Config(format!("a daemon is already running at {address}"))
                }
                ListenError::Other(message) => Error::Config(message),
            })?;
    // Before the archive lock: a lock that another user holds and can change is refused as such.
    for warning in check_permissions(&config)? {
        log.line(&format!("warning: {warning}"));
    }
    let archive = pipeline::lock_archive(&config)?;
    let store = open_archive(&config, &log)?;
    // Runs that a killed process left in `running`.
    let interrupted = store.fail_running_jobs(clock.now_ms(), "interrupted")?;

    let schedule = schedule::register(&store, &config, clock.as_ref(), &log)?;

    log.line(&format!(
        "daemon started: pid={} control={address} archive={} interrupted_runs={interrupted}",
        std::process::id(),
        config.db.display()
    ));

    let http_listener = match &config.mcp.http {
        None => None,
        Some(http) => {
            let listener = runtime
                .block_on(tokio::net::TcpListener::bind(http.bind))
                .map_err(|e| Error::Io(format!("listening on mcp.http.bind {}", http.bind), e))?;
            let bound = listener
                .local_addr()
                .map_err(|e| Error::Io("reading the HTTP address".to_string(), e))?;
            let warning = (!bound.ip().is_loopback()).then(|| {
                format!(
                    "MCP over HTTP listens on {bound}, beyond loopback: tokens and answers cross the network in plaintext"
                )
            });
            log.line(&format!("mcp http listening on {bound}"));
            if let Some(warning) = &warning {
                log.line(&format!("warning: {warning}"));
            }
            Some((
                listener,
                crate::control::HttpLine {
                    address: bound.to_string(),
                    warning,
                },
            ))
        }
    };

    // One for the daemon: the embed stage and the searches together keep to `requests_per_minute`.
    let pace = Arc::new(Pace::new(
        config
            .embed
            .as_ref()
            .map_or(0, |settings| settings.requests_per_minute),
    ));
    let semantic = match &config.embed {
        None => None,
        Some(settings) => {
            if settings.base_url.starts_with("http://")
                && !crate::embed::is_loopback(&settings.base_url)
            {
                log.line(&format!(
                    "warning: the embedding endpoint {} is plaintext HTTP beyond loopback: chunks and queries cross the network unencrypted",
                    settings.base_url
                ));
            }
            Some(Arc::new(SemanticService::new(Embedder::sharing(
                settings,
                pace.clone(),
            )?)))
        }
    };
    let shared = Arc::new(Shared::new(
        schedule,
        http_listener.as_ref().map(|(_, line)| line.clone()),
        semantic.clone(),
    ));
    let config = Arc::new(config);
    // Dropped without a value when the runner ends, by its return or by a panic.
    let (stopped, mut runner_stopped) = tokio::sync::oneshot::channel::<()>();
    let runner = {
        let (shared, config, clock, log) =
            (shared.clone(), config.clone(), clock.clone(), log.clone());
        std::thread::Builder::new()
            .name("job runner".to_string())
            .spawn(move || {
                run_jobs(&shared, &store, &config, clock.as_ref(), &log, &pace);
                // The writer holds the archive lock until its connection is closed, also when the
                // daemon stopped waiting for it.
                drop(store);
                drop(archive);
                drop(stopped);
            })
            .map_err(|e| Error::Io("starting the job runner".to_string(), e))?
    };

    let queries = Arc::new(Queries::new(
        config.clone(),
        log.clone(),
        Arc::new(Log::open_file(&config, "audit.log")?),
        clock.clone(),
        semantic.clone(),
        shared.cancel.clone(),
    ));
    let stop = Arc::new(Notify::new());
    let http_stop = Arc::new(Notify::new());
    let mut connections = tokio::task::JoinSet::new();
    let (deadline, ended, runner_failed) = runtime.block_on(async {
        let http_server = http_listener.map(|(listener, _)| {
            let http = config
                .mcp
                .http
                .as_ref()
                .expect("bound because it is configured");
            let backend: Arc<dyn crate::mcp::Backend> = queries.clone();
            let router = crate::mcp::http_router(backend.clone(), http, &config.mcp.scopes);
            let http_stop = http_stop.clone();
            tokio::spawn(http::serve(
                listener,
                router,
                backend,
                log.clone(),
                http::HEADER_READ_TIMEOUT,
                http::MAX_CONNECTIONS,
                async move { http_stop.notified().await },
            ))
        });
        let scheduler = tokio::spawn(schedule::schedule_loop(
            shared.clone(),
            config.clone(),
            clock.clone(),
            log.clone(),
        ));
        let server = async {
            loop {
                match listener.accept().await {
                    Ok(connection) => {
                        connections.spawn(server::serve(
                            connection,
                            shared.clone(),
                            config.clone(),
                            clock.clone(),
                            stop.clone(),
                            log.clone(),
                            queries.clone(),
                        ));
                        // Forget the connections that are done, so that the set does not grow.
                        while connections.try_join_next().is_some() {}
                    }
                    Err(error) => accept_failed(&error, "a control connection", &log).await,
                }
            }
        };
        let runner_failed = tokio::select! {
            () = server => false,
            () = stop.notified() => {
                log.line("stop requested");
                false
            }
            () = signalled(signals) => {
                log.line("stop signal received");
                false
            }
            // The runner returns only after `shared.stop` below, so it panicked.
            _ = &mut runner_stopped => true,
        };
        scheduler.abort();

        shared.stop();
        // The runtime keeps running meanwhile, so that waiting clients get the end of their job.
        http_stop.notify_one();
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        let ended = wind_down(
            tokio::time::sleep_until(deadline),
            async {
                if !runner_failed {
                    let _ = runner_stopped.await;
                }
            },
            &mut connections,
            http_server,
        )
        .await;
        (deadline.into_std(), ended, runner_failed)
    });
    listener.close();
    drop(connections);
    // Queries and reads of originals run off the runtime thread; dropping the runtime would wait
    // for them without end.
    runtime.shutdown_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
    if runner_failed {
        // A service manager starts the daemon again after it exits with an error.
        let reason = match runner.join().err().as_deref().and_then(panic_message) {
            Some(message) => format!("it panicked: {message}"),
            None => "it panicked".to_string(),
        };
        return Err(Error::Io(
            "the job runner ended without a stop request".to_string(),
            std::io::Error::other(reason),
        ));
    }
    if ended {
        let _ = runner.join();
    } else {
        log.line(&format!(
            "the job runner, a connection or a query was still running {} seconds after the stop",
            STOP_WAIT.as_secs()
        ));
    }
    log.line("daemon stopped");
    Ok(())
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// A panic hook that writes the thread, the place in the source and the message of a panic to
/// `log`, then hands the panic to `previous`.
fn panic_hook(log: Arc<Log>, previous: PanicHook) -> PanicHook {
    Box::new(move |info| {
        let thread = std::thread::current();
        let mut line = format!("thread '{}' panicked", thread.name().unwrap_or("<unnamed>"));
        if let Some(place) = info.location() {
            line.push_str(&format!(" at {place}"));
        }
        if let Some(message) = info.payload_as_str() {
            line.push_str(&format!(": {message}"));
        }
        log.line(&line);
        previous(info);
    })
}

/// The message of a panic, when it is text.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
}

/// How long a stopping daemon waits for the runner, the open connections and the queries.
const STOP_WAIT: Duration = Duration::from_secs(3);

/// Waits for the runner to stop, then for the open connections and the HTTP server to end, until
/// `deadline` completes. Returns whether everything ended before it.
async fn wind_down(
    deadline: impl Future<Output = ()>,
    runner: impl Future<Output = ()>,
    connections: &mut tokio::task::JoinSet<()>,
    http_server: Option<tokio::task::JoinHandle<()>>,
) -> bool {
    tokio::select! {
        biased;
        () = async {
            runner.await;
            while connections.join_next().await.is_some() {}
            if let Some(http_server) = http_server {
                let _ = http_server.await;
            }
        } => true,
        () = deadline => false,
    }
}

/// Opens the archive and brings it and the index file of every cold source to the schema of this
/// build, as their writers do. An index file that fails is logged and left as it is.
fn open_archive(config: &Config, log: &Log) -> Result<crate::store::Store> {
    let store = pipeline::open_store(config)?;
    for number in store.cold_numbers()? {
        let path = crate::cold::file(&config.data_dir, number);
        let migrated = match path.try_exists() {
            // The next ingest of the source builds a missing file.
            Ok(false) => continue,
            Ok(true) => crate::store::Store::open_cold(&path, number).map(drop),
            Err(error) => Err(Error::Io(format!("checking {}", path.display()), error)),
        };
        if let Err(error) = migrated {
            log.line(&format!(
                "warning: the index file {} is not migrated: {error}",
                path.display()
            ));
        }
    }
    Ok(store)
}

/// Refuses to start when another user can change the configuration, the data folder, the folder of
/// the archive, the archive or the files SQLite and the lock keep beside it, and returns a warning for
/// each of them another user can read.
fn check_permissions(config: &Config) -> Result<Vec<String>> {
    use crate::platform::{Exposure, exposure};

    let beside = |suffix: &str| {
        let mut path = config.db.clone().into_os_string();
        path.push(suffix);
        Some(std::path::PathBuf::from(path))
    };
    let mut warnings = Vec::new();
    let checked = [
        ("the configuration", config.file.clone()),
        ("the data folder", Some(config.data_dir.clone())),
        (
            "the folder of the archive",
            config
                .db
                .parent()
                .filter(|folder| *folder != config.data_dir)
                .map(std::path::Path::to_path_buf),
        ),
        ("the archive", Some(config.db.clone())),
        ("the archive log", beside("-wal")),
        ("the archive shared memory", beside("-shm")),
        ("the archive lock", beside(".lock")),
    ];
    for (what, path) in checked {
        let Some(path) = path else { continue };
        match exposure(&path) {
            Ok(Exposure::Private) => {}
            Ok(Exposure::Readable(how)) => warnings.push(format!(
                "another user can read {what} {}: {how}",
                path.display()
            )),
            Ok(Exposure::Writable(how)) => {
                return Err(Error::Config(format!(
                    "another user can change {what} {}: {how}; make it yours alone",
                    path.display()
                )));
            }
            // The archive of a first start does not exist yet, and SQLite removes its log and
            // shared memory when it closes.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(format!("checking {}", path.display()), error)),
        }
    }
    Ok(warnings)
}

/// Logs an accept error and pauses before the next accept, unless the error is one of a single
/// connection - out of descriptors (EMFILE), a listener fails again at once and would fill the log.
async fn accept_failed(error: &std::io::Error, what: &str, log: &Log) {
    use std::io::ErrorKind;

    if matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) {
        return;
    }
    log.line(&format!("accepting {what}: {error}"));
    tokio::time::sleep(ACCEPT_PAUSE).await;
}

/// As `axum::serve` and hyper 0.14 wait.
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

fn timestamp(ms: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

async fn signalled(enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    crate::platform::stop_signal().await
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;
    use crate::cold;
    use crate::store::{MIGRATIONS, Store};

    /// Polls `future` once.
    fn now_or_never<F: Future>(future: F) -> Option<F::Output> {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        }
    }

    #[test]
    fn a_stop_waits_for_the_runner_and_the_connections_until_its_deadline_only() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut connections = tokio::task::JoinSet::new();
            connections.spawn(std::future::pending::<()>());
            let passed = wind_down(
                std::future::ready(()),
                std::future::pending(),
                &mut connections,
                None,
            );
            assert_eq!(
                now_or_never(passed),
                Some(false),
                "a runner that goes on does not hold the stop past the deadline"
            );

            let mut none = tokio::task::JoinSet::new();
            let ended = wind_down(
                std::future::pending(),
                std::future::ready(()),
                &mut none,
                None,
            );
            assert_eq!(now_or_never(ended), Some(true));
        });
    }

    /// A clock that breaks when the job runner reads it. The runner reads it first to record the
    /// attempt of a job, outside the job.
    struct BrokenForTheRunner;

    impl Clock for BrokenForTheRunner {
        fn now_ms(&self) -> i64 {
            if std::thread::current().name() == Some("job runner") {
                panic!("the clock broke");
            }
            1_000
        }
    }

    #[test]
    fn a_panic_goes_to_the_daemon_log_with_its_thread_place_and_message() {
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
        let log = Arc::new(Log::open(&config).unwrap());
        // The hook is the whole process's: the one before it still gets every panic, also those of
        // other tests meanwhile, and comes back after.
        let before = Arc::new(std::panic::take_hook());
        let passed = before.clone();
        std::panic::set_hook(panic_hook(log, Box::new(move |info| passed(info))));
        let panicked = std::thread::Builder::new()
            .name("job runner".to_string())
            .spawn(|| panic!("the clock broke"))
            .unwrap()
            .join();
        drop(std::panic::take_hook());
        std::panic::set_hook(Box::new(move |info| before(info)));

        assert!(panicked.is_err());
        let logged =
            std::fs::read_to_string(config.data_dir.join("logs").join("daemon.log")).unwrap();
        let place = format!("thread 'job runner' panicked at {}:", file!());
        assert!(
            logged
                .lines()
                .any(|line| line.contains(&place) && line.ends_with(": the clock broke")),
            "{logged}"
        );
    }

    #[test]
    fn a_runner_that_panics_outside_a_job_ends_the_daemon_with_an_error() {
        use crate::control::{Request, StageName, reachable_at, send_at};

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
        let address = crate::platform::testing::control_address(dir.path());
        let daemon = {
            let (config, address) = (config.clone(), address.clone());
            std::thread::spawn(move || run_at(config, Arc::new(BrokenForTheRunner), address, false))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !reachable_at(&address) {
            assert!(
                !daemon.is_finished(),
                "the daemon exited before it answered"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "the daemon did not answer"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let run = Request::Run {
            stages: vec![StageName::Index],
            source: None,
            full: false,
            reset_restrictions: false,
            reannotate: false,
            reembed: false,
            wait: false,
        };
        send_at(address, &run, &mut |_| {}).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !daemon.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "the daemon goes on without its job runner"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let failed = daemon.join().unwrap().unwrap_err().to_string();
        assert_eq!(
            failed,
            "the job runner ended without a stop request: it panicked: the clock broke"
        );
        let logged =
            std::fs::read_to_string(config.data_dir.join("logs").join("daemon.log")).unwrap();
        assert!(
            logged.contains(&format!("daemon failed: {failed}")),
            "{logged}"
        );
    }

    #[test]
    fn the_index_files_of_cold_sources_are_migrated_at_the_start_and_one_that_fails_is_logged() {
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
        let archive = pipeline::open_store(&config).unwrap();
        for name in ["older", "newer", "deleted"] {
            let source = archive.create_source(name, "email", "fake", 1).unwrap();
            archive.make_cold(source.id).unwrap();
        }
        drop(archive);
        std::fs::create_dir_all(config.data_dir.join("cold")).unwrap();
        let older = cold::file(&config.data_dir, 1);
        {
            let conn = Connection::open(&older).unwrap();
            let previous = MIGRATIONS.len() as i64 - 1;
            for schema in &MIGRATIONS[..MIGRATIONS.len() - 1] {
                conn.execute_batch(schema).unwrap();
            }
            conn.pragma_update(None, "user_version", previous).unwrap();
            conn.execute("INSERT INTO meta (key, value) VALUES ('cold_no', '1')", [])
                .unwrap();
        }
        let newer = cold::file(&config.data_dir, 2);
        Connection::open(&newer)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        let refused = Store::open_read(&older).err().unwrap().to_string();
        assert!(
            refused.contains(&older.display().to_string()),
            "names the file: {refused}"
        );

        let log = Log::open(&config).unwrap();
        open_archive(&config, &log).unwrap();
        let index = Store::open_read(&older).map(|index| index.is_cold());
        assert_eq!(index.map_err(|error| error.to_string()), Ok(true));
        assert!(
            !cold::file(&config.data_dir, 3).exists(),
            "the next ingest builds a missing file"
        );
        let logged =
            std::fs::read_to_string(config.data_dir.join("logs").join("daemon.log")).unwrap();
        assert!(logged.contains(&newer.display().to_string()), "{logged}");
    }
}

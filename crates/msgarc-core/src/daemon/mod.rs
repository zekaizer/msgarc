//! The daemon (`docs/design/daemon.md`): one per user, the only process that writes the archive.
//!
//! Threads: the job runner owns the write connection and runs one job at a time. A tokio runtime on
//! the calling thread serves the control channel and runs the scheduler.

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
/// on Unix, SIGTERM or SIGINT. Returns when the job in progress has stopped at its last commit.
pub fn run(config: Config, clock: Arc<dyn Clock + Send + Sync>) -> Result<()> {
    crate::platform::restrict_new_files();
    run_at(config, clock, control::address(), true)
}

/// `run` at `address`. Without `signals` only a `stop` request ends it, so that a daemon inside a
/// test process leaves the process's signal handling alone.
pub fn run_at(
    config: Config,
    clock: Arc<dyn Clock + Send + Sync>,
    address: control::Address,
    signals: bool,
) -> Result<()> {
    let log = Arc::new(Log::open(&config)?);
    let result = serve_until_stopped(config, clock, log.clone(), address, signals);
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
    let _archive = pipeline::lock_archive(&config)?;
    for warning in check_permissions(&config)? {
        log.line(&format!("warning: {warning}"));
    }
    let store = pipeline::open_store(&config)?;
    let interrupted = store.fail_interrupted_jobs(clock.now_ms())?;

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
    let runner = {
        let (shared, config, clock, log) =
            (shared.clone(), config.clone(), clock.clone(), log.clone());
        std::thread::Builder::new()
            .name("job runner".to_string())
            .spawn(move || run_jobs(&shared, &store, &config, clock.as_ref(), &log, &pace))
            .map_err(|e| Error::Io("starting the job runner".to_string(), e))?
    };

    let queries = Arc::new(Queries::new(
        config.clone(),
        log.clone(),
        Arc::new(Log::open_file(&config, "audit.log")?),
        clock.clone(),
        semantic.clone(),
    ));
    let stop = Arc::new(Notify::new());
    let http_stop = Arc::new(Notify::new());
    let mut connections = tokio::task::JoinSet::new();
    runtime.block_on(async {
        let http_server = http_listener.map(|(listener, _)| {
            let http = config
                .mcp
                .http
                .as_ref()
                .expect("bound because it is configured");
            let backend: Arc<dyn crate::mcp::Backend> = queries.clone();
            let router = crate::mcp::http_router(backend, http, &config.mcp.scopes);
            let http_stop = http_stop.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let served = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(async move { http_stop.notified().await })
                .await;
                if let Err(error) = served {
                    log.line(&format!("mcp http server failed: {error}"));
                }
            })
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
                    Err(error) => log.line(&format!("accepting a control connection: {error}")),
                }
            }
        };
        tokio::select! {
            () = server => {}
            () = stop.notified() => log.line("stop requested"),
            () = signalled(signals) => log.line("stop signal received"),
        }
        scheduler.abort();

        shared.stop();
        // The runtime keeps running meanwhile, so that waiting clients get the end of their job.
        http_stop.notify_one();
        let _ = tokio::task::spawn_blocking(move || runner.join()).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while connections.join_next().await.is_some() {}
            if let Some(http_server) = http_server {
                let _ = http_server.await;
            }
        })
        .await;
    });
    listener.close();
    log.line("daemon stopped");
    Ok(())
}

/// Refuses to start when another user can change the configuration, the data folder or the archive,
/// and returns a warning for each of them another user can read.
fn check_permissions(config: &Config) -> Result<Vec<String>> {
    use crate::platform::{Exposure, exposure};

    let mut warnings = Vec::new();
    let checked = [
        ("the configuration", config.file.clone()),
        ("the data folder", Some(config.data_dir.clone())),
        ("the archive", Some(config.db.clone())),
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
            // The archive of a first start does not exist yet.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(format!("checking {}", path.display()), error)),
        }
    }
    Ok(warnings)
}

fn timestamp(ms: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

#[cfg(unix)]
async fn signalled(enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(mut terminate), Ok(mut interrupt)) => {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        }
        _ => std::future::pending().await,
    }
}

#[cfg(windows)]
async fn signalled(enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

//! Starting and stopping the daemon process and waiting until it answers or is gone, and registering
//! it to start at logon.

use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use msgarc_core::config::Config;
use msgarc_core::control::{self, Request};
use msgarc_core::{Error, platform};

use crate::args::AutostartCommand;
use crate::client::call;
use crate::load_config;

/// The last line in which the daemon logged why it could not start.
fn startup_failure(config: &Config) -> Option<String> {
    let log = std::fs::read_to_string(config.data_dir.join("logs").join("daemon.log")).ok()?;
    let line = log
        .lines()
        .rev()
        .find(|line| line.contains("daemon failed: "))?;
    Some(line.split_once("daemon failed: ")?.1.to_string())
}

fn current_exe() -> Result<std::path::PathBuf, Error> {
    std::env::current_exe().map_err(|e| Error::Io("finding the msgarc executable".to_string(), e))
}

pub(crate) fn start(config: &Config) -> Result<ExitCode, Error> {
    if control::reachable() {
        out!("the daemon is already running");
        return Ok(ExitCode::SUCCESS);
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    if platform::autostart::manages_start() {
        // The registered unit owns the daemon, so that systemd sees it and restarts it after a crash.
        if let Err(message) = platform::autostart::start() {
            eprintln!("error: {message}");
            return Ok(ExitCode::FAILURE);
        }
        while !control::reachable() {
            if Instant::now() > deadline {
                eprintln!(
                    "error: the daemon did not answer within 30 seconds; see systemctl --user status msgarc"
                );
                return Ok(ExitCode::FAILURE);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        out!("daemon started by systemd");
        return Ok(ExitCode::SUCCESS);
    }
    let program = current_exe()?;
    let mut daemon = platform::spawn_detached(&program, &["daemon"])
        .map_err(|e| Error::Io(format!("starting {} daemon", program.display()), e))?;
    loop {
        if control::reachable() {
            out!("daemon started (pid {})", daemon.id());
            return Ok(ExitCode::SUCCESS);
        }
        if let Some(code) = daemon.exit_code() {
            let reason =
                startup_failure(config).unwrap_or_else(|| format!("it exited with code {code:?}"));
            eprintln!("error: the daemon did not start: {reason}");
            return Ok(ExitCode::FAILURE);
        }
        if Instant::now() > deadline {
            eprintln!(
                "error: the daemon did not answer within 30 seconds; see {}",
                config.data_dir.join("logs").join("daemon.log").display()
            );
            return Ok(ExitCode::FAILURE);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn stop() -> Result<ExitCode, Error> {
    if let Some(code) = call(&Request::Stop, &mut |_| Ok(()))? {
        return Ok(code);
    }
    // The daemon answers first and then stops its job at the last commit.
    let deadline = Instant::now() + Duration::from_secs(120);
    while control::reachable() {
        if Instant::now() > deadline {
            eprintln!("error: the daemon is still running after 120 seconds");
            return Ok(ExitCode::FAILURE);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    out!("daemon stopped");
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn autostart(command: AutostartCommand) -> Result<ExitCode, Error> {
    match command {
        AutostartCommand::Enable => {
            // A configuration error found now is better than a daemon that fails at every logon.
            load_config()?;
            match platform::autostart::enable(&current_exe()?, control::reachable()) {
                Ok(enabled) => {
                    out!("autostart enabled: {}", enabled.registered);
                    for note in &enabled.notes {
                        out!("note: {note}");
                    }
                    Ok(ExitCode::SUCCESS)
                }
                Err(message) => {
                    eprintln!("error: {message}");
                    Ok(ExitCode::FAILURE)
                }
            }
        }
        AutostartCommand::Disable => match platform::autostart::disable() {
            Ok(()) => {
                out!("autostart disabled");
                Ok(ExitCode::SUCCESS)
            }
            Err(message) => {
                eprintln!("error: {message}");
                Ok(ExitCode::FAILURE)
            }
        },
    }
}

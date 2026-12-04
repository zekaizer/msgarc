//! The `msgarc` command: parses arguments, calls the core or the daemon once per subcommand, prints for
//! people and turns errors into exit codes (0 success, 1 failure, 2 usage, 3 the daemon is not running).

use std::io::Write;
use std::process::ExitCode;

use std::sync::Arc;

use clap::Parser;
use msgarc_core::clock::SystemClock;
use msgarc_core::config::Config;
use msgarc_core::control::Request;
use msgarc_core::{Error, daemon, platform};

/// `println!` that returns the error instead of panicking when standard output is closed.
macro_rules! out {
    ($($arg:tt)*) => {
        writeln!(std::io::stdout().lock(), $($arg)*)
            .map_err(|e| Error::Io("writing to standard output".to_string(), e))?
    };
}

mod args;
mod client;
mod commands;
mod lifecycle;
mod output;
mod setup;

use args::{Cli, Command};

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(code) => code,
        // The reader stopped early, as `msgarc search x | head` does. Nothing is wrong.
        Err(Error::Io(_, error)) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn load_config() -> Result<Config, Error> {
    Config::load(&Config::default_path()?)
}

fn run(command: Command) -> Result<ExitCode, Error> {
    match command {
        Command::Start => lifecycle::start(&load_config()?),
        Command::Autostart { command } => lifecycle::autostart(command),
        Command::Daemon => {
            daemon::run(load_config()?, Arc::new(SystemClock))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Stop => lifecycle::stop(),
        Command::Status { json } => commands::status(json),
        Command::Run(options) => commands::run(options),
        Command::Attachment { command } => commands::attachment(command),
        Command::Usage {
            by,
            items,
            limit,
            json,
        } => commands::usage(by, items, limit, json),
        Command::Prune { command } => commands::prune(command),
        Command::Compact => client::ask_result(&Request::Compact, |result| {
            out!(
                "compacted: {} -> {} bytes",
                result["before"],
                result["after"]
            );
            Ok(())
        }),
        Command::Search(options) => commands::search(options),
        Command::Context(options) => commands::context(options),
        Command::Token { command } => setup::token(command),
        Command::Eval { queries } => commands::eval(&queries),
        Command::Embed { command } => setup::embed(command),
        Command::Mcp { scope } => {
            msgarc_core::mcp::serve_stdio(platform::control::address(), scope)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Plugin { command } => setup::plugin(command),
    }
}

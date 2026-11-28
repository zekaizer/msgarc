//! The `msgarc` command: parses arguments, calls the core once per subcommand, prints for people and
//! turns errors into exit codes (0 success, 1 failure, 2 usage).

use std::io::Write;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use msgarc_core::clock::SystemClock;
use msgarc_core::config::Config;
use msgarc_core::pipeline::{self, IngestOptions, RunOptions, Stage};
use msgarc_core::plugin::{Plugin, ProcessPlugin};
use msgarc_core::{Error, search};

#[derive(Parser)]
#[command(
    name = "msgarc",
    version,
    about = "A personal message archive your LLM can search and cite."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run stages now, in this process. All stages when none is named.
    Run {
        #[arg(value_enum)]
        stages: Vec<StageName>,
        /// Ingest only this source.
        #[arg(long, value_name = "NAME")]
        source: Option<String>,
        /// Ignore the stored cursor and ingest from the beginning.
        #[arg(long)]
        full: bool,
        /// Replace the labels that plugins attached with what this ingest declares.
        #[arg(long)]
        reset_labels: bool,
    },
    /// Keyword search. Separate words with spaces; every word must match.
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Inspect the configured source plugins.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
}

#[derive(Subcommand)]
enum PluginCommand {
    /// List the sources with the executable each one runs.
    List,
    /// Call `describe` on the plugin of a source and show its answer.
    Check { name: String },
    /// Print the contract a plugin has to keep (protocol version 1).
    Protocol,
}

#[derive(Clone, Copy, ValueEnum)]
enum StageName {
    Ingest,
    Index,
}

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

/// `println!` that returns the error instead of panicking when standard output is closed.
macro_rules! out {
    ($($arg:tt)*) => {
        writeln!(std::io::stdout().lock(), $($arg)*)
            .map_err(|e| Error::Io("writing to standard output".to_string(), e))?
    };
}

fn load_config() -> Result<Config, Error> {
    Config::load(&Config::default_path()?)
}

fn run(command: Command) -> Result<ExitCode, Error> {
    match command {
        Command::Run {
            stages,
            source,
            full,
            reset_labels,
        } => {
            let stages = stages
                .into_iter()
                .map(|stage| match stage {
                    StageName::Ingest => Stage::Ingest,
                    StageName::Index => Stage::Index,
                })
                .collect();
            let options = RunOptions {
                stages,
                source,
                ingest: IngestOptions { full, reset_labels },
            };
            let report = pipeline::run(&load_config()?, &SystemClock, &options)?;
            for (name, ingest) in &report.ingest {
                match &ingest.error {
                    None => out!("ingest {name}: {} items", ingest.items),
                    Some(error) => out!(
                        "ingest {name}: failed, {} items kept: {error}",
                        ingest.items
                    ),
                }
            }
            if let Some(indexed) = report.indexed {
                out!("index: {indexed} items");
            }
            Ok(if report.failed() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Search { query, limit } => {
            let store = pipeline::open_store(&load_config()?)?;
            for hit in search::keyword_search(&store, &query, limit)? {
                let title = hit
                    .title
                    .map(|title| format!("[{title}] "))
                    .unwrap_or_default();
                out!(
                    "{} | {} | {} | {title}{}",
                    local_time(hit.ts_ms),
                    hit.container.unwrap_or_default(),
                    hit.sender,
                    one_line(&hit.text)
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Plugin {
            command: PluginCommand::List,
        } => {
            let config = load_config()?;
            for source in &config.sources {
                let state = if source.enabled {
                    "enabled"
                } else {
                    "disabled"
                };
                out!(
                    "{}\t{state}\t{} {}",
                    source.name,
                    source.plugin.display(),
                    source.args.join(" ")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Plugin {
            command: PluginCommand::Protocol,
        } => {
            write!(
                std::io::stdout().lock(),
                "{}",
                msgarc_protocol::SPECIFICATION
            )
            .map_err(|e| Error::Io("writing to standard output".to_string(), e))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Plugin {
            command: PluginCommand::Check { name },
        } => {
            let config = load_config()?;
            let source = config
                .sources
                .iter()
                .find(|source| source.name == name)
                .ok_or_else(|| Error::Config(format!("there is no source named {name:?}")))?;
            let describe = ProcessPlugin::for_source(&config, source)?.describe()?;
            out!("plugin {} (protocol {})", describe.name, describe.protocol);
            out!("kind {}", describe.kind);
            out!("labels {}", describe.labels.join(" "));
            out!(
                "incremental {} deletes {}",
                describe.capabilities.incremental,
                describe.capabilities.deletes
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn local_time(ts_ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(ts_ms) {
        Ok(ts) => ts
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M")
            .to_string(),
        Err(_) => ts_ms.to_string(),
    }
}

/// A hit is one output line, whatever line breaks its text holds.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

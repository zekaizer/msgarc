//! The `msgarc` command: parses arguments, calls the core or the daemon once per subcommand, prints for
//! people and turns errors into exit codes (0 success, 1 failure, 2 usage, 3 the daemon is not running).

use std::io::Write;
use std::process::ExitCode;

use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use msgarc_core::clock::SystemClock;
use msgarc_core::config::Config;
use msgarc_core::control::{self, Answer, ClientError, Data, Report, Request};
use msgarc_core::plugin::{Plugin, ProcessPlugin};
use msgarc_core::{Error, daemon, platform, query};

/// `println!` that returns the error instead of panicking when standard output is closed.
macro_rules! out {
    ($($arg:tt)*) => {
        writeln!(std::io::stdout().lock(), $($arg)*)
            .map_err(|e| Error::Io("writing to standard output".to_string(), e))?
    };
}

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
    /// Start the daemon in the background and return once it answers.
    Start,
    /// Run the daemon in this process, until `msgarc stop`.
    Daemon,
    /// Stop the daemon. A job in progress stops at its last commit.
    Stop,
    /// Show the running job, the last runs and the next scheduled times.
    Status {
        /// Print JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Ask the daemon to run stages now. All stages when none is named.
    Run {
        #[arg(value_enum)]
        stages: Vec<StageName>,
        /// Ingest only this source.
        #[arg(long, value_name = "NAME")]
        source: Option<String>,
        /// Ignore the stored cursor and ingest from the beginning.
        #[arg(long)]
        full: bool,
        /// Replace the restrictions that plugins attached with what this ingest declares.
        #[arg(long)]
        reset_restrictions: bool,
        /// Have the plugins give every stored item its category again.
        #[arg(long)]
        reannotate: bool,
        /// Delete the vectors of the current embedding model and embed everything again.
        #[arg(long)]
        reembed: bool,
        /// Wait for the job to end, show its progress and its result, and exit with 1 if it failed.
        #[arg(long)]
        wait: bool,
    },
    /// Search the archive: by keyword, and by meaning too when embedding is on. Separate words with
    /// spaces; every word must match unless --any is given. Without words, list what the filters
    /// select, newest first.
    Search {
        query: Option<String>,
        /// Hits to show: 10 by default and at most 50 by relevance, 50 and at most 200 in time order.
        #[arg(long)]
        limit: Option<u32>,
        /// relevance, the default with words, or oldest or newest: every match once in time order, a
        /// page per call.
        #[arg(long, value_enum)]
        order: Option<SearchOrder>,
        /// Read on from the cursor that the previous page printed.
        #[arg(long, value_name = "CURSOR")]
        cursor: Option<String>,
        /// Only this source; may be given several times.
        #[arg(long, value_name = "NAME")]
        source: Vec<String>,
        /// Only this source kind, such as chat or email; may be given several times.
        #[arg(long, value_name = "KIND")]
        kind: Vec<String>,
        /// Only this container id; may be given several times.
        #[arg(long, value_name = "ID")]
        container: Vec<i64>,
        /// Only senders whose name contains this text.
        #[arg(long, value_name = "TEXT")]
        sender: Option<String>,
        /// Only mails with a recipient whose name or address contains this text.
        #[arg(long, value_name = "TEXT")]
        recipient: Option<String>,
        /// Only mails of a folder whose name contains this text.
        #[arg(long, value_name = "TEXT")]
        folder: Option<String>,
        /// Only items of this category: none, auto, noise, or a class with a name such as
        /// auto/gerrit; may be given several times. Without it: everything but noise.
        #[arg(long, value_name = "CATEGORY")]
        category: Vec<String>,
        /// From this day (YYYY-MM-DD) or RFC 3339 time, inclusive.
        #[arg(long, value_name = "WHEN")]
        from: Option<String>,
        /// Up to this day (YYYY-MM-DD, through its end) or RFC 3339 time, exclusive.
        #[arg(long, value_name = "WHEN")]
        to: Option<String>,
        /// Match items that hold any of the words instead of all of them.
        #[arg(long)]
        any: bool,
        /// Print the answer of the search tool as JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Show the items around one item of its container, or its reply thread.
    Context {
        item_id: i64,
        /// Items before it, 10 by default, at most 100.
        #[arg(long)]
        before: Option<u32>,
        /// Items after it, 10 by default, at most 100.
        #[arg(long)]
        after: Option<u32>,
        /// Show the reply ancestors and descendants instead.
        #[arg(long)]
        thread: bool,
        /// Start the text of the item at this character, to read a long text on.
        #[arg(long, value_name = "N")]
        offset: Option<u32>,
        /// Print the answer of the context tool as JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Serve MCP on standard input and output, for an MCP client that starts it. Tool calls go to the
    /// daemon.
    Mcp {
        /// The scope of the tools; `mcp.stdio.default_scope` when absent.
        #[arg(long, value_name = "NAME")]
        scope: Option<String>,
    },
    /// Measure the embedding endpoint of the configuration.
    Embed {
        #[command(subcommand)]
        command: EmbedCommand,
    },
    /// Score keyword, semantic and hybrid search side by side on an evaluation set: recall@10 over
    /// the lines of the hits and over the items they mark as matched, and MRR.
    Eval {
        /// JSON Lines of questions, as in eval/corpus/queries/; may be given several times.
        #[arg(long, value_name = "FILE", required = true)]
        queries: Vec<std::path::PathBuf>,
    },
    /// Create HTTP tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Inspect the configured source plugins.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// Start the daemon when you log on: a systemd user service on Linux, the Run key on Windows.
    Autostart {
        #[command(subcommand)]
        command: AutostartCommand,
    },
    /// The attachments of stored items and their originals, which the source plugins keep.
    Attachment {
        #[command(subcommand)]
        command: AttachmentCommand,
    },
    /// Show which sources, senders, folders, types or months hold the attachments and their bytes.
    Usage {
        /// What to group by.
        #[arg(long, value_enum, default_value_t = UsageBy::Source)]
        by: UsageBy,
        #[command(flatten)]
        items: ItemConditions,
        /// Groups to show, those with the most bytes first.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Print JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Remove items, or the originals of attachments, from the archive for good. What is removed
    /// does not come back when the source sends it again.
    Prune {
        #[command(subcommand)]
        command: PruneCommand,
    },
    /// Return the space of removed items to the file system. Needs free space of about the size of
    /// the archive while it runs.
    Compact,
}

#[derive(Clone, Copy, ValueEnum)]
enum SearchOrder {
    Relevance,
    Oldest,
    Newest,
}

#[derive(Clone, Copy, ValueEnum)]
enum UsageBy {
    Source,
    Sender,
    Folder,
    Mime,
    Month,
}

#[derive(Subcommand)]
enum PruneCommand {
    /// Remove the items that meet the conditions, with their attachments.
    Items {
        #[command(flatten)]
        items: ItemConditions,
        #[command(flatten)]
        how: PruneOptions,
    },
    /// Remove the originals of the attachments that meet the conditions. Their items stay.
    Attachments {
        #[command(flatten)]
        items: ItemConditions,
        #[command(flatten)]
        files: FileConditions,
        #[command(flatten)]
        how: PruneOptions,
    },
}

#[derive(clap::Args)]
struct PruneOptions {
    /// Why; it is kept with what was removed and written to the audit log.
    #[arg(long, value_name = "TEXT")]
    reason: String,
    /// Report what would be removed and how many bytes that frees, and remove nothing.
    #[arg(long)]
    dry_run: bool,
    /// Print JSON instead of lines.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum AttachmentCommand {
    /// List the attachments of one item.
    List {
        item_id: i64,
        /// Print JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Find attachments by conditions on their items and on the files. Newest item first.
    Find {
        #[command(flatten)]
        items: ItemConditions,
        #[command(flatten)]
        files: FileConditions,
        /// Attachments to show.
        #[arg(long, default_value_t = 100)]
        limit: u32,
        /// Print JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Write the original of one attachment to a file, after checking it against the item.
    Get {
        item_id: i64,
        /// Its place among the attachments of the item, from 0, as `list` shows it.
        pos: i64,
        /// The folder to write into. An existing file is not replaced.
        #[arg(long, value_name = "DIR", default_value = ".")]
        out: std::path::PathBuf,
    },
    /// Read every kept original again and report those that are gone, unreachable or changed.
    /// Exits with 1 when there is one.
    Check {
        #[command(flatten)]
        items: ItemConditions,
        /// Print JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
}

/// Which items are meant; every condition given must hold.
#[derive(clap::Args)]
struct ItemConditions {
    /// Only this source; may be given several times.
    #[arg(long, value_name = "NAME")]
    source: Vec<String>,
    /// Only this source kind, such as chat or email; may be given several times.
    #[arg(long, value_name = "KIND")]
    kind: Vec<String>,
    /// Only this container id; may be given several times.
    #[arg(long, value_name = "ID")]
    container: Vec<i64>,
    /// Only this item id; may be given several times.
    #[arg(long, value_name = "ID")]
    item: Vec<i64>,
    /// Only senders whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    sender: Option<String>,
    /// Only mails of a folder whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    folder: Option<String>,
    /// From this day (YYYY-MM-DD) or RFC 3339 time, inclusive.
    #[arg(long, value_name = "WHEN")]
    from: Option<String>,
    /// Up to this day (YYYY-MM-DD, through its end) or RFC 3339 time, exclusive.
    #[arg(long, value_name = "WHEN")]
    to: Option<String>,
}

impl From<ItemConditions> for msgarc_core::attachment::Selector {
    fn from(given: ItemConditions) -> Self {
        msgarc_core::attachment::Selector {
            source: given.source,
            kind: given.kind,
            container: given.container,
            item: given.item,
            sender: given.sender,
            folder: given.folder,
            from: given.from,
            to: given.to,
        }
    }
}

/// Which attachments of those items are meant.
#[derive(clap::Args)]
struct FileConditions {
    /// Only files whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    name: Option<String>,
    /// Only files whose media type contains this text, such as image/ or pdf.
    #[arg(long, value_name = "TEXT")]
    mime: Option<String>,
    /// Only files shown inside the body, such as a logo in a signature.
    #[arg(long)]
    inline: bool,
    /// Only files of at least this many bytes.
    #[arg(long, value_name = "BYTES")]
    min_size: Option<u64>,
    /// Only files whose original is kept.
    #[arg(long)]
    stored: bool,
}

impl From<FileConditions> for msgarc_core::attachment::Filter {
    fn from(given: FileConditions) -> Self {
        msgarc_core::attachment::Filter {
            name: given.name,
            mime: given.mime,
            inline: given.inline.then_some(true),
            min_size: given.min_size,
            stored: given.stored,
        }
    }
}

#[derive(Subcommand)]
enum EmbedCommand {
    /// Report the endpoint's dimension, the input length it reads, its batch limit, throughput and
    /// reproducibility, and whether chunk.max_chars fits.
    Check,
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Create a token for a scope. It is printed once; the configuration holds only its hash.
    New {
        #[arg(long, value_name = "NAME")]
        scope: String,
    },
}

#[derive(Subcommand)]
enum AutostartCommand {
    Enable,
    Disable,
}

#[derive(Subcommand)]
enum PluginCommand {
    /// List the sources with the executable each one runs.
    List,
    /// Call `describe` on the plugin of a source and show its answer.
    Check { name: String },
    /// Print the contract a plugin has to keep (protocol version 2).
    Protocol,
}

#[derive(Clone, Copy, ValueEnum)]
enum StageName {
    Ingest,
    Index,
    Embed,
}

const NOT_RUNNING: u8 = 3;

/// Sends a request to the daemon. A daemon that is not running gives exit code 3 (IC3).
fn call(
    request: &Request,
    on_answer: &mut dyn FnMut(Answer) -> Result<(), Error>,
) -> Result<Option<ExitCode>, Error> {
    // The daemon reads one request line of limited length and closes the connection on a longer one.
    let size = serde_json::to_string(request)
        .expect("a request serializes")
        .len();
    if size >= platform::control::MAX_REQUEST_BYTES {
        eprintln!(
            "error: the request is too large for the daemon ({size} bytes, at most {}); name fewer ids or select by conditions",
            platform::control::MAX_REQUEST_BYTES
        );
        return Ok(Some(ExitCode::from(2)));
    }
    let mut failure = None;
    let sent = control::send(request, &mut |answer| {
        if failure.is_none() {
            failure = on_answer(answer).err();
        }
    });
    if let Some(error) = failure {
        return Err(error);
    }
    match sent {
        Ok(()) => Ok(None),
        Err(error @ ClientError::NotRunning(_)) => {
            eprintln!("{error}");
            Ok(Some(ExitCode::from(NOT_RUNNING)))
        }
        Err(error) => {
            eprintln!("error: {error}");
            Ok(Some(ExitCode::FAILURE))
        }
    }
}

fn print_report(report: &Report) -> Result<(), Error> {
    for line in &report.ingest {
        match &line.error {
            None => out!("ingest {}: {} items", line.source, line.items),
            Some(error) => out!(
                "ingest {}: failed, {} items kept: {error}",
                line.source,
                line.items
            ),
        }
    }
    if let Some(indexed) = report.indexed {
        out!("index: {indexed} items");
    }
    if let Some(embed) = &report.embed {
        match &embed.error {
            Some(error) => out!("embed: failed, {} chunks embedded: {error}", embed.embedded),
            None => out!(
                "embed: {} chunks{}{}{}",
                embed.embedded,
                if embed.skipped > 0 {
                    format!(", {} refused by the endpoint", embed.skipped)
                } else {
                    String::new()
                },
                if embed.remaining > 0 {
                    format!(", {} remaining", embed.remaining)
                } else {
                    String::new()
                },
                if embed.limited {
                    ", stopped at max_runtime_minutes"
                } else {
                    ""
                }
            ),
        }
    }
    if report.cancelled {
        out!("cancelled: the daemon stopped the job at its last commit");
    }
    Ok(())
}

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

fn start(config: &Config) -> Result<ExitCode, Error> {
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
        Command::Start => start(&load_config()?),
        Command::Autostart {
            command: AutostartCommand::Enable,
        } => {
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
        Command::Autostart {
            command: AutostartCommand::Disable,
        } => match platform::autostart::disable() {
            Ok(()) => {
                out!("autostart disabled");
                Ok(ExitCode::SUCCESS)
            }
            Err(message) => {
                eprintln!("error: {message}");
                Ok(ExitCode::FAILURE)
            }
        },
        Command::Daemon => {
            daemon::run(load_config()?, Arc::new(SystemClock))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Stop => {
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
        Command::Status { json } => {
            let mut failed = false;
            let code = call(&Request::Status, &mut |answer| {
                match answer {
                    Answer::Ok {
                        data: Data::Status(status),
                        ..
                    } if json => out!(
                        "{}",
                        serde_json::to_string(&status).expect("a status serializes")
                    ),
                    Answer::Ok {
                        data: Data::Status(status),
                        ..
                    } => {
                        out!("daemon: running, pid {}", status.pid);
                        if let Some(embed) = &status.embed {
                            let rate = embed
                                .per_minute
                                .map(|rate| format!(", last run {rate:.1} chunks per minute"))
                                .unwrap_or_default();
                            out!(
                                "embed: {}, {} chunks without a vector{rate}",
                                embed.model_id.as_deref().unwrap_or("not run yet"),
                                embed.remaining
                            );
                            if let Some(problem) = &embed.problem {
                                out!("warning: semantic search is unavailable: {problem}");
                            }
                        }
                        if let Some(http) = &status.http {
                            out!("mcp: http://{}/mcp", http.address);
                            if let Some(warning) = &http.warning {
                                out!("warning: {warning}");
                            }
                        }
                        for unmatched in &status.unmatched_self_names {
                            out!(
                                "warning: self_names of source {:?}: no item has a sender whose name holds {:?}",
                                unmatched.source,
                                unmatched.name
                            );
                        }
                        match &status.running {
                            Some(job) => {
                                let source = job
                                    .source
                                    .as_deref()
                                    .map(|source| format!(" {source}"))
                                    .unwrap_or_default();
                                let total = job
                                    .total
                                    .map(|total| format!(" of {total}"))
                                    .unwrap_or_default();
                                out!("running: {}{source}, {}{total} items", job.stage, job.done)
                            }
                            None => out!("running: nothing"),
                        }
                        if status.queued > 0 {
                            out!("queued: {} jobs", status.queued);
                        }
                        for last in &status.last {
                            let source = last
                                .source
                                .as_deref()
                                .map(|source| format!(" {source}"))
                                .unwrap_or_default();
                            // The embed stage counts the chunks it embedded.
                            let unit = if last.stage == "embed" {
                                "chunks"
                            } else {
                                "items"
                            };
                            let items = last
                                .items
                                .map(|items| format!(", {items} {unit}"))
                                .unwrap_or_default();
                            let error = last
                                .error
                                .as_deref()
                                .map(|error| format!(": {error}"))
                                .unwrap_or_default();
                            out!(
                                "last: {}{source} {} ({}) at {}{items}{error}",
                                last.stage,
                                last.status,
                                last.trigger,
                                last.finished_at
                            );
                        }
                        for next in &status.next {
                            out!("next: {} at {}", next.entry, next.at);
                        }
                    }
                    Answer::Error { error, .. } => {
                        eprintln!("error: {}", error.message);
                        failed = true;
                    }
                    _ => {}
                }
                Ok(())
            })?;
            Ok(code.unwrap_or(if failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }))
        }
        Command::Run {
            stages,
            source,
            full,
            reset_restrictions,
            reannotate,
            reembed,
            wait,
        } => {
            let stages = stages
                .into_iter()
                .map(|stage| match stage {
                    StageName::Ingest => control::StageName::Ingest,
                    StageName::Index => control::StageName::Index,
                    StageName::Embed => control::StageName::Embed,
                })
                .collect();
            let request = Request::Run {
                stages,
                source,
                full,
                reset_restrictions,
                reannotate,
                reembed,
                wait,
            };
            let mut failed = false;
            let code = call(&request, &mut |answer| {
                match answer {
                    Answer::Progress { progress } => {
                        let source = progress
                            .source
                            .map(|source| format!(" {source}"))
                            .unwrap_or_default();
                        let total = progress
                            .total
                            .map(|total| format!(" of {total}"))
                            .unwrap_or_default();
                        eprintln!("{}{source}: {}{total}", progress.stage, progress.done);
                    }
                    Answer::Ok {
                        data: Data::Report { report },
                        ..
                    } => {
                        print_report(&report)?;
                        failed = report.failed();
                    }
                    Answer::Ok {
                        data: Data::Queued { .. },
                        ..
                    } => out!("queued"),
                    Answer::Ok { .. } => {}
                    Answer::Error { error, .. } => {
                        eprintln!("error: {}", error.message);
                        failed = true;
                    }
                }
                Ok(())
            })?;
            Ok(code.unwrap_or(if failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }))
        }
        Command::Attachment { command } => attachment(command),
        Command::Usage {
            by,
            items,
            limit,
            json,
        } => {
            let request = Request::Usage {
                selector: items.into(),
                by: match by {
                    UsageBy::Source => msgarc_core::prune::By::Source,
                    UsageBy::Sender => msgarc_core::prune::By::Sender,
                    UsageBy::Folder => msgarc_core::prune::By::Folder,
                    UsageBy::Mime => msgarc_core::prune::By::Mime,
                    UsageBy::Month => msgarc_core::prune::By::Month,
                },
                limit,
            };
            ask_result(&request, |result| {
                if json {
                    out!("{result}");
                    return Ok(());
                }
                let usage: msgarc_core::prune::Usage = serde_json::from_value(result)
                    .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
                for row in usage.rows.iter().chain(std::iter::once(&usage.total)) {
                    out!(
                        "{} | {} | {} | {} | {}",
                        one_line(&row.key),
                        row.items,
                        row.attachments,
                        row.kept,
                        row.bytes
                    );
                }
                Ok(())
            })
        }
        Command::Prune { command } => {
            let (target, selector, how) = match command {
                PruneCommand::Items { items, how } => {
                    (msgarc_core::prune::Target::Items, items.into(), how)
                }
                PruneCommand::Attachments { items, files, how } => (
                    msgarc_core::prune::Target::Attachments(files.into()),
                    items.into(),
                    how,
                ),
            };
            let request = Request::Prune {
                request: Box::new(msgarc_core::prune::Request {
                    target,
                    selector,
                    reason: how.reason,
                    dry_run: how.dry_run,
                }),
            };
            let mut incomplete = false;
            let code = ask_result(&request, |result| {
                let report: msgarc_core::prune::Report = serde_json::from_value(result.clone())
                    .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
                incomplete = !report.problems.is_empty();
                if how.json {
                    out!("{result}");
                    return Ok(());
                }
                out!(
                    "{}: {} items, {} attachments",
                    if report.dry_run {
                        "would remove"
                    } else {
                        "removed"
                    },
                    report.items,
                    report.attachments
                );
                out!(
                    "originals: {} to delete ({} bytes), {} still needed by other attachments, {} in files of yours",
                    report.originals,
                    report.bytes,
                    report.shared,
                    report.referenced
                );
                if let Some(freed) = report.freed {
                    out!("freed: {freed} bytes");
                }
                if report.pending > 0 {
                    out!(
                        "pending: {} originals wait for their plugin",
                        report.pending
                    );
                }
                for problem in &report.problems {
                    out!("problem: {}", one_line(problem));
                }
                Ok(())
            })?;
            Ok(if incomplete { ExitCode::FAILURE } else { code })
        }
        Command::Compact => ask_result(&Request::Compact, |result| {
            out!(
                "compacted: {} -> {} bytes",
                result["before"],
                result["after"]
            );
            Ok(())
        }),
        Command::Search {
            query,
            limit,
            order,
            cursor,
            source,
            kind,
            container,
            sender,
            recipient,
            folder,
            category,
            from,
            to,
            any,
            json,
        } => {
            // A search without words sends a blank query, which lists what the filters select.
            let mut args = query::SearchArgs::new(query.unwrap_or_default());
            args.order = order.map(|order| match order {
                SearchOrder::Relevance => query::Order::Relevance,
                SearchOrder::Oldest => query::Order::Oldest,
                SearchOrder::Newest => query::Order::Newest,
            });
            args.cursor = cursor;
            args.category = (!category.is_empty()).then_some(query::OneOrMany::Many(category));
            args.limit = limit;
            args.source = (!source.is_empty()).then_some(query::OneOrMany::Many(source));
            args.kind = (!kind.is_empty()).then_some(query::OneOrMany::Many(kind));
            args.container_id =
                (!container.is_empty()).then_some(query::OneOrMany::Many(container));
            args.sender = sender;
            args.recipient = recipient;
            args.folder = folder;
            args.from = from;
            args.to = to;
            if any {
                args.mode = msgarc_core::search::Mode::Any;
            }
            if json {
                return ask(query::Tool::Search, &args, print_json);
            }
            ask(query::Tool::Search, &args, |result: query::SearchResult| {
                print_hits(&result)
            })
        }
        Command::Context {
            item_id,
            before,
            after,
            thread,
            offset,
            json,
        } => {
            let args = query::ContextArgs {
                item_id,
                before,
                after,
                thread,
                offset,
            };
            if json {
                return ask(query::Tool::Context, &args, print_json);
            }
            ask(
                query::Tool::Context,
                &args,
                |result: query::ContextResult| {
                    let container = result.container.name.as_deref().unwrap_or_default();
                    for line in &result.items {
                        print_line(line, container)?;
                    }
                    if result.truncated {
                        out!("(more items than fit in one answer)");
                    }
                    Ok(())
                },
            )
        }
        Command::Token {
            command: TokenCommand::New { scope },
        } => {
            if !msgarc_core::config::is_restriction_name(&scope) {
                eprintln!(
                    "error: {scope:?} is not a scope name (at most 32 lowercase letters, digits, - and _)"
                );
                return Ok(ExitCode::from(2));
            }
            let (token, hash) = msgarc_core::mcp::new_token()?;
            out!("token: {token}");
            out!("");
            out!("Put this line in the [[mcp.scope]] named {scope:?} of the configuration:");
            out!("token_sha256 = \"{hash}\"");
            out!("");
            out!("The token is shown only now. MCP clients send it as the header");
            out!("Authorization: Bearer <token>");
            Ok(ExitCode::SUCCESS)
        }
        Command::Eval { queries } => {
            let mut list = Vec::new();
            for path in &queries {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| Error::Io(format!("reading {}", path.display()), e))?;
                for (number, line) in text
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| !line.trim().is_empty())
                {
                    match serde_json::from_str::<query::EvalQuery>(line) {
                        Ok(question) => list.push(question),
                        Err(error) => {
                            eprintln!("error: {}:{}: {error}", path.display(), number + 1);
                            return Ok(ExitCode::from(2));
                        }
                    }
                }
            }
            let mut code = ExitCode::SUCCESS;
            let sent = call(&Request::Eval { queries: list }, &mut |answer| {
                match answer {
                    Answer::Ok {
                        data: Data::Result { result },
                        ..
                    } => print_eval(&result)?,
                    Answer::Error { error, .. } => {
                        eprintln!("error: {}", error.message);
                        code = ExitCode::FAILURE;
                    }
                    _ => {}
                }
                Ok(())
            })?;
            Ok(sent.unwrap_or(code))
        }
        Command::Embed {
            command: EmbedCommand::Check,
        } => {
            let config = load_config()?;
            let Some(settings) = &config.embed else {
                eprintln!("error: embedding is off; add [embed] to the configuration");
                return Ok(ExitCode::FAILURE);
            };
            let embedder = msgarc_core::embed::Embedder::from_config(settings)?;
            out!(
                "endpoint: {}/embeddings, model {}",
                settings.base_url,
                settings.model
            );
            let found = match msgarc_core::embed::check(
                &embedder,
                msgarc_core::pipeline::embed::PROBE_UPPER,
                config.chunk.max_chars,
                settings.batch_size,
                settings.timeout,
            ) {
                Ok(found) => found,
                Err(error) => {
                    eprintln!("error: {error}");
                    return Ok(ExitCode::FAILURE);
                }
            };
            let needed = config.chunk.max_chars
                + msgarc_core::pipeline::embed::HEADER_ALLOWANCE
                + settings.doc_prefix.chars().count();
            out!("model_id: {}", found.model_id);
            out!("dimension: {}", found.dim);
            out!("input read to its end: {} characters", found.input_chars);
            out!(
                "batch limit: {}{}",
                found.batch_limit,
                if found.batch_limit == msgarc_core::embed::MAX_PROBE_BATCH {
                    " or more"
                } else {
                    ""
                }
            );
            out!(
                "throughput: {:.1} chunks of {} characters per second, {} per batch",
                found.chunks_per_second,
                config.chunk.max_chars,
                settings.batch_size
            );
            out!(
                "reproducibility: cosine {:.4} between a text alone and in a batch",
                found.reproducibility
            );
            if needed > found.input_chars {
                out!(
                    "problem: chunk.max_chars {} and {} header characters need {needed}; lower chunk.max_chars",
                    config.chunk.max_chars,
                    msgarc_core::pipeline::embed::HEADER_ALLOWANCE
                );
                return Ok(ExitCode::FAILURE);
            }
            if found.reproducibility < msgarc_core::pipeline::embed::SAME_MODEL {
                out!(
                    "problem: the endpoint is less reproducible than the model change check assumes"
                );
                return Ok(ExitCode::FAILURE);
            }
            out!("ok: chunks of {needed} characters with their header fit");
            Ok(ExitCode::SUCCESS)
        }
        Command::Mcp { scope } => {
            msgarc_core::mcp::serve_stdio(platform::control::address(), scope)?;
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
            out!("restrictions {}", describe.restrictions.join(" "));
            out!(
                "incremental {} deletes {}",
                describe.capabilities.incremental,
                describe.capabilities.deletes
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// A table per ranking and question type: recall@10 over lines and over matched items, and MRR.
fn print_eval(result: &serde_json::Value) -> Result<(), Error> {
    let questions = result["questions"].as_array().cloned().unwrap_or_default();
    let mut types: Vec<String> = questions
        .iter()
        .map(|q| q["type"].as_str().unwrap_or("-").to_string())
        .collect();
    types.sort();
    types.dedup();
    types.push("all".to_string());
    out!(
        "{:<12} {:<9} {:>9} {:>14} {:>16} {:>7}",
        "type",
        "ranking",
        "questions",
        "recall@10 lines",
        "recall@10 matched",
        "MRR"
    );
    for kind in &types {
        let group: Vec<&serde_json::Value> = questions
            .iter()
            .filter(|q| kind == "all" || q["type"].as_str().unwrap_or("-") == kind)
            .collect();
        for ranking in ["keyword", "semantic", "hybrid"] {
            let scores: Vec<&serde_json::Value> = group
                .iter()
                .filter_map(|q| {
                    q["scores"]
                        .as_array()?
                        .iter()
                        .find(|s| s["ranking"] == ranking)
                })
                .collect();
            let mean = |key: &str| {
                scores.iter().filter_map(|s| s[key].as_f64()).sum::<f64>()
                    / scores.len().max(1) as f64
            };
            out!(
                "{kind:<12} {ranking:<9} {:>9} {:>14.3} {:>16.3} {:>7.3}",
                scores.len(),
                mean("recall_lines"),
                mean("recall_matched"),
                mean("reciprocal_rank")
            );
        }
    }
    let unavailable = questions
        .iter()
        .filter(|q| {
            q["scores"].as_array().is_some_and(|scores| {
                scores
                    .iter()
                    .any(|s| s["ranking"] == "semantic" && s["semantic"] != "ok")
            })
        })
        .count();
    if unavailable > 0 {
        out!("semantic search was not available for {unavailable} questions");
    }
    if let Some(skipped) = result["skipped"]
        .as_array()
        .filter(|skipped| !skipped.is_empty())
    {
        out!(
            "{} questions without a relevant item in the archive were left out",
            skipped.len()
        );
    }
    if let Some(agreement) = result["index"]["agreement"].as_f64() {
        out!(
            "vector index: the int8 scan with f32 rescoring holds {:.3} of the exact top 10, over {} query vectors",
            agreement,
            result["index"]["queries"]
        );
    }
    Ok(())
}

fn attachment(command: AttachmentCommand) -> Result<ExitCode, Error> {
    use msgarc_core::attachment::{CheckReport, Row};
    use msgarc_core::control::AttachmentCommand as Ask;

    #[derive(serde::Deserialize)]
    struct Found {
        attachments: Vec<Row>,
    }
    let print_rows = |json: bool| {
        move |result: serde_json::Value| -> Result<(), Error> {
            if json {
                out!("{result}");
                return Ok(());
            }
            let found: Found = serde_json::from_value(result)
                .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
            for row in found.attachments {
                out!(
                    "{} | {} | {} | {} | {} | {} | {} | {} | {}",
                    row.item_id,
                    row.pos,
                    row.ts,
                    row.source,
                    one_line(row.sender.as_deref().unwrap_or_default()),
                    one_line(&row.name),
                    row.mime.as_deref().unwrap_or("-"),
                    row.size.map_or("-".to_string(), |size| size.to_string()),
                    match (row.stored.as_deref(), row.inline) {
                        (Some(stored), true) => format!("{stored}, inline"),
                        (Some(stored), false) => stored.to_string(),
                        (None, true) => "not kept, inline".to_string(),
                        (None, false) => "not kept".to_string(),
                    }
                );
            }
            Ok(())
        }
    };
    match command {
        AttachmentCommand::List { item_id, json } => {
            let selector = msgarc_core::attachment::Selector {
                item: vec![item_id],
                ..Default::default()
            };
            let find = Ask::Find {
                selector,
                filter: Default::default(),
                limit: u32::MAX,
            };
            ask_attachment(find, print_rows(json))
        }
        AttachmentCommand::Find {
            items,
            files,
            limit,
            json,
        } => {
            let find = Ask::Find {
                selector: items.into(),
                filter: files.into(),
                limit,
            };
            ask_attachment(find, print_rows(json))
        }
        AttachmentCommand::Get { item_id, pos, out } => {
            // The daemon writes the file; it must not read the path against its own folder.
            let dir = std::path::absolute(&out)
                .map_err(|e| Error::Io(format!("resolving {}", out.display()), e))?;
            let Some(dir) = dir.to_str() else {
                eprintln!("error: {} is not valid Unicode", dir.display());
                return Ok(ExitCode::from(2));
            };
            let get = Ask::Get {
                item: item_id,
                pos,
                dir: dir.to_string(),
            };
            ask_attachment(get, |result| {
                out!(
                    "wrote {} ({} bytes)",
                    result["path"].as_str().unwrap_or_default(),
                    result["size"]
                );
                Ok(())
            })
        }
        AttachmentCommand::Check { items, json } => {
            let mut problems = false;
            let code = ask_attachment(
                Ask::Check {
                    selector: items.into(),
                },
                |result| {
                    let report: CheckReport = serde_json::from_value(result.clone())
                        .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
                    problems = !report.problems.is_empty();
                    if json {
                        out!("{result}");
                        return Ok(());
                    }
                    for problem in &report.problems {
                        out!(
                            "{} | {} | {} | {} | {}",
                            problem.item_id,
                            problem.pos,
                            one_line(&problem.name),
                            problem.problem,
                            one_line(&problem.detail)
                        );
                    }
                    out!("{} checked, {} ok", report.checked, report.ok);
                    Ok(())
                },
            )?;
            Ok(if problems { ExitCode::FAILURE } else { code })
        }
    }
}

/// Sends one attachment command to the daemon and hands its result to `print`.
fn ask_attachment(
    command: msgarc_core::control::AttachmentCommand,
    print: impl FnMut(serde_json::Value) -> Result<(), Error>,
) -> Result<ExitCode, Error> {
    let request = Request::Attachment {
        command: Box::new(command),
    };
    ask_result(&request, print)
}

/// Sends a request that is answered with one result and hands it to `print`. A bad argument exits
/// with 2, any other error with 1.
fn ask_result(
    request: &Request,
    mut print: impl FnMut(serde_json::Value) -> Result<(), Error>,
) -> Result<ExitCode, Error> {
    let mut code = ExitCode::SUCCESS;
    let sent = call(request, &mut |answer| {
        match answer {
            Answer::Ok {
                data: Data::Result { result },
                ..
            } => print(result)?,
            Answer::Error { error, .. } => {
                eprintln!("error: {}", error.message);
                code = if error.code == "bad_argument" {
                    ExitCode::from(2)
                } else {
                    ExitCode::FAILURE
                };
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(sent.unwrap_or(code))
}

/// Sends one unrestricted query to the daemon and hands its result to `print`. A bad argument exits
/// with 2, any other error with 1.
fn ask<A: serde::Serialize, R: serde::de::DeserializeOwned>(
    tool: query::Tool,
    args: &A,
    mut print: impl FnMut(R) -> Result<(), Error>,
) -> Result<ExitCode, Error> {
    let request = Request::Query {
        tool,
        args: serde_json::to_value(args).expect("arguments serialize"),
        scope: None,
        via: control::Via::Cli,
    };
    let mut code = ExitCode::SUCCESS;
    let sent = call(&request, &mut |answer| {
        match answer {
            Answer::Ok {
                data: Data::Result { result },
                ..
            } => {
                let result = serde_json::from_value(result)
                    .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
                print(result)?;
            }
            Answer::Error { error, .. } => {
                eprintln!("error: {}", error.message);
                code = if error.code == "bad_argument" {
                    ExitCode::from(2)
                } else {
                    ExitCode::FAILURE
                };
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(sent.unwrap_or(code))
}

/// The answer of a tool as the daemon gave it, on one line.
fn print_json(result: serde_json::Value) -> Result<(), Error> {
    out!("{result}");
    Ok(())
}

/// One line per item that matched, with its id, time, container and sender: hit by hit, the anchor
/// first, then the other items of the hit that matched; each item once. Then a line for the number of
/// matches where it is not the number of lines, for the cursor of the next page, for each list of
/// words the answer names and for each change that would match.
fn print_hits(result: &query::SearchResult) -> Result<(), Error> {
    let mut printed = std::collections::HashSet::new();
    for hit in &result.hits {
        let anchor = hit
            .lines
            .iter()
            .filter(|line| line.item_id == hit.anchor_item_id);
        let others = hit
            .lines
            .iter()
            .filter(|line| line.hit && line.item_id != hit.anchor_item_id);
        for line in anchor.chain(others) {
            if printed.insert(line.item_id) {
                print_line(line, hit.container.name.as_deref().unwrap_or_default())?;
            }
        }
    }
    if result.truncated {
        out!("(more hits than fit in one answer)");
    }
    if let Some(note) = matches_note(result.matches, printed.len()) {
        out!("{note}");
    }
    if let Some(cursor) = &result.next_cursor {
        out!("(more with --cursor {cursor})");
    }
    if !result.words_in_no_text.is_empty() {
        out!("(in no text: {})", result.words_in_no_text.join(" "));
    }
    if !result.words_in_sender_names.is_empty() {
        let named: Vec<String> = result
            .words_in_sender_names
            .iter()
            .map(|named| {
                let more = if named.more { " and more" } else { "" };
                format!("{} in {}{more}", named.word, named.names.join(", "))
            })
            .collect();
        out!("(in sender names: {})", named.join("; "));
    }
    if !result.words_in_container_names.is_empty() {
        out!(
            "(in container names: {})",
            result.words_in_container_names.join(" ")
        );
    }
    for change in &result.would_match {
        out!("(would match {})", change_flags(change));
    }
    Ok(())
}

/// The line for `matches` under `lines` printed lines, where it says more than the lines do.
fn matches_note(matches: Option<query::Matches>, lines: usize) -> Option<String> {
    match matches? {
        query::Matches::Total(count) if count != lines => Some(format!("(matches: {count})")),
        query::Matches::AtLeast(count) => Some(format!("(matches: at least {count})")),
        query::Matches::Total(_) => None,
    }
}

/// A change of `would_match` in the flags of `msgarc search`: `with --any, without --sender`.
fn change_flags(change: &query::Change) -> String {
    let mut with = Vec::new();
    if change.mode == Some(msgarc_core::search::Mode::Any) {
        with.push("--any".to_string());
    }
    if let Some(category) = &change.category {
        with.push(format!("--category {category}"));
    }
    let without: Vec<&str> = change
        .without
        .iter()
        .map(|arg| match arg {
            query::FilterArg::Source => "--source",
            query::FilterArg::Kind => "--kind",
            query::FilterArg::ContainerId => "--container",
            query::FilterArg::Sender => "--sender",
            query::FilterArg::Recipient => "--recipient",
            query::FilterArg::Folder => "--folder",
            query::FilterArg::Category => "--category",
            query::FilterArg::From => "--from",
            query::FilterArg::To => "--to",
        })
        .collect();
    let mut parts = Vec::new();
    if !with.is_empty() {
        parts.push(format!("with {}", with.join(" ")));
    }
    if !without.is_empty() {
        parts.push(format!("without {}", without.join(" ")));
    }
    parts.join(", ")
}

fn print_line(line: &query::Line, container: &str) -> Result<(), Error> {
    let title = line
        .title
        .as_ref()
        .map(|title| format!("[{title}] "))
        .unwrap_or_default();
    let category = line
        .category
        .as_ref()
        .map(|category| format!("({category}) "))
        .unwrap_or_default();
    out!(
        "{} | {} | {container} | {} | {category}{title}{}",
        line.item_id,
        line.ts,
        line.sender,
        one_line(&line.text)
    );
    Ok(())
}

/// A hit is one output line, whatever line breaks its text holds.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r47_the_note_on_matches_says_at_least_where_the_count_stopped() {
        use query::Matches::{AtLeast, Total};
        for (matches, lines, note) in [
            (Some(AtLeast(3)), 3, Some("(matches: at least 3)")),
            (Some(AtLeast(10_000)), 50, Some("(matches: at least 10000)")),
            (Some(Total(12)), 3, Some("(matches: 12)")),
            (Some(Total(3)), 3, None),
            (Some(Total(0)), 0, None),
            (None, 2, None),
        ] {
            assert_eq!(
                matches_note(matches, lines).as_deref(),
                note,
                "{matches:?} under {lines} lines"
            );
        }
    }
}

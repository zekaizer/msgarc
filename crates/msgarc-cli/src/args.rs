//! The command line as clap parses it: every subcommand, its arguments and their help text, and the
//! conversion of the shared item and file conditions into the selectors of the core.

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "msgarc",
    version,
    about = "A personal message archive your LLM can search and cite."
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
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
    Run(RunOptions),
    /// Search the archive: by keyword, and by meaning too when embedding is on. Separate words with
    /// spaces; every word must match unless --any is given. Without words, list what the filters
    /// select, newest first.
    Search(SearchOptions),
    /// Show the items around one item of its container, or its reply thread.
    Context(ContextOptions),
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

#[derive(clap::Args)]
pub(crate) struct RunOptions {
    #[arg(value_enum)]
    pub(crate) stages: Vec<StageName>,
    /// Ingest only this source.
    #[arg(long, value_name = "NAME")]
    pub(crate) source: Option<String>,
    /// Ignore the stored cursor and ingest from the beginning.
    #[arg(long)]
    pub(crate) full: bool,
    /// Replace the restrictions that plugins attached with what this ingest declares.
    #[arg(long)]
    pub(crate) reset_restrictions: bool,
    /// Have the plugins give every stored item its category again.
    #[arg(long)]
    pub(crate) reannotate: bool,
    /// Delete the vectors of the current embedding model and embed everything again.
    #[arg(long)]
    pub(crate) reembed: bool,
    /// Wait for the job to end, show its progress and its result, and exit with 1 if it failed.
    #[arg(long)]
    pub(crate) wait: bool,
}

#[derive(clap::Args)]
pub(crate) struct SearchOptions {
    pub(crate) query: Option<String>,
    /// Hits to show: 10 by default and at most 50 by relevance, 50 and at most 200 in time order.
    #[arg(long)]
    pub(crate) limit: Option<u32>,
    /// relevance, the default with words, or oldest or newest: every match once in time order, a
    /// page per call.
    #[arg(long, value_enum)]
    pub(crate) order: Option<SearchOrder>,
    /// Read on from the cursor that the previous page printed.
    #[arg(long, value_name = "CURSOR")]
    pub(crate) cursor: Option<String>,
    /// Only this source; may be given several times.
    #[arg(long, value_name = "NAME")]
    pub(crate) source: Vec<String>,
    /// Only this source kind, such as chat or email; may be given several times.
    #[arg(long, value_name = "KIND")]
    pub(crate) kind: Vec<String>,
    /// Only this container id; may be given several times.
    #[arg(long, value_name = "ID")]
    pub(crate) container: Vec<i64>,
    /// Only senders whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    pub(crate) sender: Option<String>,
    /// Only mails with a recipient whose name or address contains this text.
    #[arg(long, value_name = "TEXT")]
    pub(crate) recipient: Option<String>,
    /// Only mails of a folder whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    pub(crate) folder: Option<String>,
    /// Only items of this category: none, auto, noise, or a class with a name such as
    /// auto/gerrit; may be given several times. Without it: everything but noise.
    #[arg(long, value_name = "CATEGORY")]
    pub(crate) category: Vec<String>,
    /// From this day (YYYY-MM-DD) or RFC 3339 time, inclusive.
    #[arg(long, value_name = "WHEN")]
    pub(crate) from: Option<String>,
    /// Up to this day (YYYY-MM-DD, through its end) or RFC 3339 time, exclusive.
    #[arg(long, value_name = "WHEN")]
    pub(crate) to: Option<String>,
    /// Match items that hold any of the words instead of all of them.
    #[arg(long)]
    pub(crate) any: bool,
    /// Print the answer of the search tool as JSON instead of lines.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct ContextOptions {
    pub(crate) item_id: i64,
    /// Items before it, 10 by default, at most 100.
    #[arg(long)]
    pub(crate) before: Option<u32>,
    /// Items after it, 10 by default, at most 100.
    #[arg(long)]
    pub(crate) after: Option<u32>,
    /// Show the reply ancestors and descendants instead.
    #[arg(long)]
    pub(crate) thread: bool,
    /// Start the text of the item at this character, to read a long text on.
    #[arg(long, value_name = "N")]
    pub(crate) offset: Option<u32>,
    /// Print the answer of the context tool as JSON instead of lines.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum SearchOrder {
    Relevance,
    Oldest,
    Newest,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum UsageBy {
    Source,
    Sender,
    Folder,
    Mime,
    Month,
}

#[derive(Subcommand)]
pub(crate) enum PruneCommand {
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
pub(crate) struct PruneOptions {
    /// Why; it is kept with what was removed and written to the audit log.
    #[arg(long, value_name = "TEXT")]
    pub(crate) reason: String,
    /// Report what would be removed and how many bytes that frees, and remove nothing.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Print JSON instead of lines.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Subcommand)]
pub(crate) enum AttachmentCommand {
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
pub(crate) struct ItemConditions {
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
pub(crate) struct FileConditions {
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
pub(crate) enum EmbedCommand {
    /// Report the endpoint's dimension, the input length it reads, its batch limit, throughput and
    /// reproducibility, and whether chunk.max_chars fits.
    Check,
}

#[derive(Subcommand)]
pub(crate) enum TokenCommand {
    /// Create a token for a scope. It is printed once; the configuration holds only its hash.
    New {
        #[arg(long, value_name = "NAME")]
        scope: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum AutostartCommand {
    Enable,
    Disable,
}

#[derive(Subcommand)]
pub(crate) enum PluginCommand {
    /// List the sources with the executable each one runs.
    List,
    /// Call `describe` on the plugin of a source and show its answer.
    Check {
        name: String,
        /// Also fetch from the start, up to the plugin's first cursor or its end, and count the
        /// items and deletes; nothing is stored
        #[arg(long)]
        fetch: bool,
    },
    /// Print the contract a plugin has to keep (protocol version 2).
    Protocol,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum StageName {
    Ingest,
    Index,
    Embed,
}

//! The Teams source plugin (ADR 0016): answers the host's request on stdin with protocol v2.
//! `msgarc-plugin-teams --stats PATH` counts what the cache folder PATH holds without showing any of
//! it.

use std::io::Write;
use std::path::Path;

use msgarc_plugin_teams::{ANNOTATOR, Cache, category};
use msgarc_protocol::{Annotation, Capabilities, Describe, Op, PROTOCOL_VERSION, Record, Request};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// The `….indexeddb.leveldb` folder, used as written.
    path: String,
    #[serde(default)]
    restrictions: Vec<String>,
    /// `<tenantId>:<userObjectId>`: the account this source reads. Needed when the cache holds
    /// several.
    account: Option<String>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [] => serve(),
        [flag, path] if flag == "--stats" => stats(Path::new(path)),
        _ => Err("usage: msgarc-plugin-teams [--stats PATH]".to_string()),
    };
    if let Err(message) = result {
        eprintln!("msgarc-plugin-teams: {message}");
        std::process::exit(1);
    }
}

fn stats(path: &Path) -> Result<(), String> {
    let cache = Cache::read(path)?;
    write!(std::io::stdout().lock(), "{}", cache.stats())
        .map_err(|e| format!("writing to stdout: {e}"))
}

fn serve() -> Result<(), String> {
    let request = request()?;
    let config: Config = serde_json::from_value(request.config)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let mut out = std::io::stdout().lock();
    match request.op {
        Op::Describe => write(
            &mut out,
            &Describe {
                protocol: PROTOCOL_VERSION,
                name: "teams".to_string(),
                kind: "chat".to_string(),
                restrictions: config.restrictions,
                capabilities: Capabilities {
                    incremental: true,
                    deletes: true,
                    attachments: false,
                    discard: false,
                    annotate: true,
                },
                annotator: Some(ANNOTATOR.to_string()),
            },
        ),
        Op::Fetch => {
            // Each step goes to stderr, which the host appends to the source's log, so that a run
            // that does not end shows where it stopped. Counts only.
            eprintln!("msgarc-plugin-teams: fetch");
            // The whole cache is read and checked before the first line: a run that fails writes
            // nothing.
            let cache = Cache::read(Path::new(&config.path))?;
            let stats = cache.stats().to_string();
            let read: Vec<&str> = stats.lines().take(4).collect();
            eprintln!("msgarc-plugin-teams: read {}", read.join(", "));
            let records = cache.fetch(config.account.as_deref(), request.cursor.as_ref())?;
            for record in &records {
                write(&mut out, record)?;
            }
            write(&mut out, &Record::<Value>::Done)?;
            eprintln!("msgarc-plugin-teams: {} lines written", records.len() + 1);
            Ok(())
        }
        Op::Annotate => annotate(&mut out),
        Op::Attachment | Op::Discard => {
            Err("this plugin keeps no originals of attachments".to_string())
        }
    }
}

/// Answers `annotate`: the category of every stored item that follows the request line on stdin,
/// in the order of the items, then `done`.
fn annotate(out: &mut impl Write) -> Result<(), String> {
    for line in std::io::stdin().lines() {
        let line = line.map_err(|e| format!("reading the stored items: {e}"))?;
        let record: Record<Value> =
            serde_json::from_str(&line).map_err(|e| format!("a stored item is not valid: {e}"))?;
        let Record::Item(item) = record else {
            return Err("annotate takes item lines only".to_string());
        };
        let category = category(&item);
        write(
            out,
            &Annotation::Category {
                id: item.id,
                category,
            },
        )?;
    }
    write(out, &Annotation::Done)
}

/// The request line on stdin; another protocol number fails.
fn request() -> Result<Request<Value>, String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("reading the request: {e}"))?;
    let request: Request<Value> =
        serde_json::from_str(&line).map_err(|e| format!("the request is not valid: {e}"))?;
    if request.protocol != PROTOCOL_VERSION {
        return Err(format!("protocol {} is not supported", request.protocol));
    }
    Ok(request)
}

/// Writes one line and flushes it; a failed write ends the plugin, since the host has given up on
/// the run.
fn write(out: &mut impl Write, value: &impl Serialize) -> Result<(), String> {
    let line = serde_json::to_string(value).expect("records serialize");
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| format!("writing to stdout: {e}"))
}

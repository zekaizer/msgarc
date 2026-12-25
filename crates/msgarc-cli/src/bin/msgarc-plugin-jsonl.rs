//! The reference source plugin: emits the records found in the `*.jsonl` files of a folder.
//!
//! It is the input device of the integration tests and a usable plugin for a source whose export is
//! converted to JSON Lines by other means. Input lines are records of protocol v2 (`item`, `delete`)
//! and are passed on byte for byte; the plugin adds the `cursor` and `done` records.
//!
//! Keys of `[source.config]`:
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `path` | required | Folder whose `*.jsonl` files are read in name order |
//! | `kind` | `"chat"` | The source kind that `describe` answers |
//! | `restrictions` | `[]` | The restrictions that `describe` answers, a list of names. Any other value fails every request |
//! | `cursor_every` | 1000 | A cursor follows at least this many lines |
//! | `synthetic_ids` | false | Lines are items without `id`; one is built from container, time, sender and text |
//! | `read` | false | The plugin answers `read`: it adds the `id` of each item as its `ref`, and the text it answers is that of the last line with the `id` |
//! | `categories` | `[]` | Rules that give an item its category: `{ category = "auto/bot", sender = "..." }` or `text = "..."`, a part of the sender name or of the text. The first rule that matches decides; an item that none matches keeps the `category` of its line |
//!
//! With `categories` the plugin answers `annotate`, so that the rules reach the items already stored.
//!
//! An attachment of an item may name its original: `"stored": "referenced"` with a `ref` that is the
//! path of a file below `path`, with `/` between its parts. The plugin answers `attachment` with that
//! file and never changes it.
//!
//! Files are read in name order and are expected to grow only at the end. A last line without a line
//! ending is passed on only when it is complete JSON, so that a file still being written does not fail
//! the run. The cursor names the file it
//! stands in, with its size and a hash of its head; if that file is gone, shorter or different, the
//! plugin starts from the beginning again. A file that sorts before the cursor file is not seen.
//!
//! For tests: `blobs` names a folder of originals that the plugin treats as its own, each file named
//! by its hash. The plugin then answers `attachment` for a `ref` that is a hash, and `discard`, as a
//! plugin that owns its originals does.
//!
//! For tests: `fail_after_records`, `hold_after_records` with `hold_until` (a file the plugin waits for), `omit_done`,
//! `line_after_done` and `describe_protocol` make the plugin misbehave at a chosen point.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use msgarc_protocol::{
    Capabilities, Describe, Missing, Op, PROTOCOL_VERSION, Part, Request, TextLine,
};
use serde_json::{Value, json};

/// How much of a file's head identifies it.
const HEAD_BYTES: u64 = 4096;

fn main() {
    if let Err(message) = run() {
        eprintln!("msgarc-plugin-jsonl: {message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let request = msgarc_protocol::request()?;
    let config = &request.config;
    // Ignored, the old key would leave the source without its restrictions.
    if !config["labels"].is_null() {
        return Err("the key labels is called restrictions".into());
    }
    // Refused for every op: read as no restrictions, a value of another type would store the items
    // without them.
    let restrictions: Vec<String> = match config.get("restrictions") {
        None => Vec::new(),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| "restrictions must be a list of names")?,
    };
    let rules = rules(config)?;
    let mut out = Output {
        out: std::io::stdout().lock(),
        written: 0,
        fail_after: integer(config, "fail_after_records"),
    };
    match request.op {
        Op::Describe => {
            out.fail_after = None;
            let describe = Describe {
                protocol: integer(config, "describe_protocol")
                    .map_or(PROTOCOL_VERSION, |p| p as u32),
                name: "jsonl".to_string(),
                kind: config["kind"].as_str().unwrap_or("chat").to_string(),
                restrictions,
                capabilities: Capabilities {
                    incremental: true,
                    deletes: true,
                    attachments: true,
                    discard: config["blobs"].is_string(),
                    annotate: !rules.is_empty(),
                    read: reads(config),
                },
                annotator: (!rules.is_empty()).then(|| config["categories"].to_string()),
            };
            out.record(
                serde_json::to_string(&describe)
                    .expect("describe serializes")
                    .as_bytes(),
            );
            out.flush();
            Ok(())
        }
        Op::Fetch => fetch(&request, &rules, &mut out),
        Op::Attachment => {
            out.fail_after = None;
            attachment(&request, &mut out)
        }
        Op::Annotate => {
            for line in std::io::stdin().lock().lines() {
                let line = line.map_err(|e| format!("reading the stored items: {e}"))?;
                let item: Value = serde_json::from_str(&line)
                    .map_err(|e| format!("a stored item is not valid: {e}"))?;
                let mut answer = json!({"type": "category", "id": item["id"]});
                if let Some(category) = category(&rules, &item) {
                    answer["category"] = json!(category);
                }
                out.record(answer.to_string().as_bytes());
            }
            if !config["omit_done"].as_bool().unwrap_or(false) {
                out.record(br#"{"type": "done"}"#);
            }
            out.flush();
            Ok(())
        }
        Op::Read => {
            let texts = texts(&request)?;
            let hold_after = integer(config, "hold_after_records");
            let mut answered = 0;
            msgarc_protocol::answer_read(&mut out.out, |reference| {
                if out.fail_after == Some(answered) {
                    std::process::exit(3);
                }
                if hold_after == Some(answered) {
                    hold(None);
                }
                answered += 1;
                match texts.get(reference) {
                    Some(text) => TextLine::Text { text: text.clone() },
                    None => TextLine::Error {
                        code: Missing::Gone,
                        msg: "no line has this id".to_string(),
                    },
                }
            })
        }
        Op::Discard => {
            out.fail_after = None;
            let blobs = config["blobs"]
                .as_str()
                .ok_or("this plugin owns no originals")?;
            let mut bytes = 0;
            for hash in &request.hashes {
                if !msgarc_protocol::is_hash(hash) {
                    return Err("the request names a hash that this plugin did not write".into());
                }
                let path = Path::new(blobs).join(hash);
                if let Ok(meta) = std::fs::metadata(&path) {
                    std::fs::remove_file(&path)
                        .map_err(|e| format!("deleting {}: {e}", path.display()))?;
                    bytes += meta.len();
                }
            }
            out.record(
                serde_json::to_string(&msgarc_protocol::Discarded { bytes })
                    .expect("the answer serializes")
                    .as_bytes(),
            );
            out.flush();
            Ok(())
        }
    }
}

/// The bytes of one `data` line: 64 KiB of base64. The host holds a few lines at a time, so the
/// line is what bounds its memory. A multiple of three, so that only the last line is padded.
const DATA_BYTES: usize = 48 * 1024;

/// Answers `attachment` with the file that `ref` names below the source's folder.
fn attachment(request: &Request<Value>, out: &mut Output) -> Result<(), String> {
    let folder = Path::new(
        request.config["path"]
            .as_str()
            .ok_or("config.path is required")?,
    );
    let reference = request.reference.as_deref().unwrap_or_default();
    // An owned original of the test configuration: the ref is its hash.
    let owned = request.config["blobs"]
        .as_str()
        .filter(|_| msgarc_protocol::is_hash(reference));
    let (folder, reference) = match owned {
        Some(blobs) => (Path::new(blobs), reference),
        None => (folder, reference),
    };
    let relative = Path::new(reference);
    // A ref comes from an input line. It names a file below the folder and nothing else.
    let below = !reference.is_empty()
        && !reference.contains('\\')
        && relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    if !below {
        return Err("the ref is not the path of a file below the source's folder".to_string());
    }
    let mut part = |part: &Part| {
        out.record(
            serde_json::to_string(part)
                .expect("a part serializes")
                .as_bytes(),
        )
    };
    let path = folder.join(relative);
    let mut file = match std::fs::File::open(&path) {
        Ok(file) if path.is_file() => file,
        Ok(_) => return Err("the ref does not name a file".to_string()),
        Err(e) => {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                Missing::Gone
            } else {
                Missing::Unavailable
            };
            part(&Part::Error {
                code,
                msg: format!("the file of the attachment: {e}"),
            });
            out.flush();
            return Ok(());
        }
    };
    let mut buffer = vec![0; DATA_BYTES];
    loop {
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("reading {}: {e}", path.display())),
            }
        }
        if filled == 0 {
            break;
        }
        let base64 = base64::engine::general_purpose::STANDARD.encode(&buffer[..filled]);
        part(&Part::Data { base64 });
    }
    part(&Part::Done);
    out.flush();
    Ok(())
}

/// Whether the configuration has the plugin answer `read`.
fn reads(config: &Value) -> bool {
    config["read"].as_bool().unwrap_or(false)
}

/// The text of every item below the source's folder, by its id.
fn texts(request: &Request<Value>) -> Result<HashMap<String, String>, String> {
    let folder = PathBuf::from(
        request.config["path"]
            .as_str()
            .ok_or("config.path is required")?,
    );
    let mut texts = HashMap::new();
    for name in names(&folder)? {
        let content = std::fs::read_to_string(folder.join(&name))
            .map_err(|e| format!("reading {name}: {e}"))?;
        for line in content.lines() {
            let Ok(item) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let (Some(id), Some(text)) = (item["id"].as_str(), item["text"].as_str()) {
                texts.insert(id.to_string(), text.to_string());
            }
        }
    }
    Ok(texts)
}

/// The `*.jsonl` files of `folder` in name order.
fn names(folder: &Path) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .map_err(|e| format!("reading {}: {e}", folder.display()))?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".jsonl"))
        .collect();
    names.sort();
    Ok(names)
}

fn integer(config: &Value, key: &str) -> Option<u64> {
    config[key].as_u64()
}

/// Where the next run continues: lines of `file` before `line` and every file before `file` are done.
#[derive(serde::Serialize, serde::Deserialize)]
struct Cursor {
    file: String,
    size: u64,
    head: String,
    line: u64,
}

/// The hash of the first `HEAD_BYTES` of a file that had `size` bytes when the cursor was taken.
/// Bytes appended later do not change it.
fn head_hash(path: &Path, size: u64) -> std::io::Result<String> {
    let mut head = Vec::new();
    std::fs::File::open(path)?
        .take(size.min(HEAD_BYTES))
        .read_to_end(&mut head)?;
    Ok(blake3::hash(&head).to_hex().to_string())
}

/// The writer of records. A failed write means the host is gone, so the plugin exits at once.
struct Output<'a> {
    out: std::io::StdoutLock<'a>,
    written: u64,
    /// Test hook: exit with code 3 instead of writing the record after this many.
    fail_after: Option<u64>,
}

impl Output<'_> {
    fn record(&mut self, line: &[u8]) {
        if self.fail_after == Some(self.written) {
            self.flush();
            std::process::exit(3);
        }
        let written = self
            .out
            .write_all(line)
            .and_then(|()| self.out.write_all(b"\n"));
        if written.is_err() {
            std::process::exit(1);
        }
        self.written += 1;
    }

    fn flush(&mut self) {
        if self.out.flush().is_err() {
            std::process::exit(1);
        }
    }
}

/// Writes nothing until the file `until` exists, or forever without one. A test decides when the
/// plugin goes on by creating the file, so no test has to guess how long a pause must be.
fn hold(until: Option<&Path>) {
    while until.is_none_or(|path| !path.exists()) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A `categories` entry: the category, and the part of the sender name or of the text that an item
/// has to hold.
struct Rule {
    category: String,
    sender: Option<String>,
    text: Option<String>,
}

fn rules(config: &Value) -> Result<Vec<Rule>, String> {
    let Some(entries) = config["categories"].as_array() else {
        return Ok(Vec::new());
    };
    entries
        .iter()
        .map(|entry| {
            let part = |key: &str| entry[key].as_str().map(str::to_string);
            let rule = Rule {
                category: part("category").unwrap_or_default(),
                sender: part("sender"),
                text: part("text"),
            };
            if msgarc_protocol::category_parts(&rule.category).is_none() {
                return Err(format!("categories: {:?} is not a category", rule.category));
            }
            if rule.sender.is_none() && rule.text.is_none() {
                return Err("categories: a rule needs sender or text".to_string());
            }
            Ok(rule)
        })
        .collect()
}

/// The category of an item record: that of the first rule it meets, else the one its line states.
fn category(rules: &[Rule], item: &Value) -> Option<String> {
    let holds = |wanted: &Option<String>, field: &Value| {
        wanted
            .as_deref()
            .is_none_or(|wanted| field.as_str().is_some_and(|field| field.contains(wanted)))
    };
    rules
        .iter()
        .find(|rule| {
            holds(&rule.sender, &item["sender"]["name"]) && holds(&rule.text, &item["text"])
        })
        .map(|rule| rule.category.clone())
        .or_else(|| item["category"].as_str().map(str::to_string))
}

fn fetch(request: &Request<Value>, rules: &[Rule], out: &mut Output) -> Result<(), String> {
    let config = &request.config;
    let folder = PathBuf::from(config["path"].as_str().ok_or("config.path is required")?);
    let cursor_every = integer(config, "cursor_every").unwrap_or(1000).max(1);
    let synthetic = config["synthetic_ids"].as_bool().unwrap_or(false);
    let hold_after = integer(config, "hold_after_records");
    let hold_until = config["hold_until"].as_str().map(PathBuf::from);

    let files = names(&folder)?;

    // The cursor is honored only while the file it names is still the file it was taken in.
    let resume = request
        .cursor
        .as_ref()
        .and_then(|value| serde_json::from_value::<Cursor>(value.clone()).ok())
        .filter(|cursor| {
            let path = folder.join(&cursor.file);
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            files.contains(&cursor.file)
                && size >= cursor.size
                && head_hash(&path, cursor.size).is_ok_and(|head| head == cursor.head)
        });

    let mut since_cursor = 0;
    let mut last = None;
    for name in &files {
        let skip = match &resume {
            Some(cursor) if name < &cursor.file => continue,
            Some(cursor) if name == &cursor.file => cursor.line,
            _ => 0,
        };
        let path = folder.join(name);
        let content =
            std::fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let size = content.len() as u64;
        let head = blake3::hash(&content[..content.len().min(HEAD_BYTES as usize)])
            .to_hex()
            .to_string();
        let cursor_at = |line: u64| {
            serde_json::to_value(Cursor {
                file: name.clone(),
                size,
                head: head.clone(),
                line,
            })
            .map(|value| json!({"type": "cursor", "value": value}).to_string())
            .expect("a cursor serializes")
        };

        // In synthetic id mode, lines of one container and time form a batch that a cursor never splits:
        // the ordinal that tells identical messages apart is counted from the start of the batch.
        let mut batch_key = None;
        let mut ordinals: HashMap<String, u32> = HashMap::new();
        let mut line_number = 0;
        // Lines that end with a line ending. A last line without one may still be being written. It is
        // emitted only when it is already a complete JSON value, and the cursor stays in front of it
        // either way, so that the next run reads it again.
        let mut complete = 0;
        for line in content.split_inclusive(|&byte| byte == b'\n') {
            line_number += 1;
            let terminated = line.ends_with(b"\n");
            complete += u64::from(terminated);
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line_number <= skip || line.is_empty() {
                continue;
            }
            if !terminated && serde_json::from_slice::<Value>(line).is_err() {
                break;
            }
            let mut emitted = line.to_vec();
            if synthetic {
                let mut item: Value = serde_json::from_slice(line)
                    .map_err(|e| format!("{name} line {line_number}: {e}"))?;
                let key = format!("{}\u{1f}{}", item["container"]["id"], item["ts"]);
                if batch_key.as_ref() != Some(&key) {
                    if since_cursor >= cursor_every {
                        out.record(cursor_at(line_number - 1).as_bytes());
                        out.flush();
                        since_cursor = 0;
                    }
                    batch_key = Some(key.clone());
                    ordinals.clear();
                }
                let identity = format!(
                    "{key}\u{1f}{}\u{1f}{}",
                    item["sender"]["name"], item["text"]
                );
                let hash = blake3::hash(identity.as_bytes()).to_hex();
                let ordinal = ordinals.entry(identity).or_insert(0);
                item["id"] = json!(format!("{}:{ordinal}", &hash[..32]));
                *ordinal += 1;
                emitted = item.to_string().into_bytes();
            }
            if !rules.is_empty() || reads(config) {
                let mut record: Value = serde_json::from_slice(&emitted)
                    .map_err(|e| format!("{name} line {line_number}: {e}"))?;
                if record["type"] == "item" {
                    if let Some(category) = category(rules, &record) {
                        record["category"] = json!(category);
                    }
                    if reads(config) {
                        record["ref"] = record["id"].clone();
                    }
                    emitted = record.to_string().into_bytes();
                }
            }
            if hold_after == Some(out.written) {
                out.flush();
                hold(hold_until.as_deref());
            }
            out.record(&emitted);
            since_cursor += 1;
            if !synthetic && since_cursor >= cursor_every {
                out.record(cursor_at(line_number).as_bytes());
                out.flush();
                since_cursor = 0;
            }
        }
        last = Some(cursor_at(complete));
    }
    // The final cursor makes the next run start where this one ended.
    if let Some(cursor) = last.filter(|_| since_cursor > 0 || resume.is_none()) {
        out.record(cursor.as_bytes());
    }
    if !config["omit_done"].as_bool().unwrap_or(false) {
        out.record(br#"{"type": "done"}"#);
    }
    if config["line_after_done"].as_bool().unwrap_or(false) {
        out.record(br#"{"type": "log", "level": "info", "msg": "too late"}"#);
    }
    out.flush();
    Ok(())
}

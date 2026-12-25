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
//! A key that is in neither table, here or below, and a value of the wrong type fail every request,
//! `describe` included, with a message that names the key.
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
//! For tests:
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `blobs` | none | A folder of originals that the plugin treats as its own, each file named by its hash. The plugin then answers `attachment` for a `ref` that is a hash, and `discard`, as a plugin that owns its originals does |
//! | `fail_after_records` | none | The plugin exits with code 3 instead of writing the record after this many |
//! | `hold_after_records` | none | The plugin writes nothing after this many records until the file `hold_until` exists |
//! | `hold_until` | none | The file that `hold_after_records` waits for; without it the plugin waits forever |
//! | `omit_done` | false | The answer to `fetch` or `annotate` has no `done` record |
//! | `line_after_done` | false | The answer to `fetch` has a `log` record after `done` |
//! | `describe_protocol` | 2 | The protocol that `describe` answers |

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use msgarc_protocol::{
    Capabilities, DATA_BYTES, Describe, Missing, Op, PROTOCOL_VERSION, Part, Request, TextLine,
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
    let config = Config::parse(request.config.clone())?;
    let mut out = Output {
        out: std::io::stdout().lock(),
        written: 0,
        fail_after: config.fail_after_records,
    };
    match request.op {
        Op::Describe => {
            out.fail_after = None;
            let describe = Describe {
                protocol: config.describe_protocol,
                name: "jsonl".to_string(),
                kind: config.kind.clone(),
                restrictions: config.restrictions.clone(),
                capabilities: Capabilities {
                    incremental: true,
                    deletes: true,
                    attachments: true,
                    discard: config.blobs.is_some(),
                    annotate: !config.rules.is_empty(),
                    read: config.read,
                },
                annotator: config.annotator.clone(),
            };
            out.record(
                serde_json::to_string(&describe)
                    .expect("describe serializes")
                    .as_bytes(),
            );
            out.flush();
            Ok(())
        }
        Op::Fetch => fetch(&request, &config, &mut out),
        Op::Attachment => {
            out.fail_after = None;
            attachment(&request, &config, &mut out)
        }
        Op::Annotate => {
            for line in std::io::stdin().lock().lines() {
                let line = line.map_err(|e| format!("reading the stored items: {e}"))?;
                let item: Value = serde_json::from_str(&line)
                    .map_err(|e| format!("a stored item is not valid: {e}"))?;
                let mut answer = json!({"type": "category", "id": item["id"]});
                if let Some(category) = category(&config.rules, &item) {
                    answer["category"] = json!(category);
                }
                out.record(answer.to_string().as_bytes());
            }
            if !config.omit_done {
                out.record(br#"{"type": "done"}"#);
            }
            out.flush();
            Ok(())
        }
        Op::Read => {
            let texts = texts(&config.path)?;
            let mut answered = 0;
            msgarc_protocol::answer_read(&mut out.out, |reference| {
                if out.fail_after == Some(answered) {
                    std::process::exit(3);
                }
                if config.hold_after_records == Some(answered) {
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
            let blobs = config
                .blobs
                .as_deref()
                .ok_or("this plugin owns no originals")?;
            let mut bytes = 0;
            for hash in &request.hashes {
                if !msgarc_protocol::is_hash(hash) {
                    return Err("the request names a hash that this plugin did not write".into());
                }
                let path = blobs.join(hash);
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

/// `[source.config]`, read once for every op. A key the plugin does not know and a value of the
/// wrong type fail every request: read as its default, a `restrictions` of the wrong type would
/// store the items without the restrictions meant for them.
struct Config {
    path: PathBuf,
    kind: String,
    restrictions: Vec<String>,
    cursor_every: u64,
    synthetic_ids: bool,
    read: bool,
    rules: Vec<Rule>,
    /// The text of `categories`, when it holds rules.
    annotator: Option<String>,
    blobs: Option<PathBuf>,
    fail_after_records: Option<u64>,
    hold_after_records: Option<u64>,
    hold_until: Option<PathBuf>,
    omit_done: bool,
    line_after_done: bool,
    describe_protocol: u32,
}

/// The keys of `[source.config]`, each with whatever value it has: `Config::parse` reads a value
/// by its key's own rule, so that a wrong one is named. An unknown key fails here.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    path: Option<Value>,
    kind: Option<Value>,
    restrictions: Option<Value>,
    cursor_every: Option<Value>,
    synthetic_ids: Option<Value>,
    read: Option<Value>,
    categories: Option<Value>,
    blobs: Option<Value>,
    fail_after_records: Option<Value>,
    hold_after_records: Option<Value>,
    hold_until: Option<Value>,
    omit_done: Option<Value>,
    line_after_done: Option<Value>,
    describe_protocol: Option<Value>,
    /// The name of `restrictions` in protocol 1, refused by name.
    labels: Option<Value>,
}

/// A key's name and its value, None when the key is absent.
type Key = (&'static str, Option<Value>);

/// The name of a member of `Raw` comes from the member, so the two cannot differ.
macro_rules! key {
    ($raw:ident.$name:ident) => {
        (stringify!($name), $raw.$name)
    };
}

impl Config {
    fn parse(value: Value) -> Result<Config, String> {
        let invalid = |e: String| format!("[source.config] is not valid: {e}");
        let raw: Raw = serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
        Config::check(raw).map_err(invalid)
    }

    fn check(raw: Raw) -> Result<Config, String> {
        if raw.labels.is_some() {
            return Err("the key labels is called restrictions".to_string());
        }
        let annotator = raw.categories.as_ref().map(Value::to_string);
        let rules = rules(key!(raw.categories))?;
        let describe_protocol = match whole(key!(raw.describe_protocol), 0)? {
            None => PROTOCOL_VERSION,
            Some(protocol) => u32::try_from(protocol).map_err(|_| {
                format!("describe_protocol must be a protocol number, not {protocol}")
            })?,
        };
        Ok(Config {
            path: PathBuf::from(text(key!(raw.path))?.ok_or("path is missing")?),
            kind: text(key!(raw.kind))?.unwrap_or_else(|| "chat".to_string()),
            restrictions: names(key!(raw.restrictions))?,
            cursor_every: whole(key!(raw.cursor_every), 1)?.unwrap_or(1000),
            synthetic_ids: flag(key!(raw.synthetic_ids))?,
            read: flag(key!(raw.read))?,
            annotator: annotator.filter(|_| !rules.is_empty()),
            rules,
            blobs: text(key!(raw.blobs))?.map(PathBuf::from),
            fail_after_records: whole(key!(raw.fail_after_records), 0)?,
            hold_after_records: whole(key!(raw.hold_after_records), 0)?,
            hold_until: text(key!(raw.hold_until))?.map(PathBuf::from),
            omit_done: flag(key!(raw.omit_done))?,
            line_after_done: flag(key!(raw.line_after_done))?,
            describe_protocol,
        })
    }
}

fn text((name, value): Key) -> Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(format!("{name} must be text, not {}", shown(&other))),
    }
}

fn flag((name, value): Key) -> Result<bool, String> {
    match value {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(flag),
        Some(other) => Err(format!(
            "{name} must be true or false, not {}",
            shown(&other)
        )),
    }
}

fn whole((name, value): Key, least: u64) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.as_u64() {
        Some(number) if number >= least => Ok(Some(number)),
        _ if least == 0 => Err(format!(
            "{name} must be a whole number, not {}",
            shown(&value)
        )),
        _ => Err(format!(
            "{name} must be a whole number of at least {least}, not {}",
            shown(&value)
        )),
    }
}

fn names((name, value): Key) -> Result<Vec<String>, String> {
    let wrong = |shown: String| format!("{name} must be a list of names, not {shown}");
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(list)) => list
            .into_iter()
            .map(|item| match item {
                Value::String(name) => Ok(name),
                other => Err(wrong(format!("a list that holds {}", shown(&other)))),
            })
            .collect(),
        Some(other) => Err(wrong(shown(&other))),
    }
}

/// A value of the wrong type as a message shows it: a number or a boolean, the start of a text,
/// or the kind of anything larger.
fn shown(value: &Value) -> String {
    match value {
        Value::Array(_) => "a list".to_string(),
        Value::Object(_) => "a table".to_string(),
        Value::String(text) => format!("{:?}", text.chars().take(40).collect::<String>()),
        other => other.to_string(),
    }
}

/// Answers `attachment` with the file that `ref` names below the source's folder.
fn attachment(request: &Request<Value>, config: &Config, out: &mut Output) -> Result<(), String> {
    let reference = request.reference.as_deref().unwrap_or_default();
    // An owned original of the test configuration: the ref is its hash.
    let folder = match &config.blobs {
        Some(blobs) if msgarc_protocol::is_hash(reference) => blobs,
        _ => &config.path,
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

/// The text of every item below the source's folder, by its id.
fn texts(folder: &Path) -> Result<HashMap<String, String>, String> {
    let mut texts = HashMap::new();
    for name in files(folder)? {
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
fn files(folder: &Path) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .map_err(|e| format!("reading {}: {e}", folder.display()))?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".jsonl"))
        .collect();
    names.sort();
    Ok(names)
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

fn rules((name, value): Key) -> Result<Vec<Rule>, String> {
    let wrong = |shown: String| format!("{name} must be a list of tables, not {shown}");
    let entries = match value {
        None => return Ok(Vec::new()),
        Some(Value::Array(entries)) => entries,
        Some(other) => return Err(wrong(shown(&other))),
    };
    entries
        .iter()
        .enumerate()
        .map(|(at, entry)| {
            let Value::Object(entry) = entry else {
                return Err(wrong(format!("a list that holds {}", shown(entry))));
            };
            let (mut category, mut sender, mut text) = (None, None, None);
            for (key, value) in entry {
                let part = match key.as_str() {
                    "category" => &mut category,
                    "sender" => &mut sender,
                    "text" => &mut text,
                    _ => {
                        return Err(format!(
                            "{name}: rule {} has the key {key:?}; a rule has category, sender and text",
                            at + 1
                        ));
                    }
                };
                let Value::String(value) = value else {
                    return Err(format!(
                        "{name}: rule {}: {key} must be text, not {}",
                        at + 1,
                        shown(value)
                    ));
                };
                *part = Some(value.clone());
            }
            let rule = Rule {
                category: category.unwrap_or_default(),
                sender,
                text,
            };
            if msgarc_protocol::category_parts(&rule.category).is_none() {
                return Err(format!("{name}: {:?} is not a category", rule.category));
            }
            if rule.sender.is_none() && rule.text.is_none() {
                return Err(format!("{name}: a rule needs sender or text"));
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

fn fetch(request: &Request<Value>, config: &Config, out: &mut Output) -> Result<(), String> {
    let folder = &config.path;
    let cursor_every = config.cursor_every;
    let synthetic = config.synthetic_ids;
    let rules = &config.rules;

    let files = files(folder)?;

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
            if !rules.is_empty() || config.read {
                let mut record: Value = serde_json::from_slice(&emitted)
                    .map_err(|e| format!("{name} line {line_number}: {e}"))?;
                if record["type"] == "item" {
                    if let Some(category) = category(rules, &record) {
                        record["category"] = json!(category);
                    }
                    if config.read {
                        record["ref"] = record["id"].clone();
                    }
                    emitted = record.to_string().into_bytes();
                }
            }
            if config.hold_after_records == Some(out.written) {
                out.flush();
                hold(config.hold_until.as_deref());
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
    if !config.omit_done {
        out.record(br#"{"type": "done"}"#);
    }
    if config.line_after_done {
        out.record(br#"{"type": "log", "level": "info", "msg": "too late"}"#);
    }
    out.flush();
    Ok(())
}

//! The PST source plugin (R20, ADR 0006): reads archived Outlook mail from PST files in place and
//! writes it as items of protocol v2. `msgarc-plugin-pst --stats FILE...` counts what the files
//! hold without showing any of it. The keys of `[source.config]` and the cursor are described in
//! `docs/design/plugins.md`, "Mail plugins".

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use base64::Engine;
use encoding_rs::Encoding;
use msgarc_plugin_mail::category::{Rule, Rules};
use msgarc_plugin_mail::{CURSOR_EVERY, mail};
use msgarc_protocol::{
    Capabilities, Describe, Missing, Op, PROTOCOL_VERSION, Part, Record, Stored, TextLine, log,
    request, write,
};
use outlook_pst::ltp::prop_context::PropertyValue;
use outlook_pst::ltp::table_context::TableContext;
use outlook_pst::messaging::attachment::{
    AnsiAttachment, Attachment, AttachmentData, UnicodeAttachment,
};
use outlook_pst::messaging::folder::Folder;
use outlook_pst::messaging::message::{AnsiMessage, Message, UnicodeMessage};
use outlook_pst::messaging::store::{AnsiStore, Store, UnicodeStore};
use outlook_pst::ndb::node_id::NodeId;
use outlook_pst::{AnsiPstFile, UnicodePstFile};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CURSOR_VERSION: u32 = 2;

/// The part of a file whose hash tells whether the file changed.
const HEAD_BYTES: u64 = 64 * 1024;

/// FILETIME counts 100 ns from 1601-01-01; this many seconds lie between that and 1970-01-01.
const FILETIME_TO_UNIX: i64 = 11_644_473_600;

/// The `ATTACH_METHOD` of a mail attached as a message.
const EMBEDDED_MESSAGE: &str = "5";

/// MAPI property tags (MS-OXPROPS).
mod tag {
    pub const MESSAGE_CLASS: u16 = 0x001A;
    pub const SUBJECT: u16 = 0x0037;
    pub const CLIENT_SUBMIT_TIME: u16 = 0x0039;
    pub const SENT_REPRESENTING_NAME: u16 = 0x0042;
    pub const SENT_REPRESENTING_EMAIL: u16 = 0x0065;
    pub const CONVERSATION_INDEX: u16 = 0x0071;
    pub const TRANSPORT_MESSAGE_HEADERS: u16 = 0x007D;
    pub const RECIPIENT_TYPE: u16 = 0x0C15;
    pub const SENDER_NAME: u16 = 0x0C1A;
    pub const SENDER_ADDRESS_TYPE: u16 = 0x0C1E;
    pub const SENDER_EMAIL: u16 = 0x0C1F;
    pub const MESSAGE_DELIVERY_TIME: u16 = 0x0E06;
    pub const ATTACH_SIZE: u16 = 0x0E20;
    pub const BODY: u16 = 0x1000;
    pub const RTF_COMPRESSED: u16 = 0x1009;
    pub const HTML: u16 = 0x1013;
    pub const INTERNET_MESSAGE_ID: u16 = 0x1035;
    pub const INTERNET_REFERENCES: u16 = 0x1039;
    pub const IN_REPLY_TO: u16 = 0x1042;
    pub const DISPLAY_NAME: u16 = 0x3001;
    pub const ADDRESS_TYPE: u16 = 0x3002;
    pub const EMAIL_ADDRESS: u16 = 0x3003;
    pub const CREATION_TIME: u16 = 0x3007;
    pub const CONTAINER_CLASS: u16 = 0x3613;
    pub const ATTACH_FILENAME: u16 = 0x3704;
    pub const ATTACH_METHOD: u16 = 0x3705;
    pub const ATTACH_LONG_FILENAME: u16 = 0x3707;
    pub const ATTACH_MIME_TAG: u16 = 0x370E;
    pub const SMTP_ADDRESS: u16 = 0x39FE;
    pub const INTERNET_CPID: u16 = 0x3FDE;
    pub const MESSAGE_CODEPAGE: u16 = 0x3FFD;
    pub const SENDER_SMTP_ADDRESS: u16 = 0x5D01;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    paths: Vec<String>,
    /// Whether a folder of `paths` is read with its subfolders.
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    include_deleted: bool,
    #[serde(default)]
    restrictions: Vec<String>,
    /// Rules that give a mail its category; they come before the built-in ones.
    #[serde(default)]
    categories: Vec<Rule>,
    /// Whether the built-in rules apply to a mail that no rule of `categories` matches.
    #[serde(default = "yes")]
    default_categories: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    v: u32,
    /// By the key of the file, which a move or a new name does not change.
    files: BTreeMap<String, Position>,
}

/// How far a file was read: the next row to read, by the folder's number in reading order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Position {
    folder: usize,
    row: usize,
    done: bool,
}

/// The cursor of version 1, which named a file by its path and kept what its key is made of.
#[derive(Deserialize)]
struct PathCursor {
    files: BTreeMap<String, PathPosition>,
}

#[derive(Deserialize)]
struct PathPosition {
    size: u64,
    head: String,
    folder: usize,
    row: usize,
    done: bool,
}

impl Cursor {
    fn read(stored: Option<Value>) -> Result<Cursor, String> {
        let stored = match stored {
            None | Some(Value::Null) => json!({"v": CURSOR_VERSION, "files": {}}),
            Some(stored) => stored,
        };
        let cursor = if stored["v"] == 1 {
            serde_json::from_value(stored).map(|old: PathCursor| Cursor {
                v: CURSOR_VERSION,
                files: old
                    .files
                    .into_values()
                    .map(|at| {
                        let position = Position {
                            folder: at.folder,
                            row: at.row,
                            done: at.done,
                        };
                        (file_key(at.size, &at.head), position)
                    })
                    .collect(),
            })
        } else {
            serde_json::from_value::<Cursor>(stored)
        };
        cursor
            .ok()
            .filter(|cursor| cursor.v == CURSOR_VERSION)
            .ok_or_else(|| {
                "the cursor is not one this plugin wrote; run a full re-ingest (--full)".to_string()
            })
    }
}

fn yes() -> bool {
    true
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.first().map(String::as_str) == Some("--stats") {
        stats(&args[1..])
    } else {
        run()
    };
    if let Err(message) = result {
        eprintln!("msgarc-plugin-pst: {message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let request = request()?;
    let config: Config = serde_json::from_value(request.config)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let rules = Rules::new(config.categories.clone(), config.default_categories)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let mut out = std::io::stdout().lock();
    match request.op {
        Op::Describe => {
            let describe = Describe {
                protocol: PROTOCOL_VERSION,
                name: "pst".to_string(),
                kind: "email".to_string(),
                restrictions: config.restrictions,
                capabilities: Capabilities {
                    incremental: true,
                    deletes: false,
                    attachments: true,
                    discard: false,
                    annotate: true,
                    read: true,
                },
                annotator: Some(rules.annotator()),
            };
            write(&mut out, &describe)
        }
        Op::Fetch => {
            let mut cursor = Cursor::read(request.cursor)?;
            for file in files(&config.paths, config.recursive)? {
                fetch_file(&file, &config, &rules, &mut cursor, &mut out)?;
            }
            write(&mut out, &Record::<Value>::Done)
        }
        Op::Attachment => {
            let reference = request.reference.unwrap_or_default();
            let sent = Library::new(&config).attachment(&reference, |bytes| {
                for chunk in bytes.chunks(DATA_BYTES) {
                    let base64 = base64::engine::general_purpose::STANDARD.encode(chunk);
                    write(&mut out, &Part::Data { base64 })?;
                }
                write(&mut out, &Part::Done)
            });
            match sent {
                Ok(sent) => sent,
                Err((code, msg)) => write(&mut out, &Part::Error { code, msg }),
            }
        }
        Op::Discard => Err("this plugin keeps no originals of its own".to_string()),
        Op::Annotate => msgarc_plugin_mail::annotate(&rules, &mut out),
        Op::Read => {
            let mut library = Library::new(&config);
            msgarc_protocol::answer_read(&mut out, |reference| match library.text(reference) {
                Ok(text) => TextLine::Text { text },
                Err((code, msg)) => TextLine::Error { code, msg },
            })
        }
    }
}

/// The bytes of one `data` line. A multiple of three, so that only the last line is padded.
const DATA_BYTES: usize = 48 * 1024;

/// The PST files of `paths`: each file as it is, and the `*.pst` files of each folder in name order,
/// where `recursive` those of its subfolders after its own.
fn files(paths: &[String], recursive: bool) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for path in paths {
        let path = PathBuf::from(path);
        let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.is_dir() {
            folder_files(&path, recursive, &mut files)?;
        } else {
            files.push(path);
        }
    }
    Ok(files)
}

fn folder_files(folder: &Path, recursive: bool, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut found = Vec::new();
    let mut folders = Vec::new();
    let entries = std::fs::read_dir(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        // A link to a folder is not followed - it could lead back up.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            folders.push(path);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pst"))
            && path.is_file()
        {
            found.push(path);
        }
    }
    found.sort();
    files.extend(found);
    if recursive {
        folders.sort();
        for folder in folders {
            folder_files(&folder, recursive, files)?;
        }
    }
    Ok(())
}

/// What names a file wherever it lies, from its size and the hash of its head.
fn file_key(size: u64, head: &str) -> String {
    blake3::hash(format!("{size}:{head}").as_bytes()).to_hex()[..16].to_string()
}

/// The key of `file`.
fn identity(file: &Path) -> Result<String, String> {
    let mut handle = std::fs::File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let size = handle
        .metadata()
        .map_err(|e| format!("{}: {e}", file.display()))?
        .len();
    let mut head = Vec::new();
    (&mut handle)
        .take(HEAD_BYTES)
        .read_to_end(&mut head)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(file_key(size, &blake3::hash(&head).to_hex()[..32]))
}

/// A mail folder of a store and its path below the top of the file.
struct MailFolder {
    path: String,
    folder: Rc<dyn Folder>,
    deleted: bool,
}

/// An open PST file. The reader gives the data of an attachment for the concrete formats only.
enum Pst {
    Unicode(Rc<UnicodeStore>),
    Ansi(Rc<AnsiStore>),
}

impl Pst {
    fn open(file: &Path) -> Result<Pst, String> {
        let opened = match UnicodePstFile::open(file) {
            Ok(pst) => UnicodeStore::read(Rc::new(pst)).map(Pst::Unicode),
            Err(_) => AnsiPstFile::open(file)
                .and_then(|pst| AnsiStore::read(Rc::new(pst)))
                .map(Pst::Ansi),
        };
        opened.map_err(|e| format!("{}: not a readable PST file: {e}", file.display()))
    }

    fn store(&self) -> Rc<dyn Store> {
        match self {
            Pst::Unicode(store) => store.clone(),
            Pst::Ansi(store) => store.clone(),
        }
    }

    fn message(&self, node: u32) -> std::io::Result<Rc<dyn Message>> {
        let store = self.store();
        let entry = store.properties().make_entry_id(NodeId::from(node))?;
        store.open_message(&entry, None)
    }

    fn attachment(&self, message: u32, node: u32) -> std::io::Result<Rc<dyn Attachment>> {
        let entry = self
            .store()
            .properties()
            .make_entry_id(NodeId::from(message))?;
        let node = NodeId::from(node);
        // Without properties: the message is opened for its attachment only.
        Ok(match self {
            Pst::Unicode(store) => {
                let message = UnicodeMessage::read(store.clone(), &entry, Some(&[]))?;
                UnicodeAttachment::read(message, node, None)?
            }
            Pst::Ansi(store) => {
                let message = AnsiMessage::read(store.clone(), &entry, Some(&[]))?;
                AnsiAttachment::read(message, node, None)?
            }
        })
    }
}

/// Why a read of the PST reader panicked. outlook-pst indexes without bounds checks where a broken
/// file says where its data lies.
const BROKEN: &str = "the reader failed on broken data";

/// A PST file whose reads turn a panic of the reader into an error. A panic leaves the reader's lock
/// poisoned, so the file is opened again after one.
struct Guarded {
    file: PathBuf,
    pst: Pst,
}

impl Guarded {
    fn open(file: &Path) -> Result<Guarded, String> {
        let pst = std::panic::catch_unwind(|| Pst::open(file)).unwrap_or_else(|_| {
            Err(format!(
                "{}: not a readable PST file: {BROKEN}",
                file.display()
            ))
        })?;
        Ok(Guarded {
            file: file.to_path_buf(),
            pst,
        })
    }

    fn read<T>(&mut self, read: impl FnOnce(&Pst) -> std::io::Result<T>) -> std::io::Result<T> {
        std::panic::catch_unwind(AssertUnwindSafe(|| read(&self.pst))).unwrap_or_else(|_| {
            if let Ok(Ok(pst)) = std::panic::catch_unwind(|| Pst::open(&self.file)) {
                self.pst = pst;
            }
            Err(std::io::Error::other(BROKEN))
        })
    }
}

/// Reads again what the refs of `fetch` name: `<file key>:<message>` the text of a mail, and
/// `<file key>:<message>:<attachment>` the data of an attachment, the last two as node ids.
struct Library<'a> {
    config: &'a Config,
    /// The files of the configuration by key, listed when the first ref comes.
    files: Option<HashMap<String, PathBuf>>,
    open: HashMap<String, Guarded>,
}

/// Why a ref cannot be read. The reason names no file.
type Unread = (Missing, String);

impl Library<'_> {
    fn new(config: &Config) -> Library<'_> {
        Library {
            config,
            files: None,
            open: HashMap::new(),
        }
    }

    fn pst(&mut self, key: &str) -> Result<&mut Guarded, Unread> {
        if self.open.contains_key(key) {
            return Ok(self.open.get_mut(key).expect("looked up above"));
        }
        let config = self.config;
        let files = self.files.get_or_insert_with(|| {
            // One path that is away does not hide the files of the others.
            config
                .paths
                .iter()
                .filter_map(|path| files(std::slice::from_ref(path), config.recursive).ok())
                .flatten()
                .filter_map(|file| Some((identity(&file).ok()?, file)))
                .collect()
        });
        let unavailable = |msg: &str| (Missing::Unavailable, msg.to_string());
        let file = files
            .get(key)
            .ok_or_else(|| unavailable("the file is not among the paths, or it changed"))?;
        let pst = Guarded::open(file).map_err(|_| unavailable("the file cannot be read now"))?;
        Ok(self.open.entry(key.to_string()).or_insert(pst))
    }

    fn text(&mut self, reference: &str) -> Result<String, Unread> {
        let (key, message) = reference.split_once(':').unwrap_or((reference, ""));
        let pst = self.pst(key)?;
        let gone = |reason: String| (Missing::Gone, reason);
        let node = message
            .parse()
            .map_err(|_| gone("the ref names no message".to_string()))?;
        let read = pst.read(|pst| Ok(item(&pst.message(node)?, "", "", Vec::new())));
        let (item, _, _) = read
            .map_err(|e| gone(format!("the message is not readable: {e}")))?
            .ok_or_else(|| gone("the message has no time".to_string()))?;
        Ok(item.text)
    }

    /// What `send` gives for the data of the attachment `reference`.
    fn attachment<T>(
        &mut self,
        reference: &str,
        send: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, Unread> {
        let gone = |reason: &str| (Missing::Gone, reason.to_string());
        let mut parts = reference.split(':');
        let pst = self.pst(parts.next().unwrap_or_default())?;
        let mut node = || parts.next().and_then(|part| part.parse().ok());
        let (Some(message), Some(attachment)) = (node(), node()) else {
            return Err(gone("the ref names no attachment"));
        };
        let attachment = pst
            .read(|pst| pst.attachment(message, attachment))
            .map_err(|e| gone(&format!("the attachment is not readable: {e}")))?;
        match attachment.data() {
            Some(AttachmentData::Binary(data)) => Ok(send(data.buffer())),
            _ => Err(gone("the attachment has no data of its own")),
        }
    }
}

/// The mail folders of `pst` in reading order: depth first, in the order the file lists them; and
/// how many folders could not be opened, which are passed over with their subfolders.
fn folders(pst: &mut Guarded) -> Result<(Vec<MailFolder>, usize), String> {
    let store = pst.pst.store();
    let properties = store.properties();
    let root = properties
        .ipm_sub_tree_entry_id()
        .map_err(|e| format!("the file has no top folder: {e}"))?;
    let wastebasket = properties
        .ipm_wastebasket_entry_id()
        .ok()
        .map(|entry| entry.node_id());
    let top = pst
        .read(|pst| open_folder(pst, root.node_id()))
        .map_err(|e| format!("opening the top folder: {e}"))?;
    let mut walk = Walk {
        pst,
        wastebasket,
        seen: HashSet::from([u32::from(root.node_id())]),
        out: Vec::new(),
        unreadable: 0,
    };
    walk.walk(&top);
    Ok((walk.out, walk.unreadable))
}

/// The folder `node` with its tables read now, which the reader would read at their first use: within
/// a guarded read, a panic while reading them counts against this folder.
fn open_folder(pst: &Pst, node: NodeId) -> std::io::Result<Rc<dyn Folder>> {
    let store = pst.store();
    let folder = store.open_folder(&store.properties().make_entry_id(node)?)?;
    folder.contents_table();
    folder.hierarchy_table();
    Ok(folder)
}

/// The deepest folder that is read, in levels below the top of the file: the deepest folder
/// hierarchy of an Exchange Online mailbox.
const MAX_FOLDER_DEPTH: usize = 300;

/// The walk through the folders of a file. A folder is entered once, so that a hierarchy table that
/// lists a folder above it ends.
struct Walk<'a> {
    pst: &'a mut Guarded,
    wastebasket: Option<NodeId>,
    seen: HashSet<u32>,
    out: Vec<MailFolder>,
    unreadable: usize,
}

/// A folder that a hierarchy table lists, still to be read: its node, the path of the folder that
/// lists it, whether that one is in Deleted Items, and its level below the top of the file.
struct Below {
    node: u32,
    parent: String,
    deleted: bool,
    depth: usize,
}

impl Walk<'_> {
    /// Reads `top` and the folders below it, each before its subfolders and in the order its parent
    /// lists them. The folders still to be read are on a stack of the walk's own, since a broken
    /// file can chain folders deeper than the thread's stack goes. A folder deeper than
    /// `MAX_FOLDER_DEPTH` is not readable, with its subfolders.
    fn walk(&mut self, top: &Rc<dyn Folder>) {
        let mut next = Vec::new();
        self.enter(top, String::new(), false, 0, &mut next);
        while let Some(below) = next.pop() {
            if !self.seen.insert(below.node) {
                continue;
            }
            let node = NodeId::from(below.node);
            let opened = match below.depth {
                ..=MAX_FOLDER_DEPTH => self.pst.read(|pst| open_folder(pst, node)).ok(),
                _ => None,
            };
            let Some(folder) = opened else {
                self.unreadable += 1;
                continue;
            };
            let name = folder.properties().display_name().unwrap_or_default();
            let path = if below.parent.is_empty() {
                name
            } else {
                format!("{}/{name}", below.parent)
            };
            let deleted = below.deleted || self.wastebasket == Some(node);
            self.enter(&folder, path, deleted, below.depth, &mut next);
        }
    }

    /// Takes `folder` when it holds mail, and puts its subfolders on `next`, the first on top.
    fn enter(
        &mut self,
        folder: &Rc<dyn Folder>,
        path: String,
        deleted: bool,
        depth: usize,
        next: &mut Vec<Below>,
    ) {
        let class = folder
            .properties()
            .get(tag::CONTAINER_CLASS)
            .and_then(|value| text(value, 0));
        let mail = class.as_deref().is_none_or(|class| {
            let class = class.to_ascii_lowercase();
            class.starts_with("ipf.note") || class.starts_with("ipf.imap")
        });
        if let Some(hierarchy) = folder.hierarchy_table() {
            let below: Vec<u32> = hierarchy
                .rows_matrix()
                .map(|row| u32::from(row.id()))
                .collect();
            next.extend(below.into_iter().rev().map(|node| Below {
                node,
                parent: path.clone(),
                deleted,
                depth: depth + 1,
            }));
        }
        if mail && folder.contents_table().is_some() {
            self.out.push(MailFolder {
                path,
                folder: folder.clone(),
                deleted,
            });
        }
    }
}

fn fetch_file(
    file: &Path,
    config: &Config,
    rules: &Rules,
    cursor: &mut Cursor,
    out: &mut impl Write,
) -> Result<(), String> {
    // A file that cannot be read is passed over and tried again next run, so that one broken
    // archive does not stop the others.
    let key = match identity(file) {
        Ok(key) => key,
        Err(e) => return log(out, "warn", &format!("skipped: {e}")),
    };
    let start = match cursor.files.get(&key) {
        Some(at) if at.done => return Ok(()),
        Some(at) => (at.folder, at.row),
        None => (0, 0),
    };
    let (mut pst, (folders, unreadable)) = match Guarded::open(file).and_then(|mut pst| {
        let folders = folders(&mut pst)?;
        Ok((pst, folders))
    }) {
        Ok(opened) => opened,
        Err(e) => return log(out, "warn", &format!("skipped {}: {e}", file.display())),
    };
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if unreadable > 0 {
        log(
            out,
            "warn",
            &format!("{unreadable} folders in {name} are not readable; passed over"),
        )?;
    }
    let mut since = 0;
    for (f, folder) in folders.iter().enumerate() {
        if folder.deleted && !config.include_deleted {
            continue;
        }
        let Some(contents) = folder.folder.contents_table() else {
            continue;
        };
        for (r, row) in contents.rows_matrix().enumerate() {
            if (f, r) < start {
                continue;
            }
            let node = u32::from(row.id());
            let read = pst.read(|pst| {
                let message = pst.message(node)?;
                if !is_mail(&message) {
                    return Ok(None);
                }
                let mut warnings = Vec::new();
                let attachments = attachments(pst, &message, (&key, node), &name, &mut warnings);
                let item = item(&message, &folder.path, &name, attachments);
                Ok(Some((item, warnings)))
            });
            match read {
                Ok(None) => {}
                Ok(Some((item, warnings))) => {
                    for warning in warnings {
                        log(out, "warn", &warning)?;
                    }
                    match item {
                        None => log(
                            out,
                            "warn",
                            &format!("a message in {name} has no time; skipped"),
                        )?,
                        Some((mut item, cut, rtf_only)) => {
                            if cut {
                                log(out, "warn", &format!("a body in {name} was cut"))?;
                            }
                            if rtf_only {
                                log(
                                    out,
                                    "warn",
                                    &format!(
                                        "a message in {name} has only an RTF body; its text is empty"
                                    ),
                                )?;
                            }
                            item.category = rules.category(&item);
                            item.reference = Some(format!("{key}:{node}"));
                            write(out, &Record::Item(Box::new(item)))?;
                        }
                    }
                }
                Err(e) => log(
                    out,
                    "warn",
                    &format!("a message in {name} is not readable: {e}"),
                )?,
            }
            since += 1;
            if since % CURSOR_EVERY == 0 {
                cursor.files.insert(
                    key.clone(),
                    Position {
                        folder: f,
                        row: r + 1,
                        done: false,
                    },
                );
                write(out, &json!({"type": "cursor", "value": cursor}))?;
            }
        }
    }
    cursor.files.insert(
        key,
        Position {
            folder: 0,
            row: 0,
            done: true,
        },
    );
    write(out, &json!({"type": "cursor", "value": cursor}))
}

/// Whether `message` is mail or a meeting message, the classes this plugin reads.
fn is_mail(message: &Rc<dyn Message>) -> bool {
    let class = message
        .properties()
        .get(tag::MESSAGE_CLASS)
        .and_then(|value| text(value, 0))
        .unwrap_or_default()
        .to_ascii_lowercase();
    class.starts_with("ipm.note") || class.starts_with("ipm.schedule.meeting")
}

/// The item of a mail message, whether its body was cut, and whether it had only an RTF body. No
/// item for a message without any time.
fn item(
    message: &Rc<dyn Message>,
    mailbox: &str,
    file: &str,
    attachments: Vec<msgarc_protocol::Attachment>,
) -> Option<(msgarc_protocol::Item<Value>, bool, bool)> {
    let properties = message.properties();
    let code_page = code_page(message);
    let get = |id: u16| properties.get(id).and_then(|value| text(value, code_page));
    let ts = [
        tag::CLIENT_SUBMIT_TIME,
        tag::MESSAGE_DELIVERY_TIME,
        tag::CREATION_TIME,
    ]
    .into_iter()
    .find_map(|id| match properties.get(id) {
        Some(PropertyValue::Time(filetime)) => time(*filetime),
        _ => None,
    })?;
    let (body, rtf_only) = body(message, code_page);
    let subject = get(tag::SUBJECT).map(|subject| normalized_subject(&subject));
    let sender_address = sender_address(message, code_page);
    let sender_name = get(tag::SENDER_NAME).or_else(|| get(tag::SENT_REPRESENTING_NAME));
    let (to, cc) = recipients(message, code_page);
    let headers = get(tag::TRANSPORT_MESSAGE_HEADERS).map(String::into_bytes);
    let parts = mail::Parts {
        message_id: get(tag::INTERNET_MESSAGE_ID).map(|id| bare(&id)),
        in_reply_to: get(tag::IN_REPLY_TO).map(|id| bare(&id)),
        references: get(tag::INTERNET_REFERENCES)
            .map(|refs| refs.split_whitespace().map(bare).collect())
            .unwrap_or_default(),
        // A sent mail has no header block; Outlook keeps the index of every mail as a property.
        thread_index: match properties.get(tag::CONVERSATION_INDEX) {
            Some(PropertyValue::Binary(index)) => Some(index.buffer().to_vec()),
            _ => headers.as_deref().and_then(mail::thread_index_in),
        },
        fallback: [
            ts.clone(),
            sender_address.clone().unwrap_or_default().to_lowercase(),
            subject.clone().unwrap_or_default(),
            body.as_ref().map(mail::Body::text).unwrap_or_default(),
        ],
        sender_name,
        sender_address,
        ts,
        subject,
        body: body.into_iter().collect(),
        attachments,
        to,
        cc,
        folder: mailbox.to_string(),
        headers,
        extra: serde_json::Map::from_iter([
            ("mailbox".to_string(), json!(mailbox)),
            ("pst".to_string(), json!(file)),
        ]),
    };
    let (item, cut) = mail::assemble(parts);
    Some((item, cut, rtf_only))
}

/// A message id without its angle brackets.
fn bare(id: &str) -> String {
    id.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_string()
}

/// PR_SUBJECT may begin with a marker character and the length of its prefix (MS-OXCMSG 2.2.1.46).
fn normalized_subject(subject: &str) -> String {
    match subject.strip_prefix('\u{1}') {
        Some(rest) => rest.chars().skip(1).collect(),
        None => subject.to_string(),
    }
}

/// The code page of a message's 8-bit strings and HTML body.
fn code_page(message: &Rc<dyn Message>) -> u32 {
    [tag::INTERNET_CPID, tag::MESSAGE_CODEPAGE]
        .into_iter()
        .find_map(|id| match message.properties().get(id) {
            Some(PropertyValue::Integer32(cp)) => u32::try_from(*cp).ok(),
            _ => None,
        })
        .unwrap_or(1252)
}

fn encoding(code_page: u32) -> &'static Encoding {
    let label = match code_page {
        65001 => "utf-8",
        949 | 51949 => "euc-kr",
        932 => "shift_jis",
        50220..=50222 => "iso-2022-jp",
        51932 => "euc-jp",
        936 => "gbk",
        54936 => "gb18030",
        950 => "big5",
        1200 => "utf-16le",
        1201 => "utf-16be",
        20866 => "koi8-r",
        21866 => "koi8-u",
        874 | 1250..=1258 => {
            return Encoding::for_label(format!("windows-{code_page}").as_bytes())
                .unwrap_or(encoding_rs::WINDOWS_1252);
        }
        28591..=28606 => {
            return Encoding::for_label(format!("iso-8859-{}", code_page - 28590).as_bytes())
                .unwrap_or(encoding_rs::WINDOWS_1252);
        }
        _ => "windows-1252",
    };
    Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::WINDOWS_1252)
}

/// A string property; 8-bit strings and binary values in `code_page`.
fn text(value: &PropertyValue, code_page: u32) -> Option<String> {
    let text = match value {
        PropertyValue::Unicode(value) => String::from_utf16_lossy(value.buffer()),
        PropertyValue::String8(value) => decode(value.buffer(), code_page),
        PropertyValue::Binary(value) => decode(value.buffer(), code_page),
        _ => return None,
    };
    Some(text.trim_end_matches('\0').to_string())
}

/// `bytes` in `code_page`. encoding_rs has no ISO-2022-KR (50225).
fn decode(bytes: &[u8], code_page: u32) -> String {
    match code_page {
        50225 => mail::iso_2022_kr(bytes),
        _ => encoding(code_page).decode(bytes).0.into_owned(),
    }
}

/// A FILETIME in RFC 3339, when the host reads it.
fn time(filetime: i64) -> Option<String> {
    let seconds = filetime.div_euclid(10_000_000) - FILETIME_TO_UNIX;
    let nanos = (filetime.rem_euclid(10_000_000) * 100) as i32;
    jiff::Timestamp::new(seconds, nanos)
        .ok()
        .map(|ts| ts.to_string())
}

/// The plain body, else the HTML body, a blank one counting as absent; and whether only an RTF
/// body was there.
fn body(message: &Rc<dyn Message>, code_page: u32) -> (Option<mail::Body>, bool) {
    let properties = message.properties();
    let get = |id: u16| {
        properties
            .get(id)
            .and_then(|value| text(value, code_page))
            .filter(|text| !text.trim().is_empty())
    };
    if let Some(body) = get(tag::BODY) {
        return (Some(mail::Body::Text(body)), false);
    }
    if let Some(html) = get(tag::HTML) {
        return (Some(mail::Body::Html(html)), false);
    }
    (None, properties.get(tag::RTF_COMPRESSED).is_some())
}

fn sender_address(message: &Rc<dyn Message>, code_page: u32) -> Option<String> {
    let properties = message.properties();
    let get = |id: u16| properties.get(id).and_then(|value| text(value, code_page));
    let smtp = get(tag::SENDER_ADDRESS_TYPE).is_some_and(|t| t.eq_ignore_ascii_case("SMTP"));
    if smtp {
        get(tag::SENDER_EMAIL)
    } else {
        // An Exchange sender: the SMTP address Outlook stored beside the X.500 one, if any.
        get(tag::SENDER_SMTP_ADDRESS)
            .or_else(|| get(tag::SENT_REPRESENTING_EMAIL).filter(|address| address.contains('@')))
    }
    .filter(|address| !address.is_empty())
}

/// The rows of a table as property maps, each with its row id.
fn rows(table: &Rc<dyn TableContext>, code_page: u32) -> Vec<(u32, BTreeMap<u16, String>)> {
    let context = table.context();
    table
        .rows_matrix()
        .filter_map(|row| {
            let values = row.columns(context).ok()?;
            Some((
                u32::from(row.id()),
                context
                    .columns()
                    .iter()
                    .zip(values)
                    .filter_map(|(column, value)| {
                        let value = table
                            .read_column(value.as_ref()?, column.prop_type())
                            .ok()?;
                        let text = match &value {
                            PropertyValue::Integer32(n) => n.to_string(),
                            other => text(other, code_page)?,
                        };
                        Some((column.prop_id(), text))
                    })
                    .collect(),
            ))
        })
        .collect()
}

/// The To and Cc recipients, with their SMTP address when Outlook kept one.
fn recipients(message: &Rc<dyn Message>, code_page: u32) -> (Vec<mail::Person>, Vec<mail::Person>) {
    let (mut to, mut cc) = (Vec::new(), Vec::new());
    let Some(table) = message.recipient_table() else {
        return (to, cc);
    };
    for (_, row) in rows(table, code_page) {
        let address = row.get(&tag::SMTP_ADDRESS).cloned().or_else(|| {
            row.get(&tag::ADDRESS_TYPE)
                .filter(|t| t.eq_ignore_ascii_case("SMTP"))
                .and(row.get(&tag::EMAIL_ADDRESS).cloned())
        });
        let person = mail::Person {
            name: row.get(&tag::DISPLAY_NAME).cloned(),
            address,
        };
        match row.get(&tag::RECIPIENT_TYPE).map(String::as_str) {
            Some("1") => to.push(person),
            Some("2") => cc.push(person),
            _ => {}
        }
    }
    (to, cc)
}

/// The attachments of `message`, the node `node` of the file with the key `key`. Each is opened, since the table
/// holds neither its type nor its exact size. One without data of its own, such as a mail attached
/// as a message, is described and cannot be read back. One that cannot be opened adds a warning.
fn attachments(
    pst: &Pst,
    message: &Rc<dyn Message>,
    (key, node): (&str, u32),
    file: &str,
    warnings: &mut Vec<String>,
) -> Vec<msgarc_protocol::Attachment> {
    let Some(table) = message.attachment_table() else {
        return Vec::new();
    };
    let code_page = code_page(message);
    let mut attachments = Vec::new();
    for (id, row) in rows(table, code_page) {
        let mut attachment = msgarc_protocol::Attachment {
            name: row
                .get(&tag::ATTACH_LONG_FILENAME)
                .or_else(|| row.get(&tag::ATTACH_FILENAME))
                .cloned()
                .unwrap_or_else(|| "attachment".to_string()),
            size: row.get(&tag::ATTACH_SIZE).and_then(|s| s.parse().ok()),
            ..Default::default()
        };
        if row.get(&tag::ATTACH_METHOD).map(String::as_str) == Some(EMBEDDED_MESSAGE) {
            attachments.push(attachment);
            continue;
        }
        match pst.attachment(node, id) {
            Ok(opened) => {
                attachment.mime = opened
                    .properties()
                    .get(tag::ATTACH_MIME_TAG)
                    .and_then(|value| text(value, code_page))
                    .filter(|mime| !mime.is_empty());
                if let Some(AttachmentData::Binary(data)) = opened.data() {
                    attachment.size = Some(data.buffer().len() as u64);
                    attachment.hash = Some(blake3::hash(data.buffer()).to_hex().to_string());
                    attachment.stored = Some(Stored::Referenced);
                    attachment.reference = Some(format!("{key}:{node}:{id}"));
                }
            }
            Err(e) => warnings.push(format!("an attachment in {file} is not readable: {e}")),
        }
        attachments.push(attachment);
    }
    attachments
}

/// Counts what `paths` hold, without a subject, a name or a body.
fn stats(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("usage: msgarc-plugin-pst --stats FILE_OR_FOLDER...".to_string());
    }
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    let mut years: Option<(i16, i16)> = None;
    // The Message-IDs of the replies, and the In-Reply-To of each mail without References. They are
    // matched once every file is read: a parent may come after its reply or in another file.
    let mut replies: HashSet<String> = HashSet::new();
    let mut parents: Vec<String> = Vec::new();
    let files = files(paths, false)?;
    for file in &files {
        let Ok((mut pst, (folders, unreadable))) = Guarded::open(file).and_then(|mut pst| {
            let folders = folders(&mut pst)?;
            Ok((pst, folders))
        }) else {
            *counts.entry("files not readable").or_default() += 1;
            continue;
        };
        *counts.entry("folders not readable").or_default() += unreadable as u64;
        for folder in folders {
            *counts.entry("folders").or_default() += 1;
            let Some(contents) = folder.folder.contents_table() else {
                continue;
            };
            for row in contents.rows_matrix() {
                let Ok(message) = pst.read(|pst| pst.message(u32::from(row.id()))) else {
                    *counts.entry("messages not readable").or_default() += 1;
                    continue;
                };
                if !is_mail(&message) {
                    *counts.entry("other items (not mail)").or_default() += 1;
                    continue;
                }
                let mut count = |key| *counts.entry(key).or_default() += 1;
                count("messages");
                if folder.deleted {
                    count("in Deleted Items");
                }
                let properties = message.properties();
                let code_page = code_page(&message);
                let get = |id: u16| {
                    properties
                        .get(id)
                        .and_then(|value| text(value, code_page))
                        .filter(|text| !text.trim().is_empty())
                };
                let has = |id: u16| get(id).is_some();
                if has(tag::INTERNET_MESSAGE_ID) {
                    count("with Message-ID");
                }
                if has(tag::IN_REPLY_TO) {
                    count("with In-Reply-To");
                }
                if has(tag::INTERNET_REFERENCES) {
                    count("with References");
                }
                if has(tag::IN_REPLY_TO) || has(tag::INTERNET_REFERENCES) {
                    replies.extend(get(tag::INTERNET_MESSAGE_ID).map(|id| bare(&id)));
                }
                if let Some(parent) = get(tag::IN_REPLY_TO)
                    && !has(tag::INTERNET_REFERENCES)
                {
                    count("with In-Reply-To but no References");
                    parents.push(bare(&parent));
                }
                if has(tag::TRANSPORT_MESSAGE_HEADERS) {
                    count("with internet headers");
                }
                if message
                    .attachment_table()
                    .is_some_and(|table| table.rows_matrix().next().is_some())
                {
                    count("with attachments");
                }
                count(if has(tag::BODY) {
                    "body plain text"
                } else if has(tag::HTML) {
                    "body HTML only"
                } else if properties.get(tag::RTF_COMPRESSED).is_some() {
                    "body RTF only"
                } else {
                    "body none"
                });
                let kind = properties
                    .get(tag::SENDER_ADDRESS_TYPE)
                    .and_then(|value| text(value, code_page))
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                count(match kind.as_str() {
                    "SMTP" => "sender SMTP",
                    "EX" if has(tag::SENDER_SMTP_ADDRESS) => "sender Exchange with SMTP address",
                    "EX" => "sender Exchange",
                    _ => "sender unknown",
                });
                if let Some(year) = [tag::CLIENT_SUBMIT_TIME, tag::MESSAGE_DELIVERY_TIME]
                    .into_iter()
                    .find_map(|id| match properties.get(id) {
                        Some(PropertyValue::Time(t)) => time(*t),
                        _ => None,
                    })
                    .and_then(|ts| ts.get(..4)?.parse::<i16>().ok())
                {
                    years = Some(years.map_or((year, year), |(a, b)| (a.min(year), b.max(year))));
                }
            }
        }
    }
    let cut_off = parents
        .iter()
        .filter(|parent| replies.contains(*parent))
        .count();
    counts.insert(
        "with In-Reply-To but no References, to a reply in the files",
        cut_off as u64,
    );
    let mut out = std::io::stdout().lock();
    let mut line = |text: String| writeln!(out, "{text}").map_err(|e| format!("writing: {e}"));
    line(format!("files: {}", files.len()))?;
    for key in [
        "files not readable",
        "folders",
        "folders not readable",
        "messages",
        "messages not readable",
        "other items (not mail)",
        "in Deleted Items",
        "with Message-ID",
        "with In-Reply-To",
        "with References",
        "with In-Reply-To but no References",
        "with In-Reply-To but no References, to a reply in the files",
        "with internet headers",
        "with attachments",
        "body plain text",
        "body HTML only",
        "body RTF only",
        "body none",
        "sender SMTP",
        "sender Exchange",
        "sender Exchange with SMTP address",
        "sender unknown",
    ] {
        line(format!("{key}: {}", counts.get(key).copied().unwrap_or(0)))?;
    }
    if let Some((from, to)) = years {
        line(format!("years: {from}-{to}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use outlook_pst::ltp::prop_context::BinaryValue;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    /// Counts the bytes that the thread of a test holds.
    struct Counting;

    thread_local! {
        static HELD: Cell<usize> = const { Cell::new(0) };
    }

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = HELD.try_with(|held| held.set(held.get() + layout.size()));
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let _ = HELD.try_with(|held| held.set(held.get().saturating_sub(layout.size())));
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    fn held() -> usize {
        HELD.with(Cell::get)
    }

    #[test]
    fn an_attachment_is_sent_from_the_data_the_reader_holds() {
        use base64::Engine;
        const SIZE: usize = 2 * 1024 * 1024;
        let bytes: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let lines: Vec<&str> = encoded
            .as_bytes()
            .chunks(76)
            .map(|line| std::str::from_utf8(line).unwrap())
            .collect();
        let mail = format!(
            "Message-ID: <big@example.com>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 11:30:00 +0900\r\n\
             Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain\r\n\r\nbody\r\n--b1\r\n\
             Content-Type: application/octet-stream; name=\"big.bin\"\r\n\
             Content-Disposition: attachment; filename=\"big.bin\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{}\r\n--b1--\r\n",
            lines.join("\r\n")
        );
        let dir = tempfile::tempdir().unwrap();
        let mails = dir.path().join("Inbox");
        std::fs::create_dir(&mails).unwrap();
        std::fs::write(mails.join("0000.eml"), mail).unwrap();
        let file = dir.path().join("a.pst");
        let mut converter = pstsmith::convert::mail::Converter::create(
            pstsmith::convert::Output::File(file.clone()),
            &pstsmith::convert::ManifestOptions::default(),
        )
        .unwrap();
        converter.add_path(&mails).unwrap();
        converter.finish().unwrap();

        let config: Config = serde_json::from_value(json!({"paths": [file]})).unwrap();
        let rules = Rules::new(Vec::new(), true).unwrap();
        let mut cursor = Cursor::read(None).unwrap();
        let mut out = Vec::new();
        fetch_file(&file, &config, &rules, &mut cursor, &mut out).unwrap();
        let item: Value = out
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .find(|record| record["type"] == "item")
            .unwrap();
        let reference = item["attachments"][0]["ref"].as_str().unwrap().to_string();
        let nodes: Vec<u32> = reference
            .split(':')
            .skip(1)
            .map(|node| node.parse().unwrap())
            .collect();

        // The reader holds the data of an attachment it read; the plugin sends from there.
        let before = held();
        let (when_sent, sent) = Library::new(&config)
            .attachment(&reference, |data| {
                (held() - before, data == bytes.as_slice())
            })
            .unwrap();
        assert!(sent);
        let before = held();
        let pst = Pst::open(&file).unwrap();
        let attachment = pst.attachment(nodes[0], nodes[1]).unwrap();
        assert!(matches!(attachment.data(), Some(AttachmentData::Binary(_))));
        let by_the_reader = held() - before;
        assert!(
            when_sent < by_the_reader + SIZE / 2,
            "{when_sent} bytes held as the data was sent, {by_the_reader} by the reader"
        );
    }

    /// pstsmith writes every message with code page 65001, so a PST file of the tests cannot hold
    /// this one.
    #[test]
    fn code_page_50225_is_read_as_iso_2022_kr() {
        let html = b"<p>\x1b$)C\x0e0(;gGU4O4Y\x0f.</p>".to_vec();
        let value = PropertyValue::Binary(BinaryValue::new(html));
        assert_eq!(text(&value, 50225).as_deref(), Some("<p>감사합니다.</p>"));
    }
}

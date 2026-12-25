//! One mail as one item of protocol v2 (`docs/design/plugins.md`, "The mapping of a mail to an item").

use std::borrow::Cow;
use std::collections::HashSet;

use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use mail_parser::{
    AddressList, DateTime, Message, MessageParser, MessagePart, PartKind, TextList, html_to_text,
};
use msgarc_protocol::{Attachment, Container, Item, Recipient, Role, Sender, Stored};
use serde_json::{Value, json};

/// A body longer than this is cut, so that the item's line stays under the protocol's 8 MB.
pub const MAX_TEXT_CHARS: usize = 1_000_000;

/// Limits of the other fields. Even at their worst (every character escaped in JSON) they leave
/// room in the 8 MB line; the body is cut further when the whole still does not fit.
pub const MAX_NAME_CHARS: usize = 1_000;
const MAX_ADDRESSES: usize = 1_000;
const MAX_ADDRESS_CHARS: usize = 320;
/// Recipient names are cut shorter than other names: a mail may have 2,000 recipients and its line
/// must still fit.
const MAX_RECIPIENT_NAME_CHARS: usize = 200;
const MAX_ATTACHMENTS: usize = 1_000;
const MAX_ATTACHMENT_NAME_CHARS: usize = 255;
/// RFC 6838 allows 127 characters for a type and for a subtype.
const MAX_MIME_CHARS: usize = 255;
/// A message id longer than this is replaced by its hash. RFC 5322 caps a header line at 998
/// characters.
const MAX_ID_CHARS: usize = 1_000;
const MAX_HEADER_CHARS: usize = 100_000;

/// What a reply or forward prefix of a subject says of the mail.
#[derive(Clone, Copy, PartialEq)]
enum Prefix {
    Reply,
    Forward,
}

/// The words of the reply and forward prefixes removed from a subject to name its thread, in lower
/// case. A prefix is one of them, an optional count such as `[2]` or `(2)`, and a colon.
const PREFIXES: [(&str, Prefix); 10] = [
    ("re", Prefix::Reply),
    ("aw", Prefix::Reply),
    ("sv", Prefix::Reply),
    ("회신", Prefix::Reply),
    ("답장", Prefix::Reply),
    ("답변", Prefix::Reply),
    ("fw", Prefix::Forward),
    ("fwd", Prefix::Forward),
    ("wg", Prefix::Forward),
    ("전달", Prefix::Forward),
];

/// Lines from which the rest of a body is an earlier mail that Outlook-style clients quote.
const QUOTE_HEADERS: [&str; 2] = ["-----original message-----", "-----원본 메시지-----"];

/// The labels of a header block with which Outlook starts the earlier mail of a reply, in lower
/// case: a line with `from`, then within `HEADER_LINES` lines one with `sent` and one with either of
/// `rest`.
struct HeaderBlock {
    from: &'static str,
    sent: &'static str,
    rest: [&'static str; 2],
}

const HEADER_BLOCKS: [HeaderBlock; 2] = [
    HeaderBlock {
        from: "from:",
        sent: "sent:",
        rest: ["to:", "subject:"],
    },
    HeaderBlock {
        from: "보낸 사람:",
        sent: "보낸 날짜:",
        rest: ["받는 사람:", "제목:"],
    },
];

/// The lines after the `from` line in which the others of a header block are looked for.
const HEADER_LINES: usize = 5;

/// What a mail holds, from its MIME text or from the properties Outlook keeps, before the rules of
/// this module make an item of it.
pub struct Parts {
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    /// The ids of `References` in their order: the thread root first.
    pub references: Vec<String>,
    /// The conversation index that Outlook keeps for the mail, as `Thread-Index` carries it.
    pub thread_index: Option<Vec<u8>>,
    pub sender_name: Option<String>,
    pub sender_address: Option<String>,
    /// RFC 3339 that the host reads.
    pub ts: String,
    pub subject: Option<String>,
    /// The parts of the body in reading order, with the quoted earlier mail still in them.
    pub body: Vec<Body>,
    pub attachments: Vec<Attachment>,
    pub to: Vec<Person>,
    pub cc: Vec<Person>,
    /// The folder the mail was read from, such as `INBOX` or `Sent Items`.
    pub folder: String,
    /// The internet header block, as sent.
    pub headers: Option<Vec<u8>>,
    /// Identifies a mail without `Message-ID`: the same values give the same id on every run.
    pub fallback: [String; 4],
    /// What the source adds to `extra`, such as `mailbox`.
    pub extra: serde_json::Map<String, Value>,
}

/// A part of a mail's body that is text.
pub enum Body {
    Text(String),
    Html(String),
}

impl Body {
    /// The text of the part, an HTML part converted.
    pub fn text(&self) -> String {
        match self {
            Body::Text(text) => text.clone(),
            Body::Html(html) => html_to_text(html),
        }
    }
}

/// A recipient as the mail names it; either part may be missing.
pub struct Person {
    pub name: Option<String>,
    pub address: Option<String>,
}

/// The item of `raw`, a whole message as the server holds it, found in `mailbox`. The time is the
/// mail's `Date`, else `internal` (the IMAP server's INTERNALDATE in RFC 3339), else the date of
/// the newest `Received` header; without any of them there is no item. The second value is true
/// when the body was cut. With `originals`, every attachment within its size limit, if it has one, is stored there
/// before the item is returned.
pub fn item(
    raw: &[u8],
    mailbox: &str,
    internal: Option<&str>,
    originals: Option<&crate::Originals>,
) -> Result<Option<(Item<Value>, bool)>, String> {
    let parser = MessageParser::default();
    let Some(parsed) = parser.parse(raw) else {
        return Ok(None);
    };
    let headers = parsed.root_part().raw_headers().to_vec();
    // From the message as mail-parser reads it alone, so that the ids made before stay the same.
    let date = parsed.date().map(|d| d.to_rfc3339());
    let fallback = [
        addresses(parsed.from()).join(","),
        parsed.subject().unwrap_or_default().to_string(),
        parsed.body_text(0).unwrap_or_default().into_owned(),
    ];
    let message = match iso_2022_kr_words(raw, &parsed) {
        Some(readable) => match parser.parse_owned(readable) {
            Some(message) => message,
            None => return Ok(None),
        },
        None => parsed,
    };
    let from = message.from().and_then(|list| list.mailboxes().next());
    let ts = message
        .date()
        .and_then(readable)
        .or_else(|| internal.map(str::to_string))
        // The topmost header is the newest hop: the receiving server's time.
        .or_else(|| {
            message
                .all_received()
                .next()
                .and_then(|received| received.date())
                .and_then(readable)
        });
    let Some(ts) = ts else {
        return Ok(None);
    };
    // Without `Date`, the time of the item tells apart mails that are otherwise the same.
    let [from_addresses, subject, body_text] = fallback;
    let fallback = [
        date.unwrap_or_else(|| ts.clone()),
        from_addresses,
        subject,
        body_text,
    ];
    let mut attachments = Vec::new();
    for part in message.attachments().take(MAX_ATTACHMENTS) {
        let hash = match originals {
            Some(originals) => originals.keep(&part.decoded())?,
            None => None,
        };
        attachments.push(Attachment {
            name: part.attachment_name().unwrap_or("attachment").to_string(),
            mime: part.content_type().map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{sub}", ct.ctype()),
                None => ct.ctype().to_string(),
            }),
            size: Some(part.decoded_len() as u64),
            stored: hash.as_ref().map(|_| Stored::Owned),
            reference: hash.clone(),
            hash,
            inline: part.is_inline(),
            content_id: part.content_id().map(|id| first(id, MAX_ADDRESS_CHARS)),
        });
    }
    let text = |part: MessagePart| match part.content_type().and_then(|ct| ct.attribute("charset"))
    {
        Some(label) if is_iso_2022_kr(label) => Some(iso_2022_kr(&part.decoded())),
        _ => part.text().map(Cow::into_owned),
    };
    let words = |part: MessagePart| {
        let words = text(part).filter(|words| !words.trim().is_empty());
        match part.kind() {
            PartKind::Text => words.map(Body::Text),
            PartKind::Html => words.map(Body::Html),
            _ => None,
        }
    };
    // The alternatives whose plain version has words: their HTML version is not read.
    let plain: HashSet<u32> = message
        .text_body()
        .filter(|part| !part.in_html_body() && words(*part).is_some())
        .flat_map(alternatives)
        .collect();
    let body = message
        .root()
        .parts()
        .filter(|part| {
            part.in_text_body()
                || part.in_html_body() && !alternatives(*part).any(|id| plain.contains(&id))
        })
        .filter_map(words)
        .collect();
    let parts = Parts {
        message_id: message.message_id().map(str::to_string),
        in_reply_to: first_id(message.in_reply_to()),
        references: message
            .references()
            .map(|ids| ids.iter().map(str::to_string).collect())
            .unwrap_or_default(),
        thread_index: thread_index(&message),
        sender_name: from.and_then(|from| from.name()).map(str::to_string),
        sender_address: from.and_then(|from| from.address()).map(str::to_string),
        ts,
        subject: message.subject().map(str::to_string),
        attachments,
        to: people(message.to()),
        cc: people(message.cc()),
        folder: mailbox.to_string(),
        headers: Some(headers),
        fallback,
        body,
        extra: serde_json::Map::from_iter([("mailbox".to_string(), json!(mailbox))]),
    };
    Ok(Some(assemble(parts)))
}

/// The ids of the `multipart/alternative` parts around `part`.
fn alternatives(part: MessagePart) -> impl Iterator<Item = u32> {
    std::iter::successors(part.parent(), |part| part.parent())
        .filter(|part| part.is_content_type("multipart", "alternative"))
        .map(|part| part.id())
}

/// The item of `parts` by the rules of `docs/design/plugins.md`, "The mapping of a mail to an
/// item": the thread, the quotes, the bounds of every field. The second value is true when the
/// body was cut.
pub fn assemble(parts: Parts) -> (Item<Value>, bool) {
    let present = |id: Option<String>| id.filter(|id| !id.is_empty());
    let message_id = present(parts.message_id);
    let parent = present(parts.in_reply_to).map(bounded_id);
    let id = message_id
        .clone()
        .map(bounded_id)
        .unwrap_or_else(|| synthetic_id(&parts.fallback));
    let references: Vec<String> = parts
        .references
        .into_iter()
        .filter(|id| !id.is_empty())
        .map(bounded_id)
        .collect();
    let answers = !references.is_empty() || parent.is_some();
    let root = references
        .first()
        .cloned()
        .or_else(|| parent.clone())
        .unwrap_or_else(|| id.clone());
    let aliases = aliases(
        &root,
        &id,
        parent.as_deref(),
        &references,
        parts.thread_index.as_deref(),
    );
    let address = parts
        .sender_address
        .filter(|a| !a.is_empty())
        .map(|a| first(&a.to_lowercase(), MAX_ADDRESS_CHARS));
    let name = parts
        .sender_name
        .filter(|name| !name.trim().is_empty())
        .map(|name| first(&name, MAX_NAME_CHARS))
        .or_else(|| address.clone())
        .unwrap_or_default();
    let subject = parts.subject.map(|s| first(&s, MAX_NAME_CHARS));
    let lead = subject.as_deref().and_then(first_prefix);
    // The mail a forward carries is usually not in the archive as an item of its own.
    let forward = lead == Some(Prefix::Forward);
    // Outside a reply a quote is text: a newsletter or an announcement quotes with one.
    let reply = !forward && (answers || lead == Some(Prefix::Reply));
    let body: Vec<String> = parts
        .body
        .iter()
        .map(|part| match part {
            Body::Html(html) if reply => html_to_text(&blockquotes_marked(html)),
            part => part.text(),
        })
        .collect();
    let body = body.join("\n");
    let mut text = if reply {
        strip_quotes(&body)
    } else {
        body.lines()
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    };
    let mut cut = text.chars().count() > MAX_TEXT_CHARS;
    if cut {
        text = text.chars().take(MAX_TEXT_CHARS).collect();
    }
    let attachments = parts
        .attachments
        .into_iter()
        .take(MAX_ATTACHMENTS)
        .map(|attachment| Attachment {
            name: first(&attachment.name, MAX_ATTACHMENT_NAME_CHARS),
            mime: attachment.mime.map(|mime| first(&mime, MAX_MIME_CHARS)),
            ..attachment
        })
        .collect();
    let mut recipients = Vec::new();
    let mut extra_addresses = |role: Role, list: &[Person]| -> Vec<String> {
        let mut addresses = Vec::new();
        for person in list.iter().take(MAX_ADDRESSES) {
            let address =
                trimmed(&person.address).map(|a| first(&a.to_lowercase(), MAX_ADDRESS_CHARS));
            let name = trimmed(&person.name).map(|n| first(n, MAX_RECIPIENT_NAME_CHARS));
            if name.is_none() && address.is_none() {
                continue;
            }
            addresses.extend(address.clone());
            recipients.push(Recipient {
                role,
                name: name.filter(|name| Some(name) != address.as_ref()),
                address,
            });
        }
        addresses
    };
    let to = extra_addresses(Role::To, &parts.to);
    let cc = extra_addresses(Role::Cc, &parts.cc);
    let mut extra = serde_json::Map::from_iter([
        (
            "message_id".to_string(),
            json!(message_id.map(|id| first(&id, MAX_ID_CHARS))),
        ),
        ("to".to_string(), json!(to)),
        ("cc".to_string(), json!(cc)),
    ]);
    extra.extend(parts.extra);
    extra.insert(
        "headers".to_string(),
        json!(parts.headers.as_deref().map(header_block)),
    );
    let mut item = Item {
        id,
        reference: None,
        container: Container {
            id: root,
            aliases,
            name: subject.as_deref().map(thread_name),
        },
        sender: Sender { id: address, name },
        ts: parts.ts,
        seq: None,
        text,
        title: subject,
        reply_to: parent,
        attachments,
        recipients,
        folder: Some(first(&parts.folder, MAX_NAME_CHARS)).filter(|folder| !folder.is_empty()),
        extra: Some(Value::Object(extra)),
        restrictions: Vec::new(),
        category: None,
        edited_ts: None,
        reactions: None,
    };
    // The body gives way until the line fits; the other fields are bounded above.
    while line_len(&item) >= msgarc_protocol::MAX_LINE_BYTES && !item.text.is_empty() {
        let half = item.text.chars().count() / 2;
        item.text = item.text.chars().take(half).collect();
        cut = true;
    }
    (item, cut)
}

/// What names the thread of a mail besides `root`, each once: the mail itself, the mail it
/// answers, the conversation of `thread_index`, and the mails of `references` (ADR 0020).
fn aliases(
    root: &str,
    id: &str,
    parent: Option<&str>,
    references: &[String],
    thread_index: Option<&[u8]>,
) -> Vec<String> {
    let conversation = thread_index.and_then(conversation);
    let named = [id]
        .into_iter()
        .chain(parent)
        .chain(conversation.as_deref())
        .chain(references.iter().map(String::as_str));
    let mut aliases: Vec<String> = Vec::new();
    for name in named {
        if aliases.len() == MAX_ALIASES {
            break;
        }
        if name != root && !aliases.iter().any(|alias| alias == name) {
            aliases.push(name.to_string());
        }
    }
    aliases
}

/// The alias of the conversation of a `Thread-Index`: the GUID that ends its header of 22
/// bytes, which Outlook and Exchange repeat in every mail of the conversation. None for fewer
/// bytes.
fn conversation(thread_index: &[u8]) -> Option<String> {
    let guid = thread_index.get(6..22)?;
    let hex: String = guid.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("thread-index:{hex}"))
}

/// The aliases of the stored mail `item`, from its record alone: what `fetch` wrote of them, as
/// far as the header block that the record keeps says it.
pub fn stored_aliases(item: &Item<Value>) -> Vec<String> {
    let block = item
        .extra
        .as_ref()
        .and_then(|extra| extra["headers"].as_str())
        .unwrap_or_default();
    let message = MessageParser::default().parse(block.as_bytes());
    let references: Vec<String> = message
        .as_ref()
        .and_then(|message| message.references())
        .map(|ids| {
            ids.iter()
                .filter(|id| !id.is_empty())
                .map(|id| bounded_id(id.to_string()))
                .collect()
        })
        .unwrap_or_default();
    aliases(
        &item.container.id,
        &item.id,
        item.reply_to.as_deref(),
        &references,
        message.as_ref().and_then(thread_index).as_deref(),
    )
}

/// The bytes of the `Thread-Index` in the header block `headers`.
pub fn thread_index_in(headers: &[u8]) -> Option<Vec<u8>> {
    let message = MessageParser::default().parse(headers)?;
    thread_index(&message)
}

/// The bytes of `Thread-Index`, which is base64.
fn thread_index(message: &Message) -> Option<Vec<u8>> {
    let value = message.headers().get("Thread-Index")?.raw_value();
    let value: Vec<u8> = value
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    BASE64.decode(value).ok()
}

/// Base64 with or without its padding.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Changes whenever a stored mail may get other aliases, so that the host asks for them again.
pub const ALIASES_VERSION: u32 = 1;

/// The most aliases a mail states, so that its line stays bounded. A longer `References` loses
/// its newest ids, which the mails between name in turn.
const MAX_ALIASES: usize = 100;

fn line_len(item: &Item<Value>) -> usize {
    serde_json::to_string(item).map_or(usize::MAX, |line| line.len()) + r#"{"type":"item",}"#.len()
}

/// The first `n` characters of `text`.
fn first(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `date` in RFC 3339, when the host reads it as a time: a header can name the 31st of February.
fn readable(date: DateTime) -> Option<String> {
    let text = date.to_rfc3339();
    (date.is_valid() && text.parse::<jiff::Timestamp>().is_ok()).then_some(text)
}

/// The header block as sent, encoded words and all, with LF line ends, cut at `MAX_HEADER_CHARS`.
pub fn header_block(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw).replace("\r\n", "\n");
    first(text.trim_end(), MAX_HEADER_CHARS)
}

/// The text of ISO-2022-KR bytes (RFC 1557), which mail-parser does not read. Between SO and SI
/// they are KS X 1001 with the high bit cleared; set again, they are EUC-KR.
pub fn iso_2022_kr(bytes: &[u8]) -> String {
    const DESIGNATION: &[u8] = b"\x1b$)C";
    let mut euc_kr = Vec::with_capacity(bytes.len());
    let mut shifted = false;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(DESIGNATION) {
            at += DESIGNATION.len();
            continue;
        }
        let byte = bytes[at];
        match byte {
            0x0E => shifted = true,
            0x0F => shifted = false,
            // Each line starts in ASCII.
            b'\n' => {
                shifted = false;
                euc_kr.push(byte);
            }
            0x21..=0x7E if shifted => euc_kr.push(byte | 0x80),
            _ => euc_kr.push(byte),
        }
        at += 1;
    }
    encoding_rs::EUC_KR
        .decode_without_bom_handling(&euc_kr)
        .0
        .into_owned()
}

/// Whether `label` names ISO-2022-KR, in any of the spellings mail-parser knows.
fn is_iso_2022_kr(label: &str) -> bool {
    let label = label.trim().to_ascii_lowercase().replace('_', "-");
    label == "iso-2022-kr" || label == "csiso2022kr"
}

/// `raw` with every encoded word in ISO-2022-KR in the header blocks of `message`, its parse,
/// written in UTF-8 instead; None when it has none. mail-parser reads such a word as U+FFFD.
fn iso_2022_kr_words(raw: &[u8], message: &Message) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut copied = 0;
    for part in message.root().parts() {
        let mut at = (part.offset_header() as usize).max(copied);
        let end = part.offset_body() as usize;
        while let Some(found) = raw
            .get(at..end)
            .and_then(|block| block.windows(2).position(|pair| pair == b"=?"))
        {
            let start = at + found;
            at = start + 2;
            let Some((text, len)) = iso_2022_kr_word(&raw[start..end]) else {
                continue;
            };
            out.extend_from_slice(&raw[copied..start]);
            let utf8 = base64::engine::general_purpose::STANDARD.encode(text);
            out.extend_from_slice(format!("=?UTF-8?B?{utf8}?=").as_bytes());
            copied = start + len;
            at = copied;
        }
    }
    if copied == 0 {
        return None;
    }
    out.extend_from_slice(&raw[copied..]);
    Some(out)
}

/// The longest encoded word read in ISO-2022-KR, delimiters included: a header line of RFC 5322.
/// mail-parser reads words of other charsets longer than the 75 characters of RFC 2047.
const MAX_WORD_BYTES: usize = 998;

/// The text and the length of the RFC 2047 encoded word that `header` starts with, when its
/// charset is ISO-2022-KR. The word ends within its line and within `MAX_WORD_BYTES`, so that the
/// work is linear in the header block.
fn iso_2022_kr_word(header: &[u8]) -> Option<(String, usize)> {
    let header = &header[..header.len().min(MAX_WORD_BYTES)];
    let line = header.iter().position(|byte| matches!(byte, b'\r' | b'\n'));
    let header = &header[..line.unwrap_or(header.len())];
    let mut fields = header.strip_prefix(b"=?")?.splitn(3, |byte| *byte == b'?');
    let (charset, encoding, rest) = (fields.next()?, fields.next()?, fields.next()?);
    // RFC 2231 may add a language: `ISO-2022-KR*ko`.
    let label = std::str::from_utf8(charset).ok()?.split('*').next()?;
    if !is_iso_2022_kr(label) {
        return None;
    }
    let encoded = &rest[..rest.windows(2).position(|pair| pair == b"?=")?];
    if encoded.iter().any(u8::is_ascii_whitespace) {
        return None;
    }
    // mail-parser reads a word of any other charset with or without the padding of base64.
    let bytes = match encoding {
        b"B" | b"b" => BASE64.decode(encoded).ok()?,
        b"Q" | b"q" => q_decoded(encoded),
        _ => return None,
    };
    let len = 2 + charset.len() + 1 + encoding.len() + 1 + encoded.len() + 2;
    Some((iso_2022_kr(&bytes), len))
}

/// The bytes of the Q encoding of RFC 2047: `_` is a space and `=` starts a byte in hex.
fn q_decoded(encoded: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(encoded.len());
    let mut at = 0;
    while at < encoded.len() {
        let hex = encoded
            .get(at + 1..at + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (encoded[at], hex) {
            (b'_', _) => out.push(b' '),
            (b'=', Some(byte)) => {
                out.push(byte);
                at += 2;
            }
            (byte, _) => out.push(byte),
        }
        at += 1;
    }
    out
}

/// The first message id of an `In-Reply-To` or `References` header.
fn first_id(header: Option<TextList>) -> Option<String> {
    header.and_then(|ids| ids.first()).map(str::to_string)
}

fn addresses(header: Option<AddressList>) -> Vec<String> {
    header
        .map(|list| {
            list.mailboxes()
                .filter_map(|mailbox| mailbox.address())
                .take(MAX_ADDRESSES)
                .map(|address| first(&address.to_lowercase(), MAX_ADDRESS_CHARS))
                .collect()
        })
        .unwrap_or_default()
}

/// `text` without surrounding white space, when anything is left.
fn trimmed(text: &Option<String>) -> Option<&str> {
    text.as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The named recipients of an address header.
fn people(header: Option<AddressList>) -> Vec<Person> {
    header
        .map(|list| {
            list.mailboxes()
                .take(MAX_ADDRESSES)
                .map(|mailbox| Person {
                    name: mailbox.name().map(str::to_string),
                    address: mailbox.address().map(str::to_string),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `id` as it is, or `sha:` and its hash when it is longer than `MAX_ID_CHARS`: the same id gives
/// the same value in every field and on every run, so that threads hold.
fn bounded_id(id: String) -> String {
    if id.chars().count() <= MAX_ID_CHARS {
        return id;
    }
    format!("sha:{}", &blake3::hash(id.as_bytes()).to_hex()[..32])
}

/// An id for a mail without `Message-ID`, the same on every run.
fn synthetic_id(fallback: &[String; 4]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in fallback {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    format!("sha:{}", &hasher.finalize().to_hex()[..32])
}

/// `subject` without the reply and forward prefixes, however many and in whatever case.
pub fn thread_name(subject: &str) -> String {
    let mut rest = subject.trim();
    while let Some((_, after)) = prefix(rest) {
        rest = after.trim_start();
    }
    rest.to_string()
}

/// The first reply or forward prefix of `subject`: what the mail says it is. Tags in brackets
/// before it, such as `[EXTERNAL]`, are passed over.
fn first_prefix(subject: &str) -> Option<Prefix> {
    let mut rest = subject.trim();
    while let Some((_, after)) = rest.strip_prefix('[').and_then(|tag| tag.split_once(']')) {
        rest = after.trim_start();
    }
    prefix(rest).map(|(prefix, _)| prefix)
}

/// The reply or forward prefix that `text` starts with, if any, and the text after it.
fn prefix(text: &str) -> Option<(Prefix, &str)> {
    let end = text
        .find(|c: char| !c.is_alphabetic())
        .unwrap_or(text.len());
    let word = text[..end].to_lowercase();
    let (_, prefix) = PREFIXES.iter().find(|(known, _)| *known == word)?;
    let mut rest = &text[end..];
    for (open, close) in [('[', ']'), ('(', ')')] {
        let Some(inner) = rest.strip_prefix(open) else {
            continue;
        };
        let digits = inner
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(inner.len());
        if digits > 0 && inner[digits..].starts_with(close) {
            rest = &inner[digits + 1..];
        }
    }
    rest.trim_start_matches([' ', '\t'])
        .strip_prefix([':', '：'])
        .map(|after| (*prefix, after))
}

/// `body` without the earlier mail it quotes: `>` lines with the attribution line before them, and
/// everything from an Outlook-style quote header or header block on.
pub fn strip_quotes(body: &str) -> String {
    let all: Vec<&str> = body.lines().collect();
    let mut lines: Vec<&str> = Vec::new();
    // Whether the last line that is not blank starts with `>`: the next one continues that quote.
    let mut quoting = false;
    for (at, line) in all.iter().enumerate() {
        let trimmed = line.trim();
        if QUOTE_HEADERS.contains(&trimmed.to_lowercase().as_str()) {
            break;
        }
        if starts_header_block(&all[at..]) {
            // Outlook draws a line of underscores above the block.
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            if lines
                .last()
                .is_some_and(|l| !l.trim().is_empty() && l.trim().chars().all(|c| c == '_'))
            {
                lines.pop();
            }
            break;
        }
        if trimmed.starts_with('>') {
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            // The attribution line, such as "On ... wrote:", ends with a colon. Only the first line
            // of a quote has one above it.
            if !quoting && let Some(attribution) = lines.pop_if(|l| l.trim_end().ends_with(':')) {
                lines.pop_if(|above| folded_attribution(above, attribution));
            }
            quoting = true;
            continue;
        }
        quoting &= trimmed.is_empty();
        lines.push(line);
    }
    lines.join("\n").trim().to_string()
}

/// `html` with each outermost blockquote, the earlier mail that an HTML reply quotes, replaced by a
/// line `>`, so that `strip_quotes` removes it with the attribution above it as in plain text.
fn blockquotes_marked(html: &str) -> String {
    const MARK: &str = "<br>&gt;<br>";
    // ASCII lower case keeps every byte where it was, so offsets hold in `html` as well.
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let (mut depth, mut copied, mut at) = (0usize, 0, 0);
    while let Some(found) = lower[at..].find('<') {
        let tag = at + found;
        // Tags are found where `html_to_text` finds them: none in a comment or in a value in
        // quotes, and a `<` starts the next one.
        if lower[tag..].starts_with("<!--") {
            at = lower[tag + 2..]
                .find("-->")
                .map_or(lower.len(), |close| tag + 2 + close + 3);
            continue;
        }
        at = tag + 1;
        while let Some(&byte) = lower.as_bytes().get(at) {
            if byte == b'<' {
                break;
            }
            at += 1;
            if byte == b'>' {
                break;
            }
            if byte == b'=' {
                let value = lower[at..].trim_ascii_start();
                if let Some(quote @ ('"' | '\'')) = value.chars().next() {
                    let start = lower.len() - value.len() + 1;
                    at = lower[start..]
                        .find(quote)
                        .map_or(lower.len(), |close| start + close + 1);
                }
            }
        }
        let (closing, name) = match lower[tag + 1..].strip_prefix('/') {
            Some(name) => (true, name),
            None => (false, &lower[tag + 1..]),
        };
        let is_blockquote = name
            .strip_prefix("blockquote")
            .is_some_and(|after| after.starts_with(['>', '/', ' ', '\t', '\r', '\n']));
        if !is_blockquote {
            continue;
        }
        if !closing {
            if depth == 0 {
                out.push_str(&html[copied..tag]);
            }
            depth += 1;
        } else if depth > 0 {
            depth -= 1;
            if depth == 0 {
                out.push_str(MARK);
                copied = at;
            }
        }
    }
    if depth > 0 {
        out.push_str(MARK);
    } else {
        out.push_str(&html[copied..]);
    }
    out
}

/// Whether `first` and `second` are one attribution that a client folded over two lines, such as
/// `On Tue, 1 Dec 2026 at 10:00, Kim <kim@example.com>` and `wrote:`: the first opens it with `On`
/// and a date, the second ends it, and one of them holds the address.
fn folded_attribution(first: &str, second: &str) -> bool {
    let (first, second) = (first.trim(), second.trim());
    first.starts_with("On ")
        && first.contains(|c: char| c.is_ascii_digit())
        && !second.starts_with("On ")
        && second.ends_with("wrote:")
        && (first.contains('@') || second.contains('@'))
}

/// Whether `lines` start with one of `HEADER_BLOCKS`.
fn starts_header_block(lines: &[&str]) -> bool {
    let labeled = |line: &str, label: &str| {
        line.trim_start()
            .get(..label.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(label))
    };
    let Some((first, next)) = lines.split_first() else {
        return false;
    };
    let next = &next[..next.len().min(HEADER_LINES)];
    HEADER_BLOCKS.iter().any(|block| {
        labeled(first, block.from)
            && next.iter().any(|line| labeled(line, block.sent))
            && next
                .iter()
                .any(|line| block.rest.iter().any(|label| labeled(line, label)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the host refuses in an item, so that one mail never stops a source on every run.
    fn acceptable(item: &Item<Value>) {
        assert!(!item.id.is_empty(), "empty id: {item:?}");
        assert!(!item.container.id.is_empty(), "empty container: {item:?}");
        assert!(
            item.ts.parse::<jiff::Timestamp>().is_ok(),
            "ts the host cannot parse: {}",
            item.ts
        );
        if let Some(parent) = &item.reply_to {
            assert!(!parent.is_empty(), "empty reply_to");
        }
    }

    #[test]
    fn empty_message_ids_do_not_make_empty_ids() {
        let raw = b"Message-ID: <>\r\nReferences: <> <t1@example.com>\r\nIn-Reply-To: <>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\n\r\nbody\r\n";
        let (found, _) = item(raw, "INBOX", None, None).unwrap().unwrap();
        acceptable(&found);
        assert!(found.id.starts_with("sha:"), "{}", found.id);
        assert_eq!(found.container.id, "t1@example.com");
        assert_eq!(found.reply_to, None);
    }

    #[test]
    fn a_mail_without_message_id_or_date_is_told_apart_by_its_time() {
        let undated = b"From: scanner@example.com\r\nSubject: Scan\r\n\r\nScanned.\r\n";
        let id = |raw: &[u8], internal: &str| {
            item(raw, "INBOX", Some(internal), None)
                .unwrap()
                .unwrap()
                .0
                .id
        };
        let monday = id(undated, "2026-11-23T09:00:00+09:00");
        assert!(monday.starts_with("sha:"), "{monday}");
        assert_ne!(
            monday,
            id(undated, "2026-11-24T09:00:00+09:00"),
            "two scans on two days"
        );
        assert_eq!(
            monday,
            id(undated, "2026-11-23T09:00:00+09:00"),
            "one scan read twice"
        );
        let dated = b"From: scanner@example.com\r\nSubject: Scan\r\nDate: Mon, 23 Nov 2026 09:00:00 +0900\r\n\r\nScanned.\r\n";
        assert_eq!(
            id(dated, "2026-11-24T09:00:00+09:00"),
            "sha:2e3611c8ec5ca95bc5d24e5daa579ef3",
            "a mail with Date keeps the id it was stored with"
        );
    }

    /// A `Thread-Index` of Outlook: a header of 22 bytes that ends with the GUID of the
    /// conversation, and five bytes more for every reply.
    fn thread_index_header(guid: u8, replies: usize) -> String {
        let mut bytes = vec![1, 0xDC, 0x5E, 0x2A, 0x11, 0x40];
        bytes.extend([guid; 16]);
        bytes.extend(std::iter::repeat_n(7, replies * 5));
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn threaded(headers: &str) -> Item<Value> {
        let raw = format!(
            "{headers}From: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\n\r\nbody\r\n"
        );
        let (found, _) = item(raw.as_bytes(), "INBOX", None, None).unwrap().unwrap();
        acceptable(&found);
        found
    }

    #[test]
    fn a_mail_states_as_aliases_what_names_its_thread() {
        let conversation = format!("thread-index:{}", "ab".repeat(16));
        let reply = threaded(&format!(
            "Message-ID: <m@example.com>\r\nIn-Reply-To: <p@example.com>\r\nReferences: <r@example.com>\r\n <q@example.com> <p@example.com>\r\nThread-Index: {}\r\n",
            thread_index_header(0xAB, 2)
        ));
        assert_eq!(reply.container.id, "r@example.com");
        assert_eq!(
            reply.container.aliases,
            [
                "m@example.com",
                "p@example.com",
                conversation.as_str(),
                "q@example.com"
            ],
            "each once, and without the id of the container"
        );

        // The first mail of a thread names itself as the container, and its conversation.
        let first = threaded(&format!(
            "Message-ID: <r@example.com>\r\nThread-Index: {}\r\n",
            thread_index_header(0xAB, 0)
        ));
        assert_eq!(first.container.id, "r@example.com");
        assert_eq!(first.container.aliases, [conversation.as_str()]);
        let plain = threaded("Message-ID: <r@example.com>\r\n");
        assert!(plain.container.aliases.is_empty(), "{plain:?}");
    }

    #[test]
    fn a_reply_that_names_its_parent_alone_shares_a_name_with_it() {
        let first = threaded("Message-ID: <a@example.com>\r\n");
        let second = threaded("Message-ID: <b@example.com>\r\nIn-Reply-To: <a@example.com>\r\n");
        let third = threaded("Message-ID: <c@example.com>\r\nIn-Reply-To: <b@example.com>\r\n");
        assert_eq!(second.container.id, first.container.id);
        assert_eq!(third.container.id, "b@example.com");
        assert!(
            second.container.aliases.contains(&third.container.id),
            "the host merges on it: {second:?}"
        );
    }

    #[test]
    fn a_thread_index_that_is_not_one_names_no_conversation() {
        for value in [
            "",
            "not base64 at all!",
            // Shorter than the header of 22 bytes.
            "AdxeKhFAq6urq6urq6urq6ur",
        ] {
            let found = threaded(&format!(
                "Message-ID: <m@example.com>\r\nThread-Index: {value}\r\n"
            ));
            assert!(found.container.aliases.is_empty(), "{value:?}: {found:?}");
        }
    }

    #[test]
    fn a_long_references_header_gives_a_bounded_number_of_aliases() {
        let references: String = (0..500)
            .map(|n| format!(" <r{n}@example.com>\r\n"))
            .collect();
        let found = threaded(&format!(
            "Message-ID: <m@example.com>\r\nIn-Reply-To: <r499@example.com>\r\nReferences:{references}"
        ));
        assert_eq!(found.container.id, "r0@example.com");
        assert_eq!(found.container.aliases.len(), MAX_ALIASES);
        assert_eq!(
            found.container.aliases[..3],
            ["m@example.com", "r499@example.com", "r1@example.com"],
            "the mail and its parent come before the oldest references"
        );
    }

    #[test]
    fn a_stored_mail_states_the_aliases_fetch_gave_it() {
        let found = threaded(&format!(
            "Message-ID: <m@example.com>\r\nIn-Reply-To: <p@example.com>\r\nReferences: <r@example.com>\r\n <q@example.com> <p@example.com>\r\nThread-Index: {}\r\nSubject: =?UTF-8?B?7ZqM7J2Y?=\r\n",
            thread_index_header(0xAB, 1)
        ));
        assert_eq!(found.container.aliases.len(), 4);
        // The host stores the record and hands it back as JSON.
        let stored: Item<Value> =
            serde_json::from_value(serde_json::to_value(&found).unwrap()).unwrap();
        assert_eq!(stored_aliases(&stored), found.container.aliases);

        // A mail the host merged into another thread still names its own.
        let mut moved = stored.clone();
        moved.container.id = "other@example.com".to_string();
        assert_eq!(
            stored_aliases(&moved),
            [
                "m@example.com",
                "p@example.com",
                found.container.aliases[2].as_str(),
                "r@example.com",
                "q@example.com"
            ]
        );
        // A record without a header block names itself and its parent.
        let mut bare = stored;
        bare.extra = None;
        assert_eq!(stored_aliases(&bare), ["m@example.com", "p@example.com"]);
    }

    #[test]
    fn odd_dates_give_a_time_the_host_reads() {
        for date in [
            "Fri, 27 Nov 2026 09:00:00 +9999",
            "Fri, 27 Nov 99999 09:00:00 +0900",
            "Fri, 27 Nov 2026 09:00:00 -0000",
            "Fri, 27 Nov 2026 25:61:61 +0900",
            "27 Nov 26 09:00 KST",
            "Fri, 31 Feb 2026 09:00:00 +0900",
        ] {
            let raw = format!(
                "Message-ID: <d@example.com>\r\nFrom: a@example.com\r\nDate: {date}\r\n\r\nbody\r\n"
            );
            match item(
                raw.as_bytes(),
                "INBOX",
                Some("2026-11-28T09:00:00+09:00"),
                None,
            )
            .unwrap()
            {
                Some((found, _)) => acceptable(&found),
                None => panic!("{date}: no item although the server gave a time"),
            }
        }
    }

    #[test]
    fn the_whole_header_block_is_kept() {
        let raw = b"Received: from mx.example.com by mail.example.com; Fri, 27 Nov 2026 09:00:01 +0900\r\nMessage-ID: <h@example.com>\r\nFrom: a@example.com\r\nList-Id: <team.example.com>\r\nX-Mailer: Example 1.0\r\nSubject: =?UTF-8?B?7ZqM7J2Y?=\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\n\r\nbody\r\n";
        let (found, _) = item(raw, "INBOX", None, None).unwrap().unwrap();
        let headers = found.extra.as_ref().unwrap()["headers"].as_str().unwrap();
        assert_eq!(
            headers,
            "Received: from mx.example.com by mail.example.com; Fri, 27 Nov 2026 09:00:01 +0900\nMessage-ID: <h@example.com>\nFrom: a@example.com\nList-Id: <team.example.com>\nX-Mailer: Example 1.0\nSubject: =?UTF-8?B?7ZqM7J2Y?=\nDate: Fri, 27 Nov 2026 09:00:00 +0900",
            "as sent, not decoded"
        );
    }

    #[test]
    fn thread_names_lose_every_reply_and_forward_prefix() {
        for (subject, name) in [
            ("Re: 회의", "회의"),
            ("RE: Fwd: 회의", "회의"),
            ("회신: 답장: 회의", "회의"),
            ("  fw:회의  ", "회의"),
            ("Re: Fwd: RE: FW: 회의", "회의"),
            ("AW: WG: Termin", "Termin"),
            ("SV: Möte", "Möte"),
            ("답변: 전달: 회의", "회의"),
            ("Re[2]: 회의", "회의"),
            ("RE(3): Fwd: 회의", "회의"),
            ("RE : 회의", "회의"),
            ("RE： 회의", "회의"),
            ("회신 ： 회의", "회의"),
            ("RE: [EXTERNAL] 회의", "[EXTERNAL] 회의"),
            ("[EXTERNAL] 회의", "[EXTERNAL] 회의"),
            ("[EXTERNAL] FW: 회의", "[EXTERNAL] FW: 회의"),
            ("Report: Q4", "Report: Q4"),
            ("Review: Q4", "Review: Q4"),
            ("Reply needed", "Reply needed"),
            ("Re-check: plan", "Re-check: plan"),
            ("Re[x]: plan", "Re[x]: plan"),
            ("Re(): plan", "Re(): plan"),
            ("Re[2] : 회의", "회의"),
            ("Re[2] 회의", "Re[2] 회의"),
            ("전달사항: 회의", "전달사항: 회의"),
            ("회신율: 90%", "회신율: 90%"),
        ] {
            assert_eq!(thread_name(subject), name, "{subject}");
        }
    }

    #[test]
    fn quoted_mail_and_its_attribution_go() {
        let body = "좋습니다.\n\nOn Thu, Nov 26, 2026, Hong <hong@example.com> wrote:\n> 안건 공유합니다\n>\n> 홍길동\n";
        assert_eq!(strip_quotes(body), "좋습니다.");
        let inline = "첫 줄\n> 인용\n둘째 줄";
        assert_eq!(strip_quotes(inline), "첫 줄\n둘째 줄");
        let outlook = "확인했습니다.\r\n\r\n-----Original Message-----\r\nFrom: Kim\r\n본문";
        assert_eq!(strip_quotes(outlook), "확인했습니다.");
        let colon = "다음과 같습니다:\n1. 첫째";
        assert_eq!(
            strip_quotes(colon),
            colon,
            "a colon without a quote after it stays"
        );
    }

    /// The item of a mail with these header lines and this body.
    fn mail(headers: &str, body: &str) -> Item<Value> {
        let raw = format!(
            "Message-ID: <m@example.com>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\n{headers}\r\n\r\n{body}"
        );
        item(raw.as_bytes(), "INBOX", None, None)
            .unwrap()
            .unwrap()
            .0
    }

    #[test]
    fn a_forward_keeps_the_mail_it_forwards() {
        let body = "FYI\r\n\r\n-----Original Message-----\r\nFrom: Kim\r\n> 인용\r\n원문\r\n";
        let whole = "FYI\n\n-----Original Message-----\nFrom: Kim\n> 인용\n원문";
        for (subject, text) in [
            ("FW: 주간 보고", whole),
            ("Fwd: 주간 보고", whole),
            ("WG: 주간 보고", whole),
            ("전달: 주간 보고", whole),
            ("Fwd: RE: 주간 보고", whole),
            ("RE: FW: 주간 보고", "FYI"),
            ("회신: 전달: 주간 보고", "FYI"),
            ("주간 보고", "FYI"),
            ("[EXTERNAL] FW: 주간 보고", whole),
            ("[EXTERNAL] [Secure]Fwd: 주간 보고", whole),
            ("[EXTERNAL] RE: FW: 주간 보고", "FYI"),
            ("[EXTERNAL] 주간 보고", "FYI"),
            ("[EXTERNAL FW: 주간 보고", "FYI"),
        ] {
            // Every one answers a mail, so that only a forward keeps its quotes.
            let found = mail(
                &format!("Subject: {subject}\r\nIn-Reply-To: <t1@example.com>"),
                body,
            );
            assert_eq!(found.text, text, "{subject}");
        }
    }

    #[test]
    fn the_header_block_of_an_outlook_reply_starts_the_quote() {
        let english = "확인했습니다.\r\n\r\n________________________________\r\nFrom: Kim <kim@example.com>\r\nSent: Tuesday, December 1, 2026 10:00 AM\r\nTo: Lee <lee@example.com>\r\nSubject: 주간 보고\r\n\r\n원문입니다.\r\n";
        let korean = "네, 알겠습니다.\r\n\r\n보낸 사람: 김철수 <kim@example.com>\r\n보낸 날짜: 2026년 12월 1일 화요일 오전 10:00\r\n받는 사람: 이영희 <lee@example.com>\r\n제목: 주간 보고\r\n\r\n원문입니다.\r\n";
        let reply = "Subject: RE: 주간 보고";
        assert_eq!(mail(reply, english).text, "확인했습니다.");
        assert_eq!(mail(reply, korean).text, "네, 알겠습니다.");
        assert!(
            mail("Subject: FW: 주간 보고", english)
                .text
                .ends_with("원문입니다."),
            "a forward keeps it"
        );

        let not_a_block =
            "From: 기획팀\r\n자료를 공유합니다.\r\nTo: 전원\r\n\r\n잘 부탁드립니다.\r\n";
        assert_eq!(
            mail(reply, not_a_block).text,
            "From: 기획팀\n자료를 공유합니다.\nTo: 전원\n\n잘 부탁드립니다.",
            "a From: line without a time below it"
        );
    }

    #[test]
    fn a_header_block_needs_its_lines_within_five_lines_of_from() {
        let reply = "Subject: RE: 주간 보고";
        let block = |between: usize, rest: &str| {
            format!(
                "확인했습니다.\r\n\r\nFrom: Kim <kim@example.com>\r\nTo: Lee <lee@example.com>\r\n{}{rest}\r\n\r\n원문입니다.\r\n",
                "Cc: Park <park@example.com>\r\n".repeat(between)
            )
        };
        let sent = "Sent: Tuesday, December 1, 2026 10:00 AM";
        assert_eq!(
            mail(reply, &block(3, sent)).text,
            "확인했습니다.",
            "Sent: on the fifth line"
        );
        let sixth = block(4, sent);
        assert_eq!(
            mail(reply, &sixth).text,
            sixth.replace("\r\n", "\n").trim(),
            "Sent: on the sixth line"
        );
        let undated = block(0, "Cc: Park <park@example.com>");
        assert_eq!(
            mail(reply, &undated).text,
            undated.replace("\r\n", "\n").trim(),
            "no Sent: line"
        );
        let unaddressed = "확인했습니다.\r\n\r\nFrom: 기획팀\r\nSent: 어제\r\n\r\n원문입니다.\r\n";
        assert_eq!(
            mail(reply, unaddressed).text,
            "확인했습니다.\n\nFrom: 기획팀\nSent: 어제\n\n원문입니다.",
            "neither To: nor Subject:"
        );
        assert_eq!(
            mail(reply, &block(0, sent).replace("확인했습니다.\r\n\r\n", "")).text,
            "",
            "a reply that adds nothing"
        );
    }

    #[test]
    fn an_attribution_folded_over_two_lines_goes_with_its_quote() {
        let reply = "Subject: Re: 회의";
        for body in [
            "좋습니다.\r\n\r\nOn Tue, 1 Dec 2026 at 10:00, Kim <kim@example.com>\r\nwrote:\r\n> 안건입니다\r\n",
            "좋습니다.\r\n\r\nOn Tue, 1 Dec 2026 at 10:00, Kim Cheolsu <\r\nkim@example.com> wrote:\r\n> 안건입니다\r\n",
        ] {
            assert_eq!(mail(reply, body).text, "좋습니다.", "{body}");
        }
        for (body, text) in [
            (
                "On Friday we ship.\r\nKim wrote:\r\n> 안건입니다\r\n",
                "On Friday we ship.",
            ),
            (
                "Kim wrote the plan on 1 Dec, kim@example.com.\r\nHe wrote:\r\n> 안건입니다\r\n",
                "Kim wrote the plan on 1 Dec, kim@example.com.",
            ),
            (
                "On 1 Dec, ask kim@example.com.\r\nThe list:\r\n> 안건입니다\r\n",
                "On 1 Dec, ask kim@example.com.",
            ),
        ] {
            assert_eq!(mail(reply, body).text, text, "a sentence stays");
        }
    }

    #[test]
    fn one_attribution_goes_with_each_run_of_quoted_lines() {
        let reply = "Subject: Re: 회의";
        for (body, text) in [
            (
                "아래 내용 확인 부탁드립니다:\r\n\r\nOn Thu, Nov 26, 2026, Hong <hong@example.com> wrote:\r\n> 안건\r\n> 홍길동\r\n",
                "아래 내용 확인 부탁드립니다:",
            ),
            (
                "정리하면:\r\n\r\n의견:\r\n\r\nKim wrote:\r\n> 첫째\r\n\r\n> 둘째\r\n>\r\n> 셋째\r\n",
                "정리하면:\n\n의견:",
            ),
            (
                "Kim wrote:\r\n> 질문 1\r\n답 1\r\nLee wrote:\r\n> 질문 2\r\n답 2\r\n",
                "답 1\n답 2",
            ),
        ] {
            assert_eq!(mail(reply, body).text, text, "{body}");
        }
    }

    #[test]
    fn the_blockquote_of_an_html_reply_goes_with_its_attribution() {
        let html = "Content-Type: text/html; charset=utf-8";
        let gmail = "<div dir=\"ltr\">좋습니다.</div><br><div class=\"gmail_quote\"><div dir=\"ltr\" class=\"gmail_attr\">On Tue, Dec 1, 2026 at 10:00 AM Kim &lt;<a href=\"mailto:kim@example.com\">kim@example.com</a>&gt; wrote:<br></div><BlockQuote class=\"gmail_quote\" style=\"margin:0px 0px 0px 0.8ex\"><div dir=\"ltr\">안건입니다<blockquote>더 이전 메일</blockquote> 끝</div></BLOCKQUOTE></div>\r\n";
        let apple = "<html><body><div>네.</div><div><br><blockquote type=\"cite\"><div>On Dec 1, 2026, at 10:00, Kim &lt;kim@example.com&gt; wrote:</div><br><div>안건입니다</div></blockquote></div><p>추신</p></body></html>\r\n";
        assert_eq!(
            mail(&format!("Subject: Re: 회의\r\n{html}"), gmail).text,
            "좋습니다."
        );
        assert_eq!(
            mail(&format!("Subject: Re: 회의\r\n{html}"), apple).text,
            "네.\n추신",
            "the text after the quote stays"
        );
        let forward = mail(&format!("Subject: Fwd: 회의\r\n{html}"), gmail).text;
        assert!(
            forward.contains("안건입니다") && forward.contains("더 이전 메일"),
            "a forward keeps it: {forward}"
        );
    }

    #[test]
    fn a_blockquote_is_quoted_mail_only_in_a_reply() {
        let html = "Content-Type: text/html; charset=utf-8";
        let body = "<p>이번 주 소식입니다.</p><blockquote><p>좋은 글은 짧다.</p></blockquote><p>다음 주에 뵙겠습니다.</p>";
        let whole = "이번 주 소식입니다.\n좋은 글은 짧다.\n다음 주에 뵙겠습니다.";
        let quoted = "이번 주 소식입니다.\n다음 주에 뵙겠습니다.";
        for (headers, text) in [
            ("Subject: 주간 소식", whole),
            ("Subject: [EXTERNAL] 주간 소식", whole),
            (
                "Subject: 주간 소식\r\nIn-Reply-To: <t1@example.com>",
                quoted,
            ),
            ("Subject: 주간 소식\r\nReferences: <t1@example.com>", quoted),
            ("Subject: RE: 주간 소식", quoted),
            ("Subject: [EXTERNAL] RE: 주간 소식", quoted),
            (
                "Subject: FW: 주간 소식\r\nIn-Reply-To: <t1@example.com>",
                whole,
            ),
        ] {
            assert_eq!(
                mail(&format!("{headers}\r\n{html}"), body).text,
                text,
                "{headers}"
            );
        }
    }

    #[test]
    fn plain_quoted_mail_is_removed_only_from_a_reply() {
        let bodies = [
            "정책 원문은 다음과 같습니다:\r\n> 모든 직원은 보안 교육을 받는다.\r\n준수 부탁드립니다.\r\n",
            "참고하세요.\r\n\r\n-----Original Message-----\r\nFrom: Kim\r\n원문\r\n",
            "참고하세요.\r\n\r\nFrom: Kim <kim@example.com>\r\nSent: Tuesday, December 1, 2026 10:00 AM\r\nTo: Lee <lee@example.com>\r\n\r\n원문\r\n",
        ];
        for body in bodies {
            let whole = body.replace("\r\n", "\n").trim().to_string();
            for headers in ["Subject: 주간 소식", "Subject: [EXTERNAL] 주간 소식"] {
                assert_eq!(mail(headers, body).text, whole, "{headers}: {body}");
            }
            for headers in [
                "Subject: 주간 소식\r\nIn-Reply-To: <t1@example.com>",
                "Subject: 주간 소식\r\nReferences: <t1@example.com>",
                "Subject: RE: 주간 소식",
            ] {
                assert_ne!(mail(headers, body).text, whole, "{headers}: {body}");
            }
        }
        assert_eq!(
            mail("Subject: RE: 주간 소식", bodies[0]).text,
            "준수 부탁드립니다."
        );
    }

    #[test]
    fn only_a_blockquote_element_is_quoted_mail() {
        let headers = "Subject: Re: 회의\r\nContent-Type: text/html; charset=utf-8";
        for (html, text) in [
            ("<p>네.</p><p>Kim wrote:</p><blockquote><p>안건</p>", "네."),
            (
                "<p>답입니다.</p></blockquote><p>추신</p>",
                "답입니다.\n추신",
            ),
            (
                "<p>답입니다.</p><p><blockquote-note>메모</blockquote-note></p><p>추신</p>",
                "답입니다.\n메모\n추신",
            ),
            (
                "<p title=\"a <blockquote> b\">답입니다.</p><p>추신</p>",
                "답입니다.\n추신",
            ),
            (
                "<p>답입니다.</p><!-- <blockquote> --><p>추신</p>",
                "답입니다.\n추신",
            ),
            (
                "<p>답입니다.</p><!--><blockquote><p>인용</p></blockquote><p>추신</p>",
                "답입니다.\n추신",
            ),
            (
                "<p>네.</p><blockquote><p>안건</p><!-- </blockquote> --><p>더</p></blockquote><p>추신</p>",
                "네.\n추신",
            ),
            (
                "<p>x<y<blockquote><p>인용</p></blockquote><p>추신</p>",
                "x\n추신",
            ),
        ] {
            assert_eq!(mail(headers, html).text, text, "{html}");
        }
    }

    #[test]
    fn every_text_part_of_the_body_is_read_in_order() {
        let image = "Content-Type: image/png; name=\"a.png\"\r\nContent-Disposition: inline; filename=\"a.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw==\r\n";
        let text =
            |words: &str| format!("Content-Type: text/plain; charset=utf-8\r\n\r\n{words}\r\n");
        let html = "Content-Type: text/html; charset=utf-8\r\n\r\n<p>셋째 <b>부분</b></p>\r\n";
        let file = "Content-Type: text/plain; name=\"notes.txt\"\r\nContent-Disposition: attachment; filename=\"notes.txt\"\r\n\r\n첨부 파일\r\n";
        let multipart = |parts: &[&str]| {
            let mut body = String::new();
            for part in parts {
                body.push_str(&format!("--b\r\n{part}"));
            }
            body + "--b--\r\n"
        };
        let headers = "Subject: 사진\r\nContent-Type: multipart/mixed; boundary=\"b\"";

        let found = mail(
            headers,
            &multipart(&[&text("첫 부분"), image, &text("둘째 부분"), html, file]),
        );
        assert_eq!(
            found.text, "첫 부분\n둘째 부분\n셋째 부분",
            "not the attached file"
        );

        let found = mail(headers, &multipart(&[image, &text("사진 뒤의 글")]));
        assert_eq!(found.text, "사진 뒤의 글", "a first part that is not text");
    }

    #[test]
    fn a_blank_plain_version_gives_way_to_the_html_version() {
        let part = |kind: &str, words: &str| {
            format!("Content-Type: text/{kind}; charset=utf-8\r\n\r\n{words}\r\n")
        };
        let multipart = |kind: &str, boundary: &str, parts: &[&str]| {
            let mut out =
                format!("Content-Type: multipart/{kind}; boundary=\"{boundary}\"\r\n\r\n");
            for part in parts {
                out.push_str(&format!("--{boundary}\r\n{part}"));
            }
            out + &format!("--{boundary}--\r\n")
        };
        let text = |content: &str| {
            let (kind, body) = content.split_once("\r\n\r\n").unwrap();
            mail(&format!("Subject: 공사 안내\r\n{kind}"), body).text
        };
        let blank = part("plain", " \r\n\u{a0}");
        let plain = part("plain", "글로 쓴 안내");
        let html = part("html", "<p>내일 <b>공사</b>가 있습니다.</p>");
        let footer = part("plain", "메일링 리스트 안내");
        let image = "Content-Type: image/png\r\nContent-ID: <i@example.com>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw==\r\n";

        assert_eq!(
            text(&multipart("alternative", "a", &[&blank, &html])),
            "내일 공사가 있습니다."
        );
        assert_eq!(
            text(&multipart("alternative", "a", &[&plain, &html])),
            "글로 쓴 안내",
            "a plain version with words is the one read"
        );

        let related = multipart("related", "r", &[&html, image]);
        let notice = multipart("alternative", "a", &[&blank, &related]);
        assert_eq!(
            text(&multipart("mixed", "m", &[&notice, &footer])),
            "내일 공사가 있습니다.\n\n메일링 리스트 안내",
            "the HTML version takes the place of the plain one"
        );

        let two = multipart("mixed", "m", &[&blank, &plain]);
        assert_eq!(
            text(&multipart("alternative", "a", &[&two, &html])),
            "글로 쓴 안내",
            "a plain version of two parts is blank only when both are"
        );
    }

    #[test]
    fn a_body_over_the_limit_is_cut() {
        let raw = format!(
            "Message-ID: <big@example.com>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
            "가".repeat(MAX_TEXT_CHARS + 10)
        );
        let (found, cut) = item(raw.as_bytes(), "INBOX", None, None).unwrap().unwrap();
        assert!(cut);
        assert_eq!(found.text.chars().count(), MAX_TEXT_CHARS);
        let line = serde_json::to_string(&found).unwrap();
        assert!(line.len() < msgarc_protocol::MAX_LINE_BYTES);
    }

    #[test]
    fn no_mail_makes_a_line_over_the_protocol_limit() {
        let named = "이름".repeat(2_000);
        let to: Vec<String> = (0..400_000)
            .map(|i| match i {
                0..2_000 => format!("\"{named}\" <r{i}@example.com>"),
                _ => format!("r{i}@example.com"),
            })
            .collect();
        let mut raw = format!(
            "Message-ID: <huge@example.com>\r\nFrom: {}<a@example.com>\r\nTo: {}\r\nCc: {}\r\nSubject: {}\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
            "이름".repeat(200_000),
            to.join(", "),
            to.join(", "),
            "제목".repeat(1_500_000),
            "\u{1}".repeat(MAX_TEXT_CHARS + 1)
        );
        for i in 0..20_000 {
            raw.push_str(&format!(
                "--b\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"{}{i}.bin\"\r\n\r\nx\r\n",
                "파일".repeat(50)
            ));
        }
        raw.push_str("--b--\r\n");
        let (found, _) = item(raw.as_bytes(), "INBOX", None, None).unwrap().unwrap();
        acceptable(&found);
        assert_eq!(found.recipients.len(), 2_000, "1,000 of To and of Cc each");
        assert!(found.recipients.iter().all(|r| {
            r.name
                .as_ref()
                .is_none_or(|name| name.chars().count() <= MAX_RECIPIENT_NAME_CHARS)
        }));
        let line = serde_json::to_string(&msgarc_protocol::Record::Item(Box::new(found))).unwrap();
        assert!(
            line.len() < msgarc_protocol::MAX_LINE_BYTES,
            "{} bytes",
            line.len()
        );
    }

    #[test]
    fn oversized_ids_and_types_make_a_line_the_host_takes_with_stable_ids() {
        let id = |c: &str| format!("{}@example.com", c.repeat(3_000_000));
        let (own, root, parent) = (id("m"), id("r"), id("p"));
        let raw = format!(
            "Message-ID: <{own}>\r\nReferences: <{root}>\r\nIn-Reply-To: <{parent}>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nbody\r\n--b\r\nContent-Type: application/{}\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nx\r\n--b--\r\n",
            "x".repeat(3_000_000)
        );
        let (found, _) = item(raw.as_bytes(), "INBOX", None, None).unwrap().unwrap();
        acceptable(&found);
        let line =
            serde_json::to_string(&msgarc_protocol::Record::Item(Box::new(found.clone()))).unwrap();
        assert!(
            line.len() < msgarc_protocol::MAX_LINE_BYTES,
            "{} bytes",
            line.len()
        );
        assert_eq!(found.text, "body");

        let (again, _) = item(raw.as_bytes(), "INBOX", None, None).unwrap().unwrap();
        assert_eq!(
            (&again.id, &again.container.id, &again.reply_to),
            (&found.id, &found.container.id, &found.reply_to),
            "the same mail, the same ids"
        );
        let root_mail = format!(
            "Message-ID: <{root}>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 08:00:00 +0900\r\n\r\nroot\r\n"
        );
        let (root_item, _) = item(root_mail.as_bytes(), "INBOX", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(found.container.id, root_item.id, "the thread holds");
        assert_ne!(found.id, found.container.id);
    }

    #[test]
    fn a_mail_without_a_valid_date_takes_the_server_time() {
        let raw =
            b"Message-ID: <nd@example.com>\r\nFrom: a@example.com\r\nDate: someday\r\n\r\nbody\r\n";
        let (found, _) = item(raw, "INBOX", Some("2026-11-28T09:00:00+09:00"), None)
            .unwrap()
            .unwrap();
        assert_eq!(found.ts, "2026-11-28T09:00:00+09:00");
        assert!(
            item(raw, "INBOX", None, None).unwrap().is_none(),
            "no time at all"
        );
        let received = b"Message-ID: <rc@example.com>\r\nReceived: from b by c; Fri, 27 Nov 2026 08:00:00 +0900\r\nReceived: from a by b; Fri, 27 Nov 2026 07:59:00 +0900\r\nFrom: a@example.com\r\n\r\nbody\r\n";
        let (found, _) = item(received, "INBOX", None, None).unwrap().unwrap();
        assert_eq!(found.ts, "2026-11-27T08:00:00+09:00", "the newest Received");
    }

    // In ISO-2022-KR, ESC $ ) C designates KS X 1001, SO (\x0e) and SI (\x0f) shift into it and
    // out, and between them `0(` is 감 and `;g` is 사.

    #[test]
    fn an_iso_2022_kr_body_is_read_whatever_its_shifts() {
        let body = |bytes: &str| mail("Content-Type: text/plain; charset=ISO-2022-KR", bytes).text;
        assert_eq!(body("\x0e0(;g"), "감사", "no designation and no SI");
        assert_eq!(
            body("\x0e0(\r\n0(\x0f"),
            "감\n0(",
            "each line starts in ASCII"
        );
        assert_eq!(body("\x0e0(;\x0f."), "감\u{FFFD}.", "half a character");
    }

    #[test]
    fn iso_2022_kr_words_are_decoded_in_the_header_block_alone() {
        use base64::Engine;
        let word = |shifted: &str| {
            let bytes = format!("\x1b$)C\x0e{shifted}\x0f");
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
            format!("=?ISO-2022-KR?B?{encoded}?=")
        };
        let title = |subject: &str| mail(&format!("Subject: {subject}"), "본문").title.unwrap();
        assert_eq!(
            title(&format!("{} {}", word("0("), word(";g"))),
            "감사",
            "two words in a row are one text"
        );
        assert_eq!(
            title(&format!(
                "{} =?Iso-2022-Kr?q?=1B$)C=0E;g=0F?=",
                word("0(").replace("ISO-2022-KR?B", "iso-2022-kr?b")
            )),
            "감사",
            "in any case"
        );
        assert!(
            title(&format!("=?ISO-2022-KR?B?!!!?= {}", word(";g"))).ends_with('사'),
            "a word that is not base64 leaves the others"
        );
        assert_eq!(
            title(&word("0(").replace("=?=", "?=")),
            "감",
            "without the padding of base64, as mail-parser reads other charsets"
        );
        let text = format!(
            "{} is the subject.",
            word("0(").replace("ISO-2022-KR?B", "iso-2022-kr?b")
        );
        assert_eq!(
            mail("Subject: x\r\nContent-Type: text/plain", &text).text,
            text,
            "the body as it is"
        );
    }

    #[test]
    fn an_iso_2022_kr_word_is_read_within_one_line_and_its_longest_length() {
        // `=?ISO-2022-KR?Q?` and `?=` are 18 bytes.
        let word = |len: usize| format!("=?ISO-2022-KR?Q?{}?=", "a".repeat(len - 18));
        assert_eq!(
            iso_2022_kr_word(format!("{} =?x", word(MAX_WORD_BYTES)).as_bytes()),
            Some(("a".repeat(MAX_WORD_BYTES - 18), MAX_WORD_BYTES)),
            "the longest word"
        );
        assert_eq!(
            iso_2022_kr_word(word(MAX_WORD_BYTES + 1).as_bytes()),
            None,
            "its end past the longest word is not looked for"
        );
        assert_eq!(
            iso_2022_kr_word(b"=?ISO-2022-KR\r\n ?Q?a?="),
            None,
            "a word does not span lines"
        );
        use base64::Engine;
        let encoded = |shifted: &str| {
            let bytes = format!("\x1b$)C\x0e{shifted}\x0f");
            base64::engine::general_purpose::STANDARD.encode(bytes)
        };
        let folded = format!(
            "Subject: =?ISO-2022-KR?B?{}?=\r\n =?ISO-2022-KR?B?{}?=",
            encoded("0("),
            encoded(";g")
        );
        assert_eq!(
            mail(&folded, "본문").title.unwrap(),
            "감사",
            "a folded header"
        );
    }

    #[test]
    fn a_message_id_is_replaced_by_its_hash_only_past_a_thousand_characters() {
        let of = |id: &str, headers: &str| {
            let raw = format!(
                "Message-ID: <{id}>\r\n{headers}From: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\n\r\nbody\r\n"
            );
            item(raw.as_bytes(), "INBOX", None, None)
                .unwrap()
                .unwrap()
                .0
        };
        let id = |c: &str, chars: usize| {
            format!("{}@example.com", c.repeat(chars - "@example.com".len()))
        };
        for whole in [id("a", 1_000), id("가", 1_000)] {
            let found = of(&whole, "");
            assert_eq!((&found.id, &found.container.id), (&whole, &whole));
            assert_eq!(found.extra.unwrap()["message_id"], whole);
        }
        for long in [id("a", 1_001), id("가", 1_001)] {
            let found = of(&long, "");
            assert!(found.id.starts_with("sha:"), "{}", found.id);
            assert_eq!(
                found.extra.as_ref().unwrap()["message_id"],
                long.chars().take(1_000).collect::<String>()
            );
            let reply = of("r@example.com", &format!("In-Reply-To: <{long}>\r\n"));
            assert_eq!(
                (reply.reply_to.as_ref(), &reply.container.id),
                (Some(&found.id), &found.id),
                "a reply joins the thread by In-Reply-To alone"
            );
        }
    }
}

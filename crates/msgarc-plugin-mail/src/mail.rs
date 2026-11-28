//! One mail as one item of protocol v1 (`docs/design/plugins.md`, "IMAP plugin").

use mail_parser::{AddressList, Message, MessageParser, TextList};
use msgarc_protocol::{Attachment, Container, Item, Sender};
use serde_json::{Value, json};

/// A body longer than this is cut, so that the item's line stays under the protocol's 8 MB.
pub const MAX_TEXT_CHARS: usize = 1_000_000;

/// Reply and forward prefixes removed from a subject to name its thread.
const PREFIXES: [&str; 6] = ["re:", "fwd:", "fw:", "회신:", "답장:", "전달:"];

/// Lines from which the rest of a body is an earlier mail that Outlook-style clients quote.
const QUOTE_HEADERS: [&str; 2] = ["-----original message-----", "-----원본 메시지-----"];

/// The item of `raw`, a whole message as the server holds it, found in `mailbox`. The time is the
/// mail's `Date`, else `internal` (the IMAP server's INTERNALDATE in RFC 3339), else the date of
/// the newest `Received` header; without any of them there is no item. The second value is true
/// when the body was cut at `MAX_TEXT_CHARS`.
pub fn item(raw: &[u8], mailbox: &str, internal: Option<&str>) -> Option<(Item<Value>, bool)> {
    let message = MessageParser::default().parse(raw)?;
    let id = message
        .message_id()
        .map(str::to_string)
        .unwrap_or_else(|| synthetic_id(&message));
    let parent = first_id(message.in_reply_to());
    let root = first_id(message.references())
        .or_else(|| parent.clone())
        .unwrap_or_else(|| id.clone());
    let from = message.from().and_then(|list| list.mailboxes().next());
    let address = from.and_then(|from| from.address()).map(str::to_lowercase);
    let name = from
        .and_then(|from| from.name())
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .or_else(|| address.clone())
        .unwrap_or_default();
    let ts = message
        .date()
        .filter(|date| date.is_valid())
        .map(|date| date.to_rfc3339())
        .or_else(|| internal.map(str::to_string))
        .or_else(|| {
            // The topmost header is the newest hop: the receiving server's time.
            message
                .all_received()
                .next()
                .and_then(|received| received.date())
                .filter(|date| date.is_valid())
                .map(|date| date.to_rfc3339())
        })?;
    let subject = message.subject().map(str::to_string);
    let mut text = strip_quotes(&message.body_text(0).unwrap_or_default());
    let cut = text.chars().count() > MAX_TEXT_CHARS;
    if cut {
        text = text.chars().take(MAX_TEXT_CHARS).collect();
    }
    let attachments = message
        .attachments()
        .map(|part| Attachment {
            name: part.attachment_name().unwrap_or("attachment").to_string(),
            mime: part.content_type().map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{sub}", ct.ctype()),
                None => ct.ctype().to_string(),
            }),
            size: Some(part.decoded_len() as u64),
        })
        .collect();
    let item = Item {
        id,
        container: Container {
            id: root,
            name: subject.as_deref().map(thread_name),
        },
        sender: Sender { id: address, name },
        ts,
        seq: None,
        text,
        title: subject,
        reply_to: parent,
        attachments,
        extra: Some(json!({
            "message_id": message.message_id(),
            "to": addresses(message.to()),
            "cc": addresses(message.cc()),
            "mailbox": mailbox,
        })),
        labels: Vec::new(),
    };
    Some((item, cut))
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
                .map(str::to_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

/// An id for a mail without `Message-ID`, the same on every run.
fn synthetic_id(message: &Message) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in [
        message.date().map(|d| d.to_rfc3339()).unwrap_or_default(),
        addresses(message.from()).join(","),
        message.subject().unwrap_or_default().to_string(),
        message.body_text(0).unwrap_or_default().into_owned(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    format!("sha:{}", &hasher.finalize().to_hex()[..32])
}

/// `subject` without the reply and forward prefixes, however many and in whatever case.
pub fn thread_name(subject: &str) -> String {
    let mut rest = subject.trim();
    'strip: loop {
        for prefix in PREFIXES {
            let head = rest.get(..prefix.len());
            if head.is_some_and(|head| head.to_lowercase() == prefix) {
                rest = rest[prefix.len()..].trim_start();
                continue 'strip;
            }
        }
        return rest.to_string();
    }
}

/// `body` without the earlier mail it quotes: `>` lines with the attribution line before them, and
/// everything from an Outlook-style quote header on.
pub fn strip_quotes(body: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if QUOTE_HEADERS.contains(&trimmed.to_lowercase().as_str()) {
            break;
        }
        if trimmed.starts_with('>') {
            // The attribution line, such as "On ... wrote:", ends with a colon.
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            if lines.last().is_some_and(|l| l.trim_end().ends_with(':')) {
                lines.pop();
            }
            continue;
        }
        lines.push(line);
    }
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_names_lose_every_reply_and_forward_prefix() {
        for (subject, name) in [
            ("Re: 회의", "회의"),
            ("RE: Fwd: 회의", "회의"),
            ("회신: 답장: 회의", "회의"),
            ("  fw:회의  ", "회의"),
            ("Report: Q4", "Report: Q4"),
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

    #[test]
    fn a_body_over_the_limit_is_cut() {
        let raw = format!(
            "Message-ID: <big@example.com>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
            "가".repeat(MAX_TEXT_CHARS + 10)
        );
        let (found, cut) = item(raw.as_bytes(), "INBOX", None).unwrap();
        assert!(cut);
        assert_eq!(found.text.chars().count(), MAX_TEXT_CHARS);
        let line = serde_json::to_string(&found).unwrap();
        assert!(line.len() < msgarc_protocol::MAX_LINE_BYTES);
    }

    #[test]
    fn a_mail_without_a_valid_date_takes_the_server_time() {
        let raw =
            b"Message-ID: <nd@example.com>\r\nFrom: a@example.com\r\nDate: someday\r\n\r\nbody\r\n";
        let (found, _) = item(raw, "INBOX", Some("2026-11-28T09:00:00+09:00")).unwrap();
        assert_eq!(found.ts, "2026-11-28T09:00:00+09:00");
        assert!(item(raw, "INBOX", None).is_none(), "no time at all");
        let received = b"Message-ID: <rc@example.com>\r\nReceived: from b by c; Fri, 27 Nov 2026 08:00:00 +0900\r\nReceived: from a by b; Fri, 27 Nov 2026 07:59:00 +0900\r\nFrom: a@example.com\r\n\r\nbody\r\n";
        let (found, _) = item(received, "INBOX", None).unwrap();
        assert_eq!(found.ts, "2026-11-27T08:00:00+09:00", "the newest Received");
    }
}

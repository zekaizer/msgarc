//! MAPI properties of the PST reader as text: the property tags, the code page of a message and
//! the decoding of its 8-bit strings, FILETIME, and the rows of a table.

use std::collections::BTreeMap;
use std::rc::Rc;

use encoding_rs::Encoding;
use msgarc_plugin_mail::mail;
use outlook_pst::ltp::prop_context::PropertyValue;
use outlook_pst::ltp::table_context::TableContext;
use outlook_pst::messaging::message::Message;

/// FILETIME counts 100 ns from 1601-01-01; this many seconds lie between that and 1970-01-01.
const FILETIME_TO_UNIX: i64 = 11_644_473_600;

/// MAPI property tags (MS-OXPROPS).
pub(crate) mod tag {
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

/// The code page of a message's 8-bit strings and HTML body.
pub(crate) fn code_page(message: &Rc<dyn Message>) -> u32 {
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
pub(crate) fn text(value: &PropertyValue, code_page: u32) -> Option<String> {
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
pub(crate) fn time(filetime: i64) -> Option<String> {
    let seconds = filetime.div_euclid(10_000_000) - FILETIME_TO_UNIX;
    let nanos = (filetime.rem_euclid(10_000_000) * 100) as i32;
    jiff::Timestamp::new(seconds, nanos)
        .ok()
        .map(|ts| ts.to_string())
}

/// The rows of a table as property maps, each with its row id.
pub(crate) fn rows(
    table: &Rc<dyn TableContext>,
    code_page: u32,
) -> Vec<(u32, BTreeMap<u16, String>)> {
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

#[cfg(test)]
mod tests {
    use outlook_pst::ltp::prop_context::BinaryValue;

    use super::*;

    /// pstsmith writes every message with code page 65001, so a PST file of the tests cannot hold
    /// this one.
    #[test]
    fn code_page_50225_is_read_as_iso_2022_kr() {
        let html = b"<p>\x1b$)C\x0e0(;gGU4O4Y\x0f.</p>".to_vec();
        let value = PropertyValue::Binary(BinaryValue::new(html));
        assert_eq!(text(&value, 50225).as_deref(), Some("<p>감사합니다.</p>"));
    }
}

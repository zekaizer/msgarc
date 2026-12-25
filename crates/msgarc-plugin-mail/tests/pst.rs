//! R20: the PST plugin as the host sees it, run as a process on synthetic PST files.

mod common;

use std::collections::HashSet;

use common::*;
use serde_json::{Value, json};

fn item<'a>(run: &'a Run, id: &str) -> &'a Value {
    run.items()
        .into_iter()
        .find(|item| item["id"] == id)
        .unwrap_or_else(|| panic!("no item {id}: {:?}", run.ids()))
}

fn config(paths: &[&std::path::Path]) -> Value {
    json!({"paths": paths})
}

fn same_time(ts: &Value, expected: &str) -> bool {
    let ts: jiff::Timestamp = ts.as_str().unwrap().parse().unwrap();
    ts == expected.parse::<jiff::Timestamp>().unwrap()
}

#[test]
fn describe_names_an_incremental_email_source() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(&[dir.path()]);
    config["restrictions"] = json!(["corp"]);
    let run = pst("describe", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let mut described = run.records.clone();
    let annotator = described[0].as_object_mut().unwrap().remove("annotator");
    assert!(annotator.unwrap().as_str().unwrap().starts_with("mail-"));
    assert_eq!(
        described,
        [
            json!({"protocol": 2, "name": "pst", "kind": "email", "restrictions": ["corp"], "capabilities": {"incremental": true, "deletes": false, "attachments": true, "discard": false, "annotate": true, "read": true}})
        ]
    );
}

#[test]
fn r20_an_archive_is_read_into_threads_with_the_shared_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    pst_file(
        &file,
        &[
            ("Inbox", &[FIRST, SECOND_REPLY, LEGACY, HTML]),
            ("Sent Items", &[REPLY]),
        ],
    );
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.records.last().unwrap(), &json!({"type": "done"}));
    let mut ids = run.ids();
    ids.sort();
    assert_eq!(ids.len(), 5, "{ids:?}");
    assert!(ids.contains(&"t1@example.com") && ids.contains(&"t2@example.com"));

    let first = item(&run, "t1@example.com");
    assert_eq!(
        first["container"],
        json!({"id": "t1@example.com", "name": "주간 회의 일정"})
    );
    assert_eq!(
        first["sender"],
        json!({"id": "hong@example.com", "name": "홍길동"})
    );
    assert!(
        same_time(&first["ts"], "2026-11-26T10:00:00+09:00"),
        "{}",
        first["ts"]
    );
    assert_eq!(first["title"], "주간 회의 일정");
    assert_eq!(first["text"], "이번 주 회의는 목요일 3시입니다.");
    assert_eq!(first["extra"]["mailbox"], "Inbox");
    assert_eq!(first["extra"]["pst"], "archive.pst");
    assert!(
        first["extra"]["headers"]
            .as_str()
            .is_some_and(|h| h.starts_with("Message-ID: <t1@example.com>\nFrom:")),
        "{}",
        first["extra"]
    );

    let reply = item(&run, "t2@example.com");
    assert_eq!(reply["container"]["id"], "t1@example.com");
    assert_eq!(reply["reply_to"], "t1@example.com");
    assert_eq!(reply["text"], "참석하겠습니다.");
    assert_eq!(reply["extra"]["mailbox"], "Sent Items");
    assert_eq!(reply["extra"]["to"], json!(["hong@example.com"]));
    assert_eq!(reply["extra"]["cc"], json!(["kim@example.com"]));
    assert_eq!(reply["folder"], "Sent Items");
    let recipients: Vec<(String, String)> = reply["recipients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["role"].as_str().unwrap().to_string(),
                r["address"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        recipients,
        [
            ("to".to_string(), "hong@example.com".to_string()),
            ("cc".to_string(), "kim@example.com".to_string())
        ]
    );
    assert_eq!(reply["recipients"][0]["name"], "홍길동");

    let second = item(&run, "t3@example.com");
    assert_eq!(second["container"]["id"], "t1@example.com");
    assert_eq!(second["container"]["name"], "주간 회의 일정");
    assert_eq!(second["text"], "감사합니다.");

    assert_eq!(item(&run, "k1@example.com")["title"], "분기 공지");

    let html = run
        .items()
        .into_iter()
        .find(|i| i["title"] == "점심 투표")
        .unwrap();
    assert!(html["id"].as_str().unwrap().starts_with("sha:"));
    assert!(
        html["text"].as_str().unwrap().contains("점심 메뉴 투표"),
        "{}",
        html["text"]
    );
    assert_eq!(html["attachments"][0]["name"], "menu.pdf");
    assert_eq!(html["attachments"][0]["mime"], "application/pdf");
}

#[test]
fn a_forward_keeps_the_mail_it_forwards_and_a_reply_loses_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    pst_file(&file, &[("Inbox", &[FORWARD, SECOND_REPLY])]);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        item(&run, "f1@example.com")["text"],
        "참고하세요.\n\n-----Original Message-----\nFrom: 홍길동\n이번 주 회의는 목요일 3시입니다."
    );
    assert_eq!(item(&run, "t3@example.com")["text"], "감사합니다.");
}

#[test]
fn a_blockquote_is_quoted_mail_only_in_a_reply() {
    let newsletter = "Message-ID: <n1@example.com>
From: news@example.com
To: tester@example.com
Subject: 주간 소식
Date: Fri, 27 Nov 2026 09:00:00 +0900
Content-Type: text/html; charset=utf-8

<p>이번 주 소식입니다.</p><blockquote><p>좋은 글은 짧다.</p></blockquote><p>다음 주에 뵙겠습니다.</p>
";
    let reply = newsletter
        .replace("<n1@", "<n2@")
        .replace("Subject:", "In-Reply-To: <n1@example.com>\nSubject:");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    pst_file(&file, &[("Inbox", &[newsletter, &reply])]);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        item(&run, "n1@example.com")["text"],
        "이번 주 소식입니다.\n좋은 글은 짧다.\n다음 주에 뵙겠습니다."
    );
    assert_eq!(
        item(&run, "n2@example.com")["text"],
        "이번 주 소식입니다.\n다음 주에 뵙겠습니다."
    );
}

#[test]
fn a_blank_plain_body_gives_way_to_the_html_body() {
    let mail = "Message-ID: <b1@example.com>
From: hong@example.com
To: tester@example.com
Subject: 공사 안내
Date: Fri, 27 Nov 2026 09:00:00 +0900
MIME-Version: 1.0
Content-Type: multipart/alternative; boundary=\"b\"

--b
Content-Type: text/plain; charset=utf-8

\u{20}

--b
Content-Type: text/html; charset=utf-8

<p>내일 3층 공사가 있습니다.</p>
--b--
";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    pst_file(&file, &[("Inbox", &[mail])]);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        item(&run, "b1@example.com")["text"],
        "내일 3층 공사가 있습니다."
    );
}

/// Offsets in a Unicode PST file of [MS-PST] 2.2.2.6 (HEADER): the root pages of the node B-tree
/// and of the block B-tree, and the encoding of the data blocks.
const NODE_TREE: usize = 224;
const BLOCK_TREE: usize = 240;
const CRYPT_METHOD: usize = 513;

/// [MS-PST] 2.2.2.1: the node type of a mail, and the node of the message store.
const MESSAGE_NODE: u32 = 0x04;
const MESSAGE_STORE: u32 = 0x21;

/// [MS-PST] 5.1: the table through which permute encoding, which pstsmith writes, maps each byte of
/// a data block.
const PERMUTE: [u8; 256] = [
    0x41, 0x36, 0x13, 0x62, 0xa8, 0x21, 0x6e, 0xbb, 0xf4, 0x16, 0xcc, 0x04, 0x7f, 0x64, 0xe8, 0x5d,
    0x1e, 0xf2, 0xcb, 0x2a, 0x74, 0xc5, 0x5e, 0x35, 0xd2, 0x95, 0x47, 0x9e, 0x96, 0x2d, 0x9a, 0x88,
    0x4c, 0x7d, 0x84, 0x3f, 0xdb, 0xac, 0x31, 0xb6, 0x48, 0x5f, 0xf6, 0xc4, 0xd8, 0x39, 0x8b, 0xe7,
    0x23, 0x3b, 0x38, 0x8e, 0xc8, 0xc1, 0xdf, 0x25, 0xb1, 0x20, 0xa5, 0x46, 0x60, 0x4e, 0x9c, 0xfb,
    0xaa, 0xd3, 0x56, 0x51, 0x45, 0x7c, 0x55, 0x00, 0x07, 0xc9, 0x2b, 0x9d, 0x85, 0x9b, 0x09, 0xa0,
    0x8f, 0xad, 0xb3, 0x0f, 0x63, 0xab, 0x89, 0x4b, 0xd7, 0xa7, 0x15, 0x5a, 0x71, 0x66, 0x42, 0xbf,
    0x26, 0x4a, 0x6b, 0x98, 0xfa, 0xea, 0x77, 0x53, 0xb2, 0x70, 0x05, 0x2c, 0xfd, 0x59, 0x3a, 0x86,
    0x7e, 0xce, 0x06, 0xeb, 0x82, 0x78, 0x57, 0xc7, 0x8d, 0x43, 0xaf, 0xb4, 0x1c, 0xd4, 0x5b, 0xcd,
    0xe2, 0xe9, 0x27, 0x4f, 0xc3, 0x08, 0x72, 0x80, 0xcf, 0xb0, 0xef, 0xf5, 0x28, 0x6d, 0xbe, 0x30,
    0x4d, 0x34, 0x92, 0xd5, 0x0e, 0x3c, 0x22, 0x32, 0xe5, 0xe4, 0xf9, 0x9f, 0xc2, 0xd1, 0x0a, 0x81,
    0x12, 0xe1, 0xee, 0x91, 0x83, 0x76, 0xe3, 0x97, 0xe6, 0x61, 0x8a, 0x17, 0x79, 0xa4, 0xb7, 0xdc,
    0x90, 0x7a, 0x5c, 0x8c, 0x02, 0xa6, 0xca, 0x69, 0xde, 0x50, 0x1a, 0x11, 0x93, 0xb9, 0x52, 0x87,
    0x58, 0xfc, 0xed, 0x1d, 0x37, 0x49, 0x1b, 0x6a, 0xe0, 0x29, 0x33, 0x99, 0xbd, 0x6c, 0xd9, 0x94,
    0xf3, 0x40, 0x54, 0x6f, 0xf0, 0xc6, 0x73, 0xb8, 0xd6, 0x3e, 0x65, 0x18, 0x44, 0x1f, 0xdd, 0x67,
    0x10, 0xf1, 0x0c, 0x19, 0xec, 0xae, 0x03, 0xa1, 0x14, 0x7b, 0xa9, 0x0b, 0xff, 0xf8, 0xa3, 0xc0,
    0xa2, 0x01, 0xf7, 0x2e, 0xbc, 0x24, 0x68, 0x75, 0x0d, 0xfe, 0xba, 0x2f, 0xb5, 0xd0, 0xda, 0x3d,
];

fn number(bytes: &[u8], at: usize) -> usize {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
}

/// [MS-PST] 5.3: the CRC of a page or of a block.
fn crc(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xedb8_8320 * (crc & 1))
        })
    })
}

/// Calls `edit` with each leaf entry of the B-tree whose root the header names at `root`, and gives
/// each page its CRC again ([MS-PST] 2.2.2.7.7 BTPAGE).
fn edit_entries(file: &mut [u8], root: usize, mut edit: impl FnMut(&mut [u8])) {
    let mut pages = vec![number(file, root)];
    while let Some(at) = pages.pop() {
        let page = &mut file[at..at + 512];
        let (entries, size, level) = (page[488] as usize, page[490] as usize, page[491]);
        for entry in (0..entries).map(|i| i * size) {
            if level > 0 {
                pages.push(number(page, entry + 16));
            } else {
                edit(&mut page[entry..entry + size]);
            }
        }
        let crc = crc(&page[..496]);
        page[500..504].copy_from_slice(&crc.to_le_bytes());
    }
}

/// A node of the node B-tree ([MS-PST] 2.2.2.7.7.4 NBTENTRY).
#[derive(Clone, Copy)]
struct Node {
    id: u32,
    data: usize,
    parent: u32,
}

/// The nodes of `file` by id.
fn nodes(file: &mut [u8]) -> Vec<Node> {
    let mut nodes = Vec::new();
    edit_entries(file, NODE_TREE, |entry| {
        nodes.push(Node {
            id: u32::from_le_bytes(entry[..4].try_into().unwrap()),
            data: number(entry, 8),
            parent: u32::from_le_bytes(entry[24..28].try_into().unwrap()),
        })
    });
    nodes.sort_by_key(|node| node.id);
    nodes
}

/// The offset and the size of the data of block `id` ([MS-PST] 2.2.2.7.7.3 BBTENTRY).
fn block(file: &mut [u8], id: usize) -> (usize, usize) {
    let mut found = None;
    edit_entries(file, BLOCK_TREE, |entry| {
        if number(entry, 0) == id {
            found = Some((
                number(entry, 8),
                usize::from(entry[16]) | usize::from(entry[17]) << 8,
            ));
        }
    });
    found.unwrap_or_else(|| panic!("no block {id:#x}"))
}

/// The node of the first mail in the Unicode PST file at `path`.
fn first_mail(path: &std::path::Path) -> Node {
    let mut file = std::fs::read(path).unwrap();
    nodes(&mut file)
        .into_iter()
        .find(|node| node.id & 0x1f == MESSAGE_NODE)
        .unwrap()
}

/// Takes the sub-node tree, which holds the recipients and the attachments, from every mail of the
/// Unicode PST file at `path`, and returns how many mails there were.
fn drop_sub_nodes(path: &std::path::Path) -> usize {
    let mut file = std::fs::read(path).unwrap();
    let mut mails = 0;
    edit_entries(&mut file, NODE_TREE, |entry| {
        if u32::from(entry[0]) & 0x1f == MESSAGE_NODE {
            entry[16..24].fill(0);
            mails += 1;
        }
    });
    std::fs::write(path, file).unwrap();
    mails
}

/// Makes the last allocation of the heap of node `id` end past its block, with a valid CRC, so that
/// reading the node slices beyond the block: outlook-pst panics there ([MS-PST] 2.3.1.5 HNPAGEMAP).
fn overrun_heap(path: &std::path::Path, id: u32) {
    let mut file = std::fs::read(path).unwrap();
    assert_eq!(file[CRYPT_METHOD], 1, "permute encoding");
    let node = nodes(&mut file).into_iter().find(|n| n.id == id).unwrap();
    let (at, size) = block(&mut file, node.data);
    let mut decode = [0u8; 256];
    for (plain, encoded) in PERMUTE.iter().enumerate() {
        decode[usize::from(*encoded)] = plain as u8;
    }
    let mut data: Vec<u8> = file[at..at + size]
        .iter()
        .map(|b| decode[usize::from(*b)])
        .collect();
    let u16_at = |data: &[u8], at: usize| usize::from(data[at]) | usize::from(data[at + 1]) << 8;
    let map = u16_at(&data, 0);
    let last = map + 4 + 2 * u16_at(&data, map);
    data[last..last + 2].copy_from_slice(&u16::MAX.to_le_bytes());
    let data: Vec<u8> = data.iter().map(|b| PERMUTE[usize::from(*b)]).collect();
    file[at..at + size].copy_from_slice(&data);
    let trailer = at + (size + 16).div_ceil(64) * 64 - 16;
    file[trailer + 4..trailer + 8].copy_from_slice(&crc(&data).to_le_bytes());
    std::fs::write(path, file).unwrap();
}

/// Turns a byte of the data of node `id`, so that its CRC fails and the node cannot be read.
fn break_node(path: &std::path::Path, id: u32) {
    let mut file = std::fs::read(path).unwrap();
    let node = nodes(&mut file).into_iter().find(|n| n.id == id).unwrap();
    let (at, _) = block(&mut file, node.data);
    file[at] ^= 0xff;
    std::fs::write(path, file).unwrap();
}

/// Gives the folder `id` the hierarchy table of its parent, so that the folder is its own subfolder.
fn loop_folder(path: &std::path::Path, id: u32) {
    let mut file = std::fs::read(path).unwrap();
    let parent = nodes(&mut file)
        .into_iter()
        .find(|n| n.id == id)
        .unwrap()
        .parent;
    // [MS-PST] 2.4.4: a folder's hierarchy table is the node of its index with type 0x0D.
    let table = |folder: u32| (folder & !0x1f) | 0x0d;
    let mut rows = None;
    edit_entries(&mut file, NODE_TREE, |entry| {
        if entry[..4] == table(parent).to_le_bytes() {
            rows = Some(entry[8..24].to_vec());
        }
    });
    let rows = rows.unwrap();
    edit_entries(&mut file, NODE_TREE, |entry| {
        if entry[..4] == table(id).to_le_bytes() {
            entry[8..24].copy_from_slice(&rows);
        }
    });
    std::fs::write(path, file).unwrap();
}

/// Gives every folder that holds a mail the hierarchy table of the folder above them, so that each
/// lists all of them: the walk goes down one level from each to the next it has not read.
fn chain_folders(path: &std::path::Path) {
    let mut file = std::fs::read(path).unwrap();
    let nodes = nodes(&mut file);
    let folders: HashSet<u32> = nodes
        .iter()
        .filter(|n| n.id & 0x1f == MESSAGE_NODE)
        .map(|n| n.parent)
        .collect();
    let top = nodes
        .iter()
        .find(|n| folders.contains(&n.id))
        .unwrap()
        .parent;
    let table = |folder: u32| (folder & !0x1f) | 0x0d;
    let mut rows = None;
    edit_entries(&mut file, NODE_TREE, |entry| {
        if entry[..4] == table(top).to_le_bytes() {
            rows = Some(entry[8..24].to_vec());
        }
    });
    let rows = rows.unwrap();
    let tables: HashSet<u32> = folders.iter().map(|folder| table(*folder)).collect();
    edit_entries(&mut file, NODE_TREE, |entry| {
        if tables.contains(&u32::from_le_bytes(entry[..4].try_into().unwrap())) {
            entry[8..24].copy_from_slice(&rows);
        }
    });
    std::fs::write(path, file).unwrap();
}

#[test]
fn r20_a_mail_without_a_sub_node_tree_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    pst_file(&file, &[("Inbox", &[FIRST, SECOND_REPLY])]);
    assert_eq!(drop_sub_nodes(&file), 2);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t1@example.com", "t3@example.com"]);
    let first = item(&run, "t1@example.com");
    assert_eq!(first["text"], "이번 주 회의는 목요일 3시입니다.");
    assert_eq!(first["sender"]["name"], "홍길동");
    assert_eq!(first.get("attachments"), None);
}

#[test]
fn r20_a_mail_in_two_files_of_a_folder_keeps_one_id() {
    let dir = tempfile::tempdir().unwrap();
    pst_file(&dir.path().join("a.pst"), &[("Inbox", &[FIRST, HTML])]);
    pst_file(
        &dir.path().join("b.pst"),
        &[("Inbox", &[HTML]), ("Sent Items", &[REPLY])],
    );
    std::fs::write(dir.path().join("notes.txt"), "not a PST").unwrap();
    let run = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let files: Vec<&str> = run
        .items()
        .iter()
        .map(|i| i["extra"]["pst"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["a.pst", "a.pst", "b.pst", "b.pst"], "name order");
    let html: Vec<&Value> = run
        .items()
        .into_iter()
        .filter(|i| i["title"] == "점심 투표")
        .collect();
    assert_eq!(html.len(), 2);
    assert_eq!(
        html[0]["id"], html[1]["id"],
        "no Message-ID, the same synthetic id in both files"
    );
}

#[test]
fn r20_a_file_that_did_not_change_is_not_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.pst"), dir.path().join("b.pst"));
    pst_file(&a, &[("Inbox", &[FIRST])]);
    pst_file(&b, &[("Inbox", &[LEGACY])]);
    let first = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(first.success, "{}", first.stderr);
    let cursor = first.last_cursor();
    assert_eq!(cursor["v"], 2);
    assert_eq!(cursor["files"].as_object().unwrap().len(), 2);

    let nothing = pst("fetch", &config(&[dir.path()]), &cursor);
    assert!(nothing.success, "{}", nothing.stderr);
    assert!(nothing.ids().is_empty(), "{:?}", nothing.ids());

    pst_file(&b, &[("Inbox", &[LEGACY, SECOND_REPLY])]);
    let changed = pst("fetch", &config(&[dir.path()]), &cursor);
    assert!(changed.success, "{}", changed.stderr);
    assert_eq!(
        changed.ids(),
        ["k1@example.com", "t3@example.com"],
        "the changed file from its start, the other one skipped"
    );
}

#[test]
fn a_cursor_follows_every_hundred_messages_and_a_run_goes_on_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.pst");
    let mails: Vec<String> = (0..250)
        .map(|i| FIRST.replace("t1@example.com", &format!("n{i}@example.com")))
        .collect();
    let mails: Vec<&str> = mails.iter().map(String::as_str).collect();
    pst_file(&file, &[("Inbox", &mails)]);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let mut seen = 0;
    let mut cursors = Vec::new();
    for record in &run.records {
        match record["type"].as_str() {
            Some("item") => seen += 1,
            Some("cursor") => cursors.push((seen, record["value"].clone())),
            _ => {}
        }
    }
    let at: Vec<usize> = cursors.iter().map(|(n, _)| *n).collect();
    assert_eq!(at, [100, 200, 250]);
    let after_100 = cursors[0].1.clone();
    let rest = pst("fetch", &config(&[&file]), &after_100);
    assert!(rest.success, "{}", rest.stderr);
    assert_eq!(rest.ids().len(), 150, "from the cursor, not from the start");
    assert_eq!(rest.ids()[0], run.ids()[100]);
}

#[test]
fn deleted_items_are_left_out_unless_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    pst_file(&file, &[("Inbox", &[FIRST]), ("Deleted Items", &[LEGACY])]);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert_eq!(run.ids(), ["t1@example.com"]);
    let mut config = config(&[&file]);
    config["include_deleted"] = json!(true);
    let all = pst("fetch", &config, &Value::Null);
    assert_eq!(all.items().len(), 2);
}

#[test]
fn stats_count_without_showing_content() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    pst_file(
        &file,
        &[
            ("Inbox", &[FIRST, SECOND_REPLY, LEGACY, HTML]),
            ("Sent Items", &[REPLY]),
        ],
    );
    std::fs::write(dir.path().join("broken.pst"), b"not a PST file at all").unwrap();
    let (ok, out, err) = pst_command(&[std::path::Path::new("--stats"), dir.path()]);
    assert!(ok, "{err}");
    for line in [
        "files: 2",
        "files not readable: 1",
        "messages: 5",
        "messages not readable: 0",
        "with Message-ID: 4",
        "with In-Reply-To: 2",
        "with References: 2",
        "body plain text: 4",
        "body HTML only: 1",
        "body RTF only: 0",
        "sender SMTP: 5",
        "sender Exchange: 0",
        "with internet headers: 5",
    ] {
        assert!(out.lines().any(|l| l.trim() == line), "{line}: {out}");
    }
    for private in ["주간", "홍길동", "example.com", "점심", "Inbox"] {
        assert!(!out.contains(private), "{private} shown: {out}");
    }
}

#[test]
fn stats_count_what_a_broken_file_holds_and_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let panics = dir.path().join("a.pst");
    pst_file(&panics, &[("Inbox", &[FIRST, LEGACY])]);
    overrun_heap(&panics, first_mail(&panics).id);
    let folder = dir.path().join("b.pst");
    pst_file(&folder, &[("Inbox", &[FIRST]), ("Sent Items", &[REPLY])]);
    break_node(&folder, first_mail(&folder).parent);
    let looped = dir.path().join("c.pst");
    pst_file(&looped, &[("Inbox", &[FIRST]), ("Sent Items", &[REPLY])]);
    loop_folder(&looped, first_mail(&looped).parent);
    let store = dir.path().join("d.pst");
    pst_file(&store, &[("Inbox", &[FIRST])]);
    overrun_heap(&store, MESSAGE_STORE);
    pst_file(&dir.path().join("e.pst"), &[("Inbox", &[SECOND_REPLY])]);
    let (ok, out, err) = pst_command(&[std::path::Path::new("--stats"), dir.path()]);
    assert!(ok, "{err}");
    for line in [
        "files: 5",
        "files not readable: 1",
        "folders not readable: 1",
        "messages: 5",
        "messages not readable: 1",
    ] {
        assert!(out.lines().any(|l| l.trim() == line), "{line}: {out}");
    }
}

/// A mail of the thread `a`, `b`, `c` with these reply headers.
fn in_thread(id: &str, reply: &str) -> String {
    format!(
        "Message-ID: <{id}@example.com>\nFrom: a@example.com\nTo: b@example.com\nSubject: 일정\n\
         Date: Fri, 27 Nov 2026 09:00:00 +0900\n{reply}Content-Type: text/plain; charset=utf-8\n\n본문\n"
    )
}

#[test]
fn r20_a_mail_states_the_aliases_of_its_thread() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.pst");
    let b = in_thread("b", "In-Reply-To: <a@example.com>\n");
    let c = in_thread(
        "c",
        "In-Reply-To: <b@example.com>\nThread-Index: AdxeKhFAq6urq6urq6urq6urq6urqw==\n",
    );
    let d = in_thread(
        "d",
        "In-Reply-To: <c@example.com>\nReferences: <a@example.com> <b@example.com>\n <c@example.com>\n",
    );
    pst_file(&file, &[("Inbox", &[&b, &c, &d])]);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let container = |id: &str| item(&run, id)["container"].clone();
    assert_eq!(
        container("b@example.com"),
        json!({"id": "a@example.com", "name": "일정", "aliases": ["b@example.com"]})
    );
    assert_eq!(
        container("c@example.com"),
        json!({"id": "b@example.com", "name": "일정", "aliases": [
            "c@example.com", "thread-index:abababababababababababababababab"]})
    );
    assert_eq!(
        container("d@example.com"),
        json!({"id": "a@example.com", "name": "일정", "aliases": [
            "d@example.com", "c@example.com", "b@example.com"]})
    );
}

#[test]
fn stats_count_the_replies_cut_off_from_their_thread_wherever_they_are() {
    let a = in_thread("a", "");
    let b = in_thread("b", "In-Reply-To: <a@example.com>\n");
    let c = in_thread("c", "In-Reply-To: <b@example.com>\n");
    let referenced = in_thread(
        "c",
        "In-Reply-To: <b@example.com>\nReferences: <a@example.com> <b@example.com>\n",
    );
    let counts = |files: &[&[&str]]| {
        let dir = tempfile::tempdir().unwrap();
        for (i, mails) in files.iter().enumerate() {
            pst_file(&dir.path().join(format!("{i}.pst")), &[("Inbox", mails)]);
        }
        let (ok, out, err) = pst_command(&[std::path::Path::new("--stats"), dir.path()]);
        assert!(ok, "{err}");
        for private in ["example.com", "일정", "본문"] {
            assert!(!out.contains(private), "{private} shown: {out}");
        }
        let count = |key: &str| {
            out.lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| panic!("no {key}: {out}"))
                .parse::<u64>()
                .unwrap()
        };
        (
            count("with In-Reply-To but no References: "),
            count("with In-Reply-To but no References, to a reply in the files: "),
        )
    };
    assert_eq!(counts(&[&[&a, &b, &c]]), (2, 1));
    assert_eq!(
        counts(&[&[&c], &[&b, &a]]),
        (2, 1),
        "the parent read later, in another file"
    );
    assert_eq!(counts(&[&[&a, &b, &referenced]]), (1, 0));
    assert_eq!(counts(&[&[&c]]), (1, 0), "a parent outside the files");
}

#[test]
fn a_missing_path_fails_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let run = pst(
        "fetch",
        &config(&[&dir.path().join("nowhere.pst")]),
        &Value::Null,
    );
    assert!(!run.success);
    assert!(run.stderr.contains("nowhere.pst"), "{}", run.stderr);
}

#[test]
fn a_file_that_is_not_a_pst_is_logged_and_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    pst_file(&dir.path().join("a.pst"), &[("Inbox", &[FIRST])]);
    std::fs::write(dir.path().join("b.pst"), b"not a PST file at all").unwrap();
    pst_file(&dir.path().join("c.pst"), &[("Inbox", &[LEGACY])]);
    let run = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t1@example.com", "k1@example.com"]);
    assert!(
        run.records
            .iter()
            .any(|r| r["type"] == "log" && r["msg"].as_str().unwrap().contains("b.pst")),
        "{:?}",
        run.records
    );
    assert!(
        !run.last_cursor()["files"]
            .as_object()
            .unwrap()
            .keys()
            .any(|k| k.ends_with("b.pst")),
        "tried again on the next run"
    );
}

/// The `log` warnings of `run`.
fn warnings(run: &Run) -> Vec<&str> {
    run.records
        .iter()
        .filter(|r| r["type"] == "log" && r["level"] == "warn")
        .map(|r| r["msg"].as_str().unwrap())
        .collect()
}

#[test]
fn a_mail_that_makes_the_reader_panic_is_passed_over_and_the_files_are_read_on() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.pst");
    pst_file(&a, &[("Inbox", &[FIRST, LEGACY])]);
    overrun_heap(&a, first_mail(&a).id);
    pst_file(&dir.path().join("b.pst"), &[("Inbox", &[REPLY])]);
    let run = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        ["k1@example.com", "t2@example.com"],
        "the mail after the broken one, and the next file"
    );
    assert!(
        warnings(&run)
            .iter()
            .any(|w| w.contains("a.pst") && w.contains("not readable")),
        "{:?}",
        run.records
    );
    let again = pst("fetch", &config(&[dir.path()]), &run.last_cursor());
    assert!(again.success, "{}", again.stderr);
    assert!(
        again
            .records
            .iter()
            .all(|r| r["type"] != "item" && r["type"] != "log"),
        "the cursor passed the broken mail: {:?}",
        again.records
    );
}

#[test]
fn a_file_that_makes_the_reader_panic_as_it_opens_is_passed_over_and_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.pst");
    pst_file(&a, &[("Inbox", &[FIRST])]);
    overrun_heap(&a, MESSAGE_STORE);
    pst_file(&dir.path().join("b.pst"), &[("Inbox", &[REPLY])]);
    let run = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t2@example.com"]);
    assert!(
        warnings(&run).iter().any(|w| w.contains("a.pst")),
        "{:?}",
        run.records
    );
    let again = pst("fetch", &config(&[dir.path()]), &run.last_cursor());
    assert!(again.success, "{}", again.stderr);
    assert!(
        warnings(&again).iter().any(|w| w.contains("a.pst")),
        "tried again: {:?}",
        again.records
    );
}

#[test]
fn a_folder_that_cannot_be_opened_is_passed_over_and_the_others_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.pst");
    pst_file(&a, &[("Inbox", &[FIRST]), ("Sent Items", &[REPLY])]);
    break_node(&a, first_mail(&a).parent);
    pst_file(&dir.path().join("b.pst"), &[("Inbox", &[LEGACY])]);
    let run = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(run.ids(), ["t2@example.com", "k1@example.com"]);
    assert!(
        warnings(&run)
            .iter()
            .any(|w| w.contains("a.pst") && w.contains("folder")),
        "{:?}",
        run.records
    );
}

#[test]
fn a_folder_that_is_its_own_subfolder_is_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.pst");
    pst_file(&a, &[("Inbox", &[FIRST]), ("Sent Items", &[REPLY])]);
    loop_folder(&a, first_mail(&a).parent);
    pst_file(&dir.path().join("b.pst"), &[("Inbox", &[LEGACY])]);
    let run = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.ids(),
        ["t1@example.com", "t2@example.com", "k1@example.com"]
    );
}

#[test]
fn folders_deeper_than_the_limit_are_not_readable_and_the_others_are_read() {
    const DEPTH: usize = 300;
    let mails: Vec<String> = (0..DEPTH + 2)
        .map(|i| {
            format!(
                "Message-ID: <c{i}@example.com>\nFrom: a@example.com\nSubject: 단계\n\
                 Date: Fri, 27 Nov 2026 09:00:00 +0900\n\n{i}\n"
            )
        })
        .collect();
    // Names of two characters, so that the path of the deepest folder is not cut at 1,000.
    let digit = |d: usize| char::from_digit(d as u32, 36).unwrap();
    let names: Vec<String> = (0..mails.len())
        .map(|i| [digit(i / 36), digit(i % 36)].iter().collect())
        .collect();
    let mails: Vec<[&str; 1]> = mails.iter().map(|mail| [mail.as_str()]).collect();
    let folders: Vec<(&str, &[&str])> = names
        .iter()
        .zip(&mails)
        .map(|(name, mails)| (name.as_str(), mails.as_slice()))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.pst");
    pst_file(&a, &folders);
    chain_folders(&a);
    pst_file(&dir.path().join("b.pst"), &[("Inbox", &[LEGACY])]);
    let run = pst("fetch", &config(&[dir.path()]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let ids = run.ids();
    assert_eq!(ids.len(), DEPTH + 1, "{ids:?}");
    assert_eq!(ids.last(), Some(&"k1@example.com"), "the next file");
    let mut levels: Vec<usize> = run.items()[..DEPTH]
        .iter()
        .map(|item| item["folder"].as_str().unwrap().split('/').count())
        .collect();
    levels.sort_unstable();
    assert_eq!(
        levels,
        (1..=DEPTH).collect::<Vec<_>>(),
        "one folder on each level"
    );
    assert!(
        warnings(&run).contains(&"2 folders in a.pst are not readable; passed over"),
        "{:?}",
        warnings(&run)
    );
}

#[test]
fn a_folder_name_is_cut_at_the_bound_of_a_name_where_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.pst");
    let long = "폴".repeat(1_500);
    let mut converter = pstsmith::convert::mail::Converter::create(
        pstsmith::convert::Output::File(a.clone()),
        &pstsmith::convert::ManifestOptions::default(),
    )
    .unwrap();
    converter
        .add_eml(&["Inbox", &long], FIRST.replace('\n', "\r\n").as_bytes())
        .unwrap();
    converter.finish().unwrap();
    let run = pst("fetch", &config(&[&a]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        item(&run, "t1@example.com")["extra"]["mailbox"],
        format!("Inbox/{}", "폴".repeat(1_000))
    );
}

#[test]
fn r42_annotate_states_the_category_of_a_stored_mail() {
    let config = json!({"paths": ["/nowhere"]});
    let run = annotate(
        "pst",
        &config,
        &[
            stored("m1", "From: a@example.com"),
            stored("m2", "X-Gerrit-MessageType: comment"),
        ],
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        run.records,
        [
            json!({"type": "category", "id": "m1"}),
            json!({"type": "category", "id": "m2", "category": "auto/gerrit"}),
            json!({"type": "done"}),
        ]
    );
}

/// Each item's id, `ref` and text, as `fetch` wrote them.
fn texts(run: &Run) -> Vec<(String, String, String)> {
    let field = |item: &Value, name: &str| item[name].as_str().unwrap_or_default().to_string();
    run.items()
        .iter()
        .map(|item| (field(item, "id"), field(item, "ref"), field(item, "text")))
        .collect()
}

#[test]
fn r53_a_ref_reads_the_text_that_fetch_wrote_also_after_the_file_moved() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("2025");
    std::fs::create_dir(&sub).unwrap();
    pst_file(
        &dir.path().join("a.pst"),
        &[
            ("Inbox", &[FIRST, SECOND_REPLY, LEGACY]),
            ("Sent Items", &[REPLY]),
        ],
    );
    pst_file(&sub.join("b.pst"), &[("Inbox", &[HTML, FORWARD])]);
    let config = json!({"paths": [dir.path()], "recursive": true});
    let run = pst("fetch", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let stored = texts(&run);
    assert_eq!(stored.len(), 6, "the folder is read with its subfolder");

    std::fs::rename(dir.path().join("a.pst"), sub.join("renamed.pst")).unwrap();
    let refs: Vec<&str> = stored.iter().map(|(_, r, _)| r.as_str()).collect();
    let answers = pst_read(&config, &refs);
    let expected: Vec<Value> = stored
        .iter()
        .map(|(_, reference, text)| json!({"type": "text", "text": text, "ref": reference}))
        .collect();
    assert_eq!(answers, expected);

    let again = pst("fetch", &config, &run.last_cursor());
    assert!(again.success, "{}", again.stderr);
    assert!(again.items().is_empty(), "a moved file is not read again");
}

#[test]
fn r55_a_ref_whose_file_or_mail_is_not_there_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.pst");
    pst_file(&file, &[("Inbox", &[FIRST])]);
    let config = config(&[dir.path()]);
    let run = pst("fetch", &config, &Value::Null);
    let reference = texts(&run)[0].1.clone();
    let (key, _) = reference.split_once(':').expect("a file and a message");

    let absent = format!("{key}:4");
    let answers = pst_read(&config, &[&absent, "elsewhere:2097188", &reference]);
    assert_eq!(answers[0]["code"], "gone", "{}", answers[0]);
    assert_eq!(answers[1]["code"], "unavailable", "{}", answers[1]);
    assert_eq!(answers[2]["type"], "text", "{}", answers[2]);

    std::fs::remove_file(&file).unwrap();
    assert_eq!(pst_read(&config, &[&reference])[0]["code"], "unavailable");
}

#[test]
fn a_ref_whose_mail_makes_the_reader_panic_is_gone_and_the_other_refs_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.pst");
    pst_file(&file, &[("Inbox", &[HTML, LEGACY])]);
    let config = config(&[dir.path()]);
    let whole = pst("fetch", &config, &Value::Null);
    let attachment = whole.items()[0]["attachments"][0]["ref"]
        .as_str()
        .unwrap()
        .to_string();
    let broken = first_mail(&file).id;
    overrun_heap(&file, broken);
    // The file has another key now; its mails keep their nodes.
    let run = pst("fetch", &config, &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let legacy = item(&run, "k1@example.com")["ref"].as_str().unwrap();
    let (key, _) = legacy.split_once(':').unwrap();
    let (_, nodes) = attachment.split_once(':').unwrap();

    // A file whose store makes the reader panic as it opens, named by its key.
    let file_key = |path: &std::path::Path| {
        let bytes = std::fs::read(path).unwrap();
        let head = blake3::hash(&bytes[..64 * 1024]).to_hex()[..32].to_string();
        let key = blake3::hash(format!("{}:{head}", bytes.len()).as_bytes());
        key.to_hex()[..16].to_string()
    };
    assert_eq!(file_key(&file), key);
    let other = dir.path().join("b.pst");
    pst_file(&other, &[("Inbox", &[REPLY])]);
    overrun_heap(&other, MESSAGE_STORE);
    let other_key = file_key(&other);

    let answers = pst_read(
        &config,
        &[
            &format!("{key}:{broken}"),
            &format!("{other_key}:{broken}"),
            legacy,
        ],
    );
    assert_eq!(answers[0]["code"], "gone", "{}", answers[0]);
    assert_eq!(answers[1]["code"], "unavailable", "{}", answers[1]);
    assert_eq!(answers[2]["type"], "text", "{}", answers[2]);
    let answer = pst_attachment(&config, &format!("{key}:{nodes}"));
    assert!(answer.success, "{}", answer.stderr);
    assert_eq!(answer.records[0]["code"], "gone", "{:?}", answer.records);
}

#[test]
fn r35_an_attachment_is_described_exactly_and_read_from_the_pst() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.pst");
    pst_file(&file, &[("Inbox", &[HTML])]);
    let config = config(&[dir.path()]);
    let described = pst("describe", &config, &Value::Null);
    assert_eq!(described.records[0]["capabilities"]["attachments"], true);
    let run = pst("fetch", &config, &Value::Null);
    let attachment = &run.items()[0]["attachments"][0];
    let bytes = b"%PDF-1.4\n";
    assert_eq!(attachment["stored"], "referenced");
    assert_eq!(attachment["size"], bytes.len());
    assert_eq!(attachment["mime"], "application/pdf");
    assert_eq!(attachment["hash"], blake3::hash(bytes).to_hex().to_string());

    let reference = attachment["ref"].as_str().unwrap();
    let answer = pst_attachment(&config, reference);
    assert!(answer.success, "{}", answer.stderr);
    assert_eq!(data(&answer), bytes);
    assert_eq!(answer.records.last().unwrap()["type"], "done");

    std::fs::remove_file(&file).unwrap();
    let answer = pst_attachment(&config, reference);
    assert!(answer.success, "{}", answer.stderr);
    assert_eq!(answer.records[0]["code"], "unavailable");
}

#[test]
fn a_mail_attached_as_a_message_is_described_without_an_original() {
    let mail = format!(
        "Message-ID: <o1@example.com>
From: hong@example.com
To: tester@example.com
Subject: 지난 메일
Date: Fri, 27 Nov 2026 09:00:00 +0900
MIME-Version: 1.0
Content-Type: multipart/mixed; boundary=\"o\"

--o
Content-Type: text/plain; charset=utf-8

첨부한 메일을 보세요.
--o
Content-Type: message/rfc822

{FIRST}
--o--
"
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.pst");
    pst_file(&file, &[("Inbox", &[&mail])]);
    let run = pst("fetch", &config(&[&file]), &Value::Null);
    assert!(run.success, "{}", run.stderr);
    let attachments = item(&run, "o1@example.com")["attachments"]
        .as_array()
        .unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].get("stored"), None, "{}", attachments[0]);
    assert!(
        run.records.iter().all(|record| record["type"] != "log"),
        "{:?}",
        run.records
    );
}

#[test]
fn a_cursor_of_the_first_version_still_tells_which_files_are_done() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.pst");
    pst_file(&file, &[("Inbox", &[FIRST])]);
    let bytes = std::fs::read(&file).unwrap();
    let head = blake3::hash(&bytes[..64 * 1024]).to_hex()[..32].to_string();
    let position = json!({"size": bytes.len(), "head": head, "folder": 0, "row": 0, "done": true});
    let cursor = json!({"v": 1, "files": {file.to_str().unwrap(): position}});
    let run = pst("fetch", &config(&[dir.path()]), &cursor);
    assert!(run.success, "{}", run.stderr);
    assert!(run.items().is_empty());
}

//! R20: the PST plugin as the host sees it, run as a process on synthetic PST files.

mod common;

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

/// Takes the sub-node tree, which holds the recipients and the attachments, from every mail of the
/// Unicode PST file at `path`, and returns how many mails there were. Offsets are those of
/// [MS-PST] 2.2.2.6 (HEADER) and 2.2.2.7.7 (BTPAGE).
fn drop_sub_nodes(path: &std::path::Path) -> usize {
    fn number(bytes: &[u8], at: usize) -> usize {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
    }
    let mut file = std::fs::read(path).unwrap();
    let mut pages = vec![number(&file, 224)];
    let mut mails = 0;
    while let Some(at) = pages.pop() {
        let page = &mut file[at..at + 512];
        let (entries, size, level) = (page[488] as usize, page[490] as usize, page[491]);
        for entry in (0..entries).map(|i| i * size) {
            if level > 0 {
                pages.push(number(page, entry + 16));
            } else if page[entry] & 0x1f == 0x04 {
                page[entry + 16..entry + 24].fill(0);
                mails += 1;
            }
        }
        let crc = page[..496].iter().fold(0u32, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 * (crc & 1))
            })
        });
        page[500..504].copy_from_slice(&crc.to_le_bytes());
    }
    std::fs::write(path, file).unwrap();
    mails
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
        .map(|(_, _, text)| json!({"type": "text", "text": text}))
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

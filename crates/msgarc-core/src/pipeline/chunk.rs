//! Chunking, the first step of the embed stage (`docs/design/embedding.md`, "Chunking").
//!
//! A container's items are cut into sessions at gaps longer than `session_gap`, a session into chunks
//! of at most `max_chars` characters at item boundaries, and an item longer than that at paragraph,
//! line and sentence boundaries. The chunk text is not stored: `Texts` builds it again from the chunk's
//! items, and the `text_hash` tells which piece of a split item a chunk is.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use jiff::tz::TimeZone;
use rusqlite::{OptionalExtension, params};

use crate::Result;
use crate::config::ChunkConfig;
use crate::store::Store;

/// Changing the chunk rules requires a new value; every container is then chunked again.
pub const CHUNKER_VERSION: i64 = 4;

/// Changing how a chunk's text is built from its items requires a new value; every vector is then
/// requested again. A change of the rules that group items alone keeps it, so that a chunk whose
/// text stays the same keeps its vector.
const TEXT_VERSION: i64 = 2;

/// One item as chunking sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub item_id: i64,
    pub ts_ms: i64,
    pub sender: String,
    pub title: Option<String>,
    pub text: String,
    pub restriction_mask: i64,
    /// `class/name`; None for a message between people.
    pub category: Option<String>,
}

/// One chunk to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub ts_start: i64,
    pub ts_end: i64,
    /// Position within its session.
    pub part_no: i64,
    pub items: Vec<i64>,
    pub text: String,
    pub hash: [u8; 32],
}

pub fn text_hash(text: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&TEXT_VERSION.to_le_bytes());
    hasher.update(text.as_bytes());
    *hasher.finalize().as_bytes()
}

fn header(source: &str, container: &str, ts_ms: i64, tz: &TimeZone) -> String {
    let date = jiff::Timestamp::from_millisecond(ts_ms)
        .map(|ts| {
            ts.to_zoned_datetime(tz.clone())
                .strftime("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default();
    // Names are cut, so that a header stays well inside `HEADER_ALLOWANCE`.
    format!(
        "[{} / {} / {date}]",
        first(source, 40),
        first(container, 100)
    )
}

/// The first `n` characters of `text`.
fn first(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn line_text(line: &Line) -> String {
    match &line.title {
        Some(title) => format!("{}: [{title}] {}", line.sender, line.text),
        None => format!("{}: {}", line.sender, line.text),
    }
}

/// Pieces of `text`, each at most `max` characters, cut at the last paragraph break, line break or
/// sentence end that fits, and hard at `max` when none does.
fn split_long(text: &str, max: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut rest = text.trim();
    // `nth(max)` reads `max + 1` characters, not the whole rest, so that the split is linear in the text.
    while let Some((limit, _)) = rest.char_indices().nth(max) {
        let window = &rest[..limit];
        let cut = ["\n\n", "\n", ". ", "? ", "! ", "。", "다. ", "요. "]
            .iter()
            .filter_map(|mark| window.rfind(mark).map(|at| at + mark.len()))
            .filter(|at| *at > 0)
            .max()
            .unwrap_or(limit);
        pieces.push(rest[..cut].trim().to_string());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        pieces.push(rest.to_string());
    }
    pieces
}

/// The chunks of `lines`, which are the live items of one container in container order.
pub fn plan(
    source: &str,
    container: &str,
    lines: &[Line],
    config: &ChunkConfig,
    tz: &TimeZone,
) -> Vec<Plan> {
    let gap = config.session_gap.as_millis() as i64;
    let max = config.max_chars;
    let mut plans = Vec::new();
    let mut part_no = 0;
    let mut open: Vec<(&Line, String)> = Vec::new();
    let mut open_chars = 0;
    let mut previous: Option<i64> = None;

    let flush = |open: &mut Vec<(&Line, String)>,
                 open_chars: &mut usize,
                 part_no: &mut i64,
                 plans: &mut Vec<Plan>| {
        if open.is_empty() {
            return;
        }
        let body: Vec<&str> = open.iter().map(|(_, text)| text.as_str()).collect();
        let text = format!(
            "{}\n{}",
            header(source, container, open[0].0.ts_ms, tz),
            body.join("\n")
        );
        plans.push(Plan {
            ts_start: open[0].0.ts_ms,
            ts_end: open[open.len() - 1].0.ts_ms,
            part_no: *part_no,
            items: open.iter().map(|(line, _)| line.item_id).collect(),
            hash: text_hash(&text),
            text,
        });
        *part_no += 1;
        open.clear();
        *open_chars = 0;
    };

    for line in lines {
        if previous.is_some_and(|previous| line.ts_ms - previous > gap) {
            flush(&mut open, &mut open_chars, &mut part_no, &mut plans);
            part_no = 0;
        }
        previous = Some(line.ts_ms);
        let text = line_text(line);
        let chars = text.chars().count();
        if chars > max {
            flush(&mut open, &mut open_chars, &mut part_no, &mut plans);
            // The sender and the title before each piece are cut, so that a piece keeps most of `max`.
            let sender = first(&line.sender, 40);
            let lead = match &line.title {
                Some(title) => format!("{sender}: [{}] ", first(title, max / 4)),
                None => format!("{sender}: "),
            };
            let room = max.saturating_sub(lead.chars().count()).max(1);
            for piece in split_long(&line.text, room) {
                open.push((line, format!("{lead}{piece}")));
                flush(&mut open, &mut open_chars, &mut part_no, &mut plans);
            }
            continue;
        }
        // The newline between two lines counts as one character. A chunk holds items of one restriction
        // set, so that a restriction the endpoint or a scope refuses hides only its own items, and of
        // one category, so that a search by category is exact for chunks too.
        if open.last().is_some_and(|(last, _)| {
            last.restriction_mask != line.restriction_mask || last.category != line.category
        }) || (!open.is_empty() && open_chars + 1 + chars > max)
        {
            flush(&mut open, &mut open_chars, &mut part_no, &mut plans);
        }
        open_chars += chars + usize::from(!open.is_empty());
        open.push((line, text));
    }
    flush(&mut open, &mut open_chars, &mut part_no, &mut plans);
    plans
}

/// The texts of stored chunks, built again from their items. Each set of items is planned once, so
/// that the pieces of a split item cost one plan; one value serves one batch of the embed stage and
/// holds the plans of its chunks.
#[derive(Default)]
pub struct Texts {
    /// By the item ids of a chunk in container order.
    plans: HashMap<Vec<i64>, Vec<Plan>>,
}

impl Texts {
    /// The text of `chunk`: the plan of its items whose hash is `hash`. None when the chunk is gone
    /// or its items no longer give it.
    pub fn text(
        &mut self,
        store: &Store,
        chunk: i64,
        config: &ChunkConfig,
        tz: &TimeZone,
        hash: &[u8; 32],
    ) -> Result<Option<String>> {
        let plans = match self.plans.entry(chunk_items(store, chunk)?) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let Some((source, container, lines)) = chunk_lines(store, chunk)? else {
                    return Ok(None);
                };
                entry.insert(plan(&source, &container, &lines, config, tz))
            }
        };
        Ok(plans
            .iter()
            .find(|plan| &plan.hash == hash)
            .map(|plan| plan.text.clone()))
    }
}

/// The fingerprint of the chunk settings kept in `meta`; a change chunks everything again. The time
/// zone is part of it, because the headers carry local dates.
pub fn fingerprint(config: &ChunkConfig, tz: &TimeZone) -> String {
    let zone = tz
        .iana_name()
        .map(str::to_string)
        .unwrap_or_else(|| tz.to_offset(jiff::Timestamp::UNIX_EPOCH).to_string());
    format!(
        "{CHUNKER_VERSION}:{}:{}:{zone}",
        config.session_gap.as_millis(),
        config.max_chars
    )
}

/// The live items of a container from `from_ms` on that go into chunks, in container order: all but
/// those of the class `noise`.
pub fn lines(store: &Store, container: i64, from_ms: i64) -> Result<Vec<Line>> {
    let mut statement = store.conn().prepare_cached(
        "SELECT id, ts_ms, coalesce(sender_name, ''), title, text, restriction_mask,
                category || '/' || category_name FROM items
         WHERE container_id = ?1 AND deleted_at IS NULL AND category IS NOT 'noise' AND ts_ms >= ?2
         ORDER BY ts_ms, seq, id",
    )?;
    let rows = statement.query_map(params![container, from_ms], |row| {
        Ok(Line {
            item_id: row.get(0)?,
            ts_ms: row.get(1)?,
            sender: row.get(2)?,
            title: row.get(3)?,
            text: row.get(4)?,
            restriction_mask: row.get(5)?,
            category: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The start of the session that holds the last item before `ts_ms` that goes into chunks; None when
/// there is none.
fn session_start(store: &Store, container: i64, ts_ms: i64, gap_ms: i64) -> Result<Option<i64>> {
    let mut statement = store.conn().prepare_cached(
        "SELECT ts_ms FROM items
         WHERE container_id = ?1 AND deleted_at IS NULL AND category IS NOT 'noise' AND ts_ms < ?2
         ORDER BY ts_ms DESC, seq DESC, id DESC",
    )?;
    let mut rows = statement.query(params![container, ts_ms])?;
    let mut start: Option<i64> = None;
    while let Some(row) = rows.next()? {
        let ts: i64 = row.get(0)?;
        if start.is_some_and(|later| later - ts > gap_ms) {
            break;
        }
        start = Some(ts);
    }
    Ok(start)
}

/// Chunks again every container that ingest marked, and every one when the settings changed. One
/// container is one transaction. Returns the number of containers chunked.
pub fn rechunk(
    store: &Store,
    config: &ChunkConfig,
    tz: &TimeZone,
    cancelled: &dyn Fn() -> bool,
) -> Result<usize> {
    let fingerprint = fingerprint(config, tz);
    if store.meta("chunk_fingerprint")?.as_deref() != Some(fingerprint.as_str()) {
        let tx = store.begin()?;
        // Before every item: the whole container is chunked again.
        tx.conn()
            .execute("UPDATE containers SET dirty_from_ms = ?1", [i64::MIN])?;
        tx.set_meta("chunk_fingerprint", &fingerprint)?;
        tx.commit()?;
    }
    let dirty: Vec<(i64, i64, String, String)> = store
        .conn()
        .prepare(
            "SELECT c.id, c.dirty_from_ms, s.name, coalesce(c.name, c.src_container_id) FROM containers c
             JOIN sources s ON s.id = c.source_id WHERE c.dirty_from_ms IS NOT NULL ORDER BY c.id",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let gap_ms = config.session_gap.as_millis() as i64;
    let mut done = 0;
    for (container, dirty_from, source, name) in dirty {
        if cancelled() {
            break;
        }
        let from = session_start(store, container, dirty_from, gap_ms)?.unwrap_or(i64::MIN);
        let plans = plan(&source, &name, &lines(store, container, from)?, config, tz);
        let tx = store.begin()?;
        let conn = tx.conn();
        conn.execute(
            "DELETE FROM chunks WHERE container_id = ?1 AND ts_start >= ?2",
            params![container, from],
        )?;
        for plan in &plans {
            let chunk: i64 = conn.query_row(
                "INSERT INTO chunks (container_id, ts_start, ts_end, part_no, text_hash, chunker_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
                params![container, plan.ts_start, plan.ts_end, plan.part_no, plan.hash.as_slice(), CHUNKER_VERSION],
                |row| row.get(0),
            )?;
            for item in &plan.items {
                conn.execute(
                    "INSERT OR IGNORE INTO chunk_items (chunk_id, item_id) VALUES (?1, ?2)",
                    params![chunk, item],
                )?;
            }
        }
        // A mark that a later ingest moved is kept; this one is cleared only when it is still the same.
        conn.execute(
            "UPDATE containers SET dirty_from_ms = NULL WHERE id = ?1 AND dirty_from_ms = ?2",
            params![container, dirty_from],
        )?;
        tx.commit()?;
        done += 1;
    }
    Ok(done)
}

/// The item ids of a stored chunk in container order.
fn chunk_items(store: &Store, chunk: i64) -> Result<Vec<i64>> {
    let mut statement = store.conn().prepare_cached(
        "SELECT i.id FROM chunk_items ci JOIN items i ON i.id = ci.item_id WHERE ci.chunk_id = ?1
         ORDER BY i.ts_ms, i.seq, i.id",
    )?;
    let ids = statement
        .query_map([chunk], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// The source name, container name and lines of a stored chunk, for building its text again.
pub fn chunk_lines(store: &Store, chunk: i64) -> Result<Option<(String, String, Vec<Line>)>> {
    let names: Option<(String, String)> = store
        .conn()
        .query_row(
            "SELECT s.name, coalesce(c.name, c.src_container_id) FROM chunks k
             JOIN containers c ON c.id = k.container_id JOIN sources s ON s.id = c.source_id WHERE k.id = ?1",
            [chunk],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((source, container)) = names else {
        return Ok(None);
    };
    let mut statement = store.conn().prepare_cached(
        "SELECT i.id, i.ts_ms, coalesce(i.sender_name, ''), i.title, i.text, i.restriction_mask,
                i.category || '/' || i.category_name FROM chunk_items ci
         JOIN items i ON i.id = ci.item_id WHERE ci.chunk_id = ?1 ORDER BY i.ts_ms, i.seq, i.id",
    )?;
    let lines = statement
        .query_map([chunk], |row| {
            Ok(Line {
                item_id: row.get(0)?,
                ts_ms: row.get(1)?,
                sender: row.get(2)?,
                title: row.get(3)?,
                text: row.get(4)?,
                restriction_mask: row.get(5)?,
                category: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some((source, container, lines)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::NewItem;

    const KST: TimeZone = TimeZone::fixed(jiff::tz::offset(9));
    const MINUTE: i64 = 60_000;
    /// 2026-11-27T00:00:00+09:00.
    const DAY: i64 = 1795705200000;

    fn line(id: i64, minute: i64, text: &str) -> Line {
        Line {
            item_id: id,
            ts_ms: DAY + minute * MINUTE,
            sender: "홍길동".to_string(),
            title: None,
            text: text.to_string(),
            restriction_mask: 0,
            category: None,
        }
    }

    fn settings(gap_minutes: u64, max_chars: usize) -> ChunkConfig {
        ChunkConfig {
            session_gap: Duration::from_secs(gap_minutes * 60),
            max_chars,
        }
    }

    #[test]
    fn a_gap_longer_than_the_session_gap_starts_a_new_session() {
        let lines = [
            line(1, 0, "회의 자료"),
            line(2, 10, "확인"),
            line(3, 41, "점심"),
            line(4, 70, "저녁"),
        ];
        let plans = plan("chat-main", "가족방", &lines, &settings(30, 1200), &KST);
        let items: Vec<Vec<i64>> = plans.iter().map(|p| p.items.clone()).collect();
        assert_eq!(
            items,
            [vec![1, 2], vec![3, 4]],
            "31 minutes is a new session, 29 is not"
        );
        assert_eq!(
            plans[0].text,
            "[chat-main / 가족방 / 2026-11-27]\n홍길동: 회의 자료\n홍길동: 확인"
        );
        assert_eq!(
            (plans[0].ts_start, plans[0].ts_end),
            (lines[0].ts_ms, lines[1].ts_ms)
        );
        assert_eq!((plans[0].part_no, plans[1].part_no), (0, 0));
        assert_eq!(plans[0].hash, text_hash(&plans[0].text));
    }

    #[test]
    fn a_change_of_restrictions_ends_a_chunk() {
        let mut lines: Vec<Line> = (1..=5).map(|i| line(i, i, "회의")).collect();
        lines[2].restriction_mask = 1;
        let plans = plan("s", "c", &lines, &settings(30, 1200), &KST);
        let items: Vec<Vec<i64>> = plans.iter().map(|p| p.items.clone()).collect();
        assert_eq!(
            items,
            [vec![1, 2], vec![3], vec![4, 5]],
            "a restricted item does not keep its unrestricted neighbours from the endpoint"
        );
        assert_eq!(
            plans.iter().map(|p| p.part_no).collect::<Vec<_>>(),
            [0, 1, 2]
        );
    }

    #[test]
    fn the_text_hash_depends_on_the_text_only() {
        assert_eq!(
            hex(&text_hash("[s / c / 2026-11-27]\n홍길동: 회의")),
            HASH_OF_A_LINE,
            "a changed hash makes every stored vector unreachable; change it only with the text format"
        );
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    const HASH_OF_A_LINE: &str = "602ad0477ce2ea1fedee7cb130d984e44c690472f96d2a463ca4ea8806e8684e";

    #[test]
    fn a_long_session_is_split_at_item_boundaries() {
        // "홍길동: " is 5 characters, so each line below is 45.
        let text = "가".repeat(40);
        let lines: Vec<Line> = (1..=5).map(|i| line(i, i, &text)).collect();
        let plans = plan("s", "c", &lines, &settings(30, 100), &KST);
        let items: Vec<Vec<i64>> = plans.iter().map(|p| p.items.clone()).collect();
        assert_eq!(
            items,
            [vec![1, 2], vec![3, 4], vec![5]],
            "two lines and a newline fit in 100"
        );
        assert_eq!(
            plans.iter().map(|p| p.part_no).collect::<Vec<_>>(),
            [0, 1, 2]
        );
    }

    #[test]
    fn an_item_longer_than_the_limit_is_split_at_paragraphs_and_sentences() {
        let mut mail = line(1, 0, "");
        mail.title = Some("견적".to_string());
        mail.text = format!(
            "{}\n\n{}. {}",
            "가".repeat(60),
            "나".repeat(50),
            "다".repeat(50)
        );
        let plans = plan(
            "mail",
            "견적",
            &[line(9, -1, "앞"), mail, line(2, 1, "뒤")],
            &settings(30, 100),
            &KST,
        );
        let bodies: Vec<&str> = plans
            .iter()
            .map(|p| p.text.split_once('\n').unwrap().1)
            .collect();
        assert_eq!(bodies[0], "홍길동: 앞");
        assert!(
            bodies[1].starts_with("홍길동: [견적] 가") && !bodies[1].contains('나'),
            "{}",
            bodies[1]
        );
        assert!(
            bodies[2].ends_with("나.") && bodies[3].ends_with('다'),
            "{bodies:?}"
        );
        assert_eq!(bodies[4], "홍길동: 뒤");
        assert!(
            plans
                .iter()
                .all(|p| p.text.split_once('\n').unwrap().1.chars().count() <= 100)
        );
        assert_eq!(plans[1].items, [1]);
        let a_piece = &plans[2];
        let piece_of = |lines: &[Line]| {
            plan("mail", "견적", lines, &settings(30, 100), &KST)
                .into_iter()
                .find(|plan| plan.hash == a_piece.hash)
                .map(|plan| plan.text)
        };
        assert_eq!(piece_of(&[line(9, -1, "앞")]), None);
        assert_eq!(
            piece_of(&[mail_line()]),
            Some(a_piece.text.clone()),
            "a piece is found by its hash"
        );
        let unbroken = "가".repeat(250);
        let pieces = split_long(&unbroken, 100);
        assert_eq!(
            pieces.iter().map(|p| p.chars().count()).collect::<Vec<_>>(),
            [100, 100, 50],
            "no boundary: a hard cut"
        );
    }

    /// `split_long` as it was when the chunk hashes of existing archives were made.
    fn split_long_as_stored(text: &str, max: usize) -> Vec<String> {
        let mut pieces = Vec::new();
        let mut rest = text.trim();
        while rest.chars().count() > max {
            let limit = rest
                .char_indices()
                .nth(max)
                .map_or(rest.len(), |(at, _)| at);
            let window = &rest[..limit];
            let cut = ["\n\n", "\n", ". ", "? ", "! ", "。", "다. ", "요. "]
                .iter()
                .filter_map(|mark| window.rfind(mark).map(|at| at + mark.len()))
                .filter(|at| *at > 0)
                .max()
                .unwrap_or(limit);
            pieces.push(rest[..cut].trim().to_string());
            rest = rest[cut..].trim_start();
        }
        if !rest.is_empty() {
            pieces.push(rest.to_string());
        }
        pieces
    }

    #[test]
    fn split_long_cuts_every_text_where_it_always_did() {
        let parts = [
            "가", "a", " ", "\n", "\n\n", ". ", "? ", "! ", "。", "다. ", "요. ", "😀", "é", "\t",
            "다.", "요", "  \n ",
        ];
        // A fixed linear congruential sequence, so that every run tries the same texts.
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % bound
        };
        for _ in 0..2000 {
            let length = next(200);
            let text: String = (0..length).map(|_| parts[next(parts.len())]).collect();
            let max = 1 + next(40);
            assert_eq!(
                split_long(&text, max),
                split_long_as_stored(&text, max),
                "max {max}: {text:?}"
            );
        }
    }

    #[test]
    fn no_chunk_is_longer_than_max_chars_and_the_header_allowance() {
        let mut mail = line(1, 0, &"본문 ".repeat(800));
        mail.title = Some("제목".repeat(1000));
        mail.sender = "보낸이".repeat(100);
        let mut short = line(2, 1, "짧다");
        short.title = Some("t".repeat(150));
        let container = "스레드".repeat(200);
        let source = "s".repeat(300);
        for max in [100, 300, 1200] {
            for plan in plan(
                &source,
                &container,
                &[mail.clone(), short.clone()],
                &settings(30, max),
                &KST,
            ) {
                let chars = plan.text.chars().count();
                assert!(chars <= max + 200, "max {max}: {chars}");
            }
        }
    }

    fn mail_line() -> Line {
        let mut mail = line(1, 0, "");
        mail.title = Some("견적".to_string());
        mail.text = format!(
            "{}\n\n{}. {}",
            "가".repeat(60),
            "나".repeat(50),
            "다".repeat(50)
        );
        mail
    }

    fn item(id: &str, minute: i64, text: &str) -> NewItem {
        NewItem {
            container_aliases: Vec::new(),
            reference: None,
            src_item_id: id.to_string(),
            container_id: "room".to_string(),
            container_name: Some("가족방".to_string()),
            sender_id: None,
            sender_name: "홍길동".to_string(),
            ts_ms: DAY + minute * MINUTE,
            seq: None,
            title: None,
            text: text.to_string(),
            reply_to: None,
            attachments: vec![],
            extra: None,
            recipients: vec![],
            folder: None,
            restriction_mask: 0,
            category: None,
            edited_ms: None,
            reactions: None,
        }
    }

    fn add(store: &Store, source: i64, items: &[NewItem]) {
        let tx = store.begin().unwrap();
        for item in items {
            tx.upsert_item(source, item, 0, false).unwrap();
        }
        tx.commit().unwrap();
    }

    fn chunks(store: &Store) -> Vec<(i64, Vec<String>)> {
        let mut statement = store
            .conn()
            .prepare(
                "SELECT k.id, group_concat(i.src_item_id, ',') FROM chunks k JOIN chunk_items ci ON ci.chunk_id = k.id
                 JOIN items i ON i.id = ci.item_id GROUP BY k.id ORDER BY k.ts_start, k.part_no",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                let ids: String = row.get(1)?;
                Ok((row.get(0)?, ids.split(',').map(str::to_string).collect()))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn rechunked(store: &Store, config: &ChunkConfig) -> usize {
        rechunk(store, config, &KST, &|| false).unwrap()
    }

    #[test]
    fn a_change_of_category_ends_a_chunk() {
        let mut lines: Vec<Line> = (1..=6).map(|i| line(i, i, "회의")).collect();
        lines[2].category = Some("auto/bot".to_string());
        lines[4].category = Some("auto/ticket".to_string());
        lines[5].category = Some("auto/gerrit".to_string());
        let plans = plan("s", "c", &lines, &settings(30, 1200), &KST);
        let items: Vec<Vec<i64>> = plans.iter().map(|p| p.items.clone()).collect();
        assert_eq!(
            items,
            [vec![1, 2], vec![3], vec![4], vec![5], vec![6]],
            "a chunk has one category, name and all"
        );
    }

    fn categorize(store: &Store, source: i64, id: &str, category: Option<&str>) {
        let tx = store.begin().unwrap();
        assert!(tx.set_category(source, id, category).unwrap());
        tx.commit().unwrap();
    }

    fn chunked(store: &Store) -> Vec<Vec<String>> {
        chunks(store).into_iter().map(|chunk| chunk.1).collect()
    }

    #[test]
    fn noise_is_in_no_chunk_and_neither_ends_nor_extends_a_session() {
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        let config = settings(30, 1200);
        let mut joined = item("n1", 5, "님이 들어왔습니다");
        joined.category = Some("noise/system".to_string());
        // Between c and d lie 40 minutes; the noise in the middle does not make them one session.
        let mut alarm = item("n2", 120, "빌드 실패");
        alarm.category = Some("noise/ci".to_string());
        add(
            &store,
            source,
            &[
                item("a", 0, "하나"),
                joined,
                item("b", 10, "둘"),
                item("c", 100, "셋"),
                alarm,
                item("d", 140, "넷"),
            ],
        );
        rechunked(&store, &config);
        assert_eq!(chunked(&store), [vec!["a", "b"], vec!["c"], vec!["d"]]);

        // A category that changes chunks the container again, around the item only.
        let before = chunks(&store);
        categorize(&store, source, "b", Some("noise/spam"));
        assert_eq!(rechunked(&store, &config), 1);
        assert_eq!(chunked(&store), [vec!["a"], vec!["c"], vec!["d"]]);
        categorize(&store, source, "n2", None);
        assert_eq!(rechunked(&store, &config), 1);
        assert_eq!(chunked(&store), [vec!["a"], vec!["c", "n2", "d"]]);
        assert_eq!(
            chunks(&store)[0].0,
            before[0].0,
            "the session before the change is left alone"
        );
        // Every item of a container may be noise.
        for id in ["a", "c", "n2", "d"] {
            categorize(&store, source, id, Some("noise/bulk"));
        }
        rechunked(&store, &config);
        assert!(chunks(&store).is_empty());
    }

    #[test]
    fn a_stored_chunk_ends_where_the_category_changes() {
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        let config = settings(30, 1200);
        let mut bot = item("b", 1, "배포 완료");
        bot.category = Some("auto/bot".to_string());
        add(
            &store,
            source,
            &[item("a", 0, "배포할게"), bot, item("c", 2, "확인")],
        );
        rechunked(&store, &config);
        assert_eq!(chunked(&store), [vec!["a"], vec!["b"], vec!["c"]]);
        // Every chunk gives its text again from its items.
        for (chunk, _) in chunks(&store) {
            let (source, container, lines) = chunk_lines(&store, chunk).unwrap().unwrap();
            let hash: Vec<u8> = store
                .conn()
                .query_row(
                    "SELECT text_hash FROM chunks WHERE id = ?1",
                    [chunk],
                    |row| row.get(0),
                )
                .unwrap();
            let plans = plan(&source, &container, &lines, &config, &KST);
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].hash.as_slice(), hash);
        }
        categorize(&store, source, "b", None);
        rechunked(&store, &config);
        assert_eq!(chunked(&store), [vec!["a", "b", "c"]]);
    }

    #[test]
    fn the_pieces_of_a_split_item_are_built_again_from_one_plan() {
        let store = Store::open_in_memory().unwrap();
        let source = store.create_source("mail", "mail", "fake", 0).unwrap().id;
        let config = settings(30, 100);
        // "홍길동: " leaves 95 characters, so every sentence of 84 is one piece.
        let body: String = (0..10)
            .map(|i| format!("{}{i}. ", "가".repeat(81)))
            .collect();
        add(
            &store,
            source,
            &[item("a", 0, "앞"), item("m", 1, &body), item("b", 2, "뒤")],
        );
        rechunked(&store, &config);
        let stored: Vec<(i64, Vec<u8>)> = store
            .conn()
            .prepare("SELECT id, text_hash FROM chunks ORDER BY ts_start, part_no")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            stored.len(),
            12,
            "the item before, ten pieces, the item after"
        );
        let container: i64 = store
            .conn()
            .query_row("SELECT id FROM containers", [], |row| row.get(0))
            .unwrap();
        let lines = lines(&store, container, i64::MIN).unwrap();
        let planned: Vec<String> = plan("mail", "가족방", &lines, &config, &KST)
            .into_iter()
            .map(|plan| plan.text)
            .collect();
        let mut texts = Texts::default();
        let built: Vec<String> = stored
            .iter()
            .map(|(chunk, hash)| {
                texts
                    .text(
                        &store,
                        *chunk,
                        &config,
                        &KST,
                        &hash.clone().try_into().unwrap(),
                    )
                    .unwrap()
                    .unwrap()
            })
            .collect();
        assert_eq!(built, planned);
        assert_eq!(
            texts.plans.len(),
            3,
            "one plan for each set of items, not one for each piece"
        );
    }

    #[test]
    fn only_the_session_around_a_change_is_chunked_again() {
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        let config = settings(30, 1200);
        add(
            &store,
            source,
            &[
                item("a", 0, "하나"),
                item("b", 5, "둘"),
                item("c", 100, "셋"),
            ],
        );
        assert_eq!(rechunked(&store, &config), 1);
        let before = chunks(&store);
        assert_eq!(
            before.iter().map(|c| c.1.clone()).collect::<Vec<_>>(),
            [vec!["a", "b"], vec!["c"]]
        );
        assert_eq!(rechunked(&store, &config), 0, "nothing is marked any more");

        add(&store, source, &[item("d", 110, "넷")]);
        assert_eq!(rechunked(&store, &config), 1);
        let after = chunks(&store);
        assert_eq!(after[0], before[0], "the first session keeps its chunk row");
        assert_eq!(after[1].1, ["c", "d"]);

        let tx = store.begin().unwrap();
        tx.delete_item(source, "a", 0).unwrap();
        tx.commit().unwrap();
        rechunked(&store, &config);
        assert_eq!(
            chunks(&store)
                .iter()
                .map(|c| c.1.clone())
                .collect::<Vec<_>>(),
            [vec!["b"], vec!["c", "d"]],
            "a deleted item leaves its chunk"
        );
    }

    #[test]
    fn changed_settings_chunk_everything_again_with_the_same_hash_for_the_same_text() {
        let store = Store::open_in_memory().unwrap();
        let source = store
            .create_source("chat-main", "chat", "fake", 0)
            .unwrap()
            .id;
        add(
            &store,
            source,
            &[item("a", 0, "하나"), item("b", 100, "둘")],
        );
        rechunked(&store, &settings(30, 1200));
        let hashes = |store: &Store| -> Vec<Vec<u8>> {
            store
                .conn()
                .prepare("SELECT text_hash FROM chunks ORDER BY ts_start")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let first = hashes(&store);
        assert_eq!(rechunked(&store, &settings(30, 1200)), 0);
        assert_eq!(
            rechunked(&store, &settings(240, 1200)),
            1,
            "a new fingerprint marks every container"
        );
        assert_eq!(chunks(&store).len(), 1, "both items are one session now");
        assert_eq!(rechunked(&store, &settings(30, 1200)), 1);
        assert_eq!(hashes(&store), first, "the same text, the same hash");
        assert_eq!(
            Texts::default()
                .text(
                    &store,
                    chunks(&store)[0].0,
                    &settings(30, 1200),
                    &KST,
                    &first[0].clone().try_into().unwrap()
                )
                .unwrap()
                .unwrap(),
            "[chat-main / 가족방 / 2026-11-27]\n홍길동: 하나"
        );
    }
}

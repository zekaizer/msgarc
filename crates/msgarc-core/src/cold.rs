//! Cold sources (ADR 0021, `docs/design/cold-archive.md`): each has its index in a file of its own,
//! without the texts, which its plugin reads from the source when a query needs them.

use std::path::{Path, PathBuf};

use crate::attachment::{self, AttachmentError, Selector};
use crate::clock::Clock;
use crate::pipeline::Job;
use crate::pipeline::ingest::{self, IngestOptions, IngestReport};
use crate::plugin::{Describe, Plugin};
use crate::store::Store;
use crate::{Error, Result};

/// The row ids of items and containers in the index file `n` start after `n * ID_SPAN`, so that an id
/// names its file. Up to the file 8191 they stay below 2^53, which every JSON client reads exactly.
pub const ID_SPAN: i64 = 1 << 40;

/// The number of the index file that holds the item or the container `id`; None for the archive.
pub fn number_of(id: i64) -> Option<i64> {
    Some(id / ID_SPAN).filter(|number| *number > 0)
}

/// The index file `number` below the data folder.
pub fn file(data_dir: &Path, number: i64) -> PathBuf {
    data_dir.join("cold").join(format!("{number}.db"))
}

/// The number of the index file that holds what `selector` selects, with the name of its source; None
/// for the archive, also where it names no source and no id.
pub fn selected(archive: &Store, selector: &Selector) -> attachment::Result<Option<(i64, String)>> {
    let mut files: Vec<Option<i64>> = selector
        .item
        .iter()
        .chain(&selector.container)
        .map(|id| number_of(*id))
        .collect();
    for name in &selector.source {
        files.push(archive.source(name)?.and_then(|source| source.cold_no));
    }
    files.dedup();
    match files.as_slice() {
        [] | [None] => Ok(None),
        [Some(number)] => match archive.cold_source(*number)? {
            Some(name) => Ok(Some((*number, name))),
            None => Err(AttachmentError::NotFound(format!(
                "no source has the index file {number} of these ids"
            ))),
        },
        _ => Err(AttachmentError::BadArgument(
            "the items of a cold source are selected apart from those of other sources".to_string(),
        )),
    }
}

/// Reads the texts of a cold source again, by the refs its plugin gave.
pub trait Texts: Send {
    /// None when the text cannot be read now.
    fn text(&mut self, reference: &str) -> Option<String>;
}

/// Runs the plugin of the cold source `name` once into its index file. The run and the source are
/// recorded in `archive` as for any source; nothing else is.
pub fn ingest(
    archive: &Store,
    data_dir: &Path,
    clock: &dyn Clock,
    name: &str,
    plugin: &dyn Plugin,
    options: IngestOptions,
    job: &Job<'_>,
) -> Result<IngestReport> {
    ingest::recorded(archive, clock, name, job, |run, report| {
        let describe = ingest::described(plugin, job)?;
        let index = open(archive, data_dir, clock, name, &describe, options, run)?;
        let known = index.source(name)?;
        ingest::run(
            &index,
            clock,
            name,
            known,
            plugin,
            &describe,
            options,
            (run, job),
            report,
        )
    })
}

/// Opens the index file of the cold source `name` for the run `run`, whose plugin answered
/// `describe`, which makes the source cold the first time.
fn open(
    archive: &Store,
    data_dir: &Path,
    clock: &dyn Clock,
    name: &str,
    describe: &Describe,
    options: IngestOptions,
    run: i64,
) -> Result<Store> {
    if !describe.capabilities.read {
        return Err(Error::Config(format!(
            "source {name:?} is cold, and its plugin does not answer read"
        )));
    }
    let source = match archive.source(name)? {
        Some(source) => source,
        None => archive.create_source(name, &describe.kind, &describe.name, clock.now_ms())?,
    };
    archive.set_job_source(run, source.id)?;
    if source.cold_no.is_none() && archive.has_items(source.id)? {
        return Err(Error::Config(format!(
            "the archive already holds items of source {name:?}, so it cannot become cold; give the cold source another name"
        )));
    }
    // A scope that may not see the source must not learn of it from the archive either (R26).
    let tx = archive.begin()?;
    tx.set_source_restrictions(
        source.id,
        tx.restriction_mask(&describe.restrictions)?,
        options.reset_restrictions,
    )?;
    tx.commit()?;
    let exists = |path: &Path| {
        path.try_exists()
            .map_err(|e| Error::Io(format!("checking {}", path.display()), e))
    };
    let mut number = archive.make_cold(source.id)?;
    let renumbered = source.cold_no.is_some() && !exists(&file(data_dir, number))?;
    if renumbered {
        // A file that is gone is built again under a number of its own, which no id of the
        // deleted file holds.
        number = archive.cold_numbers()?.last().map_or(1, |last| last + 1);
    }
    let path = file(data_dir, number);
    let folder = path.parent().expect("the file is in a folder");
    std::fs::create_dir_all(folder)
        .map_err(|e| Error::Io(format!("creating {}", folder.display()), e))?;
    if !exists(&path)? {
        // SQLite opens these by the name of the file: a new file must not share them with a
        // connection that still reads the deleted one.
        for suffix in ["-wal", "-shm"] {
            let mut leftover = path.clone().into_os_string();
            leftover.push(suffix);
            let leftover = PathBuf::from(leftover);
            match std::fs::remove_file(&leftover) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(Error::Io(format!("removing {}", leftover.display()), e));
                }
                _ => {}
            }
        }
    }
    let index = Store::open_cold(&path, number)?;
    index.check_cold(number, name)?;
    if renumbered {
        // Once the file is there: a run that cannot make it gives away no number.
        archive.set_cold_no(source.id, number)?;
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use serde_json::{Value, json};

    use super::*;
    use crate::plugin::{Annotated, Describe, Item, Missing, Record};
    use crate::search::{Mode, Words, keyword_search};

    struct At(i64);

    impl Clock for At {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    /// Replays records and answers `describe`; notes the cursor of each fetch and counts the
    /// `describe` calls.
    struct Fake {
        describe: Value,
        records: Vec<Value>,
        cursors: RefCell<Vec<Option<Value>>>,
        describes: Cell<usize>,
    }

    impl Fake {
        fn new(records: Vec<Value>) -> Fake {
            Fake {
                describe: json!({"protocol": 2, "name": "fake", "kind": "email", "capabilities": {"read": true}}),
                records,
                cursors: RefCell::default(),
                describes: Cell::default(),
            }
        }
    }

    impl Plugin for Fake {
        fn describe(&self) -> Result<Describe> {
            self.describes.set(self.describes.get() + 1);
            Ok(serde_json::from_value(self.describe.clone()).unwrap())
        }

        fn fetch(
            &self,
            cursor: Option<&Value>,
            sink: &mut dyn FnMut(Record) -> Result<()>,
        ) -> Result<()> {
            self.cursors.borrow_mut().push(cursor.cloned());
            for record in &self.records {
                sink(serde_json::from_value(record.clone()).unwrap())?;
            }
            Ok(())
        }

        fn attachment(
            &self,
            _reference: &str,
            _sink: &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> Result<Option<(Missing, String)>> {
            unreachable!()
        }

        fn discard(&self, _hashes: &[String]) -> Result<u64> {
            unreachable!()
        }

        fn annotate(&self, _items: &[Item]) -> Result<Vec<Annotated>> {
            unreachable!("a cold source keeps no record to annotate")
        }
    }

    fn item(id: &str, reference: &str, text: &str) -> Value {
        json!({"type": "item", "id": id, "ref": reference, "container": {"id": "t1"}, "sender": {"name": "홍길동"},
               "ts": "2026-11-27T10:00:00+09:00", "title": "견적 요청", "text": text, "extra": {"headers": "X: 1"}})
    }

    fn cursor(value: i64) -> Value {
        json!({"type": "cursor", "value": value})
    }

    struct Fixture {
        dir: tempfile::TempDir,
        archive: Store,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let archive = Store::open(&dir.path().join("archive.db")).unwrap();
            Fixture { dir, archive }
        }

        fn run(&self, name: &str, plugin: &Fake) -> IngestReport {
            let options = IngestOptions::default();
            let (clock, job) = (At(1_000), Job::cli());
            ingest(
                &self.archive,
                self.dir.path(),
                &clock,
                name,
                plugin,
                options,
                &job,
            )
            .unwrap()
        }

        fn index(&self, number: i64) -> Store {
            Store::open_read(&file(self.dir.path(), number)).unwrap()
        }
    }

    fn one<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
        store.conn().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn refs(index: &Store) -> Vec<String> {
        let mut statement = index
            .conn()
            .prepare("SELECT ref FROM item_refs ORDER BY id")
            .unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    #[test]
    fn r53_the_index_file_holds_the_items_without_their_texts_and_the_archive_none() {
        let fixture = Fixture::new();
        let plugin = Fake::new(vec![
            item("m1", "a:1", "내일까지 견적서 부탁드립니다"),
            item("m2", "a:2", "회의실 예약했습니다"),
            cursor(1),
        ]);
        assert_eq!(fixture.run("cold-a", &plugin).error, None);
        assert_eq!(fixture.run("cold-b", &plugin).items, 2);

        let archive = &fixture.archive;
        assert_eq!(one::<i64>(archive, "SELECT count(*) FROM items"), 0);
        assert_eq!(one::<i64>(archive, "SELECT count(*) FROM containers"), 0);
        assert_eq!(one::<i64>(archive, "SELECT count(*) FROM job_runs"), 2);
        assert_eq!(
            archive.source("cold-b").unwrap().unwrap().cold_no,
            Some(2),
            "each source has a file"
        );

        let index = fixture.index(2);
        assert_eq!(
            one::<String>(&index, "SELECT group_concat(text, '') FROM items"),
            ""
        );
        assert_eq!(
            one::<i64>(&index, "SELECT count(*) FROM items WHERE extra IS NULL"),
            2
        );
        assert_eq!(refs(&index), ["a:1", "a:2"]);
        for table in ["items", "containers"] {
            let first: i64 = one(&index, &format!("SELECT min(id) FROM {table}"));
            assert_eq!(first, 2 * ID_SPAN + 1, "{table}");
            assert_eq!(number_of(first), Some(2));
        }
        let words: i64 = one(
            &index,
            "SELECT count(*) FROM items_fts WHERE items_fts MATCH '\"견적 적서\"'",
        );
        assert_eq!(words, 1, "indexed as it was stored");
    }

    #[test]
    fn every_place_of_the_same_text_is_kept_and_those_of_an_older_text_go() {
        let fixture = Fixture::new();
        let text = "내일까지 견적서 부탁드립니다";
        fixture.run("cold-a", &Fake::new(vec![item("m1", "a:1", text)]));
        fixture.run("cold-a", &Fake::new(vec![item("m1", "b:7", text)]));
        assert_eq!(refs(&fixture.index(1)), ["a:1", "b:7"]);
        let mut moved = item("m1", "c:9", text);
        moved["folder"] = json!("보관");
        fixture.run("cold-a", &Fake::new(vec![moved]));
        assert_eq!(
            refs(&fixture.index(1)),
            ["a:1", "b:7", "c:9"],
            "another folder, the same text"
        );
        fixture.run("cold-a", &Fake::new(vec![item("m1", "d:1", "취소합니다")]));
        let index = fixture.index(1);
        assert_eq!(refs(&index), ["d:1"]);
        let found = |word: &str| {
            let sql = format!("SELECT count(*) FROM items_fts WHERE items_fts MATCH '\"{word}\"'");
            one::<i64>(&index, &sql)
        };
        assert_eq!((found("견적 적서"), found("취소")), (0, 1));
    }

    #[test]
    fn d2_a_deleted_item_leaves_the_index_and_its_places_and_comes_back_with_its_record() {
        let fixture = Fixture::new();
        let text = "내일까지 견적서 부탁드립니다";
        fixture.run("cold-a", &Fake::new(vec![item("m1", "a:1", text)]));
        fixture.run(
            "cold-a",
            &Fake::new(vec![json!({"type": "delete", "id": "m1"})]),
        );
        let found = |index: &Store| {
            one::<i64>(
                index,
                "SELECT count(*) FROM items_fts WHERE items_fts MATCH '\"견적 적서\"'",
            )
        };
        let index = fixture.index(1);
        assert_eq!(
            one::<i64>(
                &index,
                "SELECT count(*) FROM items WHERE deleted_at IS NOT NULL"
            ),
            1,
            "the tombstone stays"
        );
        assert_eq!(found(&index), 0);
        assert!(refs(&index).is_empty());

        fixture.run("cold-a", &Fake::new(vec![item("m1", "b:2", text)]));
        let index = fixture.index(1);
        assert_eq!((found(&index), refs(&index)), (1, vec!["b:2".to_string()]));
    }

    #[test]
    fn usage_counts_the_attachments_of_an_item_deleted_at_the_source() {
        let fixture = Fixture::new();
        let hash = blake3::hash(b"synthetic photo").to_hex().to_string();
        let mut kept = item("m1", "a:1", "견적서 첨부합니다");
        kept["attachments"] =
            json!([{"name": "견적서.pdf", "size": 300, "stored": "referenced", "ref": "a:1/0"}]);
        let mut gone = item("m2", "a:2", "회의록 첨부합니다");
        gone["attachments"] = json!([
            {"name": "회의록.pdf", "size": 200, "stored": "referenced", "ref": "a:2/0"},
            {"name": "사진.png", "size": 100, "stored": "owned", "ref": hash, "hash": hash},
        ]);
        fixture.run("cold-a", &Fake::new(vec![kept, gone]));
        fixture.run(
            "cold-a",
            &Fake::new(vec![json!({"type": "delete", "id": "m2"})]),
        );

        let selector = Selector {
            source: vec!["cold-a".to_string()],
            ..Default::default()
        };
        assert_eq!(
            selected(&fixture.archive, &selector).unwrap(),
            Some((1, "cold-a".to_string()))
        );
        let tz = jiff::tz::TimeZone::UTC;
        let by = crate::prune::By::Source;
        let usage = crate::prune::usage(&fixture.index(1), &tz, &selector, by, 10).unwrap();
        // As in any source: the item comes back when the source sends it again.
        let counted = crate::prune::UsageRow {
            key: "total".to_string(),
            items: 2,
            attachments: 3,
            kept: 1,
            bytes: 100,
        };
        assert_eq!(usage.total, counted);
    }

    #[test]
    fn an_index_file_that_is_gone_is_built_again_from_the_start() {
        let fixture = Fixture::new();
        let plugin = Fake::new(vec![item("m1", "a:1", "본문"), cursor(5)]);
        fixture.run("cold-a", &plugin);
        fixture.run("cold-a", &plugin);
        std::fs::remove_dir_all(fixture.dir.path().join("cold")).unwrap();
        assert_eq!(fixture.run("cold-a", &plugin).items, 1);
        assert_eq!(
            *plugin.cursors.borrow(),
            [None, Some(json!(5)), None],
            "the cursor goes with the file"
        );
    }

    #[test]
    fn an_index_file_built_again_gives_no_id_of_the_deleted_one_again() {
        let fixture = Fixture::new();
        fixture.run("cold-a", &Fake::new(vec![item("m1", "a:1", "본문")]));
        let ids = |index: &Store| -> Vec<i64> {
            let mut select = index
                .conn()
                .prepare("SELECT id FROM items UNION ALL SELECT id FROM containers")
                .unwrap();
            let rows = select.query_map([], |row| row.get(0)).unwrap();
            rows.map(|id| id.unwrap()).collect()
        };
        let old = ids(&fixture.index(1));
        std::fs::remove_file(file(fixture.dir.path(), 1)).unwrap();

        let plugin = Fake::new(vec![item("m2", "a:2", "회의"), item("m1", "a:1", "본문")]);
        assert_eq!(fixture.run("cold-a", &plugin).error, None);
        let number = |name: &str| fixture.archive.source(name).unwrap().unwrap().cold_no;
        assert_eq!(number("cold-a"), Some(2), "a number of its own");
        let new = ids(&fixture.index(2));
        let highest = old.iter().max().unwrap();
        assert!(new.iter().all(|id| id > highest), "{old:?} {new:?}");
        assert!(!file(fixture.dir.path(), 1).exists());

        fixture.run("cold-b", &Fake::new(vec![item("n1", "b:1", "회의")]));
        assert_eq!(number("cold-b"), Some(3), "1 is not used again");
    }

    #[test]
    fn an_index_file_of_another_number_is_refused_and_keeps_its_items() {
        let fixture = Fixture::new();
        fixture.run("cold-a", &Fake::new(vec![item("m1", "a:1", "본문")]));
        fixture.run("cold-b", &Fake::new(vec![item("n1", "b:1", "회의")]));
        let (first, second) = (file(fixture.dir.path(), 1), file(fixture.dir.path(), 2));
        std::fs::remove_file(&first).unwrap();
        std::fs::rename(&second, &first).unwrap();

        let error = fixture
            .run("cold-a", &Fake::new(vec![item("m2", "a:2", "점심")]))
            .error
            .unwrap_or_default();
        assert!(
            error.contains(&first.display().to_string()) && error.contains('2'),
            "{error}"
        );
        let index = fixture.index(1);
        assert_eq!(
            one::<String>(&index, "SELECT value FROM meta WHERE key = 'cold_no'"),
            "2"
        );
        assert_eq!(refs(&index), ["b:1"]);
    }

    #[test]
    fn an_index_file_of_another_source_is_refused_and_keeps_its_items() {
        // As an archive restored from a backup older than its cold sources: the number of cold-b
        // goes to cold-a.
        let earlier = Fixture::new();
        earlier.run("cold-b", &Fake::new(vec![item("n1", "b:1", "회의")]));
        let fixture = Fixture::new();
        let path = file(fixture.dir.path(), 1);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(file(earlier.dir.path(), 1), &path).unwrap();

        let error = fixture
            .run("cold-a", &Fake::new(vec![item("m1", "a:1", "본문")]))
            .error
            .unwrap_or_default();
        assert!(
            error.contains(&path.display().to_string()) && error.contains("\"cold-b\""),
            "{error}"
        );
        let index = fixture.index(1);
        assert_eq!(
            one::<String>(&index, "SELECT group_concat(name) FROM sources"),
            "cold-b"
        );
        assert_eq!(refs(&index), ["b:1"]);
    }

    #[test]
    fn the_ids_of_an_index_file_select_its_source_and_those_of_no_source_select_nothing() {
        let fixture = Fixture::new();
        fixture.run("cold-a", &Fake::new(vec![item("m1", "a:1", "본문")]));
        let ids = |item: i64| Selector {
            item: vec![item],
            ..Default::default()
        };

        assert_eq!(
            selected(&fixture.archive, &ids(ID_SPAN + 1)).unwrap(),
            Some((1, "cold-a".to_string()))
        );
        assert!(
            matches!(
                selected(&fixture.archive, &ids(5 * ID_SPAN + 1)),
                Err(AttachmentError::NotFound(_))
            ),
            "no source has the index file 5"
        );
    }

    #[test]
    fn an_index_file_built_again_shares_no_wal_or_shm_with_a_reader_of_the_deleted_one() {
        let fixture = Fixture::new();
        let plugin = Fake::new(vec![item("m1", "a:1", "본문"), cursor(5)]);
        fixture.run("cold-a", &plugin);
        // As a pooled read connection of the daemon, or a query in progress: the writer of the next run
        // cannot checkpoint its WAL when it closes.
        let reader = fixture.index(1);
        fixture.run(
            "cold-a",
            &Fake::new(vec![item("m2", "a:2", "회의"), cursor(6)]),
        );
        let path = file(fixture.dir.path(), 1);
        let mut wal = path.clone().into_os_string();
        wal.push("-wal");
        assert!(
            std::fs::metadata(&wal).unwrap().len() > 0,
            "the WAL holds frames"
        );
        let removed = std::fs::remove_file(&path);
        if !crate::platform::testing::OPEN_DATABASES_CAN_BE_REMOVED {
            assert!(removed.is_err(), "the reader keeps the file");
            return;
        }
        removed.unwrap();

        assert_eq!(fixture.run("cold-a", &plugin).error, None);
        let index = fixture.index(2);
        assert_eq!(one::<String>(&index, "PRAGMA integrity_check"), "ok");
        assert_eq!(refs(&index), ["a:1"]);
        assert_eq!(*plugin.cursors.borrow(), [None, None]);
        assert_eq!(
            (
                one::<String>(&reader, "PRAGMA integrity_check"),
                refs(&reader)
            ),
            ("ok".to_string(), vec!["a:1".to_string(), "a:2".to_string()]),
            "the reader reads the deleted file as it was"
        );
    }

    #[test]
    fn new_rules_read_the_source_again_once() {
        let fixture = Fixture::new();
        let mut plugin = Fake::new(vec![item("m1", "a:1", "본문"), cursor(5)]);
        plugin.describe["annotator"] = json!("v1");
        fixture.run("cold-a", &plugin);
        fixture.run("cold-a", &plugin);
        plugin.describe["annotator"] = json!("v2");
        fixture.run("cold-a", &plugin);
        fixture.run("cold-a", &plugin);
        // As an index that another tokenizer wrote.
        let index = Store::open(&file(fixture.dir.path(), 1)).unwrap();
        let tx = index.begin().unwrap();
        tx.set_meta("tokenizer_version", "0").unwrap();
        tx.commit().unwrap();
        drop(index);
        fixture.run("cold-a", &plugin);
        fixture.run("cold-a", &plugin);
        let five = Some(json!(5));
        assert_eq!(
            *plugin.cursors.borrow(),
            [None, five.clone(), None, five.clone(), None, five]
        );
        let found = keyword_search_ids(&fixture.index(1), "본문");
        assert_eq!(found.len(), 1);
    }

    fn keyword_search_ids(index: &Store, query: &str) -> Vec<i64> {
        let filter = crate::query::ItemFilter {
            deny: 0,
            sources: "[1]".to_string(),
            containers: None,
            from: None,
            to: None,
            senders: None,
            recipient: None,
            folder: None,
            categories: crate::search::EVERY_CATEGORY.to_string(),
            addresses: false,
        };
        keyword_search(index, &Words::new(query, Mode::All), &filter, 10)
            .unwrap()
            .iter()
            .map(|hit| hit.id)
            .collect()
    }

    #[test]
    fn a_source_is_cold_from_its_first_item_on_or_never() {
        let fixture = Fixture::new();
        let plugin = Fake::new(vec![item("m1", "a:1", "본문")]);
        let hot = ingest::ingest_source(
            &fixture.archive,
            &At(1),
            "mail",
            &plugin,
            IngestOptions::default(),
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(hot.error, None);
        let error = fixture.run("mail", &plugin).error.unwrap();
        assert!(error.contains("\"mail\""), "{error}");
        assert!(error.contains("archive already holds"), "{error}");

        fixture.run("cold-a", &plugin);
        let back = ingest::ingest_source(
            &fixture.archive,
            &At(1),
            "cold-a",
            &plugin,
            IngestOptions::default(),
            &Job::cli(),
        )
        .unwrap();
        assert!(back.error.unwrap().contains("is cold"));
        assert_eq!(
            one::<i64>(&fixture.archive, "SELECT count(*) FROM items"),
            1
        );
    }

    #[test]
    fn a_cold_source_needs_a_plugin_that_reads_texts_and_a_ref_for_each_item() {
        let fixture = Fixture::new();
        let mut unable = Fake::new(vec![item("m1", "a:1", "본문")]);
        unable.describe["capabilities"] = json!({});
        let error = fixture.run("cold-a", &unable).error.unwrap();
        assert!(error.contains("does not answer read"), "{error}");

        let mut without = item("m1", "a:1", "본문");
        without.as_object_mut().unwrap().remove("ref");
        for record in [without, item("m1", "", "본문")] {
            let error = fixture
                .run("cold-a", &Fake::new(vec![record]))
                .error
                .unwrap();
            assert!(error.contains("ref"), "{error}");
        }
    }

    #[test]
    fn a_run_asks_the_plugin_for_describe_once() {
        let fixture = Fixture::new();
        let plugin = Fake::new(vec![item("m1", "a:1", "본문")]);
        fixture.run("cold-a", &plugin);
        fixture.run("cold-a", &plugin);
        assert_eq!(plugin.describes.get(), 2);
    }

    #[test]
    fn a_describe_that_fails_its_check_leaves_no_source_and_no_restriction() {
        let fixture = Fixture::new();
        let mut named = Fake::new(vec![item("m1", "a:1", "본문")]);
        named.describe["restrictions"] = json!(["Secret Stuff"]);
        let mut kindless = Fake::new(vec![item("m1", "a:1", "본문")]);
        kindless.describe["kind"] = json!("");
        for (plugin, reason) in [(kindless, "kind"), (named, "restriction name")] {
            let error = fixture.run("cold-a", &plugin).error.unwrap();
            assert!(error.contains(reason), "{error}");
        }
        let archive = &fixture.archive;
        assert_eq!(archive.source("cold-a").unwrap(), None);
        assert_eq!(one::<i64>(archive, "SELECT count(*) FROM restrictions"), 0);
        assert!(!fixture.dir.path().join("cold").exists());
    }
}

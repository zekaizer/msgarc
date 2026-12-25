//! Queries on cold sources (ADR 0021): which file answers a request, and what the archive says of the
//! cold sources it did not search.

use std::sync::Arc;

use serde_json::Value;

use crate::cold::{Texts, number_of};
use crate::search::{self, MAX_EXAMINED};
use crate::store::Store;

use super::Archive;
use super::contract::{
    ColdMatches, ContainersArgs, ContextArgs, OneOrMany, QueryError, QueryResult, RangeArgs,
    SearchArgs, SourceSummary, Tool,
};
use super::plan::Plan;
use super::scope::{Allow, SourceInfo, Visible};
use super::senders::SenderNames;

/// The index files of the cold sources, as the daemon opens them.
pub trait ColdFiles {
    /// Runs `work` on a connection that reads the index file `number`. A missing file is an
    /// [`crate::Error::Io`] of the kind `NotFound`, as [`Store::open_read`] gives it.
    fn with(&self, number: i64, work: &mut dyn FnMut(&Store)) -> crate::Result<()>;

    /// What reads the texts of the source `name`. Starts nothing before the first text is asked for.
    fn texts(&self, name: &str) -> crate::Result<Box<dyn Texts>>;

    /// Takes note that the index file `number`, which is there, could not be read or was refused
    /// where the answer goes on without it: the senders and the `cold` of a search, and `sources`.
    /// A query reports a file once in each of these steps that reads it. The default keeps no note.
    fn unreadable(&self, _number: i64, _error: &crate::Error) {}
}

/// A cold source that answers a request.
pub(super) struct ColdSource {
    name: String,
    number: i64,
}

/// What a request names: sources, and the ids of items or containers.
fn named(tool: Tool, args: &Value) -> Option<(Vec<String>, Vec<i64>)> {
    fn read<T: serde::de::DeserializeOwned>(args: &Value) -> Option<T> {
        serde_json::from_value(args.clone()).ok()
    }
    let list = |names: &Option<OneOrMany<String>>| {
        names.as_ref().map(OneOrMany::to_vec).unwrap_or_default()
    };
    Some(match tool {
        Tool::Search => {
            let args: SearchArgs = read(args)?;
            let ids = args.container_id.as_ref().map(OneOrMany::to_vec);
            (list(&args.source), ids.unwrap_or_default())
        }
        Tool::Containers => (list(&read::<ContainersArgs>(args)?.source), Vec::new()),
        Tool::Context => (Vec::new(), vec![read::<ContextArgs>(args)?.item_id]),
        Tool::Range => (Vec::new(), vec![read::<RangeArgs>(args)?.container_id]),
        Tool::Sources => return None,
    })
}

/// A search of `args` covers the cold sources that the scope sees: it names no source, no container
/// and no cursor.
fn covers_cold(args: &SearchArgs) -> bool {
    args.source.is_none() && args.container_id.is_none() && args.cursor.is_none()
}

/// Runs `work` on the index file `number` of the cold source `name`, which is refused where it is
/// not that file.
fn on_file<T>(
    files: &dyn ColdFiles,
    name: &str,
    number: i64,
    work: impl FnOnce(&Store) -> QueryResult<T>,
) -> QueryResult<T> {
    let mut work = Some(work);
    let mut out = None;
    files.with(number, &mut |store| {
        if let Some(work) = work.take() {
            let checked = store.check_cold(number, name).map_err(QueryError::from);
            out = Some(checked.and_then(|()| work(store)));
        }
    })?;
    out.expect("the files run the work they are given")
}

/// What `work` gives on the index file `number` of the cold source `name`, for an answer that goes
/// on without the file. None where the file is missing; where `work` finds nothing it asks for, such
/// as a sender; and where the file cannot be read or is refused, which `files` takes note of.
fn if_readable<T>(
    files: &dyn ColdFiles,
    name: &str,
    number: i64,
    work: impl FnOnce(&Store) -> QueryResult<T>,
) -> Option<T> {
    match on_file(files, name, number, work) {
        Ok(out) => Some(out),
        Err(QueryError::Archive(crate::Error::Io(_, error)))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            None
        }
        Err(QueryError::Archive(error)) => {
            files.unreadable(number, &error);
            None
        }
        Err(QueryError::BadArgument(_) | QueryError::NotFound(_)) => None,
    }
}

impl Archive<'_> {
    /// The cold source that answers the request: the one it names, or the one its ids are in. None
    /// where the archive answers, which also refuses a request that is malformed and one that names
    /// a cold source the scope does not see (R26).
    pub(super) fn cold_source(
        &self,
        allow: &Allow,
        tool: Tool,
        args: &Value,
    ) -> QueryResult<Option<ColdSource>> {
        if self.cold.is_none() {
            return Ok(None);
        }
        let Some((names, ids)) = named(tool, args) else {
            return Ok(None);
        };
        if names.is_empty() && ids.iter().all(|id| number_of(*id).is_none()) {
            return Ok(None);
        }
        let visible = self.visible(allow)?;
        let by_number = |number: Option<i64>| {
            let found = visible.sources.iter().find(|source| source.cold == number);
            found.filter(|_| number.is_some())
        };
        // Each source or id of the request, as the cold source it stands for.
        let mut asked: Vec<Option<&SourceInfo>> = if names.is_empty() {
            ids.iter().map(|id| by_number(number_of(*id))).collect()
        } else {
            let named = names.iter().map(|name| {
                let mut sources = visible.sources.iter();
                sources.find(|source| &source.name == name && source.cold.is_some())
            });
            named.collect()
        };
        asked.dedup_by_key(|source| source.map(|source| source.id));
        let Some(source) = asked.iter().flatten().next() else {
            return Ok(None);
        };
        if asked.len() > 1 {
            return Err(QueryError::BadArgument(format!(
                "source {:?} is cold and is searched alone: name it as the only source, or leave it out",
                source.name
            )));
        }
        Ok(source.cold.map(|number| ColdSource {
            name: source.name.clone(),
            number,
        }))
    }

    /// The index file in `store` as an archive of its own.
    fn on<'s>(&'s self, store: &'s Store) -> Archive<'s> {
        Archive {
            store,
            sources: self.sources,
            tz: self.tz.clone(),
            semantic: None,
            addresses: self.addresses,
            cold: None,
        }
    }

    pub(super) fn ask_cold(
        &self,
        source: &ColdSource,
        allow: &Allow,
        tool: Tool,
        args: &Value,
    ) -> QueryResult<(Value, usize)> {
        let files = self
            .cold
            .expect("a cold source was found through the files");
        let texts = files.texts(&source.name)?;
        on_file(files, &source.name, source.number, |store| {
            store.reading(texts, || self.on(store).call(allow, tool, args.clone()))
        })
    }

    /// What the `sender` of `args` resolves against: `names`, and the sender names of the cold
    /// sources of `visible` where a search of `args` covers them and no name of `names` holds the
    /// sender. Opens no file otherwise. A source whose file cannot be read adds no name, and is
    /// reported.
    pub(super) fn with_cold_senders(
        &self,
        allow: &Allow,
        visible: &Visible,
        names: &Arc<SenderNames>,
        args: &SearchArgs,
    ) -> Arc<SenderNames> {
        let (Some(files), Some(sender)) = (self.cold, args.sender.as_deref()) else {
            return names.clone();
        };
        let part = crate::text::normalize(sender.trim());
        if !covers_cold(args) || names.holding(&part).next().is_some() {
            return names.clone();
        }
        let mut cold = Vec::new();
        for source in &visible.sources {
            let Some(number) = source.cold else { continue };
            cold.extend(if_readable(files, &source.name, number, |store| {
                let archive = self.on(store);
                let visible = archive.visible(allow)?;
                archive.sender_names(&visible, args, &[])
            }));
        }
        Arc::new(names.and(&cold))
    }

    /// The cold sources of `visible` that may hold matches of `args`, where a search of it covers
    /// them. A source whose file cannot be read is left out, and reported.
    pub(super) fn cold_matches(
        &self,
        allow: &Allow,
        visible: &Visible,
        args: &SearchArgs,
    ) -> Vec<ColdMatches> {
        let Some(files) = self.cold else {
            return Vec::new();
        };
        if !covers_cold(args) {
            return Vec::new();
        }
        let mut matches = Vec::new();
        for source in &visible.sources {
            let Some(number) = source.cold else { continue };
            // An argument that names nothing in this source, such as a sender, matches nothing.
            let up_to = if_readable(files, &source.name, number, |store| {
                self.on(store).candidates(allow, args)
            })
            .unwrap_or(0);
            if up_to > 0 {
                matches.push(ColdMatches {
                    source: source.name.clone(),
                    up_to,
                });
            }
        }
        matches
    }

    /// How many items the index takes for matches of `args`, without reading a text.
    fn candidates(&self, allow: &Allow, args: &SearchArgs) -> QueryResult<usize> {
        let plan = Plan::of(args)?;
        let visible = self.visible(allow)?;
        let names = self.sender_names(&visible, args, &[])?;
        let filter = self.item_filter(&visible, &names, args)?;
        let words = plan
            .query()
            .map(|query| search::Words::new(query.text, args.mode).unchecked());
        let counted = search::count(self.store, words.as_ref(), &filter, MAX_EXAMINED)?;
        Ok(match counted {
            super::Matches::Total(count) | super::Matches::AtLeast(count) => count,
        })
    }

    /// The entry of the cold source `source` in `sources`: what its index holds, and no item where
    /// its file cannot be read, which is reported.
    pub(super) fn cold_summary(
        &self,
        allow: &Allow,
        source: &SourceInfo,
        number: i64,
    ) -> SourceSummary {
        let listed = self.cold.and_then(|files| {
            if_readable(files, &source.name, number, |store| {
                self.on(store).sources(allow)
            })
        });
        let summary = listed.and_then(|listed| listed.sources.into_iter().next());
        let summary = summary.unwrap_or_else(|| SourceSummary {
            name: source.name.clone(),
            kind: source.kind.clone(),
            items: 0,
            containers: 0,
            ts_start: None,
            ts_end: None,
            self_names: Vec::new(),
            cold: true,
        });
        SourceSummary {
            cold: true,
            ..summary
        }
    }

    /// `args` as far as a change of it can be offered. A request answered by a cold source keeps what
    /// names that source: without it, the archive would answer.
    pub(super) fn changeable(&self, args: &SearchArgs) -> SearchArgs {
        let mut args = args.clone();
        if self.store.is_cold() && args.source.take().is_none() {
            args.container_id = None;
        }
        args
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::rc::Rc;

    use serde_json::{Value, json};

    use super::*;
    use crate::clock::Clock;
    use crate::cold::{self, ID_SPAN};
    use crate::config::SourceConfig;
    use crate::pipeline::Job;
    use crate::pipeline::ingest::{IngestOptions, ingest_source};
    use crate::plugin::{Annotated, Describe, Item, Missing, Plugin, Record};

    struct At;

    impl Clock for At {
        fn now_ms(&self) -> i64 {
            7
        }
    }

    struct Replay(Vec<Value>);

    impl Plugin for Replay {
        fn describe(&self) -> crate::Result<Describe> {
            let describe = json!({"protocol": 2, "name": "fake", "kind": "email", "capabilities": {"read": true}});
            Ok(serde_json::from_value(describe).unwrap())
        }

        fn fetch(
            &self,
            _cursor: Option<&Value>,
            sink: &mut dyn FnMut(Record) -> crate::Result<()>,
        ) -> crate::Result<()> {
            for record in &self.0 {
                sink(serde_json::from_value(record.clone()).unwrap())?;
            }
            Ok(())
        }

        fn attachment(
            &self,
            _reference: &str,
            _sink: &mut dyn FnMut(&[u8]) -> crate::Result<()>,
        ) -> crate::Result<Option<(Missing, String)>> {
            unreachable!()
        }

        fn discard(&self, _hashes: &[String]) -> crate::Result<u64> {
            unreachable!()
        }

        fn annotate(&self, _items: &[Item]) -> crate::Result<Vec<Annotated>> {
            unreachable!()
        }
    }

    fn mail(number: usize, thread: &str, sender: &str, title: &str, text: &str) -> Value {
        json!({"type": "item", "id": format!("m{number}"), "ref": format!("a:{number}"), "container": {"id": thread, "name": title},
               "sender": {"name": sender}, "ts": format!("2026-11-{:02}T10:00:00+09:00", number + 1), "title": title,
               "text": text, "folder": "Inbox", "recipients": [{"role": "to", "name": "김민수"}]})
    }

    fn mails() -> Vec<Value> {
        let mut reply = mail(2, "t1", "이영희", "견적 요청", "견적서 첨부합니다");
        reply["reply_to"] = json!("m1");
        reply["attachments"] = json!([{"name": "견적서.pdf"}]);
        let mut hidden = mail(3, "t1", "이영희", "견적 요청", "견적 금액은 비밀입니다");
        hidden["restrictions"] = json!(["corp"]);
        let mut noise = mail(6, "t4", "뉴스", "주간 소식", "견적서 작성법 안내");
        noise["category"] = json!("noise/bulk");
        vec![
            mail(
                1,
                "t1",
                "홍길동",
                "견적 요청",
                "내일까지 견적서 부탁드립니다",
            ),
            reply,
            hidden,
            // The phrase of 나가주 matches and the text does not hold it.
            mail(4, "t2", "홍길동", "외출", "나가 가주 세요"),
            mail(
                5,
                "t3",
                "홍길동",
                "긴 글",
                &format!("{}끝 문장", "가".repeat(5_000)),
            ),
            noise,
        ]
    }

    /// The archive with the mails in the source `hot`, in the cold sources `cold` and `other`, and
    /// what the test lets the plugins read.
    struct World {
        dir: tempfile::TempDir,
        archive: Store,
        configured: Vec<SourceConfig>,
        texts: Rc<HashMap<String, String>>,
        /// The texts asked for.
        read: Rc<Cell<usize>>,
        started: RefCell<Vec<String>>,
        /// The index files opened.
        opened: Cell<usize>,
        /// The index files reported as unreadable, with the error.
        reported: RefCell<Vec<(i64, String)>>,
    }

    struct Map(Rc<HashMap<String, String>>, Rc<Cell<usize>>);

    // The tests use one thread.
    unsafe impl Send for Map {}

    impl Texts for Map {
        fn text(&mut self, reference: &str) -> Option<String> {
            self.1.set(self.1.get() + 1);
            self.0.get(reference).cloned()
        }
    }

    impl ColdFiles for World {
        fn with(&self, number: i64, work: &mut dyn FnMut(&Store)) -> crate::Result<()> {
            self.opened.set(self.opened.get() + 1);
            work(&Store::open_read(&self.file(number))?);
            Ok(())
        }

        fn texts(&self, name: &str) -> crate::Result<Box<dyn Texts>> {
            self.started.borrow_mut().push(name.to_string());
            Ok(Box::new(Map(self.texts.clone(), self.read.clone())))
        }

        fn unreadable(&self, number: i64, error: &crate::Error) {
            self.reported.borrow_mut().push((number, error.to_string()));
        }
    }

    impl World {
        fn new(mails: Vec<Value>) -> World {
            let dir = tempfile::tempdir().unwrap();
            let archive = Store::open(&dir.path().join("archive.db")).unwrap();
            let texts = mails
                .iter()
                .map(|mail| {
                    let field = |name: &str| mail[name].as_str().unwrap().to_string();
                    (field("ref"), field("text"))
                })
                .collect();
            let plugin = Replay(mails);
            let options = IngestOptions::default();
            let report =
                ingest_source(&archive, &At, "hot", &plugin, options, &Job::cli()).unwrap();
            assert_eq!(report.error, None);
            for name in ["cold", "other"] {
                let report = cold::ingest(
                    &archive,
                    dir.path(),
                    &At,
                    name,
                    &plugin,
                    options,
                    &Job::cli(),
                )
                .unwrap();
                assert_eq!(report.error, None);
            }
            crate::pipeline::index::index(&archive, &At, &Job::cli()).unwrap();
            World {
                dir,
                archive,
                configured: ["hot", "cold", "other"]
                    .map(|name| crate::config::tests::source(name, &[]))
                    .to_vec(),
                texts: Rc::new(texts),
                read: Rc::default(),
                started: RefCell::default(),
                opened: Cell::default(),
                reported: RefCell::default(),
            }
        }

        fn file(&self, number: i64) -> PathBuf {
            cold::file(self.dir.path(), number)
        }

        fn ask(&self, allow: &Allow, tool: Tool, args: Value) -> QueryResult<Value> {
            let archive = Archive {
                store: &self.archive,
                sources: &self.configured,
                tz: jiff::tz::TimeZone::fixed(jiff::tz::offset(9)),
                semantic: None,
                addresses: true,
                cold: Some(self),
            };
            archive.call(allow, tool, args).map(|(answer, _)| answer)
        }

        fn all(&self, tool: Tool, args: Value) -> Value {
            self.ask(&Allow::All, tool, args).unwrap()
        }
    }

    /// `answer` of a cold source as the source `hot` gives it: its ids and its name.
    fn as_hot(answer: &Value) -> Value {
        match answer {
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| {
                    let value = match (name.as_str(), value) {
                        ("source", Value::String(_)) => json!("hot"),
                        // The id is the last part, after the time.
                        ("next_cursor", Value::String(cursor)) => {
                            let (place, id) = cursor.rsplit_once(':').unwrap();
                            let id = id.parse::<i64>().unwrap() % ID_SPAN;
                            json!(format!("{place}:{id}"))
                        }
                        (_, value) => as_hot(value),
                    };
                    (name.clone(), value)
                })
                .collect::<serde_json::Map<_, _>>()
                .into(),
            Value::Array(values) => values.iter().map(as_hot).collect(),
            Value::Number(number) if number.as_i64().is_some_and(|n| n > ID_SPAN) => {
                json!(number.as_i64().unwrap() % ID_SPAN)
            }
            other => other.clone(),
        }
    }

    #[test]
    fn r53_a_cold_source_answers_as_the_same_source_in_the_archive() {
        let world = World::new(mails());
        let corp = Allow::of_restrictions(&[]);
        let requests = [
            json!({"query": "견적서"}),
            json!({"query": "나가주"}),
            json!({"query": "견적서 나가주", "mode": "any"}),
            json!({"query": "견적서", "order": "oldest", "limit": 1}),
            json!({"query": "끝 문장"}),
            json!({"query": "견적서.pdf"}),
            json!({"query": "없는말씀"}),
            json!({"query": "견적서", "category": "noise"}),
            json!({"sender": "이영희"}),
            json!({"query": "견적", "recipient": "민수", "folder": "inbox", "from": "2026-11-03"}),
        ];
        for allow in [&Allow::All, &corp] {
            for request in &requests {
                let with = |name: &str| {
                    let mut request = request.clone();
                    request["source"] = json!(name);
                    world.ask(allow, Tool::Search, request).unwrap()
                };
                assert_eq!(as_hot(&with("cold")), with("hot"), "{allow:?} {request}");
            }
            for item in 1..=6 {
                for extra in [
                    json!({}),
                    json!({"thread": true}),
                    json!({"before": 1, "after": 0}),
                ] {
                    let with = |id: i64| {
                        let mut request = extra.clone();
                        request["item_id"] = json!(id);
                        world.ask(allow, Tool::Context, request)
                    };
                    match (with(ID_SPAN + item), with(item)) {
                        (Ok(cold), Ok(hot)) => assert_eq!(as_hot(&cold), hot),
                        (Err(cold), Err(hot)) => assert_eq!(
                            cold.to_string(),
                            hot.to_string()
                                .replace(&item.to_string(), &(ID_SPAN + item).to_string())
                        ),
                        (cold, hot) => panic!("item {item}: {cold:?} and {hot:?}"),
                    }
                }
            }
            for container in 1..=4 {
                let with = |id: i64| {
                    let request = json!({"container_id": id, "limit": 2});
                    world.ask(allow, Tool::Range, request).unwrap()
                };
                assert_eq!(as_hot(&with(ID_SPAN + container)), with(container));
            }
            let with = |name: &str| {
                let request = json!({"source": name, "query": "견적"});
                world.ask(allow, Tool::Containers, request).unwrap()
            };
            assert_eq!(as_hot(&with("cold")), with("hot"));
        }
        assert!(world.started.borrow().iter().all(|name| name == "cold"));
    }

    #[test]
    fn r53_a_long_text_is_read_on_from_the_source() {
        let world = World::new(mails());
        let request = |id: i64| json!({"item_id": id, "before": 0, "after": 0, "offset": 4_000});
        let cold = world.all(Tool::Context, request(ID_SPAN + 5));
        assert_eq!(as_hot(&cold), world.all(Tool::Context, request(5)));
        let text = cold["items"][0]["text"].as_str().unwrap();
        assert!(text.ends_with("끝 문장"));
    }

    #[test]
    fn r54_a_search_that_names_no_cold_source_names_those_that_may_hold_matches() {
        let mut world = World::new(mails());
        world.configured[2] = crate::config::tests::source("other", &["corp"]);
        let answer = world.all(Tool::Search, json!({"query": "견적서"}));
        assert!(
            answer["hits"]
                .as_array()
                .unwrap()
                .iter()
                .all(|hit| hit["source"] == "hot")
        );
        assert_eq!(
            answer["cold"],
            json!([{"source": "cold", "up_to": 2}, {"source": "other", "up_to": 2}])
        );
        assert_eq!(
            world.all(Tool::Search, json!({"query": "나가주"}))["cold"][0],
            json!({"source": "cold", "up_to": 1}),
            "the index alone takes it for a match"
        );
        let nothing = Allow::of_restrictions(&[]);
        let seen = world
            .ask(&nothing, Tool::Search, json!({"query": "견적"}))
            .unwrap();
        assert_eq!(seen["cold"], json!([{"source": "cold", "up_to": 2}]));
        for request in [
            json!({"query": "없는말씀"}),
            json!({"query": "견적서", "source": "hot"}),
            json!({"query": "견적서", "container_id": 1}),
            json!({"query": "견적서", "sender": "홍길동", "kind": "email", "from": "2027-01-01"}),
        ] {
            let answer = world.all(Tool::Search, request.clone());
            assert_eq!(answer.get("cold"), None, "{request}");
        }
        assert!(world.started.borrow().is_empty(), "no plugin starts");
    }

    #[test]
    fn r54_a_sender_that_only_a_cold_source_has_selects_nothing_in_the_archive() {
        let mut world = World::new(mails());
        let mut hidden = mail(8, "t6", "최지우", "계약", "계약 조건은 비밀입니다");
        hidden["restrictions"] = json!(["corp"]);
        let seen = mail(7, "t5", "박지훈", "계약", "계약서 검토 부탁드립니다");
        let options = IngestOptions::default();
        let plugin = Replay(vec![seen, hidden]);
        let report = cold::ingest(
            &world.archive,
            world.dir.path(),
            &At,
            "cold",
            &plugin,
            options,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(report.error, None);
        for request in [
            json!({"query": "계약", "sender": "지훈"}),
            json!({"sender": "박지훈"}),
        ] {
            let answer = world.ask(&Allow::All, Tool::Search, request.clone());
            let error = answer.as_ref().err().map(ToString::to_string);
            assert_eq!(error, None, "{request}");
            let answer = answer.unwrap();
            assert_eq!(answer["hits"], json!([]), "{request}");
            assert_eq!(
                answer["cold"],
                json!([{"source": "cold", "up_to": 1}]),
                "{request}"
            );
        }
        let opened = |request: Value| {
            let before = world.opened.get();
            world.all(Tool::Search, request);
            world.opened.get() - before
        };
        assert_eq!(
            opened(json!({"query": "견적서", "sender": "홍길동"})),
            opened(json!({"query": "견적서"})),
            "the archive resolves the sender"
        );
        let nothing = Allow::of_restrictions(&[]);
        let refused = |world: &World, allow: &Allow, sender: &str| {
            let request = json!({"query": "계약", "sender": sender});
            let error = world.ask(allow, Tool::Search, request).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "there is no sender whose name holds {sender:?}; sender matches a part of the name as the lines of hits show it"
                )
            );
        };
        refused(&world, &Allow::All, "없는사람");
        refused(&world, &nothing, "최지우");
        world.configured[1] = crate::config::tests::source("cold", &["corp"]);
        refused(&world, &nothing, "박지훈");
        assert!(world.started.borrow().is_empty(), "no plugin starts");
    }

    #[test]
    fn a_cold_source_is_searched_alone() {
        let world = World::new(mails());
        for request in [
            json!({"query": "견적", "source": ["cold", "hot"]}),
            json!({"query": "견적", "source": ["cold", "other"]}),
            json!({"query": "견적", "container_id": [1, ID_SPAN + 1]}),
        ] {
            let error = world
                .ask(&Allow::All, Tool::Search, request.clone())
                .unwrap_err();
            assert!(matches!(error, QueryError::BadArgument(_)), "{request}");
        }
        let by_container = world.all(
            Tool::Search,
            json!({"query": "견적서", "container_id": ID_SPAN + 1}),
        );
        assert_eq!(by_container["hits"][0]["source"], "cold");
    }

    #[test]
    fn r26_a_cold_source_a_scope_does_not_see_reads_as_one_that_is_not_there() {
        let mut world = World::new(mails());
        world.configured[1] = crate::config::tests::source("cold", &["corp"]);
        let nothing = Allow::of_restrictions(&[]);
        let ask = |tool: Tool, request: Value| {
            world.ask(&nothing, tool, request).unwrap_err().to_string()
        };
        assert_eq!(
            ask(Tool::Context, json!({"item_id": ID_SPAN + 1})),
            format!("there is no item with id {}", ID_SPAN + 1)
        );
        assert_eq!(
            ask(Tool::Range, json!({"container_id": ID_SPAN + 1})),
            format!("there is no container with id {}", ID_SPAN + 1)
        );
        let search = ask(Tool::Search, json!({"query": "견적", "source": "cold"}));
        assert!(
            search.starts_with("there is no source named \"cold\""),
            "{search}"
        );
        assert!(!search.contains("cold,"), "{search}");
        assert!(world.started.borrow().is_empty());
    }

    #[test]
    fn the_id_of_a_container_that_went_in_a_merge_names_no_container_of_the_file_afterwards() {
        let world = World::new(vec![
            mail(1, "t1", "홍길동", "견적 요청", "견적서 부탁드립니다"),
            mail(2, "t2", "이영희", "견적 회신", "견적서 첨부합니다"),
        ]);
        let containers = || -> Vec<(String, i64)> {
            let file = Store::open_read(&world.file(1)).unwrap();
            let mut select = file
                .conn()
                .prepare("SELECT src_container_id, id FROM containers ORDER BY id")
                .unwrap();
            select
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let before = containers();
        let gone = before[1].1;
        assert_eq!(before[1].0, "t2");

        // A second run opens the file again; one mail names both threads, another starts one.
        let mut both = mail(3, "t1", "홍길동", "견적 요청", "견적서 받았습니다");
        both["container"]["aliases"] = json!(["t2"]);
        let plugin = Replay(vec![both, mail(4, "t3", "김철수", "일정", "견적 일정")]);
        let options = IngestOptions::default();
        let report = cold::ingest(
            &world.archive,
            world.dir.path(),
            &At,
            "cold",
            &plugin,
            options,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(report.error, None);

        let after = containers();
        assert_eq!(after.len(), 2, "{after:?}");
        assert_eq!(after[1].0, "t3");
        assert!(after[1].1 > gone, "{before:?} {after:?}");
        let missing = format!("there is no container with id {gone}");
        for (tool, args) in [
            (Tool::Range, json!({"container_id": gone})),
            (Tool::Search, json!({"query": "견적", "container_id": gone})),
        ] {
            let error = world.ask(&Allow::All, tool, args).unwrap_err();
            assert!(
                matches!(error, QueryError::NotFound(_)),
                "{tool:?}: {error:?}"
            );
            assert_eq!(error.to_string(), missing, "{tool:?}");
        }
    }

    #[test]
    fn r55_an_item_whose_text_cannot_be_read_is_answered_without_it() {
        let mut world = World::new(mails());
        world.texts = Rc::default();
        let found = world.all(
            Tool::Search,
            json!({"query": "견적서", "source": "cold", "order": "oldest"}),
        );
        let line = &found["hits"][0]["lines"][0];
        assert_eq!(found["hits"].as_array().unwrap().len(), 2);
        assert_eq!(line["text"], "");
        assert_eq!(line["text_unavailable"], true);
        assert_eq!(line["sender"], "홍길동");
        assert_eq!(line["title"], "견적 요청");
        let context = world.all(Tool::Context, json!({"item_id": ID_SPAN + 1}));
        assert!(
            context["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|line| line["text_unavailable"] == true)
        );
        let offset = json!({"item_id": ID_SPAN + 5, "offset": 4_000});
        let error = world
            .ask(&Allow::All, Tool::Context, offset)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot be read now"), "{error}");
    }

    #[test]
    fn a_text_is_read_once_for_a_call_and_a_check_stops_after_a_thousand() {
        let many = (0..1_500)
            .map(|number| {
                let mut mail = mail(1, "t1", "홍길동", "외출", "나가 가주 세요");
                mail["id"] = json!(format!("m{number}"));
                mail["ref"] = json!(format!("a:{number}"));
                mail
            })
            .collect();
        let world = World::new(many);
        let answer = world.all(Tool::Search, json!({"query": "나가주", "source": "cold"}));
        assert_eq!(answer["hits"], json!([]));
        assert_eq!(answer["matches"], json!({"at_least": 0}));
        assert_eq!(
            answer.get("words_in_no_text"),
            None,
            "the texts not read may hold it"
        );
        assert!(world.read.get() <= 2_000, "{}", world.read.get());
    }

    #[test]
    fn an_index_file_of_another_number_is_refused_with_its_name_and_left_out() {
        let world = World::new(mails());
        let (first, second) = (world.file(1), world.file(2));
        std::fs::remove_file(&first).unwrap();
        std::fs::copy(&second, &first).unwrap();

        let request = json!({"query": "견적서", "source": "cold"});
        let error = world.ask(&Allow::All, Tool::Search, request).unwrap_err();
        let QueryError::Archive(detail) = &error else {
            panic!("{error:?}")
        };
        let detail = detail.to_string();
        assert!(
            detail.contains(&first.display().to_string()) && detail.contains("number \"2\""),
            "{detail}"
        );
        assert_eq!(
            world.all(Tool::Search, json!({"query": "견적서"}))["cold"],
            json!([{"source": "other", "up_to": 2}])
        );
        let answer = world.all(Tool::Sources, json!({}));
        let names: Vec<(&str, i64)> = answer["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["name"].as_str().unwrap(), s["items"].as_i64().unwrap()))
            .collect();
        assert_eq!(names, [("cold", 0), ("hot", 6), ("other", 6)]);
    }

    #[test]
    fn an_index_file_of_another_source_is_refused_with_its_name_and_left_out() {
        let world = World::new(mails());
        let (first, second) = (world.file(1), world.file(2));
        std::fs::remove_file(&first).unwrap();
        std::fs::copy(&second, &first).unwrap();
        // The file of `other` with the number of `cold`, as one restored from another archive.
        let index = Store::open(&first).unwrap();
        let tx = index.begin().unwrap();
        tx.set_meta("cold_no", "1").unwrap();
        tx.commit().unwrap();
        drop(index);

        let request = json!({"query": "견적서", "source": "cold"});
        let error = world.ask(&Allow::All, Tool::Search, request).unwrap_err();
        let QueryError::Archive(detail) = &error else {
            panic!("{error:?}")
        };
        let detail = detail.to_string();
        assert!(
            detail.contains(&first.display().to_string()) && detail.contains("\"other\""),
            "{detail}"
        );
        assert_eq!(
            world.all(Tool::Search, json!({"query": "견적서"}))["cold"],
            json!([{"source": "other", "up_to": 2}])
        );
        let answer = world.all(Tool::Sources, json!({}));
        assert_eq!(answer["sources"][0]["name"], "cold");
        assert_eq!(answer["sources"][0]["items"], 0);
    }

    #[test]
    fn an_index_file_that_cannot_be_read_is_reported_and_the_answer_goes_on_without_it() {
        let world = World::new(mails());
        let path = world.file(1);
        // As a file whose migration failed.
        rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 1)
            .unwrap();
        let failure = Store::open_read(&path).err().unwrap().to_string();
        assert!(failure.contains(&path.display().to_string()), "{failure}");
        let reported = || std::mem::take(&mut *world.reported.borrow_mut());

        let found = world.all(Tool::Search, json!({"query": "견적서"}));
        assert_eq!(found["cold"], json!([{"source": "other", "up_to": 2}]));
        assert_eq!(reported(), [(1, failure.clone())]);
        let listed = world.all(Tool::Sources, json!({}));
        assert_eq!(
            (
                &listed["sources"][0]["name"],
                &listed["sources"][0]["items"]
            ),
            (&json!("cold"), &json!(0))
        );
        assert_eq!(reported(), [(1, failure.clone())]);
        let unknown = world.ask(&Allow::All, Tool::Search, json!({"sender": "없는사람"}));
        assert!(
            matches!(unknown, Err(QueryError::NotFound(_))),
            "{unknown:?}"
        );
        assert_eq!(reported(), [(1, failure)], "the senders of a search");

        std::fs::remove_file(&path).unwrap();
        world.all(Tool::Search, json!({"query": "견적서"}));
        world.all(Tool::Sources, json!({}));
        assert_eq!(reported(), [], "a missing file is no failure");
    }

    #[test]
    fn sources_lists_a_cold_source_with_what_its_index_holds() {
        let world = World::new(mails());
        let answer = world.all(Tool::Sources, json!({}));
        let sources = answer["sources"].as_array().unwrap();
        let named = |name: &str| sources.iter().find(|s| s["name"] == name).unwrap().clone();
        let (cold, mut hot) = (named("cold"), named("hot"));
        assert_eq!(hot.get("cold"), None);
        hot["name"] = json!("cold");
        hot["cold"] = json!(true);
        assert_eq!(cold, hot);
        std::fs::remove_file(world.file(1)).unwrap();
        let answer = world.all(Tool::Sources, json!({}));
        assert_eq!(answer["sources"][0]["items"], 0, "its file is gone");
        assert!(!world.file(1).exists());
    }
}

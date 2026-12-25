//! The daemon's semantic search (`docs/design/embedding.md`, "Availability" and "Vector index"): the
//! query vectors of recent searches, the vector index while searches use it, and the check that the
//! model is still the one the vectors came from.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::vector::VectorIndex;
use crate::embed::{Deadline, Embedder, cosine};
use crate::pipeline::embed::{SAME_MODEL, meta_key};
use crate::query::SemanticSource;
use crate::store::Store;

/// Query vectors kept; an agent searches for the same query several times.
const CACHED_QUERIES: usize = 256;

/// Query vectors by model and query, and the order they came in.
type QueryCache = (
    HashMap<(String, String), Vec<f32>>,
    VecDeque<(String, String)>,
);

/// What the check after startup found: None before it ran, then the reason when the model changed.
/// `generation` counts the `forget_check` calls, so that a check that started before one is not kept.
#[derive(Default)]
struct Checked {
    generation: u64,
    result: Option<Option<String>>,
}

/// Why the last semantic search answered with keyword results only, and whether `daemon.log` has it.
#[derive(Default)]
struct Fallback {
    reason: Option<String>,
    logged: bool,
}

struct Loaded {
    index: Arc<VectorIndex>,
    used: Instant,
}

/// The index while searches use it. `generation` counts the `drop_index` calls, so that an index a
/// search loads from a snapshot older than one is not kept.
#[derive(Default)]
struct Held {
    generation: u64,
    loaded: Option<Loaded>,
}

pub struct SemanticService {
    embedder: Embedder,
    index: Mutex<Held>,
    queries: Mutex<QueryCache>,
    /// Held only to read or write the result, never during a request.
    checked: Mutex<Checked>,
    fallback: Mutex<Fallback>,
}

impl SemanticService {
    pub fn new(embedder: Embedder) -> SemanticService {
        SemanticService {
            embedder,
            index: Mutex::new(Held::default()),
            queries: Mutex::new((HashMap::new(), VecDeque::new())),
            checked: Mutex::new(Checked::default()),
            fallback: Mutex::new(Fallback::default()),
        }
    }

    /// Forgets the index, after the embed stage changed the vectors.
    pub fn drop_index(&self) {
        let mut held = self.index.lock().expect("the index lock is not poisoned");
        held.generation += 1;
        held.loaded = None;
    }

    /// The semantic search of one request. Made before the request opens its read transaction: an
    /// index it loads after a `drop_index` may hold the vectors from before, and is not kept.
    pub fn searching(&self) -> Searching<'_> {
        Searching {
            service: self,
            generation: self
                .index
                .lock()
                .expect("the index lock is not poisoned")
                .generation,
        }
    }

    /// Forgets the index when no semantic search used it for `idle` until `now`. Returns whether it did.
    /// Never waits, as the daemon calls it on its runtime thread: while the index lock is taken, a
    /// search uses or loads the index, or `drop_index` forgets it, and this forgets nothing.
    pub fn drop_if_idle(&self, now: Instant, idle: Duration) -> bool {
        let mut held = match self.index.try_lock() {
            Ok(held) => held,
            Err(std::sync::TryLockError::WouldBlock) => return false,
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("the index lock is not poisoned"),
        };
        if held
            .loaded
            .as_ref()
            .is_some_and(|loaded| now.duration_since(loaded.used) >= idle)
        {
            held.loaded = None;
            return true;
        }
        false
    }

    /// Makes the next semantic search check the model again: the embed stage may have rebuilt the
    /// vectors or found the model back.
    pub fn forget_check(&self) {
        let mut checked = self.checked.lock().expect("the check lock is not poisoned");
        checked.generation += 1;
        checked.result = None;
    }

    /// What the check after startup found, without checking: for `status`.
    pub fn known_problem(&self) -> Option<String> {
        self.checked
            .lock()
            .expect("the check lock is not poisoned")
            .result
            .clone()
            .flatten()
    }

    /// Why the last semantic search answered with keyword results only, if it did: for `status`.
    pub fn last_fallback(&self) -> Option<String> {
        self.fallback
            .lock()
            .expect("the fallback lock is not poisoned")
            .reason
            .clone()
    }

    /// The reason of the last fallback when `daemon.log` does not have it yet, which it then has. A
    /// reason that repeats from search to search is given once, until another reason or a search that
    /// ranked by meaning comes between.
    pub fn unlogged_fallback(&self) -> Option<String> {
        let mut fallback = self
            .fallback
            .lock()
            .expect("the fallback lock is not poisoned");
        if fallback.logged {
            return None;
        }
        fallback.logged = true;
        fallback.reason.clone()
    }

    fn record(&self, failure: Option<&str>) {
        let mut fallback = self
            .fallback
            .lock()
            .expect("the fallback lock is not poisoned");
        if fallback.reason.as_deref() != failure {
            fallback.reason = failure.map(str::to_string);
            fallback.logged = false;
        }
    }

    pub fn holds_index(&self) -> bool {
        self.index
            .lock()
            .expect("the index lock is not poisoned")
            .loaded
            .is_some()
    }

    /// Why semantic search cannot run with the stored vectors of `model_id`, if it cannot: the embed
    /// stage marked the model as changed, or the check after startup found it changed (R30). A check
    /// it makes spends `deadline`.
    pub fn problem(
        &self,
        store: &Store,
        model_id: &str,
        deadline: &Deadline,
    ) -> Result<Option<String>, String> {
        if let Some(reason) = store
            .meta(&meta_key("changed", model_id))
            .map_err(|e| e.to_string())?
        {
            return Ok(Some(reason));
        }
        let generation = {
            let checked = self.checked.lock().expect("the check lock is not poisoned");
            if let Some(result) = &checked.result {
                return Ok(result.clone());
            }
            checked.generation
        };
        let Some(stored) = store
            .meta(&meta_key("canaries", model_id))
            .map_err(|e| e.to_string())?
            .and_then(|text| serde_json::from_str::<Vec<Vec<f32>>>(&text).ok())
        else {
            return Ok(None);
        };
        let texts: Vec<&str> = crate::pipeline::embed::CANARIES.to_vec();
        // Unanswered, the check is tried again on the next search.
        let now = self
            .embedder
            .embed_docs_once(&texts, deadline)
            .map_err(|e| e.to_string())?;
        // A vector of another dimension is another model's, whatever the dimensions both have give.
        let result = match stored
            .iter()
            .zip(&now)
            .map(|(a, b)| (a.len(), b.len()))
            .find(|(was, is)| was != is)
        {
            Some((was, is)) => Some(format!(
                "the model behind {model_id} changed: the endpoint answers with {is} dimensions instead of {was}; run `msgarc run embed --reembed`"
            )),
            None => {
                let lowest = stored
                    .iter()
                    .zip(&now)
                    .map(|(a, b)| cosine(a, b))
                    .fold(f32::MAX, f32::min);
                (lowest < SAME_MODEL).then(|| {
                    format!(
                        "the model behind {model_id} changed: fixed sentences match their stored vectors with cosine {lowest:.3}; run `msgarc run embed --reembed`"
                    )
                })
            }
        };
        let mut checked = self.checked.lock().expect("the check lock is not poisoned");
        if checked.generation == generation {
            checked.result = Some(result.clone());
        }
        Ok(result)
    }

    fn query_vector(
        &self,
        model_id: &str,
        query: &str,
        deadline: &Deadline,
    ) -> Result<Vec<f32>, String> {
        let key = (model_id.to_string(), query.to_string());
        if let Some(vector) = self
            .queries
            .lock()
            .expect("the cache lock is not poisoned")
            .0
            .get(&key)
        {
            return Ok(vector.clone());
        }
        let vector = self
            .embedder
            .embed_query(query, deadline)
            .map_err(|e| e.to_string())?;
        let mut cache = self.queries.lock().expect("the cache lock is not poisoned");
        let (map, order) = &mut *cache;
        if map.insert(key.clone(), vector.clone()).is_none() {
            order.push_back(key);
        }
        while order.len() > CACHED_QUERIES {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
        Ok(vector)
    }

    /// Loads under the lock, so that searches arriving during a load wait for it instead of each
    /// loading a copy, and `drop_index` cannot be overtaken by a load of the old vectors. A search
    /// made at another `generation` than the current one gets the index it loads without keeping it.
    fn index(
        &self,
        store: &Store,
        model_id: &str,
        generation: u64,
    ) -> Result<Arc<VectorIndex>, String> {
        let mut held = self.index.lock().expect("the index lock is not poisoned");
        match held.loaded.as_mut() {
            Some(loaded) if loaded.index.model_id == model_id => {
                loaded.used = Instant::now();
                Ok(loaded.index.clone())
            }
            _ => {
                let loaded =
                    Arc::new(VectorIndex::load(store, model_id).map_err(|e| e.to_string())?);
                if held.generation == generation {
                    held.loaded = Some(Loaded {
                        index: loaded.clone(),
                        used: Instant::now(),
                    });
                }
                Ok(loaded)
            }
        }
    }

    fn prepare(
        &self,
        store: &Store,
        query: &str,
        generation: u64,
    ) -> Result<(Vec<f32>, Arc<VectorIndex>), String> {
        let model_id = store
            .meta("embed.model_id")
            .map_err(|e| e.to_string())?
            .ok_or("the embed stage has not run yet")?;
        // The model check and the query share one query timeout.
        let deadline = self.embedder.deadline();
        if let Some(reason) = self.problem(store, &model_id, &deadline)? {
            return Err(reason);
        }
        let vector = self.query_vector(&model_id, query, &deadline)?;
        let index = self.index(store, &model_id, generation)?;
        // Vectors of different dimensions are never compared: the search would find nothing.
        if index.dim() > 0 && vector.len() != index.dim() {
            return Err(format!(
                "the query vector has {} dimensions but the vectors of {model_id} have {}",
                vector.len(),
                index.dim()
            ));
        }
        Ok((vector, index))
    }
}

/// The semantic search of one request, from [`SemanticService::searching`].
pub struct Searching<'a> {
    service: &'a SemanticService,
    /// The `drop_index` calls before the request.
    generation: u64,
}

impl SemanticSource for Searching<'_> {
    fn prepare(&self, store: &Store, query: &str) -> Result<(Vec<f32>, Arc<VectorIndex>), String> {
        self.service.prepare(store, query, self.generation)
    }

    fn report(&self, failure: Option<&str>) {
        self.service.record(failure);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::tests::{Truncating, config};

    #[test]
    fn an_index_unused_for_the_idle_time_is_dropped() {
        let embedder = Embedder::new(
            Box::new(Truncating {
                limit: usize::MAX,
                reject: false,
                calls: Mutex::new(0),
            }),
            &config("http://127.0.0.1:1/v1"),
        );
        let service = SemanticService::new(embedder);
        let store = Store::open_in_memory().unwrap();
        service.index(&store, "m", 0).unwrap();
        let used = service.index.lock().unwrap().loaded.as_ref().unwrap().used;
        let idle = Duration::from_secs(600);
        assert!(!service.drop_if_idle(used + Duration::from_secs(599), idle));
        assert!(service.holds_index());
        assert!(service.drop_if_idle(used + idle, idle));
        assert!(!service.holds_index(), "the memory is released");
        service.index(&store, "m", 0).unwrap();
        service.drop_index();
        assert!(!service.holds_index());
    }

    #[test]
    fn the_idle_check_does_not_wait_for_a_search_that_holds_the_index() {
        let embedder = Embedder::new(
            Box::new(Truncating {
                limit: usize::MAX,
                reject: false,
                calls: Mutex::new(0),
            }),
            &config("http://127.0.0.1:1/v1"),
        );
        let service = SemanticService::new(embedder);
        let store = Store::open_in_memory().unwrap();
        service.index(&store, "m", 0).unwrap();
        let used = service.index.lock().unwrap().loaded.as_ref().unwrap().used;
        let idle = Duration::from_secs(600);

        // As a search that loads the index holds the lock.
        let loading = service.index.lock().unwrap();
        let (sender, checked) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let service = &service;
            scope.spawn(move || sender.send(service.drop_if_idle(used + idle, idle)));
            let answer = checked.recv_timeout(Duration::from_secs(60));
            drop(loading);
            assert_eq!(answer, Ok(false), "the check passed over the held index");
        });
        assert!(service.holds_index());
        assert!(
            service.drop_if_idle(used + idle, idle),
            "the next check drops it"
        );
    }

    #[test]
    fn a_query_vector_of_another_dimension_than_the_index_is_no_semantic_answer() {
        let (store, _) = crate::search::vector::tests::archive(3, 32, false);
        let tx = store.begin().unwrap();
        tx.set_meta("embed.model_id", "m").unwrap();
        tx.commit().unwrap();
        let mut cut = config("http://127.0.0.1:1/v1");
        cut.dim = 8;
        let service = SemanticService::new(Embedder::new(
            Box::new(Truncating {
                limit: usize::MAX,
                reject: false,
                calls: Mutex::new(0),
            }),
            &cut,
        ));
        let error = service.searching().prepare(&store, "회의").err();
        assert!(
            error
                .as_deref()
                .is_some_and(|why| why.contains("8 dimensions") && why.contains("32")),
            "{error:?}"
        );
    }

    /// An endpoint that records, at each request, whether `status` could read the check result.
    struct Watching {
        service: std::sync::OnceLock<std::sync::Weak<SemanticService>>,
        readable: Mutex<Vec<bool>>,
        /// Whether each request ends with an embed job's `forget_check`.
        forget: bool,
    }
    impl crate::embed::Endpoint for Arc<Watching> {
        fn post(
            &self,
            inputs: &[String],
            _: Duration,
        ) -> Result<Vec<Vec<f32>>, crate::embed::EmbedError> {
            let service = self.service.get().unwrap().upgrade().unwrap();
            self.readable
                .lock()
                .unwrap()
                .push(service.checked.try_lock().is_ok());
            if self.forget {
                service.forget_check();
            }
            Ok(inputs
                .iter()
                .map(|text| crate::embed::tests::hashed(text))
                .collect())
        }
    }

    fn watched(forget: bool) -> (Arc<Watching>, Arc<SemanticService>, Store) {
        let watching = Arc::new(Watching {
            service: std::sync::OnceLock::new(),
            readable: Mutex::new(Vec::new()),
            forget,
        });
        let service = Arc::new(SemanticService::new(Embedder::new(
            Box::new(watching.clone()),
            &config("http://127.0.0.1:1/v1"),
        )));
        watching.service.set(Arc::downgrade(&service)).unwrap();
        let store = Store::open_in_memory().unwrap();
        let tx = store.begin().unwrap();
        tx.set_meta(&meta_key("canaries", "m"), "[[1.0]]").unwrap();
        tx.commit().unwrap();
        (watching, service, store)
    }

    #[test]
    fn the_model_check_holds_no_lock_while_it_waits_for_the_endpoint() {
        let (watching, service, store) = watched(false);
        assert!(
            service
                .problem(&store, "m", &service.embedder.deadline())
                .unwrap()
                .is_some()
        );
        assert_eq!(*watching.readable.lock().unwrap(), [true]);
        assert!(service.known_problem().is_some());
        service
            .problem(&store, "m", &service.embedder.deadline())
            .unwrap();
        assert_eq!(
            watching.readable.lock().unwrap().len(),
            1,
            "the result is kept"
        );
    }

    #[test]
    fn a_check_that_an_embed_job_overtook_is_not_kept() {
        let (watching, service, store) = watched(true);
        assert!(
            service
                .problem(&store, "m", &service.embedder.deadline())
                .unwrap()
                .is_some()
        );
        assert_eq!(service.known_problem(), None);
        service
            .problem(&store, "m", &service.embedder.deadline())
            .unwrap();
        assert_eq!(
            watching.readable.lock().unwrap().len(),
            2,
            "the next search checks again"
        );
    }

    #[test]
    fn stored_fixed_sentences_of_another_dimension_are_a_changed_model() {
        let service = SemanticService::new(Embedder::new(
            Box::new(Truncating {
                limit: usize::MAX,
                reject: false,
                calls: Mutex::new(0),
            }),
            &config("http://127.0.0.1:1/v1"),
        ));
        let now = service
            .embedder
            .embed_docs_once(
                &crate::pipeline::embed::CANARIES,
                &service.embedder.deadline(),
            )
            .unwrap();
        let store = Store::open_in_memory().unwrap();
        let check = |stored: &[Vec<f32>]| {
            let tx = store.begin().unwrap();
            tx.set_meta(
                &meta_key("canaries", "m"),
                &serde_json::to_string(stored).unwrap(),
            )
            .unwrap();
            tx.commit().unwrap();
            service.forget_check();
            service
                .problem(&store, "m", &service.embedder.deadline())
                .unwrap()
        };
        assert_eq!(check(&now), None);
        // 16 more dimensions of 0: the dimensions both have match exactly.
        let longer: Vec<Vec<f32>> = now
            .iter()
            .map(|vector| {
                let mut longer = vector.clone();
                longer.resize(vector.len() + 16, 0.0);
                longer
            })
            .collect();
        let problem = check(&longer);
        assert!(
            problem
                .as_deref()
                .is_some_and(|why| why.contains("32 dimensions instead of 48")),
            "{problem:?}"
        );
    }

    #[test]
    fn a_fallback_is_shown_until_a_search_ranks_by_meaning_and_logged_once_in_a_row() {
        let (_, service, _) = watched(false);
        let searching = service.searching();
        searching.report(Some("refused (401)"));
        assert_eq!(service.last_fallback().as_deref(), Some("refused (401)"));
        assert_eq!(
            service.unlogged_fallback().as_deref(),
            Some("refused (401)")
        );
        searching.report(Some("refused (401)"));
        assert_eq!(service.last_fallback().as_deref(), Some("refused (401)"));
        assert_eq!(service.unlogged_fallback(), None, "the same reason again");
        searching.report(Some("no answer"));
        assert_eq!(service.unlogged_fallback().as_deref(), Some("no answer"));
        searching.report(None);
        assert_eq!(service.last_fallback(), None);
        assert_eq!(service.unlogged_fallback(), None);
        searching.report(Some("no answer"));
        assert_eq!(
            service.unlogged_fallback().as_deref(),
            Some("no answer"),
            "after a search that ranked by meaning"
        );
    }

    /// An endpoint whose first request, the model check, takes `check` on `clock`. Records the
    /// timeout of each request.
    struct Slow {
        clock: Arc<crate::clock::ManualClock>,
        check: Duration,
        timeouts: Mutex<Vec<Duration>>,
    }
    impl crate::embed::Endpoint for Arc<Slow> {
        fn post(
            &self,
            inputs: &[String],
            timeout: Duration,
        ) -> Result<Vec<Vec<f32>>, crate::embed::EmbedError> {
            let mut timeouts = self.timeouts.lock().unwrap();
            timeouts.push(timeout);
            if timeouts.len() == 1 {
                let now = jiff::Timestamp::from_millisecond(crate::clock::Clock::now_ms(
                    self.clock.as_ref(),
                ))
                .unwrap();
                self.clock.set(now + self.check);
            }
            Ok(inputs
                .iter()
                .map(|text| crate::embed::tests::hashed(text))
                .collect())
        }
    }

    /// The timeouts of the requests of a first search, whose model check takes `check` of a 3 s
    /// query timeout, and what the search came to.
    fn first_search(check: Duration) -> (Vec<Duration>, Result<(), String>) {
        let clock = Arc::new(crate::clock::ManualClock::at(
            jiff::Timestamp::from_second(1).unwrap(),
        ));
        let slow = Arc::new(Slow {
            clock: clock.clone(),
            check,
            timeouts: Mutex::new(Vec::new()),
        });
        let mut settings = config("http://127.0.0.1:1/v1");
        settings.query_timeout = Duration::from_secs(3);
        let service = SemanticService::new(
            Embedder::new(Box::new(slow.clone()), &settings).with_clock(clock),
        );
        let store = Store::open_in_memory().unwrap();
        let canaries: Vec<Vec<f32>> = crate::pipeline::embed::CANARIES
            .iter()
            .map(|text| crate::embed::tests::hashed(text))
            .collect();
        let tx = store.begin().unwrap();
        tx.set_meta("embed.model_id", "m").unwrap();
        tx.set_meta(
            &meta_key("canaries", "m"),
            &serde_json::to_string(&canaries).unwrap(),
        )
        .unwrap();
        tx.commit().unwrap();
        let outcome = service.searching().prepare(&store, "회의").map(|_| ());
        let timeouts = slow.timeouts.lock().unwrap().clone();
        (timeouts, outcome)
    }

    #[test]
    fn the_model_check_and_the_query_of_a_search_share_one_query_timeout() {
        let (timeouts, outcome) = first_search(Duration::from_millis(2_500));
        outcome.unwrap();
        assert_eq!(
            timeouts,
            [Duration::from_secs(3), Duration::from_millis(500)],
            "the query gets what the check left"
        );
        let (timeouts, outcome) = first_search(Duration::from_secs(3));
        assert_eq!(timeouts.len(), 1, "no time is left to send the query");
        let why = outcome.unwrap_err();
        assert!(why.contains("query timeout"), "{why}");
    }

    /// An endpoint during whose first request an embed job ends.
    struct Overtaking {
        service: std::sync::OnceLock<std::sync::Weak<SemanticService>>,
        ended: std::sync::atomic::AtomicBool,
    }
    impl crate::embed::Endpoint for Arc<Overtaking> {
        fn post(
            &self,
            inputs: &[String],
            _: Duration,
        ) -> Result<Vec<Vec<f32>>, crate::embed::EmbedError> {
            if !self.ended.swap(true, std::sync::atomic::Ordering::SeqCst) {
                self.service.get().unwrap().upgrade().unwrap().drop_index();
            }
            Ok(inputs
                .iter()
                .map(|text| crate::embed::tests::hashed(text))
                .collect())
        }
    }

    #[test]
    fn an_index_loaded_from_a_snapshot_from_before_an_embed_job_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let writer = Store::open(&path).unwrap();
        let source = writer.create_source("s", "chat", "fake", 0).unwrap().id;
        let tx = writer.begin().unwrap();
        tx.conn()
            .execute(
                "INSERT INTO containers (source_id, src_container_id) VALUES (?1, 'c')",
                [source],
            )
            .unwrap();
        tx.set_meta("embed.model_id", "m").unwrap();
        tx.commit().unwrap();
        // A batch of the embed stage: one chunk and its vector.
        let batch = |n: u8| {
            let hash = [n; 32];
            let blob: Vec<u8> = crate::embed::tests::hashed(&n.to_string())
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            let tx = writer.begin().unwrap();
            tx.conn()
                .execute(
                    "INSERT INTO chunks (container_id, ts_start, ts_end, part_no, text_hash, chunker_version)
                     VALUES (1, ?1, ?1, 0, ?2, 1)",
                    rusqlite::params![i64::from(n), hash.as_slice()],
                )
                .unwrap();
            tx.conn()
                .execute(
                    "INSERT INTO vecs VALUES (?1, 'm', 32, ?2)",
                    rusqlite::params![hash.as_slice(), blob],
                )
                .unwrap();
            tx.commit().unwrap();
        };
        batch(1);
        let overtaking = Arc::new(Overtaking {
            service: std::sync::OnceLock::new(),
            ended: Default::default(),
        });
        let service = Arc::new(SemanticService::new(Embedder::new(
            Box::new(overtaking.clone()),
            &config("http://127.0.0.1:1/v1"),
        )));
        overtaking.service.set(Arc::downgrade(&service)).unwrap();
        let reader = Store::open_read(&path).unwrap();

        let search = service.searching();
        let snapshot = reader.conn().unchecked_transaction().unwrap();
        // The first read takes the snapshot; the job's last batch comes after it.
        assert_eq!(reader.meta("embed.model_id").unwrap().as_deref(), Some("m"));
        batch(2);
        // The job ends while the search waits for its query vector.
        let (_, index) = search.prepare(&reader, "회의").unwrap();
        assert_eq!(index.len(), 1, "the search reads its snapshot");
        snapshot.finish().unwrap();
        assert!(
            !service.holds_index(),
            "an index from before the job is not kept"
        );
        let (_, index) = service.searching().prepare(&reader, "회의").unwrap();
        assert_eq!(
            index.len(),
            2,
            "the next search loads the vectors as they are now"
        );
        assert!(service.holds_index());
    }

    #[test]
    fn query_vectors_are_cached_up_to_their_limit() {
        let calls = Arc::new(Mutex::new(0));
        struct Counting(Arc<Mutex<usize>>);
        impl crate::embed::Endpoint for Counting {
            fn post(
                &self,
                inputs: &[String],
                _: Duration,
            ) -> Result<Vec<Vec<f32>>, crate::embed::EmbedError> {
                *self.0.lock().unwrap() += 1;
                Ok(inputs
                    .iter()
                    .map(|text| crate::embed::tests::hashed(text))
                    .collect())
            }
        }
        let service = SemanticService::new(Embedder::new(
            Box::new(Counting(calls.clone())),
            &config("http://127.0.0.1:1/v1"),
        ));
        let first = service
            .query_vector("m", "회의", &service.embedder.deadline())
            .unwrap();
        assert_eq!(
            service
                .query_vector("m", "회의", &service.embedder.deadline())
                .unwrap(),
            first
        );
        assert_eq!(*calls.lock().unwrap(), 1, "the second is from the cache");
        service
            .query_vector("other", "회의", &service.embedder.deadline())
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), 2, "another model is another space");
        for i in 0..CACHED_QUERIES {
            service
                .query_vector("m", &format!("q{i}"), &service.embedder.deadline())
                .unwrap();
        }
        assert_eq!(service.queries.lock().unwrap().0.len(), CACHED_QUERIES);
        service
            .query_vector("m", "회의", &service.embedder.deadline())
            .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            3 + CACHED_QUERIES,
            "the oldest went out"
        );
    }
}

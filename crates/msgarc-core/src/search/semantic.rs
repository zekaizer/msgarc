//! The daemon's semantic search (`docs/design/embedding.md`, "Availability" and "Vector index"): the
//! query vectors of recent searches, the vector index while searches use it, and the check that the
//! model is still the one the vectors came from.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::vector::VectorIndex;
use crate::embed::{Embedder, cosine};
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

struct Loaded {
    index: Arc<VectorIndex>,
    used: Instant,
}

pub struct SemanticService {
    embedder: Embedder,
    index: Mutex<Option<Loaded>>,
    queries: Mutex<QueryCache>,
    /// Held only to read or write the result, never during a request.
    checked: Mutex<Checked>,
}

impl SemanticService {
    pub fn new(embedder: Embedder) -> SemanticService {
        SemanticService {
            embedder,
            index: Mutex::new(None),
            queries: Mutex::new((HashMap::new(), VecDeque::new())),
            checked: Mutex::new(Checked::default()),
        }
    }

    /// Forgets the index, after the embed stage changed the vectors.
    pub fn drop_index(&self) {
        *self.index.lock().expect("the index lock is not poisoned") = None;
    }

    /// Forgets the index when no semantic search used it for `idle` until `now`. Returns whether it did.
    pub fn drop_if_idle(&self, now: Instant, idle: Duration) -> bool {
        let mut index = self.index.lock().expect("the index lock is not poisoned");
        if index
            .as_ref()
            .is_some_and(|loaded| now.duration_since(loaded.used) >= idle)
        {
            *index = None;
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

    pub fn holds_index(&self) -> bool {
        self.index
            .lock()
            .expect("the index lock is not poisoned")
            .is_some()
    }

    /// Why semantic search cannot run with the stored vectors of `model_id`, if it cannot: the embed
    /// stage marked the model as changed, or the check after startup found it changed (R30).
    pub fn problem(&self, store: &Store, model_id: &str) -> Result<Option<String>, String> {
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
            .embed_docs_once(&texts)
            .map_err(|e| e.to_string())?;
        let lowest = stored
            .iter()
            .zip(&now)
            .map(|(a, b)| cosine(a, b))
            .fold(f32::MAX, f32::min);
        let result = (lowest < SAME_MODEL).then(|| {
            format!(
                "the model behind {model_id} changed: fixed sentences match their stored vectors with cosine {lowest:.3}; run `msgarc run embed --reembed`"
            )
        });
        let mut checked = self.checked.lock().expect("the check lock is not poisoned");
        if checked.generation == generation {
            checked.result = Some(result.clone());
        }
        Ok(result)
    }

    fn query_vector(&self, model_id: &str, query: &str) -> Result<Vec<f32>, String> {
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
            .embed_query(query)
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
    /// loading a copy, and `drop_index` cannot be overtaken by a load of the old vectors.
    fn index(&self, store: &Store, model_id: &str) -> Result<Arc<VectorIndex>, String> {
        let mut index = self.index.lock().expect("the index lock is not poisoned");
        match index.as_mut() {
            Some(loaded) if loaded.index.model_id == model_id => {
                loaded.used = Instant::now();
                Ok(loaded.index.clone())
            }
            _ => {
                let loaded =
                    Arc::new(VectorIndex::load(store, model_id).map_err(|e| e.to_string())?);
                *index = Some(Loaded {
                    index: loaded.clone(),
                    used: Instant::now(),
                });
                Ok(loaded)
            }
        }
    }
}

impl SemanticSource for SemanticService {
    fn prepare(&self, store: &Store, query: &str) -> Result<(Vec<f32>, Arc<VectorIndex>), String> {
        let model_id = store
            .meta("embed.model_id")
            .map_err(|e| e.to_string())?
            .ok_or("the embed stage has not run yet")?;
        if let Some(reason) = self.problem(store, &model_id)? {
            return Err(reason);
        }
        let vector = self.query_vector(&model_id, query)?;
        let index = self.index(store, &model_id)?;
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
        service.index(&store, "m").unwrap();
        let used = service.index.lock().unwrap().as_ref().unwrap().used;
        let idle = Duration::from_secs(600);
        assert!(!service.drop_if_idle(used + Duration::from_secs(599), idle));
        assert!(service.holds_index());
        assert!(service.drop_if_idle(used + idle, idle));
        assert!(!service.holds_index(), "the memory is released");
        service.index(&store, "m").unwrap();
        service.drop_index();
        assert!(!service.holds_index());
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
        let error = service.prepare(&store, "회의").err();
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
        assert!(service.problem(&store, "m").unwrap().is_some());
        assert_eq!(*watching.readable.lock().unwrap(), [true]);
        assert!(service.known_problem().is_some());
        service.problem(&store, "m").unwrap();
        assert_eq!(
            watching.readable.lock().unwrap().len(),
            1,
            "the result is kept"
        );
    }

    #[test]
    fn a_check_that_an_embed_job_overtook_is_not_kept() {
        let (watching, service, store) = watched(true);
        assert!(service.problem(&store, "m").unwrap().is_some());
        assert_eq!(service.known_problem(), None);
        service.problem(&store, "m").unwrap();
        assert_eq!(
            watching.readable.lock().unwrap().len(),
            2,
            "the next search checks again"
        );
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
        let first = service.query_vector("m", "회의").unwrap();
        assert_eq!(service.query_vector("m", "회의").unwrap(), first);
        assert_eq!(*calls.lock().unwrap(), 1, "the second is from the cache");
        service.query_vector("other", "회의").unwrap();
        assert_eq!(*calls.lock().unwrap(), 2, "another model is another space");
        for i in 0..CACHED_QUERIES {
            service.query_vector("m", &format!("q{i}")).unwrap();
        }
        assert_eq!(service.queries.lock().unwrap().0.len(), CACHED_QUERIES);
        service.query_vector("m", "회의").unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            3 + CACHED_QUERIES,
            "the oldest went out"
        );
    }
}

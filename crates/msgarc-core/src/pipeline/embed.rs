//! The embed stage (`docs/design/embedding.md`, "Embed stage behavior"): checks the model and its
//! input length, chunks what ingest changed, and embeds the chunks that have no vector yet, the most
//! recent first, one transaction per batch.

use std::collections::HashSet;

use jiff::tz::TimeZone;
use rusqlite::params;

use super::chunk;
use super::{Job, Progress};
use crate::clock::Clock;
use crate::config::Config;
use crate::embed::{EmbedError, Embedder, cosine, measure_input_chars};
use crate::query::{Allow, allowed};
use crate::store::{JobStatus, Stage, Store};
use crate::{Error, Result};

/// Fixed sentences whose vectors tell whether the model behind the name is still the same (R30).
pub const CANARIES: [&str; 3] = [
    "오늘 회의는 3시에 시작합니다",
    "The quick brown fox jumps over the lazy dog.",
    "주말에 가족과 저녁을 먹었다",
];
/// Below this cosine between a canary's stored and current vector, the model changed.
pub const SAME_MODEL: f32 = 0.99;
/// The characters a chunk's header may add to `chunk.max_chars`.
pub const HEADER_ALLOWANCE: usize = 200;
/// The longest input the stage measures.
pub const PROBE_UPPER: usize = 16_384;
/// The `meta` key of the `embed.dim` setting that `embed.model_id` was made with.
pub const DIM_SETTING: &str = "embed.dim_setting";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbedOptions {
    /// Delete the vectors of the current model and embed everything again.
    pub reembed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbedReport {
    pub embedded: i64,
    /// Chunks the endpoint refused with a 4xx; they are tried again on the next run.
    pub skipped: i64,
    /// Chunks still without a vector when the stage ended.
    pub remaining: i64,
    /// The stage stopped at `max_runtime_minutes`.
    pub limited: bool,
}

pub fn meta_key(kind: &str, model_id: &str) -> String {
    format!("embed.{kind}:{model_id}")
}

/// The vectors of a stored canary set, from its JSON in `meta`.
fn canaries(text: &str) -> Option<Vec<Vec<f32>>> {
    serde_json::from_str(text).ok()
}

/// Runs the embed stage and records it in `job_runs`. `tz` dates the chunk headers.
pub fn embed(
    store: &Store,
    config: &Config,
    embedder: &Embedder,
    clock: &dyn Clock,
    tz: &TimeZone,
    options: EmbedOptions,
    job: &Job<'_>,
) -> Result<EmbedReport> {
    let id = store.start_job(Stage::Embed, None, job.trigger, clock.now_ms())?;
    let mut report = EmbedReport::default();
    let outcome = run(
        store,
        config,
        embedder,
        clock,
        tz,
        options,
        job,
        &mut report,
    );
    let status = match &outcome {
        Ok(()) => JobStatus::Ok,
        Err(Error::Cancelled) => JobStatus::Cancelled,
        Err(_) => JobStatus::Failed,
    };
    let error = outcome.as_ref().err().map(|error| error.to_string());
    store.finish_job(
        id,
        status,
        report.embedded,
        0,
        error.as_deref(),
        clock.now_ms(),
    )?;
    outcome.map(|()| report)
}

fn endpoint(error: EmbedError) -> Error {
    Error::Embed(error.to_string())
}

#[allow(clippy::too_many_arguments)]
fn run(
    store: &Store,
    config: &Config,
    embedder: &Embedder,
    clock: &dyn Clock,
    tz: &TimeZone,
    options: EmbedOptions,
    job: &Job<'_>,
    report: &mut EmbedReport,
) -> Result<()> {
    let settings = config
        .embed
        .as_ref()
        .expect("the caller runs the stage only with embedding on");
    let started = clock.now_ms();
    // The canaries' answer also gives the dimension that `model_id` needs.
    let now: Vec<Vec<f32>> = embedder.embed_docs(&CANARIES).map_err(endpoint)?;
    let model_id = embedder.model_id().map_err(endpoint)?;
    // With `dim = 0` the endpoint decides the dimension: another one under the same name and
    // prefixes is another model (R30). Archives from before the setting was kept count as `dim = 0`.
    if !options.reembed
        && settings.dim == 0
        && let Some(stored) = store.meta("embed.model_id")?
        && stored != model_id
        && let Some(was) = embedder.dim_in(&stored)
        && store
            .meta(DIM_SETTING)?
            .is_none_or(|setting| setting == "0")
    {
        let reason = format!(
            "the model behind {stored} changed: the endpoint answers with {} dimensions instead of {was}; run `msgarc run embed --reembed`",
            embedder.dim().map_err(endpoint)?
        );
        let tx = store.begin()?;
        tx.set_meta(&meta_key("changed", &stored), &reason)?;
        tx.commit()?;
        return Err(Error::Embed(reason));
    }
    let tx = store.begin()?;
    tx.set_meta("embed.model_id", &model_id)?;
    tx.set_meta(DIM_SETTING, &settings.dim.to_string())?;
    if options.reembed {
        tx.conn()
            .execute("DELETE FROM vecs WHERE model_id = ?1", [&model_id])?;
        tx.conn().execute(
            "DELETE FROM meta WHERE key IN (?1, ?2, ?3)",
            [
                meta_key("canaries", &model_id),
                meta_key("changed", &model_id),
                meta_key("input_chars", &model_id),
            ],
        )?;
    }
    tx.commit()?;

    // 1. The model behind the name is the one the stored vectors came from (R30).
    match store
        .meta(&meta_key("canaries", &model_id))?
        .as_deref()
        .and_then(canaries)
    {
        Some(stored) => {
            let lowest = stored
                .iter()
                .zip(&now)
                .map(|(a, b)| cosine(a, b))
                .fold(f32::MAX, f32::min);
            if lowest < SAME_MODEL {
                let reason = format!(
                    "the model behind {model_id} changed: fixed sentences match their stored vectors with cosine {lowest:.3}; run `msgarc run embed --reembed`"
                );
                let tx = store.begin()?;
                tx.set_meta(&meta_key("changed", &model_id), &reason)?;
                tx.commit()?;
                return Err(Error::Embed(reason));
            }
            // The model behind the name is the stored one again.
            store.conn().execute(
                "DELETE FROM meta WHERE key = ?1",
                [meta_key("changed", &model_id)],
            )?;
        }
        None => {
            let tx = store.begin()?;
            tx.set_meta(
                &meta_key("canaries", &model_id),
                &serde_json::to_string(&now).expect("floats serialize"),
            )?;
            tx.commit()?;
        }
    }

    // 2. A chunk fits the input the endpoint reads (R32); measured once per model.
    let readable = match store
        .meta(&meta_key("input_chars", &model_id))?
        .and_then(|text| text.parse().ok())
    {
        Some(chars) => chars,
        None => {
            let chars =
                measure_input_chars(embedder, PROBE_UPPER, settings.timeout).map_err(endpoint)?;
            let tx = store.begin()?;
            tx.set_meta(&meta_key("input_chars", &model_id), &chars.to_string())?;
            tx.commit()?;
            chars
        }
    };
    // The document prefix goes in front of every chunk.
    let needed = config.chunk.max_chars + HEADER_ALLOWANCE + settings.doc_prefix.chars().count();
    if needed > readable {
        return Err(Error::Embed(format!(
            "chunk.max_chars {} and {HEADER_ALLOWANCE} characters of header need {needed}, but the endpoint reads {readable}; lower chunk.max_chars",
            config.chunk.max_chars
        )));
    }

    // 3. Chunk again what ingest marked.
    chunk::rechunk(store, &config.chunk, tz, &|| job.cancelled())?;
    job.check()?;

    // 4. The chunks that may be sent and have no vector of this model, the most recent first.
    let pending = pending(store, config, &model_id)?;
    // The models marked changed, such as the one before a change of dimension: their vectors and
    // marks go in the transaction of the first new vectors.
    let mut changed: Vec<String> = store
        .conn()
        .prepare("SELECT substr(key, length(?1) + 1) FROM meta WHERE key GLOB ?1 || '*'")?
        .query_map([meta_key("changed", "")], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    report.remaining = pending.len() as i64;
    let mut remaining = pending.as_slice();
    let mut batch_size = settings.batch_size;
    while !remaining.is_empty() {
        job.check()?;
        if settings
            .max_runtime
            .is_some_and(|limit| clock.now_ms() - started >= limit.as_millis() as i64)
        {
            report.limited = true;
            break;
        }
        let take = batch_size.min(remaining.len());
        let (batch, rest) = remaining.split_at(take);
        let mut texts = Vec::with_capacity(batch.len());
        let mut chunks = Vec::with_capacity(batch.len());
        let mut built = chunk::Texts::default();
        for (chunk_id, hash) in batch {
            match built.text(store, *chunk_id, &config.chunk, tz, hash)? {
                Some(text) => {
                    texts.push(text);
                    chunks.push(*hash);
                }
                // Its items no longer give this chunk: chunk its container again on the next run. A
                // chunk that is gone marks nothing.
                None => {
                    store.conn().execute(
                        "UPDATE containers SET dirty_from_ms = min(coalesce(dirty_from_ms, k.ts_start), k.ts_start)
                         FROM chunks k WHERE k.id = ?1 AND containers.id = k.container_id",
                        [chunk_id],
                    )?;
                }
            }
        }
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        if refs.is_empty() {
            remaining = rest;
            continue;
        }
        let vectors: Vec<Option<Vec<f32>>> = match embedder.embed_docs(&refs) {
            Ok(vectors) => vectors.into_iter().map(Some).collect(),
            Err(EmbedError::TooLarge { .. }) if batch_size > 1 && refs.len() > 1 => {
                // For the rest of this run.
                batch_size = (batch_size / 2).max(1);
                continue;
            }
            // A failure that may be one chunk's: try them one by one.
            Err(_) => isolate(embedder, &refs)?,
        };
        let tx = store.begin()?;
        if vectors.iter().any(Option::is_some) {
            for model in changed.drain(..) {
                tx.conn()
                    .execute("DELETE FROM vecs WHERE model_id = ?1", [&model])?;
                tx.conn().execute(
                    "DELETE FROM meta WHERE key = ?1",
                    [meta_key("changed", &model)],
                )?;
            }
        }
        for (hash, vector) in chunks.iter().zip(&vectors) {
            match vector {
                Some(vector) => {
                    let blob: Vec<u8> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
                    tx.conn().execute(
                        "INSERT OR REPLACE INTO vecs (text_hash, model_id, dim, vec) VALUES (?1, ?2, ?3, ?4)",
                        params![hash.as_slice(), model_id, vector.len() as i64, blob],
                    )?;
                    report.embedded += 1;
                }
                None => report.skipped += 1,
            }
        }
        tx.commit()?;
        report.remaining -= chunks.len() as i64;
        remaining = rest;
        (job.progress)(Progress::Embed {
            done: report.embedded + report.skipped,
            total: pending.len() as i64,
        });
    }
    report.remaining += report.skipped;

    // 5. Vectors that no chunk refers to any more.
    if remaining.is_empty() {
        store.conn().execute(
            "DELETE FROM vecs WHERE text_hash NOT IN (SELECT text_hash FROM chunks)",
            [],
        )?;
    }
    Ok(())
}

/// The vectors of `texts` asked one at a time; None for a text the endpoint fails on while it still
/// answers the first canary, so that one chunk cannot hold up the rest. An endpoint that answers
/// nothing ends the stage.
fn isolate(embedder: &Embedder, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>> {
    let mut healthy: Option<bool> = None;
    texts
        .iter()
        .map(|text| match embedder.embed_docs(&[text]) {
            Ok(mut vector) => Ok(vector.pop()),
            Err(
                EmbedError::Rejected { .. } | EmbedError::TooLarge { .. } | EmbedError::Invalid(_),
            ) => Ok(None),
            Err(error) => {
                let up =
                    *healthy.get_or_insert_with(|| embedder.embed_docs(&CANARIES[..1]).is_ok());
                if up { Ok(None) } else { Err(endpoint(error)) }
            }
        })
        .collect()
}

/// The chunks whose items may all be sent to the endpoint (R29) and whose text has no vector of
/// `model_id`, one per text, the most recent first.
pub fn pending(store: &Store, config: &Config, model_id: &str) -> Result<Vec<(i64, [u8; 32])>> {
    let allow = Allow::of_restrictions(
        config
            .embed
            .as_ref()
            .map_or(&[][..], |embed| &embed.clearances),
    );
    let (deny, sources) = allowed(store, &config.sources, &allow)?;
    let mut statement = store.conn().prepare(
        "SELECT k.id, k.text_hash FROM chunks k JOIN containers c ON c.id = k.container_id
         WHERE c.source_id IN (SELECT value FROM json_each(?1))
           AND NOT EXISTS (SELECT 1 FROM vecs v WHERE v.text_hash = k.text_hash AND v.model_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM chunk_items ci JOIN items i ON i.id = ci.item_id
                           WHERE ci.chunk_id = k.id AND (i.restriction_mask & ?3) != 0)
         ORDER BY k.ts_end DESC, k.id DESC",
    )?;
    let sources = serde_json::to_string(&sources).expect("integers serialize");
    let rows = statement.query_map(params![sources, model_id, deny], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let (id, hash) = row?;
        let Ok(hash) = <[u8; 32]>::try_from(hash) else {
            continue;
        };
        if seen.insert(hash) {
            out.push((id, hash));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::config::tests::source as source_config;
    use crate::config::{ChunkConfig, EmbedConfig};
    use crate::embed::tests::{config as embed_config, hashed};
    use crate::embed::{EmbedError, Endpoint};
    use crate::store::NewItem;

    const KST: TimeZone = TimeZone::fixed(jiff::tz::offset(9));
    /// 2026-11-27T00:00:00+09:00.
    const DAY: i64 = 1_795_705_200_000;
    const HOUR: i64 = 3_600_000;

    /// What the fake endpoint saw and how it behaves.
    #[derive(Default)]
    struct Behaviour {
        requests: Mutex<Vec<Vec<String>>>,
        /// Another model under the same name: every vector is different.
        swapped: AtomicBool,
        /// The dimension of every vector; 0 keeps the 32 of `hashed`.
        width: AtomicUsize,
        /// Inputs longer than this are cut (or refused with `refuse_long`).
        limit: AtomicUsize,
        refuse_long: AtomicBool,
        /// Requests after this many fail as unreachable; 0 means never.
        down_after: AtomicUsize,
        /// Batches larger than this are too large; 0 means any size.
        max_batch: AtomicUsize,
        /// Milliseconds the clock moves on with every request.
        tick_ms: AtomicI64,
        now: AtomicI64,
    }

    struct Fake(Arc<Behaviour>);

    impl Endpoint for Fake {
        fn post(
            &self,
            inputs: &[String],
            _timeout: Duration,
        ) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
            let b = &self.0;
            let mut requests = b.requests.lock().unwrap();
            requests.push(inputs.to_vec());
            b.now
                .fetch_add(b.tick_ms.load(Ordering::SeqCst), Ordering::SeqCst);
            let down = b.down_after.load(Ordering::SeqCst);
            if down > 0 && requests.len() > down {
                return Err(EmbedError::Unreachable("down".into()));
            }
            let max = b.max_batch.load(Ordering::SeqCst);
            if max > 0 && inputs.len() > max {
                return Err(EmbedError::TooLarge {
                    status: 413,
                    length: 0,
                });
            }
            if inputs.iter().any(|input| input.contains("REFUSE")) {
                return Err(EmbedError::Rejected {
                    status: 422,
                    length: 2,
                });
            }
            // Input-specific failures: a 500 for one text, a zero vector for another.
            if inputs.iter().any(|input| input.contains("BOOM")) {
                return Err(EmbedError::Server {
                    status: 500,
                    length: 4,
                });
            }
            if inputs.iter().any(|input| input.contains("ZERO")) {
                return Ok(inputs.iter().map(|_| vec![0.0; 32]).collect());
            }
            let limit = b.limit.load(Ordering::SeqCst);
            inputs
                .iter()
                .map(|input| {
                    let length = input.chars().count();
                    if b.refuse_long.load(Ordering::SeqCst) && length > limit {
                        return Err(EmbedError::Server {
                            status: 500,
                            length: 9,
                        });
                    }
                    let seen: String = input.chars().take(limit).collect();
                    let seed = if b.swapped.load(Ordering::SeqCst) {
                        format!("other {seen}")
                    } else {
                        seen
                    };
                    let mut vector = hashed(&seed);
                    match b.width.load(Ordering::SeqCst) {
                        0 => {}
                        width => vector.resize(width, 1.0),
                    }
                    Ok(vector)
                })
                .collect()
        }
    }

    struct FakeClock(Arc<Behaviour>);

    impl Clock for FakeClock {
        fn now_ms(&self) -> i64 {
            self.0.now.load(Ordering::SeqCst)
        }
    }

    struct World {
        store: Store,
        config: Config,
        behaviour: Arc<Behaviour>,
        source: i64,
    }

    impl World {
        fn new() -> World {
            let store = Store::open_in_memory().unwrap();
            let source = store
                .create_source("chat-main", "chat", "fake", 0)
                .unwrap()
                .id;
            let behaviour = Arc::new(Behaviour {
                limit: AtomicUsize::new(usize::MAX),
                now: AtomicI64::new(DAY),
                ..Default::default()
            });
            let config = Config {
                file: None,
                data_dir: "/data".into(),
                db: "/data/archive.db".into(),
                sources: vec![source_config("chat-main", &[])],
                schedules: vec![],
                mcp: Default::default(),
                audit: Default::default(),
                embed: Some(EmbedConfig {
                    batch_size: 2,
                    ..embed_config("http://127.0.0.1:1/v1")
                }),
                chunk: ChunkConfig {
                    session_gap: Duration::from_secs(1800),
                    max_chars: 300,
                },
            };
            World {
                store,
                config,
                behaviour,
                source,
            }
        }

        /// One item per hour, so that each is a session and a chunk of its own.
        fn add(&self, items: &[(&str, &str, i64)]) {
            let tx = self.store.begin().unwrap();
            for (id, text, restriction_mask) in items {
                // `h3` is the third hour of the day, `m3` its third minute.
                let n: i64 = id[1..].parse().unwrap();
                let at = if id.starts_with('m') {
                    n * HOUR / 60
                } else {
                    n * HOUR
                };
                tx.upsert_item(
                    self.source,
                    &NewItem {
                        container_aliases: Vec::new(),
                        reference: None,
                        src_item_id: id.to_string(),
                        container_id: "room".to_string(),
                        container_name: Some("가족방".to_string()),
                        sender_id: None,
                        sender_name: "홍길동".to_string(),
                        ts_ms: DAY + at,
                        seq: None,
                        title: None,
                        text: text.to_string(),
                        reply_to: None,
                        attachments: vec![],
                        extra: None,
                        recipients: vec![],
                        folder: None,
                        restriction_mask: *restriction_mask,
                        category: None,
                        edited_ms: None,
                        reactions: None,
                    },
                    0,
                    false,
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        fn run(&self, options: EmbedOptions) -> Result<EmbedReport> {
            let embedder = Embedder::new(
                Box::new(Fake(self.behaviour.clone())),
                self.config.embed.as_ref().unwrap(),
            )
            .with_retry_base(Duration::from_millis(1));
            embed(
                &self.store,
                &self.config,
                &embedder,
                &FakeClock(self.behaviour.clone()),
                &KST,
                options,
                &Job::cli(),
            )
        }

        fn sent(&self) -> Vec<String> {
            self.behaviour
                .requests
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .cloned()
                .collect()
        }

        fn requests(&self) -> usize {
            self.behaviour.requests.lock().unwrap().len()
        }

        fn vectors(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
            self.store
                .conn()
                .prepare("SELECT text_hash, vec FROM vecs ORDER BY text_hash")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        fn count(&self, sql: &str) -> i64 {
            self.store
                .conn()
                .query_row(sql, [], |row| row.get(0))
                .unwrap()
        }

        fn corp(&self) -> i64 {
            let tx = self.store.begin().unwrap();
            let mask = tx.restriction_mask(&["corp".to_string()]).unwrap();
            tx.commit().unwrap();
            mask
        }
    }

    fn five(world: &World) {
        world.add(&[
            ("h1", "하나", 0),
            ("h2", "둘", 0),
            ("h3", "셋", 0),
            ("h4", "넷", 0),
            ("h5", "다섯", 0),
        ]);
    }

    #[test]
    fn every_chunk_is_embedded_once_and_the_most_recent_first() {
        let world = World::new();
        five(&world);
        let report = world.run(EmbedOptions::default()).unwrap();
        assert_eq!(
            (report.embedded, report.remaining, report.skipped),
            (5, 0, 0)
        );
        assert_eq!(world.count("SELECT count(*) FROM vecs"), 5);
        let documents: Vec<Vec<String>> = world
            .behaviour
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.iter().all(|text| text.starts_with('[')))
            .cloned()
            .collect();
        assert!(
            documents[0][0].ends_with("다섯") && documents[0][1].ends_with("넷"),
            "{documents:?}"
        );
        assert_eq!(
            documents.iter().map(Vec::len).collect::<Vec<_>>(),
            [2, 2, 1],
            "batch_size 2"
        );
        let before = world.requests();
        assert_eq!(world.run(EmbedOptions::default()).unwrap().embedded, 0);
        assert_eq!(
            world.requests() - before,
            1,
            "only the canaries; the input length is measured once"
        );
        assert_eq!(
            world.count("SELECT count(*) FROM job_runs WHERE stage = 'embed' AND status = 'ok'"),
            2
        );
    }

    #[test]
    fn r29_a_chunk_with_a_restriction_the_endpoint_may_not_receive_is_not_sent() {
        let mut world = World::new();
        let corp = world.corp();
        world.add(&[("h1", "공개 회의", 0), ("h2", "사내 보고서 마감", corp)]);
        world.run(EmbedOptions::default()).unwrap();
        assert!(
            !world.sent().iter().any(|text| text.contains("보고서")),
            "{:?}",
            world.sent()
        );
        assert_eq!(world.count("SELECT count(*) FROM vecs"), 1);

        world.config.embed.as_mut().unwrap().clearances = vec!["corp".to_string()];
        assert_eq!(
            world.run(EmbedOptions::default()).unwrap().embedded,
            1,
            "allowed now"
        );
        assert!(world.sent().iter().any(|text| text.contains("보고서")));

        let mut restricted = World::new();
        restricted.add(&[("h1", "설정에서 라벨이 붙은 소스", 0)]);
        restricted.config.sources = vec![source_config("chat-main", &["hr"])];
        assert_eq!(
            restricted.run(EmbedOptions::default()).unwrap().embedded,
            0,
            "a source restriction of the configuration counts"
        );
        assert!(!restricted.sent().iter().any(|text| text.contains("라벨이")));
    }

    #[test]
    fn r29_the_unrestricted_items_of_a_session_with_a_restricted_one_are_still_sent() {
        let world = World::new();
        let corp = world.corp();
        world.add(&[
            ("m1", "공개 회의", 0),
            ("m2", "사내 보고서 마감", corp),
            ("m3", "점심 메뉴", 0),
        ]);
        assert_eq!(world.run(EmbedOptions::default()).unwrap().embedded, 2);
        let sent = world.sent();
        assert!(
            sent.iter().any(|text| text.contains("공개 회의"))
                && sent.iter().any(|text| text.contains("점심 메뉴")),
            "{sent:?}"
        );
        assert!(!sent.iter().any(|text| text.contains("보고서")), "{sent:?}");
    }

    #[test]
    fn r29_a_source_gone_from_the_configuration_is_not_sent() {
        let mut world = World::new();
        world.config.sources = vec![source_config("chat-other", &[])];
        world.add(&[("h1", "설정에서 빠진 소스", 0)]);
        let report = world.run(EmbedOptions::default()).unwrap();
        assert_eq!((report.embedded, report.remaining), (0, 0));
        assert!(
            !world.sent().iter().any(|text| text.contains("빠진")),
            "its configuration restrictions are unknown: {:?}",
            world.sent()
        );
    }

    #[test]
    fn r30_another_model_under_the_same_name_stops_the_stage_until_reembed() {
        let world = World::new();
        five(&world);
        world.run(EmbedOptions::default()).unwrap();
        let before = world.vectors();
        world.behaviour.swapped.store(true, Ordering::SeqCst);
        world.add(&[("h6", "여섯", 0)]);
        let error = world.run(EmbedOptions::default()).unwrap_err().to_string();
        assert!(
            error.contains("changed") && error.contains("--reembed"),
            "{error}"
        );
        assert_eq!(
            world.vectors(),
            before,
            "nothing is embedded with the other model"
        );
        let model = world.store.meta("embed.model_id").unwrap().unwrap();
        assert!(
            world
                .store
                .meta(&meta_key("changed", &model))
                .unwrap()
                .is_some(),
            "status shows the reason"
        );
        assert_eq!(
            world
                .count("SELECT count(*) FROM job_runs WHERE stage = 'embed' AND status = 'failed'"),
            1
        );

        let report = world.run(EmbedOptions { reembed: true }).unwrap();
        assert_eq!(report.embedded, 6, "every chunk again");
        assert_ne!(world.vectors()[..5], before[..], "new vectors");
        assert!(
            world
                .store
                .meta(&meta_key("changed", &model))
                .unwrap()
                .is_none()
        );
        assert!(
            world.run(EmbedOptions::default()).is_ok(),
            "the new canaries hold"
        );
    }

    #[test]
    fn r30_another_dimension_under_the_same_name_stops_the_stage_until_reembed() {
        let world = World::new();
        five(&world);
        world.run(EmbedOptions::default()).unwrap();
        let model = world.store.meta("embed.model_id").unwrap().unwrap();
        let before = world.vectors();
        // An archive embedded before the stage kept the `dim` setting of its model.
        let from_before = || {
            world
                .store
                .conn()
                .execute("DELETE FROM meta WHERE key = ?1", [DIM_SETTING])
                .unwrap();
        };
        from_before();
        let requests = world.requests();
        assert_eq!(world.run(EmbedOptions::default()).unwrap().embedded, 0);
        assert_eq!(
            world.requests() - requests,
            1,
            "the same model goes on with its vectors: only the canaries"
        );

        from_before();
        // `dim = 0`: the endpoint decides the dimension.
        world.behaviour.swapped.store(true, Ordering::SeqCst);
        world.behaviour.width.store(48, Ordering::SeqCst);
        world.add(&[("h6", "여섯", 0)]);
        let requests = world.requests();
        let error = world.run(EmbedOptions::default()).unwrap_err().to_string();
        assert!(
            error.contains("changed") && error.contains("--reembed"),
            "{error}"
        );
        assert_eq!(
            world.requests() - requests,
            1,
            "only the canaries: nothing is measured or embedded for the new dimension"
        );
        assert_eq!(world.vectors(), before);
        assert_eq!(
            world.store.meta("embed.model_id").unwrap(),
            Some(model.clone()),
            "status and search keep to the stored model"
        );
        assert!(
            world
                .store
                .meta(&meta_key("changed", &model))
                .unwrap()
                .is_some(),
            "status shows the reason"
        );
        assert!(
            world.run(EmbedOptions::default()).is_err(),
            "the next run stops too"
        );

        let report = world.run(EmbedOptions { reembed: true }).unwrap();
        assert_eq!(report.embedded, 6, "every chunk again");
        let now = world.store.meta("embed.model_id").unwrap().unwrap();
        assert!(now.starts_with("test-model/48/"), "{now}");
        assert!(
            world
                .store
                .meta(&meta_key("changed", &now))
                .unwrap()
                .is_none()
        );
        assert!(
            world.run(EmbedOptions::default()).is_ok(),
            "the new canaries hold"
        );
    }

    #[test]
    fn r30_the_vectors_of_a_model_marked_changed_go_when_the_new_vectors_are_written() {
        let mut world = World::new();
        five(&world);
        world.run(EmbedOptions::default()).unwrap();
        let old = world.store.meta("embed.model_id").unwrap().unwrap();
        world.behaviour.swapped.store(true, Ordering::SeqCst);
        world.behaviour.width.store(48, Ordering::SeqCst);
        assert!(world.run(EmbedOptions::default()).is_err());
        let rows = |world: &World, model: &str| -> (i64, bool) {
            let vectors: i64 = world
                .store
                .conn()
                .query_row(
                    "SELECT count(*) FROM vecs WHERE model_id = ?1",
                    [model],
                    |row| row.get(0),
                )
                .unwrap();
            let marked = world
                .store
                .meta(&meta_key("changed", model))
                .unwrap()
                .is_some();
            (vectors, marked)
        };
        assert_eq!(rows(&world, &old), (5, true));

        // The clock passes the runtime limit before the first batch: no new vector is written.
        world.behaviour.tick_ms.store(10 * 60_000, Ordering::SeqCst);
        world.config.embed.as_mut().unwrap().max_runtime = Some(Duration::from_secs(60));
        let report = world.run(EmbedOptions { reembed: true }).unwrap();
        assert!(report.limited && report.embedded == 0, "{report:?}");
        assert_eq!(
            rows(&world, &old),
            (5, true),
            "the old vectors stay until new ones replace them"
        );

        world.config.embed.as_mut().unwrap().max_runtime = None;
        assert_eq!(world.run(EmbedOptions::default()).unwrap().embedded, 5);
        let new = world.store.meta("embed.model_id").unwrap().unwrap();
        assert_ne!(new, old);
        assert_eq!(rows(&world, &old), (0, false));
        assert_eq!(rows(&world, &new), (5, false));
        assert_eq!(world.count("SELECT count(*) FROM vecs"), 5);
    }

    #[test]
    fn another_dim_setting_is_another_space_and_no_changed_model() {
        let mut world = World::new();
        five(&world);
        world.config.embed.as_mut().unwrap().dim = 16;
        world.run(EmbedOptions::default()).unwrap();
        let cut = world.store.meta("embed.model_id").unwrap().unwrap();
        world.config.embed.as_mut().unwrap().dim = 0;
        assert_eq!(
            world.run(EmbedOptions::default()).unwrap().embedded,
            5,
            "the vectors of the whole dimension"
        );
        let whole = world.store.meta("embed.model_id").unwrap().unwrap();
        assert!(
            cut.starts_with("test-model/16/") && whole.starts_with("test-model/32/"),
            "{cut} {whole}"
        );
        assert_eq!(world.store.meta(&meta_key("changed", &cut)).unwrap(), None);
    }

    #[test]
    fn r32_chunks_longer_than_the_endpoint_reads_stop_the_stage_before_anything_is_stored() {
        for refuse in [false, true] {
            let world = World::new();
            five(&world);
            world.behaviour.limit.store(450, Ordering::SeqCst);
            world.behaviour.refuse_long.store(refuse, Ordering::SeqCst);
            let error = world.run(EmbedOptions::default()).unwrap_err().to_string();
            assert!(
                error.contains("chunk.max_chars"),
                "refuse={refuse}: {error}"
            );
            assert_eq!(
                world.count("SELECT count(*) FROM vecs"),
                0,
                "refuse={refuse}"
            );
            let model = world.store.meta("embed.model_id").unwrap().unwrap();
            let measured: usize = world
                .store
                .meta(&meta_key("input_chars", &model))
                .unwrap()
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                (450 - 64..=450).contains(&measured),
                "refuse={refuse}: {measured}"
            );
        }
        let mut world = World::new();
        five(&world);
        world.behaviour.limit.store(450, Ordering::SeqCst);
        world.config.chunk.max_chars = 150;
        assert_eq!(
            world.run(EmbedOptions::default()).unwrap().embedded,
            5,
            "150 + 200 fits in about 450"
        );
    }

    #[test]
    fn a_change_mark_goes_when_the_model_is_the_old_one_again() {
        let world = World::new();
        five(&world);
        world.run(EmbedOptions::default()).unwrap();
        let model = world.store.meta("embed.model_id").unwrap().unwrap();
        let tx = world.store.begin().unwrap();
        tx.set_meta(&meta_key("changed", &model), "changed earlier")
            .unwrap();
        tx.commit().unwrap();
        world.run(EmbedOptions::default()).unwrap();
        assert_eq!(
            world.store.meta(&meta_key("changed", &model)).unwrap(),
            None
        );
    }

    #[test]
    fn reembed_measures_the_input_length_again() {
        let world = World::new();
        five(&world);
        world.run(EmbedOptions::default()).unwrap();
        let model = world.store.meta("embed.model_id").unwrap().unwrap();
        let tx = world.store.begin().unwrap();
        tx.set_meta(&meta_key("input_chars", &model), "10").unwrap();
        tx.commit().unwrap();
        assert!(
            world.run(EmbedOptions::default()).is_err(),
            "a stored length that is too short"
        );
        assert!(
            world.run(EmbedOptions { reembed: true }).is_ok(),
            "measured anew"
        );
    }

    #[test]
    fn r10_an_interrupted_stage_completes_on_rerun_with_the_same_vectors() {
        let whole = World::new();
        five(&whole);
        whole.run(EmbedOptions::default()).unwrap();

        let world = World::new();
        five(&world);
        // The canaries, the probes and one batch of documents succeed; then the endpoint goes away.
        world.run(EmbedOptions::default()).ok();
        let probes = world.requests();
        let broken = World::new();
        five(&broken);
        broken
            .behaviour
            .down_after
            .store(probes - 2, Ordering::SeqCst);
        assert!(broken.run(EmbedOptions::default()).is_err());
        let stored = broken.count("SELECT count(*) FROM vecs");
        assert!(
            (1..5).contains(&stored),
            "a committed batch stays: {stored}"
        );
        broken.behaviour.down_after.store(0, Ordering::SeqCst);
        assert_eq!(
            broken.run(EmbedOptions::default()).unwrap().embedded,
            5 - stored
        );
        assert_eq!(broken.vectors(), whole.vectors());
    }

    #[test]
    fn nfr5_the_stage_stops_at_its_runtime_limit_and_the_next_run_goes_on() {
        let mut world = World::new();
        five(&world);
        world.behaviour.tick_ms.store(10 * 60_000, Ordering::SeqCst);
        world.config.embed.as_mut().unwrap().max_runtime = Some(Duration::from_secs(25 * 60));
        let first = world.run(EmbedOptions::default()).unwrap();
        assert!(
            first.limited && first.remaining > 0 && first.embedded < 5,
            "{first:?}"
        );
        world.config.embed.as_mut().unwrap().max_runtime = None;
        let second = world.run(EmbedOptions::default()).unwrap();
        assert_eq!(first.embedded + second.embedded, 5);
    }

    #[test]
    fn a_batch_too_large_is_halved_and_a_refused_chunk_is_skipped() {
        let mut world = World::new();
        world.config.embed.as_mut().unwrap().batch_size = 8;
        five(&world);
        world.behaviour.max_batch.store(3, Ordering::SeqCst);
        assert_eq!(world.run(EmbedOptions::default()).unwrap().embedded, 5);

        let refused = World::new();
        refused.add(&[("h1", "하나", 0), ("h2", "REFUSE", 0), ("h3", "셋", 0)]);
        let report = refused.run(EmbedOptions::default()).unwrap();
        assert_eq!(
            (report.embedded, report.skipped, report.remaining),
            (2, 1, 1)
        );
    }

    #[test]
    fn a_chunk_the_endpoint_fails_on_does_not_hold_up_the_others() {
        let world = World::new();
        world.add(&[
            ("h1", "하나", 0),
            ("h2", "BOOM", 0),
            ("h3", "셋", 0),
            ("h4", "ZERO", 0),
            ("h5", "다섯", 0),
        ]);
        let report = world.run(EmbedOptions::default()).unwrap();
        assert_eq!((report.embedded, report.skipped), (3, 2), "{report:?}");
        assert_eq!(report.remaining, 2, "the two are tried again next time");
        let again = world.run(EmbedOptions::default()).unwrap();
        assert_eq!((again.embedded, again.skipped), (0, 2));
    }

    #[test]
    fn a_renamed_container_or_another_time_zone_leaves_no_chunk_behind() {
        // Chunked, not embedded yet; then the export names the room otherwise.
        let renamed = World::new();
        five(&renamed);
        chunk::rechunk(&renamed.store, &renamed.config.chunk, &KST, &|| false).unwrap();
        let tx = renamed.store.begin().unwrap();
        tx.upsert_item(
            renamed.source,
            &NewItem {
                container_aliases: Vec::new(),
                reference: None,
                src_item_id: "h1".into(),
                container_id: "room".into(),
                container_name: Some("새 이름".into()),
                sender_id: None,
                sender_name: "홍길동".into(),
                ts_ms: DAY + HOUR,
                seq: None,
                title: None,
                text: "하나".into(),
                reply_to: None,
                attachments: vec![],
                extra: None,
                recipients: vec![],
                folder: None,
                restriction_mask: 0,
                category: None,
                edited_ms: None,
                reactions: None,
            },
            0,
            false,
        )
        .unwrap();
        tx.commit().unwrap();
        let report = renamed.run(EmbedOptions::default()).unwrap();
        assert_eq!((report.embedded, report.remaining), (5, 0), "{report:?}");

        // Chunked with one zone, embedded with another: the headers' dates differ.
        let zoned = World::new();
        five(&zoned);
        chunk::rechunk(&zoned.store, &zoned.config.chunk, &KST, &|| false).unwrap();
        let embedder = Embedder::new(
            Box::new(Fake(zoned.behaviour.clone())),
            zoned.config.embed.as_ref().unwrap(),
        );
        let report = embed(
            &zoned.store,
            &zoned.config,
            &embedder,
            &FakeClock(zoned.behaviour.clone()),
            &TimeZone::UTC,
            EmbedOptions::default(),
            &Job::cli(),
        )
        .unwrap();
        assert_eq!((report.embedded, report.remaining), (5, 0), "{report:?}");
    }

    #[test]
    fn changed_chunk_settings_request_only_texts_without_a_vector() {
        let mut world = World::new();
        five(&world);
        // A session of two lines of 145 characters: one chunk at 300, two at 250.
        let long = "가".repeat(140);
        world.add(&[("h9", &long, 0)]);
        let tx = world.store.begin().unwrap();
        tx.upsert_item(
            world.source,
            &NewItem {
                container_aliases: Vec::new(),
                reference: None,
                src_item_id: "h9b".to_string(),
                container_id: "room".to_string(),
                container_name: Some("가족방".to_string()),
                sender_id: None,
                sender_name: "홍길동".to_string(),
                ts_ms: DAY + 9 * HOUR + 60_000,
                seq: None,
                title: None,
                text: "나".repeat(140),
                reply_to: None,
                attachments: vec![],
                extra: None,
                recipients: vec![],
                folder: None,
                restriction_mask: 0,
                category: None,
                edited_ms: None,
                reactions: None,
            },
            0,
            false,
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(world.run(EmbedOptions::default()).unwrap().embedded, 6);
        world.behaviour.requests.lock().unwrap().clear();
        world.config.chunk.max_chars = 250;
        assert_eq!(
            world.run(EmbedOptions::default()).unwrap().embedded,
            2,
            "only the session that splits now"
        );
        let documents = world
            .sent()
            .into_iter()
            .filter(|text| text.starts_with('['))
            .count();
        assert_eq!(documents, 2, "the five short chunks keep their vectors");
        assert_eq!(
            world.count("SELECT count(*) FROM vecs"),
            7,
            "the vector of the old long chunk is gone"
        );
    }
}

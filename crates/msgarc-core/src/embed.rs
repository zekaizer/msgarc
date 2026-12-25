//! Embeddings from a served endpoint (`docs/design/embedding.md`, ADR 0003).
//!
//! `Endpoint` is one request to an OpenAI-compatible `POST <base_url>/embeddings`. `Embedder` adds
//! what the host owns: the query and document prefixes, the request rate, retries, L2 normalization,
//! the dimension cut and the `model_id` that names the vector space.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::clock::Clock;
use crate::config::EmbedConfig;

#[derive(Debug, Clone, PartialEq)]
pub enum EmbedError {
    /// No answer: the connection failed or the request timed out.
    Unreachable(String),
    /// The server answered 5xx. Retried like no answer; during the length probe, a refusal.
    Server { status: u16, length: usize },
    /// 429; the server asks to wait this long.
    RateLimited(Duration),
    /// The server says the batch or the input is too large.
    TooLarge { status: u16, length: usize },
    /// Another 4xx: retrying the same input does not help.
    Rejected { status: u16, length: usize },
    /// The answer breaks the contract: count, dimension or values.
    Invalid(String),
    /// A search's request was not sent: `requests_per_minute` has no slot for it within its timeout.
    Paced,
    /// A search's request was not sent: an earlier request of the search took its whole timeout.
    OutOfTime,
}

impl std::fmt::Display for EmbedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmbedError::Unreachable(why) => {
                write!(f, "the embedding endpoint did not answer: {why}")
            }
            EmbedError::Server { status, length } => write!(
                f,
                "the embedding endpoint failed ({status}) with an answer of {length} bytes"
            ),
            EmbedError::RateLimited(wait) => write!(
                f,
                "the embedding endpoint asked to wait {} s",
                wait.as_secs()
            ),
            EmbedError::TooLarge { status, length } => write!(
                f,
                "the embedding endpoint refused a request as too large ({status}) with an answer of {length} bytes"
            ),
            EmbedError::Rejected { status, length } => write!(
                f,
                "the embedding endpoint refused the request ({status}) with an answer of {length} bytes"
            ),
            EmbedError::Invalid(why) => write!(
                f,
                "the embedding endpoint answered something unusable: {why}"
            ),
            EmbedError::Paced => write!(
                f,
                "requests_per_minute allows no request to the embedding endpoint within the query timeout"
            ),
            EmbedError::OutOfTime => write!(
                f,
                "the query timeout ran out before the request to the embedding endpoint was sent"
            ),
        }
    }
}

/// One request: the raw vectors of `inputs`, in input order. Implementations do not retry.
pub trait Endpoint: Send + Sync {
    fn post(&self, inputs: &[String], timeout: Duration) -> Result<Vec<Vec<f32>>, EmbedError>;
}

/// Connection failures, timeouts and 5xx are tried this many more times.
const RETRIES: u32 = 3;
/// The longest wait a 429 can ask for before the request counts as failed.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);

pub struct Embedder {
    endpoint: Box<dyn Endpoint>,
    pace: Arc<Pace>,
    model: String,
    query_prefix: String,
    doc_prefix: String,
    /// 0 keeps what the endpoint returns.
    dim: usize,
    timeout: Duration,
    query_timeout: Duration,
    /// The first wait between retries; it doubles each time.
    retry_base: Duration,
    /// The dimension of the endpoint's vectors, from the first answer.
    seen_dim: OnceLock<usize>,
}

/// The `query_timeout` of one search, from [`Embedder::deadline`]: the waits for slots and the
/// requests of its model check and of its query together.
pub struct Deadline {
    /// On the clock of the pace.
    start_ms: u64,
    budget: Duration,
}

/// What the timeout of a request covers, which decides how long it may wait for its slot of
/// `requests_per_minute`.
enum Timeout<'a> {
    /// The request alone, after a wait as long as the slot takes: the embed stage and measurements.
    AfterWait(Duration),
    /// What the search has left, for the wait and the request together. A slot past it fails the
    /// request at once.
    Until(&'a Deadline),
}

impl Embedder {
    /// Paced by `requests_per_minute` on its own.
    pub fn new(endpoint: Box<dyn Endpoint>, config: &EmbedConfig) -> Embedder {
        Embedder {
            endpoint,
            pace: Arc::new(Pace::new(config.requests_per_minute)),
            model: config.model.clone(),
            query_prefix: config.query_prefix.clone(),
            doc_prefix: config.doc_prefix.clone(),
            dim: config.dim,
            timeout: config.timeout,
            query_timeout: config.query_timeout,
            retry_base: Duration::from_secs(1),
            seen_dim: OnceLock::new(),
        }
    }

    /// The HTTP client of the configuration, paced on its own.
    pub fn from_config(config: &EmbedConfig) -> crate::Result<Embedder> {
        Ok(Embedder::new(Box::new(HttpEndpoint::new(config)?), config))
    }

    /// The HTTP client of the configuration, paced by `pace`, which the other embedders of the daemon
    /// share.
    pub fn sharing(config: &EmbedConfig, pace: Arc<Pace>) -> crate::Result<Embedder> {
        Ok(Embedder {
            pace,
            ..Embedder::from_config(config)?
        })
    }

    /// The `query_timeout` of a search that starts now.
    pub fn deadline(&self) -> Deadline {
        Deadline {
            start_ms: self.pace.now_ms(),
            budget: self.query_timeout,
        }
    }

    /// One request, after its slot of `requests_per_minute`.
    fn post(&self, inputs: &[String], timeout: Timeout) -> Result<Vec<Vec<f32>>, EmbedError> {
        let timeout = match timeout {
            Timeout::AfterWait(timeout) => {
                let wait = self.pace.take(None);
                std::thread::sleep(wait.expect("a request without a deadline gets a slot"));
                timeout
            }
            Timeout::Until(deadline) => {
                let spent =
                    Duration::from_millis(self.pace.now_ms().saturating_sub(deadline.start_ms));
                let left = deadline.budget.saturating_sub(spent);
                if left.is_zero() {
                    return Err(EmbedError::OutOfTime);
                }
                let wait = self.pace.take(Some(left)).ok_or(EmbedError::Paced)?;
                std::thread::sleep(wait);
                left - wait
            }
        };
        self.endpoint.post(inputs, timeout)
    }

    #[cfg(test)]
    pub(crate) fn with_retry_base(mut self, base: Duration) -> Embedder {
        self.retry_base = base;
        self
    }

    /// Without a limit on the request rate, on `clock`.
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: Arc<dyn Clock + Send + Sync>) -> Embedder {
        self.pace = Arc::new(Pace { pacer: None, clock });
        self
    }

    /// Vectors of documents: `doc_prefix` before each text, retried as the design says.
    pub fn embed_docs(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let inputs: Vec<String> = texts
            .iter()
            .map(|text| format!("{}{text}", self.doc_prefix))
            .collect();
        let mut failures = 0;
        loop {
            match self.post(&inputs, Timeout::AfterWait(self.timeout)) {
                Ok(vectors) => return self.finish(vectors, inputs.len()),
                Err(EmbedError::Unreachable(_) | EmbedError::Server { .. })
                    if failures < RETRIES =>
                {
                    std::thread::sleep(self.retry_base * 2u32.pow(failures));
                    failures += 1;
                }
                Err(EmbedError::RateLimited(wait))
                    if failures < RETRIES && wait <= MAX_RATE_LIMIT_WAIT =>
                {
                    std::thread::sleep(wait);
                    failures += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// The vector of a search query: `query_prefix` before it, one attempt within what the search
    /// has left of its timeout.
    pub fn embed_query(&self, text: &str, deadline: &Deadline) -> Result<Vec<f32>, EmbedError> {
        let input = vec![format!("{}{text}", self.query_prefix)];
        let vectors = self.post(&input, Timeout::Until(deadline))?;
        Ok(self.finish(vectors, 1)?.remove(0))
    }

    /// Vectors of documents in one attempt within what the search has left of its timeout: for checks
    /// a search waits for.
    pub fn embed_docs_once(
        &self,
        texts: &[&str],
        deadline: &Deadline,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let inputs: Vec<String> = texts
            .iter()
            .map(|text| format!("{}{text}", self.doc_prefix))
            .collect();
        let vectors = self.post(&inputs, Timeout::Until(deadline))?;
        self.finish(vectors, inputs.len())
    }

    /// Raw texts as they are, one attempt: for measuring the endpoint.
    pub fn embed_raw(
        &self,
        texts: &[String],
        timeout: Duration,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let vectors = self.post(texts, Timeout::AfterWait(timeout))?;
        self.finish(vectors, texts.len())
    }

    /// The dimension of the stored vectors, asking the endpoint once when nothing was embedded yet.
    pub fn dim(&self) -> Result<usize, EmbedError> {
        if self.seen_dim.get().is_none() {
            self.embed_docs(&["dimension"])?;
        }
        let seen = *self.seen_dim.get().expect("set by the first answer");
        Ok(if self.dim > 0 { self.dim } else { seen })
    }

    /// Names the vector space: model, dimension and the prefixes. Vectors of different ids are never
    /// compared.
    pub fn model_id(&self) -> Result<String, EmbedError> {
        Ok(format!(
            "{}/{}/{}",
            self.model,
            self.dim()?,
            self.prefixes()
        ))
    }

    /// The dimension that `model_id` names, when it is an id of this model with these prefixes.
    pub fn dim_in(&self, model_id: &str) -> Option<usize> {
        let (rest, prefixes) = model_id.rsplit_once('/')?;
        let (model, dim) = rest.rsplit_once('/')?;
        if model != self.model || prefixes != self.prefixes() {
            return None;
        }
        dim.parse().ok()
    }

    /// The part of `model_id` that names the two prefixes.
    fn prefixes(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.query_prefix.as_bytes());
        hasher.update(&[0]);
        hasher.update(self.doc_prefix.as_bytes());
        hasher.finalize().to_hex()[..4].to_string()
    }

    /// Checks the answer, cuts it to `dim` and normalizes it.
    fn finish(&self, vectors: Vec<Vec<f32>>, expected: usize) -> Result<Vec<Vec<f32>>, EmbedError> {
        if vectors.len() != expected {
            return Err(EmbedError::Invalid(format!(
                "{} vectors for {expected} inputs",
                vectors.len()
            )));
        }
        let Some(first) = vectors.first() else {
            return Ok(vectors);
        };
        let width = first.len();
        if width == 0 || vectors.iter().any(|vector| vector.len() != width) {
            return Err(EmbedError::Invalid(
                "the vectors differ in dimension or are empty".to_string(),
            ));
        }
        let seen = *self.seen_dim.get_or_init(|| width);
        if seen != width {
            return Err(EmbedError::Invalid(format!(
                "dimension {width} after {seen}"
            )));
        }
        if self.dim > width {
            return Err(EmbedError::Invalid(format!(
                "embed.dim is {} but the vectors have {width}",
                self.dim
            )));
        }
        vectors
            .into_iter()
            .map(|mut vector| {
                if self.dim > 0 {
                    vector.truncate(self.dim);
                }
                if vector.iter().any(|value| !value.is_finite()) {
                    return Err(EmbedError::Invalid(
                        "a value is not a finite number".to_string(),
                    ));
                }
                let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
                if norm == 0.0 {
                    return Err(EmbedError::Invalid("a vector is all zero".to_string()));
                }
                vector.iter_mut().for_each(|v| *v /= norm);
                Ok(vector)
            })
            .collect()
    }
}

/// Text of `chars` characters made of distinct Korean words, the same every time. Random words take
/// more tokens than conversation does, so a length measured with them errs on the safe side.
pub fn probe_text(chars: usize) -> String {
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut text = String::with_capacity(chars * 3);
    let mut count = 0;
    while count < chars {
        if count > 0 {
            text.push(' ');
            count += 1;
        }
        for _ in 0..2 + next() % 2 {
            if count == chars {
                break;
            }
            let syllable = 0xAC00 + (next() % 11172) as u32;
            text.push(char::from_u32(syllable).expect("a Hangul syllable"));
            count += 1;
        }
    }
    text
}

/// The length cut off at the end of a probe to see whether the endpoint still reads it.
const PROBE_TAIL: usize = 32;

/// The input length in characters, up to `upper`, that the endpoint reads to its end; past it the
/// endpoint either cuts the input silently or refuses it (R32). When an input of n characters gives
/// another vector than its first n - 32, at least n - 32 are read: the value is that lower bound, at
/// most twice `PROBE_TAIL` below the real one.
pub fn measure_input_chars(
    embedder: &Embedder,
    upper: usize,
    timeout: Duration,
) -> Result<usize, EmbedError> {
    let text: Vec<char> = probe_text(upper).chars().collect();
    let prefix = |n: usize| text[..n].iter().collect::<String>();
    // An error before the first answer is the endpoint's, not the length's.
    let mut answered = false;
    let mut reads = |n: usize| -> Result<bool, EmbedError> {
        match embedder.embed_raw(&[prefix(n), prefix(n - PROBE_TAIL)], timeout) {
            Ok(vectors) => {
                answered = true;
                Ok(cosine(&vectors[0], &vectors[1]) < 0.9999)
            }
            Err(error) if !answered => Err(error),
            // A long input refused. No answer at all, or a wait, says nothing about the length.
            Err(
                EmbedError::Server { .. }
                | EmbedError::TooLarge { .. }
                | EmbedError::Rejected { .. },
            ) => Ok(false),
            Err(error) => Err(error),
        }
    };
    let (mut good, mut bad) = (2 * PROBE_TAIL, upper);
    if !reads(good)? {
        return Ok(0);
    }
    if reads(bad)? {
        return Ok(bad - PROBE_TAIL);
    }
    while bad - good > PROBE_TAIL {
        let middle = good + (bad - good) / 2;
        if reads(middle)? {
            good = middle;
        } else {
            bad = middle;
        }
    }
    Ok(good - PROBE_TAIL)
}

/// What `msgarc embed check` measures of an endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub model_id: String,
    pub dim: usize,
    /// The input length the endpoint reads to its end, up to the probe's upper bound.
    pub input_chars: usize,
    /// The largest batch of short texts that was accepted, up to `MAX_PROBE_BATCH`.
    pub batch_limit: usize,
    /// Chunks of `max_chars` characters per second, at `batch_size`.
    pub chunks_per_second: f64,
    /// The lowest cosine between a text's vector alone and inside a batch with others.
    pub reproducibility: f32,
}

/// The largest batch `check` tries.
pub const MAX_PROBE_BATCH: usize = 256;

/// Measures the endpoint: dimension, input length (up to `upper` characters), batch limit,
/// throughput on texts of `max_chars` in batches of `batch_size`, and reproducibility.
pub fn check(
    embedder: &Embedder,
    upper: usize,
    max_chars: usize,
    batch_size: usize,
    timeout: Duration,
) -> Result<Check, EmbedError> {
    let dim = embedder.dim()?;
    let model_id = embedder.model_id()?;
    let input_chars = measure_input_chars(embedder, upper, timeout)?;

    let mut batch_limit = 0;
    let mut size = 1;
    while size <= MAX_PROBE_BATCH {
        let texts: Vec<String> = (0..size).map(|i| format!("짧은 문장 {i}")).collect();
        match embedder.embed_raw(&texts, timeout) {
            Ok(_) => batch_limit = size,
            Err(EmbedError::Invalid(why)) => return Err(EmbedError::Invalid(why)),
            Err(_) => break,
        }
        size *= 2;
    }

    // Each text starts one character later, so that no two are the same.
    let count = batch_size.max(1) * 2;
    let text: Vec<char> = probe_text(max_chars + count).chars().collect();
    let chunk = |i: usize| text[i..i + max_chars].iter().collect::<String>();
    let texts: Vec<String> = (0..count).map(chunk).collect();
    let started = std::time::Instant::now();
    for batch in texts.chunks(batch_size.max(1)) {
        embedder.embed_raw(batch, timeout)?;
    }
    let chunks_per_second = texts.len() as f64 / started.elapsed().as_secs_f64().max(1e-9);

    let alone = embedder.embed_raw(&[texts[0].clone()], timeout)?;
    let together = embedder.embed_raw(&texts[..texts.len().min(4)], timeout)?;
    let reproducibility = cosine(&alone[0], &together[0]);
    Ok(Check {
        model_id,
        dim,
        input_chars,
        batch_limit,
        chunks_per_second,
        reproducibility,
    })
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Spaces the starts of requests so that no 60-second window holds more than `per_minute` (NFR5).
#[derive(Debug)]
pub struct Pacer {
    interval_ms: u64,
    next_ms: u64,
}

impl Pacer {
    pub fn new(per_minute: u32) -> Pacer {
        Pacer {
            interval_ms: 60_000_u64.div_ceil(u64::from(per_minute.max(1))),
            next_ms: 0,
        }
    }

    /// How long a request that wants to start at `now_ms` and must start before `deadline_ms` waits;
    /// its slot is then taken. None when the next free slot is not before the deadline, which leaves
    /// that slot free.
    pub fn reserve(&mut self, now_ms: u64, deadline_ms: u64) -> Option<u64> {
        let start = self.next_ms.max(now_ms);
        if start >= deadline_ms {
            return None;
        }
        self.next_ms = start + self.interval_ms;
        Some(start - now_ms)
    }
}

/// The slots of `requests_per_minute` (NFR5). A daemon's embed stage and its searches share one, so
/// that together they keep to the limit.
pub struct Pace {
    /// None when there is no limit.
    pacer: Option<Mutex<Pacer>>,
    clock: Arc<dyn Clock + Send + Sync>,
}

impl Pace {
    pub fn new(per_minute: u32) -> Pace {
        Pace {
            pacer: (per_minute > 0).then(|| Mutex::new(Pacer::new(per_minute))),
            clock: Arc::new(Monotonic(Instant::now())),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.clock.now_ms()).unwrap_or(0)
    }

    /// The wait for the next free slot, which is then taken. With `within`, only a slot that starts
    /// within it is taken; None leaves every slot free.
    fn take(&self, within: Option<Duration>) -> Option<Duration> {
        let Some(pacer) = &self.pacer else {
            return Some(Duration::ZERO);
        };
        let now = self.now_ms();
        let deadline = within.map_or(u64::MAX, |within| {
            now.saturating_add(u64::try_from(within.as_millis()).unwrap_or(u64::MAX))
        });
        pacer
            .lock()
            .expect("the pacer lock is not poisoned")
            .reserve(now, deadline)
            .map(Duration::from_millis)
    }
}

/// Milliseconds since it was made, on the monotonic clock: a wall clock set back must not hold
/// requests back.
struct Monotonic(Instant);

impl Clock for Monotonic {
    fn now_ms(&self) -> i64 {
        i64::try_from(self.0.elapsed().as_millis()).unwrap_or(i64::MAX)
    }
}

/// The OpenAI-compatible embeddings API over HTTP.
pub struct HttpEndpoint {
    url: String,
    model: String,
    api_key: Option<String>,
    agent: ureq::Agent,
}

/// The answer body may hold large batches of long vectors.
const MAX_ANSWER_BYTES: u64 = 256 << 20;

impl HttpEndpoint {
    pub fn new(config: &EmbedConfig) -> crate::Result<HttpEndpoint> {
        let read = |path: &Path| {
            std::fs::read(path)
                .map_err(|e| crate::Error::Io(format!("reading {}", path.display()), e))
        };
        let api_key = match &config.api_key_file {
            Some(path) => Some(String::from_utf8_lossy(&read(path)?).trim().to_string()),
            None => None,
        };
        let mut tls = ureq::tls::TlsConfig::builder();
        if let Some(path) = &config.ca_file {
            let pem = read(path)?;
            let certificates = ureq::tls::parse_pem(&pem)
                .filter_map(|item| match item {
                    Ok(ureq::tls::PemItem::Certificate(certificate)) => Some(certificate),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if certificates.is_empty() {
                return Err(crate::Error::Config(format!(
                    "embed.ca_file {} holds no certificate",
                    path.display()
                )));
            }
            tls = tls.root_certs(ureq::tls::RootCerts::Specific(std::sync::Arc::new(
                certificates,
            )));
        }
        // A loopback endpoint is reached directly, whatever proxy the environment names.
        let proxy = if is_loopback(&config.base_url) {
            None
        } else {
            ureq::Proxy::try_from_env()
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(proxy)
            .tls_config(tls.build())
            .build()
            .into();
        Ok(HttpEndpoint {
            url: format!("{}/embeddings", config.base_url),
            model: config.model.clone(),
            api_key,
            agent,
        })
    }
}

/// Whether the host of an `http(s)://host[:port]/...` address is a loopback name or address.
pub fn is_loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[derive(serde::Deserialize)]
struct Answer {
    data: Vec<AnswerItem>,
}

#[derive(serde::Deserialize)]
struct AnswerItem {
    #[serde(default)]
    index: Option<usize>,
    embedding: Vec<f32>,
}

impl Endpoint for HttpEndpoint {
    fn post(&self, inputs: &[String], timeout: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
        let body = serde_json::json!({"model": self.model, "input": inputs});
        let mut request = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(timeout))
            .build();
        if let Some(key) = &self.api_key {
            request = request.header("Authorization", &format!("Bearer {key}"));
        }
        let mut response = request
            .send_json(&body)
            .map_err(|error| EmbedError::Unreachable(error.to_string()))?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_string()
            .map_err(|error| EmbedError::Unreachable(error.to_string()))?;
        // An error answer may echo the input, so its body is never kept: errors reach `daemon.log`,
        // `job_runs` and `status`.
        let length = text.len();
        match status {
            200..=299 => {}
            429 => {
                return Err(EmbedError::RateLimited(Duration::from_secs(
                    retry_after.unwrap_or(1),
                )));
            }
            413 => return Err(EmbedError::TooLarge { status, length }),
            400..=499 if says_too_large(&text) => {
                return Err(EmbedError::TooLarge { status, length });
            }
            400..=499 => return Err(EmbedError::Rejected { status, length }),
            _ => return Err(EmbedError::Server { status, length }),
        }
        // The text of a serde_json error quotes the value it read, which may echo the input.
        let answer: Answer = serde_json::from_str(&text).map_err(|error| {
            let what = match error.classify() {
                serde_json::error::Category::Data => "JSON of another shape",
                _ => "not JSON",
            };
            EmbedError::Invalid(format!(
                "an answer of {} bytes that is {what} at line {} column {}",
                text.len(),
                error.line(),
                error.column()
            ))
        })?;
        let mut items: Vec<(usize, Vec<f32>)> = answer
            .data
            .into_iter()
            .enumerate()
            .map(|(position, item)| (item.index.unwrap_or(position), item.embedding))
            .collect();
        items.sort_by_key(|(index, _)| *index);
        if items
            .iter()
            .enumerate()
            .any(|(position, (index, _))| position != *index)
        {
            return Err(EmbedError::Invalid(
                "the answer's indexes are not 0..n".to_string(),
            ));
        }
        Ok(items.into_iter().map(|(_, vector)| vector).collect())
    }
}

/// Whether a 4xx body says the request was too large, as servers word it.
fn says_too_large(body: &str) -> bool {
    let body = body.to_lowercase();
    [
        "too large",
        "too long",
        "too many",
        "exceeds",
        "maximum batch",
        "max batch",
    ]
    .iter()
    .any(|phrase| body.contains(phrase))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{BufRead, BufReader, Read, Write};

    use super::*;
    use crate::clock::ManualClock;

    pub(crate) fn config(base_url: &str) -> EmbedConfig {
        EmbedConfig {
            base_url: base_url.to_string(),
            model: "test-model".to_string(),
            api_key_file: None,
            ca_file: None,
            query_prefix: String::new(),
            doc_prefix: String::new(),
            dim: 0,
            batch_size: 16,
            concurrency: 1,
            requests_per_minute: 0,
            max_runtime: None,
            timeout: Duration::from_secs(10),
            query_timeout: Duration::from_secs(10),
            index_idle: Duration::from_secs(600),
            clearances: vec![],
        }
    }

    /// Answers each request with the next scripted outcome, and records the inputs.
    struct Script {
        outcomes: Mutex<Vec<Result<Vec<Vec<f32>>, EmbedError>>>,
        seen: std::sync::Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl Endpoint for Script {
        fn post(&self, inputs: &[String], _timeout: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
            self.seen.lock().unwrap().push(inputs.to_vec());
            self.outcomes.lock().unwrap().remove(0)
        }
    }

    fn scripted(
        outcomes: Vec<Result<Vec<Vec<f32>>, EmbedError>>,
        config: &EmbedConfig,
    ) -> (Embedder, std::sync::Arc<Mutex<Vec<Vec<String>>>>) {
        let seen = std::sync::Arc::new(Mutex::new(vec![]));
        let script = Script {
            outcomes: Mutex::new(outcomes),
            seen: seen.clone(),
        };
        (
            Embedder::new(Box::new(script), config).with_retry_base(Duration::from_millis(1)),
            seen,
        )
    }

    #[test]
    fn prefixes_go_before_the_text_and_vectors_come_back_normalized_and_cut() {
        let mut c = config("http://127.0.0.1:1/v1");
        c.query_prefix = "query: ".to_string();
        c.doc_prefix = "passage: ".to_string();
        c.dim = 2;
        let (embedder, seen) = scripted(
            vec![
                Ok(vec![vec![3.0, 4.0, 12.0], vec![0.0, 2.0, 1.0]]),
                Ok(vec![vec![1.0, 1.0, 1.0]]),
            ],
            &c,
        );
        let docs = embedder.embed_docs(&["a", "b"]).unwrap();
        assert_eq!(
            docs,
            [vec![0.6, 0.8], vec![0.0, 1.0]],
            "cut to dim, then normalized"
        );
        let query = embedder.embed_query("c", &embedder.deadline()).unwrap();
        assert!((query[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        assert_eq!(
            *seen.lock().unwrap(),
            [vec!["passage: a", "passage: b"], vec!["query: c"]]
        );
        assert_eq!(embedder.dim().unwrap(), 2);
    }

    #[test]
    fn the_model_id_names_the_model_the_dimension_and_the_prefixes() {
        let c = config("http://127.0.0.1:1/v1");
        let (plain, _) = scripted(vec![Ok(vec![vec![1.0; 8]])], &c);
        let id = plain.model_id().unwrap();
        assert!(id.starts_with("test-model/8/"), "{id}");
        let mut prefixed = config("http://127.0.0.1:1/v1");
        prefixed.query_prefix = "q: ".to_string();
        let (other, _) = scripted(vec![Ok(vec![vec![1.0; 8]])], &prefixed);
        assert_ne!(
            other.model_id().unwrap(),
            id,
            "a prefix makes another space"
        );
        assert_eq!(plain.dim_in(&id), Some(8));
        assert_eq!(plain.dim_in(&id.replace("/8/", "/16/")), Some(16));
        assert_eq!(other.dim_in(&id), None, "other prefixes");
        let mut named = config("http://127.0.0.1:1/v1");
        named.model = "org/test-model".to_string();
        let (named, _) = scripted(vec![Ok(vec![vec![1.0; 8]])], &named);
        let named_id = named.model_id().unwrap();
        assert_eq!(named.dim_in(&named_id), Some(8), "a name with a slash");
        assert_eq!(plain.dim_in(&named_id), None);
    }

    #[test]
    fn unreachable_is_retried_three_times_and_rejected_is_not() {
        let c = config("http://127.0.0.1:1/v1");
        let down = || Err(EmbedError::Unreachable("down".into()));
        let (embedder, seen) = scripted(vec![down(), down(), down(), Ok(vec![vec![1.0]])], &c);
        assert!(embedder.embed_docs(&["a"]).is_ok());
        assert_eq!(seen.lock().unwrap().len(), 4);
        let (embedder, seen) = scripted(vec![down(), down(), down(), down()], &c);
        assert!(matches!(
            embedder.embed_docs(&["a"]),
            Err(EmbedError::Unreachable(_))
        ));
        assert_eq!(
            seen.lock().unwrap().len(),
            4,
            "the first try and three retries"
        );
        let rejected = Err(EmbedError::Rejected {
            status: 400,
            length: 2,
        });
        let (embedder, seen) = scripted(vec![rejected], &c);
        assert!(matches!(
            embedder.embed_docs(&["a"]),
            Err(EmbedError::Rejected { .. })
        ));
        assert_eq!(seen.lock().unwrap().len(), 1);
        let (embedder, seen) = scripted(
            vec![
                Err(EmbedError::RateLimited(Duration::ZERO)),
                Ok(vec![vec![1.0]]),
            ],
            &c,
        );
        assert!(
            embedder.embed_docs(&["a"]).is_ok(),
            "429 waits and tries again"
        );
        assert_eq!(seen.lock().unwrap().len(), 2);
        let (embedder, _) = scripted(vec![down()], &c);
        assert!(
            embedder.embed_query("a", &embedder.deadline()).is_err(),
            "a query is tried once"
        );
    }

    #[test]
    fn an_answer_that_breaks_the_contract_is_refused() {
        let c = config("http://127.0.0.1:1/v1");
        for (answer, why) in [
            (vec![vec![1.0]], "one vector for two inputs"),
            (vec![vec![1.0, 0.0], vec![1.0]], "dimensions differ"),
            (vec![vec![f32::NAN], vec![1.0]], "not finite"),
            (vec![vec![0.0], vec![1.0]], "all zero"),
        ] {
            let (embedder, _) = scripted(vec![Ok(answer)], &c);
            assert!(
                matches!(
                    embedder.embed_docs(&["a", "b"]),
                    Err(EmbedError::Invalid(_))
                ),
                "{why}"
            );
        }
        let mut wide = config("http://127.0.0.1:1/v1");
        wide.dim = 4;
        let (embedder, _) = scripted(vec![Ok(vec![vec![1.0, 2.0]])], &wide);
        assert!(
            matches!(embedder.embed_docs(&["a"]), Err(EmbedError::Invalid(_))),
            "dim above the model's"
        );
    }

    /// Vectors from the first `limit` characters only, like a server that cuts long input; or, with
    /// `reject`, an error for anything longer.
    pub(crate) struct Truncating {
        pub limit: usize,
        pub reject: bool,
        pub calls: Mutex<usize>,
    }

    pub(crate) fn hashed(text: &str) -> Vec<f32> {
        let hash = blake3::hash(text.as_bytes());
        hash.as_bytes()
            .iter()
            .map(|byte| *byte as f32 - 127.5)
            .collect()
    }

    impl Endpoint for Truncating {
        fn post(&self, inputs: &[String], _timeout: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
            *self.calls.lock().unwrap() += 1;
            inputs
                .iter()
                .map(|input| {
                    if self.reject && input.chars().count() > self.limit {
                        return Err(EmbedError::Server {
                            status: 500,
                            length: 17,
                        });
                    }
                    Ok(hashed(&input.chars().take(self.limit).collect::<String>()))
                })
                .collect()
        }
    }

    #[test]
    fn r32_the_input_length_is_found_for_a_server_that_cuts_and_one_that_refuses() {
        for reject in [false, true] {
            let endpoint = Truncating {
                limit: 766,
                reject,
                calls: Mutex::new(0),
            };
            let embedder = Embedder::new(Box::new(endpoint), &config("http://127.0.0.1:1/v1"));
            let found = measure_input_chars(&embedder, 16_384, Duration::from_secs(1)).unwrap();
            assert!(
                (766 - 2 * PROBE_TAIL..=766).contains(&found),
                "reject={reject}: {found}"
            );
        }
        let all = Truncating {
            limit: usize::MAX,
            reject: false,
            calls: Mutex::new(0),
        };
        let embedder = Embedder::new(Box::new(all), &config("http://127.0.0.1:1/v1"));
        assert_eq!(
            measure_input_chars(&embedder, 4096, Duration::from_secs(1)).unwrap(),
            4096 - PROBE_TAIL,
            "reads all it was given"
        );
        let text = probe_text(500);
        assert_eq!(text.chars().count(), 500);
        assert_eq!(text, probe_text(500), "the same every time");
        let words: Vec<&str> = text.split(' ').collect();
        let distinct: std::collections::HashSet<&&str> = words.iter().collect();
        assert!(
            distinct.len() * 10 >= words.len() * 9,
            "words rarely repeat"
        );
    }

    #[test]
    fn nfr5_no_minute_holds_more_requests_than_the_limit() {
        let mut pacer = Pacer::new(4);
        // Twelve requests that all want to go at once, then a late one.
        let starts: Vec<u64> = (0..12)
            .map(|_| pacer.reserve(0, u64::MAX).unwrap())
            .collect();
        assert_eq!(&starts[..5], [0, 15_000, 30_000, 45_000, 60_000]);
        for (i, start) in starts.iter().enumerate() {
            let in_window = starts
                .iter()
                .filter(|other| **other >= *start && **other < start + 60_000)
                .count();
            assert!(
                in_window <= 4,
                "request {i}: {in_window} in the minute after it"
            );
        }
        assert_eq!(
            pacer.reserve(1_000_000, u64::MAX),
            Some(0),
            "a request after a pause does not wait"
        );
        assert_eq!(pacer.reserve(1_000_000, u64::MAX), Some(15_000));
        assert_eq!(
            Pacer::new(7).interval_ms,
            8_572,
            "rounded up, never too fast"
        );
    }

    #[test]
    fn nfr5_a_request_whose_slot_is_past_its_deadline_leaves_the_slot_free() {
        let mut pacer = Pacer::new(30);
        assert_eq!(pacer.reserve(0, u64::MAX), Some(0));
        assert_eq!(
            pacer.reserve(500, 1_500),
            None,
            "the next slot, at 2 s, is past the deadline"
        );
        assert_eq!(
            pacer.reserve(500, 2_500),
            Some(1_500),
            "the refused request took no slot"
        );
    }

    /// Records each input with the time of `clock` it was sent at, and answers each with a vector.
    struct Timed {
        clock: Arc<ManualClock>,
        sent: Arc<Mutex<Vec<(i64, String)>>>,
    }

    impl Endpoint for Timed {
        fn post(&self, inputs: &[String], _: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
            let now = self.clock.now_ms();
            let mut sent = self.sent.lock().unwrap();
            sent.extend(inputs.iter().map(|input| (now, input.clone())));
            Ok(inputs.iter().map(|_| vec![1.0]).collect())
        }
    }

    fn at_second(second: i64) -> jiff::Timestamp {
        jiff::Timestamp::from_second(second).unwrap()
    }

    #[test]
    fn nfr5_searches_share_the_limit_with_the_embed_stage_and_do_not_wait_past_their_timeout() {
        let clock = Arc::new(ManualClock::at(at_second(0)));
        let pace = Arc::new(Pace {
            pacer: Some(Mutex::new(Pacer::new(2))),
            clock: clock.clone(),
        });
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut c = config("http://127.0.0.1:1/v1");
        c.requests_per_minute = 2;
        c.query_timeout = Duration::from_secs(3);
        // As in the daemon: the embed stage and the searches each have an embedder, over one pace.
        let embedder = || Embedder {
            pace: pace.clone(),
            ..Embedder::new(
                Box::new(Timed {
                    clock: clock.clone(),
                    sent: sent.clone(),
                }),
                &c,
            )
        };
        let (stage, search) = (embedder(), embedder());

        stage.embed_docs(&["doc 1"]).unwrap();
        assert_eq!(
            search.embed_query("query 1", &search.deadline()),
            Err(EmbedError::Paced),
            "its slot, 30 s away, is past its 3 s"
        );
        assert_eq!(
            search.embed_docs_once(&["check"], &search.deadline()),
            Err(EmbedError::Paced),
            "the model check a search waits for"
        );
        clock.set(at_second(30));
        search.embed_query("query 2", &search.deadline()).unwrap();
        clock.set(at_second(60));
        stage.embed_docs(&["doc 2"]).unwrap();

        let sent = sent.lock().unwrap();
        assert_eq!(
            sent.iter()
                .map(|(_, input)| input.as_str())
                .collect::<Vec<_>>(),
            ["doc 1", "query 2", "doc 2"],
            "a refused search sends nothing and leaves its slot to the next"
        );
        for (at, input) in sent.iter() {
            let in_minute = sent
                .iter()
                .filter(|(other, _)| *other >= *at && *other < at + 60_000)
                .count();
            assert!(
                in_minute <= 2,
                "{input}: {in_minute} in the minute after it"
            );
        }
    }

    #[test]
    fn nfr5_the_embed_stage_waits_for_its_slot() {
        // Slots 1 ms apart on a clock that stands still: the second request has to wait for its own.
        let mut c = config("http://127.0.0.1:1/v1");
        c.requests_per_minute = 60_000;
        let (embedder, seen) = scripted(vec![Ok(vec![vec![1.0]]), Ok(vec![vec![1.0]])], &c);
        let embedder = Embedder {
            pace: Arc::new(Pace {
                pacer: Some(Mutex::new(Pacer::new(c.requests_per_minute))),
                clock: Arc::new(ManualClock::at(at_second(0))),
            }),
            ..embedder
        };
        embedder.embed_docs(&["a"]).unwrap();
        embedder.embed_docs(&["b"]).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    /// Records each input with the timeout of its request, and answers with the next scripted outcome,
    /// then with a vector per input.
    struct Recording {
        outcomes: Mutex<Vec<Result<Vec<Vec<f32>>, EmbedError>>>,
        sent: Arc<Mutex<Vec<(String, Duration)>>>,
    }

    impl Endpoint for Recording {
        fn post(&self, inputs: &[String], timeout: Duration) -> Result<Vec<Vec<f32>>, EmbedError> {
            let mut sent = self.sent.lock().unwrap();
            sent.extend(inputs.iter().map(|input| (input.clone(), timeout)));
            let mut outcomes = self.outcomes.lock().unwrap();
            if outcomes.is_empty() {
                return Ok(inputs.iter().map(|_| vec![1.0]).collect());
            }
            outcomes.remove(0)
        }
    }

    type Sent = Arc<Mutex<Vec<(String, Duration)>>>;

    /// An embedder whose turns are 1 ms apart on a clock that stands still a second after the pace
    /// began, so that the n-th request waits n ms for its turn.
    fn every_millisecond(
        query_timeout: Duration,
        outcomes: Vec<Result<Vec<Vec<f32>>, EmbedError>>,
    ) -> (Embedder, Sent) {
        let mut c = config("http://127.0.0.1:1/v1");
        c.requests_per_minute = 60_000;
        c.query_timeout = query_timeout;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let endpoint = Recording {
            outcomes: Mutex::new(outcomes),
            sent: sent.clone(),
        };
        let embedder = Embedder {
            pace: Arc::new(Pace {
                pacer: Some(Mutex::new(Pacer::new(c.requests_per_minute))),
                clock: Arc::new(ManualClock::at(at_second(1))),
            }),
            ..Embedder::new(Box::new(endpoint), &c).with_retry_base(Duration::from_millis(1))
        };
        (embedder, sent)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn nfr5_a_search_spends_its_timeout_on_the_wait_and_takes_no_turn_at_its_end() {
        let (embedder, sent) = every_millisecond(ms(4), vec![]);
        embedder.embed_docs(&["doc"]).unwrap();
        for query in ["a", "b", "c"] {
            embedder.embed_query(query, &embedder.deadline()).unwrap();
        }
        assert_eq!(
            embedder.embed_query("d", &embedder.deadline()),
            Err(EmbedError::Paced),
            "its turn, 4 ms away, would leave its request no time"
        );
        assert_eq!(
            *sent.lock().unwrap(),
            [
                ("doc".to_string(), Duration::from_secs(10)),
                ("a".to_string(), ms(3)),
                ("b".to_string(), ms(2)),
                ("c".to_string(), ms(1)),
            ],
            "each search's request gets what its wait left of its 4 ms"
        );
    }

    #[test]
    fn nfr5_without_a_limit_no_search_waits_or_is_refused() {
        let mut c = config("http://127.0.0.1:1/v1");
        c.query_timeout = ms(4);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let endpoint = Recording {
            outcomes: Mutex::new(vec![]),
            sent: sent.clone(),
        };
        let embedder = Embedder::new(Box::new(endpoint), &c);
        embedder.embed_docs(&["doc"]).unwrap();
        for query in ["a", "b", "c", "d", "e"] {
            embedder.embed_query(query, &embedder.deadline()).unwrap();
        }
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 6);
        assert!(
            sent[1..].iter().all(|(_, timeout)| *timeout == ms(4)),
            "{sent:?}"
        );
    }

    #[test]
    fn nfr5_a_query_timeout_too_long_for_milliseconds_still_sends() {
        let (embedder, sent) = every_millisecond(Duration::MAX, vec![]);
        embedder.embed_query("a", &embedder.deadline()).unwrap();
        embedder.embed_query("b", &embedder.deadline()).unwrap();
        assert_eq!(
            *sent.lock().unwrap(),
            [
                ("a".to_string(), Duration::MAX),
                ("b".to_string(), Duration::MAX - ms(1))
            ]
        );
    }

    #[test]
    fn nfr5_every_attempt_of_the_embed_stage_takes_a_turn_and_attempts_stop_at_four() {
        let (embedder, sent) = every_millisecond(
            ms(10),
            vec![
                Err(EmbedError::Unreachable("down".into())),
                Err(EmbedError::RateLimited(Duration::ZERO)),
                Err(EmbedError::Server {
                    status: 503,
                    length: 4,
                }),
                Err(EmbedError::RateLimited(Duration::ZERO)),
            ],
        );
        assert_eq!(
            embedder.embed_docs(&["doc"]),
            Err(EmbedError::RateLimited(Duration::ZERO)),
            "the first try and three retries, whatever failed"
        );
        embedder.embed_query("q", &embedder.deadline()).unwrap();
        let sent = sent.lock().unwrap();
        assert_eq!(
            sent.iter()
                .map(|(input, _)| input.as_str())
                .collect::<Vec<_>>(),
            ["doc", "doc", "doc", "doc", "q"]
        );
        assert_eq!(
            sent[4].1,
            ms(6),
            "the search waited 4 ms, behind a turn for each attempt"
        );
    }

    #[test]
    fn r32_a_passing_failure_during_the_probe_gives_no_length_at_all() {
        /// Answers, then loses its connection once in the middle of the bisection.
        struct Flaky(Truncating, Mutex<usize>);
        impl Endpoint for Flaky {
            fn post(
                &self,
                inputs: &[String],
                timeout: Duration,
            ) -> Result<Vec<Vec<f32>>, EmbedError> {
                let mut calls = self.1.lock().unwrap();
                *calls += 1;
                if *calls == 3 {
                    return Err(EmbedError::Unreachable("connection reset".into()));
                }
                drop(calls);
                self.0.post(inputs, timeout)
            }
        }
        let flaky = Flaky(
            Truncating {
                limit: 5000,
                reject: true,
                calls: Mutex::new(0),
            },
            Mutex::new(0),
        );
        let embedder = Embedder::new(Box::new(flaky), &config("http://127.0.0.1:1/v1"));
        let measured = measure_input_chars(&embedder, 16_384, Duration::from_secs(1));
        assert!(
            matches!(measured, Err(EmbedError::Unreachable(_))),
            "{measured:?}"
        );
    }

    #[test]
    fn check_reports_what_the_endpoint_allows() {
        struct Limited(Truncating, usize);
        impl Endpoint for Limited {
            fn post(
                &self,
                inputs: &[String],
                timeout: Duration,
            ) -> Result<Vec<Vec<f32>>, EmbedError> {
                if inputs.len() > self.1 {
                    return Err(EmbedError::TooLarge {
                        status: 413,
                        length: 0,
                    });
                }
                self.0.post(inputs, timeout)
            }
        }
        let endpoint = Limited(
            Truncating {
                limit: 900,
                reject: false,
                calls: Mutex::new(0),
            },
            50,
        );
        let embedder = Embedder::new(Box::new(endpoint), &config("http://127.0.0.1:1/v1"));
        let found = check(&embedder, 4096, 300, 4, Duration::from_secs(1)).unwrap();
        assert_eq!(found.dim, 32);
        assert!(found.model_id.starts_with("test-model/32/"));
        assert!(
            (900 - 64..=900).contains(&found.input_chars),
            "{}",
            found.input_chars
        );
        assert_eq!(found.batch_limit, 32, "the last power of two under 50");
        assert!(found.chunks_per_second > 0.0);
        assert!(
            (found.reproducibility - 1.0).abs() < 1e-6,
            "the fake gives the same vector in any batch"
        );
    }

    #[test]
    fn check_takes_a_batch_size_far_above_the_chunk_length() {
        let embedder = Embedder::new(
            Box::new(Truncating {
                limit: usize::MAX,
                reject: false,
                calls: Mutex::new(0),
            }),
            &config("http://127.0.0.1:1/v1"),
        );
        let found = check(&embedder, 1024, 100, 2048, Duration::from_secs(1)).unwrap();
        assert!(found.chunks_per_second > 0.0);
    }

    #[test]
    fn loopback_addresses() {
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://localhost/v1",
            "http://[::1]:9/v1",
            "https://LOCALHOST:1",
        ] {
            assert!(is_loopback(url), "{url}");
        }
        for url in [
            "http://10.0.0.2:8080/v1",
            "https://embed.example.com/v1",
            "http://localhost.example.com/",
        ] {
            assert!(!is_loopback(url), "{url}");
        }
    }

    /// A one-thread HTTP server that answers each request with the next of `answers` (status, extra
    /// header lines, body) and records each request's head and body.
    pub(crate) fn fake_server(
        answers: Vec<(u16, String, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<(String, String)>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = vec![];
            for (status, headers, body) in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                let mut request_body = vec![0; length];
                reader.read_exact(&mut request_body).unwrap();
                requests.push((head, String::from_utf8(request_body).unwrap()));
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            requests
        });
        (format!("http://{address}/v1"), handle)
    }

    #[test]
    fn the_http_endpoint_speaks_the_openai_embeddings_api() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "secret-key\n").unwrap();
        let answer = r#"{"object":"list","data":[{"index":1,"embedding":[0.0,2.0]},{"index":0,"embedding":[3.0,4.0]}]}"#;
        let (url, server) = fake_server(vec![
            (500, String::new(), "{}".to_string()),
            (200, String::new(), answer.to_string()),
            (429, "Retry-After: 0\r\n".to_string(), "{}".to_string()),
            (200, String::new(), answer.to_string()),
            (413, String::new(), "{}".to_string()),
            (
                400,
                String::new(),
                r#"{"error":"input is too long for the context"}"#.to_string(),
            ),
            (401, String::new(), r#"{"error":"bad key"}"#.to_string()),
        ]);
        let mut c = config(&url);
        c.api_key_file = Some(key);
        let embedder = Embedder::new(Box::new(HttpEndpoint::new(&c).unwrap()), &c)
            .with_retry_base(Duration::from_millis(1));
        let vectors = embedder.embed_docs(&["가", "나"]).unwrap();
        assert_eq!(
            vectors,
            [vec![0.6, 0.8], vec![0.0, 1.0]],
            "ordered by index after a retried 500"
        );
        assert!(
            embedder.embed_docs(&["가", "나"]).is_ok(),
            "429 with Retry-After is waited out"
        );
        assert!(matches!(
            embedder.embed_docs(&["가"]),
            Err(EmbedError::TooLarge { .. })
        ));
        assert!(
            matches!(
                embedder.embed_docs(&["가"]),
                Err(EmbedError::TooLarge { .. })
            ),
            "a 400 that says so"
        );
        assert!(matches!(
            embedder.embed_docs(&["가"]),
            Err(EmbedError::Rejected { status: 401, .. })
        ));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 7);
        let (head, body) = &requests[0];
        assert!(head.starts_with("POST /v1/embeddings "), "{head}");
        assert!(
            head.contains("authorization: Bearer secret-key")
                || head.contains("Authorization: Bearer secret-key"),
            "{head}"
        );
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"model": "test-model", "input": ["가", "나"]})
        );
    }

    #[test]
    fn an_error_answer_leaves_its_status_and_length_but_never_its_body() {
        // Each answer echoes the input, as servers do in their error messages.
        let answers: Vec<(u16, String)> = [
            (401, "bad input"),
            (500, "failed on"),
            (413, "too large"),
            (400, "input is too long"),
        ]
        .into_iter()
        .map(|(status, error)| (status, format!(r#"{{"error":"{error}: 주간 회의록"}}"#)))
        .collect();
        let (url, server) = fake_server(
            answers
                .iter()
                .map(|(status, body)| (*status, String::new(), body.clone()))
                .collect(),
        );
        let endpoint = HttpEndpoint::new(&config(&url)).unwrap();
        for (status, body) in &answers {
            let error = endpoint
                .post(&["주간 회의록".to_string()], Duration::from_secs(10))
                .unwrap_err()
                .to_string();
            assert!(!error.contains("회의록"), "{error}");
            assert!(
                error.contains(&format!("({status})"))
                    && error.contains(&format!("an answer of {} bytes", body.len())),
                "{error}"
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn an_answer_of_another_shape_is_described_without_its_values() {
        // A string where the vector belongs, which echoes the input.
        let body = r#"{"data":[{"embedding":"주간 회의록"}]}"#.to_string();
        let (url, server) = fake_server(vec![(200, String::new(), body.clone())]);
        let endpoint = HttpEndpoint::new(&config(&url)).unwrap();

        let error = endpoint
            .post(&["주간 회의록".to_string()], Duration::from_secs(10))
            .unwrap_err();

        assert!(matches!(error, EmbedError::Invalid(_)), "{error}");
        let error = error.to_string();
        assert!(!error.contains("회의록"), "{error}");
        assert!(
            error.contains(&format!("an answer of {} bytes", body.len()))
                && error.contains("line 1"),
            "{error}"
        );
        server.join().unwrap();
    }
}

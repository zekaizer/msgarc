# Chunking and embedding

## Chunking

Chunking produces the unit of vector search. A single message is too short to carry meaning. Chunking runs as the first step of the embed stage and does not run when embedding is turned off.

- Within a container, items are read in `(ts_ms, seq, id)` order. A session is cut where the gap from the previous item exceeds `chunk.session_gap_minutes`.
- A session longer than `chunk.max_chars` is split at item boundaries (`part_no` increments).
- A chunk also ends where the restriction set changes from one item to the next, so a chunk holds items of one restriction set. A restriction that the endpoint (R29) or a scope (R26) refuses then hides only the chunks of its own items, not the unrestricted conversation around them. Ingest marks a container for re-chunking when the restrictions of one of its items change.
- A single item that exceeds the limit (a long mail) is split at paragraph, line and sentence boundaries, and hard at the limit when a piece has none.
- A chunk also ends where the category changes from one item to the next ([ADR 0010](../adr/0010-items-carry-a-category-that-plugins-assign-from-the-record.md)), so a chunk holds items of one category, its name included. A search restricted by category is then exact for chunks as it is for items. Ingest marks a container for re-chunking when the category of one of its items changes; a chunk whose text stays the same keeps its vector.
- Deleted items are not put into chunks, and neither are items of the class `noise`: nothing of them is embedded, and they are found by keyword only. The gap between two items is measured between the items that go into chunks, so a `noise` item neither ends a session nor holds one together.
- There is no overlap. Whether it is needed is decided by evaluation.

The chunk text (the embedding input) has the following format.

```text
[chat-main / Family chat / 2026-11-27]
Hong Gildong: Sharing the weekly meeting materials
Kim Cheolsu: Got it
```

- A line is `sender: text`, or `sender: [title] text` for an item with a title. The header's date is the local date of the first item.
- A chunk is at most `max_chars` plus 200 characters long. The header cuts the source name to 40 characters and the container name to 100. Before each piece of a split item, the sender is cut to 40 characters and the title to `max_chars / 4`.
- `text_hash` is the blake3 of the text format version and the chunk text. The text format version changes only when the text built from the same items changes; `chunker_version` also changes when only the grouping rules change, and a chunk whose text stays the same then keeps its vector. The chunk text is not stored. To embed a chunk, the stage runs the same rules on the chunk's items and takes the piece whose hash is the stored one; this also finds the right piece of a split item. Within one batch the rules run once for each set of items, so the pieces of a split item in a batch cost one run, and splitting an item takes time linear in its length.
- Re-chunking: if a container's `dirty_from_ms` is T, the chunks from the start of the session that contains the item just before T through the end of the container are deleted and rebuilt, and then the mark is cleared. One container is one transaction. The session start is the first point, scanning backward from T, where the gap exceeds the limit.
- Re-chunking changes the ids of chunk rows. A chunk with the same content has the same `text_hash` and reuses its vector. Nothing therefore depends on chunk ids.
- A fingerprint of the chunking settings (`session_gap_minutes`, `max_chars`, `chunker_version`, the time zone) is kept in `meta`. When the fingerprint changes, the embed stage re-chunks every container. A chunk with the same content has the same `text_hash`, so its vector is not requested again.

## Embedding

### Optional feature (R23)

- With `[embed] enabled = false`, the embed stage (including re-chunking) is skipped, the endpoint is not called, and search uses keywords only. `semantic` in the search response is `"disabled"`.
- Embedding is a configuration setting, not a build option. There is one host executable.
- Ingest records `dirty_from_ms` regardless of the embedding setting. When embedding is turned on later, the next embed stage chunks and embeds all pending containers. Ingest and index do not need to run again.
- When embedding is turned on and then off, `chunks` and `vecs` remain. Turning it on again continues from them.

### Serving only (C6, D3)

The host does not load a model in its own process. It obtains embeddings by calling a served endpoint over HTTP. A model served on a shared server and a model served on the local machine are used the same way. Only the address in the configuration differs.

| Deployment | Endpoint | Notes |
|---|---|---|
| Shared serving | Address of the shared server | The operator decides the model |
| Local serving | Loopback address | A serving program such as the llama.cpp server runs on the same machine. The host does not start or stop it |

- Gained: the model runtime, GPU build options and model download are removed from the host. Changing the model becomes a configuration change. Query embedding during the day is the same call.
- Paid: embedding and semantic search depend on the endpoint being up. Message content leaves for the endpoint.
- The endpoint is assumed to be an OpenAI-compatible embeddings API (`POST <base_url>/embeddings`). The request is a model name and an array of strings; the response is an array of vectors in input order. Whether the shared serving API has this form is not verified (U7). If it differs, one more `Embedder` implementation is added.

```toml
[embed]
enabled             = true
base_url            = "http://127.0.0.1:8080/v1"   # shared server or a local serving process
model               = "qwen3-embedding-0.6b"       # the name the endpoint expects
api_key_file        = ""                           # optional; a file that holds the key
ca_file             = ""                           # optional; extra CA for a TLS endpoint with a private CA
query_prefix        = ""                           # model-specific, e.g. an instruction line
doc_prefix          = ""
dim                 = 0                            # 0: as returned. N: keep the first N dims (MRL models only)
batch_size          = 16
concurrency         = 1                            # parallel requests during the embed stage
requests_per_minute = 0                            # 0: no limit
max_runtime_minutes = 0                            # 0: run until done
timeout_seconds     = 60                           # per document request
query_timeout_ms    = 3000                         # per search; keyword results are returned on a miss
index_idle_minutes  = 10                           # drop the in-memory index after this long without semantic search
clearances        = []                           # restrictions that may be sent to this endpoint
```

### Embedder contract

```rust
pub trait Embedder: Send + Sync {
    /// Identifies the vector space: model name, dim, prefixes.
    /// Vectors with different ids are never compared.
    fn model_id(&self) -> &str;
    fn dim(&self) -> usize;
    /// One L2-normalized vector per input, in input order.
    fn embed_docs(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;
    /// Applies the model's query-side formatting (instruction or prefix).
    fn embed_query(&self, text: &str) -> Result<Vec<f32>>;
}
```

- In the code the contract is split in two. `embed::Endpoint` is one request, with no retries; `HttpEndpoint` on ureq is its one implementation, and tests inject fakes. `embed::Embedder` wraps an endpoint with the prefixes, the request rate, the retries, the normalization, the `dim` cut and `model_id`. The daemon's embedders share one `embed::Pace`, the turns of `requests_per_minute`.
- Documents and queries are separate because the query-side format differs per model. Qwen3 adds an instruction to queries only, and the e5 family uses the `query:` and `passage:` prefixes. The OpenAI-compatible API does not distinguish queries from documents, so the host prepends `query_prefix` and `doc_prefix` before sending.
- `model_id` is built from the model name, the dimension, and a hash of the two prefixes. Example: `qwen3-embedding-0.6b/1024/3f9a`. If any of them changes, it is treated as a different space, except a dimension that the endpoint changes while `dim = 0`: that is a model change ([R30](#model-change-detection-r30)).
- The dimension is read from the first response. If `dim` is set, the host keeps only the first N dimensions and normalizes again. This reduction is used only with models trained for dimension reduction (MRL).
- The host L2-normalizes the vectors it receives. It does not rely on the server normalizing them.
- The response is validated. The number of vectors must equal the number of inputs, the dimension must be constant, and the values must be finite. On a mismatch the batch fails.

### Endpoint probing (R32)

The serving side decides the model, so the host does not know the model's limits in advance. It measures them by sending requests to the endpoint. `msgarc embed check` measures and reports the items below. The embed stage also measures the input length the first time it uses a new `model_id`.

| Item | How it is measured | Used for |
|---|---|---|
| Dimension | Embed one sentence | `model_id`, the index |
| Usable input length | Embed a long text made of distinct Korean words, varying the length taken from the front | The `chunk.max_chars` check |
| Batch limit | Send requests with increasing batch size | `batch_size` |
| Throughput | Embed several texts of chunk length | Estimating backfill time |
| Reproducibility | Embed the same text twice, placed in different batches | The threshold for model change detection |

The input length is measured as follows.

- If cutting the last 32 characters of the text leaves the vector unchanged, the server truncated the input before that point. If the request ends in an error, the server rejected the long input. The host finds the boundary by binary search up to 16,384 characters. When n characters give another vector than their first n - 32, at least n - 32 are read: the stored value is that lower bound, at most 64 characters below the real one.
- This measurement is needed because a server that silently truncates long input leaves the tail of a chunk out of the vector. There is no error, so there is no other way to know.
- At start, the embed stage compares `chunk.max_chars` plus a 200-character allowance for the header and the length of `doc_prefix` against the measured length. If it exceeds the measured length, the stage ends in failure and reports that `chunk.max_chars` must be reduced. Vectors made from truncated input are not stored.
- The measured values are stored in `meta` per `model_id`.
- The algorithm is verified with a fake endpoint. Against a server that truncates at 512 tokens (768 characters) and a server that rejects, it found 766 and 734 characters respectively, in 24 and 16 calls.
- Random Korean words are assumed to use more tokens than real conversation. If so, the measured value comes out smaller than the real one, which is the safe side.

### Model change detection (R30)

Shared serving can swap the model under the same name. When vectors from different models mix, ranking breaks silently.

- At start, the embed stage embeds a few fixed sentences and compares them with the vectors stored in `meta`. If none are stored, it stores them.
- If the cosine is below 0.99, that `model_id` is marked as changed. Against the local llama.cpp server with Qwen3-Embedding-0.6B the same text alone and inside a batch had cosine 0.9996, so 0.99 leaves room for batching noise and still catches a different model.
- With `dim = 0` the endpoint decides the dimension. When the stored `model_id` names the same model and prefixes with another dimension than the endpoint now answers with, the stage marks the stored `model_id` as changed before it stores anything for the new one. `meta` keeps the `dim` setting that the stored `model_id` was made with, so that setting `dim` in the configuration still makes a different space, which the stage embeds without `--reembed`. An archive from before that setting was kept counts as made with `dim = 0`.
- Once marked as changed, the embed stage ends in failure, semantic search falls back to `unavailable`, and `status` shows the reason.
- `msgarc run embed --reembed` deletes the vectors of that `model_id` and builds them again; after a change of dimension it builds those of the new `model_id`. They are not rebuilt automatically, so that a full re-embedding load is never put on a shared server without the user knowing.
- The vectors of a `model_id` marked as changed, and its mark, are deleted in the transaction that stores the first new vectors of another `model_id`, such as the first batch after a change of dimension. Until then they stay, so a re-embedding that stops before its first batch leaves them. Its stored fixed sentences stay as well, so the comparison still holds if the endpoint serves that `model_id` again.
- The daemon makes the same comparison before the first semantic search after startup and after each job that ran the embed stage, in one request, and keeps the result until the next such job. A comparison that is not answered, or not sent for want of a turn, is made again by the next search. With `dim = 0` the endpoint can answer it with another dimension than the stored vectors have: that is a changed model, whatever the cosine of the dimensions both have.

### Content sent to the endpoint (R29)

- The embed stage sends chunk text to the endpoint, and search sends the search query.
- `embed.clearances` follows the same rules as the scope's `clearances` (see [Scopes and restrictions](mcp.md#scopes-and-restrictions-r26)). The host does not send a chunk that contains an item with a restriction that is not allowed. Such a chunk is found by keyword search only. Chunks end where restrictions change, so this withholds the restricted items, not their unrestricted neighbours.
- Chunks of a source that is no longer in the configuration are not sent: its configuration restrictions are no longer known. Its vectors already stored stay.
- The default `[]` sends only items without a restriction.
- To keep private conversations from going to the shared server, put a restriction on that source and do not list it in `clearances`.
- There is one endpoint. Routing to different endpoints by restriction is not supported.
- Content already sent cannot be taken back. Adding a restriction later blocks only the transfers after that.

### Embed stage behavior

1. Check for a model change. If the model changed, the stage ends in failure here.
2. Check the input length. For a new `model_id`, measure it first.
3. Re-chunk the containers that have `dirty_from_ms` (see [Chunking](#chunking)).
4. Among the `text_hash` values that have no vector for the active `model_id`, find the chunks that may be sent to the endpoint. Process the most recent chunks first.
5. Build chunk text for `batch_size` chunks at a time, send the request, and insert into `vecs` in one transaction per batch.
6. Between batches, check for cancellation and the runtime limit. A rerun after an interruption processes only what is left (R10).
7. When done, drop the vector index held in memory. The next semantic search loads it again.
8. Vectors that no chunk references are deleted at the end of the stage.

Re-chunking is in the same stage as embedding, so running only `msgarc run embed` never embeds modified or deleted items with old chunks.

A failed request is handled as follows.

- Connection failure, timeout and 5xx are retried up to 3 times with increasing intervals. If the request still fails, the stage ends in failure. Stored batches remain, and the scheduler runs the stage again after `retry_after_minutes`.
- 429 is retried after waiting for the `Retry-After` of the response.
- On a response saying the batch is too large, the batch size is halved for the rest of that run.
- Other 4xx responses are not retried. When a batch is refused, its chunks are sent one by one; a chunk the endpoint refuses alone is skipped, counted in the run's report, and tried again on the next run.
- The error of a refused or failed request gives the status and the length of the answer in bytes, never its body: a server may echo the chunk text or the query there, and the error goes to `job_runs`, `daemon.log` and `status`. An answer of success that is not JSON of the expected shape is described by its length and the line and column where it went wrong, without the values it holds.

### Backfill and request rate (NFR5)

When embedding is first turned on, all accumulated chunks have to be sent. On a shared server this work is a burden on other users.

- The most recent chunks are sent first. Even if the backfill takes several days, recent conversations enter semantic search first.
- Requests go one at a time; `concurrency` accepts only 1, since parallel requests are not built.
- If `requests_per_minute` is set, the host keeps the requests per minute at or below it, those of the embed stage and of searches together. The embed stage waits for its turn; a search waits only as long as `query_timeout_ms` allows ([Availability](#availability)).
- If `max_runtime_minutes` is set, the stage stops after that time. The next run continues. This is used to restrict server use to night hours.
- `status` shows the model, the number of remaining chunks, the chunks per minute of the last run that embedded any, and why semantic search is unavailable: a changed model, else the reason the last semantic search answered with keyword results only, such as a refusal of the endpoint, a timeout, no turn under `requests_per_minute` or a failed read of the vectors. That reason stays until a search ranks by meaning again ([Availability](#availability)).

### Availability

- If the endpoint does not respond, search falls back to keyword only (`unavailable`).
- A query vector whose dimension differs from that of the index is not compared with it: search falls back to keyword only (`unavailable`).
- The time limit for query embedding is `query_timeout_ms`. Past it, only keyword results are returned.
- The limit is one per search, counted from the start of its semantic half: the model check a search waits for and its query share it, each with its wait for a turn under `requests_per_minute`, and the query gets what the check left. When the next turn comes later than what is left, or nothing is left, nothing is sent: the search answers at once with keyword results (`unavailable`), and the turn stays free for the requests after it. Loading the vector index after the query vector is not part of the limit ([Vector index](#vector-index)).
- When the turns are at least `query_timeout_ms` apart (60,000 / `requests_per_minute` ms, rounded up; 20 requests a minute or fewer at the default 3,000 ms), the search that makes the model comparison answers with keyword results, although the model is the same: the comparison takes a turn, and the query's turn is the next one. The searches after it need only the query's turn, and get it once they come more than the interval less `query_timeout_ms` after the comparison's turn: 57 s at one request a minute. What counts is time, not the number of searches, since a refused search takes no turn. After a job that ran the embed stage, the comparison's own turn is at the earliest the one after the stage's last request. A query whose vector is kept needs no turn.
- At such a rate, an embed stage with chunks left to send takes its next turn as soon as a request returns. A search between two of its requests then gets no turn, and one during a request only when that request has run longer than the interval less `query_timeout_ms`.
- The daemon writes the reason a search answered with keyword results only to `daemon.log`, once for a reason that repeats from search to search: a search with another reason, or one that ranked by meaning, comes before the same reason is written again. `status` shows the last such reason.
- The daemon keeps the vectors of the 256 most recent queries in memory. An LLM agent searches for the same query several times. The cache is cleared when `model_id` changes.
- With local serving on a laptop, the serving program must be running at the scheduled time. If it is not, the embed stage is recorded as failed and the scheduler retries.

### Network

- The API key is read from the file that `api_key_file` points to and sent in the `Authorization: Bearer` header. It is not kept in the configuration file or in environment variables.
- For a TLS endpoint signed by a private certificate authority, `ca_file` adds that certificate.
- If `base_url` is a loopback address, proxy environment variables are ignored and the connection is direct. This prevents system-wide proxy settings from sending local serving calls to the proxy.
- If `base_url` is not loopback and starts with `http://`, the daemon warns at startup.

### Vector storage

Vectors are kept in `vecs` as f32 BLOBs. This is the canonical data, and it is in the same file as the main database. The alternatives below were measured and not adopted.

| Alternative | Measured result | Decision |
|---|---|---|
| Change `vecs` to a rowid table with a UNIQUE index | At 50,000 rows: file 233.1 MB vs 234.4 MB, full read 153 ms vs 100 ms, single lookup 6 µs vs 10 µs | No difference. Keep as is |
| Increase the page size | File 2.0x at 8192, 4.0x at 16384 | Keep 4096 |
| Move the vectors to a separate database file | Large pages gave no benefit | No reason to split the file |
| Store as float16 | File is half the size. recall@10 0.996 with proxy vectors | Keep f32. Revisit if disk becomes a problem |

- A 1024-dimension f32 vector is 4,096 bytes. Storage overhead was 14.5%.
- Measurement conditions: SQLite 3.53.1, 50,000 rows of 1024 dimensions, WAL.

### Vector index

The daemon loads the index into memory when the first semantic search arrives and drops it after `index_idle_minutes` without a semantic search. While there are no searches, the daemon does not hold vectors in memory.

The index is two tables.

| Table | One row | Content |
|---|---|---|
| Vector table | One `text_hash` | The vector reduced to int8, and its scale |
| Chunk table | One chunk | Position in the vector table, `source_id`, `container_id`, `ts_start`, `ts_end` |

- Vectors are loaded reduced to int8. For each vector the largest absolute value is mapped to 127, and that scale is kept with it. Memory is a quarter of f32. 100,000 chunks at 1024 dimensions take 102 MB.
- Exact ranking is redone with the f32 vectors in the database. int8 is used only to pick candidates.

Search proceeds in the following order.

1. Select the chunks that satisfy the conditions from the chunk table. Chunks of sources blocked by the scope are removed, and the source, source kind, container and time range filters are applied, the time range to the span of the chunk. This step completes in memory.
2. Score only the vectors of the selected chunks, with an int8 dot product.
3. Take candidates 200 at a time in score order and check them in the database. Chunks that contain a hidden item are removed, a chunk is kept only when one of its items meets the time range, sender, recipient and folder filters at once, and the score is recomputed with the f32 vector. That item, the first in container order, is the anchor of a hit that the chunk makes by meaning alone ([Search](search.md#procedure), step 5).
4. Repeat step 3 until 100 chunks have passed or the candidates run out.

The reasons for this order are as follows.

- Filters are applied before scoring. If filtering happened after taking the top 100, results would dry up in a scope where many chunks are hidden. With proxy vectors, when 90% of the chunks were hidden, an average of 9.6 and a minimum of 2 of the top 100 remained. Collecting 100 visible chunks required going down to rank 1,012 on average.
- The top 10 selected with int8 alone had recall@10 of 0.988. Rescoring the top 20 or more with f32 gave 1.000. Binary quantization, which keeps only the sign, reached 0.964 even when rescoring 400, so it is not used.
- The benefit of int8 is memory. Speed was similar. A single-threaded full scan took 37.9 ms for f32 and 32.1 ms for int8 at 100,000 vectors, and 110.1 ms and 96.5 ms at 300,000.
- Loading the index takes about 0.1 seconds per 50,000 vectors. This is the measured time to read them from SQLite.
- When the embed stage finishes, the index is dropped and loaded again on the next search. There is no incremental update. A search that began before the drop reads the archive as it was before the stage ended: the index it loads serves that search alone and is not kept.
- The means that reduces memory and time the most is dimension reduction (`dim`). Both are proportional to the dimension.

Measurement conditions and limits are as follows.

- The rescoring and hidden-chunk experiments used proxy vectors: 384-dimension LSA vectors of 47,000 local documents, and 500 queries.
- With real-model vectors (Qwen3-Embedding-0.6B, 1024 dimensions), the int8 scan with f32 rescoring returned the exact top 10 for every query: 44 queries over 366 chunks of the synthetic corpus and 1,978 over 879 chunks of LoCoMo, measured by `msgarc eval`.
- Scan time was measured with a plain loop written in C, built with `-O3 -march=native`, on a 2.1 GHz Xeon virtual machine, at 1024 dimensions.

The following are not used.

- sqlite-vec: the crate is at 0.1.x and registering it needs `unsafe`. R9 (the database opens with the CLI without extensions) also has to hold.
- Approximate nearest neighbor indexes (HNSW and the like): a full scan takes 0.1 seconds up to 300,000 chunks. In a search with filters and a scope, a full scan does not miss results. Revisit when chunks exceed 1,000,000.

### Needs verification

- The model name, API format, authentication method, input length limit and rate limit of shared serving (U7).
- Per-model settings for local serving. Qwen3 needs matching last-token pooling and query instruction. This is checked by comparing cosines against sentence-transformers results for a few sentences.
- The GPU memory of the local serving machine and the actual usage of the candidate models (U2).
- The time it takes to embed one day's worth of chunks. On CPU (16 threads), a local llama.cpp server embedded 0.6 chunks of 1,200 characters per second; the share of one day depends on the volume (U1).
- The wording of the query prefix is chosen by evaluation. The measurements used `Instruct: Given a question, retrieve the messages that answer it\nQuery:` without comparing others.

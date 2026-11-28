---
status: accepted
date: 2026-11-28
---

# Get embeddings from an OpenAI-compatible HTTP endpoint, called with ureq

## Context and Problem Statement

Semantic search (R5) needs an embedding model. The model runs either on a server shared with other users or on the local machine, and which model the shared server serves is decided by its operator (C6, D3). The host must stay one static binary per platform and must work without embedding (R23). The model's input limit, batch limit and even identity can change without notice, and a server that silently truncates long input gives vectors that miss the end of a chunk (R30, R32). Where do the vectors come from, and how does the host call it?

## Decision Drivers

- No model runtime, GPU build or model download inside the host.
- Shared and local serving are used the same way; only the address differs.
- The host can measure the endpoint's limits and notice a model change from the outside.
- The embed stage runs on the job runner thread, which is synchronous.
- TLS with an extra private CA, an API key from a file, no proxy for loopback.

## Considered Options

- An OpenAI-compatible `POST <base_url>/embeddings` endpoint, called with ureq
- The same endpoint, called with reqwest
- A model run inside the host (ONNX Runtime or candle)

## Decision Outcome

Chosen option: "An OpenAI-compatible `POST <base_url>/embeddings` endpoint, called with ureq", because it keeps every model concern on the serving side, the llama.cpp server and the common embedding servers speak it, and ureq is a blocking client that fits the job runner without a second async runtime.

The contract the host relies on:

- Request: `{"model": <name>, "input": [<text>, ...]}`, with `Authorization: Bearer <key>` when `api_key_file` is set.
- Response: `{"data": [{"index": i, "embedding": [f32, ...]}, ...]}`, one vector per input. The host orders the vectors by `index`, requires one per input, one dimension and finite values, and L2-normalizes them itself.
- Queries and documents go through the same call. The host prepends `query_prefix` or `doc_prefix`, since the API does not tell them apart.
- `model_id` = model name, dimension and a hash of the prefixes. Vectors of different `model_id` are never compared.
- 5xx, timeouts and connection failures are retried; 429 waits for `Retry-After`; a 413 or a message saying the batch is too large halves the batch; other 4xx skip the chunk.

### Consequences

- Good, because changing the model is a configuration change, and local serving is the same call as shared serving.
- Good, because ureq uses rustls, so the static musl and MSVC builds need no system TLS library.
- Bad, because semantic search depends on the endpoint being up; search falls back to keywords (`semantic: unavailable`).
- Bad, because chunk text and queries leave the machine for the endpoint. `embed.allow_labels` limits what is sent (R29).
- Bad, because the API has no way to ask for the model's limits or identity; the host measures them (`msgarc embed check`) and compares fixed sentences on every run.
- The overview's dependency table named reqwest; ureq replaces it.

### Confirmation

The R29, R30, R32 and NFR5 tests in [testing.md](../design/testing.md) run the HTTP client against fake endpoints. `msgarc embed check` was run against a llama.cpp server with Qwen3-Embedding-0.6B.

## Pros and Cons of the Options

### reqwest

- Good, because it is the most used Rust HTTP client.
- Bad, because its blocking mode starts a tokio runtime of its own inside the job runner thread, and it brings hyper's client stack in addition to the server stack already present.

### A model run inside the host

- Good, because no endpoint has to run and nothing leaves the machine.
- Bad, because the host would ship a model runtime, deal with GPU builds and download models, which C6 excludes, and the shared server could not be used.

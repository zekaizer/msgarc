# Semantic search and the embed stage

With `[embed]` in the configuration, `msgarc run` adds the embed stage: it chunks the conversations, sends the chunks that `embed.clearances` allows to an OpenAI-compatible endpoint, and stores their vectors. `search` then fuses the keyword and semantic rankings, so a question in other words finds the conversation. `msgarc embed check` measures an endpoint, `msgarc eval` scores the three rankings, and `msgarc run embed --reembed` builds the vectors again.

## Sub-features

- `embed-stage` chunks the seed, ending a chunk where the restrictions change, and embeds only the chunks with no restriction that `embed.clearances` blocks (R29).
- `embed-status` shows the model, the chunks without a vector and the last run's rate in `status`.
- `semantic-hit` finds a chunk that shares no word with the query, `matched: ["semantic"]`, and reports `semantic: ok`.
- `semantic-off` gives keyword hits only and `semantic: disabled` with `"semantic": false`.
- `fused-hit` marks a hit that both rankings found `matched: ["keyword", "semantic"]`.
- `embed-check` reports the endpoint's dimension, input length, batch limit, throughput and reproducibility.
- `eval` scores keyword, semantic and hybrid search for a question file and checks the vector index against an exact scan.
- `reembed` deletes the model's vectors and embeds again.

## How to get to it (user POV)

- Add `[embed]` with `base_url` and `model` to the configuration and run `msgarc run --wait`, or `msgarc run embed [--reembed] --wait`.
- Run `msgarc status`, `msgarc embed check`, `msgarc eval --queries FILE` in a terminal.
- An MCP client calls `search` over stdio or HTTP; the CLI `msgarc search` uses the same fusion but prints neither `semantic` nor `matched`.

## Driving it with verify.sh

Preconditions:

- An OpenAI-compatible embeddings endpoint the user runs. The one measured here is the local llama.cpp server of `eval/README.md` ("Semantic search"), with Qwen3-Embedding-0.6B at `http://127.0.0.1:8090/v1`. `curl -s -m 5 http://127.0.0.1:8090/v1/models` answers when it is up. Without one, this feature is unreachable: report it so, with that command and its result.
- An instance of its own: `RUN=$(VERIFY_EMBED_URL=http://127.0.0.1:8090/v1 $V up)`, then `$V doctor "$RUN"` with the two embed lines `ok`. The first embed run of an instance measures the endpoint's input length: on the CPU server it took two minutes once and a few seconds right after another run had sent the same probes.

- **Embed stage.** Read `target/verify-msgarc/$RUN/up.txt`. It ends with `embed: 2 chunks`. Run `python3 -I -c 'import sqlite3,sys; [print(r) for r in sqlite3.connect("file:"+sys.argv[1]+"?mode=ro",uri=True).execute("SELECT k.container_id, (SELECT group_concat(item_id) FROM chunk_items WHERE chunk_id=k.id), EXISTS(SELECT 1 FROM vecs v WHERE v.text_hash=k.text_hash) FROM chunks k ORDER BY 1, k.ts_start")]' "/tmp/msgarc-verify-$RUN/data/archive.db"`. It prints `(1, '1,2,3,4', 1)`, `(1, '5', 0)`, `(2, '6,7', 1)`, `(3, '8', 0)`: the `corp` item `c5` has a chunk of its own, which was not sent, and the `work-mail` chunk is `corp` as a whole.
- **Status.** Run `$V cli "$RUN" sem-status -- status`. The line after the pid is `embed: qwen3-embedding-0.6b/1024/<hash>, 0 chunks without a vector, last run <rate> chunks per minute`, with no `warning: semantic search is unavailable` line, and there is a `last: embed ok (cli) at ..., 2 chunks` line.
- **Other words.** Run `$V mcp "$RUN" sem-paraphrase stdio new` with the steps `call search {"query": "식구들과 식사 약속"}`, `call search {"query": "식구들과 식사 약속", "semantic": false}` and `call search {"query": "회의"}`. The first answer has `semantic: ok` and starts with anchor 6, `matched: ["semantic"]`, lines 6 and 7; the second hit is anchor 1, `matched: ["semantic"]`, lines 1 to 4. The second answer has `semantic: disabled` and no hits. The third has two hits: anchor 6, then anchor 3 with lines 1 to 4, both `matched: ["keyword", "semantic"]`: the keyword items 1, 2 and 3 count as their chunk.
- **Endpoint check.** Run `$V cli "$RUN" sem-embed-check -- embed check`. Exit 0 after two and a half minutes on the CPU server; `dimension: 1024`, `input read to its end: 5482 characters`, `batch limit: 256 or more`, `reproducibility: cosine 0.9996 ...` and `ok: chunks of 1400 characters with their header fit`.
- **Evaluation.** Write `target/verify-msgarc/$RUN/sem-questions.jsonl` with the two lines `{"id": "p1", "type": "paraphrase", "search": {"query": "식구들과 식사 약속"}, "relevant": [{"source": "chat-main", "id": "f2"}], "scope": "cloud"}` and `{"id": "k1", "type": "keyword", "search": {"query": "대회의실"}, "relevant": [{"source": "chat-main", "id": "c3"}], "scope": "cloud"}`, then run `$V cli "$RUN" sem-eval -- eval --queries "$PWD/target/verify-msgarc/$RUN/sem-questions.jsonl"`. In the table, `paraphrase keyword` has lines recall `0.000` and `paraphrase semantic` `1.000`; `keyword semantic` has `1.000`, because `c3` sits in the sent chunk of `c1`…`c4`; `all hybrid` has `1.000`. The last line is `vector index: the int8 scan with f32 rescoring holds 1.000 of the exact top 10, over 2 query vectors`.
- **Embed again.** Run `$V cli "$RUN" sem-reembed -- run embed --reembed --wait`. Exit 0, `embed: 2 chunks`, after two minutes on the CPU server (it measures the input length again); the `sem-paraphrase` search still answers `semantic: ok`.
- **Audit.** Run `$V logs "$RUN"`. `audit.log` has `via=cli scope=(per question) tool=eval results=2` (the number of questions) besides the search lines; no line holds a query.
- **Cleanup.** Run `$V down "$RUN"`.

## Gotchas

- The seed has two vectors. Every query's semantic ranking therefore holds both sent chunks, whatever the query. The proof of meaning is the paraphrase hit at the top against the empty keyword answer, not the ranking of unrelated queries.
- The `[embed]` that `up` writes has no `clearances`, which defaults to `[]`. `c5` is therefore never found by meaning, in any scope; `internal` still finds it by keyword.
- A run against an endpoint that does not answer ends `embed: failed, 0 chunks embedded: ...`, and `up` then removes the instance and keeps `up.txt`, `audit.log` and `daemon.log`. Check the endpoint with `curl` first.
- Proving a changed model (R30) needs another model served under the same name, and an endpoint that goes away mid-run needs control of the server; neither is in this map. `crates/msgarc-cli/tests/phase4.rs` covers both with a fake endpoint.
- On a CPU server, `embed check` and `--reembed` take minutes, and so can `up`. Run one instance for this feature and drive the steps on it in order.

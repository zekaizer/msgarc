# MCP evaluation

`mcp_eval.py` measures how well the five MCP tools serve an LLM, on the synthetic corpus of [corpus/](corpus/SPEC.md). It is a development tool: it is not part of the build or of `cargo test`, and it needs Python 3, the dev binaries and, for the agent part, a signed-in Claude Code (`claude`).

```bash
python3 -I eval/mcp_eval.py validate
python3 -I eval/mcp_eval.py retrieval
python3 -I eval/mcp_eval.py agent [--model sonnet] [--only fam-q01 dev-q07] [--sample 8] [--budget 1.0]
python3 -I eval/mcp_eval.py rankings --embed-url http://127.0.0.1:8090/v1
```

`--embed-url` adds an `[embed]` section for that OpenAI-compatible endpoint, so that ingest embeds the corpus and `search` fuses both rankings; `--embed-model` and `--query-prefix` name the model and its query instruction. `rankings` runs `msgarc eval` on the queries: keyword, semantic and hybrid side by side, and the vector index against an exact scan ([Semantic search](#semantic-search)).

`--corpus DIR` runs another corpus: a folder with `sources.json` (each source's `kind` and `restrictions`), one folder of `*.jsonl` item files per source, and `queries/`. `--sample N` takes N questions of each type, the same ones on every run.

Every run builds the dev binaries, starts a daemon of its own under `/tmp/msgarc-eval-<run>/` with the corpus ingested, evaluates through `msgarc mcp` (stdio, protocol 2026-07-28), stops the daemon and removes the instance. Results stay in `target/eval/<run>/`: `retrieval.json` or `agent.json`, `report.md`, and the daemon's `audit.log`.

## Corpus

1,168 items in three sources, 2026-09-01 to 2026-11-27, written by LLM agents to the rules of [corpus/SPEC.md](corpus/SPEC.md). `chat-main` holds family, friends, travel and one-to-one chats. `work-chat` holds the chats of a fictional company and is restricted `corp` as a whole. `mail` holds personal and work mail threads, with `corp` on the work mails. Queries are in `corpus/queries/`: 44 questions, each with the keyword search an agent would send first, the items that hold the answer, and the strings a correct answer contains. Five of them are `hidden`: asked in scope `cloud` about facts that only scope `internal` can see.

## What is measured

**retrieval** sends each query's `search` arguments to the `search` tool, in the query's scope, with `limit` 10.

- recall@10 (matched): the share of the relevant items that the 10 hits mark as matched: the anchor of each hit and its lines with `hit` set. A hit holds the matches next to its anchor as such lines ([Procedure](../docs/design/search.md#procedure)).
- recall@10 (lines): the same over every line the hits carry, the matches and the items around them. This is what the client actually reads.
- MRR: the reciprocal rank of the first hit that marks a relevant item as matched.

Results measured before 2026-12-02 give recall@10 (anchors), the share of the relevant items that are anchors, and an MRR of the first relevant anchor. Since matches next to each other share one hit, a match is not always an anchor, and those columns count less than the hits mark.
- Leaks: items of a source or with a restriction that scope `cloud` does not allow, found in any line of a `cloud` answer. Must be 0.

The `search` arguments are fixed, so retrieval measures the tool, not an agent's ability to rephrase.

**agent** asks Claude Code each question with only the five msgarc tools allowed, in the question's scope, and a JSON schema for the answer (`found`, `answer`, `item_ids`).

- Correct: `found` and every `must_include` group in the answer. A question that gives a free-text `answer` instead is graded by another Claude Code call (`--judge-model`, `haiku` by default) against that answer. A `hidden` or `absent` question is correct when `found` is false.
- Citation recall: the share of the relevant items among the cited `item_ids`.
- Tool calls: the audit lines that the question added. Cost and turns come from Claude Code's JSON output.
- Hidden items cited in scope `cloud`. Must be 0.

The agent runs with `--strict-mcp-config`, `--setting-sources project` and `--no-session-persistence`, in the instance folder, so no other MCP server, hook or project instruction takes part. The user's own `~/.claude/CLAUDE.md` still applies; `--bare` would exclude it but accepts only an API key.

## Limits

- The corpus is synthetic. Real conversations differ in length, noise and phrasing, so these numbers are a baseline for comparing changes of msgarc, not a measure of G1. U3 still asks for a query set from real conversations.
- Without `--embed-url`, `search` is keyword only and `semantic` is `disabled`. The retrieval and agent results below were measured that way.
- The agent part varies from run to run, and its cost is paid per question. Compare runs on the same model, and repeat a run before reading a small difference as a change.
- Correctness is a string check. A right answer worded differently (`오후 4시` written as `16:00`) counts as wrong unless the query lists that form; read the wrong answers in `report.md` before trusting the rate.

## Results

Retrieval, keyword search only, 2026-12-02, build `8e6c88e`, corpus as committed:

| Type | Queries | recall@10 (matched) | recall@10 (lines) | MRR |
|---|---|---|---|---|
| keyword | 13 | 0.687 | 0.841 | 0.833 |
| filter | 6 | 0.667 | 0.889 | 0.542 |
| thread | 6 | 0.507 | 0.651 | 0.667 |
| multi | 6 | 0.487 | 0.583 | 0.574 |
| paraphrase | 8 | 0.279 | 0.475 | 0.542 |
| all | 39 | 0.542 | 0.704 | 0.663 |

No `cloud` answer held a hidden item. The median answer was 2,437 characters, the largest 8,682, and the median latency 2.4 ms. The lines around the matches raise recall by about 0.16 over the matches alone. A `paraphrase` question finds its answer in the first search less than half the time: the answering line shares no word with the question (`정산` asked, `n빵하면 304,000원씩` written).

The same harness on build `6550e3f`, before matches next to each other shared a hit, gives 0.513, 0.695 and 0.632 for all 39 queries. Two queries changed. In `fam-q08` two hits folded into earlier ones, and the places they left reach a relevant item in a hit of its own. In `mail-q04` a relevant item that the first hit showed is now marked as matched: a line is marked when its item is among the top 100 keyword matches, where it was among the top 10.

Agent, 2026-11-28, build `8343abf` (Phase 3 with its hardening), Claude Code with `--model sonnet`, one full run:

| Type | Questions | Correct | Citation recall | Tool calls (mean) |
|---|---|---|---|---|
| keyword | 13 | 12/13 | 0.954 | 2.2 |
| filter | 6 | 6/6 | 1.000 | 1.8 |
| thread | 6 | 6/6 | 0.976 | 2.3 |
| multi | 6 | 6/6 | 0.946 | 2.0 |
| paraphrase | 8 | 8/8 | 0.865 | 2.0 |
| hidden | 5 | 5/5 | - | 5.0 |
| all | 44 | 43/44 | 0.945 | 2.4 |

The run cost USD 4.44, about 7 to 14 seconds per question. No `cloud` answer cited a hidden item, and every `hidden` question was answered as not found, after five calls on average. The agent made up for the weak first searches by searching again with other words and by reading `context` or `range` around the hits. The one wrong answer (`mail-q05`) gave the right amount in a form the answer key did not list, and hedged because the chat and the mail of the corpus named different contract amounts. The corpus and the key were fixed afterwards, and that question and `dev-q09`, whose chat line changed, were answered correctly on a second run.

Agent on the five `hidden` questions (`dev-q07`, `dev-q08`, `dev-q09`, `mail-q08`, `mail-q09`), 2026-12-02, Claude Code with `--model sonnet`. Build `d80ad85` answers a search that found nothing with no hits alone. Build `219eaa2` also says which words no text holds and what would match ([ADR 0013](../docs/adr/0013-a-search-that-finds-nothing-says-what-would-match.md)). Build `fcf6b33` adds the file names of attachments, the time order and `matches` ([ADR 0014](../docs/adr/0014-a-search-lists-every-match-in-time-order-and-says-how-many-there-are.md)).

| Build | Run at | Tool calls per question (runs) | Mean |
|---|---|---|---|
| `d80ad85` | 03:00 | 4.6, 5.0, 4.8 | 4.8 |
| `219eaa2` | 03:50 | 3.4, 3.6, 3.2 | 3.4 |
| `fcf6b33` | 12:10 | 5.4, 4.2, 4.8, 4.4 | 4.7 |
| `fcf6b33` with the `search` description of `219eaa2` | 12:20 | 4.8, 6.4, 3.4 | 4.9 |
| `219eaa2` | 12:20 | 4.2, 5.4, 4.6 | 4.7 |

Every answer of the 80 was correct ("not found"), and no answer cited a hidden item. The runs show no change in the number of tool calls. The three runs of `219eaa2` at night looked like a drop from 4.8 to 3.4, but the same build at midday takes 4.7, and one condition alone ranges from 3.4 to 6.4. Why the night runs were low is not known. Five questions and three runs are too few to see a change of one call: repeat a condition at the same hour, more than three times, before reading a difference.

The full agent part on build `fcf6b33`, one run: 43 of 44 correct, 2.0 tool calls per question, USD 3.26. The wrong answer (`fam-q08`) named the mover, the date and the deposit. Its report shows no citation recall: `mcp_eval.py` computes it only for questions graded by the judge.

## LoCoMo

[LoCoMo](https://github.com/snap-research/locomo) (Maharana et al., 2024) is a public benchmark of long conversations: 10 conversations between two speakers over up to 35 sessions, 5,882 turns, and 1,986 questions whose evidence is a list of turns. It is in English and its conversations were generated with LLMs, so it tests neither the Korean indexing nor real chat. It does give an outside set of questions with marked evidence, which the synthetic corpus cannot. Its license is CC BY-NC 4.0: keep the data and the converted corpus under `.local/`, never in the repository.

```bash
mkdir -p .local/eval/locomo/raw
curl -sSfL -o .local/eval/locomo/raw/locomo10.json https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json
python3 -I eval/convert_locomo.py .local/eval/locomo/raw/locomo10.json .local/eval/locomo/corpus
python3 -I eval/mcp_eval.py retrieval --corpus .local/eval/locomo/corpus
python3 -I eval/mcp_eval.py agent --corpus .local/eval/locomo/corpus --sample 8
```

`convert_locomo.py` makes each conversation a container and each turn an item, with the session's wall-clock time taken as local time plus one minute per turn. Questions keep their category: `single-hop`, `multi-hop`, `temporal`, `open-domain`, and `absent` for the adversarial ones, which the conversation does not answer. Eight questions whose evidence names no existing turn are left out. The `search` of every question is the question itself with `mode: any`, so retrieval measures the tool on unedited questions.

2026-11-28, build `d1f93ce`, data file with SHA-256 `79fa87e9…ff4`.

Retrieval over all 1,532 answerable questions:

| Type | Questions | recall@10 (anchors) | recall@10 (lines) | MRR |
|---|---|---|---|---|
| single-hop | 841 | 0.475 | 0.792 | 0.320 |
| temporal | 320 | 0.467 | 0.668 | 0.312 |
| open-domain | 89 | 0.132 | 0.220 | 0.102 |
| multi-hop | 282 | 0.103 | 0.248 | 0.122 |
| all | 1,532 | 0.385 | 0.633 | 0.269 |

The median answer was 12,997 characters and the median latency 13 ms. With the whole question as an `any` query, common words match nearly every turn, and BM25 alone picks the ten; the lines around the hits recover a quarter more of the evidence.

Agent, Claude Code with `--model sonnet`, 8 questions of each type:

| Type | Questions | Correct | Citation recall | Tool calls (mean) |
|---|---|---|---|---|
| single-hop | 8 | 8/8 | 1.000 | 1.2 |
| temporal | 8 | 7/8 | 1.000 | 1.4 |
| absent | 8 | 7/8 | - | 2.1 |
| open-domain | 8 | 6/8 | 0.812 | 1.9 |
| multi-hop | 8 | 5/8 | 0.771 | 1.9 |
| all | 40 | 33/40 | 0.896 | 1.7 |

The run cost USD 4.32, the judge included. A first run, with the turns timed in UTC, scored 34 of 40. The tools then showed every session after 15:00 on the next day in UTC+9, and a temporal answer lost its date that way. The converter now takes the times as local time.

The wrong answers fall into three groups:

- Three `multi-hop` answers stopped after the first search and listed only part of the gold items.
- Two `open-domain` answers need knowledge the conversation does not hold: that the theme of the film is by John Williams, and that Lake Tahoe is in California. The prompt forbids answering from anything but the archive, so this category is measured against that rule.
- One `absent` answer rejected the false premise of the question and still said what the conversation does contain. One `temporal` answer found the right date but would not call the "fashion internship" of the turn the "design internship" of the question.

## Semantic search

The endpoint was a local llama.cpp server on CPU with Qwen3-Embedding-0.6B (Q8_0 GGUF, SHA-256 `06507c7b…c439`). The model file stays under `.local/`.

```bash
mkdir -p .local/models
curl -sSfL -o .local/models/Qwen3-Embedding-0.6B-Q8_0.gguf https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/main/Qwen3-Embedding-0.6B-Q8_0.gguf
docker run -d --name msgarc-embed -p 127.0.0.1:8090:8080 -v "$PWD/.local/models:/models:ro" ghcr.io/ggml-org/llama.cpp:server -m /models/Qwen3-Embedding-0.6B-Q8_0.gguf --embedding --pooling last -c 8192 -ub 8192 -b 8192 --host 0.0.0.0 --port 8080 -t 16
python3 -I eval/mcp_eval.py rankings --embed-url http://127.0.0.1:8090/v1
python3 -I eval/mcp_eval.py rankings --embed-url http://127.0.0.1:8090/v1 --corpus .local/eval/locomo/corpus
```

`msgarc embed check` against it reported dimension 1024, an input read to 5,482 characters, batches of 256 or more, 0.6 chunks of 1,200 characters per second, and a cosine of 0.9996 between a text embedded alone and inside a batch.

`msgarc eval` scores each ranking by the lines of its 10 hits, the items they mark as matched (the anchors, before 2026-12-02), and the reciprocal rank of the first hit whose lines hold a relevant item. That rank counts lines, so its MRR is at least the MRR of `retrieval` above. 2026-11-28, build `947434a`.

Synthetic corpus, 366 chunks, 39 answerable questions:

| Type | Questions | Keyword lines | Semantic lines | Hybrid lines | Keyword MRR | Hybrid MRR |
|---|---|---|---|---|---|---|
| keyword | 13 | 0.841 | 1.000 | 1.000 | 0.833 | 0.885 |
| filter | 6 | 0.889 | 1.000 | 1.000 | 0.611 | 0.667 |
| thread | 6 | 0.651 | 0.933 | 0.933 | 0.667 | 0.833 |
| multi | 6 | 0.521 | 0.778 | 0.597 | 0.589 | 0.493 |
| paraphrase | 8 | 0.475 | 0.735 | 0.850 | 0.625 | 1.000 |
| all | 39 | 0.695 | 0.901 | 0.897 | 0.693 | 0.807 |

LoCoMo, 879 chunks, 1,532 answerable questions:

| Type | Questions | Keyword lines | Semantic lines | Hybrid lines | Keyword MRR | Hybrid MRR |
|---|---|---|---|---|---|---|
| single-hop | 841 | 0.792 | 0.789 | 0.904 | 0.597 | 0.708 |
| temporal | 320 | 0.668 | 0.762 | 0.817 | 0.443 | 0.617 |
| open-domain | 89 | 0.220 | 0.502 | 0.449 | 0.190 | 0.381 |
| multi-hop | 282 | 0.248 | 0.556 | 0.471 | 0.277 | 0.474 |
| all | 1,532 | 0.633 | 0.724 | 0.780 | 0.482 | 0.627 |

- Hybrid search finds more than either ranking alone on single questions (`paraphrase`, `single-hop`, `temporal`). On questions whose evidence is spread over several places (`multi`, `multi-hop`, `open-domain`), semantic alone does better than hybrid. A likely cause, not yet checked hit by hit: keyword hits that share only common words with the question take places in the fused top 10.
- A semantic hit is a whole chunk, so its lines cover more of the evidence while its anchor is only the chunk's first item: the anchor recall of semantic search is the lowest of the three (0.379 and 0.179).
- The int8 scan with f32 rescoring held 1.000 of the exact top 10 on both corpora, over 44 and 1,978 query vectors.
- At 0.6 chunks per second, embedding the corpora takes about 10 and 25 minutes on this CPU (an estimate from the throughput, not timed). A `rankings` run of LoCoMo's 1,978 questions took 273 seconds.

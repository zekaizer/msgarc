# MCP evaluation

`mcp_eval.py` measures how well the five MCP tools serve an LLM, on the synthetic corpus of [corpus/](corpus/SPEC.md). It is a development tool: it is not part of the build or of `cargo test`, and it needs Python 3, the dev binaries and, for the agent part, a signed-in Claude Code (`claude`).

```bash
python3 -I eval/mcp_eval.py validate
python3 -I eval/mcp_eval.py retrieval
python3 -I eval/mcp_eval.py agent [--model sonnet] [--only fam-q01 dev-q07] [--budget 1.0]
```

Every run builds the dev binaries, starts a daemon of its own under `/tmp/msgarc-eval-<run>/` with the corpus ingested, evaluates through `msgarc mcp` (stdio, protocol 2026-07-28), stops the daemon and removes the instance. Results stay in `target/eval/<run>/`: `retrieval.json` or `agent.json`, `report.md`, and the daemon's `audit.log`.

## Corpus

1,168 items in three sources, 2026-09-01 to 2026-11-27, written by LLM agents to the rules of [corpus/SPEC.md](corpus/SPEC.md). `chat-main` holds family, friends, travel and one-to-one chats. `work-chat` holds the chats of a fictional company and is labeled `corp` as a whole. `mail` holds personal and work mail threads, with `corp` on the work mails. Queries are in `corpus/queries/`: 44 questions, each with the keyword search an agent would send first, the items that hold the answer, and the strings a correct answer contains. Five of them are `hidden`: asked in scope `cloud` about facts that only scope `internal` can see.

## What is measured

**retrieval** sends each query's `search` arguments to the `search` tool, in the query's scope, with `limit` 10.

- recall@10 (anchors): the share of the relevant items that are anchors of the 10 hits.
- recall@10 (lines): the same over every line the hits carry, the anchor and the items around it. This is what the client actually reads.
- MRR: the reciprocal rank of the first relevant anchor.
- Leaks: items of a source or with a label that scope `cloud` does not allow, found in any line of a `cloud` answer. Must be 0.

The `search` arguments are fixed, so retrieval measures the tool, not an agent's ability to rephrase.

**agent** asks Claude Code each question with only the five msgarc tools allowed, in the question's scope, and a JSON schema for the answer (`found`, `answer`, `item_ids`).

- Correct: `found` and every `must_include` group in the answer. A `hidden` question is correct when `found` is false.
- Citation recall: the share of the relevant items among the cited `item_ids`.
- Tool calls: the audit lines that the question added. Cost and turns come from Claude Code's JSON output.
- Hidden items cited in scope `cloud`. Must be 0.

The agent runs with `--strict-mcp-config`, `--setting-sources project` and `--no-session-persistence`, in the instance folder, so no other MCP server, hook or project instruction takes part. The user's own `~/.claude/CLAUDE.md` still applies; `--bare` would exclude it but accepts only an API key.

## Limits

- The corpus is synthetic. Real conversations differ in length, noise and phrasing, so these numbers are a baseline for comparing changes of msgarc, not a measure of G1. U3 still asks for a query set from real conversations.
- Embedding is not built, so `search` is keyword only and `semantic` is `disabled`. The `paraphrase` questions show what semantic search (R5) has to add.
- The agent part varies from run to run, and its cost is paid per question. Compare runs on the same model, and repeat a run before reading a small difference as a change.
- Correctness is a string check. A right answer worded differently (`오후 4시` written as `16:00`) counts as wrong unless the query lists that form; read the wrong answers in `report.md` before trusting the rate.

## Results

2026-11-28, build `8343abf` (Phase 3 with its hardening), corpus as committed.

Retrieval, keyword search only:

| Type | Queries | recall@10 (anchors) | recall@10 (lines) | MRR |
|---|---|---|---|---|
| keyword | 13 | 0.687 | 0.841 | 0.772 |
| filter | 6 | 0.667 | 0.889 | 0.524 |
| thread | 6 | 0.507 | 0.651 | 0.444 |
| multi | 6 | 0.300 | 0.521 | 0.361 |
| paraphrase | 8 | 0.279 | 0.475 | 0.479 |
| all | 39 | 0.513 | 0.695 | 0.560 |

No `cloud` answer held a hidden item. The median answer was 2,648 characters, the largest 8,770, and the median latency 1.6 ms. The lines around each hit raise recall by about 0.18 over the anchors alone. A `paraphrase` question finds its answer in the first search less than half the time: the answering line shares no word with the question (`정산` asked, `n빵하면 304,000원씩` written).

Agent, Claude Code with `--model sonnet`, one full run:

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

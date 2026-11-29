# Search and context

A user, or an LLM through MCP, finds stored messages by keyword (and by meaning, with `[embed]`; see [Semantic search](./semantic-search.md)) and then reads what surrounds a hit or the reply thread it belongs to. Korean terms match as substrings: `회의` finds `주간회의` and `대회의실`.

## Sub-features

- `search-keyword` finds items by keyword, every term required by default.
- `search-any` finds items that match any term with `mode: "any"`.
- `search-filters` narrows by `source`, `kind`, `container_id`, `sender`, `from` and `to`.
- `context-window` returns the items before and after one item in its container.
- `context-thread` returns the reply ancestors and descendants with `thread: true`.
- `context-missing` answers a missing id with a tool error.

## How to get to it (user POV)

- Run `msgarc search QUERY [--limit N] [--any] [--source NAME] [--kind KIND] [--container ID] [--sender TEXT] [--from WHEN] [--to WHEN]` and `msgarc context ITEM_ID [--before N] [--after N] [--thread]` in a terminal. They see every item.
- An MCP client that starts `msgarc mcp`, with protocol 2026-07-28 or 2025-11-25, calls the `search` and `context` tools.
- An MCP client calls the same tools on the daemon's `/mcp` over HTTP with a scope's token.

## Driving it with verify.sh

Preconditions:

- The baseline instance.

- **CLI search.** Run `$V cli "$RUN" search-cli -- search 회의`. Exit 0; five lines, one per hit, each `item id | time | container | sender | text`, with `[title] ` before the text of an item that has a title: `8 | 2026-11-28T09:00:00+09:00 | 회의록 공유 | Park | [회의록 공유] 지난 회의록 첨부합니다` is the `work-mail` item.
- **CLI filters and context.** Run `$V cli "$RUN" search-cli-filters -- search 회의 --sender 홍 --container 1`, then `$V cli "$RUN" context-cli -- context 2 --thread`. The first prints the lines of items 1 and 3; the second the lines of items 1, 2 and 3 of `팀 채팅`, in time order.
- **MCP search, new protocol.** Run `$V mcp "$RUN" search-stdio-new stdio new <<< 'call search {"query": "회의"}'`. One `ok` line whose `hits` hold anchors 1, 2, 3 and 6; `semantic` is `disabled`. Each hit has `lines` with the items around it and `hit: true` on every line that matched, not only the anchor: the lines of anchor 3 are 1, 2, 3 (all `hit: true`) and 4. Every line carries the seed id as `source_item_id`: item 1 is `c1`, item 6 `f1`.
- **Context window.** Run `$V mcp "$RUN" context-window stdio new <<< 'call context {"item_id": 3, "before": 1, "after": 1}'`. `items` holds ids 2, 3, 4 of `팀 채팅`, in time order.
- **Reply thread.** Run `$V mcp "$RUN" context-thread stdio new <<< 'call context {"item_id": 2, "thread": true}'`. `items` holds ids 1, 2, 3: the parent `c1`, the item itself and its reply `c3`. Item 4 is not part of the thread.
- **Any mode.** Run `$V mcp "$RUN" search-any stdio new <<< 'call search {"query": "출장 저녁", "mode": "any"}'`. Anchors 4, 6 and 7; with `"mode": "all"` the hits are empty.
- **Filters.** Run `$V mcp "$RUN" search-filters stdio new` with the steps `call search {"query": "회의", "sender": "홍"}` and `call search {"query": "회의", "container_id": 2}`. The first has anchors 1 and 3, the second anchor 6.
- **Legacy client and HTTP.** Run `$V mcp "$RUN" search-http-legacy http legacy cloud` with the steps `call search {"query": "주간회의"}` and `call context {"item_id": 1}`. The transcript starts with `initialize` and has no `<< header Mcp-Session-Id: ...` line (the server is stateless); both answers are `ok`, and the context answer holds items 1 to 4.
- **Missing id.** Run `$V mcp "$RUN" context-missing stdio new <<< 'call context {"item_id": 999}'`. `tool-error there is no item with id 999`.
- **Audit.** Run `$V logs "$RUN"` and read `target/verify-msgarc/$RUN/audit.log`. There is one line per tool call: `via=stdio scope=cloud tool=search results=4`, `via=http scope=cloud tool=context results=4`, `via=cli scope=(unrestricted) tool=search results=5`, `via=stdio scope=cloud tool=context error=not_found` for the missing id, and so on, each after a timestamp. No line holds `회의` or any item text.

## Gotchas

- `msgarc search` (the CLI) is unrestricted; MCP over stdio defaults to the `cloud` scope. The CLI therefore finds `m1` and MCP does not. That is the design, not a failure.
- Write spaced terms for spaced text: `주간 회의` finds `주간회의`, but `주간회의` does not find `주간 회의`.
- `limit` is at most 50 for `search` and is lowered silently; a CLI `--limit 100` prints 50 hits at most.
- The baseline has no `[embed]`, so semantic search never runs: `semantic` is `disabled` and every hit says `matched: ["keyword"]`. With `semantic: ok`, a keyword hit becomes its chunk and its `lines` are the chunk's items, unless the chunk holds an item the scope hides.
- The CLI prints neither `semantic` nor `matched`; prove the rankings over MCP.
- Times are printed in the daemon's time zone. The recipes assume `+09:00`; on another host the offsets differ.

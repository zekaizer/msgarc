# Browse the archive

An MCP client lists the sources and the containers of the archive and reads one container in time order, a page per call, without gaps between pages.

## Sub-features

- `sources-list` lists the sources with kind, item and container counts and time span.
- `containers-list` lists containers by their latest visible item, filtered by source, kind or name.
- `containers-page` pages the container list with `next_cursor`.
- `range-page` reads a container in time order with `limit` and `next_cursor`.
- `range-span` restricts a range to `from` and `to`.
- `range-missing` answers a missing container with a tool error.

## How to get to it (user POV)

- An MCP client calls `sources`, `containers` and `range` over stdio (`msgarc mcp`) or HTTP (`/mcp`).

## Driving it with verify.sh

Preconditions:

- The baseline instance.

- **Sources.** Run `$V mcp "$RUN" sources-cloud stdio new <<< 'call sources {}'`. One source, `chat-main`, kind `chat`, `items: 6`, `containers: 2`, `ts_start` `2026-11-27T19:30:00+09:00`, `ts_end` `2026-11-27T20:05:00+09:00`. `work-mail` is hidden in `cloud`.
- **Containers.** Run `$V mcp "$RUN" containers-cloud stdio new <<< 'call containers {}'`. `가족방` (id 2, `items: 2`, `ts_end` `20:05`) comes before `팀 채팅` (id 1, `items: 4`, `ts_end` `19:40`). The hidden `c5` at `19:45` is not counted: 4 items, not 5, and `ts_end` is not `19:45`.
- **Container pages.** Run `$V mcp "$RUN" containers-page-1 stdio new <<< 'call containers {"limit": 1}'`, then `$V mcp "$RUN" containers-page-2 stdio new` with `call containers {"limit": 1, "cursor": "<next_cursor of page 1>"}`. The pages hold `가족방`, then `팀 채팅`; the second has no `next_cursor`.
- **Range pages.** Run `$V mcp "$RUN" range-page-1 stdio new <<< 'call range {"container_id": 1, "limit": 2}'`, then `$V mcp "$RUN" range-page-2 stdio new` with `call range {"container_id": 1, "limit": 2, "cursor": "<next_cursor of page 1>"}`. The pages hold items 1, 2, then 3, 4; the second has no `next_cursor`.
- **Time span.** Run `$V mcp "$RUN" range-span stdio new <<< 'call range {"container_id": 1, "from": "2026-11-27T19:31:00+09:00", "to": "2026-11-27T19:40:00+09:00"}'`. Items 2 and 3: `from` is inclusive, `to` exclusive.
- **Filters.** Run `$V mcp "$RUN" containers-filter stdio new` with the steps `call containers {"source": "chat-main", "query": "가족"}` and `call containers {"kind": "email"}`. The first holds `가족방` only; the second is empty, because `work-mail` is hidden in `cloud`.
- **Missing or hidden container.** Run `$V mcp "$RUN" range-missing stdio new` with the steps `call range {"container_id": 999}` and `call range {"container_id": 3}`. `tool-error there is no container with id 999`, and the same message for 3, the hidden `회의록 공유`.
- **HTTP.** Run `$V mcp "$RUN" browse-http http new internal <<< 'call sources {}'`. Both sources by name: `chat-main` with `items: 7` (`c5` included), then `work-mail`, kind `email`, `items: 1`, `containers: 1`. The audit line is `via=http scope=internal tool=sources results=2`.

## Gotchas

- A cursor is opaque and belongs to one tool: a `range` cursor given to `containers` is refused with `tool-error the cursor is not one that this tool returned`.
- The steps of one `mcp` session are written before it runs, so a step cannot use the cursor that an earlier step of the same session returns. Copy the cursor from `<name>.out` into the next session.
- `containers` aggregates the visible items on each call; its order is by the latest visible item, not by the stored `containers.last_ts_ms`. The seed cannot tell the two orders apart; the proof is `items` and `ts_end` of `팀 채팅`.
- Times are printed in the daemon's time zone. The recipes assume `+09:00`; `from` and `to` with an offset do not depend on it.

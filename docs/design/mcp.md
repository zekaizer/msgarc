# MCP

## Transports (C5, IC2)

- HTTP: the daemon serves `/mcp` over Streamable HTTP.
- stdio: `msgarc mcp` receives MCP requests and forwards each tool call to the control channel operation `query`, with the tool name, the arguments, its scope and the access path `stdio`. If the daemon is on another machine, the MCP client runs `ssh <host> msgarc mcp`. Both transports share one tool definition module, so the tool set is the same.
- On stdio, if the daemon is not running, a tool call returns the error "daemon is not running, `msgarc start` required" (D5). Standalone operation (opening the DB directly) is not included because it would create a second search path and require a vector index and an embedding client in every process.

## Protocol version (2026-07-28)

The baseline protocol version is MCP 2026-07-28. It is commonly called MCP 2.0, but its official name is the date. This version removes the `initialize` handshake and sessions, and carries the protocol version and client information on every request.

msgarc fits the shape of the new protocol version.

- The five tools use no session state. Each request carries everything it needs.
- The scope is determined per request by the token. No permission is bound to a session.
- `range` and `containers` pass `cursor` as a tool argument. This is the approach the new protocol version recommends.

The server is configured as follows.

- It accepts both 2026-07-28 clients and legacy clients (2025-11-25 and earlier). Neither gets a session.
- Legacy clients are accepted for this reason: Claude Code, which connects to the unrestricted-only scope (`cloud` in the example configuration), uses the new protocol version, but the versions of clients that will connect to other scopes are not decided.
- Responses are a single JSON body. SSE streams and progress notifications are not used.
- `tools/list` returns the five tools in a fixed order, with `ttlMs` set to 1 hour and `cacheScope` set to `private`. The tool list does not change at runtime. The SDK's generated handler answers `ttlMs` 0 and `cacheScope` `public`, so msgarc implements `list_tools` itself. Legacy clients get no cache hints.
- Header/body consistency validation, `server/discover` and `resultType` are handled by the SDK.
- Authentication is a static Bearer token, not the OAuth flow of the specification. The token goes into the client configuration as a header.

Features not used:

- Logging, Sampling, Roots. They are deprecated in the new protocol version.
- resources, prompts, subscriptions (`subscriptions/listen`), the tasks extension, the skills extension.
- `x-mcp-header`. This feature copies tool arguments into HTTP headers. If the search query were carried in a header, it would end up in the logs of intermediate devices, so it is not used.

In its v2 client runtime, Claude Code first asks HTTP servers and stdio servers for the new protocol version, and connects with it if the server supports it. With the environment variable `MCP_PROTOCOL_NEGOTIATION=legacy`, it connects to every server with a legacy version. It must be able to connect in that case too, so accepting legacy clients is required.

Four things were verified in [Phase 0](phase0-results.md#1-rmcp-server-over-stdio-and-http).

- rmcp 3.12.0 on crates.io supports 2026-07-28.
- The session-less configuration is `legacy_session_mode` off and `json_response` on. Legacy clients complete `initialize`, `tools/list` and `tools/call` without a session id.
- The server answers `server/discover` on the stdio transport.
- Claude Code 2.1.332 connects with the new protocol version on both HTTP and stdio, and with a legacy version on both when `MCP_PROTOCOL_NEGOTIATION=legacy` is set.

## Bind and authentication (R18, R19)

- `mcp.http.bind` takes the address and port. The default address is `127.0.0.1` (D9); the example configuration uses port 7801.
- Every request must carry an `Authorization: Bearer` token. Loopback is not an exception by default. There is one token per scope, and the configuration holds only the SHA-256 of the token. The reason and the issuing procedure are in [Authentication and channels](security.md#authentication-and-channels).
- If the bind address is loopback and `mcp.http.anonymous_loopback_scope` is set, requests without a token are accepted into that scope.
- The `Origin` header is checked on loopback as well, to block requests that come through a browser (DNS rebinding). A request that carries any `Origin` is answered with 403, a loopback one included: only a browser page sends one. Requests without `Origin` (ordinary MCP clients) pass; Claude Code 2.1.332 sends none. The SDK checks `Origin` only when an allowlist is configured, so msgarc turns the check on with an empty list.
- A request without a token, or with one whose hash no scope holds, is answered with 401 and `WWW-Authenticate: Bearer`. A wrong token is refused even when anonymous loopback is on.
- A body declared larger than 1 MB is answered with 413 before it is read; the SDK applies the same limit while it reads a body of unknown length.
- A peer has 30 seconds to send the head of a request, from its connection or from the previous answer, and the server serves 64 connections at once; a connection beyond them is closed unanswered ([Limits](security.md#limits)). The token is checked only after the head is read, so these bound what a peer without a token can hold.
- The SDK also checks the `Host` header and accepts only loopback names by default. When the bind address is not loopback, msgarc passes the bind address and the names in `mcp.http.allowed_hosts` to the SDK; a request with any other `Host` is answered with 403.
- The transport is plaintext HTTP. If it is opened beyond loopback, the token crosses the network in plaintext. msgarc does not handle TLS. Use it only on a trusted LAN or put it behind a reverse proxy.

## Scopes and restrictions (R26)

A restriction is a name that expresses the sensitivity of an item. `corp` is an example. A scope names the restrictions that one MCP connection is cleared for, its `clearances`. Plugins and the configuration attach restrictions; the host does the filtering. An item that carries at least one restriction the scope does not allow is called a hidden item in that scope.

**Where restrictions are attached.**

| Location | Applies to | Takes effect |
|---|---|---|
| The plugin's `describe.restrictions` | Every item of that source | At the next ingest. The host stores it in `sources.restriction_mask` |
| `[[source]] restrictions` in the configuration | Every item of that source | When the daemon reads the configuration |
| The plugin's `item.restrictions` | That one item | When that item is stored |

- Restrictions from the three locations are combined. The user is the one who chooses and configures the plugin, so the plugin's declaration and the configuration's declaration carry the same weight. Neither can remove the other's restrictions.
- Source restrictions are applied at query time. Items ingested before the restriction was declared are therefore hidden as well.
- The restrictions of a `[[source]]` block are not stored, so a source whose block is removed has lost them. Its items are seen only by the CLI and by a scope with `clearances = ["*"]`. A source that should stop reading keeps its block with `enabled = false` ([Configuration changes](daemon.md#configuration-changes)).
- An item's restrictions change only when that item is ingested again. Incremental ingest does not emit old items again. To add restrictions to old items, re-ingest with `--full`.
- Restrictions attached by a plugin are only ever added automatically. To remove them, pass `--reset-restrictions`. The reason is in [Plugin execution](security.md#plugin-execution).
- Restriction names use lowercase ASCII letters, digits, `-` and `_`.

**Scopes.** Each `[[mcp.scope]]` has `clearances`. An item is visible only when all of its restrictions are in `clearances`. An item with no restrictions is visible in every scope. `clearances = ["*"]` allows every restriction. A restriction not listed in a scope is blocked, including restrictions created later.

The access path determines the scope a request belongs to.

| Access path | Scope |
|---|---|
| HTTP, with token | The scope that holds that token. If no scope matches, the request is rejected with 401 |
| HTTP, without token | Rejected with 401. If the bind address is loopback and `mcp.http.anonymous_loopback_scope` is set, that scope |
| stdio | `msgarc mcp --scope <name>`. If omitted, `mcp.stdio.default_scope` |
| CLI commands such as `msgarc search` and `msgarc context` | Unrestricted |

- If `mcp.stdio.default_scope` is not set, or there is no `[[mcp.scope]]` at all, the host uses a scope with `clearances = []`. In a configuration that uses no restrictions, this default is the same as full visibility.
- A scope name that is not in the configuration ends in an error.
- `show_addresses = true` lets a scope see the addresses of mail recipients (R34). Without it, a line lists each recipient by role and name only, and the `recipient` filter matches names only, so that a request cannot test for an address either. The CLI sees them. The sender's address is never in an answer.
- The MCP tools have no argument that selects a scope. The stdio scope is fixed by the launch arguments in the MCP client configuration, so the LLM cannot change the scope through a tool call.

**How filtering works.** For each request, the host builds the bit set of restrictions that the scope blocks. A source whose source restrictions hit this set is excluded entirely, and so is a source that is not in the configuration, unless the scope allows every restriction. Items of the remaining sources are filtered with the condition `(items.restriction_mask & :deny) = 0`. Every query of the five tools applies this condition.

- `search`: hidden items are removed from keyword results and context lines. In semantic search, a chunk that contains even one hidden item is discarded. A chunk is embedded from its whole text, so removing only some items would leave the hidden content reflected in the ranking. Chunks end where restrictions change ([Chunking](embedding.md#chunking)), so such a chunk holds hidden items only.
- The chunk decision is made at query time through `chunk_items`. Restrictions are not stored on chunks; a change of an item's restrictions marks its container, and the next embed stage chunks it again so that chunks still end where restrictions change.
- `context`, `range`: hidden items are skipped. A hidden `item_id` gets the same error as a nonexistent id.
- `search`, `containers`: a `source` that is hidden, a `kind` that only hidden sources have, and in `search` a `container_id` with no visible item and a `sender` that only hidden items have get the same error as a missing one. The error lists visible sources and their kinds only, and names no sender.
- `search`: `words_in_no_text`, `words_in_sender_names`, `words_in_container_names` and `would_match` are decided by visible items alone, so a word, a sender or a container that only hidden items have reads as one that no item has. The names that `words_in_sender_names` gives with a word are the names that the word resolves to as `sender` in the scope, so they are the names of visible senders only. A change in `would_match` keeps the `recipient` of the request, which matches addresses only in a scope with `show_addresses` (R34).
- `sources`, `containers`: hidden sources, and containers with no visible item, are not listed. Counts and time spans are computed from visible items only.

This condition was verified by running it against the schema. With 3 sources, 30,000 items and 3,000 chunks, the per-scope counts, the dropped chunks and the container listing matched expectations. Deciding 100 candidate chunks took less than 1 ms (SQLite 3.53.1).

**Limitations.**

- There can be at most 63 restrictions. Beyond that, the host refuses to ingest that source.
- Within a single account, a scope is a guard against exposing data by mistake and is not a security boundary. A process with the same user privileges can run with a different `--scope` or read the DB directly with `sqlite3`. How to establish a boundary is in [Isolated deployment](security.md#isolated-deployment).

## Tools

There are five tools. Tool names and arguments do not change as source kinds are added (R17). A new kind shows up only as a `kind` value. Arguments cannot be changed later, so their types and defaults are fixed here.

| Tool | Purpose | Requirements |
|---|---|---|
| `search` | Finds items by keyword and meaning, lists every keyword match or every item of a filter in time order, and says how many there are and what would match where it finds nothing | R4, R5, R7, R44, R45, R46, R47, R48 |
| `context` | Shows what surrounds one item, or its reply relations, and reads a long text on | R6, R24, R44 |
| `range` | Reads the items of one container in chronological order | R6 |
| `sources` | Shows the source list, per-source aggregates and the user's own sender names | IC4, R49 |
| `containers` | Finds containers and yields their `container_id` | R7 |

**Arguments of `search`.**

| Argument | Type | Default | Meaning |
|---|---|---|---|
| `query` | string | none | Search terms separated by whitespace. Without it, or with whitespace only, the request lists the items its filters select (R48). A request with neither a query nor a filter is a tool error |
| `mode` | `all` or `any` | `all` | Whether the terms are combined with AND or with OR |
| `semantic` | boolean | `true` | Whether semantic search is used as well |
| `source` | string array | all | Source names. With several, items that belong to any one of them are found. A name that no visible source has is a tool error |
| `kind` | string array | all | Source kinds. A kind that no visible source has is a tool error |
| `container_id` | integer array | all | Ids returned by `containers`. An id that names no visible container is a tool error |
| `sender` | string | none | Part of the sender name, as lines show it, whatever its case, width or Unicode form. Whitespace before and after it is dropped, so `" 서연"` selects what `"서연"` selects; whitespace inside it is kept. It selects the items of every visible sender whose name holds it ([Senders](search.md#senders)). A value that is blank once normalized, or that no visible sender's name holds, is a tool error |
| `recipient` | string | none | Substring of the name of a mail recipient (`to` or `cc`), or of the address in a scope with `show_addresses`. Case-insensitive (R33, R34) |
| `folder` | string | none | Substring of the mail folder, such as `sent`. Case-insensitive (R33) |
| `category` | string array | everything but `noise` | What the items are (R43): `none` for a message between people, a class (`auto`, `noise`), or a class with a name such as `auto/gerrit`. An item of any one of them is found. Another value is a tool error |
| `from`, `to` | date or datetime | none | Time span. Interpreted by the common rules below. A `from` that is not earlier than `to` is a tool error |
| `order` | `relevance`, `oldest` or `newest` | `relevance` with a query, `newest` without | `relevance`: the best matches, by keyword and meaning; a tool error without a query. `oldest`, `newest`: every item that the words, by keyword, and the filters select, each once, in time order across containers, a page per call ([Time order](search.md#time-order), R47, R48) |
| `limit` | integer | 10 (max 50) by relevance, 50 (max 200) in time order | Number of hits to return |
| `cursor` | string | none | The `next_cursor` of the previous answer, to read on in time order. With `order` absent, the cursor gives it |

The return value is the [Result format](search.md#result-format).

**Arguments of `context`.**

| Argument | Type | Default | Meaning |
|---|---|---|---|
| `item_id` | integer | required | The reference item |
| `before`, `after` | integer | 10 (max 100) | Number of items to fetch before and after it in the same container |
| `thread` | boolean | `false` | If true, `before` and `after` are ignored and the reply ancestors and descendants are returned in chronological order. At most 200 items |
| `offset` | integer | 0 | The character of the reference item's text that its line starts from: the `next_offset` of a line, to read a long text on (R44). The other lines start at 0. An offset at or past the end of the text is a tool error that says how many characters the text has |

**Arguments of `range`.**

| Argument | Type | Default | Meaning |
|---|---|---|---|
| `container_id` | integer | required | The container to read |
| `from`, `to` | date or datetime | none | Time span |
| `limit` | integer | 50 (max 200) | Number of items returned per call |
| `cursor` | string | none | The `next_cursor` of the previous response. Passed to continue reading |

**`sources`.** No arguments. For each source it returns the name, kind, item count, container count, and the earliest and latest timestamps. A source whose configuration sets `self_names` also carries `self_names`, the sender names under which the user writes in it, as the configuration writes them (R49, [ADR 0015](../adr/0015-a-source-names-the-users-own-senders-and-sources-tells-them.md)). It holds each name that the sender name of a visible item of the source that is not deleted holds, compared as `sender` compares, so each works as `sender` in the same scope. A name that only hidden or deleted items carry, or no item, is left out, and a source with no name left carries no such field (R26). A scope that does not see a source is not told its names. The tool description says that a name of `self_names` goes in the `sender` of `search` to find what the user wrote. The daemon computes it for each call. Measured with 200,000 items in 20,000 containers, the aggregate query took 76 ms (median of 7, SQLite 3.46.1 from Python, file DB, warm cache). Where a visible source has `self_names`, one more statement reads the distinct sender names of the visible items of those sources, and the names are compared in the daemon. A lookup per name would stop at the first item that holds it, but no index covers the sender name, so for a name that no visible item has it would read every item of the source, and that is the name this check exists for. `sources` is called about once per session, so no cache is kept; one that an ingest commit discards is the step if archives grow past that.

**Arguments of `containers`.**

| Argument | Type | Default | Meaning |
|---|---|---|---|
| `source` | string array | all | Source names. A name that no visible source has is a tool error |
| `kind` | string array | all | Source kinds. A kind that no visible source has is a tool error |
| `query` | string | none | Substring of the container name |
| `limit` | integer | 50 (max 200) | Number of containers returned per call |
| `cursor` | string | none | The `next_cursor` of the previous response |

For each container it returns the id, name, source, kind, item count and time span, ordered by most recent activity. The container list is a separate tool rather than part of `sources` because of the count. A mail thread is a container, so there can be tens of thousands.

Ordering uses the latest visible item of each container, computed per call. `containers.last_ts_ms` would be faster: with 200,000 items and 20,000 containers, the query that uses its index took 14 ms and the aggregate over visible items 122 ms (median of 7, SQLite 3.46.1 from Python, file DB, warm cache). But that column also counts hidden and deleted items, and an order or a `next_cursor` built from it shows when they happened. The aggregate scans the visible items, so it slows down in proportion to their count.

**Cold sources** ([Cold archive](cold-archive.md)). `search` and `containers` cover a source that `sources` marks with `cold: true` only where `source` names it, alone; `context`, `range` and `container_id` reach it by id. A `search` that covered the archive lists in `cold` the cold sources that may hold matches, each as `{"source": name, "up_to": n}`. A line with `text_unavailable: true` has an empty `text`, because the files of its source cannot be read now.

**Common rules.**

- An array argument also accepts a single value without the array.
- Dates are given as `YYYY-MM-DD` or as an RFC 3339 datetime. Without an offset, they are interpreted in the daemon's local time zone.
- With a date only, `from` is the start of that day and `to` is the end of that day. With a datetime, the span is from `from` inclusive to `to` exclusive.
- Returned timestamps are RFC 3339 strings with an offset.
- `container_id` and `item_id` are integer ids. Names can change or collide, so they are not used as arguments.
- A nonexistent `item_id` or `container_id`, a `source` or `kind` that no visible source has, a `sender` that no visible sender's name holds, a `sender` that is blank once normalized, and a `search` with neither a query nor a filter get a tool error, not an empty result. An array fails when any one of its values names nothing. A `source` and a `kind` that both exist but share no source are not an error: the result is empty.
- Deleted items do not appear in any tool.
- A `search` that finds nothing is not an error. Its answer lists the changes of the request that would find items by keyword, and the words of the query that no text holds, that a sender's name holds, each with up to five of the names that it selects as `sender`, or that are part of a container's name ([Result format](search.md#result-format), R45, [ADR 0013](../adr/0013-a-search-that-finds-nothing-says-what-would-match.md)). `words_in_no_text` and `words_in_sender_names` also stand beside hits.
- A line shows at most 4,000 characters of its item's text (R44, [ADR 0012](../adr/0012-long-texts-show-the-match-and-are-read-on-with-an-offset-of-context.md)). When that is not the whole text, the line carries `text_offset`, the character its `text` starts at (absent at 0), `next_offset`, the `offset` of `context` that reads on after it (absent at the end of the text), and `text_chars`, the length of the whole text, and it is marked `truncated`. Characters are Unicode scalar values. A `search` line that matched shows the part of the text around the first match ([Result format](search.md#result-format)); every other line starts at 0, except the reference item of `context` with an `offset`. `range` takes no offset: its lines are read on with `context`.
- An answer is limited to 100,000 characters of JSON ([Limits](security.md#limits)). One that would be longer loses entries and is marked `truncated`: `search` and `range` their trailing hits and items, `containers` its trailing containers, and `context` the items farthest from its reference item. A page of `search` in time order and `range` keep one entry, and `context` its reference item, whatever their size. A hit of `search` by relevance that is longer alone is left out instead and named by its `anchor_item_id` in `hits_too_large`, and the hits after it stay as far as they fit; `context` with that id reads it ([Result format](search.md#result-format)).
- A line carries `edited_at` and `reactions` of its item where the source shows them, in every tool ([Result format](search.md#result-format), R52).
- A line carries `category`, as `class/name`, when its item has one ([Categories](plugins.md#categories)). Only `search` leaves items out by category, and only as hits: the lines around a hit, `context` and `range` show every item, `noise` included, so that a conversation is read as it was.
- A `limit`, `before` or `after` above its maximum is lowered to it; a `limit` below 1 is raised to 1.
- A `thread` lookup follows `reply_to` within the source of the item. A link to an item that is missing, deleted or hidden ends the walk in that direction.
- `next_cursor` is opaque. A cursor of one tool is refused by the others. A cursor of `search` reads on in the order it was made in: an `order` that contradicts it, `relevance` included, is a tool error. A search by relevance has no pages.
- A cursor of `search` is a place in time order and holds no other argument. Passed with other words or filters than the request that returned it, it is no error: the answer lists what the new request selects after that place, each item once, and the read ends. A client that wants every item of a request passes the same arguments with each cursor.
- A page of `search` in time order can hold fewer hits than `limit`, or none, and still carry `next_cursor`: the call stops after it has examined 10,000 items ([Time order](search.md#time-order)). A read ends at the first answer without `next_cursor`.
- Answers are the JSON of the result types as tool result text. A tool error carries a message only: "there is no item with id N" for a missing and for a hidden id alike, whatever the `offset`, "there is no container with id N" for a missing and for a hidden container alike, in `range` and in the `container_id` of `search`, `there is no source named "X"; the sources are A, B` and `there is no source of kind "X"; the kinds are A, B` for a missing, a hidden and a removed source alike, `there is no sender whose name holds "X"; sender matches a part of the name as the lines of hits show it` for a sender that nobody, only hidden items or only deleted items have alike, "the request has neither a query nor a filter: give at least one search term, or a filter such as sender, container_id, category, from or to to list the items it selects", or, where the request gives a `cursor`, "the request has neither a query nor a filter: pass a cursor with the arguments of the request that returned it", "order relevance ranks the words of a query: give a query, or set order to oldest or newest to list the items the filters select", `from "X" is not earlier than to "Y", so the time span is empty` with the values as the request wrote them, "the cursor is not one that this tool returned" for a foreign cursor, and "the cursor reads on in order oldest: pass order oldest or leave order out" (or `newest`) for a `search` cursor under another order. The sources an error lists are the visible ones, in the order of `sources`, and the kinds are theirs, each once, sorted. Where the scope sees no source, the list is replaced by "this scope has no source".
- Items hidden in the scope do not appear in any tool either. The rules are in [Scopes and restrictions](#scopes-and-restrictions-r26).

The tool description of `search` says that it searches by meaning as well when embedding is on, and what the `semantic` and `matched` fields mean. It carries three usage guidelines. Separate words with spaces. If the wording may vary, set `mode` to `any` and include the variants. Call `context` with the `anchor_item_id` of a result. It says that by default the hits are the best matches, each with the items around it, and that `matches` gives how many items the words, by keyword, and the filters select, not hits by meaning, or at least how many where the count stopped early, and that `order` `oldest` or `newest` lists every keyword match once in time order, one item per hit and a page per call, read on with `next_cursor` and the same arguments while it is present, since a page can be short or empty, that leaving `query` out lists what a sender, a folder, a category, a container or a time span holds, and that `range` reads one conversation as it was. It says that a hit too large for an answer is listed in `hits_too_large` and read with `context`, that a text too long for a line shows the part where the query matched, and what `reactions`, `not_after` and `edited_at` of a line mean. It says that `query` searches titles, texts and the file names of attachments and not the names of people or chats, that a name in `query` finds only the texts that hold it and `words_in_sender_names` then lists it for `sender`, that `containers` finds a chat, that quotes, `OR` and `-word` are plain words, and what `words_in_no_text` and `would_match` hold. The tool description of `context` says that the `next_offset` of a line, passed as `offset` with that line's `item_id`, reads its text on.

## Skills over MCP: not included

Exporting the search guidelines through the MCP skills extension (`io.modelcontextprotocol/skills`, SEP-2640) was considered and rejected (OOS4).

- Reason: the target setup runs Claude Code through an API gateway (`ANTHROPIC_BASE_URL`). Claude Code's MCP skills support is reported to cover only configurations that connect directly to Anthropic. If so, skills do not load in that setup.
- The basis for this constraint is a single blog post. It is not verified in the official documentation.
- The search guidelines live in the `search` tool description. Tool descriptions are delivered to every client and under every protocol version.
- To use the same guidelines as a skill, put a `SKILL.md` in Claude Code's local skills folder. Local skills do not go through the MCP extension.

There are two conditions for revisiting this.

- Claude Code supports MCP skills in gateway configurations.
- Another client that uses the skills extension is connected.

The server is based on the 2026-07-28 protocol version, so adding skills later does not change the existing tools. If skills are added, the skill files are fixed in the executable and are not generated from archive content, because a skill is text that the model reads as instructions.

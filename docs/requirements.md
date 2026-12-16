# msgarc requirements

`msgarc` is a personal tool that keeps backing up messenger conversations (and later email) so that an LLM can search them and cite them as sources.

One-line description: `A personal message archive your LLM can search and cite.` It is used as the repository description and as the first line of `--help`.

The design that implements these requirements is in [design/overview.md](design/overview.md).

## Conventions

- EARS keywords (`WHEN`, `IF`, `WHILE`, `WHERE`, `SHALL`) are written in capitals.
- Priority is one of Must, Should, Could, Won't.
- Status is one of:
  - **Approved**: confirmed by the owner.
  - **Proposed**: already reflected in the design, approval pending.
  - **To confirm**: applied at the owner's direction; its priority or wording is still to be confirmed.
- "The owner" is the project owner, who approves requirements and makes the open decisions. "The user" is whoever runs msgarc.
- A requirement whose approved text has a pending revision shows the revised text; its Status says so and the approved text is listed in the notes. A priority that is not set yet is written as Undecided.
- IDs are stable and are not reused. Retired IDs: R31, IC8, D4, D10, U4, U9, A1, A2, A4, F3, RISK2, RISK12.

## Terms

- Item: one message or one email.
- Container: a chat room in a messenger, a thread in email.
- Source: where items come from, such as a messenger account or a mail account.
- Source kind: the type of a source, such as `chat` or `email`.
- Host: msgarc itself, as opposed to a source plugin.
- Restriction: a sensitivity mark on a source or an item.
- Scope: the set of restrictions one MCP connection is allowed to see.
- Shared serving: an embedding endpoint that someone else operates and that other users share, as opposed to local serving on the user's own machine.

## 1. Problems and goals

| ID | Statement | Status |
|---|---|---|
| P1 | Needed information cannot be found in past conversations (and mail). Basis: E4. Cost and frequency are unknown. | Approved |
| P2 | Connecting an archive that contains restricted material (for example work conversations) to a cloud LLM client can send that material outside. Cost and frequency are unknown. | To confirm |
| G1 | Needed information in past items can be found through LLM search. Resolves P1. Verification: the correct items of the evaluation query set appear in the top K; the numbers come from U3. | Approved |
| G2 | The backup keeps accumulating without human intervention. Resolves P1. | Approved |
| G3 | Items the user marked as sensitive do not leave through a connection that does not allow that mark. Resolves P2. Verification: R26. | To confirm |

Traceability:

- P1 → G1 → R4, R5, R6, R7, R8, R17, R33, R43, R44, R45, R46, R47, R48, R49, R53, R54, R55
- P1 → G2 → R1, R2, R10, R11, R12, R16, R35, R36, R37, R38, R39, R40, R41, R42, NFR1
- P2 → G3 → R26, R27, R28, R29, R34, IC5, IC6

Whether this set actually solves P1 depends on search quality, and the criterion for that (U3) does not exist yet. All features can be implemented and "cannot find it" can still remain.

## 2. Facts

### Environment

- E1. The runtime environments are Windows 11 and Linux.
- E2. Personal use, single user.
- E3. An embedding model can be used at night.
- E4. The most painful problem is that information in old conversations cannot be found.
- E5. Email is the first real source, ahead of a messenger (owner decision, 2026-11-28). The mail account is reached over IMAP.
- E6. The candidate machine for local serving is a laptop with a discrete GPU. Its dedicated GPU memory is not verified (U2).
- E7. The primary MCP client is the latest Claude Code.
- E8. The target setup runs Claude Code through an API gateway (`ANTHROPIC_BASE_URL` is overridden).
- E9. The first messenger is Microsoft Teams with a work account (owner decision, 2026-12-04). Its messages are read from the cache that the Teams desktop client keeps on the PC, with a parser of msgarc's own, not through an API ([ADR 0016](adr/0016-teams-plugin-reads-the-desktop-cache-with-a-parser-of-its-own.md)).

### External

- F1. The FTS5 `trigram` tokenizer cannot match search terms shorter than three characters with MATCH. [SQLite FTS5 documentation, section 4.3.4]
- F2. The default FTS5 `unicode61` tokenizer splits on whitespace and punctuation, so it cannot find a word inside a Korean space-delimited unit. [SQLite FTS5 documentation, section 4.3.1]
- F4. Claude Code, in its v2 client runtime, first asks HTTP and stdio servers for MCP 2026-07-28 and connects with that version if the server supports it. `MCP_PROTOCOL_NEGOTIATION=legacy` turns this off. [Claude Code MCP documentation, https://code.claude.com/docs/en/mcp, checked 2026-11-27]
- F5. MCP 2026-07-28 removed the `initialize` handshake and sessions, and requires the `Mcp-Method` and `Mcp-Name` headers on Streamable HTTP requests. [MCP 2026-07-28 changelog]
- F6. The Skills extension (`io.modelcontextprotocol/skills`) became Final as SEP-2640 on 2026-09-13 and delivers skill files as resources on top of MCP 2026-07-28. [SEP-2640, https://modelcontextprotocol.io/seps/2640-skills-extension]
- F7. Claude Code uses skills exported by MCP servers from v2.1.331. The `allowed-tools` of such skills is not applied. [Claude Code skills documentation, checked 2026-11-27]

## 3. Assumptions

- A3. The main language is Korean. Basis: the need to overcome the limits of Korean search (R4).
- A5. The shared serving API is an OpenAI-compatible embeddings API. Basis: only that it is a common format. Verification: U7. If wrong, the host needs one more dedicated client.
- A6. Claude Code loads MCP skills only in interactive sessions that connect directly to Anthropic. Basis: one blog post; not confirmed in official documentation. Verification: connect a server that supports the skills extension and check `/skills` once. If wrong, OOS4 removed a feature in an environment where skills would have loaded.

## 4. Requirements

### Functional

| ID | Requirement | Priority | Verification | Basis | Status |
|---|---|---|---|---|---|
| R1 | WHEN ingest runs THEN the system SHALL add to the store the items that appeared in the source since the previous run. | Must | After N items are added to the source and ingest runs, the stored count grows by exactly N. | G2 | Approved |
| R2 | IF an already stored item is ingested again THEN the system SHALL not store it twice. | Must | Running ingest twice on the same input does not change the item count. | G2 | Approved |
| R3 | The system SHALL preserve source kind, container, sender, time and body for every item. | Must | The five fields of stored samples match the originals. | G1 | Approved |
| R4 | WHEN a Korean search term of two or more syllables is given THEN the system SHALL include in the results the items that contain the term as a substring. | Must | Searching for "회의" returns both the items containing "회의를" and those containing "주간회의". | F1, F2 | Approved |
| R5 | WHEN there are items whose wording differs from the search term but whose meaning is the same THEN the system SHALL also return results based on semantic similarity. | Should | In the evaluation query set, correct items that share no keyword with the query appear in the top K. Numbers come from U3. | owner | Approved |
| R6 | WHEN an item and a count N are given THEN the system SHALL return the N items before and after it in time order within the same container. | Must | The returned items are in the same container and in time order. | G1 | Approved |
| R7 | The system SHALL allow the search range to be restricted by source kind, container, period and sender. | Should | No item outside the conditions is in the results. | G1 | Approved |
| R8 | The system SHALL provide search (R4, R5, R7) and context lookup (R6) through an interface that an LLM agent can call. | Must | An agent session performs a search followed by a context lookup without human intervention. | G1 | Approved |
| R9 | The system SHALL allow stored items to be queried with the standard `sqlite3` CLI without loading extensions. | Should | The stock `sqlite3` opens the DB and a SELECT on items succeeds. | owner, C2 | Approved |
| R10 | IF ingest, index or embed is interrupted THEN the system SHALL complete on rerun without loss or duplication. | Must | Killing the process mid-work and rerunning gives the same final state as an uninterrupted run. | G2 | Approved |
| R11 | WHERE embedding is enabled, WHEN the configured time arrives THEN the system SHALL start the embed job. | Must | With embedding enabled, a record of the embed run appears at the configured time without human intervention. | owner, E3, R23 | Approved; the `WHERE` clause is Proposed |
| R12 | The system SHALL be able to run as a daemon (a resident process). | Must | The process survives closing the terminal, and scheduled runs and MCP responses continue. | owner | Approved |
| R13 | WHILE the daemon is running the system SHALL report the current state through a CLI command. | Must | The running job, the last run result and the next scheduled time are printed. | owner | Approved |
| R14 | WHILE the daemon is running the system SHALL run ingest, index and embed immediately through a CLI command. | Must | A run record for the job appears right after the command, outside the scheduled time. | owner | Approved |
| R15 | WHILE the daemon is running the system SHALL stop the daemon through a CLI command. | Must | The process is gone after the command, and the job that was in progress recovers on rerun as in R10. | owner | Approved |
| R16 | IF the PC was off or the daemon was down at the scheduled time THEN the system SHALL run the missed job at the next startup. | Should | Starting after the scheduled time has passed begins embedding without human intervention. | G2, R11 | Approved |
| R17 | WHEN items of a new source kind are stored THEN the system SHALL apply the existing search, context lookup and MCP tools to those items without change. | Must | After an email source is added, mail items are searched and looked up with the same tool names and arguments. | owner | Approved |
| R18 | The system SHALL take the bind address of the HTTP transport from configuration. | Must | With a loopback address, connections from other devices are refused; with a LAN address they are accepted. | owner | Approved |
| R19 | IF an HTTP request has no valid token THEN the system SHALL reject it. On a loopback bind, requests without a token are the exception when anonymous loopback is enabled in configuration. | Should | On a loopback bind, a request without a token cannot call a tool. With anonymous loopback enabled, it is served with the configured scope. | E1, G3 | Proposed revision |
| R20 | WHEN an IMAP, POP3 or Outlook PST source is configured THEN the system SHALL ingest its mail as items grouped into threads, the sent mailbox included where the source holds it (IMAP, PST), and continue from the last committed position on the next run. | Should | Against an IMAP server, a POP3 server and PST files, the first run stores every mail; a mail added afterwards is the only one the next run fetches, and a PST file that did not change is not read again; a reply and the mail it answers share a container, and so does a chain of replies that each name only their parent, in whatever order they arrive; a mail in two PST files of one source is stored once. | E5, R17 | Proposed revision |
| R21 | The system SHALL allow a new source kind to be added without rebuilding the host. | Should | With the host executable unchanged, adding only a plugin file and configuration makes that source's items ingested and searchable. | owner | Approved |
| R22 | IF a plugin fails or emits items that violate the contract THEN the system SHALL record the run as failed and leave already stored items unchanged. | Must | After running a plugin that deliberately emits broken output, the stored count and content are unchanged and a failure record exists. | R10, R21 | Approved |
| R23 | WHERE embedding is disabled, the system SHALL provide ingest, index, keyword search, context lookup and the MCP tools without an embedding endpoint. | Should | With embedding disabled, the tests for R1-R4 and R6-R8 pass and the embedding endpoint is not called. | owner | Proposed |
| R24 | WHEN an item is given THEN the system SHALL return the ancestor and descendant items connected to it by reply relations. | Should | Looking up the middle item of a three-level reply chain returns both ancestors and descendants. | owner | Proposed |
| R25 | The system SHALL accept Windows UNC paths in every path entry of the configuration exactly as it accepts drive paths. | Must | With the plugin input folder, the plugin executable, the data folder and the DB each placed on a UNC path, ingest and search work. | owner | Proposed |
| R26 | IF an item carries a restriction that the scope does not allow THEN the system SHALL not include that item in any MCP tool response of that scope. | Should | An item restricted `corp` is absent from the responses of all five tools in a scope that does not allow `corp`, and present in a scope that does. | P2, owner | To confirm |
| R27 | The system SHALL record, for every query request over MCP and the CLI, the time, connection path, scope, tool and result count, without item bodies. | Should | Each query leaves one line, and the line contains no item body. Authentication failures are also recorded. | G3 | Proposed |
| R28 | IF a plugin declares fewer restrictions than before THEN the system SHALL keep the restrictions already attached until the user explicitly instructs otherwise. | Should | Re-ingesting with a plugin whose restriction declaration was removed keeps the items hidden in the narrower scope. After the explicit instruction they are visible. | G3 | Proposed |
| R29 | IF a chunk contains an item with a restriction that the embedding endpoint is not allowed to receive THEN the system SHALL not send that chunk to the endpoint. | Should | After ingesting a source with a disallowed restriction, the requests of the embed stage do not contain its content. The items are still found by keyword search. | G3 | To confirm |
| R30 | IF the endpoint's model changes so that the same input yields a different vector THEN the system SHALL stop semantic search and show the reason in the status. | Should | After the fake endpoint's vectors are changed, `semantic` in the search response is `unavailable` and `status` shows the reason. | R5, C6 | To confirm |
| R32 | IF the configured chunk length exceeds the input length the embedding endpoint can use THEN the system SHALL not start embedding and SHALL report the reason. | Should | Running the embed stage against a fake endpoint that silently truncates input at N characters, with a chunk length above N, leaves the stage failed and zero vectors stored. | R5, C6 | Proposed |
| R33 | WHEN a recipient or a folder condition is given THEN the system SHALL return only the mail items whose recipients or folder contain it. | Should | Searching with a recipient name returns the mails addressed or copied to that person and no others; searching with a folder returns only the mails of that folder. | owner, D8 | Proposed |
| R34 | The system SHALL include recipient addresses in an MCP response only for a scope whose configuration allows them. | Should | The same mail looked up in a scope without the setting carries recipient names and no address, and a recipient filter by address finds nothing there; in a scope with it the addresses are present. | owner, P2 | Proposed |
| R35 | WHEN conditions on items and on attached files are given THEN the system SHALL list the attachments that meet them, each with its name, type, size and whether its original is kept. | Should | After a mail with two attachments is ingested, a condition on the sender lists both, and a condition on the file name or type lists the one it names. | owner, D11 | Proposed |
| R36 | WHEN the original of an attachment is asked for THEN the system SHALL write it to a file only if it is what the item describes, and otherwise SHALL say whether it is gone, unreachable or changed. | Should | The original of an ingested attachment is written with the bytes of the source; after the source's file is changed or removed, nothing is written and the answer names which of the two happened. | owner, D11, G2 | Proposed |
| R37 | WHEN the user removes the items that meet conditions THEN the system SHALL drop their text, sender, recipients and attachments from the archive and from every search, and SHALL not store such an item again when its source sends it. | Should | After a removal by sender, a search for a word of those items finds nothing, the stored rows hold no text, and a full re-ingest of the source leaves both as they are. | owner, G2 | Proposed |
| R38 | WHEN the user removes the originals of attachments THEN the system SHALL have the plugin delete each original that the plugin owns and that no remaining attachment of the source needs, SHALL keep the items, and SHALL never delete a file of the user's. | Should | After a removal, the plugin's copy of an original that only the selected attachments had is gone, one that another item still has is there, a file in the source's own folder is untouched, and the items are still found. | owner, D11 | Proposed |
| R39 | IF a removal is interrupted, or a plugin cannot delete, THEN the system SHALL finish deleting the originals on a later run without removing anything else. | Should | With a plugin that fails, the removal is recorded and the originals stay listed; once the plugin answers, the next ingest of the source deletes exactly those. | R10 | Proposed |
| R40 | WHERE a schedule entry sets an interval, WHEN a multiple of the interval arrives THEN the system SHALL run the entry's stages, and WHERE the entry names a source, SHALL ingest that source only. | Should | With two sources and an entry for one of them every 15 minutes, a run record of that source appears at each quarter of an hour and none of the other source. | owner, G2 | Proposed |
| R41 | The system SHALL keep for every item the category its source plugin states, a class of the system with a name of the plugin, or none, and SHALL replace it when the plugin states another one for that item. | Should | An item whose record carries `auto/gerrit` is stored with it; the same item sent again with another category, or with none, is stored with that. A class the system does not know fails the run. | owner | Proposed |
| R42 | WHEN the rules by which a plugin states categories change THEN the system SHALL have the plugin state the category of every stored item of its source again, without reading the source. | Should | After the rules of a plugin's configuration change, the next ingest gives items stored before the categories of the new rules, with the source unreachable. An interrupted replay completes on a later run. | owner, R10 | Proposed |
| R43 | The system SHALL leave items of the class `noise` out of a search unless the request names it, and SHALL restrict a search to the categories a request names, for keyword and for semantic search alike. | Should | A search for a word of a `noise` item finds it only when the request names `noise`; a request for `auto/gerrit` finds no other item, by keyword and by meaning. | owner, R7 | Proposed |
| R44 | WHEN a line cannot show the whole text of an item THEN the system SHALL show the part that matched and SHALL let the client read the rest. | Should | A search for a word far into a long mail returns a line that holds the word and says where the line starts in the text; reading on from where the line ends reaches the end of the text without a gap or a repeat. | owner, G1 | Proposed |
| R45 | WHEN a search finds nothing THEN the system SHALL say, from what the scope sees alone, which change of the request would find items and which words of the query no text holds. | Should | A search for words that no item holds together names `mode` `any`; a search for a sender's name names it as a word in no text and as a word in a sender name, with the names it names; a word, a sender or a room that only hidden items have gives the answer of one that no item has. | owner, G1 | Proposed |
| R46 | WHEN a search term is part of the file name of an attachment of an item THEN the system SHALL find that item as it finds one whose text holds the term. | Should | A mail whose text does not name its attachment `임대차계약서_최종.pdf` is found by `계약서`, by `pdf` and by the whole name, alone, with a word of its text and under `any`; a hidden or deleted item is not found by its attachment name; after an ingest that changes only the attachments, the new name finds the item and the old one does not. | owner, G1 | Proposed |
| R47 | WHEN a search asks for a time order THEN the system SHALL return every item that its words and filters select, each once, oldest or newest first, a page per call, and SHALL say how many items they select. | Should | For a word with more matches than the ranking takes, the first item under `oldest` is the earliest match and under `newest` the latest; reading on with each `next_cursor` gives every match once without a gap, also with an ingest between two pages; `matches` equals the number of items such a read returns; hidden items between the matches change no page, cursor or count. | owner, G1 | Proposed |
| R48 | WHEN a search gives filters and no term THEN the system SHALL list the items the filters select. | Should | A request with a `sender` and a time span and no query lists that sender's items of the span across containers, newest first, or oldest first on request, without deleted and `noise` items; a `sender` with no item in the time span names leaving out the span in `would_match`; a request with neither a query nor a filter is a tool error. | owner, G1 | Proposed |
| R49 | WHERE the configuration of a source names the senders under which the user writes, the system SHALL return those names with the source to a client that sees it. | Should | `sources` returns the names of the configuration that a visible item has as a sender with the source in a scope that sees it, and neither the source nor its names in one that does not; a name passed as `sender` lists the user's items of the source; a configuration with a value that is not a list of names is refused by name and line; `msgarc status` warns for a name that no item of its source has as a sender. | owner, G1 | Proposed |
| R50 | WHEN a Microsoft Teams source is configured THEN the system SHALL ingest each message that the desktop client's cache holds for the source's account once, as an item of its conversation with its last text, and SHALL mark as deleted a stored message that the cache marks deleted. | Should | On a synthetic cache that Edge, the engine of the client, wrote, a run stores every message of the account once, also one that the cache holds twice; an edited message has its last text; a deleted message is marked deleted; a reply points at the message it answers; a damaged part of the cache that holds the account's records stores nothing. | E9, R17 | Proposed |
| R51 | WHEN a Jira Data Center source is configured THEN the system SHALL ingest every issue its JQL selects as a container of the issue as created, its comments with their last text, and its changes of the configured fields, and SHALL lose no issue to an edit, a bulk edit or a failure during a run. | Should | Against a fake Jira, a run stores each issue with its creation, comments and kept changes once; an issue moved to another project keeps its container and its first key; an edited comment has its last text; an issue edited while a page is read, more issues in one second than a page holds, and a run killed at any line and run again leave no issue unwritten; the token goes to no other host and into no message. | owner, R17 | Proposed |
| R52 | WHERE the source of an item shows reactions to it or when it was edited THEN the system SHALL show them with the item, and SHALL give the time of a reaction only as the source gave it or as a bound from when it was first stored. | Should | A record with reactions and an edit time shows them on the lines of the item; a record without reactions keeps the stored ones and one with none removes them; a reaction without a time shows when it was first stored as `not_after`; a change of reactions or of the edit time alone indexes and embeds nothing again; the Teams plugin writes `edittime` and `emotions` of a message. | owner, R17 | Proposed |
| R53 | WHERE a source is configured as cold THEN the system SHALL keep its index in a file apart from the archive, without the text of its items, and SHALL read a text from the source when a query needs it. | Should | After a PST group is ingested as cold, the archive holds the source and its runs and no item of it, the index file holds no text, and a search and a context lookup give the texts that the same files give when ingested as an ordinary source. | owner, R17 | Proposed |
| R54 | WHEN a search names no cold source THEN the system SHALL leave cold items out and SHALL name the cold sources that the scope sees and that may hold matches. | Should | A search for a word of a cold mail finds no hit and names the source; the same search with the source named finds the mail; a scope that does not see the source is told nothing of it. | owner, R26 | Proposed |
| R55 | IF the text of a cold item cannot be read THEN the system SHALL answer with the item without its text and SHALL say that the text is unavailable. | Should | With the PST file taken away, a context lookup gives the sender, the title and the time of the mail and marks the text as unavailable; with the file back, under another name in the same folder, it gives the text. | R53 | Proposed |

Notes:

- R1 and R37: an item the user removed is not an item "that appeared in the source". When the source sends it again, the stored count does not grow.
- R11 and R19 as approved, before the proposed revisions:
  - R11: WHEN the configured time arrives THEN the system SHALL start the embed job.
  - R19: IF the bind address is not loopback THEN the system SHALL reject unauthenticated requests.
- R19 revision, reason: on Linux a loopback port is open to every user of the machine. The approved R19 assumed loopback can be trusted, and E1 breaks that assumption. The anonymous-loopback setting remains for a PC used by one person.
- R22 interpretation (pending approval): the design commits at each `cursor` record a plugin emits. The span confirmed by a `cursor` record before the broken output is stored as a valid partial success, and only the span after it is discarded. The approved verification wording ("stored count unchanged") holds for a run with no `cursor` record.
- R5 and R26, additional verification: in a scope where 90% of the chunks are hidden, a correct item with different wording among the visible chunks still appears in the results. Semantic results do not shrink because many chunks are hidden.
- R12-R15 and IC3 are verified on each of the two platforms.
- R26 and a source gone from the configuration: restrictions that the configuration attaches to a source are not stored, so a source without an entry in the configuration is hidden from every scope that is not cleared for everything. A source that is retired keeps its entry, with `enabled = false`.
- R44: a line shows 4,000 characters of a text. The part that matched is shown for a keyword match; a line found by meaning alone shows the start of its text ([ADR 0012](adr/0012-long-texts-show-the-match-and-are-read-on-with-an-offset-of-context.md)).
- R24 covers only reply relations between items inside a container. Chat rooms and mail threads are containers and are covered by R3, R6 and R7.
- R41 to R43: a category says what an item is and is no boundary; who may see an item is decided by restrictions alone (R26). R42 reaches as far as the stored record does: a rule that needs a field the record does not hold applies to old items only after a full re-ingest.
- R50: the source is the client's cache, which holds what the client synced on that PC, not the account's whole history. A message the client drops from its cache stays in the archive; only one that the cache marks deleted is marked deleted (D2). A cache that holds several accounts is read by one source per account ([Teams plugin](design/plugins.md#teams-plugin)).
- R51: the plugin loses no issue as long as Jira's index catches up with an edit within the configured index lag, 15 minutes by default, and no clock it takes `until` from, Jira's `serverTime` or a proxy's `Date`, runs ahead by more than that. An issue past either limit is read when it is edited again. An incremental run finds an issue by its `updated` time, so an issue that comes into the result of the JQL without an edit, and a comment that becomes visible to the account without an edit of its issue, is read only when the issue is edited or the source is read with `--full`, unless the issue was last updated within the index lag before the cursor, which the next run reads again: the account gains a security level or a role, the definition of a saved filter that the JQL names changes, or a function in the JQL depends on the time, such as `openSprints()` or `startOfMonth()`. An issue whose answer the plugin cannot read is left out with a warning in the log, whatever the index lag, until it is edited into a form the plugin reads ([Jira plugin](design/plugins.md#jira-plugin), under Limits).
- R25 applies to the daemon and plugins that run on Windows. Path entries of a Linux daemon are POSIX paths.
- R25 conflicts with R9 when the DB is on a UNC share: SQLite must then be opened with an exclusive lock, and `sqlite3` cannot open the DB while the daemon runs. The basis is the SQLite WAL documentation. Whether to keep the DB local or accept this limit is the owner's decision. Details are in [Paths](design/overview.md#paths-r25).
- R28 and plugin declarations: a plugin's declaration counts as the user's intent (see IC5). R28 follows declarations that add restrictions as they are and requires an explicit instruction only for declarations that remove them. Exposing hidden material through a mistake during a plugin update is judged more costly than giving one more instruction. This judgment is to be confirmed.
- R32, reason: the serving side chooses the model, so the input limit is not known in advance. If the server silently truncates input over the limit, the tail of the chunk drops out of search and no error reveals it.
- Remote plugin execution is not a separate requirement. It follows from R21 and NFR2; the method is in [Remote execution (SSH)](design/plugins.md#remote-execution-ssh).

### Non-functional

| ID | Requirement | Priority | Verification | Basis | Status |
|---|---|---|---|---|---|
| NFR1 | The system SHALL finish scheduled runs without human intervention. | Must | The new items of one day are searchable the next morning. | E3 | Approved |
| NFR2 | The system SHALL not send item bodies, during ingest, index and embed, to any machine other than those the user named in the configuration. | Should | While those stages run, no connection sends item bodies to a machine that is not in the configuration. Connections that fetch from the source are excluded. | E2, E1 | Approved |
| NFR3 | Upper bound on the response time of one search. | Undecided | Number undecided; depends on U1. | G1 | Approved |
| NFR4 | The system SHALL not require re-ingest or conversion of already stored items when a new source kind is added. | Must | The count, content and search results of messenger items are the same before and after an email source is added. | owner | Approved |
| NFR5 | The system SHALL keep the requests sent to the embedding endpoint at or below the configured requests per minute. | Could | The requests per minute counted by a fake endpoint do not exceed the configured value. | C6 (shared server) | Proposed |

Notes:

- NFR2: content crosses machines when the daemon and a source are on different machines, for example a Linux daemon that runs a plugin on Windows 11 over SSH. The embedding endpoint is a machine the user named in the configuration, so it complies; item bodies and search queries do go to that server.
- NFR3: the time of one search is set by the query embedding call and the vector scan. The scan took 0.1 s over 300,000 chunks in the design's measurement. The query embedding time depends on the endpoint and is settled by U7.

## 5. Interface contracts

- IC1. The DB file opens with the `sqlite3` CLI without extensions, and the item table is readable with a plain SELECT. Verifies: R9.
- IC2. The MCP server provides the same tool set over the stdio and HTTP transports. Verifies: R8, R26. Basis: C5, C7.
  - The tools are `search`, `context`, `range`, `sources` and `containers`. Argument formats and defaults are defined in [Tools](design/mcp.md#tools). `source`, `kind` and `container_id` accept multiple values. (Proposed)
  - The server targets MCP 2026-07-28 and also accepts legacy clients, without sessions. The tool set and the scope behavior are the same in both cases.
- IC3. IF the daemon is not running, the control CLI exits with a non-zero exit code and prints the reason. Verifies: R13-R15.
- IC4. Every item has a source kind value, and both the MCP tools and the DB distinguish and filter items by it. Verifies: R7, R17, NFR4.
- IC5. A plugin tells the host the source kind once per source (in `describe`) and passes, for every item, an identifier unique within the source, the container, the sender, the time and the body. Verifies: R1, R2, R3, R21, R22.
  - Optional fields: the order within the same timestamp (`seq`) and the identifier of the parent item (`reply_to`). Verifies: R6, R24. (Proposed)
  - The host passes the previous cursor and a per-source state folder in the request. The host stores a cursor and the items received before it in one transaction. Verifies: R1, R2, R10. (Proposed)
  - Requests and records are UTF-8. Before ingest the host checks the protocol version and the source identity with `describe`. (Proposed)
  - Optional for an attachment: who keeps its original (`stored`), the plugin's own `ref` to it, its `hash`, and whether it is shown inside the body. A plugin with the capability `attachments` hands an original out on request. Verifies: R35, R36. (Proposed)
  - Optional restrictions: for the whole source (`restrictions` in `describe`) and for one item (`restrictions` in `item`). Configuration can also attach restrictions to a source. The host merges them. Verifies: R26.
  - The user chooses and configures plugins, so a plugin's declaration is the user's intent. Plugin restrictions and configuration restrictions therefore carry the same weight. The plugin marks sensitivity; filtering is the host's job.
- IC6. An MCP connection belongs to exactly one scope. HTTP gets its scope only from a token (anonymous loopback, when enabled, gets the scope named in the configuration); stdio gets it from a launch argument or, when that is omitted, from `mcp.stdio.default_scope`. A connection with no scope sees only unrestricted items. The host does not store the token itself; only its hash is in the configuration. Verifies: R26.
- IC7. The host sends the embedding endpoint a model name and an array of strings and receives an array of vectors in the same order. The host adds the query and document prefixes and normalizes the vectors it receives. Verifies: R5, R11.

## 6. Constraints

- C1. The host is implemented in Rust.
- C2. The store is SQLite + FTS5.
- C3. The daemon and the CLI run on Windows 11 and Linux, with the same functionality on both.
- C4. The development process follows the project's development rules ([conventions](dev/conventions.md), [test process](dev/test-process.md), [versioning](dev/versioning.md)): code and commits in English, RED → GREEN, branches, Conventional Commits.
- C5. The LLM interface is MCP, and both the stdio and HTTP transports are supported.
- C6. Embeddings are obtained only from a served endpoint: either a shared endpoint that someone else operates or a model served on a local machine. The host does not load a model in its own process. With a shared endpoint the operator chooses the model, so the host cannot assume a particular one; local models are used the same way.
- C7. The MCP server targets the 2026-07-28 specification.

## 7. Out of scope

- OOS1. Write actions toward a source, such as sending or replying to messages and mail. The archive never changes a source. Inside the archive the user can remove items and the originals of attachments (R37, R38); nothing else in it is edited.
- OOS2. Multi-user and permission management (E2). Scopes are not permission management; they let one user divide what each of their own MCP clients may receive.
- OOS3. A GUI for search. Only LLM tools and the CLI.
- OOS4. Exporting search guidance through the MCP skills extension. Reason: according to E8 and A6, skills do not load in the target setup. Guidance is delivered through tool descriptions instead, which limits it to the size of a tool description; longer guidance goes into a local skill file. The conditions for revisiting are in [Skills over MCP: not included](design/mcp.md#skills-over-mcp-not-included).

Proposed exclusions, pending approval:

- Linking the same person across sources.
- A two-level container structure (threads inside a chat room, mail folders).
- TLS termination.
- Encryption of the DB at rest (conflicts with R9).
- A plugin sandbox.

## 8. Open decisions

| ID | Decision | Decided when | Design proposal |
|---|---|---|---|
| D1 | Which messenger, and the first source plugin | Owner, 2026-12-04 | Microsoft Teams (E9), through the plugin `msgarc-plugin-teams`, which reads the cache of the desktop client with a parser of its own ([ADR 0016](adr/0016-teams-plugin-reads-the-desktop-cache-with-a-parser-of-its-own.md)) |
| D2 | Handling of items edited or deleted at the origin (depends on D1) | Implementation; for Teams, 2026-12-04 | An edit overwrites. A delete leaves a tombstone and removes the item from FTS and chunks; a deleted item that arrives again is restored. The host deletes only the items a plugin names with a `delete` record; items that are no longer seen in a re-ingest are kept. For Teams (R50), an edited message arrives with its last text and replaces the stored one, a message the cache marks deleted becomes a `delete` record, and a message the client dropped from its cache is kept |
| D3 | Embedding model | After evaluation | With shared serving, the serving side decides. With local serving, choose by evaluation only if a choice exists |
| D5 | Behavior of stdio MCP search when the daemon is not running | Design | The daemon is required; fail with a clear error |
| D6 | How autostart is registered | Start of work | Windows 11: the current user's Run registry key. Linux: a systemd user service. A Task Scheduler logon trigger is not the default: there is a reported case of `schtasks` requiring elevation to register one (not verified) |
| D7 | Run interval of ingest and keyword indexing | Owner, 2026-11-30 | By default the same scheduled time as embedding. A schedule entry may instead set an interval and name one source, so that each source is read as often as it needs (R40) |
| D8 | Which email source | Owner, 2026-11-28 | IMAP, through the plugin `msgarc-plugin-imap` ([ADR 0004](adr/0004-imap-mail-plugin-on-rust-imap-and-mail-parser.md)); POP3 as a second reference, through `msgarc-plugin-pop3` ([ADR 0005](adr/0005-pop3-plugin-beside-imap-in-one-mail-plugin-crate.md)); archived Outlook mail from PST files, through `msgarc-plugin-pst` ([ADR 0006](adr/0006-pst-plugin-on-outlook-pst-with-pstsmith-fixtures.md)) |
| D9 | Default bind address | Start of work | `127.0.0.1` |
| D11 | Backup range for attachments | Owner, 2026-11-30 | The metadata of every attachment in the archive; the originals where the source plugin keeps them ([ADR 0008](adr/0008-plugins-keep-attachment-originals.md)). The file name of an attachment is indexed with the text of its item (R46); its content is not indexed |
| D12 | Plugin transfer format and language restrictions | Design | A separate executable + JSON Lines, no language restriction |
| D13 | Whether to rely on scopes or on an isolated deployment | Owner | Single-account deployment (prevents mistakes) or isolated deployment (a boundary) |
| D14 | Which source's bodies go to which endpoint | Owner | All to shared serving, all to local serving, or restricted by restriction (R29) |

## 9. Unverified items

- U1. The order of magnitude of the conversation volume (total items, daily growth). The numbers for NFR1 and NFR3 depend on it. How to resolve: check the export file size or the messenger's statistics once. **Highest priority.** The vector index needs 102 MB per 100,000 chunks (1024 dimensions, int8); multiply by the volume once it is known.
- U2. The dedicated GPU memory of the local serving machine (E6). How to resolve: check once on that machine.
- U3. The evaluation criteria for R5 and G1. How to resolve: pick 20 to 30 queries from real conversations and mark the correct items.
- U5. Whether the PC is on at the scheduled time. If it sleeps, the scheduled run slips until it wakes and the verification of NFR1 can fail. How to resolve: check the power settings.
- U6. The `sqlite3` version of the Linux distribution. Below 3.43, querying the FTS table drops out of the verification of R9. How to resolve: run `sqlite3 --version` once.
- U7. The shared serving's embedding model name, API format, authentication method, input length limit and rate limit. How to resolve: check the endpoint's documentation or make one call. **Highest priority on the embedding side.** If the API is OpenAI-compatible, A5 holds and the design stands. Otherwise A5 is rejected and the host needs one more dedicated client.
- U8. Which client will attach to scopes other than the unrestricted-only scope (`cloud` in the example configuration), and which protocol version it speaks. How to resolve: check its documentation when the client is chosen. This is why legacy clients are still accepted.

## 10. Risks

| ID | Risk | Status |
|---|---|---|
| RISK1 (D1, D2) | The messenger is undecided. The definition of "source" in R1-R3 and the handling of edits and deletes can change during implementation. | Accepted |
| RISK3 (U3) | There are no search evaluation criteria, so the numbers for R5 and G1 are empty. Email bodies are long and quoted replies repeat, so an evaluation set built on messenger data may not fit. | Accepted |
| RISK4 (U1) | The conversation volume is not verified, so the numbers for NFR1 and NFR3 are empty. | Accepted |
| RISK5 (U2) | Whether the local serving machine can serve a candidate model is not verified. Query embedding during the day is an endpoint call and works whenever the endpoint responds. | Accepted |
| RISK6 (D12) | The plugin transfer format is decided in the design. | Accepted |
| RISK7 | Within one account a scope is not a security boundary. A process with the same user's rights can run with a different scope or read the DB directly with `sqlite3`; this remains as long as R9 is kept. A boundary exists only when the credentials that can see a restriction and the DB file are not in the client's account. Placing the daemon on another machine or under another account achieves that with no new feature. The user decides which deployment to use (D13). | To confirm |
| RISK8 | Plugins run with the user's rights and without a sandbox. A malicious plugin can read the user's files. Accepted on the premise that plugins are code the user chose. | Proposed |
| RISK9 | Instructions embedded in archived content can steer an LLM that reads the results. The host's tools only read and cannot change the scope, so damage through the host is limited to exposure within the allowed scope. The host cannot prevent misuse of other tools the LLM has. | Proposed |
| RISK10 | Plain HTTP opened beyond loopback exposes the token and content to eavesdropping. Remote access uses stdio over SSH. | Proposed |
| RISK13 | An agent with a shell reads archived text through the CLI and can be steered by it into running `msgarc prune`. A removal cannot be undone. The daemon records every removal and cannot tell the agent from the owner; holding such a command for confirmation is up to the agent's permission settings ([ADR 0009](adr/0009-the-user-removes-items-and-originals.md)). | Proposed |
| RISK11 | With shared serving, embedding and semantic search depend on that server's uptime, rate limits and model replacement. The content of personal conversations goes to that server, and logging on the server side is out of the user's control. Whether the archived material may be stored on the machine and sent to that endpoint is for the user to check against the rules that apply to it. | Open |

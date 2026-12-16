# Changelog

All notable changes to msgarc are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html) as [docs/dev/versioning.md](docs/dev/versioning.md) describes. `0.0.z` releases are alpha: any of them may break any contract.

## [0.0.13] - 2026-12-16

### Added

- A source with `cold = true` is a cold archive ([ADR 0021](docs/adr/0021-cold-sources-keep-an-index-and-read-texts-from-the-source.md), [Cold archive](docs/design/cold-archive.md)): msgarc keeps its index in a file of its own, `cold/<n>.db` below the data folder, without the texts, and the plugin reads a text from the source when a query needs it. `archive.db` holds the source and its runs alone. `search` and `containers` cover a cold source where `source` names it alone; any other search lists in `cold` the cold sources that may hold matches, each with `up_to`, and the CLI prints them. `sources` marks such a source with `cold`. A line whose text cannot be read now, such as while its file is away, has `text_unavailable`. Semantic search does not cover cold sources, and `msgarc prune` refuses their items.
- Plugin protocol: a plugin with the capability `read` gives each `item` a `ref` and answers the op `read` with the texts behind refs, one line for each. Both are optional, and the protocol stays version 2. `msgarc-plugin-pst` answers it, and `msgarc-plugin-jsonl` with `read = true`.
- `msgarc attachment get` hands out the attachments of mail in PST files, read from the file without a copy. Mail stored before gets them with `msgarc run --source NAME --full`. A mail attached as a message is still described only.
- `recursive = true` has `msgarc-plugin-pst` read the subfolders of a folder in `paths`.

### Changed

- The database schema is version 10. The table `item_refs` and the column `sources.cold_no` are new. The migration runs when the daemon starts and cannot be undone.
- `msgarc-plugin-pst` names a file by its size and its first 64 KiB instead of its path: a file that was moved or renamed within `paths` is not read again. The cursor of earlier versions is taken over.
- An ingest of PST files reads the data of every attachment once, for its exact size, its type and its hash, so it takes longer than before.
- A line of the audit log of a query that read texts of a cold source carries `read=` with their number.

### Fixed

- `msgarc-plugin-pst` passed over every mail without the part of a message that holds recipients and attachments, with a warning in its log: in two public PST files, 39 % and 30 % of the mails. They are read now. To get them from files already ingested, run `msgarc run --source NAME --full` once.
- A mail whose plain body holds whitespace alone was stored with an empty text although it had an HTML body, by the PST, IMAP and POP3 plugins. The HTML body is read in its place. `--full` corrects stored mail that the source still has.
- A request over HTTP that was refused for its token, host, origin or size could end in a reset connection instead of the 401, 403 or 413, mostly on Windows under load.

## [0.0.12] - 2026-12-14

### Added

- A plugin may state other ids of the container of an item, and msgarc makes one container of those that share one ([ADR 0020](docs/adr/0020-containers-carry-aliases-and-the-host-merges-those-that-share-one.md)). An `item` record takes `container.aliases`, an array of strings, none empty, and so does a line of the answer to `annotate`, whose aliases are added to the container the stored item is in. Where the id and the aliases of an item name several containers of its source, the one stored first takes the items, ids and aliases of the others, in whatever order the items arrive. A merge is not undone, also when a later record states fewer aliases. An empty alias fails the run. The protocol stays version 2: the field is optional.
- `msgarc-plugin-imap`, `msgarc-plugin-pop3` and `msgarc-plugin-pst` state as aliases what names the thread of a mail: its own id, `In-Reply-To`, every id of `References` and the conversation of `Thread-Index`, at most 100. A thread now holds where a reply names its parent alone, where `References` was cut, and where a client wrote neither header but kept the conversation index of Outlook. The subject names no thread. The `annotator` of the plugins carries the version of these rules, so the first ingest after the update groups the stored mail of a source again from the headers the archive keeps, also mail that the server no longer has. That happens after a fetch that succeeded.

### Changed

- The database schema is version 9. The table `container_keys` is new. The migration runs when the daemon starts and cannot be undone.
- A container that took the items of another is chunked again as a whole, and with an embedding endpoint its chunks whose text changed are embedded again. The id of a container that was merged into another names nothing afterwards: `container_id` of `search` finds nothing for it.

## [0.0.11] - 2026-12-09

### Added

- The lines of `msgarc search` and `msgarc context` end with `(edited)` where the source edited the item, and with its reactions by key, earliest first, such as `{ok 3: 김서연, 정민준; like 1}`: each key with how many people reacted and the names the line has, and `N more keys` for the keys it leaves out. `--json` gives the times.

## [0.0.10] - 2026-12-09

### Added

- A plugin may write the reactions to an item and when its source last edited it ([ADR 0019](docs/adr/0019-items-carry-the-reactions-and-the-edit-time-their-source-shows.md)). An `item` record takes `edited_ts` and `reactions`, every reaction the item has at the source, each `{key, sender: {id, name}, ts}`. A record without `reactions` keeps the stored ones, and `[]` deletes them. msgarc keeps when it first stored each reaction. A change of reactions or of the edit time alone indexes and embeds nothing again. A reaction without a key, with a key of more than 128 characters, or with neither a sender id nor a sender name, and a time without an offset, fail the run. The protocol stays version 2: the fields are optional.
- `msgarc-plugin-teams` writes the edit time of a message from `properties.edittime` and its reactions from `properties.emotions`, with the name of who reacted where the cache holds their profile. The shape of `emotions` was not seen in a cache of the current client: a message whose `emotions` do not read is written without reactions and with a warning, and `--stats` prints the lines `edited`, `with reactions`, `reactions` and `reactions that do not read`, so that a cache can be checked before its reactions are relied on.
- A line of `search`, `context` and `range` shows `edited_at` and the reactions of its item by key, earliest first: `count` people reacted with the key, `by` names those the source named, `at` is the earliest time the source gave for one of them, and `not_after`, for reactions without a time, is when msgarc first stored the earliest of them, before which it was made. Reactions without a time stand in the order the plugin wrote them. A line lists 20 keys and 20 names of each, and counts the other keys in `reactions_more`.

### Changed

- The database schema is version 8. `items` gains `edited_ms`, and the table `item_reactions` is new. The migration runs when the daemon starts and cannot be undone.

## [0.0.9] - 2026-12-07

### Added

- A source takes `secrets`, a list of the variables that hold its password or token ([ADR 0018](docs/adr/0018-plugins-receive-secrets-in-the-request.md)). Each time the plugin runs, msgarc reads the values from its own environment and sends them in the request, in the field `secrets`, with every op but `describe`. That is the environment of the daemon, except for `msgarc plugin check NAME --fetch`, which reads them from the environment of the shell that runs it. They never become variables of the plugin's environment, so a plugin that runs on another machine through `ssh` gets them over its connection, and nothing has to be set on that machine. Only `fetch` needs them all: a name that is not set, or whose value is not UTF-8, fails the run of that source before msgarc starts the plugin for `fetch`, and the message gives the name only. `annotate` follows a `fetch` of the same run. `msgarc attachment get` and the removal of owned originals run without the secrets that cannot be read, unset or not UTF-8, so they do not wait for the password of a retired account. `msgarc plugin check NAME` without `--fetch` needs none of them. A name in `secrets` may not also be in `env`, nor be a variable that every plugin receives, such as `PATH`, nor be listed twice; letter case does not tell two names apart for any of these rules. The protocol stays version 2: the field is optional.

### Changed

- `msgarc-plugin-imap`, `msgarc-plugin-pop3` and `msgarc-plugin-jira` look the variable of `password_env` or `token_env` up in the request's `secrets` first, under its exact name and then under one that differs in letter case only, and in their environment second. A source that still lists the variable in `env` works as before. To move it to `secrets` on a source that runs its plugin through `ssh`, update the plugin on the remote machine first: a plugin of an earlier release ignores `secrets` and finds no password. The message for a variable that is set in neither place says to list it in the source's `secrets`, and the one for a value that is not UTF-8 says that the value is in the environment.

## [0.0.8] - 2026-12-06

### Added

- A run of a source shows how many warnings its plugin wrote. A warning is a `log` record of level `warn`, which a plugin writes when it passes over or cuts something and goes on. `msgarc run --wait` adds the number to the line of the source with the name of the plugin's log file, as in `ingest mail: 259 items, 2 warnings (see plugin-mail.log in logs in the data folder)`, and `msgarc status` adds it to the `last:` line of the source. A run without warnings prints what it printed before. `msgarc status --json` has the number `warnings` in every entry of `last`, 0 for a run without any. A run that fails after its plugin warned keeps the count. The text of a warning stays in the log file of the source and goes nowhere else.

### Changed

- **Breaking**: `msgarc-plugin-jira` fails a run whose way to `base_url` leads through a SOCKS proxy of the environment, before any request. It does not speak SOCKS. With a `socks://`, `socks4://` or `socks5://` address, such a run went to Jira directly, past the proxy, and could succeed: a source that ran so fails until the proxy variable leaves the source's `env` or `NO_PROXY` names the host of `base_url`. With a `socks4a://` or `socks5h://` address, the run failed before as well, after 4 tries and with a misleading message, that the connection through the proxy was refused. It now fails at once and names the SOCKS proxy.
- **Breaking**: `msgarc-plugin-jira` refuses a `base_url` whose port is not a number from 1 to 65,535. Such a port was dropped, and the requests went to the default port. A source with such a `base_url` fails until the port is corrected or left out.
- `msgarc-plugin-jira` writes three kinds of text differently, so an item that holds one is stored again when its issue is read again. A table row keeps each cell in its column: an empty cell stays as an empty cell, where it was dropped and the cells after it stood under the wrong header. The forms that Jira's visual editor stores for a mark inside a word, such as `{*}words{*}`, `*{*}words{*}*` and `{{{}words{}}}`, give the words alone instead of the words between two `{}`. Every line of a `{quote}` and every `bq. ` line starts with `> `, so that a quoted sentence is not read as the commenter's own.
- `msgarc-plugin-jira` writes two more kinds of text differently, with the same effect on a stored item. An escaped `\{code}` or `\{noformat}`, which is the word as typed, and such a macro inside `{{...}}` or inside a link are text and open or close no block. One opened a block up to the next `{code}` of the text: a word in its parameter, as in `\{code:java}`, was lost, a `{quote}` between the two lost its marks, and the real block after it was read as prose. An empty line before or after a `{code}` or `{noformat}` block is kept, as `>` inside a quote, where it was dropped.
- `msgarc-plugin-jira` reads a `{quote}` by the text around it, which changes the text of an item that holds one of these forms. An escaped `\{quote}`, which Jira's visual editor stores for the word as typed, and a `{quote}` inside `{{...}}` are text and open or close no quote. An escaped one opened a quote: its word was lost, and the commenter's own sentence was marked as quoted. A `{quote}` in a list item, a heading, a `bq. ` line or a table row leaves that line whole, and the quote opens or closes at the end of the line; one inside a link is dropped with the link's markup. Each cut its line in two and left the marker of the line or the brackets of the link behind.
- `msgarc-plugin-jira` reads three more forms as Jira does, with the same effect on a stored item. A line that starts with `bq.` is a quote whatever follows the mark: `bq.Text` and a `bq.` before a no-break space kept the mark as text and got no `> `. The whitespace after the mark goes, so a `bq.` line with two spaces after the mark loses one. The names of `{code}`, `{noformat}` and `{quote}` count in any letter case: a block between two `{CODE}` was read as prose and lost its indentation. A forced line break `\\` in a `bq.` line gives a second line that starts with `> ` too, and one in a table row is a space, where it ended the line of the row and left the cells after it under the wrong headers.
- `msgarc-plugin-jira` keeps a table row on one line in two more cases, with the same effect on a stored item. A cell that spans lines of the source is one cell, as Jira draws it: a row that does not end with a `|` runs on over the lines after it, with a space for each line break, up to a line that ends with a `|`, an empty line, a line that starts with a `|` or a line that starts with a list mark, a heading mark, `bq.` or `----`. The rest of such a cell stood on a line of its own with its `|` as written, and the cells after it left their columns. A line break that the content of a cell gives is a space too: a `\\` in the alias of a link and the title of a panel ended the line of the row.
- `msgarc-plugin-jira` refuses a name in `restrictions` that the host would refuse, one that is not at most 32 lowercase letters, digits, `-` and `_`, when it reads the configuration. Such a name passed `msgarc plugin check` and failed the first run.
- `msgarc-plugin-jira` writes a warning to the source's log, where it wrote a note, when a run ends at a full page of issues all edited within `index_lag_seconds`: the issues after that page wait for a later run.
- The database schema is version 7. `job_runs` gains `warnings`, which is 0 for the runs recorded before. The migration runs when the daemon starts and cannot be undone.

### Fixed

- `msgarc-plugin-jira` reads every comment of an issue with more than 1,000 from the first one, whichever of them Jira's search answer holds. It read on from the count of comments in that answer, which is right only if the answer holds the oldest ones, and that was not measured: any other answer left comments out at every run, without a line in the log. When the paging ends before it has read up to Jira's count, at a count that changes a 4th time or at an empty page, or with fewer comments than the count, as with a server that ignores `startAt`, a warning in the log names the issue, the number of comments read and the count.
- `msgarc-plugin-jira` lets the status of an answer decide when its body is not UTF-8, as the maintenance page of a gateway in another encoding: a 503 is tried again, a 429 is waited out, a 401 names the token, and a login page answered with 200 is named a login page. Each of them failed the run with "stream did not contain valid UTF-8".
- `msgarc-plugin-jira` tries again when the proxy answers `CONNECT` with 502, 503 or 504, and names the proxy when the proxy fails: one that wants credentials, one that refuses the host, and one whose peer does not answer with TLS, where the message asked whether `base_url` is an http address. A proxy that closes the connection without an answer to `CONNECT` is tried again as well. Through a proxy with an https address, the message of a peer that does not answer with TLS asks whether the proxy's address is an http address, and for an https `base_url` it names the proxy and the server behind it, since either may be the one.
- `msgarc-plugin-jira` says whether a request whose name was not found went through the proxy of the environment, and that the name may then be the proxy's. It tells a failed lookup on Windows too, by the socket error of the lookup.
- `msgarc-plugin-jira` says what to do about a certificate it does not trust: what `ca_file` must hold for an unknown issuer, and that a server certificate marked as a CA is refused. Through a proxy with an https address it adds that the certificate may be the proxy's, whose CA goes in the same `ca_file`. A `ca_file` that starts with a UTF-8 byte order mark is read, and one without a certificate is told that it must be PEM.
- `msgarc-plugin-jira` shows a space for each control character of a server's text in its messages. A server, or over `http://` a host on the way, could start a line of its own in the source's log or send escape sequences to a terminal.
- `msgarc-plugin-jira` says "the answer did not arrive within 120 s" instead of `timeout: global`, says that the request is longer than the server accepts for a 414 or 431, and says "lower page_size" for an answer over 128 MiB only when the search asked for more than one issue. For a search of one issue it says that `jql` must exclude the issue. An error page of any length is judged by its status.
- `msgarc-plugin-jira` lets the status of an answer that is not 2xx decide also when its body breaks, by a connection that closes early, a bad chunk or a wrong length: a 429 waits its `Retry-After`, and a 401 or a 403 gives its message. Each was tried again after 1, 2 and 4 seconds as a connection that failed, whatever the server asked for.
- `msgarc-plugin-jira` names a page that is not JSON and is answered with 200, such as a login page, also when its body breaks or does not end. Such an answer was tried four times as a connection that failed, and one whose body never ended failed after four times 120 seconds with the advice to lower `page_size`.
- `msgarc-plugin-jira` reads a 2xx JSON answer that starts with a UTF-8 byte order mark. It failed the run as an answer that is not what Jira sends.
- `msgarc-plugin-jira` says what is wrong with a token it cannot send: a variable that is not set in the environment the daemon was started with, one whose value is not UTF-8, a token that starts with the word `Bearer`, or one that holds whitespace. For a relative `ca_file` that it cannot read it says that the path is read from the folder the plugin runs in, and to give an absolute path.

## [0.0.7] - 2026-12-05

### Added

- `msgarc-plugin-jira`, a sixth plugin in the release archives, reads the issues, comments and selected changes of one Jira Data Center server through its REST API, version 2, with a personal access token or anonymously (R51, [ADR 0017](docs/adr/0017-jira-plugin-reads-jira-data-center-over-rest-v2-with-ureq.md)). An issue is a container that keeps its id when it moves; its creation, with the key, summary and description it had then, each comment and each change of the configured fields are items. It reads incrementally by `updated` up to the server's time at the start of the run, and a run that fails or is ended at any line loses no issue, within the limits of R51: Jira's index catches up within `index_lag_seconds`, 15 minutes by default, and no server or proxy clock runs ahead by more than that. An issue whose answer cannot be read is left out with a warning in the log, and the run goes on. Wiki markup becomes plain text. Jira Cloud is refused. [Jira plugin](docs/design/plugins.md#jira-plugin) has its keys.
- `msgarc plugin check NAME --fetch` reads the source from the start up to the plugin's first cursor or its end, without the daemon, and prints the items and deletes it counted and the time it took. It stores nothing. It shows whether a new or a failing source connects, reads and writes a batch the host would commit.

### Changed

- `msgarc-plugin-teams` answers `describe` with `incremental: true` and ends `fetch` with a cursor. The cursor marks no position, and every run still reads the whole cache: it remembers the version written of each message whose copies in the cache disagreed. When the client drops the newer copy and keeps an older one, such as the copy of a display language it no longer shows, a later run writes the deletion again or leaves the edited text as stored, instead of bringing the message back or undoing the edit. `--full` starts without it.
- `msgarc-plugin-teams` writes three lines to stderr in a fetch, which the host appends to the source's log: the request, the read of the cache with its counts, and the lines written. A run that does not end shows where it stopped.

- `msgarc-plugin-teams` writes an image other than an emoji as `[image]` in the text. A screenshot sent alone was left out as a message without text; it is now an item, and a text with an image holds `[image]` where the image was.

### Fixed

- `msgarc-plugin-teams` passes over the zeros that a crash leaves at the end of a preallocated log, as LevelDB does, instead of failing the fetch of every account.
- `msgarc-plugin-teams` keeps every item within the host's limits: names and titles are cut at 1,000 characters, file names at 255 and files at 1,000, so that a line stays under 8 MB; a message whose conversation id or message id is empty or longer than 1,000 characters is left out and counted, in the log and in `--stats` as `left out for their ids`, instead of failing the run.
- `msgarc-plugin-teams` reads values that would have held it for hours or ended it: a bigint in a field it does not read, at any length; references that double at every level, now a format error past the length of the value plus 1,000,000 values; thousands of V8 verify counts before a value, which overflowed the stack. A bigint it reads and that is longer than 64 bytes is a shape error.
- `msgarc-plugin-teams` reads a field of a derived enum from a string. No field of the current schema is one.

## [0.0.6] - 2026-12-04

### Added

- `msgarc-plugin-teams`, a fifth plugin in the release archives, reads Microsoft Teams messages from the cache that the Teams desktop client (2023 and later) keeps on the PC ([ADR 0016](docs/adr/0016-teams-plugin-reads-the-desktop-cache-with-a-parser-of-its-own.md)). It needs no network, no API permission and no other tool, and Teams may be running: it reads the cache as files, takes no lock and writes nothing into it. A source reads one account of the cache, named by `account` as `<tenantId>:<userObjectId>`; without `account`, a cache of several accounts fails the run with their keys in the source's log. Every run reads the whole cache: an edited message arrives with its last text, a message the cache marks deleted is marked deleted, a message the client dropped from its cache stays in the archive, and call events and other system messages get the category `noise/system`. Damage that can hide a message of the account fails its run, so that an older text never replaces a newer one. `msgarc-plugin-teams --stats PATH` prints counts only, with no name, id or text, to judge a cache before the first ingest. The cache holds what the client synced on that PC, not the account's whole history. The keys are in [Teams plugin](docs/design/plugins.md#teams-plugin).

## [0.0.5] - 2026-12-04

### Added

- `msgarc search`, `msgarc context` and `msgarc status` take `--json`. `search` and `context` then print the answer of the tool of that name, unrestricted by scope, as one line of JSON instead of lines for people, and `status` prints its state as one JSON object. An error still goes to standard error with its exit code, and standard output stays empty.

## [0.0.4] - 2026-12-02

### Added

- `[[source]]` takes `self_names`, the sender names under which the user writes in that source ([ADR 0015](docs/adr/0015-a-source-names-the-users-own-senders-and-sources-tells-them.md)). `sources` returns them with each source a scope sees, each name that the sender name of an item the scope sees holds, and a client passes one as the `sender` of `search` to find what the user wrote. A name that only hidden or deleted items carry is left out. `msgarc status` warns for a name that no item of the source has as a sender. An empty or blank name, or a value that is not a list of strings, is refused with its line. A configuration without the key reads as before.
- A `search` answer says what the items the scope sees hold of its request ([ADR 0013](docs/adr/0013-a-search-that-finds-nothing-says-what-would-match.md)). `words_in_no_text` lists the words of the query that no text holds, also beside hits, `words_in_sender_names` the words that a sender's name holds, compared as `sender` compares, such as `민수` of `김민수팀장`, each as `{"word": w, "names": [...]}` with up to five of the names that it selects as `sender`, the name that the word is first and then the others by name, and `"more": true` where it selects more, and `words_in_container_names` the words that are part of a container's name, which `query` does not search. `words_in_sender_names` stands beside hits too, also where a text holds the name. An answer without hits lists in `would_match` each change of the arguments that finds items by keyword, such as `{"mode": "any"}`, `{"category": "noise"}` or `{"without": ["sender"]}`, or the first combined change that does when no single one does. Hidden items count for nothing. `msgarc search` prints the same facts after its hits, a word of a sender name as `이사 in 바른이사 견적팀`.
- A `search` answer says in `matches` how many items its words and filters select, beyond the 100 candidates its hits come from: `{"total": n}`, or `{"at_least": n}` where the count stopped after examining 10,000 items ([ADR 0014](docs/adr/0014-a-search-lists-every-match-in-time-order-and-says-how-many-there-are.md)). A search by relevance whose total is larger than the items its hits mark shows a sample. Hidden items are not counted.
- `search` takes `order`: `relevance`, the default, or `oldest` and `newest`, which list every item that the words, by keyword, and the filters select, each once, in time order across containers. Each hit is then one item. An answer in time order carries `next_cursor` where more may follow, and `cursor` reads on; a page holds 50 hits by default and at most 200, and can hold fewer, even none, where the call stopped after examining 10,000 items. The earliest and the latest match, and every match of a word with more than 100, are one read away.
- `search` takes a request without `query` when it sets a filter, and lists the items the filters select, newest first unless `order` is `oldest`: what a sender, a folder, a category, a container or a time span holds, across containers. Its answer carries `matches` and pages as in time order, and `would_match` names a single change where it lists nothing, `category` `noise` or a filter to leave out, but never a combined change or one that would leave no filter.
- `msgarc search` takes `--order` and `--cursor`, and runs without words when a filter is given. After the lines it prints `(matches: N)` where they show fewer items than match, `(matches: at least N)` where the count stopped, and `(more with --cursor CURSOR)` where a page in time order reads on. `--limit` defaults to 10 by relevance and 50 in time order.
- `search` finds an item by the file names of its attachments, the names its line shows in `attachments`. A word of `query` matches a name as it matches the title and the text, so `계약서` finds a mail with `임대차계약서_최종.pdf` attached, and a word that only a name holds is no longer listed in `words_in_no_text`. The content of an attachment stays unindexed. The keyword index is rebuilt once, on the first index stage after the update; nothing is ingested again.

### Changed

- **Breaking**: `search` and `containers` answer a `source` or `kind` that no source of the scope has with a tool error that lists the sources or kinds the scope sees, instead of an empty answer. `search` answers a `container_id` that names no container the scope sees with the error of `range`, and a request with neither a query nor a filter with an error that asks for one, or, where it gives a `cursor` alone, for the arguments of the request that returned the cursor. A hidden source gets the same error as a missing one. `msgarc search` exits with 1 for a name, kind or container that does not exist, and with 2 for a search with neither words nor a filter.
- **Breaking**: `search` answers a `from` that is not earlier than `to` with a tool error that names both, instead of an empty answer. `msgarc search` exits with 2 for it.
- **Breaking**: `search` answers a `sender` that the name of no visible sender holds, such as a name with an honorific added, with the tool error `there is no sender whose name holds "X"`, instead of an empty answer. A sender whom only hidden or deleted items have gets the same error. `msgarc search --sender` exits with 1 for it.
- **Breaking**: `search` answers a `sender` that is blank once normalized, such as `""`, whitespace or a zero-width space, with a tool error that says a sender needs a part of a name, instead of selecting every item. `msgarc search --sender` exits with 2 for it.
- `search` resolves a `sender` to the names that hold it before it searches, and selects their items in the statement. A page in time order by a sender fills whoever else wrote between her items, and `matches` with a `sender` counts that sender's items alone toward its bound of 10,000. Each search with a query or a `sender` reads the sender names of every item the scope sees once, unless its read connection kept them from an earlier search of the same scope with nothing written since.

### Fixed

- `search` drops whitespace before and after a `sender`. A `sender` of `" 서연"` selected only the names with a space before `서연` and left out `박서연` without a sign.

## [0.0.3] - 2026-12-02

### Added

- A long text is read whole ([ADR 0012](docs/adr/0012-long-texts-show-the-match-and-are-read-on-with-an-offset-of-context.md)). A `search` line whose text is longer than the 4,000 characters of a line shows the part that matched, not the start. A line that does not hold the whole text carries `text_offset`, `next_offset` and `text_chars`, and `context` takes `offset`, as `msgarc context` takes `--offset`, to read on.
- `msgarc-plugin-pst --stats` counts the mail with `In-Reply-To` and no `References`, and those of them whose parent in the files is a reply too: the mail that falls out of its thread.

### Changed

- **Breaking**: a source without an entry in the configuration is seen by the CLI and by a scope with `clearances = ["*"]` only. The restrictions of its entry were lost with the entry, and it showed in every scope. Keep the entry of a source that is retired, with `enabled = false`.
- **Breaking**: the daemon does not start with a configuration that holds an unknown top-level key or table, such as `[[sources]]`; the error names it.
- Matches that an earlier hit already shows are marked in that hit and take no place of their own, so matches next to each other no longer fill `limit`. `msgarc search` prints each item that matched once, which can be more lines than `--limit`. `msgarc eval` and `eval/mcp_eval.py` count the items a hit marks as matched: the column `recall@10 anchors` is `recall@10 matched`.
- `requests_per_minute` is one limit for the embed stage and the searches of a daemon. A search whose turn is not within `query_timeout_ms` answers with keyword results at once instead of waiting; at 20 requests a minute or fewer, with the default timeout, that is the first search after the start and after an embed job.
- The mail plugins name a thread without `AW:`, `SV:`, `WG:`, `답변:`, counts such as `Re[2]:` and repeated prefixes. A thread whose name changes is chunked and embedded again once.
- The mail plugins keep the body of a forward whole, read every text part, and remove the earlier mail below an Outlook header block, under an attribution folded over two lines and in the `<blockquote>` of an HTML reply. Mail in ISO-2022-KR is decoded. Stored mail gets the new text with `msgarc run ingest --source NAME --full`.
- `msgarc-plugin-imap` asks for the sizes of new mail and fetches it in batches of at most 8 MiB.

### Fixed

- A source whose plugin cannot be started fails alone, with its reason in `job_runs` and `status`; the other sources and the later stages run.
- A mail that an IMAP or POP3 server refuses to send is passed over with a warning instead of stopping its source at that mail on every run.
- A `Message-ID` or MIME type of any length no longer makes a line the host refuses.
- A line of a reply that ends with a colon is no longer removed above a quote of several lines.

## [0.0.2] - 2026-11-30

### Added

- Attachments keep their originals where the source plugin stores them ([ADR 0008](docs/adr/0008-plugins-keep-attachment-originals.md)). `msgarc-plugin-imap` and `msgarc-plugin-pop3` keep one copy per content in their state folder, whatever its size unless `attachment_max_bytes` sets a limit (`attachments = false` turns keeping off), and `msgarc-plugin-jsonl` reads files below its folder.
- `msgarc attachment list|find|get|check`: list and find attachments by conditions on their items and files, write an original to a file after checking it against the item, and report originals that are gone, unreachable or changed.
- Plugin protocol: the optional attachment fields `stored`, `ref`, `hash`, `inline` and `content_id`, the capabilities `attachments` and `discard`, and the requests `attachment` and `discard`.
- `msgarc prune items|attachments` removes items, or the originals of attachments, for good ([ADR 0009](docs/adr/0009-the-user-removes-items-and-originals.md)): by conditions, with a reason, and with `--dry-run`. What was removed does not come back when its source sends it again. `msgarc usage` shows what holds the attachments and their bytes, and `msgarc compact` returns the space of removed rows to the file system.
- Categories ([ADR 0010](docs/adr/0010-items-carry-a-category-that-plugins-assign-from-the-record.md)): an item says what it is, as `noise/NAME` for what nobody looks up again or `auto/NAME` for what a machine sent, or nothing for a message between people. `search` and `msgarc search` leave `noise` out unless `category` names it, and take `category` to restrict a search; a line shows the category of its item. `noise` is not embedded.
- The mail plugins state categories by rules of `[source.config]` (`categories`: by header, sender, subject and folder) and by built-in ones for spam flags, bounces, automatic replies, review notices and invitations (`default_categories = false` turns them off). `msgarc-plugin-jsonl` takes `categories` by sender and text.
- Plugin protocol: the optional item field `category`, the capability and request `annotate`, and `annotator` in `describe`. When a plugin's rules change, the host replays the stored items of its source, so the categories of the whole archive follow; `msgarc run ingest --reannotate` asks for it.
- `[[schedule]]` entries take `every_minutes` instead of `at`, to run at an interval, and `source`, to ingest one source only, so that each source is read as often as it needs.

### Changed

- **Breaking**: labels are called restrictions, and what a scope or the embedding endpoint may see is its clearances ([ADR 0011](docs/adr/0011-labels-become-restrictions-and-clearances-in-protocol-2.md)). In the configuration, `labels` of `[[source]]` and of a plugin's `[source.config]` is `restrictions`, and `allow_labels` of `[[mcp.scope]]` and `[embed]` is `clearances`; `--reset-labels` is `--reset-restrictions`. The daemon refuses the old keys.
- **Breaking**: the plugin protocol is version 2. `labels` of `describe` and of an item is `restrictions`. A plugin that answers protocol 1 is refused, and so is a line with a field `labels`, such as an item of an export written for version 1.
- **Breaking**: the database schema is version 6. Attachments are rows of the new table `item_attachments`; the JSON column `items.attachments` is gone. `items` and `item_attachments` gain `removed_at` and `removed_reason`, and the table `discards` is new. `items` gains `category` and `category_name`, `sources` gains `annotator`, and `v_items` shows the category. The table `labels` is `restrictions` and the columns `label_mask` are `restriction_mask`. The migrations run when the daemon starts and cannot be undone.
- The chunker version is 4: the first embed stage after the update chunks every container again. A chunk whose text stays the same keeps its vector.
- Mail already in the archive gets originals with `msgarc run ingest --source NAME --full`.

## [0.0.1] - 2026-11-29

The first release.

### Added

- `msgarc`, one executable for Linux and Windows: a daemon that ingests sources through plugins on a schedule or on request, keeps a full-text index with Korean substring search, and serves the archive to LLM clients.
- CLI: `start`, `stop`, `status`, `run` (stages `ingest`, `index`, `embed`; `--source`, `--full`, `--reset-labels`, `--reembed`, `--wait`), `search` with the filters of the `search` tool, `context`, `autostart enable|disable`, `token new`, `plugin list|check`, `embed check` and `eval`.
- MCP over stdio (`msgarc mcp`) and Streamable HTTP, with protocol versions 2026-07-28 and 2025-11-25, and five tools: `search`, `context`, `range`, `sources`, `containers`. A line names its item by `source_item_id`, and lists its attachments and, for mail, its recipients and folder.
- Scopes and labels that decide what each MCP connection sees, Bearer tokens for HTTP, recipient addresses only for scopes with `show_addresses`, and an audit log without item text or queries.
- Optional semantic search through an OpenAI-compatible embedding endpoint (`[embed]`): chunks that end at sessions, length limits and label changes, an int8 vector index with f32 rescoring, and hybrid ranking with keyword search.
- The plugin protocol (JSON Lines over stdio, protocol 1) and four plugins: `msgarc-plugin-jsonl`, `msgarc-plugin-imap`, `msgarc-plugin-pop3` and `msgarc-plugin-pst`.

[0.0.13]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.13
[0.0.12]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.12
[0.0.11]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.11
[0.0.10]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.10
[0.0.9]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.9
[0.0.8]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.8
[0.0.7]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.7
[0.0.6]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.6
[0.0.5]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.5
[0.0.4]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.4
[0.0.3]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.3
[0.0.2]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.2
[0.0.1]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.1

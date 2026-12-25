# Source plugins

## Form

- A plugin is a separate executable. The host starts it as a child process on every ingest and exchanges JSON Lines with it over stdin/stdout (R21).
- Reasons for this form: the host does not need to be rebuilt, a plugin crash does not take the host down, and there is no restriction on language. A script is registered as `plugin = "python"`, `args = ["x.py"]`.
- Rejected alternatives: a Rust dynamic library has no stable ABI and forces the same compiler version as the host. WASM requires designing separate host functions for file and network access.

## Protocol v2

The contract that a plugin keeps is in [crates/msgarc-protocol/PROTOCOL.md](../../crates/msgarc-protocol/PROTOCOL.md): the request, the `describe` answer, the records of `fetch`, the line rules, the commit points as a plugin sees them, and the rules for writing a plugin. `msgarc plugin protocol` prints the same text, and the `msgarc-protocol` crate carries it as its documentation. This file describes how the host implements the contract and why.

The source kind (`kind`) is declared by `describe`, and the host records it in `sources.kind` (IC4).

A source name is also the name of its state folder and of its log file `<data folder>/logs/plugin-<source name>.log`, which receives the plugin's stderr and its `log` records. A name therefore may not contain a path separator or one of `< > : " | ? *`, and may not begin or end with a dot or a space.

## Execution and format rules

The host runs an ingest in the following order.

1. It calls `describe` and checks `protocol`, `name` and `kind`. If `protocol` is not 2, or the source identity check fails, it refuses the ingest.
2. It calls `fetch` and receives the records.

Each of the two calls is a separate process. The working directory of the plugin is `state_dir`. If `plugin` in the configuration contains no path separator, the host looks the executable up in PATH. The result of the lookup is fixed to an absolute path when the configuration is read. A relative path that contains a path separator is resolved against `storage.data_dir`.

The default value of `state_dir` is `<data folder>/plugin-state/<source name>`, and the host creates it. If `state_dir` is written explicitly in the source configuration, the host puts that value into the request as is and does not create the folder. In that case the working directory is the data folder. This setting is used for remote execution.

The format rules are as follows.

- Requests and records are UTF-8. One line is one record. Both LF and CRLF line endings are accepted.
- A line cannot exceed 8MB.
- The host ignores unknown fields in a record. An unknown `type` is treated as a failure.
- The host sets the environment variable `PYTHONUTF8=1` when it runs a plugin. Python 3.13 on Windows uses the system code page for pipe input and output. Without this value a plugin that prints Korean text fails with an encoding error on code page 1252, and on code page 949 it exits with code 0 and emits bytes that are not UTF-8. With the value set, both streams are UTF-8 ([Phase 0](phase0-results.md#4-utf-8-output-from-a-python-plugin)).
- A line that is not valid UTF-8 is a validation failure, like a line that is not JSON. The exit code does not reveal this case.

## Incremental ingest and state (R1, R2, R10)

A plugin starts fresh on every run and holds no state. The host keeps how far the ingest has got as a cursor and returns it in the request of the next run.

**Cursor contract.** Each side keeps one rule.

- Before emitting cursor C, the plugin emits every item that it would not emit if it were restarted from C.
- The host stores a cursor and the items received before it in one transaction. A state in which items preceding the stored cursor are missing therefore cannot occur.

Only the plugin interprets the cursor value. The host stores the value in `sources.cursor` and returns it unchanged.

**Commit points.** The host changes stored state only in the following three cases.

| Event | Host behavior |
|---|---|
| A `cursor` record is received | Commits the items received so far and the cursor |
| `done` is received, the output ends and the plugin exits with code 0 | Commits the items received after the last `cursor`. Does not change the cursor |
| Failure (validation failure, abnormal exit, no-output timeout) | Discards the items received after the last commit |

Items committed at `done` are outside the cursor, so they arrive again in the next run. The host filters duplicates, so the result is the same. A plugin that does not want to resend them emits a `cursor` right before `done`.

**Full re-ingest.** `msgarc run ingest --source NAME --full` sends `null` instead of the cursor, for that run only. The plugin emits everything from the beginning again; the host skips items that already exist and updates only the changed ones. The first `cursor` received during the re-ingest overwrites the stored cursor. If the re-ingest is interrupted midway, the next normal run continues from that point.

**State outside the cursor.** The host tells the plugin a folder dedicated to the source through `state_dir` in the request. The plugin keeps refreshed authentication tokens and caches in that folder. The ingest position is kept only in the cursor. The host cannot bind files in `state_dir` into the same transaction as the items, so if the position were kept in that folder, items would be lost when the plugin dies. Even if the folder is deleted, the plugin must be able to continue the ingest from the cursor alone.

**Deletion.** The host deletes only the items that the plugin names with a `delete` record. It does not delete items that are no longer seen in a re-ingest. If past records disappeared because the export range shrank or the user left a chat room, that would go against the purpose of finding old conversations (P1).

**Source identity.** When the host first creates a source, it records the `name` and `kind` from `describe` in `sources.plugin` and `sources.kind`. If either differs in a later run, the host refuses the ingest and records the reason in `job_runs`. This check prevents the accident of handing over a cursor made by a different plugin, and also prevents the source kind from changing midway (IC4). To change the plugin, give the source a new name.

**Verified behavior (2026-11-27).** A simulation that mimics the host's commit rules with SQLite was run. The cursor, full re-ingest and synthetic id rows of the table in [Test strategy](testing.md) turn this check into tests.

- The process was killed and rerun at every record boundary of the plugin output. All 10 items were stored.
- The items right before `done` were stored, and the count did not change when they arrived again in the next run.
- Receiving everything again without a cursor did not change the count.
- With input that uses synthetic ids, when the cursor split a batch of items with the same timestamp, one of the identical messages disappeared. Only 3 of 4 items were stored. With the cursor placed on the batch boundary, all 4 were stored.

**Long-running plugins.** A source that has no export and must be watched continuously needs a plugin that does not end. The commit rules are based on the `cursor` record, so the same record stream can be used as is. It is enough to add `watch` to `op`. The first messenger plugin does not need it: `msgarc-plugin-teams` reads the client's cache on every run (D1, [Teams plugin](#teams-plugin)).

## Host processing rules

- **Transaction boundary**: the host commits at a `cursor` record and at `done`. The rules are in [Incremental ingest and state](#incremental-ingest-and-state-r1-r2-r10) above.
- **Validation**: if a line is not JSON, a required field is missing, or `ts` cannot be parsed, the run fails. A line that is not UTF-8, a line over the size limit, and an unknown `type` are also failures.
- **Failure handling (R22)**: on any one of a validation failure, a non-zero exit code, an exit without `done`, or a no-output timeout, the host discards the items received after the last commit and records the run as failed in `job_runs`. Items and the cursor that were already committed stay as they are.
- **Duplicates (R2)**: the host upserts on `(source_id, src_item_id)`. If both `content_hash` and the restrictions are the same, it changes nothing. If restrictions were added, it adds them to `restriction_mask`. No re-indexing or re-chunking is needed. Removed restrictions are applied only in a run given `--reset-restrictions`.
- **Edits (D2)**: if `content_hash` differs, the host overwrites the body, resets `fts_version` to NULL, and lowers the container's `dirty_from_ms` to the timestamp of that item. Edit history is not preserved.
- **Reactions and edit times (R52)**: `reactions` and `edited_ts` are not part of `content_hash`. Where a record has `reactions`, the host replaces the item's reactions with them, whether or not the content changed: a reaction stated again keeps the time it was first stored, a new one is stored with the time of the run, and one no longer stated is deleted. Where a record has `edited_ts`, it replaces the stored edit time. A change of either one alone neither re-indexes nor re-chunks the item ([ADR 0019](../adr/0019-items-carry-the-reactions-and-the-edit-time-their-source-shows.md)). The host infers no edit from a changed text: a plugin that renders a text otherwise changes it too.
- **Deletes (D2)**: a `delete` record fills `deleted_at` (tombstone), resets `fts_version` to NULL, and lowers the container's `dirty_from_ms` to the timestamp of that item. The row is kept; the item is removed from the FTS rows and from the chunks. If a deleted item arrives again as an `item`, the host clears `deleted_at` and revives it in the same way.
- **Per-source isolation**: if the ingest of one source fails, the ingest of the other sources and the later stages continue. The run is left as failed and the scheduler retries it.
- **Termination and timeout**: the timeout measures the time without output, not the total run time (`idle_timeout_minutes`). This avoids killing a long initial ingest that is making progress. On daemon shutdown or timeout, the host terminates the plugin process tree. On Windows it binds the plugin to a Job Object so that children are cleaned up as well. On Linux it sends SIGTERM to the process group and, if the group does not end, SIGKILL. Once a run has ended, the host does not wait for a descendant that left the process tree, such as one that started a session of its own on Linux, to close the plugin's input or output.
- **stderr**: sent to a per-plugin log file.
- **Log records**: the host appends each `log` record to the same file as `[level] msg` and counts those of level `warn`. The count of a run is in `job_runs.warnings`, in `msgarc status` and in the result of `msgarc run --wait`, so that a run that left something out does not look like a clean run. A record counts when the host reads it, also when the items around it are discarded later, and a run that fails keeps its count. The host passes on the count and never the text, which may quote a message: the text is in the log file only. The answer to `annotate` has no `log` record, so the replay of stored items adds nothing to the count. No other level is counted.

## Plugin authoring rules

The rules for plugin authors are in [Writing a plugin](../../crates/msgarc-protocol/PROTOCOL.md#writing-a-plugin) of the contract. The reasons for the batch rule and for the cursor identity rule are in [Incremental ingest and state](#incremental-ingest-and-state-r1-r2-r10) above.

## Categories

An item has one category, `class/name`, or none ([ADR 0010](../adr/0010-items-carry-a-category-that-plugins-assign-from-the-record.md), R41 to R43). The contract is in [Categories](../../crates/msgarc-protocol/PROTOCOL.md#categories) of the protocol.

- The classes are the host's, and each changes what the host does: `noise` is left out of a search that does not name it and goes into no chunk; `auto` is searched like everything else and can be left out or asked for alone. A class is added only when the host is to treat it differently; otherwise a name is enough.
- The name is the plugin's. Restrictions and categories are two things: a restriction decides who may see an item and is added only; a category says what the item is and is replaced.
- A plugin derives the category from the item record alone. The host stores what the record states, also when it states none, and also for an item whose content did not change.
- **Replay.** After the fetch of a source, the host asks its plugin for the categories of the stored items again (`annotate`), and for the aliases of their containers, when the plugin has the capability and the `annotator` of its `describe` differs from `sources.annotator`, or when the run has `--reannotate`. The first run of a source is not replayed: its items were just fetched with these rules.
- The stored items go to the plugin as `item` lines after the request line, in pages of 4 MB of records; the plugin starts once per page. Each page is one transaction, and the `annotator` is recorded after the last page, so an interrupted replay starts again with the next run. An item deleted at the source or removed by the user is not sent.
- An answer for another item than the one that is due, too few or too many answers, a missing `done` or a category of an unknown class fails the run. What was fetched before stays.
- A changed category marks the container for chunking ([Chunking](embedding.md#chunking)). The keyword index holds no category and is not rebuilt.
- `--reannotate` on a plugin without the capability fails the run, so that the request is not taken for done.

## Mapping by source kind (R17, NFR4)

| Concept | chat | email |
|---|---|---|
| Container | Chat room | Thread |
| `title` | none | Subject |
| `sender` | Sender | From |
| Recipients | none | `recipients`, also `extra.to`, `extra.cc` |
| `reply_to` | Reply target | In-Reply-To |
| Body | Short messages | Long bodies, including quoted replies |

Adding email involves three tasks: removing the quoted body of earlier mails (the plugin's responsibility), splitting long bodies (handled by the chunker), and per-source evaluation queries (RISK3).

## Links between items (R24)

| Relation | Representation | Lookup |
|---|---|---|
| Same chat room, same mail thread | Container; containers that share an alias are one ([ADR 0020](../adr/0020-containers-carry-aliases-and-the-host-merges-those-that-share-one.md)) | `context`, `range`, the `container_id` filter |
| Reply | `reply_to` | `thread` of `context` |
| Thread inside a chat room (Slack style) | `reply_to` pointing at the first post of the thread | `thread` of `context` |
| Mail folders | `folder` | the `folder` filter of `search` |
| Mail labels | `extra` | none |
| Same person across sources | none | none |

- Containers have one level. Chat rooms and mail threads sit on the same level.
- A `thread` lookup follows `reply_to` up through the ancestors to the end, and goes down through the descendants with the `items_reply` index. If a parent is not in the archive, it stops there.
- Grouping mail into threads (interpreting the References header) is the plugin's responsibility. The host uses the `container.id` given by the plugin as is.
- A two-level structure that promotes in-room threads or mail folders to containers, and linking the same person across sources, are not included. They are added as requirements if they become necessary.

## Test plugin

`msgarc-plugin-jsonl` is built along with the host. It reads the `*.jsonl` files in a given folder and emits their lines as they are. The integration tests use it as their input. It also works as a production plugin for a source whose export files only need to be converted to JSONL.

- An input line is a record of protocol v2 (`item` or `delete`). The plugin passes the bytes on unchanged and adds the `cursor` and `done` records. A broken line, a line that is not UTF-8 and a line over the size limit therefore reach the host exactly as they are in the file. The tests produce these cases by writing such lines.
- The plugin reads files in name order and expects them to grow only at the end. A last line without a line ending may still be being written. The plugin emits it only when it is already a complete JSON value, and the cursor stays in front of it either way, so the next run reads it again.
- The cursor holds the name of the current file, its size, a hash of its first 4096 bytes (of the whole file while it is shorter), and the line number. If the file is gone, shorter, or its head differs, the plugin starts from the beginning again. The plugin skips a file added later whose name sorts before the cursor file, so give new files later names.

| `[source.config]` key | Default | Meaning |
|---|---|---|
| `path` | required | The folder with the `*.jsonl` files |
| `kind` | `"chat"` | The source kind that `describe` answers |
| `restrictions` | `[]` | The restrictions that `describe` answers, a list of names. Any other value fails every request, `describe` included, so that no item is stored without the restrictions meant for it. The reason is in the source's log, `plugin-<source name>.log` |
| `cursor_every` | 1000 | A cursor follows at least this many lines |
| `categories` | `[]` | Rules that give an item its [category](#categories): `{ category = "auto/bot", sender = "..." }` or `text = "..."`, a part of the sender name or of the text, as written. The first rule that matches decides; an item that none matches keeps the `category` of its line. With rules, the plugin answers `annotate`. A category that a rule gave stays when the rule is taken away, because the stored record carries it like one of its own line; `--full` states every item from its line again |
| `synthetic_ids` | false | The lines are items without `id`. The plugin builds the `id` from a hash of container, time, sender and text, plus an ordinal among identical lines of one batch. The plugin places a cursor only between batches |
| `read` | false | The plugin answers `read` ([Cold archive](cold-archive.md)): it gives each item its `id` as its `ref`, and the text it answers is that of the last line with that `id` |

The keys below are for tests. They make the plugin own originals, or exit, wait or break the contract at a chosen record.

| `[source.config]` key | Default | Meaning |
|---|---|---|
| `blobs` | none | A folder of originals that the plugin treats as its own, each file named by its hash: it then answers `attachment` for a `ref` that is a hash, and `discard` |
| `fail_after_records` | none | The plugin exits with code 3 in place of the record after this many records, or after this many answers of `read` |
| `hold_after_records` | none | After this many records the plugin writes nothing until the file `hold_until` exists; in an answer to `read` it waits forever |
| `hold_until` | none | The file that `hold_after_records` waits for, so that a test releases the plugin instead of guessing how long a pause must be. Without it the plugin waits forever |
| `omit_done` | false | The answer to `fetch` or `annotate` ends without `done` |
| `line_after_done` | false | The answer to `fetch` has a `log` record after `done` |
| `describe_protocol` | 2 | The protocol number that `describe` answers |

A key that is in neither table fails every request, `describe` included, so `msgarc plugin check` fails; so do a missing `path`, a value of the wrong type, such as `cursor_every = "10"`, and a `cursor_every` of 0. The message names the key, as in `cursor_every must be a whole number of at least 1, not "10"`, and is in the source's log, `plugin-<source name>.log`. `labels`, the name of `restrictions` in protocol 1, is refused by that name.

## Originals of attachments

The host stores what an attachment is: its name, type and size, whether it is shown inside the body, and who keeps its original. The bytes stay with the plugin ([ADR 0008](../adr/0008-plugins-keep-attachment-originals.md)); the contract is in [PROTOCOL.md](../../crates/msgarc-protocol/PROTOCOL.md#attachments).

| Plugin | `stored` | Where the original is |
|---|---|---|
| `msgarc-plugin-imap`, `msgarc-plugin-pop3` | `owned` | `<state_dir>/attachments/<first two hex digits>/<hash>`, one file per content, written when the mail is read. The `ref` is the hash. A copy whose length is not that of the attachment is damaged and is written again |
| `msgarc-plugin-jsonl` | as the input line says | A `referenced` attachment has a `ref` that is the path of a file below `path`, with `/` between its parts |
| `msgarc-plugin-pst` | `referenced` | The data in the PST file, by the key of the file and the node ids of the mail and the attachment. A mail attached as a message has no data of its own and is described only |
| `msgarc-plugin-teams` | none | Not kept: the attachment is described by its name only ([Teams plugin](#teams-plugin)) |
| `msgarc-plugin-jira` | none | Not kept: an attachment or image is named in the text only ([Jira plugin](#jira-plugin)) |

- When the user asks for an original, the host first calls `describe`, and sends `attachment` only to a plugin that declares the capability `attachments`. It uses the source's entry in the configuration, also when the source is disabled; a source that left the configuration has no plugin, and its originals cannot be read.
- The host hashes the bytes as they arrive and compares the size and, where the item has one, the hash. What differs is reported as changed and is not handed out.
- The host reads an original of any size with bounded memory. The plugins send `data` lines of 64 KiB of base64, the host reads one line ahead of the one it writes to the file, and the host never holds the whole original. A plugin that sends lines of the full 8 MB makes the host hold about three of them. `msgarc-plugin-imap` and `msgarc-plugin-pop3` read their copy a line at a time. `msgarc-plugin-pst` cannot: `outlook-pst` reads an attachment whole, and holds it twice, three times while it reads it (measured with one of 2 MiB). The plugin sends from that data and makes no copy of its own.
- Reading an original does not go through the job queue: it writes nothing to the archive, and an `owned` copy is put in place whole, so it can be read while the source is being ingested.
- A backup of the archive includes the state folders of the plugins that own originals, and the files that `referenced` attachments point to. A state folder that the configuration names for a remote plugin is on that machine.
- When the user removes items or originals ([ADR 0009](../adr/0009-the-user-removes-items-and-originals.md)), the host sends `discard` with the hashes of the `owned` originals that no remaining attachment of the source needs, to a plugin that declares the capability `discard`. `msgarc-plugin-imap` and `msgarc-plugin-pop3` delete the copies in their state folder. A plugin does not remember removals: a full re-ingest keeps the originals of removed mail again, and the host has them deleted after that ingest. A `referenced` original is never deleted.
- An `owned` original is kept for mail read after this version. For mail already in the archive, run `msgarc run ingest --source NAME --full`: the attachment rows are filled in without the text being indexed again.

## Mail plugins

Three plugins read mail (R20): `msgarc-plugin-imap` over IMAP ([ADR 0004](../adr/0004-imap-mail-plugin-on-rust-imap-and-mail-parser.md)), `msgarc-plugin-pop3` over POP3 ([ADR 0005](../adr/0005-pop3-plugin-beside-imap-in-one-mail-plugin-crate.md)), and `msgarc-plugin-pst` from Outlook PST archives ([ADR 0006](../adr/0006-pst-plugin-on-outlook-pst-with-pstsmith-fixtures.md)). They are the binaries of the crate `msgarc-plugin-mail` and are released next to `msgarc`. All answer `describe` with `kind: "email"`, `incremental: true` and `deletes: false`, and turn a mail into an item by the same rules.

Prefer IMAP when the account offers it: POP3 reaches the maildrop only, so the user's own replies stay outside the archive.

### IMAP

The examples of this file name a plugin as the [quickstart](../quickstart.md) installs it: by its path in the `plugins` folder of the data folder, with `.exe` at its end on Windows. A name without a path separator, such as `msgarc-plugin-imap`, is looked up in the `PATH` of the daemon instead ([Execution and format rules](#execution-and-format-rules)).

```toml
[[source]]
name    = "mail"
plugin  = "plugins/msgarc-plugin-imap"
secrets = ["MSGARC_IMAP_PASSWORD"]   # the value goes in the request, never in the plugin's environment

[source.config]
host         = "imap.example.com"
user         = "me@example.com"
password_env = "MSGARC_IMAP_PASSWORD"
```

| `[source.config]` key | Default | Meaning |
|---|---|---|
| `host` | required | The server |
| `port` | 993 (995 for POP3) | The port |
| `tls` | `true` | TLS from the first byte (IMAPS, POP3S). `false` is accepted for a loopback `host` only, for tests and local bridges |
| `ca_file` | none | A PEM file of certificates trusted in addition to the public roots |
| `user` | required | The login name |
| `password_env` | required | The name of the variable that holds the password; list it in the source's `secrets`. The plugin looks the name up in the request's `secrets` first, letter case aside when no name matches exactly, and in its environment second, so a source that lists it in `env` keeps working. A message names the variable only once it is found, so that a password written in `password_env` in place of the name of its variable is in no message; the message of a variable that is not found says also when its name is not one of letters, digits and `_` not starting with a digit |
| `mailboxes` | `INBOX` and every mailbox the server marks `\Sent` | IMAP only. The mailboxes to read, in this order. A server with the capability `SPECIAL-USE` is asked for the marks with `LIST "" "*" RETURN (SPECIAL-USE)` (RFC 6154), any other with a plain `LIST`, which may give them. When no mailbox is marked, every run writes a `log` warning that no sent mail is read |
| `restrictions` | `[]` | The restrictions that `describe` answers |
| `timeout_seconds` | 60 | How long one read from the server may wait |
| `attachments` | `true` | Whether the originals of attachments are kept in the state folder. With `false` they are described only; originals kept before stay readable |
| `attachment_max_bytes` | none | An attachment larger than this is described and not kept. Without the key an original is kept whatever its size |
| `categories` | `[]` | Rules that give a mail its category; see [Categories of a mail](#categories-of-a-mail) |
| `default_categories` | `true` | Whether the built-in rules apply to a mail that no rule of `categories` matches |

- Mailbox names are written in `mailboxes` as people read them, such as `보낸편지함`. The plugin speaks them to the server in the modified UTF-7 of RFC 3501, and `extra.mailbox` and the cursor hold the readable name.
- The same mail in two mailboxes has one `id`, so the archive holds one item for it, with one `folder`. Since `folder` is part of what tells the host that an item changed ([ADR 0007](../adr/0007-mail-recipients-and-folder-as-protocol-fields.md)), the copy read last replaces the stored one, and the host indexes the item and chunks its thread again. The plugin reads `INBOX` before the mailboxes marked `\Sent`, so a mail in both, such as one sent to oneself, has the folder `Sent`, and a `folder` filter for `INBOX` does not find it. A copy that turns up in a later run, such as a mail filed into a configured `Archive`, takes the item to that folder. `--full` reads every copy again and ends with the same one.
- The cursor is `{"v": 1, "mailboxes": {"<name>": {"uidvalidity": V, "uid": U}}}`: for each mailbox the `UIDVALIDITY` and the highest UID written. A run reads each mailbox from `U + 1`. When the server answers another `UIDVALIDITY`, the plugin reads that mailbox from the start, and the host drops what it already has. A cursor follows every batch of mail fetched and the end of every mailbox.
- Only `LOGIN`, `CAPABILITY`, `LIST`, `EXAMINE`, `UID SEARCH`, `UID FETCH` and `LOGOUT` are sent. `EXAMINE` opens a mailbox read-only and `BODY.PEEK[]` leaves the `\Seen` flag alone, so the plugin changes nothing on the server.
- Mail is fetched in batches. For every 100 new UIDs, one `UID FETCH` asks for their `RFC822.SIZE`; then each `UID FETCH ... BODY.PEEK[]` asks for at most 8 MiB of them, or for one larger mail alone. The IMAP library holds a whole answer in memory, and the plugin writes nothing while it arrives: 8 MiB arrive within the default no-output timeout of 10 minutes over 128 kbit/s. A mail whose `RFC822.SIZE` is over 256 MiB, the bound of a mail over POP3, is not asked for: it is passed over with a `log` warning that names the mailbox, the UID and the size, and the cursor passes it, as it passes a refused one. A mail whose size the server does not give is asked for whatever its size.
- A mail the server refuses to send (`NO` or `BAD`) does not stop the source. The plugin asks for each mail of the refused batch alone and passes over one that the server refuses alone, with a `log` warning that names the mailbox and the UID and nothing of the mail, so that the cursor gets past it; only `--full` asks for it again. A mail whose body the answer leaves out, as one deleted meanwhile, is passed over with such a warning as well. A server may add `FETCH` answers that were not asked for, such as the flags of a mail another client changed; they are not read. When the server refuses the sizes, the mails of those 100 UIDs are fetched one at a time. A failure of the connection (a timeout, the end of the connection, TLS) fails the run, and the next run starts from the last cursor.

### POP3

```toml
[[source]]
name    = "mail-pop"
plugin  = "plugins/msgarc-plugin-pop3"
secrets = ["MSGARC_POP3_PASSWORD"]

[source.config]
host         = "pop.example.com"
user         = "me@example.com"
password_env = "MSGARC_POP3_PASSWORD"
```

The keys are those of the table above without `mailboxes`.

- Only `USER`, `PASS`, `UIDL`, `RETR` and `QUIT` are sent; never `DELE`. Some servers act on `RETR` by the account's settings: they mark the message as downloaded, or archive or delete it. Check that setting before the first run.
- The maildrop is one mailbox: `extra.mailbox` is `INBOX`.
- A message the server refuses to send (`-ERR` to `RETR`) is passed over with a `log` warning that names its `UIDL` and nothing of the mail, and the cursor passes it; only `--full` asks for it again. A failure of the connection fails the run, and the next run starts from the last cursor.
- What the server sends is held within fixed bounds: a status line of at most 64 KiB, and a multi-line answer, a mail or the `UIDL` listing, of at most 256 MiB. A mail over that size is read to its end and dropped, and is passed over as a refused one is. A longer status line or `UIDL` listing fails the run.
- The cursor is `{"v": 1, "recent": ["<uidl>", ...]}`: the last 50 `UIDL` values written, newest last. A run lists `UIDL`, takes the newest of them that the server still has, and reads the messages after it. When none of them is left, it reads the maildrop from the start, and the host drops what it already has. A cursor follows every 100 mails and the end of the run.

### PST

```toml
[[source]]
name   = "mail-archive"
plugin = "plugins/msgarc-plugin-pst.exe"

[source.config]
paths  = ['C:\Users\me\Documents\Outlook Files\archive-2024.pst', 'D:\mail-archives']
restrictions = ["corp"]
```

`msgarc-plugin-pst` reads Outlook PST files in place ([ADR 0006](../adr/0006-pst-plugin-on-outlook-pst-with-pstsmith-fixtures.md)). It needs neither Outlook nor a network. It is meant for archives, files that no longer change; a PST that Outlook has open may be locked, so read a copy of it.

| `[source.config]` key | Default | Meaning |
|---|---|---|
| `paths` | required | PST files, and folders whose `*.pst` files are read, in name order |
| `recursive` | `false` | Whether a folder in `paths` is read with its subfolders. A link to a folder is not followed |
| `include_deleted` | `false` | Whether the store's Deleted Items folder is read |
| `restrictions` | `[]` | The restrictions that `describe` answers |

- One source should hold every archive of one account. The same mail in two files or two folders has one `id`, so the host stores it once. A copy with another folder or another body replaces the stored one, as any changed item does: the copy read last stays, and a `folder` filter finds the mail under that copy's folder only. Copies that are the same in both leave the first one stored, with the `extra.pst` of the file it came from. Two sources do not share ids, and a mail in both is stored twice.
- Mail and meeting messages are read (`IPM.Note…`, `IPM.Schedule.Meeting…`); contacts, appointments, tasks and notes are not.
- `extra.mailbox` is the folder path below the top of the file, such as `Inbox/Projects`, and `extra.pst` the file name. Each folder name in the path is cut at 1,000 characters, the bound of `folder`, as the plugin reads it.
- A file is named by its key, a hash of its size and of its first 64 KiB. The cursor is `{"v": 2, "files": {"<key>": {"folder": F, "row": R, "done": D}}}`: for each file how far the run got, as the number of the folder in reading order and the row in it. A file that changed has another key and is read from the start; one that was moved or renamed within `paths` keeps its key and is not read again. A cursor follows every 100 messages and the end of every file. A cursor of version 1, which named the files by path, is taken over.
- The body is the plain one, else the HTML one. A body of whitespace alone counts as none, in `fetch` as in `--stats`. A message whose body is only compressed RTF gets an empty `text`, with a `log` record.
- A mail without a sub-node tree, the part of a message that holds its recipients and attachments, is read as a mail without either. The release 1.2.0 of `outlook-pst` refuses such a mail, so the plugin is built from a commit of its repository that reads it ([microsoft/outlook-pst-rs#78](https://github.com/microsoft/outlook-pst-rs/pull/78)), until a release does.
- Each attachment is opened during the ingest, for its type, its exact size and its hash, and is `referenced` ([ADR 0008](../adr/0008-plugins-keep-attachment-originals.md)): `msgarc attachment get` reads it from the PST file. An ingest therefore reads the data of every attachment once; nothing of it is kept. A mail attached as a message has no data of its own and is described only.
- The plugin answers `read`: the `ref` of an item is `<file key>:<node id of the message>`. It looks for the file among the `paths` of the configuration and opens no other.
- A file that is not a readable PST is passed over with a `log` record and tried again on the next run, so that one broken archive does not stop the others. Nothing of it is written, and the cursor holds nothing new for it. A path that does not exist fails the run.
- Within a readable file, a folder that cannot be opened is passed over with its subfolders, and a message that cannot be read is passed over, each with a `log` warning that names the file and nothing of the mail. The cursor passes them as it passes the mail read, so the file is done once the rest of it is read and only `--full` reads them again: the same bytes would fail again on every run. A folder that a hierarchy table lists a second time, as a broken file can, is read once. A folder more than 300 levels below the top of the file, deeper than an Exchange Online mailbox lets folders go, counts as one that cannot be opened. The plugin keeps the folders still to be read on a stack of its own, so that a chain of folders, as a broken file can hold, does not overflow the stack of its thread.
- `outlook-pst` indexes without bounds checks where a broken file says where its data lies, and panics there. A panic while the plugin opens a file, a folder or a message counts as a failure of that read, as above; the plugin opens the file again after it, since the reader stays locked after a panic. The panic message goes to stderr. In `read` and `attachment` the same holds for each ref: one whose file makes the reader panic is `unavailable`, one whose mail or attachment does is `gone`, as one that cannot be read, and the other refs of a `read` are answered.
- Times are written in UTC.

`msgarc-plugin-pst --stats FILE_OR_FOLDER...` reads the files and prints counts only, never a subject, a name or a body: files it could not read, folders, folders it could not open, messages, messages it could not open, items that are not mail, messages in Deleted Items, and how many have a `Message-ID`, reply headers, internet headers, attachments, a plain, HTML or only an RTF body, and an SMTP or an Exchange sender address, with the range of years. It also counts the mails with `In-Reply-To` but no `References`, and of those the ones whose parent, the mail that `In-Reply-To` names, is in the files and is itself a reply (has `In-Reply-To` or `References`). Since the thread root is the first id of `References`, else `In-Reply-To`, each of the second count is put in a thread of its parent's id, apart from the thread its parent is in. A parent outside the files is not counted; the order of the mails and the files they are in do not change either count. Run it on a real archive before the first ingest.

### The mapping of a mail to an item

| Item field | From the mail |
|---|---|
| `id` | `Message-ID` without the angle brackets. A mail without one gets `sha:` and the BLAKE3 of its `Date`, else of its `ts`, and of its `From`, `Subject` and the first text part of its body, so that mails without `Date` that a device sends with the same text on many days stay apart. Mail without `Message-ID` and `Date` stored before this rule has another id, and `--full` stores it a second time. An id longer than 1,000 characters is replaced by `sha:` and its BLAKE3, here and in `container.id` and `reply_to` alike, so that a thread holds |
| `container.id` | The thread root: the first id of `References`, else `In-Reply-To`, else the mail's own `id` |
| `container.aliases` | What else names the thread, each once and at most 100: the mail's own `id`, the first id of `In-Reply-To`, `thread-index:` with the conversation of `Thread-Index` in hex, and the ids of `References` in their order. The id that is `container.id` is left out. See [The thread of a mail](#the-thread-of-a-mail) |
| `container.name` | `Subject` without its leading reply and forward prefixes, however many: one of the words `Re`, `AW`, `SV`, `회신`, `답장`, `답변`, `Fw`, `Fwd`, `WG` and `전달` in any case, an optional count such as `[2]` or `(2)`, and a colon, also after a space and also the full-width `：`. A tag in brackets such as `[EXTERNAL]` is part of the name, and so is a prefix after it |
| `reply_to` | The first id of `In-Reply-To` |
| `sender` | `name`: the display name of `From`, else its address; `id`: the address in lower case |
| `ts` | `Date`; else the server's `INTERNALDATE` (IMAP); else the date of the newest `Received` header. A mail with none of them is skipped with a `log` record |
| `title` | `Subject` |
| `text` | Every part of the body that is text, in reading order and each on lines of its own, an HTML part as its text, with the quoted earlier mail of a reply removed. Of a `multipart/alternative` the plain version is read, and the HTML version when the plain one is whitespace alone. A text file attached to the mail is not part of the body. Cut at 1,000,000 characters, and shorter when the item's line would still reach 8 MB, with a `log` record |
| `attachments` | Name, MIME type and size of every attachment, `inline` and `content_id` for a part shown inside the body, and for IMAP and POP3 `stored: "owned"` with the `hash` of the copy the plugin kept |
| `recipients` | `To`, then `Cc`: each with its display name and its address in lower case, whichever the mail has; a name equal to the address is left out. PST takes them from the recipient table, the address from the SMTP address Outlook kept |
| `folder` | The mailbox (IMAP), `INBOX` (POP3), or the folder path below the top of the file (PST), as `extra.mailbox` has it |
| `category` | What the rules say of the finished record; see [Categories of a mail](#categories-of-a-mail) |
| `extra` | `message_id`, `to`, `cc` (addresses), `mailbox`, and `headers`: the whole header block as sent, encoded words and all, with LF line ends, cut at 100,000 characters. For PST it is the copy of the internet headers that Outlook keeps, when the message has one |

- Quoted mail is removed from a reply in four forms: lines that start with `>` and the blank lines between them, the attribution line right before the first of them that ends with `:` (one for each quote, so that a line of the reply above it that ends with `:` stays), everything from a `-----Original Message-----` or `-----원본 메시지-----` line on, and everything from the header block with which Outlook starts the earlier mail, with the line of underscores above it. The block is a line that starts with `From:`, followed within five lines by one that starts with `Sent:` and one that starts with `To:` or `Subject:`; in Korean, `보낸 사람:`, then `보낸 날짜:` and `받는 사람:` or `제목:`. A `From:` line alone is text. The mail quoted is usually in the archive as an item of its own. A reply is a mail with `In-Reply-To` or `References`, or whose subject's first prefix, after tags in brackets, is a reply prefix. Any other mail keeps its whole body, since a newsletter or an announcement quotes a passage and a mail pasted into a new one is often not in the archive. Mail stored before this rule keeps its text until `msgarc run ingest --source NAME --full`.
- An attribution that a client folded over two lines goes as well: the line above the one that ends with `wrote:` goes with it when it starts with `On ` and holds a digit, and the two lines hold an `@`. Any other line above stays.
- In an HTML part of a reply, a `<blockquote>` is quoted mail as `>` lines are: Gmail (`gmail_quote`), Apple Mail and Thunderbird (`type="cite"`) quote the earlier mail in one. In any other mail a blockquote stays with what it holds, as `>` lines do. Each outermost blockquote goes with what it holds, and the attribution above it goes by the rule for `>` lines. The text after it stays; one that is never closed holds the rest of the part. `<blockquote>` in a comment or in an attribute value in quotes is text of the markup, not a tag.
- A forward keeps its whole body: a mail whose subject starts with a forward prefix (`Fw`, `Fwd`, `WG` or `전달`), since the mail it forwards is usually not in the archive. Only the first prefix counts: `RE: FW:` is a reply, and its quotes are removed. Tags in brackets before the prefix are passed over: `[EXTERNAL] FW:` is a forward and `[EXTERNAL] RE: FW:` a reply.
- ISO-2022-KR, which the MIME parser reads as a single U+FFFD, is decoded by the plugins: a body part with that charset in any transfer encoding, an encoded word in that charset in the header block of the mail or of a part (subject, names, file names), with or without the padding of base64 as the parser takes words of other charsets (a word lies within one line and is at most 998 bytes long, the longest header line of RFC 5322, since the parser reads words longer than the 75 characters of RFC 2047), and a PST message with code page 50225. `extra.headers` keeps the encoded words as sent. The id of such a mail without `Message-ID` is made from the subject as the parser reads it, so that it stays the id it was stored with.
- Mail deleted on the server stays in the archive: neither plugin writes `delete` records.
- Mail stored before the plugins sent `recipients` and `folder` ([ADR 0007](../adr/0007-mail-recipients-and-folder-as-protocol-fields.md)) gets them with `msgarc run --source NAME --full`. Each such mail is stored again and indexed again; its chunks keep their vectors, because the chunk text holds neither field.
- Every other field is bounded, so that no mail makes a line the host refuses: subject and sender name 1,000 characters, an address 320, a recipient's name 200, at most 1,000 recipients in each of To and Cc, at most 1,000 attachments with names and MIME types of 255 characters, `extra.message_id` 1,000 characters.
- A time is written only when the host reads it as RFC 3339: a `Date` such as the 31st of February falls back to the next time in the order above.

### The thread of a mail

A mail names its thread from its own headers, so the `container.id` of two mails of one thread differs wherever a client wrote less than the whole chain: a reply with `In-Reply-To` and no `References` names its parent, and a reply without either names itself. The aliases join what such mails say between them, and the host makes one container of the containers that share one ([ADR 0020](../adr/0020-containers-carry-aliases-and-the-host-merges-those-that-share-one.md)).

- A thread holds through `In-Reply-To` alone, through a `References` that a gateway cut, and in whatever order its mails arrive: every mail names itself and the mails it answers.
- `Thread-Index` is the conversation index of Outlook and Exchange, in base64: a header of 22 bytes that ends with the GUID of the conversation, and five bytes for every reply. The alias is that GUID, which a reply keeps also where its client wrote neither `In-Reply-To` nor `References`. A value shorter than the header, or one that is not base64, names nothing. The PST plugin takes the index from the property Outlook keeps (`PidTagConversationIndex`), which a sent mail has as well, else from the header block.
- The subject names no thread: two mails with the same subject and none of these identifiers in common stay apart.
- A merge is not undone. A mail that names another thread by mistake, such as one written by editing an old mail of another conversation, joins the two for good.
- `annotate` answers the aliases of a stored mail from its record: its `id`, its `reply_to`, and `References` and `Thread-Index` of `extra.headers`. A change of these rules changes the `annotator`, so the next ingest groups the stored mail again, also mail that the server no longer has.

### Categories of a mail

Each of the three plugins gives a mail its [category](#categories) from the item it wrote, and from nothing else: the headers are in `extra.headers`. It therefore answers `annotate` with the same result for a stored mail, and a changed rule reaches the whole archive with the next ingest.

The rules of `[source.config]` are tried in their order, and the first that matches decides:

```toml
[[source.config.categories]]
category = "auto/ticket"
header   = "X-JIRA-FingerPrint"       # the mail has this header

[[source.config.categories]]
category = "noise/bulk"
header   = "List-Id"
value    = "announce.example.com"     # and its value contains this

[[source.config.categories]]
category = "noise/spam"
folder   = "Junk"
```

| Key | Meaning |
|---|---|
| `category` | `noise/NAME` or `auto/NAME` |
| `header` | The mail has a header of this name |
| `value` | The value of `header` contains this text. Needs `header` |
| `sender` | The sender's address or display name contains this text |
| `subject` | The subject contains this text |
| `folder` | The folder contains this text |

- A rule holds when every condition it gives holds. It needs at least one of `header`, `sender`, `subject` and `folder`. Texts and header names are compared without regard to case. A key that is not in the table fails the run, since a rule without its condition would match every mail.
- A header value that goes on in the next lines is read as one value. Encoded words are compared as the mail has them, undecoded.
- A mail that no rule matches gets a built-in category, unless `default_categories = false`:

| Category | Sign |
|---|---|
| `noise/spam` | `X-Spam-Flag` says `yes` |
| `noise/bounce` | `Content-Type` is `multipart/report` with `delivery-status` |
| `noise/autoreply` | `Auto-Submitted` says `auto-replied` |
| `auto/gerrit` | The mail has `X-Gerrit-MessageType` |
| `auto/calendar` | An attachment is `text/calendar` |

- The built-in rules name only what these signs settle. A newsletter or a mailing list is not told from a mail between people: `List-Id` and `Precedence` are on the discussion of a list as well. Name those with rules of your own.
- `describe` answers an `annotator` made of the version of the built-in rules, the version of the rules for [aliases](#the-thread-of-a-mail) and a hash of the configured ones. Another text makes the host replay the stored mail of the source.
- A PST archive holds the headers only of mail that came from the internet. A mail without them gets a category from `sender`, `subject` and `folder` rules alone.
- The signs are those of the standards and of the systems named; they have not been checked against a real mailbox.

## Teams plugin

`msgarc-plugin-teams` reads Microsoft Teams messages from the cache that the Teams desktop client (WebView2, 2023 and later) keeps on the PC it runs on (D1, R50, [ADR 0016](../adr/0016-teams-plugin-reads-the-desktop-cache-with-a-parser-of-its-own.md)). The cache is an IndexedDB, kept as LevelDB files whose records hold V8-serialized values. The plugin reads the three formats with readers of its own and needs neither a network nor an account permission. It is the binary of the crate `msgarc-plugin-teams` and is released next to `msgarc`. It answers `describe` with `kind: "chat"`, `incremental: true`, `deletes: true` and `annotate: true`.

```toml
[[source]]
name   = "teams"
plugin = "plugins/msgarc-plugin-teams.exe"

[source.config]
path    = 'C:\Users\me\AppData\Local\Packages\MSTeams_8wekyb3d8bbwe\LocalCache\Microsoft\MSTeams\EBWebView\WV2Profile_tfw\IndexedDB\https_teams.microsoft.com_0.indexeddb.leveldb'
account = "11111111-1111-4111-8111-111111111111:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
restrictions = ["corp"]
```

The folder is `%LOCALAPPDATA%\Packages\MSTeams_8wekyb3d8bbwe\LocalCache\Microsoft\MSTeams\EBWebView\WV2Profile_tfw\IndexedDB\https_teams.microsoft.com_0.indexeddb.leveldb`. The host passes `[source.config]` to the plugin unchanged and expands no variable in it, so write the path out.

| `[source.config]` key | Default | Meaning |
|---|---|---|
| `path` | required | The `….indexeddb.leveldb` folder of the cache, used as written. The blob folder beside it, `….indexeddb.blob`, is read as well |
| `account` | the only account of the cache | The account the source reads, as `<tenantId>:<userObjectId>`, compared without regard to case. Required when the cache holds more than one account |
| `restrictions` | `[]` | The restrictions that `describe` answers |

A key that is not in the table fails the run.

- The plugin reads `CURRENT`, the MANIFEST it names, the tables and write-ahead logs of that version, and the blob files, as plain files. It starts no LevelDB engine, opens no `LOCK`, makes no copy, and writes nothing into the cache, the blob folder or its state folder, so Teams may be running while it reads. It opens every file of the version before it reads any of them, and reads those files twice: first for the names of the databases and object stores, then for the records of the stores it decodes, so that it holds the values of those stores only. Files that the version does not name are never read, such as a table that a compaction is still writing or one that a compaction made obsolete.
- One source reads one account. A cache can hold several, each under its own `<tenantId>:<userObjectId>`. Read each with a source of its own, with the same `path` and its own `account`. Without `account`, a cache of one account is read and a cache of several fails the run. That error, and the error for an `account` that the cache does not hold, list the keys of every account in the cache. Both are in the source's log, `<data folder>/logs/plugin-<source name>.log`. `--stats` counts the accounts and prints no key.
- `id` is `<conversationId>/<messageId>`. A message id is the time the message arrived, in milliseconds, and is unique within its conversation only. A conversation id, such as `19:…@thread.v2` or `48:notes`, holds `:` and `@` but never `/`. Two accounts can hold the same id, such as one in the notes conversation `48:notes`, and the source of each stores its own item.
- `fetch` writes three lines to stderr, which the host appends to the source's log: when it has the request, when it has read the cache, with the files, bytes, reads and unfinished log records, and when it has written its answer, with the number of lines. A run that does not end shows there where it stopped. The lines hold counts only.
- Every run reads the whole cache and writes every message of the account. The cursor does not say where a run stops: it remembers the messages whose copies disagreed (below). The host commits the items with it at the end and changes only those that are new or changed.

### The mapping of a message to an item

| Item field | From the message |
|---|---|
| `id` | `<conversationId>/<messageId>`. The message id is the message's `id`, as text or as a number, else its key in the `messageMap` of its reply chain. A message whose conversation id or message id is empty or longer than 1,000 characters is left out with a `log` record: an id is never cut, so that a message keeps its id |
| `container.id` | The `conversationId` of the reply chain |
| `container.name` | The conversation's `threadProperties.topic`; else `chatTitle.shortTitle`, unless `hasUnknownUserInShortTitle` marks it as naming an unknown member; else `chatTitle.longTitle`. None when all are blank or the cache holds no record of the conversation. Cut at 1,000 characters |
| `reply_to` | For a message that does not start its reply chain, the message that does, `<conversationId>/<replyChainId>`, so a reply in a channel points at its post. For a message that starts its chain, the message its body quotes, `<conversationId>/<itemid of the quote>`, when it quotes one |
| `sender` | `id` is `creator`, an MRI such as `8:orgid:…`. `name` is `imDisplayName`, else `fromDisplayNameInToken`, else the `displayName` of the creator's profile, else `creator`. A blank value counts as absent. `name` is cut at 1,000 characters and `id` at 1,000 |
| `ts` | `originalArrivalTime`, else `properties.composetime`, each as ISO 8601 text or as milliseconds since 1970, a number or a string of digits. Written in UTC. A message with neither time readable is left out |
| `title` | `properties.subject`, when not blank, cut at 1,000 characters |
| `text` | `content` as written when `messageType` is `Text`, else the text of its HTML (below). `contentType` does not tell the two apart, since it is `text` on HTML messages too. Cut at 1,000,000 characters, with a `log` record. With the other fields bounded, the item's line stays under 8 MB |
| `attachments` | The name of each file in `properties.files`, an array or the JSON text of one: its `fileName`, else its `title`, cut at 255 characters; at most 1,000 files. A hole or a `null` among the files is no file. No type, size or original |
| `category` | `noise/system` for a system message (below), none otherwise |
| `extra` | `message_type`, Teams' `messageType` |
| `edited_ts` | `properties.edittime`, read as `ts` is, when it reads and is later than 1970. Written in UTC |
| `reactions` | `properties.emotions`, an array or the JSON text of one, each element a `key` with its `users`: one reaction per user, `key` cut at 128 characters, `sender.id` the user's `mri` cut at 1,000, `sender.name` the `displayName` of that MRI's profile when the cache holds one, and `ts` the user's `time`, read as `ts` is, when it reads. An element without a key and a user without an MRI are left out. Cut, in their order, where their JSON would pass 700,000 bytes. Without `emotions`, `[]`. When `emotions` is not of that shape, the field is left out, so the stored reactions stay, with a `log` warning that counts such messages |

`recipients`, `folder` and `seq` are not written.

- An array that V8 writes as sparse, as it writes one that was read from the IndexedDB and put back, reads as the array of its length, its elements in the order of their indices. A hole in it reads as `undefined`: one in `properties.files` is no file, and one in `emotions` or in its `users` leaves `reactions` out.
- A field that the mapping does not read is skipped, also when it holds a value that has no JSON form: an Error, a resizable array buffer, or a Blob or a File that the IndexedDB keeps in a blob file. `--stats` counts these values by their tag, since in a field that the mapping reads each makes its record undecodable. Any other value that the reader does not know, such as another object of the browser's, makes the record undecodable wherever it stands.
- The text of an HTML body is what a reader sees. `br` breaks a line. Paragraphs, `div`, list items, table rows, headings, lists, tables, blockquotes, `pre` and Teams' `codeblock` start and end one, and a run of blank lines becomes one blank line, except inside `pre` and `codeblock`. Whitespace collapses to one space as a browser shows it, except inside `pre` and `codeblock`, where it stays but for a line feed right after the start tag of `pre`, which a browser drops. Every line is trimmed at its end, and the text has no blank line at its start or its end. A table cell is set off from the cell before it by a space.
- An emoji, an `img` whose `itemtype` is `http://schema.skype.com/Emoji` or an `emoji` element, is its `alt` text, and any other image is `[image]`, so that a screenshot sent alone stays a message of its own. A mention and a link are their text. Comments, `script` and `style` are nothing. Character references are decoded after the tags are found, so `&lt;b&gt;` stays text.
- A quoted reply, a `blockquote` whose `itemtype` is `http://schema.skype.com/Reply`, is left out with everything it holds. The quoted message is an item of its own when the cache holds it, and `reply_to` names it. A quote that does not end takes the rest of the body. Any other `blockquote` stays.
- A system message is one whose type starts with `Event/`, `ThreadActivity/` or `RichText/Media_`, such as a member added to a conversation. It is what Teams writes about a conversation rather than what a person writes in it, and it gets the category `noise/system`. The plugin answers `annotate` by the same rule from the stored item alone. Its `annotator` is `teams-1`.
- A message that has neither text nor an attachment is left out, whatever its type, such as a call event whose content is elements alone. The run writes one `log` warning with a count for each of the following that occurred: messages left out without text or attachment, messages left out without a readable time, texts cut, and items whose reactions were cut.

### Copies, edits and deletions

- The cache can hold one message more than once: in the databases of each display language the client used, and in numbered copies of a store, such as `replychains-2`. The plugin writes each message once. The copy with the highest `version`, the stamp that Teams raises when a message is edited or deleted, wins. Among copies with the same `version`, or without a readable one, the copy written to the cache last wins. An older copy that a later write holds therefore does not undo an edit or a deletion. For a conversation and a profile, the record written last wins. `--stats` counts the copies merged away.
- An edited message arrives with its last text and replaces the stored item ([Edits (D2)](#host-processing-rules)). The archive keeps no earlier text.
- A message whose `properties.deletetime` or `properties.hardDeleteTime` is set and is not `0` becomes a `delete` record, and the host marks the stored item deleted ([Deletes (D2)](#host-processing-rules)).
- A message that the client dropped from its cache, alone or with its reply chain, is not read. The plugin writes nothing for it, and the archive keeps it, as it keeps any item that a run no longer sees ([Deletion](#incremental-ingest-and-state-r1-r2-r10)).
- The client can drop the newer copy of a message and keep an older one, such as the copy in the database of a display language it no longer shows. The cursor, `{"v": 1, "newer": {"<id>": [<version>, <deleted>]}}`, holds the `version` written of each message whose copies had different versions, and whether it was a deletion. A later run that finds only a lower `version` writes the deletion again, or for an edit writes nothing and counts it in a `log` record, so that the archive keeps the last text. The cursor holds at most 1,000,000 bytes of these, the highest versions first. `msgarc run ingest --source NAME --full` starts without the cursor.

### Damage

`fetch` reads and checks the whole cache before it writes the first line. When a part of the cache that the read could not see can hold a record of the source's account, the plugin writes nothing and fails the run, and the host keeps what it stored before. Such a part could hold the newer copy of a message or the mark of its deletion, so the plugin writes no part of an account. The error names each kind of damage with its count and the file and reason of the first, and nothing of the content.

| Kind, as `--stats` names it | What it is |
|---|---|
| damaged tables | A table whose footer or index does not read, or whose size is not the one the MANIFEST records |
| damaged blocks | A data block with a bad checksum, an unknown compression, or entries that do not parse |
| damaged log records | A log record that does not read although the file holds all of its bytes |
| missing files | A table, log or blob file of the version that is still gone after the third read |
| undecodable metadata | A database name or an object store name that does not decode |
| undecodable values | A value whose envelope or V8 payload does not decode |
| damaged blob references | A value moved to a blob file that its blob entry list does not name, or a blob file of another size |
| records of another shape | A value that decodes but is not shaped as the Teams schema says, such as a field the mapping needs with another type |

- A damaged table or block can hold the stores its keys span, and fails the accounts of those stores only. A damaged log record can hold any key and fails every account. `fetch` decodes the values of its own account only, so a value of another account that does not decode, or whose blob file is gone, does not fail this source.
- A record that the end of a log cuts short is not damage. Teams had not finished writing it, so it was never committed, and the plugin does not read it. `--stats` counts it as an unfinished log record. Zeros where a crash cut a preallocated log short are not damage either: as in LevelDB, a header of type 0 and length 0 ends its block. A MANIFEST whose last edit the end of the file cuts short gives the version before that edit.
- A table, log or blob file that is gone when the plugin opens it means that Teams moved on during the read. The plugin reads the folder again, up to 3 reads in all, and only a file still gone after the third is damage. A table or log that Teams deletes once the plugin holds it open stays readable through the plugin's handle. Not checked on Windows: whether a file that Teams deleted while another process still held it open can stay under its name and fail to open with an error other than a missing file, which fails the run.
- A folder that is not an IndexedDB fails the run whatever the account: no `CURRENT`, a MANIFEST that does not parse, another comparator than IndexedDB's, or an I/O error other than a missing file.

### Limits

- The cache holds what the client synced on that PC, not the account's whole history. What the client never loaded is not there. How long the client keeps a message is not known, and a message it drops before a run is never read.
- Attachments are described by name only, with no type, no size and no original. The plugin declares neither `attachments` nor `discard`.
- The Teams schema has no contract. The fields the plugin reads come from third-party readers and one paper, not from Microsoft, and the committed test cache was written from the same description. The shape of `properties.emotions` comes from a reader of the classic client's cache and was not seen in a cache of the current client; the committed test cache holds none, and `--stats` counts the reactions that read and the messages whose reactions do not. A field the mapping needs that changes its type is damage and fails the fetch. A field that is renamed leaves messages out as empty or without a time, which the `log` warnings and `--stats` count. `--stats` also counts the messages without `version`, `originalArrivalTime`, `properties.deletetime` and `properties.emotions`, where a renamed field shows. A message without `emotions` is written with `reactions: []`, which removes the reactions stored for it. A store that is renamed is not read, and its messages are missing from the run.
- Whether the real client moves large values into blob files, and whether it writes numbered stores such as `replychains-2`, is not known. The plugin reads both as Chromium writes them.

### Counts without content

`msgarc-plugin-teams --stats PATH` reads the cache folder `PATH` as `fetch` does and prints counts only, one `name: value` per line, never a name, an id, a title or a text. It prints, in this order:

- for the folder: the files and bytes read, the reads it took, the unfinished log records, and the count of each kind of damage in the table above, with the file and the reason of the first;
- `accounts`, then for each account, as `account 1`, `account 2` in the order of their keys: its databases and display languages, conversations by type, reply chains, messages, messages by type, copies merged away, messages deleted, without a time, left out as empty and left out for their ids, sender names taken from a profile, items with an edit time, items with reactions, the reactions, items whose reactions do not read, the messages without `version`, `originalArrivalTime`, `properties.deletetime` and `properties.emotions`, the first and the last day, items by month, the values of its records left unread by their tag (V8's `r`, an Error, and `~`, a resizable array buffer; Blink's `i`, a Blob, and `e`, a File), and the damage that touches it.

Conversation and message types are Teams' own constants, such as `Chat` and `RichText/Html`. `messages` is the sum of `deleted`, `without a time`, `left out as empty`, `left out for their ids` and the months, and the days and months are those of the items, in UTC. A message is without a field that is absent, `null` or `undefined`. Damage is counted and does not fail the command; only a folder that is not an IndexedDB does. Run it on the real cache before the first ingest, and compare its counts with those of another reader.

## Jira plugin

`msgarc-plugin-jira` reads the issues, comments and selected changes of one Jira Data Center server through its REST API, version 2 (R51, [ADR 0017](../adr/0017-jira-plugin-reads-jira-data-center-over-rest-v2-with-ureq.md)). It is the binary of the crate `msgarc-plugin-jira` and is released next to `msgarc`. It answers `describe` with `kind: "issue"`, `incremental: true`, `deletes: false` and `annotate: true`. It does not read Jira Cloud, whose API differs in its search, its text format and its user ids: a server whose `serverInfo` names the deployment type `Cloud` fails the run before any search.

```toml
[[source]]
name    = "jira-work"
plugin  = "plugins/msgarc-plugin-jira"
env     = ["HTTPS_PROXY", "NO_PROXY"]
secrets = ["JIRA_TOKEN"]

[source.config]
base_url     = "https://jira.example.com"
jql          = "project in (DEMO, OPS)"
token_env    = "JIRA_TOKEN"
restrictions = ["corp"]
```

| `[source.config]` key | Default | Meaning |
|---|---|---|
| `base_url` | required | The address of Jira with its context path, such as `https://jira.example.com/jira`. No user, query or fragment. A trailing `/` and the default port of the scheme (443 for https, 80 for http) are dropped. A port that is not a number from 1 to 65,535 is refused |
| `jql` | required | The issues the source reads. It must not hold `ORDER BY` outside a quoted string, since the plugin orders the search itself. Parentheses and quotes must balance |
| `token_env` | none | The name of the variable that holds a personal access token (Jira 8.14 and later): the token alone, without the word `Bearer`. The plugin sends it as `Authorization: Bearer`, and only over `https` or to a loopback address. List the variable in the source's `secrets`, and start the daemon with the variable set: the host sends its value in the request. The plugin looks the name up in the request's `secrets` first, letter case aside when no name matches exactly, and in its environment second, so a source that lists it in `env` keeps working. Without the key the plugin reads anonymously |
| `ca_file` | none | A PEM file of certificates (`-----BEGIN CERTIFICATE-----`): the certificate of the CA that signed the server's certificate, with the intermediate certificates if the server does not send them. With it, the plugin trusts only these certificates and no public root. A UTF-8 byte order mark at the start of the file is passed over. If a TLS proxy stands between the plugin and Jira, put the proxy's CA in the same file. Give an absolute path: the plugin reads a relative path from the folder it runs in, which is the source's state folder by default, the data folder when the source sets `state_dir`, and over SSH the folder that ssh starts the command in. The message of a relative path that cannot be read says that it is read from the folder the plugin runs in |
| `fields` | `status`, `assignee`, `resolution`, `summary`, `description`, `Key`, `project`, `priority`, `issuetype`, `Fix Version` | The changelog fields whose changes become items, compared without regard to case. Custom fields never match. `Comment` is refused |
| `page_size` | 100 | Issues asked for in one search, 1 to 1,000. A server that caps the page lower is followed. A search whose answer is over 128 MiB or does not arrive in time is asked again for half as many issues, down to 1, and the run asks for that many from then on ([Errors and waits](#errors-and-waits)) |
| `index_lag_seconds` | 900 | How long Jira's search index may take to show an edit, 0 to 86,400: the index lag. A run reads again that long before its cursor, and an issue edited within that time before the end of the run does not move the cursor. A greater value reads more issues twice and, on a server with more edits in that time than a page holds, stores the newest edits up to that much later. A source whose oldest page of issues was all edited within that time reads no further until they are that old |
| `restrictions` | `[]` | The restrictions that `describe` answers. A name holds at most 32 lowercase letters, digits, `-` and `_`, as the host demands. Any other name fails every request, `describe` included, so `msgarc plugin check` fails. The reason is in the source's log, `plugin-<source name>.log` |

A key that is not in the table fails the run. A value of the wrong type fails with its key and what the key takes, such as `index_lag_seconds must be a whole number from 0 to 86400, not 1.5`. A message about `base_url` says what is wrong with it and does not show the address, which may hold a password.

- One source reads one server. To read two servers, configure two sources, each with its own token variable.
- The host passes only the variables that `env` names, so the proxy variables go there too, each in the spelling that is set: on Linux `HTTPS_PROXY` in `env` does not pass `https_proxy`. On Windows the names of variables ignore case, so the two are one variable. Over SSH ([Remote execution](#remote-execution-ssh)) no variable crosses, so the proxy variables must be set on the machine where the plugin runs. The token crosses in the request when the source lists its variable in `secrets`.
- The plugin takes the proxy from the first of `ALL_PROXY`, `all_proxy`, `HTTPS_PROXY`, `https_proxy`, `HTTP_PROXY` and `http_proxy` that holds an address it can read, and ignores them for a loopback `base_url`. `HTTP_PROXY` alone therefore also carries an `https` `base_url`. The proxy must be an `http://` or `https://` proxy. A run whose way to `base_url` leads through a SOCKS proxy (`socks4`, `socks4a`, `socks5`, `socks5h`) fails before any request: the plugin does not speak SOCKS. The order of the variables is ureq's, and a test holds it. Where two names differ by case only, as on Windows, they are one variable.
- `NO_PROXY` matches host names only. An entry excepts a host by its whole name, by its end (`.example.com`, `*.example.com`) or by its start (`10.1.*`), and `*` excepts every host. An address range such as `10.0.0.0/8` and an entry with a port match nothing, and neither does an entry after a comma and a space. This is how ureq 3.5.2 reads the variable, and tests hold each of these forms.
- On Windows the plugin uses neither the system proxy nor the certificate store: the proxy comes from the environment, and a private CA from `ca_file` as PEM. This follows from the features ureq is built with and was not run on Windows.
- The plugin follows no redirect. ureq would drop the token on a redirect, and the run would continue anonymously and see fewer issues. A redirect fails the run, and the message names where it points.
- A run stores nothing in its state folder. The position is the cursor alone.

### The mapping of an issue to items

An issue is a container. Its id is the numeric issue id, which stays when the issue moves to another project and its key changes. Its name is the current key and summary, such as `OPS-7 Login fails on Safari`, cut at 1,000 characters.

| Item | `id` | `sender` | `ts` | Text | `category` |
|---|---|---|---|---|---|
| The issue as created | `i:<issue id>` | the creator | `created` | `title` is the key and summary at creation. The text is the description at creation | `auto/ticket` |
| A comment | `c:<comment id>` | the author | `created` | the body | none |
| A change | `h:<history id>` | the author of the change | the time of the change | one line per kept field, such as `status: Open → In Progress`, with `(none)` for an empty side, sorted by field name regardless of case, then by the old and new value. A side is cut at 10,000 characters, and its line breaks become spaces. A `description` change holds the whole new description | `auto/ticket` |

- The values at creation come from the changelog: the old value of the first change of `Key`, `summary` and `description`, field names compared regardless of case, or the current value when the field never changed. So the creation item stays the same however often the issue is edited, and a key that a move replaced stays searchable. A search answer without the changelog of an issue fails the run.
- A change item is written for a history that changed at least one field of `fields`. `Comment` is never one: the changelog keeps the text of a deleted comment under that field.
- `sender.id` is the user's `key`, which a rename does not change, or the user name when Jira sends no key. `sender.name` is the display name, or else the user name, or else the key. An item without an author, a creation without a creator included, gets the name `(unknown)` and no id.
- Text is plain text made from Jira's wiki markup. Bold, italic, citation and monospace markers, heading markers, colors and panels are dropped and their words kept. `-del-`, `+ins+`, `^sup^` and `~sub~` stay as written, and so does a run of `*` or `_`, such as `__init__`. A `*`, `_` or `??` opens only at the start of its text, after whitespace or after one of `( [ { " '`, and not before a `)`. It closes only at the end of its text, before whitespace or before one of `. , ; : ! ? ) ] } " '`. A line break and a macro count as such an edge. So `/var/log/_app_/x.log`, the `_foo_` in an address and `(*)` stay as written, and `{color:red}*warn*{color}` gives `warn`.
- The forms that Jira's visual editor stores for a mark that does not stand at the edge of a word give the words alone: `{*}x{*}`, `{_}x{_}`, `{-}x{-}`, `{+}x{+}`, `{^}x{^}`, `{~}x{~}` and `{??}x{??}` on one line, and `{{{}x{}}}`. The editor also stores such a form inside the mark it repeats, `*{*}x{*}*` and `_{_}x{_}_`, which give `x` as well. A braced mark without its pair stays as written.
- A quoted line keeps a mark, so that a quoted sentence is not read as the commenter's own. Every line between a `{quote}` and the next one starts with `> `, the lines of a code block there included, and so does a line that starts with `bq.`, whatever follows the mark: Jira quotes `bq.Text` and a `bq.` before a no-break space as it quotes `bq. Text`. The whitespace after the mark goes, and `bq.` alone on a line stays as written. Every line that a `bq.` line gives starts with `> `, the one after a forced line break `\\` in it too. An empty line of a quote is `>`. A quote stands on lines of its own. The first `{quote}` pairs with the second and the third with the fourth. One left over is dropped and quotes nothing. An escaped `\{quote}`, which the visual editor stores for the word as typed, is the text `{quote}`, and a `{quote}` inside `{{...}}` is text too: neither opens or closes a quote. A `{quote}` in a list item, a heading, a `bq.` line or a table row written on one line does not break that line. The quote opens or closes at the end of the line, so the line starts with `> ` only when the quote was open before it: `* {quote}alpha{quote}` gives `- alpha`. A `{quote}` inside a link is dropped with the link's markup and quotes nothing.
- A table row becomes its cells joined by ` | `, each in its column. `||` is one separator of a header row. An empty cell, one of whitespace or NBSP included, stays as an empty cell: `|a| |b|` gives `a |  | b`. The line of a row is trimmed, so a row whose first cell is empty starts with `| ` and one whose last cell is empty ends with ` |`: the header `|| ||A||B||` gives `| A | B`, with as many bars as its row `|x|1|2|`, `x | 1 | 2`. `\|` is a bar inside a cell, and a `|` inside a link, inside the braces of a macro such as `{panel:title=A|bgColor=red}`, or inside `{{...}}` does not end a cell. A cell may span lines of the source. A row that does not end with a `|` runs on over the next line when that line is not empty and starts with neither a `|` nor block markup, and over each line after it by the same test, until one ends with a `|`. Each of these line breaks is one space, and a `|` in such a line starts the next cell: `|deploy|build` and `push|ops|` on two lines give `deploy | build push | ops`. Jira draws such lines as one cell. In 10,714 texts of a public Jira, the line after a row without its last `|` stood in the last cell of that row in all 33 places. An empty line ends the table, a line that starts with a `|` is the next row, and the line after a row that ends with a `|` is no cell of it. A list item becomes `- `, indented two spaces per level below the first; the numbers of an ordered list are dropped. `\\` is a line break. In a table row it is one space, in the alias of a link too, and so is the line break after the title of a panel in a cell, so that the row stays one line with each cell in its column. A `----` line, `{anchor}` and `{toc}` are removed.
- A mention `[~name]` becomes `@name`, with no lookup. A link `[alias|target]` or `[alias|target|tooltip]` becomes `alias (target)`, the alias without its markup and the target as written, an address `[url]` the address, an anchor link `[#name]` its name, an attachment `[^name]` `[attachment: name]`, and an image `!name!` or `!name|parameters!` `[image: name]`; a link's tooltip and an image's parameters are dropped. An image's name holds no whitespace and its parameters are `key=value` or `thumbnail` apart by commas, with whitespace only after a comma; any other text between two `!`, such as `!git|tail the log!`, stays as written. The target of a link is an address, `#anchor`, `^file` or `~user`. Brackets of any other content, such as `a[0]`, `[DEMO-1]`, `[ERROR||WARN]` or `[a|b|c]`, or brackets around other brackets, stay as written.
- `{code}` and `{noformat}` blocks stand on lines of their own and are kept as written, but for the line break right after the opener and the one right before the closer, and `\r\n` and `\r` become `\n` there as everywhere. The `title=` of a block or a panel stands on a line of its own before it, but for a panel in a table row, whose title stands before the words of its cell. A block runs from its macro to the next macro of the same name. The names `code`, `noformat` and `quote` count in any letter case, with or without parameters: Jira draws `{CODE}` and `{NOFORMAT}` as blocks, and `{QUOTE}` follows them without a measurement of its own. A block that `{CODE}` opens closes at the next `{code}` in any case. The name of every other macro counts in lower case only. An escaped `\{code}` or `\{noformat}`, with or without parameters, is the text as typed, and so is such a macro inside `{{...}}` or inside a link: none of them opens or closes a block, and a word in the parameter of an escaped one, as in `\{code:java}`, is kept.
- Outside a `{code}` or `{noformat}` block, a run of empty lines is one empty line. No empty line stands at the start or the end of the text or of a quote, or right before or after a quote. An empty line before or after a block is kept by the same rule, as `>` inside a quote.
- Markup the plugin does not know stays as written, so that no word is lost. The same markup always gives the same text, so an item that did not change is not stored again.
- Texts are cut at 1,000,000 characters, with a `log` record that names the item and not its content. Names, keys and summaries are cut at 1,000 characters.
- Times are written in RFC 3339 with the offset Jira sends, which may be the reading account's: `+0000` becomes `+00:00`.
- `extra` holds the issue's security level, `{"security": {"id", "name"}}`, on every item of an issue that has one, and a comment's `{"visibility": {"type", "value"}}` when Jira restricts it to a role or a group. The plugin gives them no restriction. They are what the account that reads them may see.
- The plugin answers `annotate` from the id alone: `i:` and `h:` are `auto/ticket`, `c:` none. Its `annotator` is `jira-1`.
- An edited comment keeps its id, so its last text replaces the stored one. A deleted comment or issue stays in the archive. Jira tells no reader which comment was deleted, and the plugin writes no `delete` record.

### Incremental reading

The cursor is `{"v": 1, "scope": "<16 hex digits>", "since": <epoch milliseconds>}`. `scope` is a hash of `base_url` and `jql`: a cursor of another scope starts the source from the beginning, with a `log` record. `since` says that every issue the search matches with `updated` before it has been written. A run that starts without a cursor of its scope starts from a `since` of 0, which claims nothing, so every run that reads a page leaves a cursor: after `--full`, the cursor the host held before does not outlive the run. A change of `fields` reaches the issues read before it only with `msgarc run ingest --source NAME --full`.

1. The plugin reads `/rest/api/2/serverInfo`, logs Jira's version, and takes the end of the run, `until`, from the answer's `serverTime`, Jira's clock, or from its `Date` header, in any HTTP-date form, when it has none. Every search adds `updated < until`. An issue edited during the run therefore waits for the next run, and the run ends.
2. The first search starts the index lag (`index_lag_seconds`, 15 minutes by default) before `since`, to read again what Jira's index had not caught up with when the previous run ended. It asks `(<jql>) AND updated >= <ms> AND updated < <until> ORDER BY updated ASC, id ASC` with `startAt` 0.
3. Each next search starts at the `updated` of the last issue of the page that was updated more than the index lag before `until` and not before the start of this search, again at `startAt` 0, when the page holds an earlier such time. An issue edited during the run shifts no offset, since no offset is carried over. The issues of the boundary second come twice, and the host keeps them once.
4. Otherwise the plugin pages through a window, `updated >= S AND updated < S + W`, by `startAt`, and goes on from `S + W`. When the page holds such a time, more issues share one second than a page holds: `S` is that last time and `W` is 1 second. When it holds none, `S` is the second of the start of this search, and `W` is twice the width of the window before when that window held no such time either, up to one day, or else 1 second. A window wider than 1 second ends no later than the index lag before `until`, so that an issue whose index catches up while the window is read leaves it and changes its count. A window that would start within that time is one window up to `until`, however wide: the next run reads that stretch again, so nothing depends on its count. A page of a window wider than 1 second that holds such a time ends the window, and the next search starts at that time. A page that holds such a time makes the next window 1 second again. So a run of issues whose place in the index is unknown costs searches of the logarithm of its length in seconds, not one search per second, and those within the index lag of `until` cost the pages of one window, whatever the lag. If the count of the window changes or an issue comes twice, the plugin waits 1, 2 and then 4 seconds and reads the window again from 0, at most 3 times, and fails the run at the 4th change. An issue whose `updated` lies outside the window is written: Jira's index put it there. Jira 11.2 and later answer no search whose `startAt` plus `maxResults` passes 10,000. A window wider than 1 second whose count its paging could not read within that offset is read again from 0 at half its width; a window of 1 second whose paging would pass it fails the run.
5. A cursor follows every page. When the search has no more issues, the last cursor says `until`. When a full page holds only issues updated within the index lag of `until`, the run ends there, with a `log` warning, and a later run reads on once they are older than that.

- Jira sorts by its index. The plan was written for an answer that gives the time in Jira's database, with its milliseconds. On a public Jira Data Center 10.3.26, the `updated` of each of 216 issues in a search answer ended in `.000`, and the same issues read one by one from `/rest/api/2/issue/<id>` carried milliseconds: the time of a search answer there has whole seconds, and may be the index's. The plan does not rely on the part below a second. It compares the times as they come, and it reads issues that share one time by offset (step 4). An issue edited during the run, or shortly before it while the index had not caught up, sorts by its old time and may come with a later `updated`. Moving the next search to that time would pass over the issues between. So the plugin moves neither the next search nor `since` by an issue updated less than the index lag before `until`, the time the configuration gives Jira's index to catch up.
- The plugin writes every issue of a page, since its content is current, but for two pages. Of the page that turns to paging a window (step 4) it writes only the issues of the next point. The window is read from its start, and its pages give again the other issues of that page that lie in it, as those that share the last time of step 3 do. An issue of that page that was updated within the index lag of `until` may lie in no window of the run. The next run reads it, since it starts the index lag before `since`. The page that shows that a window changed is not written either: the window is read again from 0.
- An issue whose `updated` lies before the start of the search, as after a database restore without a reindex, moves nothing either. It is written with its page, also when that page turns to paging a window, since its place in the index is unknown. Each search starts at or after the second where the one before started. A run ends because that second never decreases and each issue moves it at most once.
- An issue of a search answer that cannot be read ([Errors and waits](#errors-and-waits)) is left out. It counts as received for the count of the search, the offsets of a window and a full page, and it gives no time. A full page that holds no time of step 3 but such an issue is read as a window of step 4, since the place of that issue in the index is unknown. When that is the first search of a run without a start, one window from 0 to the index lag before `until` is read by `startAt` until a page holds a time of step 3.
- When a search answer holds fewer comments of an issue than their count, as for an issue with more than 1,000, the plugin reads all comments of that issue from `/rest/api/2/issue/<id>/comment` by `startAt`, from 0 up to the count, and keeps each comment once, by its id. Which comments such a search answer holds, and in which order, was not measured, and the result does not depend on it. When the count changes between two pages, the plugin reads the comments again from 0, at most 3 times. When the paging ends before its offset reaches the count, at an empty page or at a count that changes a 4th time, or with fewer comments than the count, as with a server that ignores `startAt`, the plugin keeps what it read and writes a `log` warning that names the issue, the number of comments read and the last count. The number read may be the greater: a comment deleted after it was read is among them. A 404 or 403 there means the issue was deleted, or hidden from the account, since the search: the plugin keeps the comments it read, writes a `log` warning that names the issue, and goes on. An issue whose comments a run has read whole is not paged again when it comes again in that run, as an issue of a boundary second or of a window read again does, with the `updated` and the count of comments of its search answer as before: its items then hold the comments of its search answer, and an earlier page wrote the others before its cursor. Another `updated` or count pages it again.
- A page that fails ends the run after the retries below. The host keeps what came before the last cursor, and the next run continues there.

### Errors and waits

| Answer | What the plugin does |
|---|---|
| 429, or 503 with `Retry-After` | waits the seconds of `Retry-After`, or until its HTTP-date counted from the answer's `Date` (no wait for a date gone by), 10 seconds without the header, but at least 0, 1, 2, 4 and then 8 seconds at the 1st, 2nd, 3rd, 4th and each later wait, plus up to a tenth, at most 10 times. A wait longer than 10 minutes fails the run |
| another 5xx, a 408, a timeout, a failed name lookup, a reset or refused connection, a 2xx answer with a JSON content type cut short or garbled, a fault of TLS in the body of such an answer, as a record that does not decrypt or one that is no TLS, a proxy that closes the connection without an answer to `CONNECT` | tries again after 1, 2 and 4 seconds, then fails. A search of more than one issue that timed out is asked again at once for half as many issues instead, as one over 128 MiB is. The message of a refused or unreachable connection or a failed name lookup says whether the request went through the proxy that the environment names, without the proxy's address. Through the proxy, the message of a failed name lookup also says that the name that was not found may be the proxy's. The plugin tells a failed lookup by the error text of Rust's standard library on Unix, and on Windows by the socket error of the lookup that the library passes on, 11001 to 11004. A lookup that failed on Windows 11 gave 11001, `No such host is known`. The rule for these numbers is tested with errors built from them and was not run on Windows. A test also looks up a name under `invalid.`, so that the rule meets the error of the system the tests run on |
| a certificate the plugin does not trust | fails. The message of an unknown issuer says what `ca_file` must hold. A server certificate that is marked as a CA is refused as a server certificate, also when `ca_file` holds it, and the message says so. Through a proxy with an https address, either message adds that the certificate may be the proxy's and that the CA of the proxy's certificate goes in the same `ca_file`: ureq does not say whose certificate was refused |
| a 2xx answer with a JSON content type whose body is not UTF-8 | fails: the answer is not UTF-8. A UTF-8 byte order mark at the start of the body is passed over |
| any answer but a 2xx with a JSON content type | reads the first 1 MiB of its body, with a replacement character for what is not UTF-8. The page of a gateway or of a login may be of any length and in another encoding, so its status and its content type decide. A content type is a JSON one when it holds `json` in any letter case, as `application/json;charset=UTF-8`, `text/json` and `application/problem+json` do. An error answer of Jira longer than 1 MiB is cut there, so the message of its status stands without Jira's own. When the body of such an answer breaks, by a connection that closes early, a bad chunk or a wrong length, or does not end within the time of the request, the status and the headers decide all the same, with the part of the body that was read: a 429 waits its `Retry-After`, a 401 and a 403 give their messages, a 5xx is tried again as a 5xx, and a 2xx that is not JSON fails at once as a page that is not Jira's |
| an answer that is not TLS, for an `https` `base_url` or from a proxy with an https address | fails, and asks whether `base_url` is an http address. Bytes that are no TLS after the status, in the body, are a fault of the connection and tried again, as above. Through a proxy it says instead that the peer behind the proxy did not answer with TLS. When the proxy's own address is an https address, the first TLS is the proxy's, and the server behind it speaks TLS too. ureq does not tell the two apart, so the message says that the proxy or the server behind it did not answer with TLS and asks whether the proxy's address or `base_url` is an http address. With an http `base_url` through such a proxy only the proxy speaks TLS: the message names the proxy and asks about its address |
| an answer of the proxy to `CONNECT` other than 200 | tries again after a 502, 503 or 504, as after the server's. Fails after a 407 and says that the proxy wants credentials, which go in the proxy's address in the environment. Fails after any other status and says that the proxy refused the connection to the host |
| an issue of a search answer that cannot be read: half of a surrogate pair in a text that Jira cut, `fields` that are null, an `updated` that is missing or no time, an id that is no number | leaves that issue out, writes a `log` warning and goes on with the others. The warning names the issue by its key and id, or by its place in the page when neither can be read, then the member, such as `fields.description`, and the kind of fault. It holds no other value of the answer |
| `serverInfo` names the deployment type `Cloud`, in any letter case | fails before any search: Jira Cloud is not supported |
| 401 | fails: the server refused the token in `token_env`, or wants one |
| 403, 404, 400 | fails with Jira's message: no permission or a login demanded, a `base_url` without Jira's context path, a JQL error. A 404 or 403 on an issue's comments is the exception above |
| 414, 431 | fails: the request is longer than the server accepts, and `jql` is the part of it that grows |
| a redirect | fails with where it points |
| a 2xx that is not Jira's JSON, such as a login page | fails, and says that `base_url` may lead to a login page or a proxy, whatever the encoding of the page |
| a 2xx answer with a JSON content type over 128 MiB | a search that asked for more than one issue is asked again at once for half as many, rounded down, and the run asks for that many from then on, down to 1. A `log` warning names the new number. Any other request fails. The message of a search of one issue says that the answer for one issue is over the limit and that the source cannot pass the issue until `jql` excludes it, which starts the source from the beginning |

- A request ends within 120 seconds, its answer included, and one whose answer did not arrive by then says so, whether none came or one started and did not end. A wait goes in pieces of at most 60 seconds. When a request or a piece would follow another without a line between them, the plugin writes a `log` record first, so the host's no-output timeout ([`idle_timeout_minutes`](#host-processing-rules)) does not end a run that waits for the server. That needs an `idle_timeout_minutes` of 3 or more.
- No `log` record and no error message of a fetch holds the token. A message names `token_env`, and the variable it names only once that variable is found, so that a token written in `token_env` in place of the name of its variable is in no message either. The message of a variable that is not found says also when its name does not look like one, of letters, digits and `_` not starting with a digit. Where a server sends the token back, as a proxy that repeats the request's headers in a 403, the message shows `***` for it, and for a start of it of 6 characters or more that a cut left. An item is Jira's data and is written as it is.
- A message shows at most 300 characters of a text the server sent: Jira's error messages, a content type, a redirect target, a key, a time, Jira's version. It shows a space for each control character and each line or paragraph separator of that text, on stderr and in a `log` record, so that a server's text starts no line of its own in the log and sends no escape sequence to a terminal.
- No message holds the proxy's password. A message may name the proxy's host: when the certificate of a proxy with an https address is not valid for that host, the text of rustls names the host the certificate was checked for.
- The plugin keeps no cookie: Jira can refuse a valid token on a request that also carries its session cookie (JRASERVER-76340).

### Limits

- The plugin read one public Jira Data Center 10.3 anonymously, through `msgarc`: its search, paging and mapping gave 226 issues, 425 comments and 637 changes, the counts Jira gives, and a moved issue was found by its old key. On a public Jira Data Center 10.3.26, each of 500 recent issues carried its `changelog`, the 95 without a history included. Everything else, such as Bearer tokens, rate limits, restricted comments, security levels and an index that lags, was checked against Atlassian's documentation and the fake server of the tests only.
- Deleted comments and issues stay in the archive.
- A project whose key is renamed leaves no change in its issues. An issue read again afterwards gets the new key in the title of its creation item, and the old key is then in no item of that issue. This follows from Jira's data model and was not measured.
- One issue whose answer is over 128 MiB stops the source: every run fails at that issue until `jql` excludes it, and a changed `jql` starts the source from the beginning. Whether Jira sends such an answer was not measured.
- Attachments are named in the text only. The plugin declares neither `attachments` nor `discard`.
- Jira reads `{\quote}` as a `{quote}` that closes a quote, and shows `{quote}}` as text that quotes nothing. The plugin reads `{\quote}` as text and `{quote}}` as a `{quote}` before a `}`, so in such a text the lines that start with `> ` are not the ones Jira draws as a quote. Of 10,714 texts of a public Jira, 5 comments hold one of the two.
- Jira draws a `bq.` inside a list item, as in `* bq. text`, as a quote. The plugin reads the mark only at the start of a line: the item keeps `bq.` as text and gets no `> `. Of the 10,714 texts, 1 holds such an item.
- A table row without its last `|` takes the lines after it into its last cell, but not a line that starts with block markup: a list item, a heading, `bq.` or `----`. The 10,714 texts hold no such line after such a row, so what Jira does with it was not measured, and the line stays a line of its own. A pair of `{quote}` in a line that continues a row breaks the row: the quoted words stand on a line of their own and the cells after them leave their columns; none of the 10,714 texts holds one. A `{code}` or `{noformat}` block in a cell stands on lines of its own as everywhere, and the cells after it follow on the next line. In 2 of the 10,714 texts Jira drew no table where the plugin reads a row: what makes Jira take a line for a row was not measured.
- The comments beyond the search answer are paged by offset, and only a change of their count shows that the offsets moved. A deletion and an addition between two pages that leave the count as it was can put a comment between the pages: it is left out without a warning until its issue is read again.
- An answer whose body does not end is read for the 120 seconds of its request, whatever its status, and an answer that is not Jira's JSON is judged by its status only then. A server that limits the rate with such a body holds one request of a run for its 11 tries of 120 seconds, 22 minutes, besides the 10 waits it asks for, each of at most 10 minutes and a tenth: 2 hours and 12 minutes at most. A 5xx with such a body takes 4 tries of 120 seconds. A search whose answer does not arrive in time, whether none came or one did not end, is asked for half as many issues each time: from a `page_size` of 100 it takes 6 such tries, for 50, 25, 12, 6, 3 and 1 issues, before the 4 tries of one issue, 20 minutes. A `log` record precedes each try, so the host's no-output timeout does not end the run.
- A window whose issue count changes a 4th time while it is read fails the run: it is read again at most 3 times. The next run tries again. The window within the index lag of `until` is as wide as that lag, and an edit of any issue in it changes its count. It is read only where a full page holds an issue whose place in the index is unknown.
- An issue that cannot be read is left out, with a `log` warning at every run that meets it. It is read again only when it is edited into a form the plugin reads, or when the source is read with `--full` after Jira's data is repaired. A fault in a page of an issue's comments beyond the search answer, or in the `serverInfo` answer, fails the run.
- A full page of issues all edited within the index lag of `until` ends the run, with a `log` warning. With a large `index_lag_seconds`, a new source whose oldest page of issues is that recent waits that long before it reads further.
- An issue whose index entry lags its last edit by more than `index_lag_seconds` can move the next search past issues not yet read, which are then lost until they are edited again or the source is read with `--full`. How long the index of a given server lags was not measured: raise the value for a cluster under load.
- An incremental run finds an issue by its `updated` time. An issue that comes into the search result without an edit, with an `updated` time more than the index lag before the cursor, is not read until it is edited or the source is read with `--full`; a younger one is read by the next run, which starts that long before its cursor. Three common ways: the account gains a security level or a role, and issues that were hidden from it show; the definition of a saved filter that `jql` names changes, while the text of `jql`, and with it the `scope` of the cursor, stays; a function in `jql` gives another result at another time, such as `openSprints()` or `startOfMonth()`. A comment that becomes visible to the account without an edit of its issue, as one restricted to a role the account gains, waits in the same way. The run ends without a warning, since the plugin cannot see such a change. Write a `jql` without such functions, and run `msgarc run ingest --source NAME --full` after a change of the account's permissions or of a saved filter.
- A clock ahead by more than the index lag moves the cursor ahead with it: that of the node that answers `serverInfo`, any node of a Data Center cluster, or, when the answer has no `serverTime`, that of a proxy that writes `Date`. The cursor never goes back, so an issue edited before the clock is corrected, at a time the cursor has passed, is read only when it is edited again.
- When the changelog of an issue in the search answer is shorter than its `total`, the plugin writes a `log` warning that names the issue, and the missing changes are not written. The values at creation then come from the earliest change it has, or from the current value of a field none of them changed.
- The host replaces a stored item only when its title, text, recipients or folder change, and then it replaces the whole item. So `extra`, `sender` and `ts` keep the values of the first ingest only while those four stay the same: a security level added to an issue later, or a restriction added to a comment later, reaches an item stored before only when one of those four changes on that item.
- The item count that `msgarc run` and `msgarc status` show for a run is the number of items the host received, not the number it stored. Each run reads again the issues edited within the index lag before its cursor, so a run within that time after an edit shows the items of the edited issues again and stores none of them.
- An issue that leaves a window and another that enters it between two pages of one read keep the count the same and are not seen. Only an issue whose index catches up with an edit at a time inside that window can enter it. That time lies within the index lag before `until`, a stretch that the next run reads again, or earlier, after a lag of more than `index_lag_seconds`, the limit above.

## Remote execution (SSH)

When the daemon and the source are on different machines, `ssh` is used as the plugin command. An example is a setup where the daemon runs on a Linux server and the messenger export files are on a Win11 PC. A plugin receives the request on stdin and emits records on stdout, so the protocol passes through an SSH connection unchanged. The host runs `ssh` exactly like any other plugin.

```toml
[[source]]
name      = "work-chat"
plugin    = "ssh"
args      = ["-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ServerAliveInterval=30", "win11-pc", 'C:\Tools\msgarc\msgarc-plugin-jsonl.exe']
state_dir = 'C:\Tools\msgarc\state\work-chat'   # a folder on the remote host

[source.config]
path = '\\nas\exports\chat'                     # resolved on the remote host
```

- When `state_dir` is written in the configuration, the host puts that value into the request as is and does not create the folder. The folder is on the remote machine and the plugin creates it.
- Environment variables set by the host do not cross SSH. A remote plugin must set the stdout encoding to UTF-8 in code.
- The variables that the source lists in `secrets` do cross: the host reads them from its own environment and sends their values in the request, so a password or a token is set only where the daemon runs. A remote plugin of a release before secrets were sent ignores the field and reads its environment: update the plugin on the remote machine together with the host before moving a variable from `env` to `secrets`.
- Authentication uses SSH keys. `BatchMode=yes` makes `ssh` fail instead of asking for a password. Without this option it hangs at the password prompt until the no-output timeout.
- If the remote machine is off or the connection drops, `ssh` exits with a non-zero code. The host records only the ingest of that source as failed. The items received up to the last commit remain, and the next run continues from that cursor.
- On timeout or daemon shutdown, the host terminates the local `ssh` process. The remote plugin must exit by itself when a write to stdout fails or stdin ends. The Windows OpenSSH server does not end a remote process that does neither: such a process was still alive 34 seconds after the connection ended.
- Only zero versus non-zero is reliable in the exit code of a remote plugin. With PowerShell as the remote default shell, every non-zero code arrives as 1.
- The remote command is interpreted by the shell of the remote machine. Quote paths that contain spaces by the rules of that shell.
- Message bodies cross between the machines over the SSH connection. Both machines are ones the user wrote in the configuration, so this conforms to NFR2.
- To use the key for this purpose only, pin the command that the key may run in `authorized_keys` on the remote machine.

Three things were measured in [Phase 0](phase0-results.md#6-plugin-execution-over-ssh) against OpenSSH for Windows 9.5. With `-T`, stdin and stdout pass byte for byte, with PowerShell and with `cmd.exe` as the default shell. The remote process is not cleaned up by the server; it ends only through the rule above. Command pinning with `command="...",restrict` in `authorized_keys` works: the pinned command runs whatever the client asks for, and pty and port forwarding requests are refused.

The opposite direction is covered in [Transports](mcp.md#transports-c5-ic2). For an MCP client on Win11 to use a daemon on Linux, it runs `ssh <host> msgarc mcp`, or the HTTP bind address is opened.

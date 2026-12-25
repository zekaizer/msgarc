# msgarc plugin protocol, version 2

A source plugin turns one source, such as the export files of a messenger, into records that msgarc stores and indexes. This document is the whole contract between a plugin and the msgarc host. `msgarc plugin protocol` prints it.

## A plugin is an executable

- The host starts the plugin once for every call and passes the arguments from the configuration (`plugin` and `args` of the `[[source]]` table).
- The host writes one request line to the plugin's stdin and closes stdin. `annotate` and `read` have more input after the request line: the stored items, and the refs of the texts asked for.
- The plugin writes its answer to stdout, one JSON value per line, and exits with code 0.
- Diagnostics go to stderr or into `log` records. The host appends both to `<data folder>/logs/plugin-<source name>.log`.
- A plugin holds no state between calls that the host needs. The host keeps the ingest position (the cursor) and hands it back with the next request.

There are two calls that every plugin answers: `describe` asks who the plugin is, and `fetch` asks for the records. A plugin that keeps the originals of attachments also answers `attachment`, and one that owns them answers `discard`. A plugin that gives stored items their category again answers `annotate`. A plugin that can read a text again answers `read`, which a cold source needs.

## Lines

- Every line is UTF-8 and holds one JSON object. Lines end with LF or CRLF.
- A line is at most 8 MB (8,388,608 bytes), not counting its line ending.
- The host ignores fields it does not know. A record `type` it does not know fails the run.
- stdout carries records only. Anything else on stdout fails the run.
- Write stdout as UTF-8 explicitly. Do not rely on the default of the runtime: Python on Windows writes the system code page unless told otherwise. The host sets `PYTHONUTF8=1` for a plugin that it runs locally, but not for one that it reaches through `ssh`.

## The request

```json
{"protocol": 2, "op": "fetch", "source": "chat-main", "cursor": null, "state_dir": "/home/me/.local/share/msgarc/plugin-state/chat-main", "config": {"path": "/home/me/exports/chat"}}
```

| Field | Meaning |
|---|---|
| `protocol` | `2` for this version. A plugin answers `describe` whatever number it holds; see [Versions](#versions) |
| `op` | `describe`, `fetch`, for a plugin with the capability `attachments` also `attachment`, for one with `discard` also `discard`, for one with `annotate` also `annotate`, and for one with `read` also `read` |
| `source` | The name of the source in the configuration |
| `cursor` | The `value` of the last cursor the host committed for this source, unchanged. `null` on the first run and on a full re-ingest |
| `state_dir` | A folder for this source alone. See [State](#state) |
| `config` | The `[source.config]` table of the configuration, converted to JSON. The host does not interpret it |
| `ref` | Only with `attachment`: the `ref` of the attachment whose original is asked for |
| `hashes` | Only with `discard`: the hashes of the `owned` originals to delete |
| `secrets` | With every op but `describe`, when the `secrets` list of the source names variables: an object of each name and the value the host read from its own environment, such as `{"MSGARC_IMAP_PASSWORD": "app-password"}`. `fetch` has every listed name: the host does not start it when one is not set or its value is not UTF-8. `annotate` follows a `fetch` of the same run and has them too. `attachment`, `discard` and `read` have the names that the host can read, set and UTF-8, and may have none. Absent when there are none. See [Environment](#environment) |

## The answer to `describe`

One line.

```json
{"protocol": 2, "name": "jsonl", "kind": "chat", "restrictions": ["corp"], "capabilities": {"incremental": true, "deletes": false}}
```

| Field | Required | Meaning |
|---|---|---|
| `protocol` | yes | The number the plugin speaks, `2` for this version, whatever number the request holds. The host refuses any other number |
| `name` | yes | The name of the plugin. It must not be empty |
| `kind` | yes | The kind of source, such as `chat` or `email`. It must not be empty |
| `restrictions` | no | Restrictions that every item of the source carries. Default `[]` |
| `capabilities.incremental` | no | Whether `fetch` honors the cursor. Default `false` |
| `capabilities.deletes` | no | Whether the plugin emits `delete` records. Default `false` |
| `capabilities.attachments` | no | Whether the plugin answers `attachment`. Default `false` |
| `capabilities.discard` | no | Whether the plugin answers `discard`. Default `false` |
| `capabilities.annotate` | no | Whether the plugin answers `annotate`. Default `false` |
| `capabilities.read` | no | Whether the plugin answers `read` and gives every `item` a `ref`. Default `false` |
| `annotator` | no | A text that names the rules by which the plugin gives items their category and their containers aliases. Change it whenever the same item may get another category or other aliases; see [Categories](#categories) |

The host records `name` and `kind` when it first sees the source. If a later `describe` answers another `name` or `kind` for the same source, the host refuses the ingest, so that a cursor written by one plugin is never handed to another. To change the plugin of a source, give the source a new name.

## The answer to `fetch`

One record per line, in any number, with `done` as the last line.

| `type` | Fields | Meaning |
|---|---|---|
| `item` | see below | One message, mail or other item |
| `delete` | `id` | The item with this `id` was deleted at the source |
| `cursor` | `value` | The ingest position up to this line. `value` is any JSON value |
| `log` | `level`, `msg` | A diagnostic line for the log file. The host counts the records of a `fetch` whose `level` is `warn` and shows the count with the result of the run |
| `done` | | The answer is complete |

The fields of `item`:

| Field | Required | Format | Meaning |
|---|---|---|---|
| `id` | yes | string, not empty | Identifies the item within the source. The same item always has the same `id` |
| `container.id` | yes | string, not empty | The chat room or mail thread |
| `container.name` | no | string | Its display name |
| `container.aliases` | no | array of strings, none empty | Other ids of the same container: the host makes one container of those that share an id or an alias. See [Aliases merge containers](#what-the-host-does-with-the-records) |
| `sender.id` | no | string | |
| `sender.name` | yes | string | |
| `ts` | yes | RFC 3339 with an offset | When the item was sent, such as `2026-11-27T19:35:00+09:00` |
| `seq` | no | integer greater than -2^63 | The order among items of one container with the same `ts`. Set it when the source has only minute resolution |
| `text` | yes | string | The body. It may be empty, for an item that is only an attachment |
| `title` | no | string | A mail subject |
| `reply_to` | no | string | The `id` of the item this one answers |
| `attachments` | no | array of objects | The files of the item; see [Attachments](#attachments) |
| `recipients` | no | array of `{role, name, address}` | The people a mail went to. `role` is `to` or `cc`; at least one of `name` and `address` is present |
| `folder` | no | string | The mail folder the item was read from, such as `Sent` or `Inbox/Projects` |
| `extra` | no | object | Anything else. The host stores it unchanged |
| `restrictions` | no | array of strings | Restrictions of this item, added to those of the source |
| `category` | no | string | What the item is, as `class/name`; see [Categories](#categories). Absent: a message between people |
| `edited_ts` | no | RFC 3339 with an offset | When the item was last edited, where the source records it |
| `reactions` | no | array of objects | Every reaction the item has at the source; see [Reactions](#reactions). Absent: not known |

A restriction name is made of 1 to 32 lowercase ASCII letters, digits, `-` and `_`, in `describe` and in an `item` alike.

```json
{"type": "item", "id": "r1:8812", "container": {"id": "r1", "name": "가족방"}, "sender": {"name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": "주간회의 자료 공유합니다"}
{"type": "cursor", "value": {"last_id": 8812}}
{"type": "done"}
```

## Reading a text again

The host keeps no text of a source that the user configured as cold (`cold = true`). It keeps the `ref` of each item and asks for the text when a query needs it.

- `ref` in an `item` is what the plugin needs to find the text again: a string of 1 to 2,000 characters. The host stores it and hands it back unchanged, and ignores it for a source that is not cold.
- Where the same item is in several places, write it once for each, with another `ref`. The host keeps them and tries another one when a text cannot be read.

### The answer to `read`

After the request line the host writes one line with a `ref`, waits for its answer, and goes on with the next. It closes stdin when it needs no more.

```json
{"ref": "9f2c:2097188"}
```

Answer each line with one line that names the `ref` it answers, and flush it at once:

```json
{"type": "text", "text": "주간회의 자료 공유합니다", "ref": "9f2c:2097188"}
{"type": "error", "code": "unavailable", "msg": "the file cannot be read now", "ref": "9f2c:2097188"}
```

| `type` | Fields | Meaning |
|---|---|---|
| `text` | `text`, `ref` | What `fetch` would write as the `text` of the item now |
| `error` | `code`, `msg`, `ref` | The text cannot be read: `gone` when it no longer exists, `unavailable` when it cannot be reached now. `msg` names no file and quotes no content |

- `ref` is the `ref` of the line answered, unchanged. The host compares it: at an answer for another `ref`, such as a second line written for one `ref`, it ends the plugin and treats that text and the texts still missing as unavailable.
- An answer without `ref`, as a plugin of an earlier release writes, is taken for the `ref` the host wrote last.

Exit with code 0 when stdin ends. The host ends a plugin that takes longer than a few seconds, and treats the texts still missing as unavailable.

## Reactions

A reaction is a mark that someone set on an item, such as a "like" or an "OK". `reactions` states all of them, as the source shows them now:

| Field | Required | Format | Meaning |
|---|---|---|---|
| `key` | yes | string of 1 to 128 characters | The reaction as the source names it, such as `like` or `👍` |
| `sender.id` | no | string | Who reacted |
| `sender.name` | no | string | Their display name. At least one of `id` and `name` is present |
| `ts` | no | RFC 3339 with an offset | When they reacted. Leave it out when the source does not say |

```json
{"type": "item", "id": "r1:8813", "container": {"id": "r1"}, "sender": {"name": "홍길동"}, "ts": "2026-11-27T19:36:00+09:00", "text": "내일 10시 괜찮을까요?", "reactions": [{"key": "ok", "sender": {"id": "u7", "name": "김서연"}}]}
```

- Write `reactions` whenever you know the reactions of the item, and `[]` when it has none. Leave the field out when you do not know them, such as when the source answered without them: the stored ones then stay.
- A reaction is one person's mark with one key: `sender.id`, else `sender.name`, tells the people apart. The same person with the same key twice counts once.
- The host keeps, for each reaction without `ts`, when it first stored it, and shows that as the time before which the reaction was made. Do not write that time, or any other time the source did not give, as `ts`.
- A reaction that `reactions` no longer states is gone: the host deletes it.
- Write the reactions in the order the source shows them. The host orders reactions by their `ts`, and those without one, which a run stores together, in the order of the record.

## Attachments

An attachment is described in its item; its bytes are never part of a `fetch` answer.

| Field | Required | Format | Meaning |
|---|---|---|---|
| `name` | yes | string | The file name |
| `mime` | no | string | The media type, such as `application/pdf` |
| `size` | no | integer, at most 9,223,372,036,854,775,807 (2^63 − 1) | The number of bytes of the original |
| `stored` | no | `owned` or `referenced` | Who holds the original. Absent: no original is kept, and the fields below are ignored |
| `ref` | with `stored` | string, at most 2,000 characters | What the plugin needs to read the original again. The host stores it and hands it back unchanged |
| `hash` | with `owned` | 64 lowercase hex digits | BLAKE3 of the original |
| `inline` | no | boolean | The file is shown inside the body, such as a logo in a signature. Default `false` |
| `content_id` | no | string | The `Content-ID` a mail body refers to |

- `owned`: the plugin keeps a copy of its own, in `state_dir`, one copy per `hash` however many items carry it. `referenced`: the original is in a file of the user's, such as an export folder or a PST archive, which the plugin reads and never changes. A `hash` on a `referenced` attachment is optional; with one, the host can tell that the file changed.
- Write an item only after its `owned` originals are stored. Put an original in place whole: write it under another name and rename it, so that a reader never sees half a file.
- Keep reading every `ref` you ever wrote. When its format changes, tell the old form from the new one by the text itself.

### The answer to `attachment`

The host sends `attachment` with one `ref` when the user asks for an original. The answer is the bytes in order, then `done`:

```json
{"type": "data", "base64": "JVBERi0xLjcK"}
{"type": "done"}
```

| `type` | Fields | Meaning |
|---|---|---|
| `data` | `base64` | The next bytes, in standard base64 with padding. Send a file as lines of about 64 KB of base64: the host holds a few lines in memory at a time, whatever the size of the file. A line may not exceed the 8 MB limit |
| `error` | `code`, `msg` | The original cannot be handed out, and the answer ends here, without `done`. `code` is `gone` when it no longer exists and `unavailable` when it cannot be reached now |
| `done` | | The original is complete |

After `error`, exit with code 0: it is an answer, not a failure of the plugin. The host compares the size and, where it has one, the `hash` of what it received with the item, and hands out nothing that differs.

### The answer to `discard`

The user can remove items and attachments from the archive. The host then sends `discard` with the hashes of the `owned` originals that no remaining attachment of the source needs. Delete each copy and answer with one line:

```json
{"bytes": 1048576}
```

`bytes` is what was freed. An original that is no longer there counts as 0 and is not an error: the host may send a hash again after an interruption. Never delete a file that a `referenced` attachment points to; the host does not send those.

A removal is permanent, and a plugin does not have to remember it. If a later `fetch` reads the same mail again, store the original and describe the attachment as before: the host knows that it was removed and sends `discard` once more.

## Categories

A category says what an item is, where it is not a message that a person wrote to people. It is written `class/name`.

| Class | Meaning | What the host does |
|---|---|---|
| `noise` | What nobody looks up again: unwanted mail, and notices whose content lives in another system | Search leaves it out unless the request names it, and it is not embedded |
| `auto` | What a machine sent and is a record all the same: a review, a ticket, an invitation | Search includes it; a request can leave it out or ask for it alone |

- The classes are the host's. A class it does not know fails the run.
- The name is yours: at most 32 lowercase ASCII letters, digits, `-` and `_`. Use these names where they fit, so that sources agree: `noise/spam`, `noise/bounce`, `noise/autoreply`, `noise/bulk`, `noise/ci`, `noise/alert`, `noise/system`, `auto/gerrit`, `auto/ticket`, `auto/calendar`, `auto/bot`.
- An item has one category or none.
- **Derive the category from the item record alone**: from the fields you write in that `item`, `extra` included but `reactions` and `edited_ts` left out, and from the configuration. Never use anything else you saw at the source. Only then can a stored item get its category again when your rules change. A signal you may need later belongs in `extra`.
- The category you write replaces the stored one, also when you write none, and also when the content of the item did not change.

### The answer to `annotate`

The host sends `annotate` to give stored items their category again, and their containers the aliases your rules now state: when `annotator` in your `describe` answer differs from the one it has for the source, and when the user asks for it. After the request line it writes stored items, one `item` line each, and closes stdin. Answer every item with one line, in the order they came, then `done`:

```json
{"type": "category", "id": "m:1", "category": "auto/gerrit"}
{"type": "category", "id": "m:2", "aliases": ["m:2", "m:1"]}
{"type": "done"}
```

| `type` | Fields | Meaning |
|---|---|---|
| `category` | `id`, `category`, `aliases` | The category of the item `id`; without `category`: none. `aliases`, where the line has it, are added to the container the item is in, as those of an `item` record are |
| `done` | | Every item was answered |

- An `item` line holds what the host stored of your record, without `reactions` and `edited_ts`: `ts` is in UTC whatever offset you wrote, and an item the user removed is not sent.
- The host starts the plugin several times, with some of the items each time. Read stdin to its end.
- Answer what `fetch` would write as the `category` of the same record. Do not connect to the source.
- The `container.id` of an `item` line is the id of the container the item is in now, which is another one after a merge. Answer the aliases that the record itself tells, such as those in `extra`; fewer than `fetch` wrote take nothing away.

## What the host does with the records

**Commits.** The host stores records in transactions:

- At a `cursor` record, it commits the items and deletes received so far together with the cursor.
- When the plugin wrote `done`, closed stdout and exited with code 0, it commits what came after the last cursor and keeps the last cursor.
- On any failure it discards what came after the last commit. What was committed stays.

A run fails on a line that breaks the rules above, a record the host cannot accept (an `item` without a required field, a `ts` or an `edited_ts` without an offset, a reaction without a key, with a key of more than 128 characters, or with neither a sender id nor a sender name, a restriction name with other characters or more than 32 of them, a category of an unknown class, an empty alias), an exit code other than 0, a missing `done`, a line after `done`, and on no output for the configured `idle_timeout_minutes` (default 10). When a run fails while the plugin is still running, the host ends the plugin together with the processes it started.

**The cursor rule.** Before writing cursor C, write every item that a run started from C would not write. Then a run that dies at any line and starts again from the stored cursor loses nothing. Items committed after the last cursor arrive again in the next run; the host recognizes them, so nothing is stored twice. To avoid sending them again, write a cursor right before `done`.

**The same `id` again.** An item whose `id` the source already has replaces the stored item when its title, text, recipients or folder changed. Otherwise the stored item stays as it is; only new restrictions are added and the category is replaced. In both cases `reactions`, where the record has it, replaces the stored reactions, and `edited_ts`, where the record has it, replaces the stored one. Sending everything again is therefore safe, only slower.

**Aliases merge containers.** The host keeps every `container.id` and every alias that names a container. An item whose `container.id` and `aliases` name no stored container starts one, with that `container.id`. Where they name one, the item joins it. Where they name several, those become one: the container stored first stays, and the ids and aliases of the others name it from then on. The order in which the items arrive does not change which items end up together. State as an alias only what the item says of its container by an identifier, such as the ids of the mails that a mail answers: a merge is not undone, also when a later record states fewer aliases. An item whose content did not change still adds its aliases.

**Restrictions are only added.** A restriction that a plugin stops declaring stays on the items that had it, until the user runs `msgarc run ingest --source NAME --reset-restrictions`. A plugin cannot make hidden items visible by dropping a restriction.

**Deletes.** The host deletes only the items that a `delete` record names. An item that a later run no longer writes stays in the archive. A deleted item that arrives again as an `item` comes back.

**Full re-ingest.** `msgarc run ingest --source NAME --full` sends `cursor: null` once. The plugin writes everything from the beginning; the first cursor of that run replaces the stored one.

## State

`state_dir` is a folder for this source alone, for refreshed tokens and caches.

- By default it is `<data folder>/plugin-state/<source name>`. The host creates it and starts the plugin in it.
- If the configuration names `state_dir`, the host passes that text unchanged and creates nothing, because the folder may be on another machine. The plugin then starts in the data folder.
- Keep the ingest position in the cursor, never in `state_dir`. The host cannot commit a file together with the items, so a position kept in a file is lost or wrong after a crash. A plugin must be able to continue from the cursor alone, even with an empty `state_dir`.

## Environment

The host starts the plugin with a short list of environment variables: the search path, the home and temporary folders, the locale, what the platform needs to start a process, and `PYTHONUTF8=1`. Further variables are passed only when the `env` list of the source names them.

Do not put passwords or tokens in `[source.config]`, which is a plain text file. Let the configuration name the variable that holds one, and have the user list that variable in the `secrets` list of the source. The host then sends its value in the `secrets` field of the request and not in the environment. Look a secret up in this order: in `secrets` under its exact name, in `secrets` under a name that differs in letter case only, as `imap_pass` for `IMAP_PASS`, and in the environment. The host refuses two names in `secrets` that differ in letter case only, so the second step finds one at most. A host of an earlier release sends no `secrets`, and its users pass the variable through `env`. Never write a value to stdout, stderr or a `log` record, also not in an error message about it. The credential store of the operating system is another place to read a secret from.

```python
secrets = request.get("secrets", {})
if name not in secrets:
    name = next((key for key in secrets if key.upper() == name.upper()), name)
password = secrets[name] if name in secrets else os.environ[name]
```

## Writing a plugin

- Write a cursor after the items it covers. In a large first ingest, write one about every 1,000 items.
- If the source has no identifiers, build `id` the same way on every run, for example from a hash of container, time, sender and text, plus a number that tells identical items apart.
- Items of one container with the same `ts` form a batch. If `id` or `seq` counts within a batch, never write a cursor inside a batch, and restart from the beginning of a batch. Otherwise a restart counts from 0 again and gives two different messages the same `id`.
- Put into the cursor what it points at, such as a file name and a hash of the file's first bytes. If that target changed, start from the beginning.
- If items arrive late or are edited later, write an overlapping recent range on every run.
- A source that cannot continue from a position may write everything on every run.
- When you change the format of the cursor value, keep reading the old format. If you cannot, exit with an error that tells the user to run a full re-ingest.
- If a write to stdout fails, exit at once. The host has given up on the run; for a plugin started through `ssh`, this is the only sign of it.

## Running on another machine

A plugin can run on another machine when the configured `plugin` is `ssh` and `args` hold the ssh options, the host and the remote command. The protocol does not change. Use `ssh -T`: a terminal alters the bytes. Environment variables set by the host do not reach the remote plugin, so it must set its own output encoding. The values of `secrets` do reach it, inside the request line. `--full` and `--reset-restrictions` work the same way.

## Versions

Version 2 names the restrictions of a source and of an item `restrictions`; version 1 called them `labels`. The host refuses a plugin that answers `1`, and any line that carries a field `labels`: ignored, it would show the items it hides.

A change that an existing plugin cannot satisfy gets a new protocol number. So does a new value of a closed set, which a reader of the earlier number refuses: the `role` of a recipient, `stored` of an attachment, the `code` of an `error`, and the `type` of a line. New optional fields do not: the host ignores fields it does not know, and a plugin should do the same with the request.

Answer `describe` whatever number the request holds, with the number the plugin speaks, so that a later host can learn the plugin's number before it sends other ops; it then sends that number. Refuse every other op of a number the plugin does not speak. A later number keeps the request of `describe` readable for a plugin of this one: it may add fields to it, and keeps those of [The request](#the-request) as they are.

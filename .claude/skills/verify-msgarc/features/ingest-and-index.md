# Ingest and index

`msgarc run` asks the daemon to run the plugins of the configured sources, store their items, and index them for keyword search, and reports what each source delivered.

## Sub-features

- `run-all` runs every stage for every source and waits for the report.
- `run-source` runs one source only.
- `run-unknown` refuses a source name that the configuration does not have.
- `run-idempotent` stores nothing twice when the same input is ingested again.
- `status-last` shows the last run of each stage and source.

## How to get to it (user POV)

- Run `msgarc run --wait` in a terminal, or `msgarc run` to queue the job and return.
- Run `msgarc run ingest --source NAME --wait` for one source.
- Run `msgarc status` to see the last runs.

## Driving it with verify.sh

Preconditions:

- The baseline instance; `up` already ran the first ingest (see `target/verify-msgarc/$RUN/up.txt`).

- **Run again.** Run `$V cli "$RUN" ingest-run-all -- run --wait`. Exit 0; stdout has `ingest chat-main: 0 items`, `ingest work-mail: 0 items` and `index: 0 items`: the cursor says nothing is new.
- **Run from the beginning.** Run `$V cli "$RUN" ingest-run-full -- run ingest --full --wait`. Exit 0; stdout has `ingest chat-main: 7 items` and `ingest work-mail: 1 items`.
- **Nothing stored twice.** Run `python3 -I -c 'import sqlite3,sys; print(sqlite3.connect("file:"+sys.argv[1]+"?mode=ro", uri=True).execute("SELECT count(*) FROM items").fetchone()[0])' "/tmp/msgarc-verify-$RUN/data/archive.db"`. It prints `8`.
- **One source.** Run `$V cli "$RUN" ingest-run-source -- run ingest --source work-mail --wait`. Exit 0; stdout names `work-mail` only.
- **Unknown source.** Run `$V cli "$RUN" ingest-run-unknown -- run --source nope --wait`. Exit 1; stderr says `there is no source named "nope"`.
- **Last runs.** Run `$V cli "$RUN" ingest-status -- status`. Exit 0; `last:` lines show `ingest chat-main ok (cli)`, `ingest work-mail ok (cli)` and `index ok (cli)`.

## Gotchas

- `msgarc run` without `--wait` prints `queued` and returns before the work. Use `--wait` for proof.
- `--full` re-reads the input but stores no duplicates; the item count is the proof, not the `items` line of the report.
- `--reset-labels` changes what scopes see and writes an audit line; do not use it in this feature, or run [Scopes, tokens and the audit log](./scopes-tokens-audit.md) on a new instance afterwards.

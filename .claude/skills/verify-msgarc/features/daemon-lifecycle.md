# Daemon lifecycle

The user starts one daemon per account, asks it for its state, and stops it; commands that need a daemon say so with exit code 3 when none runs. This recipe stops the instance, so run it last.

## Sub-features

- `status` shows the pid, the MCP address, the running job and the last runs; with `[embed]`, an `embed:` line after the pid (see [Semantic search](./semantic-search.md)).
- `start-again` answers that a daemon already runs.
- `stop` stops the daemon at its last commit.
- `no-daemon` makes `status`, `run`, `stop` and `search` exit with 3 and say so.

## How to get to it (user POV)

- Run `msgarc status`, `msgarc start`, `msgarc stop` in a terminal.
- Run any command that needs the daemon after it stopped.

## Driving it with verify.sh

Preconditions:

- The baseline instance. Nothing else will be driven on it afterwards.

- **Status.** Run `$V cli "$RUN" life-status -- status`. Exit 0; lines `daemon: running, pid <DAEMON_PID of run.env>`, `mcp: http://127.0.0.1:<port>/mcp`, `running: nothing`, and `last:` lines.
- **Start again.** Run `$V cli "$RUN" life-start-again -- start`. Exit 0; `the daemon is already running`.
- **Stop.** Run `$V cli "$RUN" life-stop -- stop`. Exit 0; `daemon stopped`. Then `kill -0 <DAEMON_PID>` fails within a few seconds.
- **No daemon.** Run `$V cli "$RUN" life-no-daemon-status -- status`, `$V cli "$RUN" life-no-daemon-search -- search 회의`, `$V cli "$RUN" life-no-daemon-run -- run --wait` and `$V cli "$RUN" life-no-daemon-stop -- stop`. All four exit 3 with empty stdout; stderr is `the daemon is not running (/tmp/msgarc-verify-$RUN/c.sock); start it with \`msgarc start\``, with no `error:` prefix.
- **Clean stop in the log.** Run `$V logs "$RUN"`; the last two lines of `daemon.log` are `<time> stop requested` and `<time> daemon stopped`.
- **Cleanup.** Run `$V down "$RUN"`.

## Gotchas

- After `stop`, `doctor` fails by design. Do not restart the daemon with `msgarc start` on this instance: the new pid differs from `DAEMON_PID`, and `doctor` and `down` judge the instance by that pid. Start a new instance with `up` instead.
- `msgarc start` waits up to 30 seconds for the daemon to answer and normally returns within a second. A slow start is a finding, not something to wait out.

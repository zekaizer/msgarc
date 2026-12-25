# Test process

What to test for each requirement is in [../design/testing.md](../design/testing.md). This file covers when to run which tests.

## While developing

The default is to run only the tests of what changed, to keep the loop fast.

```bash
cargo test -p <crate> <name-filter>
```

- Report which scope was run.
- Widen the scope, up to the full suite, when the change calls for it: unclear impact, shared code, a contract that crosses crates.

## Before `main` is pushed

The full suite must pass before `main` reaches the remote.

```bash
cargo test --workspace
```

`.githooks/pre-push` enforces this. When the push updates `refs/heads/main`, it requires that the working tree is a clean checkout of exactly the commit being pushed, with no modified and no untracked files, then runs `cargo fmt --all --check` and `cargo test --workspace --locked` and aborts the push on failure. Feature branches are pushed without the full run.

The hook only covers pushes from a clone that has `core.hooksPath` set (see [public-repo.md](public-repo.md#setup-once-per-clone)). A merge performed on the remote does not pass through it.

## On GitHub

`.github/workflows/ci.yml` runs on every push to `main` and on every pull request, on Linux and on Windows: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` and `cargo test --workspace --locked`, all with the dev profile. It also covers what the local hook cannot: a merge or an edit made on GitHub.

## Where tests go

- `crates/msgarc-core`: unit and integration tests with fakes injected through traits (clock, embedder, plugin). They spawn no process.
- `crates/msgarc-cli/tests/`: tests that need a real plugin process or the real binary. Cargo sets `CARGO_BIN_EXE_msgarc` and `CARGO_BIN_EXE_msgarc-plugin-jsonl` only for this package.
- `crates/msgarc-plugin-mail/tests/`: the mail plugins as processes, against fake IMAP and POP3 servers of the test and PST files it writes.
- `crates/msgarc-plugin-teams/tests/`: the Teams plugin as a process, on the committed cache that Edge wrote (`tests/golden/`) and on copies a test breaks. The unit tests of its format readers read the same cache and the V8 values that Node wrote.
- `crates/msgarc-plugin-jira/tests/`: the Jira plugin as a process, against a fake Jira server of the test. The unit tests of its paging run against an in-memory model of Jira.
- Order is RED then GREEN. A RED test must build and fail on an assertion; add a stub first if the call target does not exist yet.

## Tests do not depend on timing

A test whose outcome depends on how fast something runs passes on one machine and fails on another, or under load. The suite has been bitten by each of these: a plugin that had not written its first line yet, a file read before it was written, a short-lived state that polling missed.

- Let the steps order themselves. A fake peer accepts, reads and closes; a plugin waits for a file the test creates (`hold_until` of `msgarc-plugin-jsonl`); a file is renamed into place once it is whole.
- Move the clock instead of waiting for it. Schedule behavior is tested in `msgarc-core` with a clock the test sets, which wakes the scheduler.
- Observe ends, not starts. A `job_runs` row appears when a job starts; wait for its status. A scheduled job ends later still, when the runner saves `schedule_state` after the status of its runs: wait for that before reading it.
- When the test can only observe the result, poll for it with a deadline of a minute, never sleep for a fixed time.
- A timeout is the one thing a test may wait for, when the timeout itself is under test. Give it a margin far from both the time a step takes and the time the step is held.

---
status: accepted
date: 2026-11-28
---

# Run source plugins as separate executables that exchange JSON Lines over stdin and stdout

## Context and Problem Statement

msgarc ingests from sources it does not know in advance: messenger exports, later mail. A new source kind must be addable without rebuilding the host (R21), and a plugin that fails or emits broken output must not damage what is already stored (R22). The contract between the host and a plugin is external, because plugins change on their own schedule and may be written in another language. Which form does a plugin take, and what does it exchange with the host?

## Decision Drivers

- The host is not rebuilt when a source is added (R21).
- A plugin failure leaves stored items unchanged and is recorded (R22).
- An interrupted ingest completes on rerun without loss or duplication (R10).
- A plugin can be written in any language. An export script is typically Python.
- A plugin can run on a machine other than the host's.
- The database stays readable with the stock `sqlite3` (R9), so nothing may require a loaded extension.

## Considered Options

- A separate executable that exchanges JSON Lines over stdin and stdout
- A Rust dynamic library loaded by the host
- A WebAssembly module run by the host

## Decision Outcome

Chosen option: "A separate executable that exchanges JSON Lines over stdin and stdout", because it is the only option that meets all drivers. A crash stays in the child process. Any language can write lines to stdout. `ssh` carries the same byte stream to another machine without a second protocol.

The contract is protocol version 1, specified in [crates/msgarc-protocol/PROTOCOL.md](../../crates/msgarc-protocol/PROTOCOL.md), which `msgarc plugin protocol` prints:

- The host starts the plugin once per call, writes one request line (`describe` or `fetch`) to stdin and closes it.
- The plugin answers `describe` with one line that holds the protocol version, plugin name, source kind, labels and capabilities.
- The plugin answers `fetch` with one record per line: `item`, `delete`, `cursor`, `log`, and `done` as the last line.
- The host commits the items received so far together with each `cursor` record, and the remaining items when the plugin ends normally after `done`. On failure the host discards everything after the last commit.
- Lines are UTF-8, at most 8 MB, and end with LF or CRLF. The host ignores unknown fields and fails the run on an unknown record type.

### Consequences

- Good, because the plugin holds no state between runs. The host stores the cursor and hands it back, so a run can restart from every `cursor` record.
- Good, because the host validates every record before it reaches the database, and values enter SQL only as bound parameters.
- Good, because running a plugin on another machine only takes `ssh` as the plugin command.
- Bad, because every ingest starts a process and parses JSON. Ingest is a nightly batch, so this is not on a latency path.
- Bad, because no sandbox confines a plugin, which runs with the user's rights. It is code the user chose, and it has to read the source files.
- Bad, because stdout carries only records. A plugin that prints diagnostics there breaks the run; diagnostics go to stderr or to `log` records.
- A change that an existing plugin cannot satisfy takes a new protocol number ([versioning](../dev/versioning.md#versions-that-move-on-their-own)).

### Confirmation

- The `msgarc-protocol` crate defines the types of the contract. The host and the reference plugin `msgarc-plugin-jsonl` both use it.
- The tests named "Plugin format", "Cursor", "R22" and "R10" in [docs/design/testing.md](../design/testing.md) run a real plugin process against the host.
- [Phase 0](../design/phase0-results.md) measured byte-exact transfer through `ssh` and the behavior of a Python plugin on Windows.

## Pros and Cons of the Options

### A Rust dynamic library loaded by the host

- Good, because there is no process start and no serialization.
- Bad, because Rust has no stable ABI, so a plugin must use the same compiler version as the host.
- Bad, because a crash or a memory error in the plugin takes the host down, which conflicts with R22.
- Bad, because it restricts plugins to Rust or to a C interface that would have to be designed.

### A WebAssembly module run by the host

- Good, because the plugin is confined by default.
- Bad, because file and network access need host functions that would have to be designed and kept stable, which is a larger contract than the one it replaces.
- Bad, because an existing export script cannot run unchanged.

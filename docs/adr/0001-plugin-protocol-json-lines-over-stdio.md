---
status: accepted
date: 2026-11-28
---

# Run source plugins as separate executables that speak JSON Lines over stdin and stdout

## Context and Problem Statement

msgarc ingests from sources it does not know in advance: messenger exports, later mail. A new source kind must be addable without rebuilding the host (R21), and a plugin that fails or emits broken output must not damage what is already stored (R22). The contract between the host and a plugin is external: plugins are written and updated separately from the host, possibly in another language. Which form does a plugin take, and what does it exchange with the host?

## Decision Drivers

- The host is not rebuilt when a source is added (R21).
- A plugin failure leaves stored items unchanged and is recorded (R22).
- An interrupted ingest completes on rerun without loss or duplication (R10).
- No restriction on the language of a plugin; an export script is typically Python.
- A plugin can run on another machine than the host.
- The database stays readable with the stock `sqlite3` (R9), so nothing may require a loaded extension.

## Considered Options

- A separate executable that exchanges JSON Lines over stdin and stdout
- A Rust dynamic library loaded by the host
- A WebAssembly module run by the host

## Decision Outcome

Chosen option: "A separate executable that exchanges JSON Lines over stdin and stdout", because it is the only option that meets all drivers: a crash stays in the child process, any language can write lines to stdout, and `ssh` can carry the same byte stream to another machine without a second protocol.

The contract is protocol version 1, specified in [docs/design/plugins.md](../design/plugins.md#protocol-v1):

- The host starts the plugin once per call, writes one request line (`describe` or `fetch`) to stdin and closes it.
- `describe` is answered with one line: protocol version, plugin name, source kind, labels, capabilities.
- `fetch` is answered with records, one per line: `item`, `delete`, `cursor`, `log`, and `done` as the last line.
- The host commits the items received so far together with each `cursor` record, and the remaining items when the plugin ends normally after `done`. Everything after the last commit is discarded on failure.
- Lines are UTF-8, at most 8 MB, and end with LF or CRLF. Unknown fields are ignored; an unknown record type is a failure.

### Consequences

- Good, because the plugin holds no state between runs: the host stores the cursor and hands it back, so a plugin is restartable at every `cursor` record.
- Good, because the host validates every record before it reaches the database, and values enter SQL only as bound parameters.
- Good, because remote execution is `ssh` used as the plugin command.
- Bad, because every ingest pays a process start and JSON parsing. Ingest is a nightly batch, so this is not on a latency path.
- Bad, because nothing confines a plugin: it runs with the user's rights. It is code the user chose, and it has to read the source files.
- Bad, because stdout is reserved for records. A plugin that prints diagnostics there breaks the run; diagnostics go to stderr or to `log` records.
- A change that an existing plugin cannot satisfy takes a new protocol number ([versioning](../dev/versioning.md#versions-that-move-on-their-own)).

### Confirmation

- The types of the contract live in the `msgarc-protocol` crate, which the host and the reference plugin `msgarc-plugin-jsonl` both use.
- The tests named "Plugin format", "Cursor", "R22" and "R10" in [docs/design/testing.md](../design/testing.md) run a real plugin process against the host.
- Byte-exact transfer through `ssh`, and the behavior of a Python plugin on Windows, were measured in [Phase 0](../design/phase0-results.md).

## Pros and Cons of the Options

### A Rust dynamic library loaded by the host

- Good, because there is no process start and no serialization.
- Bad, because Rust has no stable ABI: a plugin must be built with the same compiler version as the host.
- Bad, because a crash or a memory error in the plugin takes the host down, which conflicts with R22.
- Bad, because it restricts plugins to Rust or to a C interface that would have to be designed.

### A WebAssembly module run by the host

- Good, because the plugin is confined by default.
- Bad, because file and network access need host functions that would have to be designed and kept stable, which is a larger contract than the one it replaces.
- Bad, because an existing export script cannot be used as it is.

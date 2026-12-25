# Code conventions

The crate and module layout, with each module's responsibility, is in [Module layout](../design/overview.md#module-layout). This file lists the rules that apply while writing code.

## Crates

- Dependency direction is `msgarc-cli` -> `msgarc-core` -> `msgarc-protocol`. Never the reverse.
- `msgarc-protocol` depends on serde and serde_json only. It holds the record types and the plugin's reading of the request and writing of lines. Plugins written in Rust depend on it and on nothing else of ours.
- `msgarc-core` returns typed errors and knows nothing about argument parsing, exit codes or terminal output. Those belong to `msgarc-cli`.
- Add a module only when the phase that needs it starts ([Phase plan](../design/overview.md#phase-plan)).
- `eval/` holds the MCP evaluation: a synthetic corpus, its questions and a Python harness that drives the dev binaries. It is not built and not covered by `cargo test`.
- `spikes/` holds throwaway workspaces that answer a question by running code. They are not workspace members, nothing depends on them, and `cargo test --workspace` does not cover them.

## Platform

- Release archives are built for `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-musl`. Development and CI build for the host: `x86_64-unknown-linux-gnu` on Linux.
- Platform-specific code lives only in the `platform` module of `msgarc-core`. No `cfg(windows)` or `cfg(unix)` branches elsewhere. A unit test in another module of `msgarc-core` takes what differs between the platforms, such as a control address or an executable file, from `platform::testing`.
- Never call `std::fs::canonicalize` on a user-supplied path: it adds the `\\?\` prefix on Windows. Preserve paths as the user wrote them ([Paths](../design/overview.md#paths-r25)).

## Dependencies

- SQLite is bundled into the binary (`rusqlite` with `bundled`). Never rely on the system SQLite.
- `Cargo.lock` is committed.
- The planned dependency list is in [Module layout](../design/overview.md#module-layout). Add a dependency when the code that uses it is written, not before.

## Testability

- The clock and the embedder are injected through traits so that tests can replace them.

## ADRs

ADRs go in `docs/adr/NNNN-title-with-dashes.md` and are written before the decision is implemented. The first three record the plugin protocol (an external contract), the choice of MCP SDK and the embedding endpoint contract.

This project uses the MADR template (Markdown Architectural Decision Records, version 4.0):

- YAML front matter: `status` (`proposed`, `accepted`, `rejected`, `deprecated`, `superseded by ADR-NNNN`) and `date` (`YYYY-MM-DD`).
- Title: `# <short title of the solved problem and the chosen solution>`.
- Required sections: `## Context and Problem Statement`, `## Considered Options`, `## Decision Outcome` (starting with `Chosen option: "<option>", because <justification>`).
- Optional sections, used only when they carry content: `## Decision Drivers`, `### Consequences` and `### Confirmation` under the decision outcome, `## Pros and Cons of the Options`, `## More Information`.

An ADR records the decision, not the work log: no progress notes, no list of attempts, no implementation detail.

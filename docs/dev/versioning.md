# Versioning

## Scheme

- Versions follow Semantic Versioning 2.0.0.
- The workspace has one version: `version` under `[workspace.package]` in the root `Cargo.toml`. Every crate inherits it. Do not give a crate its own version.
- A release is an annotated tag `vX.Y.Z` on a commit of `main`.
- The workspace version is `0.0.0` until the first release. The first release is `v0.0.1`.

## Stages

| Stage | Versions | Meaning | Bump rule |
|---|---|---|---|
| Alpha | `0.0.z` | Nothing is stable. Any release may break any contract listed below. Every release is published as a pre-release | Every release increments `z` only, whatever it contains |
| Pre-stable | `0.y.z`, `y >= 1` | The contracts exist and are documented, but may still change | A breaking change increments `y` and resets `z`. Anything else increments `z` |
| Stable | `1.0.0` and later | The contracts are stable | Breaking change: major. New feature: minor. Fix: patch |

Leaving a stage is an explicit decision of the maintainer; it never follows automatically from a change. Planned gates:

- `0.1.0`: Phases 1 to 3 of the [phase plan](../design/overview.md#phase-plan) are complete, so the tool is usable without embedding.
- `1.0.0`: the tool has run on real data (Phase 5) and the contracts below have been reviewed for stability.

## Contracts: what counts as a breaking change

A change is breaking when an existing user, plugin, client or archive stops working without action on their side.

- CLI: subcommand names, flags, exit codes, machine-readable output.
- Configuration file: key names, the meaning of a value, and a default whose change alters behavior.
- Plugin protocol: see below.
- MCP: tool names, argument names, types and defaults, result fields.
- Database: the tables, columns and views documented for direct `sqlite3` use (R9), and the ability to open an existing archive.

Not contracts: the Rust API of the crates (they are not published), the control channel messages between the CLI and the daemon (both come from the same build), log text, and output formatted for people.

In the alpha stage breaking changes are allowed in any release, but they are still marked as breaking in the commit and in the changelog.

## Versions that move on their own

- **Plugin protocol**: the integer `protocol` field, currently `2`. Adding an optional field does not change it, because the host ignores unknown fields. A change that an existing plugin cannot satisfy takes a new protocol number. Dropping support for an old number is a breaking change of msgarc.
- **Database schema**: `PRAGMA user_version`. Migrations only go forward and run when the daemon starts. A release that contains a migration says so in the changelog. Downgrading across a migration is not supported.
- **Derived indexes**: `tokenizer_version` and `chunk_fingerprint` (the chunker version with the chunk settings) in `meta`. Changing one triggers a rebuild of that index. It is not a breaking change, but the changelog mentions it because the rebuild costs time and, for chunks, embedding requests.
- **MCP specification version**: an external version, tracked in [Protocol version](../design/mcp.md#protocol-version-2026-07-28). It is unrelated to the msgarc version.

## Commits

Commits follow Conventional Commits. A breaking change carries `!` after the type or scope and a `BREAKING CHANGE:` footer, in every stage, so that the changelog can list it.

## Release procedure

1. On a branch, set the new `version` in the root `Cargo.toml`, run `cargo build` so that `Cargo.lock` follows, and add the release to `CHANGELOG.md`. Commit as `chore(release): vX.Y.Z`.
2. Merge the branch into `main`.
3. Tag that commit: `git tag -a vX.Y.Z -m "vX.Y.Z"`.
4. Push `main`, then push the tag. The `pre-push` hook runs the full test suite for the push of `main` ([test process](test-process.md)).
5. Publish a GitHub release for the tag. `.github/workflows/release.yml` then checks that the tag equals the workspace version, marks a `0.0.z` release as a pre-release, builds both platforms with the release profile, and attaches the archives with their SHA-256 files.

Release archives:

| Asset | Content |
|---|---|
| `msgarc-x86_64-unknown-linux-musl.tar.gz` | `msgarc` and the plugins `msgarc-plugin-jsonl`, `msgarc-plugin-imap`, `msgarc-plugin-pop3`, `msgarc-plugin-pst`, `msgarc-plugin-teams` and `msgarc-plugin-jira`, statically linked with musl |
| `msgarc-x86_64-pc-windows-msvc.zip` | `msgarc.exe` and the same six plugins as `.exe`, with the C runtime linked statically (`+crt-static`), so that they need no Visual C++ redistributable |

Each archive also holds `README.md`, `LICENSE` and the plugin contract `PROTOCOL.md`, and comes with a `.sha256` file. Asset names carry no version, so `releases/download/vX.Y.Z/<asset>` differs between releases only in the tag. `releases/latest/download/<asset>` skips pre-releases: it resolves only once a release that is not a pre-release exists, and until then it answers 404. Every executable runs on its own: it needs no shared library outside the operating system.

The release profile builds with `opt-level = 3`, `lto = "fat"`, `codegen-units = 1` and stripped symbols. Development, tests and CI use the dev profile, which builds fast.

Rules:

- `CHANGELOG.md` starts with the first release and uses the Keep a Changelog format (`Added`, `Changed`, `Fixed`, `Removed`). Breaking entries start with **Breaking**.
- Alpha releases (`0.0.z`) are marked as pre-release on GitHub. The version carries no `-alpha` suffix; the `0.0` prefix is what says alpha.
- A pushed tag is never moved or deleted. A bad release is corrected by a new version.
- A release whose build failed for a reason outside the source, such as the workflow itself, is finished without a new version: fix the workflow on `main`, then run the Release workflow by hand (`gh workflow run release.yml -f tag=vX.Y.Z`). It builds the tag's source and replaces the release's archives.

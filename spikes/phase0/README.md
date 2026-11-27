# Phase 0 spikes

Throwaway code that answered the seven questions of Phase 0. The results are in [docs/design/phase0-results.md](../../docs/design/phase0-results.md). This is a Cargo workspace of its own; it is not part of the msgarc build.

| Path | Content |
|---|---|
| `mcp/` | A minimal rmcp server over stdio and Streamable HTTP. `probe.py` drives it as a 2026-07-28 client and as a legacy client. `tee.py` records stdio traffic of a real client |
| `platform/` | `spike-platform`: control channel with peer verification, path probes, SQLite locking, plugin execution, byte pattern and lingering process helpers. The header of `src/main.rs` lists the subcommands |
| `plugins/` | Two Python plugins, one written without care for encodings and one that fixes its streams in code |
| `windows/` | PowerShell scripts for the named pipe, path, Python and Run-key checks. They expect the workspace at `C:\spike\phase0` and an elevated session |
| `ssh/` | The dropped-connection check for a remote plugin |

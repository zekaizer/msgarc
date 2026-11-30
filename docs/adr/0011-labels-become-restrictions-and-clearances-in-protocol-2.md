---
status: accepted
date: 2026-11-30
---

# Labels become restrictions and clearances, and the plugin protocol becomes version 2

## Context and Problem Statement

A label decides who may receive an item: an MCP scope or the embedding endpoint gets it only when it may see every label of the item. In mail, and in most tools, a label is a tag that describes a message. With categories ([ADR 0010](0010-items-carry-a-category-that-plugins-assign-from-the-record.md)) the archive has such a descriptive mark too, and the word label reads as that one. A boundary whose name suggests a description gets configured as one.

## Decision Drivers

- The name of the boundary says that it withholds, and the name of the grant says that it lifts.
- A plugin, a configuration or an export that still uses the old name must not run with the mark ignored: an ignored mark shows what it hides.

## Considered Options

- Restrictions on items and sources, clearances on scopes and the endpoint
- Sensitivity
- Compartments and clearances
- Keeping labels and naming the new mark differently

## Decision Outcome

Chosen option: "Restrictions and clearances", because an item is restricted, a reader is cleared, and the rule is one sentence: a reader gets an item when it is cleared for each of its restrictions. A sensitivity suggests a level, and the marks are names of domains such as `corp`. Compartment is exact and unfamiliar. Keeping labels leaves the misleading word on the boundary.

- Protocol: `describe.labels` and `item.labels` are `restrictions`, and the protocol number is 2. The host refuses a plugin that answers 1, and a line that still carries a field `labels`.
- Configuration: `[[source]] labels` is `restrictions`; `allow_labels` of `[[mcp.scope]]` and of `[embed]` is `clearances`; the key `labels` of the plugins' own configuration is `restrictions`. The old keys are refused, not read.
- CLI: `--reset-labels` is `--reset-restrictions`.
- Database, schema 6: the table `labels` is `restrictions`, and the columns `label_mask` are `restriction_mask`. The rows and the bits stay.
- Nothing else changes: restrictions are added only, a missing clearance hides, and no request lifts one.

### Consequences

- Good, because the two marks of an item have names that say what each does.
- Bad, because every configuration, every plugin outside this repository and every export with item labels has to be edited before the daemon runs them again. This is a breaking change of the configuration, the protocol, the CLI and the documented tables.

### Confirmation

A test runs an export line with `labels`, a plugin configuration with `labels`, and host configurations with `labels` and `allow_labels`: each is refused. A schema 5 archive keeps its masks through the migration.

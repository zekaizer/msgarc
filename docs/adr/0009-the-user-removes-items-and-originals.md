---
status: accepted
date: 2026-11-30
---

# The user removes items and attachment originals from the archive, through the CLI

## Context and Problem Statement

The archive only grows. Since ADR 0008 the plugins also keep the originals of attachments, and most of the disk goes to mail nobody will look up again: newsletters, advertising, automatic notices. The owner wants to free that space when the disk runs short, and wants an LLM agent to do the work: look at what takes the space, decide what is not needed, and remove it. Sometimes the whole mail is unwanted, sometimes only its attachments. The archive was read-only so far (OOS1), and an item that a plugin sends again is stored again, so a removal has to survive the next ingest.

## Decision Drivers

- The same commands for every source kind; nothing is specific to mail.
- A removal stays in force when the source sends the item again, also on a full re-ingest.
- An original that another item still needs is not deleted, and a file of the user's is never deleted.
- A removal that is interrupted leaves the archive and the plugin's copies consistent after a rerun (R10).
- The MCP tools stay read-only: content of the archive that steers an LLM through them cannot change anything (RISK9).

## Considered Options

- CLI commands that remove at once, selected by item and file conditions
- Marking through an MCP tool, deletion by a person afterwards
- Retention rules in the configuration, applied on a schedule
- Removing by the hash of a file

## Decision Outcome

Chosen option: "CLI commands that remove at once", because it frees space when the owner asks for it, with the same conditions that find items elsewhere, and leaves the MCP contract and its read-only guarantee as they are. An agent that has a shell runs the commands; the daemon cannot tell it from the owner, as before.

- `msgarc prune attachments` removes the originals of the attachments that meet conditions on their items and on the files. The item and the description of each attachment stay, with the time and the reason of the removal.
- `msgarc prune items` removes the items that meet conditions, with their attachments. Of a removed item the archive keeps only what is needed to recognize it: its source id, its container, its time, and the time and the reason of the removal. Its text leaves the index and the chunks.
- Both need at least one condition and a reason, and both have `--dry-run`, which reports what would be removed and how many bytes that frees.
- A removal is permanent. A removed item that the source sends again is not stored, and a removed original that the plugin kept again is deleted again.
- The originals are deleted by their plugin: a plugin with the capability `discard` answers the request `discard` with the bytes it freed. The host asks only for `owned` originals that no remaining attachment of the same source needs. A `referenced` original is a file of the user's and is never deleted; removing it only records the removal.
- The host commits the removal together with the list of originals to discard, and asks the plugins afterwards. What a plugin could not delete stays on the list and is tried again after the next ingest of that source and with the next removal.
- `msgarc usage` shows which sources, senders, folders, types or months hold the attachments and their bytes. `msgarc compact` returns the space of removed rows to the file system, which SQLite does not do on its own.
- Every removal leaves a line in the audit log, with counts and the reason and without item text.
- Items are selected by conditions and by id. A selection by words is made with `search` first, whose ids are then passed on.

### Consequences

- Good, because disk space is freed at once for `owned` originals, and one command covers every source.
- Good, because a removal cannot be undone by an ingest.
- Bad, because a removal cannot be undone at all: an original is back only if the source still has it and the removal is taken out of the archive by hand.
- Bad, because an agent that reads archived text through the CLI can be steered by it into removing things. The daemon only records what was removed; holding such a command for confirmation is up to the agent's own permission settings.
- Bad, because a removed item changes the chunks around it, which are embedded again by the next embed stage.
- Bad, because on a full re-ingest a plugin stores the originals of removed attachments once more before the host has them deleted again.
- Bad, because the archive file shrinks only after `msgarc compact`, which needs free space of about the size of the archive while it runs.

### Confirmation

Store tests remove items and originals and send them again; tests with a fake plugin cover shared originals, referenced ones, a plugin that fails and the retry; CLI tests run `usage`, `prune` with and without `--dry-run`, and `compact` through `msgarc-plugin-jsonl`, and read the audit log.

## Pros and Cons of the Options

### Marking through an MCP tool, deletion by a person

- Good, because nothing is lost without a person looking at it.
- Bad, because it adds a writing tool to a contract whose safety rests on having none, and the owner asked for direct removal.

### Retention rules in the configuration

- Good, because the disk never fills up unnoticed.
- Bad, because what is unwanted is a judgment about content, which a rule over senders and ages does not make.

### Removing by the hash of a file

- Good, because one decision removes a logo from every mail that carries it.
- Bad, because the unit the owner thinks in is the mail and its sender, and a hash says nothing about either.

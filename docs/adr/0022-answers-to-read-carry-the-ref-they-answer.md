---
status: accepted
date: 2026-12-25
---

# Answers to `read` carry the ref they answer, and the host ends a read whose answer names another

## Context and Problem Statement

The host reads the texts of a cold source through one plugin process per query ([ADR 0021](0021-cold-sources-keep-an-index-and-read-texts-from-the-source.md)): it writes a `ref`, takes the next line of the plugin's output as its answer, and writes the next `ref`. An answer holds a text or an error and nothing that says which `ref` it answers. A plugin that writes one line too many for a `ref`, such as a line for each part of a body, shifts every later answer by one: the rest of the query shows the texts of other items under the senders and times of the items asked for, and a client quotes them as theirs. Nothing in the answers tells the host. How does the host know that an answer belongs to the `ref` it asked for?

## Decision Drivers

- A text is never shown as the text of another item.
- A plugin written for protocol 2 keeps working.
- A plugin that keeps the contract is not slowed down.

## Considered Options

- The answer names its `ref`, and the host compares it where the answer has one
- The host looks for a further line right after each answer
- The host numbers the lines it writes, and the answer names the number
- No change: one answer per `ref` stays the plugin's duty

## Decision Outcome

Chosen option: "the answer names its `ref`, and the host compares it where the answer has one", because it is the only option that tells for every answer which `ref` it belongs to, without a wait, and still takes the answers of a plugin of an earlier release.

- The `text` and `error` lines of the answer to `read` take an optional field `ref`: the `ref` of the line they answer, unchanged. `answer_read` of `msgarc-protocol` writes it, so every plugin that answers through it names its refs.
- An answer whose `ref` is not the one the host asked for ends the read, as an answer that breaks the contract does: that text and every later one of the query are unavailable, and the plugin's log says why.
- An answer without `ref` answers the `ref` the host wrote last, as before.
- The field is optional, so the protocol number stays 2.

### Consequences

- Good, because a shift ends at the first answer it touches, and no text is shown as another item's.
- Good, because the plugins of this repository name their refs without a change of their own.
- Bad, because a plugin that writes its answers itself and leaves `ref` out is still matched by place, and a line too many from it goes unnoticed.

### Confirmation

Tests run plugin processes that answer one `ref` with two lines and that name another `ref`, and check that the texts from there on are unavailable; a plugin that names no `ref` is answered by place; the answers of `msgarc-plugin-jsonl` name the `ref` asked.

## Pros and Cons of the Options

### A further line right after each answer

- Good, because the protocol stays as it is.
- Bad, because a second line written a moment later is missed: the check depends on timing, and waiting for such a line would slow every answer.

### A number for each line the host writes

- Good, because the answer grows by a few digits only.
- Bad, because the request line and the answer both gain a field, while the `ref` the host already writes tells the same.

### No change

- Good, because nothing changes.
- Bad, because one bug of a plugin puts the texts of the rest of a query on other items, and nothing tells.

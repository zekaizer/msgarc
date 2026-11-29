---
status: accepted
date: 2026-11-29
---

# Carry mail recipients and folders as item fields, and show addresses only to scopes that allow them

## Context and Problem Statement

The mail plugins put the recipients (`to`, `cc`) and the folder of a mail in `extra`. The plugin protocol says the host stores `extra` unchanged and does not read it, so no tool can return or filter by them: "what did I send to Kim", "who was copied", "only the sent mail" have no answer. Recipients are also personal data of other people, which the tools so far never returned: a line shows the sender's name, not an address. How do recipients and folders reach the tools, and who sees the addresses?

## Decision Drivers

- The host does not interpret plugin-specific data; `extra` stays opaque.
- Tools and arguments stay the same for every source kind (R17); a chat item simply has no recipients.
- A scope that reaches a cloud client does not receive more personal data than it did by default (P2, G3).
- No conversion of stored items beyond what an ingest does (NFR4).

## Considered Options

- Optional item fields `recipients` and `folder` in the plugin protocol
- The host reads `extra.to`, `extra.cc` and `extra.mailbox`
- The tools return `extra` as it is
- Keep both in `extra` only

## Decision Outcome

Chosen option: "optional item fields `recipients` and `folder`", because it keeps `extra` opaque, adds nothing a chat plugin must send, and gives the host typed data it can store, filter and withhold.

- `recipients` is an array of `{role, name, address}`: `role` is `to` or `cc`, and at least one of `name` and `address` is present. `folder` is a string, such as `Sent` or `Inbox/Projects`.
- Both are optional, so the protocol number stays 1. The host stores them in their own column and table and counts them in the content hash only when present: a stored item without them keeps its hash.
- `search`, `context` and `range` lines carry `recipients` and `folder`. `search` takes `recipient` (part of a name, or of an address where addresses are shown) and `folder` (part of the folder), case-insensitive, as `sender` is.
- A scope shows addresses only with `show_addresses = true`; the default shows names. Where addresses are not shown, the `recipient` filter matches names only, so it cannot probe for an address either. The CLI is unrestricted and shows them.
- The mail plugins keep writing `extra.to`, `extra.cc` and `extra.mailbox` as before.
- A folder is an attribute of an item, not a level of containers: a thread across `INBOX` and `Sent` stays one container. The proposed exclusion of two-level containers is unchanged.

### Consequences

- Good, because the tools answer questions about recipients and folders for every mail source alike.
- Good, because a cloud scope gets no address it did not get before, unless the configuration says so.
- Bad, because mail stored before this change has no recipients or folder until its source is ingested again with `--full`; for IMAP and POP3 that downloads every mail once more.
- Bad, because the recipients are stored twice, in their table and in `extra`.

### Confirmation

Ingest tests store and replace the fields; query tests check the lines, the filters and both settings of `show_addresses`; the mail plugins' tests check the fields they emit.

## Pros and Cons of the Options

### The host reads keys of `extra`

- Good, because no plugin changes.
- Bad, because the host then depends on the private layout of three plugins, and the contract says it does not.

### The tools return `extra`

- Good, because it is the least code.
- Bad, because `extra.headers` is the whole header block, up to 100,000 characters a mail, with internal host names and addresses that would go to every client.

### Keep both in `extra`

- Good, because nothing changes.
- Bad, because the questions above stay unanswerable.

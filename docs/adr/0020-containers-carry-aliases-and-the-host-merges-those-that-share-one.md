---
status: accepted
date: 2026-12-14
---

# Containers carry aliases, and the host merges containers that share one

## Context and Problem Statement

A mail plugin names the thread of a mail from that mail alone: the first id of `References`, else `In-Reply-To`, else the mail's own id. A thread then falls apart wherever a client writes less than the whole chain. A reply with `In-Reply-To` and no `References` names its parent, not the root, so the third mail of a chain starts a container of its own. A `References` cut by a gateway names another first id. A reply without either header, which some clients write, stands alone, although Outlook and Exchange mark the conversation in `Thread-Index`.

Which container a mail belongs to depends on other mails, and the plugin cannot know them: it continues from the cursor alone, with a `state_dir` that may be empty. The host has every item, but it does not read mail headers, and it keeps the container of a stored item whose content did not change. How do the mails of one thread reach one container?

## Decision Drivers

- A plugin stays stateless: what it writes for a mail depends on that mail and the configuration.
- The host stays free of mail: no header names, no subject rules.
- The grouping does not depend on the order in which mails arrive.
- Mail already stored is grouped again without downloading it, since a POP3 server may no longer have it.
- No mail joins a thread on a guess.

## Considered Options

- The plugin states aliases of the container, and the host merges containers that share one
- The plugin keeps a map from message ids to threads in `state_dir`
- The host follows `reply_to` to the container of the parent
- The plugin names the thread by the subject

## Decision Outcome

Chosen option: "the plugin states aliases of the container, and the host merges containers that share one", because every other option either gives the plugin a memory the contract denies it, or teaches the host what a mail is, or merges threads that only share a subject.

- `container.aliases` is an optional array of strings, none empty. Containers of one source that share an id or an alias are one container. An optional field leaves the protocol number at 2.
- The host keeps every id and alias that names a container. An item whose `container.id` and `aliases` name no container starts one; where they name one, the item joins it; where they name several, those become one. The container stored first stays, with its id; the others give it their items, ids and aliases and go. A merged container is chunked again.
- The row id of a container that went names nothing afterwards. A client holds such an id only from an earlier answer, and reads the new one from the next.
- A merge is not undone: aliases only ever add. A plugin that later states fewer aliases leaves stored containers as they are.
- A line of the answer to `annotate` may carry `aliases` as well. The host adds them to the container of that stored item, so a plugin whose rules changed groups stored items again from their records.
- The mail plugins keep `container.id` as it is and state as aliases the mail's own id, `In-Reply-To`, every id of `References`, and the conversation of `Thread-Index`: only what one mail says of another by an identifier. They read the same from the stored header block for `annotate`.
- The subject names no thread. Whether a reply without any of these headers joins a thread by its subject is left to a later decision, because a merge cannot be undone.

### Consequences

- Good, because a thread holds through `In-Reply-To` alone, through a cut `References`, and through `Thread-Index`, in whatever order its mails arrive.
- Good, because the host learns one rule that is the same for every kind of source, and a chat plugin sends nothing new.
- Good, because stored mail is grouped again from `extra.headers`, without the server.
- Bad, because a wrong alias merges two threads for good; only an archive built again separates them.
- Bad, because a merge chunks a whole container again, and its chunks are embedded again where their text changed.
- Bad, because the host keeps one more row for every id a mail names.

### Confirmation

Store tests merge containers in every order of arrival and check the items, the ids and the chunks to rebuild; ingest tests take the aliases from `fetch` and from `annotate`; the mail plugins' tests check the aliases of a mail and that a chain with `In-Reply-To` alone ends in one container.

## Pros and Cons of the Options

### The plugin keeps a map in `state_dir`

- Good, because the protocol does not change.
- Bad, because the contract lets a plugin continue from the cursor with an empty `state_dir`, and the host cannot commit that file together with the items.
- Bad, because two threads that a later mail joins cannot become one: the host keeps the container of a stored item.

### The host follows `reply_to`

- Good, because no plugin changes.
- Bad, because a parent that is not in the archive, or that arrives later, breaks the chain, and neither `References` nor `Thread-Index` is used.

### The plugin names the thread by the subject

- Good, because it also takes a reply without any header.
- Bad, because every weekly report and every notice with a fixed subject becomes one thread.

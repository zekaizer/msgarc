---
status: accepted
date: 2026-12-09
---

# Items carry the reactions and the edit time their source shows, and lines show them

## Context and Problem Statement

Messengers let people react to a message, such as a "like" or an "OK", and edit a message after it was sent. A reaction often stands in for a reply: a question that someone acknowledged with "OK" has its answer in the reaction alone. The archive stores neither, so a client reads the question with no answer. An edit is stored as the last text, with no sign that the text is not the one first sent.

A reaction is not an event in the conversation: it is a state of the message, and most sources show who reacted with what without saying when. Sources show it as it is now, so a reaction can come and go between two runs. How do plugins tell the host the reactions and the edit time of an item, and how does a client see them?

## Decision Drivers

- An existing plugin, archive and client keep working without a change.
- What the archive tells a client is true: a time the source did not give is not presented as one.
- A reaction or an edit time that changes does not index, chunk or embed an item again.
- What a scope sees follows the item (R26).

## Considered Options

- Optional `item` fields that state the item's reactions as a whole and its edit time; the host records when it first saw each reaction
- Reactions as items of their own, placed in the conversation
- Reactions and the edit time inside `extra`
- An edit time that the host infers when a stored item's text changes

## Decision Outcome

Chosen option: "Optional `item` fields that state the item's reactions as a whole and its edit time", because it needs no new protocol number, holds a state as a state, and claims no time that neither the source nor the host saw.

- `item` takes `edited_ts`, the time the source last edited the item, when the source records one, and `reactions`, every reaction the item has at the source: `{key, sender: {id, name}, ts}` with `ts` and one of `id` and `name` optional. A record without `reactions` says nothing about them, and the stored ones stay; `[]` says the item has none. An `edited_ts` replaces the stored one; a record without it keeps it. Both are optional, so the protocol stays at 2.
- The host stores each reaction with the time of the run that first stored it, its observation. A reaction that a later record of the item no longer states is deleted, with no history. Neither field is part of `content_hash`, and a change of either one alone neither indexes nor chunks the item again.
- A line of `search`, `context` and `range` carries `edited_at` when the item has an edit time, and `reactions`, one entry per key, `{key, count, by, at, not_after}`: `count` is how many people reacted with the key, `by` the names the source gave of them, `at` the earliest time the source gave for a reaction of the key, and `not_after` the earliest observation of a reaction of the key that has no time of its own, before which that reaction was made. At least one of `at` and `not_after` is present. A line lists 20 keys and 20 names of each, and counts the keys it leaves out in `reactions_more`.
- Reactions are ordered by their time, or their observation where they have none, and then by their place in the record that last stated them: keys by their earliest reaction, names within a key. Reactions without a time that one run stored therefore stand in the order the source showed them.
- Reactions and the edit time are not indexed, not embedded and not in chunks. A category does not depend on them, and `annotate` does not send them.
- The reactions of an item are seen with the item, in the scopes that see it. The user's removal of an item (ADR 0009) removes them.
- The Teams plugin writes `properties.edittime` as `edited_ts` and `properties.emotions` as `reactions`.

### Consequences

- Good, because a question acknowledged by a reaction shows its acknowledgement where the question stands.
- Good, because a reaction that many people set costs one entry with a count, not one entry per person.
- Good, because a client tells an edited item apart and knows when it was edited, where the source records it.
- Good, because a source that shows reactions on every run needs no state to tell the host what changed.
- Bad, because a source read incrementally does not see a reaction added after it passed the item: the archive keeps the reactions of the run that last wrote the item.
- Bad, because `not_after` of a reaction stored by the first run of a source is the time of that run, however old the reaction is.
- Bad, because an edit that the source does not record stays unknown: the archive shows the last text as the only text.
- Bad, because a reaction taken back leaves no trace.
- Bad, because a key whose reactions have times and lack them alike shows two bounds, `at` and `not_after`, and neither alone says which reaction came first.

### Confirmation

Tests: a record with reactions stores them, one without `reactions` keeps them, `[]` deletes them, and a reaction stated again keeps its observation; a reaction or an edit time that changes alone indexes and chunks nothing again; a reaction without a key, without a sender id or name, or with a `ts` or an `edited_ts` that is not RFC 3339 with an offset fails the run; a line shows `edited_at` and the reactions by key with `count`, `at` and `not_after`, in the order of their times and then of the record, 20 keys with `reactions_more` and 20 names of a key; a removed item loses its reactions and its edit time; the Teams plugin maps `edittime` and `emotions`.

## Pros and Cons of the Options

### Reactions as items of their own

- Good, because the tools that read a conversation show them with no new field.
- Bad, because a reaction without a time has no place in the order of a conversation, and one placed at its observation claims a time it does not have.
- Bad, because a reaction is matched by searches and fills the lines around a hit.

### Inside `extra`

- Good, because no field is added.
- Bad, because a record whose text is unchanged keeps its stored `extra`, so a reaction that changes is never stored, and no tool shows `extra`.

### An edit time inferred from a changed text

- Good, because it covers sources that do not record edits.
- Bad, because the text of an item also changes when its plugin renders it otherwise, such as a mail whose source never edits it, and the archive would then claim an edit that never happened.

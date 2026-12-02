---
status: accepted
date: 2026-12-02
---

# A source's configuration names the user's own senders, and `sources` tells them

## Context and Problem Statement

A question such as "what did I say about the move" asks for the items of one sender: the user. No tool says which sender that is. An item carries the name its source gave the sender, and the user's own name differs from source to source: a nickname in a messenger, a display name in a mail account. A client can guess from the `Sent` folder of a mail source or from the one-to-one chats, and in a source that holds group chats only it has nothing to go on. It then asks the user, or searches every sender and answers about someone else. How does a client learn under which names the user writes?

## Decision Drivers

- An existing configuration, archive and plugin keep working without a change.
- The user knows their own names; nothing has to be inferred.
- A client uses what it learns with an argument it already has.
- What a scope is told depends only on what that scope sees (R26).

## Considered Options

- An optional key of `[[source]]` with the user's sender names, told by `sources`
- A field of the plugin protocol that marks an item as the user's own
- A mark on each line of an answer and a reserved `sender` value
- Nothing: the client asks the user

## Decision Outcome

Chosen option: "An optional key of `[[source]]`", because it adds no migration and no protocol change, and the client passes a name it was told as `sender`.

- `[[source]]` takes `self_names`, a list of sender names under which the user writes in that source. It is optional and empty by default. A name is written as the source stores it; `sender` matches a part of it, as for any name. A name that is empty or blank once normalized is refused with its line, since as `sender` it would select every item.
- `sources` returns `self_names` with each source that has them, in a scope that sees the source. It returns a name only where the sender name of an item of the source that the scope sees, and that is not deleted, holds it, compared as `sender` compares. A name that only hidden or deleted items carry would fail as `sender` in that scope, and telling it would tell the scope that hidden items exist (R26). A source without the key, or without a name left, carries no such field.
- The daemon reads the key with the configuration, as it reads the restrictions of a source. It is not stored in the archive.
- `msgarc status` warns for a name of `self_names` that the sender name of no item of the source holds, compared as `sender` compares.
- The tool description of `sources` says what `self_names` is for.

### Consequences

- Good, because a question about the user's own messages takes `sources` once and then a `search` with `sender`.
- Good, because nothing changes for a user who does not set the key.
- Bad, because the user writes their names down per source and keeps them right when a name changes.
- Bad, because a name the user shares with another sender of the source selects that sender's items as well: a name is no identity.
- Bad, because a source gone from the configuration has lost its names, as it has lost its restrictions.
- Bad, because a `sources` call reads the sender names of the items of each source with `self_names`, once per call.

### Confirmation

Tests: a configuration with `self_names` is read, one without it is read as before, and a value that is not a list of strings, or a blank name, is refused by name and line; `sources` shows the names with the source, and not for a source the scope does not see; a name that only hidden, only deleted or no items carry is not shown, and the same archive without the hidden items answers alike; the names passed as `sender` select the user's items; `status` warns for a name no item has.

## Pros and Cons of the Options

### A field of the plugin protocol

- Good, because the source knows exactly which items are the user's, whatever name they carry.
- Bad, because it needs a field of the protocol, a column and a migration, and a change in each mail plugin.

### A mark on each line and a reserved `sender` value

- Good, because a client needs no call to `sources`.
- Bad, because a reserved value can be a real name, and a mark on every line grows every answer.

### Nothing

- Good, because nothing is added.
- Bad, because the client asks a question that the archive's owner already answered once, in every session.

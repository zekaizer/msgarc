---
status: accepted
date: 2026-11-30
---

# Items carry a category that their plugin assigns from the stored record

## Context and Problem Statement

A mail archive holds much that is not a message between people: spam, bounces, newsletters, notifications of a review system or a ticket tracker. A search for a word returns them beside the conversation the owner looks for, and they are embedded like everything else. What such a message is, only its source knows: a header of the mail, the kind of a chat message. The owner wants each item to say what it is, in a few classes that the host treats differently, and wants that statement to reach the items already in the archive, also where the source no longer has them.

Restrictions do not answer this. A restriction says who may see an item: it is a boundary, it is only ever added, and no request lifts it ([Scopes and restrictions](../design/mcp.md#scopes-and-restrictions-r26)). What an item is must be free to change when the rules that tell it improve.

## Decision Drivers

- The host knows few classes, and each of them changes what the host does. A plugin names the kind within a class.
- A category reaches every stored item without reading the source again.
- A wrong category hides nothing for good: it changes defaults, and a request overrides them.
- A condition on the category is exact for keyword search and for semantic search.

## Considered Options

- A category that the plugin derives from the item record, with a request that replays stored items
- A category that the plugin sets while it reads the source, applied to old items by a full re-ingest
- Rules in the host configuration that match stored fields
- One marking for restrictions and categories, `class/name`, with rules per class

## Decision Outcome

Chosen option: "A category that the plugin derives from the item record", because it is the only one that reaches old items of a source that is gone while the knowledge of the source stays in its plugin.

- A category is `class/name`. The classes are the host's: `noise`, what nobody looks up again, and `auto`, what a machine sent and is a record all the same. The name is the plugin's, in the characters of a restriction name. An item has one category or none; none is a message between people.
- A plugin states the category in the optional field `category` of an `item`. It derives the category from the fields of that record alone, never from anything else it saw at the source.
- A plugin with the capability `annotate` answers the request `annotate`: the host writes stored items to it as `item` lines, and the plugin answers each with its category. The host runs it for a source when the `annotator` that `describe` answers differs from the one the source's items were categorized with, and when the user asks with `msgarc run ingest --reannotate`.
- The category the plugin states now replaces the stored one, also when it states none. The same holds when an item arrives again with unchanged content.
- `search` leaves `noise` out unless the request names it in `category`. `context` and `range` show every item and say its category.
- Items of the class `noise` are not put into chunks, and a chunk ends where the category changes. A chunk then has one category, and semantic search is restricted by category as exactly as keyword search. A change of an item's category chunks its container again; a chunk whose text stays the same keeps its vector.
- Restrictions stay as they are: another field, another table, added only.

### Consequences

- Good, because a better rule in a plugin reaches the whole archive with the next ingest, without the source.
- Good, because a category costs no embedding request for an item that stays in its chunk, and `noise` costs none at all.
- Bad, because a signal that the record does not hold cannot be used. A plugin that needs a new one has to store it in `extra` first, and older items get it only from a full re-ingest.
- Bad, because an item wrongly called `noise` is not found by meaning until the rule is corrected; by keyword it is found when the request names `noise`.
- Bad, because a remote plugin receives the stored items again when they are replayed.

### Confirmation

Tests with a fake plugin: a changed `annotator` recategorizes stored items and marks their containers; an interrupted replay starts again; a `noise` item is in no chunk and in no default search result. The mail plugins answer `annotate` with the category that `fetch` gave the same mail.

## Pros and Cons of the Options

### A full re-ingest

- Good, because the protocol gains one field only.
- Bad, because a maildrop that was emptied, or an export that was deleted, cannot be read again, and a large account is downloaded again for a changed rule.

### Rules in the host configuration

- Good, because no plugin runs.
- Bad, because the host would need a rule language over fields that only the plugin understands, such as a header block in `extra`.

### One marking for restrictions and categories

- Good, because there is one field and one table.
- Bad, because the two differ in everything that matters: a restriction is added only, fails closed and cannot be lifted by a request; a category is replaced, fails open and is a default. A replay that replaces categories must never be able to drop a restriction.

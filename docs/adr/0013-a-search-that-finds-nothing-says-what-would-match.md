---
status: proposed
date: 2026-12-02
---

# A search that finds nothing says what would match

## Context and Problem Statement

A `search` that finds nothing answers `{"hits": [], "semantic": "disabled"}`, whatever the reason. Measured on the evaluation corpus, the same 33 characters come back for a source name that does not exist, for five words that never occur in one item, for a `sender` written with an honorific, for a person's or a room's name typed into the query, and for a subject the archive does not hold. An LLM client cannot tell these apart, so it either reports that nothing was found or guesses at another request: the evaluation agent needed 4.8 tool calls on average to answer a question about a hidden subject as not found. What does an answer carry so that the next call of a client is the right one?

## Decision Drivers

- Nothing an answer or an error says depends on a hidden item: a hidden source, container or item reads as a missing one (R26), and a scope without `show_addresses` cannot test for a recipient's address (R34).
- `hits` holds only what the request asked for. A client cites from it.
- An answer that found nothing stays small.
- A field says what it means by its name. Guidance has no place but the tool description (OOS4).
- The work the daemon adds to a search has a bound that does not grow with the number of matches.

## Considered Options

- A count for each term and for each filter
- The hits of the nearest looser request, already run
- The changes to the request that would match, and the query words that no text holds, without counts or hits
- A sentence of advice in the answer

## Decision Outcome

Chosen option: "The changes that would match, and the words that no text holds", because it names the cause in the arguments a client sends next, in a few hundred characters, and every part of it is a yes or a no that one bounded lookup decides.

- A `source` or `kind` that no visible source has, and a `container_id` that names no visible container, are tool errors in `search` and `containers`. The error lists the sources or kinds the scope sees. A query that is empty, and a `from` that is not earlier than `to`, are tool errors of `search`.
- `search` resolves a `sender` to the names of the visible senders that hold it before it searches, and selects their items. A `sender` that no such name holds is a tool error that says so, lists no names, and says that `sender` matches a part of the name as the hits show it. A `{"without": ["sender"]}` in `would_match` then says that the people the `sender` names have no item under the other arguments.
- `words_in_no_text` lists the words of the query, as written, that the title, the text and the attachment names of no item hold which the scope sees, in any source, container, time and category. It is present on any answer for which it is not empty, also beside hits: under `any`, and with semantic search, a hit says nothing about each word.
- `words_in_sender_names` lists the words of the query that are the name of a sender the scope sees, or the start or the end of a part of it, and `words_in_container_names` those that are part of the name of a container it sees. A part of a name is a run of letters, marks and digits, which whitespace, punctuation and symbols end. A word in the middle of a part of a sender's name that a text holds, such as a common noun inside a company's name, is not listed, so that an ordinary word does not point at `sender`. A word that no text holds is listed where a sender's name holds it anywhere, such as `민수` of `김민수팀장`: it is no common noun of the texts, and a client that reads it in `words_in_no_text` alone concludes that nobody of that name wrote. Each word comes with the names that it resolves to as `sender`, `{"word": w, "names": [...]}`: first the names that make it listed, then those that hold it inside a part, each group sorted by name, at most five, and `"more": true` where it resolves to more. A word alone does not tell a person from a company whose name holds it, and a client that follows the names reads the items of every sender that `sender` with the word selects. Names are not indexed for `query`: the first belongs in `sender`, and the second finds a `container_id` with `containers`. Sender names are looked up for every word, in an answer with or without hits: a name that some text holds as well, such as the one that signs a mail, finds only that text in `query`, and the person's items in `sender`. Container names are looked up for the words in `words_in_no_text` only: a word that a text holds is found by `query` already, also where a mail thread is named by its subject.
- `would_match` is present when the answer has no hit. Each entry is a change to the request that alone gives at least one keyword match: `{"mode": "any"}`, `{"category": "noise"}`, or `{"without": [argument]}` for one filter argument of the request. When no single change matches, it holds the first combined change that does: the request without all of its filter arguments, then that with `mode` `any`, then that with `mode` `any` and `category` `noise`. A change names `category` only as `noise`, which a request without it leaves out, so the last two together search every category.
- In an answer with no hit, `would_match` is absent exactly when `words_in_no_text` lists every word of the query, since the last combined change matches whenever a word is in some text. That answer means that nothing the scope sees holds a word of the query in a title, a text or an attachment name, under any change of the request. A query with no word that the index searches, such as punctuation alone, gets an answer with no hit and none of these fields.
- `msgarc search` prints the same facts under its empty result.

### Consequences

- Good, because a client reads the cause in the names of arguments, and a subject that only a hidden item holds reads exactly as a subject nobody wrote about.
- Good, because `hits`, the audit count and the evaluation keep their meaning.
- Good, because the names beside a word and the senders that `sender` with the word selects come from one resolution, so they cannot disagree.
- Bad, because a client pays one more call to see what a change finds. The looser hits were left out so that no hit shows what the request excluded.
- Bad, because an answer costs one more index lookup for each word of the query, unless a hit under `all` matched by keyword, and an answer without hits up to 13 more. A request with a word or a `sender` costs one pass over the sender names the scope sees, which the connection keeps for later requests until the archive or the scope changes, and an answer with a word in no text one pass over the container names. Each lookup reads past hidden matches as a search does. An answer is as slow as its hidden matches are many, as it was before; a scope is no boundary inside one account ([Scopes and restrictions](../design/mcp.md#scopes-and-restrictions-r26)).
- Bad, because a word is looked for as written. `그린물류` in no text says nothing of `그린 물류`.
- Bad, because an answer that was empty is now an error for a name that does not exist, a sender's included. This is a breaking change of the MCP contract and of `msgarc search`.

### Confirmation

Tests over the tool answers: each cause above gives its field or its error; for every word that an answer lists in `words_in_sender_names`, its names without `more` are the senders of every page of the listing with the word as `sender`, in a scope that sees everything and in one that does not; a word that only a hidden item holds, a sender or a container that only hidden items have, and a hidden source give the answer of a missing one, byte for byte, also where a hidden sender's name holds a visible sender's name that the query names, and where only a hidden text holds a word that a visible name holds inside a part; an address in `recipient` gives the same answer whether a mail went to it or not in a scope without `show_addresses`. The agent part of the evaluation, before and after, on the `hidden` questions.

## Pros and Cons of the Options

### A count for each term and for each filter

- Good, because a count also says how much a change would find.
- Bad, because an exact count of a common word reads every match, so the count needs a cap and a second form for "at least".
- Bad, because the client works the cause out of a table.

### The hits of the nearest looser request

- Good, because a client that asked too narrowly has its answer without another call.
- Bad, because an answer that found nothing grows to thousands of characters, most of them beside the point when the subject is absent.
- Bad, because the answer then shows items the request excluded, such as another sender's, next to the marker that says so.
- Bad, because the order in which the request is loosened becomes part of the contract.

### A sentence of advice

- Good, because nothing is simpler to add.
- Bad, because a client cannot send a sentence as arguments, and a test can only compare its wording.

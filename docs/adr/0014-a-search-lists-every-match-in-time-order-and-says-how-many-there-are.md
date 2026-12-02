---
status: accepted
date: 2026-12-02
---

# A search lists every match in time order, and says how many there are

## Context and Problem Statement

`search` is the only tool that finds items by word or by person, and it answers with the best matches: at most 100 keyword candidates by BM25, shown as windows around them. Three kinds of question get a wrong answer from that, with nothing in the answer to say so. Measured on synthetic corpora: for "when did we first talk about X", a search for `예약` at the default limit marks matches from 09-12 to 10-19 while the matches span 09-05 to 11-10; for a word with 162 matches no `limit` reaches the latest one; for "how many times", the answer carries 132 marked lines for 100 items out of 162. A question without a word, "what did P send in October", cannot be asked at all: `query` is required, and the way round is `containers` and one `range` per container. How does a client get the first and the last match with certainty, every match once, their number, and the items of a person or a time span without a word?

## Decision Drivers

- The tool set stays at five tools, and a call that was valid means what it meant (IC2, R17).
- A model that has read only the tool descriptions picks the right call. In the probes, models passed `order` and `sort` to `search`.
- Nothing an answer, a cursor or a count says depends on a hidden item (R26); a scope without `show_addresses` cannot test for an address (R34).
- One call has a stated bound on its work.
- Semantic search has no notion of every match: it always has a nearest chunk.

## Considered Options

- `search` takes an order, pages in time order, and takes a request without a query
- `range` reads across containers with the filters of `search`
- A sixth tool that lists items
- Only a sign on a `search` answer that it is a sample

## Decision Outcome

Chosen option: "`search` takes an order", because it is the argument models already guess, every existing call keeps its answer, and the fields that say why a search found nothing ([ADR 0013](0013-a-search-that-finds-nothing-says-what-would-match.md)) apply to it unchanged.

- `search` takes `order`: `relevance`, `oldest` or `newest`. With a `query` the default is `relevance`, the ranking as it was. Under `oldest` and `newest` the hits are the items that the words and the filters select, by keyword only, each once, in time order across containers. A hit is then one item: its `lines` hold that item alone, and `context` reads around it.
- `query` may be left out, or be blank, when the request sets a filter argument. The request then lists the items its filters select, `newest` first unless `order` says `oldest`. A request with neither a query nor a filter is a tool error. `order` `relevance` without a query is a tool error. Its `would_match` holds only the single changes that leave a filter: `{"category": "noise"}`, or `without` one filter argument. A combined change of [ADR 0013](0013-a-search-that-finds-nothing-says-what-would-match.md) would leave out the filters that are the whole request and list items unrelated to it, so a listing whose single changes all fail answers with `matches` `{"total": 0}` and no `would_match`. A probe of a listing reads as the first page of the changed listing would and has its bound, so a probe never checks more rows than a page.
- A time order pages: the answer carries `next_cursor` when more may follow, and `cursor` reads on. The cursor is a position in time order, so a page shows each item once whatever is ingested between calls. `limit` is 50 by default and at most 200 in time order, as in `range`. A `cursor` with `order` `relevance`, or one that another order or tool returned, is a tool error.
- Every answer whose request selects items by keyword or by filters alone carries `matches`: `{"total": n}`, the number of items the words and the filters select, or `{"at_least": n}` when the count stopped at its bound. It is absent when the request has no word that the index knows, and on a page read with a `cursor`, whose count the first page gave. A search by relevance shows a sample when `total` is larger than the items its hits mark.
- A page in time order can hold fewer hits than `limit`, or none, and still carry `next_cursor`: the daemon stops a call after it has examined a bounded number of items.
- Time order does not search by meaning. The answer's `semantic` is `disabled`.
- `range` stays the tool that reads one container as it was, every category included. `msgarc search` takes `--order` and `--cursor`, and a search without words.

### Consequences

- Good, because the first and the last match, the number of matches, and a person's items in a time span each take one call.
- Good, because a search by relevance now says how many items it chose from.
- Bad, because `search` has two kinds of hit: a window by relevance, a single item in time order.
- Bad, because a listing by `recipient` or `folder` checks each item of the time span in the daemon, as a search does, so a page can come back short or empty. A `sender` resolves to names that the statement selects ([ADR 0013](0013-a-search-that-finds-nothing-says-what-would-match.md)), so a page by sender fills, but SQLite still reads every item of the time span to find a rare sender's items; an index on the sender name would bound that and is not added here.
- Bad, because a count above the bound is only a lower bound. A client narrows `from` and `to` and adds the counts.
- Bad, because "first" is the first keyword match: an earlier message that says it in other words is not found in time order.

### Confirmation

Tests over the tool answers: the earliest and the latest of a word's matches come first under `oldest` and `newest`, beyond the 100 candidates of a ranking; reading on with `next_cursor` gives every match once without a gap, also with an ingest between two pages; `matches` equals the number of items the pages hold; a request without a query lists the items of a sender in a time span; a hidden item changes no hit, cursor or count (an archive and its twin without the hidden items answer alike, with a bound of a few items injected); an address in `recipient` gives the same answer whether a mail went to it or not in a scope without `show_addresses`. The agent part of the evaluation on questions of these three kinds, before and after.

## Pros and Cons of the Options

### `range` reads across containers

- Good, because `range` already pages in time order, so every match once has one shape of line.
- Bad, because a model looks for items with `search` first and learns of `range` from an error.
- Bad, because the answer of every existing `range` call changes shape, to carry the container of each line.
- Bad, because two tools would then take the same ten arguments.

### A sixth tool

- Good, because neither `search` nor `range` changes.
- Bad, because it changes the tool set that clients list (IC2), which [ADR 0012](0012-long-texts-show-the-match-and-are-read-on-with-an-offset-of-context.md) already declined.

### Only a sign that the answer is a sample

- Good, because it is one field.
- Bad, because the client then knows its answer may be wrong and still has no call that gives the right one.

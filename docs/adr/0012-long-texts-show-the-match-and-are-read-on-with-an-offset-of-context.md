---
status: accepted
date: 2026-12-01
---

# Long texts show the part that matched, and are read on with an offset of context

## Context and Problem Statement

A line of an answer shows at most 4,000 characters of an item's text, so that an answer of many lines stays within its 100,000 characters ([Limits](../design/security.md#limits)). It always showed the first 4,000. A mail body is stored up to 1,000,000 characters and is indexed whole, so a search finds words that no answer can show: a term at character 9,000 of a 12,000-character mail returns the first 4,000 characters and `truncated: true`, and no tool returns the rest. A client cannot read the part it was sent to, nor cite it. Where does a long text show what matched, and how does a client read the rest of it (R44)?

## Decision Drivers

- The tool set and the meaning of the existing arguments stay (IC2, R17): a call that was valid means what it meant.
- The limits of a line and of an answer stay.
- Every read applies the scope filter.
- A line alone says which part of the text it holds and how to read on.

## Considered Options

- A sixth tool that reads the text of one item from an offset
- An optional `offset` argument of `context`
- An excerpt around the match, without a way to read on
- A larger limit for a line

## Decision Outcome

Chosen option: "An optional `offset` argument of `context`", because it lets a client read every character of a text with the tools it has, and a call without it answers as before.

- A line whose text is not the whole text of its item carries `text_offset`, the character its text starts at (absent at 0), `next_offset`, the `offset` that reads on after it (absent at the end of the text), and `text_chars`, the length of the whole text. It is marked `truncated`, which keeps its meaning: the line does not show all of the item. Characters are counted as the 4,000 are, in Unicode scalar values.
- A `search` line that matched by keyword and whose text is longer than a line holds shows the part around the first place a term of the query occurs, from 400 characters before it. The place is looked for in the text as normalized for the index. When the text holds no term, because the title matched, the line starts at 0.
- `context` takes `offset`, 0 by default, for the text of the reference item. The other lines start at 0, also with `thread`. An offset at or past the end of the text is a tool error that gives the length of the text; a hidden item gets the error of a missing one, whatever the offset.
- `range` takes no new argument. Its lines carry the same fields, and a client reads on with `context`.
- `msgarc context` takes `--offset`.

### Consequences

- Good, because a client reads a text of any length, 4,000 characters per call, and a hit shows the words that made it a hit.
- Good, because a call without `offset` stays valid, and a client that ignores the new fields still gets a valid line.
- Bad, because a client that read the start of a long text in a search line now gets another part of it.
- Bad, because a semantic hit on one piece of a split item still shows the start of the item. The character range of a piece is not stored, and the query path does not hold the chunk settings that would rebuild it. Storing the range with the chunk, or passing the settings to the queries, would let the line show the piece.
- Bad, because a 1,000,000-character mail takes 250 calls to read whole.
- Bad, because each search line that matched in a long text normalizes that text once more to find the match.

### Confirmation

Tests over the tool answers: a term at character 9,000 of a 20,000-character text is in the line, also behind decomposed Hangul, behind characters that normalization lengthens, and where normalization depends on the characters around the term (a final sigma, a vowel sign written as two characters); the `next_offset` of each line read through `context` gives the whole text without gap or repeat; an offset past the end and a hidden item are tool errors; `msgarc context --offset` reads on.

## Pros and Cons of the Options

### A sixth tool

- Good, because reading a text is kept apart from reading what surrounds an item.
- Bad, because it changes the tool set that clients list and that the tool descriptions explain.

### An excerpt only

- Good, because no argument is added.
- Bad, because the rest of the text stays unreadable: a second match in it, or a question about another part, has no answer.

### A larger limit

- Good, because it changes a constant.
- Bad, because every long line grows the answer toward its 100,000 characters, which then holds fewer hits, and a text longer than the new limit still cannot be read.

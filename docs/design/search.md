# Search

## Procedure

1. Turn the filters (source, source kind, container, sender, time range) into conditions (R7, IC4). A `sender` becomes the sender names that hold it before anything is searched ([Senders](#senders)). Deleted items are always excluded. Items with a restriction that the scope does not allow are also always excluded (R26). Without a `category` argument, items of the class `noise` are excluded too; with one, only the categories it names are searched (R43). A chunk has one category, so the condition is the same for both halves: a chunk made before the category of one of its items changed is judged by its items and left out when one of them does not meet it. The other conditions on an item, the time range, `sender`, `recipient` and `folder`, hold for a chunk when one of its items meets all of them at once. A chunk whose items meet them only one by one, as an item of the sender before the period and an item of another sender in it, is left out, and so is a chunk whose span overlaps the period with no item in it.
2. Run keyword search and semantic search, one after the other.
   - Keyword: [Query translation](indexing.md#query-translation) → `items_fts` MATCH → top 100 items by BM25. The index holds the title, the text and the attachment names of each item ([What is indexed](indexing.md#what-is-indexed)). Chunks are not used.
   - Semantic: runs only when embedding is turned on. The query vector is looked up in the cache and, if absent, requested from the endpoint. With that vector, the top 100 chunks are obtained following the order in [Vector index](embedding.md#vector-index).
   - If the query vector is not obtained within `query_timeout_ms`, the response uses keyword results only and sets `semantic` to `unavailable`.
3. Determine the fusion units. If a keyword item belongs to a chunk, that chunk is the unit; if it does not, that single item is the unit. When one item is split into several chunks, as with a long mail, the chunk with the smallest `part_no` is used.
   - The keyword rank of a unit is the highest rank among the items that belong to it. Several items of the same chunk do not take up several rank positions.
   - Chunk units with the same `text_hash`, such as the same message in two threads of one name on one day, are merged into one. The merged unit takes one place in each ranking, the best of its chunks, and it is the chunk that comes first in keyword order, else in semantic order, that gives its lines and anchor.
4. Fuse the two rankings with RRF (k = 60). The two rankings have equal weight. If there is no semantic ranking, the keyword ranking is the result as is.
5. Make hits from the units in the order of the ranking until there are `limit` of them. For a chunk unit, the lines are the items of the chunk; for an item unit, the lines are that item and the 2 items before and after it in the same container. Items matched by keyword are marked. `anchor_item_id` is the highest-ranked item among those matched by keyword. If no item is matched by keyword, it is the first item of the unit, in container order, that meets the time range, `sender`, `recipient` and `folder` of the request.
   - A unit whose anchor is already a line of an earlier hit makes no hit: its rankings join that hit's `matched`, and it does not count toward `limit`. A unit whose anchor is not shown yet makes a hit of its own, even when its lines overlap an earlier hit. So no hit grows past its window, and a conversation in which many items in a row match takes one hit per window, not every place of the limit. This holds with and without semantic search.
   - The units come from the top 100 keyword items and the top 100 chunks, so a search whose units fold into fewer than `limit` hits returns fewer.
6. Say what the items the scope sees hold of the request (R45, [ADR 0013](../adr/0013-a-search-that-finds-nothing-says-what-would-match.md)). A word is a whitespace-separated word of the query as written that [Query translation](indexing.md#query-translation) gives a term, each once, in query order. Each lookup is the keyword search of step 2 with the conditions of step 1, read in no order up to the first item it keeps, so hidden and deleted items count for nothing (R26), and the `recipient` of a request matches addresses only where the scope shows them (R34).
   - `words_in_no_text`: each word alone, without the filters of the request, in every category. Not looked up under `all` when a hit matched by keyword, since that hit holds every word. The lookup searches the index, so a word that only an attachment name holds is not listed.
   - `words_in_sender_names`: every word that the sender name of a visible item holds, compared as `sender` compares ([Senders](#senders)), in an answer with or without hits and whether or not a text holds the word, such as `민수` of `김민수팀장` or `태민` of `구태민과장` beside another sender's text that mentions `태민`. Each word comes with the names that it resolves to as `sender`, as `{"word": "이사", "names": ["바른이사 견적팀", "한빛이사센터"]}`, in query order. The names that the word is come first, then the others, each group sorted by the normalized name and then the stored name. At most 5 are shown, with `"more": true` where the word resolves to more. A name longer than 200 characters is cut to its first 200, a part of the name that still selects it as `sender`. So a word without `more` lists exactly the senders that `sender` with it selects, in any category, and a client that follows the names misses none of them. A common noun of the texts is listed where a company's name holds it, as `이사` is for `한빛이사센터`; the names tell a person's name from a word in the name of a company, which the word alone does not. They come from the names of the scope, so a hidden sender's name never shows. A name that a text holds as well, such as one that signs a mail, finds only that text in `query`; `sender` finds the person's items.
   - `words_in_container_names`: the words of `words_in_no_text` that are part of the name of a container that holds a visible item. A word that a text holds is found by `query` already, also where a mail thread is named by its subject, which is indexed as its title.
   - Names and words are normalized as the `sender` filter normalizes them, so a word listed there works as `sender`, or as the `query` of `containers`.
   - `would_match`, only when the request found nothing: the answer has no hit, the request no `cursor` and the answer no `next_cursor`. It is the request with one change at a time, by keyword alone, or by the filters alone for a request without a query. The single changes are `mode` `any` where the request asked `all` with two words or more, `category` `noise` where it named no category, and leaving out each filter argument it set, in the order `source`, `kind`, `container_id`, `sender`, `recipient`, `folder`, `category`, `from`, `to`. Every single change that matches is listed in that order. When none matches, a request with a query tries three combined changes, and the first that matches is the only entry: leaving out every filter argument; that with `mode` `any`; that with `mode` `any` and `category` `noise`. A change that equals the request or an earlier change is not tried again. The last two search every category of every visible item under `any`, so none of them matches only when no title, text or attachment name holds a word. A request without a query tries no combined change, and no single change that leaves it without a filter, which `search` refuses ([Without a query](#without-a-query)).
   - The four fields look at the items of the file that answers the request, not at the cold sources a search covers ([Cold archive](cold-archive.md#queries)). In a search that names no source, no container and no cursor, a word that only the texts of a cold source hold is listed in `words_in_no_text`, a sender name or a container name that only a cold source has is listed nowhere, and `would_match` names no change that finds items in a cold source alone; `cold` names the cold sources that may hold matches. A search that names a cold source looks at its index file alone.

7. Count the items the request selects (`matches`, [Matches](#matches)).

Weights and a reranker model are not included. If the evaluation query set (U3) shows that the fused results fall short, the weights are then opened as configuration, and if a served reranker model is available, a step that applies it to the top candidates is considered.

## Cost of step 6

An answer adds at most one lookup per word, 32 at most (`MAX_QUERY_WORDS`), and none under `all` when a hit matched by keyword. An answer without hits adds at most 13 more lookups, 10 single changes and 3 combined ones. Two passes over names come with them: the pass over every visible item for its sender name, which a request with a word or a `sender` makes once unless its connection kept the names ([Senders](#senders)), and one over every container for its first visible item, only when a word is in no text. A lookup stops at the first item it keeps, so its worst case is a request whose matches the per-row checks of `recipient`, `folder` or a long word all refuse, or that only hidden items hold: it reads every match of its terms, as the search of that request does before it sorts them. The names are compared after normalization, which runs once per distinct sender name and once per container.

A term whose phrase is weaker than the term, one that starts with a single CJK character such as `제1` or holds a CJK run of three characters or more ([Query translation](indexing.md#query-translation), rules 3 and 5), is checked against the title, the text and the attachment names of each match of its phrase. That check reads and normalizes the text. The phrase of `제1` is `"1"`, which a date or a time in nearly every text holds, so the keyword search of such a word reads the text of every match of `"1"` until it keeps 100, and one that finds nothing reads them all. No bound stops it in the archive: a bound such as the 1,000 texts a pass over a cold source reads ([Cold archive](cold-archive.md#queries)) would let the search miss the items past it. One request reads the text of an item once for its words: the keyword search, the count, the lookup of `words_in_no_text` for a query of that one word, and each change of `would_match` that keeps the mode share the outcome of each check, and the changes to the other mode share theirs. The lookup of each word of a query of several words checks the texts again, once per word.

Measured with 200,000 items in 20,000 containers from 300 senders, a tenth of the items hidden from the scope, with a dev build (median of 9 runs after one warm-up, file DB):

| Request | Before | After |
|---|---|---|
| A common word, with hits | 56 ms | 54 ms |
| Two words under `any`, one in no text, with hits | 60 ms | 247 ms |
| Two words in no text | 0.1 ms | 198 ms |
| Five words of which no item holds two | 1.0 ms | 100 ms |
| A common word and a `sender` that matches no one | 103 ms | 335 ms |
| The same with `source`, `kind`, `from` and `to` as well | 104 ms | 667 ms |

The name passes take most of the time an empty answer adds: 94 ms for the distinct sender names, which reads every visible item, and 99 ms for the container names, of which 73 ms normalize 20,000 names. Each lookup that kept a `sender` read every match of the word, about 80 ms for a word in one item of eight, before a `sender` became a condition of the statement; a `sender` that matches no one is now a tool error. An index on `items.sender_name` would let the sender pass read one visible item per distinct name instead of every item, and a stored normalized container name would leave the container pass its 26 ms of SQL; neither is added. The table was measured while the container pass ran for every word of an answer without hits; a request whose words are all in some text no longer pays it.

## Senders

A `sender` names people by a part of their name, as the lines of hits show it. Before anything is searched, one pass reads the distinct sender names of the visible items that are not deleted, of every source the scope sees and every category, and the request's `sender` resolves to the names that hold it: both normalized as for the index ([Normalization](indexing.md#normalization)), compared as a part, so neither case, width nor Unicode form matters. The statement of the search, of the count and of each probe of `would_match` then selects the items whose stored sender name is one of them, beside the other conditions of step 1. A part that two names hold, such as a family name, selects the items of both. The pass runs at most once per call, where the request names a sender or its query has a word, and the same names answer `words_in_sender_names` (step 6). A connection keeps the names of its last pass with `PRAGMA data_version` and the connection's `total_changes()`, both read in the snapshot of the pass, and with the visible sources and the blocked restrictions of the scope. A later call on that connection uses the kept names when all four are the same: `data_version` changes when another connection commits, and `total_changes()` when this one writes, so the names are those the pass would read. Any other call runs the pass and keeps its names instead.

- A `sender` that no name holds is a tool error: `there is no sender whose name holds "X"; sender matches a part of the name as the lines of hits show it`, with the value as the request wrote it. It lists no names. A sender whom only hidden or deleted items have gets the same error, byte for byte (R26).
- A sender whose items are all in another source, category or time span is no error: `would_match` names the change that finds them.
- A sender whose items are all in cold sources is no error where the search covers them, that is, names no source, no container and no cursor ([Cold archive](cold-archive.md#queries)): when no name of the archive holds the `sender`, one more pass reads the sender names of the visible items of each cold source that the scope sees, from its index file, and the `sender` resolves to those that hold it as well. It then selects no item of the archive, and `cold` names the sources where it selects some. A `sender` that a name of the archive holds opens no index file for it.
- A `sender` that is blank once normalized, such as an empty string, whitespace or a zero-width space, is a tool error: `sender "" is blank; a sender needs a part of a name, as the lines of hits show it`. It holds no part of a name, and as a part it would select every name, or every name with a space. It is refused by relevance, in time order and without a query alike.
- The rows of other senders never reach the per-row checks, so they count neither toward the bound of a page nor toward that of a count.

## Time order

With `order` `oldest` or `newest`, a search lists every item that the words of the query, by keyword, and the filters select, each once, in time order across containers, a page per call (R47, [ADR 0014](../adr/0014-a-search-lists-every-match-in-time-order-and-says-how-many-there-are.md)).

- The items are those the keyword search of step 2 finds without its 100 candidates: the conditions of step 1 and the per-row checks. Semantic search has no notion of every match, so a time order does not search by meaning and the answer's `semantic` is `disabled`.
- The order is `(ts_ms, seq, id)`, the order of a container in `range` and `context`, across containers: an item without `seq` comes before one with it at the same time, and the id breaks every tie.
- A hit is one item: its `lines` hold that item alone, with `hit: true`, it is the `anchor_item_id`, `ts_start` equals `ts_end`, and `matched` is `["keyword"]`. A text longer than a line shows the part that matched, as by relevance. `context` reads around it.
- The answer carries `order` and, where more may follow, `next_cursor`: `so:` or `sn:` and the place of the last item the page examined. `cursor` reads on after that place, so an item ingested between two pages shows once if it comes after the place and not at all if it comes before, and no item that was there is repeated or skipped. The cursor names a place, not state of the daemon, and gives the order when `order` is absent.
- A page stops at `limit` hits or after it has examined 10,000 rows, as a count does ([Matches](#matches)). A page that stops at the bound can hold fewer hits than `limit`, or none, and carries `next_cursor` at the last row it examined. Hidden and deleted items, and the items of senders other than those a `sender` names, never reach the bound, so where a page ends depends on visible items alone (R26). A read ends at the first answer without `next_cursor`.
- A page read with a cursor carries no `matches`. Nor does it carry `would_match`, and nor does a page that reads on: only an answer without hits, without a cursor and without `next_cursor` has found nothing.
- With words, SQLite reads every match of the terms from the index, joins each with its item and sorts those after the cursor by time; the time of the cursor is a range condition, so the sort holds only what comes after it.

### Without a query

A request without `query`, or with whitespace only, lists the items its filters select (R48): what a sender, a recipient, a folder, a category, a container, a source or a time span holds, across containers. It is a time order, `newest` unless `order` says `oldest`, with every rule above: a page per call, `next_cursor`, `matches` and the bound. A hit has `matched` empty and its line no `hit`, since nothing was searched by word. `noise` is left out unless `category` names it, as in every search (R43), while `range` and `context` show every item. A request with neither a query nor a filter is a tool error, and so is `order` `relevance` without a query. The error of a request that gives a `cursor` alone says to pass the cursor with the arguments of the request that returned it.

- The listing reads the items in time order from the index on the time, from `from`, `to` or the cursor, and checks `recipient` and `folder` on each row in the daemon, so those rows count toward the bound. The names of a `sender` are a condition of the statement, so a page of a listing by a sender fills whoever wrote between her items. SQLite still reads every item of the time span to find them: a listing by a sender who wrote little reads the whole span on its first page. An index on the sender name would bound that and is not added. Narrowing `from` and `to` narrows what it reads. A listing of one container reads the index on the container and the time, in order; a listing of several containers reads their items after the cursor and sorts them on each page.
- `would_match` holds the single changes of step 6 that leave a filter: `{"category": "noise"}`, or leaving out one filter argument. It holds no combined change: the filters are the whole of a listing, so a change that leaves out all of them lists items unrelated to the request. A probe reads as the first page of the changed listing would, in the order of the request, and examines at most 10,000 rows, as a page does. A change whose first item lies past them is not named, so the first page of a change that is named holds an item. A `sender` always names someone ([Senders](#senders)), so `{"without": ["sender"]}` beside another filter says that the people it names have no item under the other filters. Alone, a `sender` whose items are all `noise` names `{"category": "noise"}`.

## Matches

An answer carries `matches`, the number of visible items that the words of the query, by keyword, and the filters select ([ADR 0014](../adr/0014-a-search-lists-every-match-in-time-order-and-says-how-many-there-are.md)). It counts what the keyword search of step 2 would find without its 100 candidates: the conditions of step 1, the per-row checks of `recipient`, `folder` and of short and long terms, in no order. Items found by meaning alone are not counted. `matches` is absent where the query has no word that [Query translation](indexing.md#query-translation) gives a term, as for a query of punctuation alone.

- The count examines at most 10,000 rows (`search::MAX_EXAMINED`). A row is examined when the SQL conditions let it through to the per-row checks, so hidden and deleted items, and items of another source, container, time, category or sender, never count toward the bound (R26). A row that the per-row checks refuse does count, so a count with `recipient` or `folder` stops after 10,000 items of the time span, whatever they hold. A count by `sender` alone is exact up to 10,000 of that sender's items.
- A count that ends within the bound is `{"total": n}`. One that stops there is `{"at_least": n}`: the items it kept among the rows it examined, or the items the hits mark with `hit`, whichever is more. A client that needs the exact number narrows `from` and `to` and adds the counts.
- A search by relevance whose `total` is larger than the items its hits mark shows a sample: the hits come from the 100 best keyword candidates and the 100 nearest chunks.
- `matches` counts each copy of a text. Where semantic search ran, chunk units of one `text_hash`, such as the same message in two threads of one name on one day, are one hit whose lines are the items of one of those chunks (step 3 of the [Procedure](#procedure)), so the copies that the words select in the other chunks are counted, and no line shows them unless another hit does. Without semantic search, and in time order, copies are not merged.
- An ingest between two calls can change the count; each answer counts the archive as that call saw it.

## Cost of `matches` and time order

Measured with 200,000 items in 20,000 containers from 300 senders, a tenth of the items hidden from the scope and one in twenty `noise`, with a dev build (median of 9 runs after one warm-up, file DB; before and after alternated three times, and the table gives the middle of the three). The common word is in one visible item of eight, 21,405 items, and the sender in one of 300.

| Request | Before | After |
|---|---|---|
| A common word | 56 ms | 69 ms |
| A common word, `limit` 50 | 64 ms | 76 ms |
| A common word and a `sender` | 106 ms | 131 ms |
| Two common words under `any` | 106 ms | 109 ms |

The count adds about 13 ms to a search for a common word, where it stops at its bound, and about 25 ms where it checks the `sender` of each row in the daemon. Under `any` it adds 3 ms: the change that let the count share the scan of the search also stopped a row from asking the index again when every term is one the index matches exactly, which saved about 13 ms. The time of a count is SQLite's: the rows come from the doclist of the index, each joined with its item. An SQL `COUNT` over the same statement, for requests without a per-row check, took 2.5 ms less and is not used.

Pages in time order, on the same archive; the first page carries the count:

| Request | Time |
|---|---|
| A common word, first page, `oldest` or `newest` | 49 ms |
| The same, `limit` 200 | 55 ms |
| A common word, page 200 of 428 | 31 ms |
| A common word, page 420 of 428 | 28 ms |
| A common word in one month, first page | 50 ms |
| A common word and a `sender`, first page (35 hits, then `next_cursor` at the bound) | 87 ms |

A later page costs what reading the matches of the word from the index costs, about 28 ms for 24,000 rows with the hidden ones, whatever the cursor: the time of the cursor narrows the sort, not the read.

Listings without a query, on the same archive; the month holds 38,242 visible items besides `noise`, the sender one in 300 of them, the rare sender 16 items in all:

| Request | Time |
|---|---|
| A month, first page | 14 ms |
| A month, page 100 | 3 ms |
| A sender in a month, first page (32 hits, then `next_cursor` at the bound) | 66 ms |
| The same, second page | 40 ms |
| A rare sender, no time span, first page (1 hit) | 63 ms |
| The same, page 8 (no hit) | 36 ms |
| A sender that matches no one, in one day | 88 ms |

A page of a listing by sender costs its 10,000 examined rows, about 25 ms of them in the per-row check of the name. The count of a first page examines another 10,000 rows. A listing that finds nothing pays for `would_match`. For a sender that matches no one in one day, leaving out `from` and leaving out `to` each give a probe that checks the name of 10,000 rows, the bound of a page; before the probes of a listing had that bound, they checked the name of every item of the archive, and the request took 506 ms. On an archive of the same size where one container holds 100,000 items, a listing of that container takes 17 ms for its first page and 2 ms for page 100, and with a `sender` 65 ms; when one container was a condition on a list, SQLite sorted the items of the container after the cursor on every page, 117 ms, 103 ms and 152 ms. Two containers, one of them that one, still take 118 ms a page. Before the statement kept SQLite off the index on the source, which every visible item matches, a month took 102 ms and a sender in a month 142 ms: SQLite read every item of the source and sorted them.

The tables above were measured while the daemon checked `sender` on each row.

## Cost of senders

The pass over the sender names ([Senders](#senders)) on the same archive, with a dev build (median of 9 runs after one warm-up; before and after alternated three times, and the table gives the middle of the three). The sender is one of 300, with 131 visible items in the month; the rare sender has 16 visible items in all.

| Request | Before | After |
|---|---|---|
| A common word, by relevance | 68 ms | 161 ms |
| A common word and a `sender` | 130 ms (`at_least` 35) | 142 ms (`total` 78) |
| A sender in a month, first page | 65 ms (32 hits) | 128 ms (50 hits) |
| The same, second page | 39 ms (36 hits) | 110 ms (50 hits) |
| The same, every page | 4 calls, 185 ms | 3 calls, 342 ms |
| A rare sender, no time span, every page | 18 calls, 634 ms | 1 call, 281 ms |
| A sender that no one has, in one day | 88 ms | 94 ms, a tool error |

The pass takes 93 ms alone (median of 9): it reads every visible item to find 298 distinct names. That is what a request with a word or a `sender` adds, so a search for a common word takes 2.4 times as long as before, and a listing by a sender pays it on every page: a sender who wrote much is read in fewer calls that each cost more. The rare sender's one call is the pass, the page, which walks the index on the time through every visible item (114 ms), and the count, which scans them (73 ms), each timed alone on its statement.

The table above was measured while every call ran the pass. A read connection now keeps the names ([Senders](#senders)), so a call pays the pass only after a write or after a call of another scope on the same connection. Measured on the same archive, on one connection, median of 9 runs after one warm-up call; before and after alternated three times, and the table gives the middle of the three. A first call follows a commit of another connection, as a search does after an ingest:

| Request | Every call runs the pass | Kept names |
|---|---|---|
| A common word, by relevance, later call | 160.8 ms | 67.5 ms |
| The same, first call | 161.0 ms | 161.7 ms |
| A common word and a `sender`, later call | 141.6 ms | 48.6 ms |
| The same, first call | 141.6 ms | 142.4 ms |

A later call saves the 93 ms of the pass, and a search for a common word takes what it took before a `sender` was resolved (68 ms). A first call adds the read of `PRAGMA data_version` to the pass, within the spread of the runs (159.6 ms to 186.2 ms). The daemon has four read connections, so after a write each of them pays the pass once, and a read of many pages by a sender pays it at most once per connection while nothing is written.

## Result format

```json
{
  "semantic": "ok",
  "matches": {"total": 162},
  "hits": [
    {
      "anchor_item_id": 48213,
      "matched": ["keyword", "semantic"],
      "source": "chat-main",
      "kind": "chat",
      "container": {"id": 7, "name": "Family chat"},
      "ts_start": "2026-11-27T19:30:00+09:00",
      "ts_end": "2026-11-27T19:41:00+09:00",
      "lines": [
        {"item_id": 48213, "source_item_id": "r1:8812", "ts": "2026-11-27T19:35:00+09:00", "sender": "Hong Gildong", "text": "Sharing the weekly meeting materials", "hit": true}
      ]
    }
  ]
}
```

In time order, one item per hit:

```json
{
  "semantic": "disabled",
  "order": "oldest",
  "matches": {"total": 162},
  "next_cursor": "so:1795775700000:-9223372036854775808:48213",
  "hits": [
    {
      "anchor_item_id": 48213,
      "matched": ["keyword"],
      "source": "chat-main",
      "kind": "chat",
      "container": {"id": 7, "name": "Family chat"},
      "ts_start": "2026-11-27T19:35:00+09:00",
      "ts_end": "2026-11-27T19:35:00+09:00",
      "lines": [
        {"item_id": 48213, "source_item_id": "r1:8812", "ts": "2026-11-27T19:35:00+09:00", "sender": "Hong Gildong", "text": "Sharing the weekly meeting materials", "hit": true}
      ]
    }
  ]
}
```

- `anchor_item_id` is an item that can be passed as is to the `context` tool (see [Tools](mcp.md#tools)).
- Every line carries `source_item_id`, the `id` the plugin gave the item (a mail's Message-ID). `item_id` is a row of this archive and changes when the archive is built again; `source` with `source_item_id` does not, so a citation names those. The `search` tool description says so. Lines of `context` and `range` carry the same fields.
- A mail line carries `folder` and `recipients`, each `{role, name, address}` with `role` `to` or `cc`; `address` only in a scope with `show_addresses` (R34). A line lists at most 50 recipients and carries `truncated: true` when it had more. It cuts a recipient's name at 200 characters and an address at 320, and is then marked `truncated` too.
- A line carries `attachments`, the file names of the item's attachments, when it has any. A word of `query` finds an item by these names as it finds one by its text (R46). A line lists at most 50 names, each cut at 255 characters, and carries `truncated: true` when it left one out or cut one; a word still finds the item by a name its line leaves out. The content of an attachment is not indexed, and no tool returns it; `msgarc attachment` finds attachments and writes their originals to files ([plugins.md](plugins.md#originals-of-attachments)).
- A line carries `edited_at` when the source records when it last edited the item, and `reactions` when the item has any (R52, [ADR 0019](../adr/0019-items-carry-the-reactions-and-the-edit-time-their-source-shows.md)). `reactions` holds one entry per key, `{key, count, by, at, not_after}`: `key` as the source names it, `count` how many people reacted with it, `by` the names the source gave of them, `at` the earliest time the source gave for a reaction of the key, and `not_after` the earliest time the archive first stored a reaction of the key that has no time of its own, before which that reaction was made. At least one of `at` and `not_after` is present. A reaction counts at its time, or at its observation where it has none, and then at its place in the record that last stated it: keys are listed by their earliest reaction and names within a key in that order. A line lists at most 20 keys, and 20 names of a key; `reactions_more` counts the keys it leaves out. A line marks a reactor's name cut at 4,000 characters `truncated`. Reactions and the edit time are not searched.
- A line carries `title` when the item has one, `hit: true` when the item itself matched, and `truncated: true` when its text is not the whole text of the item or another field was cut. An answer that lost trailing hits to the size limit carries `truncated: true`.
- A line shows at most 4,000 characters of its item's text, and says with `text_offset`, `next_offset` and `text_chars` which part it shows and where `context` reads on ([Common rules](mcp.md#tools), R44). A line with `hit: true` whose text is longer shows the part around the first place a term of the query occurs in the text: from 400 characters before it, or the last 4,000 characters when the place is nearer the end. The place is looked for in the text as [normalized](indexing.md#normalization) for the index, and a term that does not occur whole is looked for by its runs of letters and digits. A line whose text holds no term, because the title or an attachment name matched, starts at 0, as every other line does. So does the line of a semantic hit on one piece of a split item: the character range of a piece is not stored.
- `semantic` is `disabled` when embedding is off or the request sets `semantic: false`, `unavailable` when the query vector cannot be had within `query_timeout_ms`, the model is marked as changed, or the embed stage has not run yet, and `ok` otherwise.
- A keyword item counts as the first chunk (lowest `part_no`) that holds it and has no hidden or deleted item; otherwise it is a unit of its own. The lines of a chunk unit are the chunk's items, with `hit` on the keyword matches; there is no per-chunk line limit beyond the 4,000 characters of each field and the 100,000 of the answer.
- The response size is limited to the characters in the table under [Limits](security.md#limits). An answer that would exceed them keeps the leading hits that fit and carries `truncated: true`. By relevance, a hit that is larger than an answer may be even as its only hit, as one whose lines carry many long reactions can be, is left out instead and named in `hits_too_large` as `{"anchor_item_id": n}`, in ranking order; the hits after it are kept as far as they fit, and the answer carries `truncated: true`. `context` with that `anchor_item_id` reads it, and leaves out the items farthest from it that do not fit. A page in time order keeps its first hit whatever its size.
- `matches` says how many items the words and the filters select, as `{"total": n}` or `{"at_least": n}` ([Matches](#matches)). It stands in an answer with or without hits, `{"total": 0}` in one that found nothing by keyword, and is absent on a page read with a `cursor`.
- `order` and `next_cursor` stand in an answer in time order ([Time order](#time-order)). A search by relevance has neither.
- `words_in_no_text`, `words_in_sender_names`, `words_in_container_names` and `would_match` say what the items the scope sees hold of the request ([Procedure](#procedure), step 6). Each is absent when it is empty. `words_in_no_text` can stand beside hits, under `any` and with hits found by meaning, and `words_in_sender_names` beside any hits; `would_match` stands only in an answer without hits. `words_in_sender_names` lists every word that a visible sender's name holds, so a common noun stands there with the name of a company that holds it, and its names show which. Whether an answer has a hit is decided before the size limit, so an answer whose hits were all cut or left out carries `truncated` and no `would_match`. In an answer to a query with no hit, `would_match` is absent exactly when `words_in_no_text` lists every word of the query: no item the scope sees holds any of them in its title, its text or the name of an attachment, so no change of the request finds one by keyword. The last combined change of step 6 makes this so, since it matches whenever some visible item holds a word. `words_in_sender_names` and `words_in_container_names` can stand beside it. Only a query with no word that [Query translation](indexing.md#query-translation) gives a term, such as one of punctuation alone, gets an answer with no hit and none of the four fields.
- An entry of `would_match` is the arguments a client changes in its next call: `{"mode": "any"}`, `{"category": "noise"}`, `{"without": ["sender"]}`, or a combination of them, such as `{"mode": "any", "without": ["container_id", "sender"]}`. `without` names arguments to leave out; leaving out `category` searches everything but `noise`. An answer that found nothing:

```json
{
  "semantic": "disabled",
  "hits": [],
  "matches": {"total": 0},
  "words_in_no_text": ["Gildong"],
  "words_in_sender_names": [{"word": "Gildong", "names": ["Hong Gildong", "Kim Gildong (Sales)"]}],
  "would_match": [{"mode": "any"}]
}
```

## Degraded behavior

The `semantic` field reports the state of semantic search.

| Value | Situation | Result |
|---|---|---|
| `ok` | Semantic search ran | Fused results |
| `unavailable` | Embedding is turned on, but the endpoint did not respond in time, the model changed, or the embed stage has not run yet | Keyword results only. Not treated as an error |
| `disabled` | Embedding is turned off (R23), or the request sets `semantic: false` | Keyword results only |

Recent items that are not embedded yet are matched by keyword only. They enter semantic search after the next embed stage.

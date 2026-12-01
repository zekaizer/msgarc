# Search

## Procedure

1. Turn the filters (source, source kind, container, sender, time range) into conditions (R7, IC4). Deleted items are always excluded. Items with a restriction that the scope does not allow are also always excluded (R26). Without a `category` argument, items of the class `noise` are excluded too; with one, only the categories it names are searched (R43). A chunk has one category, so the condition is the same for both halves: a chunk made before the category of one of its items changed is judged by its items and left out when one of them does not meet it.
2. Run keyword search and semantic search, one after the other.
   - Keyword: [Query translation](indexing.md#query-translation) → `items_fts` MATCH → top 100 items by BM25. Chunks are not used.
   - Semantic: runs only when embedding is turned on. The query vector is looked up in the cache and, if absent, requested from the endpoint. With that vector, the top 100 chunks are obtained following the order in [Vector index](embedding.md#vector-index).
   - If the query vector is not obtained within `query_timeout_ms`, the response uses keyword results only and sets `semantic` to `unavailable`.
3. Determine the fusion units. If a keyword item belongs to a chunk, that chunk is the unit; if it does not, that single item is the unit. When one item is split into several chunks, as with a long mail, the chunk with the smallest `part_no` is used.
   - The keyword rank of a unit is the highest rank among the items that belong to it. Several items of the same chunk do not take up several rank positions.
   - Units with the same `text_hash` are merged into one.
4. Fuse the two rankings with RRF (k = 60). The two rankings have equal weight. If there is no semantic ranking, the keyword ranking is the result as is.
5. Make hits from the units in the order of the ranking until there are `limit` of them. For a chunk unit, the lines are the items of the chunk; for an item unit, the lines are that item and the 2 items before and after it in the same container. Items matched by keyword are marked. `anchor_item_id` is the highest-ranked item among those matched by keyword. If no item is matched by keyword, it is the first item of the unit.
   - A unit whose anchor is already a line of an earlier hit makes no hit: its rankings join that hit's `matched`, and it does not count toward `limit`. A unit whose anchor is not shown yet makes a hit of its own, even when its lines overlap an earlier hit. So no hit grows past its window, and a conversation in which many items in a row match takes one hit per window, not every place of the limit. This holds with and without semantic search.
   - The units come from the top 100 keyword items and the top 100 chunks, so a search whose units fold into fewer than `limit` hits returns fewer.

Weights and a reranker model are not included. If the evaluation query set (U3) shows that the fused results fall short, the weights are then opened as configuration, and if a served reranker model is available, a step that applies it to the top candidates is considered.

## Result format

```json
{
  "semantic": "ok",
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

- `anchor_item_id` is an item that can be passed as is to the `context` tool (see [Tools](mcp.md#tools)).
- Every line carries `source_item_id`, the `id` the plugin gave the item (a mail's Message-ID). `item_id` is a row of this archive and changes when the archive is built again; `source` with `source_item_id` does not, so a citation names those. The `search` tool description says so. Lines of `context` and `range` carry the same fields.
- A mail line carries `folder` and `recipients`, each `{role, name, address}` with `role` `to` or `cc`; `address` only in a scope with `show_addresses` (R34). A line lists at most 50 recipients and carries `truncated: true` when it had more.
- A line carries `attachments`, the file names of the item's attachments, when it has any. The content of an attachment is not indexed, and no tool returns it; `msgarc attachment` finds attachments and writes their originals to files ([plugins.md](plugins.md#originals-of-attachments)).
- A line carries `title` when the item has one, `hit: true` when the item itself matched, and `truncated: true` when its text is not the whole text of the item or another field was cut. An answer that lost trailing hits to the size limit carries `truncated: true`.
- A line shows at most 4,000 characters of its item's text, and says with `text_offset`, `next_offset` and `text_chars` which part it shows and where `context` reads on ([Common rules](mcp.md#tools), R44). A line with `hit: true` whose text is longer shows the part around the first place a term of the query occurs in the text: from 400 characters before it, or the last 4,000 characters when the place is nearer the end. The place is looked for in the text as [normalized](indexing.md#normalization) for the index, and a term that does not occur whole is looked for by its runs of letters and digits. A line whose text holds no term, because the title matched, starts at 0, as every other line does. So does the line of a semantic hit on one piece of a split item: the character range of a piece is not stored.
- `semantic` is `disabled` when embedding is off or the request sets `semantic: false`, `unavailable` when the query vector cannot be had within `query_timeout_ms`, the model is marked as changed, or the embed stage has not run yet, and `ok` otherwise.
- A keyword item counts as the first chunk (lowest `part_no`) that holds it and has no hidden or deleted item; otherwise it is a unit of its own. The lines of a chunk unit are the chunk's items, with `hit` on the keyword matches; there is no per-chunk line limit beyond the 4,000 characters of each field and the 100,000 of the answer.
- The response size is limited to the characters in the table under [Limits](security.md#limits). An answer that would exceed them keeps the leading hits that fit and carries `truncated: true`.

## Degraded behavior

The `semantic` field reports the state of semantic search.

| Value | Situation | Result |
|---|---|---|
| `ok` | Semantic search ran | Fused results |
| `unavailable` | Embedding is turned on, but the endpoint did not respond in time, the model changed, or the embed stage has not run yet | Keyword results only. Not treated as an error |
| `disabled` | Embedding is turned off (R23), or the request sets `semantic: false` | Keyword results only |

Recent items that are not embedded yet are matched by keyword only. They enter semantic search after the next embed stage.

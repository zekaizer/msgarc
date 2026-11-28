# Indexing (FTS)

## Normalization

1. Remove zero-width characters (U+200B-U+200D, U+FEFF).
2. Apply NFKC per character, except that Hangul compatibility jamo (U+3130-U+318F) are left untouched. NFKC maps compatibility jamo to conjoining jamo, which would merge `ㅇㅏ` into `아` (verified by prototype).
3. Apply NFC to the whole text and lowercase it.
4. Collapse a repeated run of the same compatibility jamo to two (`ㅋㅋㅋㅋ` → `ㅋㅋ`).

## Tokenization

- Characters fall into three classes: CJK (Hangul syllables, compatibility jamo, Han characters, kana), word characters (all other alphanumerics), and separators (everything else).
- Each run of consecutive characters of the same class produces tokens.
  - CJK run: a run of length 1 yields that one character; a run of length 2 or more yields overlapping bigrams.
  - Word run: the whole run is one token.
- The tokens are joined with spaces and stored in the `title` and `body` columns of `items_fts`. The FTS5 table uses the built-in `ascii` tokenizer. It splits only at ASCII characters that are not letters or digits, and treats every other character as part of a token, so FTS5 stores the tokens of this module unchanged.
- `unicode61` is not used, because its character table is older than the one of the host: a letter that the host treats as part of a word may be a separator for `unicode61`. FTS5 then drops the token, and a query for that word becomes an empty phrase that matches nothing. The Phase 1 property test found this with U+19B0, a letter of the New Tai Lue script.
- A custom FTS5 tokenizer is not used: it needs FFI `unsafe`, and the database could no longer be opened without the extension, which conflicts with R9.

| Original text | Index tokens |
|---|---|
| `주간회의 자료 공유합니다` ("Sharing the weekly meeting materials") | `주간 간회 회의 자료 공유 유합 합니 니다` |
| `내일 회의를 3시에 합시다` ("Let's have the meeting at 3 tomorrow") | `내일 회의 의를 3 시에 합시 시다` |
| `USB케이블 가져와` ("Bring the USB cable") | `usb 케이 이블 가져 져와` |
| `ㅋㅋㅋㅋ 알겠어` ("lol, got it") | `ㅋㅋ 알겠 겠어` |

## Query translation

The input is split on whitespace into search terms. The rules below apply to each term, and the terms are combined with AND (default) or OR (`mode = any`).

1. Tokenize the term the same way as for indexing and turn it into a quoted phrase. Only alphanumerics and CJK characters survive in tokens, so FTS5 syntax characters in the input are neutralized.
2. If the last run is a CJK run of length 1, append `*` to the phrase.
3. If the first run is a CJK run of length 1 and more runs follow, drop that token and filter the results with a substring check against the original text. FTS5 has no suffix match.
4. A term that ends with `*` is a prefix search.
5. For a CJK run of three or more characters, search also checks that the original text contains the run. The phrase only proves that each bigram follows the previous one, and the bigrams of two adjacent words can form the same sequence. The text `나가 가주` has the tokens `나가 가주`, which is also the phrase of the term `나가주`.

| Search term | FTS5 expression | Rules applied |
|---|---|---|
| `회의` ("meeting") | `"회의"` | 1 |
| `주간회의` ("weekly meeting") | `"주간 간회 회의"` + substring check | 1, 5 |
| `주간 회의` ("weekly meeting", spaced) | `"주간" "회의"` | 1, AND |
| `USB케이블` ("USB cable") | `"usb 케이 이블"` + substring check of `케이블` | 1, 5 |
| `회` (one syllable) | `"회"*` | 2 |
| `3시` ("3 o'clock") | `"3 시"*` | 2 |
| `시30분` ("... o'clock 30 minutes") | `"30 분"*` + substring check | 2, 3 |
| `kern*` | `"kern"*` | 4 |

Ranking is `bm25(items_fts, 2.0, 1.0)`. The title weight is twice the body weight.

## Prototype results

The rules above were implemented with Python `sqlite3` (SQLite 3.53.1) and checked (2026-11-27).

- 16 kinds of search terms (attached particles, compounds, mixed runs, a single character, prefix, injected syntax characters) returned only the expected items.
- All 7,536 substrings of length 2 or more taken from 2,000 random Hangul documents found their source document.
- Of the 37 hits for 500 random search terms, 0 lacked the string in the original text. This sample missed the case that rule 5 covers. The property test of Phase 1 found it, because its small alphabet makes words share bigrams often.
- On a contentless table, DELETE followed by re-insert with the same rowid works.
- Also run and confirmed: a top-K query with joins and filters, `delete-all`, and DELETE of a rowid that was never indexed all work. If only `deleted_at` is set and the item is not re-indexed, the FTS row remains. Child lookups use the `items_reply` index, and in-container order lookups use the `items_container_ts` index.
- With 200,000 synthetic documents (14.5 MB of original text), the FTS index is 25.8 MB (about 1.8x), MATCH averages 0.11 ms, and a `LIKE` scan over the same data averages 39 ms. The data is synthetic, so the ratio may differ for real conversations.

## Limitations

- Matching is by substring, so `회의` ("meeting") also matches `사회의` ("of society"). BM25 ranking and vector fusion push such hits down but do not remove them.
- Alphanumerics match by whole word. `usb` does not find `usb3`. Prefix search is `usb*`.
- Text written with a space (`주간 회의`) is not found by a search term written without one (`주간회의`). The other direction works. The MCP tool description states that words should be separated by spaces.
- Keyword search does not find typos. That is the job of vector search.

## Index stage behavior

1. Process items whose `fts_version` is NULL or differs from the current version, 1,000 at a time. Delete the FTS row, insert it again, and update `fts_version`. For a deleted item, only delete the FTS row.
2. If `tokenizer_version` has changed, empty `items_fts` with `delete-all`, reset `fts_version` of every item to NULL, and run step 1.

The index stage does not create chunks. Chunking belongs to the embed stage (see [Chunking](embedding.md#chunking)). Keyword search therefore works completely with embedding turned off, and even if the embed stage has never run.

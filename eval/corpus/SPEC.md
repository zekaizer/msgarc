# Synthetic evaluation corpus

This corpus stands in for a personal message archive when the MCP tools are evaluated. Every person, place, company and event in it is invented. The repository is public, so nothing here may come from a real conversation, and nothing may name a real company, product launch or private person.

## Shape

| Source | Kind | Restrictions | Folder | Content |
|---|---|---|---|---|
| `chat-main` | `chat` | none | `chat-main/` | Personal chats: family, friends, hobby groups, one-to-one chats |
| `work-chat` | `chat` | `corp` (the whole source, from the plugin configuration) | `work-chat/` | Chats of the fictional company 하늘소프트 |
| `mail` | `email` | `corp` on work mails only (item `restrictions`) | `mail/` | Mail threads, personal and work |

Each part of the corpus is one file `<folder>/<part>.jsonl` with one item record per line, in the format of [the plugin protocol](../../crates/msgarc-protocol/PROTOCOL.md):

```json
{"type": "item", "id": "fam-0001", "container": {"id": "family", "name": "가족방"}, "sender": {"id": "mom", "name": "엄마"}, "ts": "2026-09-03T08:12:00+09:00", "text": "오늘 저녁 김치찌개 할게"}
```

- `id`: `<part>-<4 digits>`, unique within the source, in time order within the part.
- `ts`: RFC 3339 with `+09:00`, between 2026-09-01 and 2026-11-27. Strictly increasing within a container.
- `sender`: a stable `id` and the display `name`.
- Mails also carry `title`, and replies carry `reply_to` with the `id` of the mail they answer. Chats may carry `reply_to` for an explicit reply.
- Work mails carry `"restrictions": ["corp"]`.

## Writing style

- Real chat rhythm: short lines, several lines in a row from one sender, reactions (ㅋㅋ, ㅎㅎ, ㅠㅠ, 넵, ㅇㅇ), 줄임말, an occasional typo, mixed spacing (`주간 회의` and `주간회의`, `내일모레` and `내일 모레`), English loanwords (미팅, 리뷰, PR).
- Most lines are small talk. The facts that queries ask about are scattered among them, sometimes split over several lines or senders, and sometimes changed later (a time moved, a place cancelled).
- Plant distractors: the same kind of event more than once (several dinners, several meetings, two hospitals), so that the right answer needs the date, the person or the room.
- Some facts are said in words that a natural question would not use (the question says 병원 진료, the chat says 정형외과 예약), so that keyword search alone misses them.

## Queries

Each part also writes `queries/<part>.jsonl`, one query per line:

```json
{"id": "fam-q01", "type": "keyword", "question": "아빠 정형외과 진료는 몇 시로 바뀌었어?", "search": {"query": "정형외과", "mode": "all"}, "relevant": [{"source": "chat-main", "id": "fam-0142"}], "must_include": [["4시", "16시", "오후 4"]], "scope": "cloud"}
```

- `question`: what a person would ask an assistant, in Korean.
- `type`: `keyword` (the question and the answer share words), `paraphrase` (they share none), `filter` (needs a sender, a room or a date range), `thread` (needs the items around a hit or a reply chain), `multi` (needs several items), or `hidden` (the answer exists only in a source or item the query's scope does not allow).
- `search`: the keyword query a careful agent would send to the `search` tool first, with `mode` `all` or `any`, and any filters (`sender`, `from`, `to`, `kind`, `source`).
- `relevant`: every item that holds part of the answer, by source and id. Empty for `hidden`.
- `must_include`: a list of groups; the answer is correct when it contains, for every group, at least one of its strings. Empty for `hidden`.
- `scope`: `cloud` (no restrictions) or `internal` (also `corp`). A `hidden` query uses `cloud` and asks about something only `internal` can see.

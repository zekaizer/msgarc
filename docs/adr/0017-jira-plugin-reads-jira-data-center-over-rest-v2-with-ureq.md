---
status: accepted
date: 2026-12-05
---

# Read Jira Data Center over REST v2 with ureq, one server per source, paged by `updated` up to the server's time

## Context and Problem Statement

The owner works with issues on Jira Data Center servers, and the talk about an issue happens in its comments and in the changes of its status and assignee. msgarc should keep them next to mail and chat, so that a search for an issue key finds the issue and the messages that name it. Jira Data Center has a REST API, version 2, that a personal access token opens. The API gives no stable position to continue from: `updated` has a resolution of one second, JQL cannot page by issue id, an offset shifts when an earlier issue is edited during a read, Jira sorts by its index but answers with the time in its database, and Jira 11.2 and later refuse an offset past 10,000. How does a plugin read Jira so that a run that dies at any line and starts again from its cursor loses nothing, and on which HTTP stack?

## Decision Drivers

- The cursor rule of the protocol at every output line.
- One binary for Windows and Linux with no system TLS library, as the other plugins.
- A token that never crosses a network in plain text and never reaches a third host.
- The same text for the same issue on every run, so that an unchanged item is not stored again.
- Tests that need no Jira and no clock: the waits of a rate limit must not sleep in a test.

## Considered Options

- REST v2 search with `expand=changelog`, paged by `updated` from `startAt` 0, with an offset read of one second when a page holds one second only, and an upper bound taken from the server's `serverTime`, else its `Date`
- REST v2 search paged by `startAt` over the whole result
- A list of keys first, then one request per issue
- The `gouqi` crate as the Jira client
- Notification mail from Jira, read by the mail plugins

## Decision Outcome

Chosen option: "REST v2 search paged by `updated` with an offset read of one second", because a search that always starts at offset 0 from the last issue's `updated` is shifted by no edit, the one-second read covers bulk edits that put more issues in a second than a page holds, and the bound `updated < until`, with `until` from the `serverTime` of the server's first answer, or from its `Date` header when it has none, keeps an issue edited during the run from moving the cursor past issues not yet read.

- The crate `msgarc-plugin-jira` has the binary `msgarc-plugin-jira` and depends on `msgarc-protocol` only among our crates. It uses `ureq` 3 with rustls and ring, the HTTP client `msgarc-core` already uses, so `Cargo.lock` gains no new package.
- One source reads one server. The plugin speaks to the address of `base_url` only: it follows no redirect, since ureq drops the token on one and the run would continue anonymously. A token is sent over `https` or to a loopback address only. `ca_file` replaces the public roots, since ureq cannot add to them without a new crate or an unstable API. No cookie is kept.
- An issue is a container whose id is the numeric issue id, which survives a move. Its creation, its comments, and its changes of chosen fields are items. The values at creation come from the changelog, and the wiki markup of descriptions and comments becomes plain text through a converter of the crate's own.
- Waits of a rate limit go through a sleeper that the tests replace. A `log` line goes out between two blocking operations, so the host's no-output timeout does not end a waiting run.

### Consequences

- Good, because no edit during a run, no bulk edit and no lag of Jira's index shorter than the configured index lag, 15 minutes by default, loses an issue for good: the next run reads again that long before its cursor. The exceptions are a clock ahead by more than the index lag, of the server or of a proxy that writes `Date`, and an index that lags an edit by more than it.
- Good, because the plugin needs no administrator: a personal access token, or none on a public server, is enough.
- Bad, because the issues of each page's last second are read twice. The host stores them once.
- Bad, because the host replaces a stored item only when its title, text, recipients or folder change: `extra`, `sender` and `ts` keep the values of the first ingest.
- Bad, because Jira tells no reader which comment was deleted. Deleted comments and issues stay in the archive.
- Bad, because an issue that leaves a second and another that enters it between two pages of one offset read keep its count the same and go unseen until the next run reads that second again.
- Bad, because Jira Data Center reaches its end of life on 2029-03-28. Jira Cloud has another search, another text format and other user ids, and would need a plugin of its own.

### Confirmation

Unit tests run the paging plan against an in-memory model of Jira that sorts by an index time and answers with a database time, with edits between pages and runs killed at every output line, and check that the runs together write every issue. Process tests run the binary against a fake Jira HTTP server of the test. An ingest through `msgarc` of a public Jira Data Center 10.3, read anonymously, checks the plugin against a real server.

## Pros and Cons of the Options

### REST v2 search paged by `startAt` over the whole result

- Good, because it is the shortest code.
- Bad, because an edit of an earlier issue during the read shifts every later page by one and an issue is never read. Jira 11.2 and later refuse offsets past 10,000.

### A list of keys first, then one request per issue

- Good, because each issue is read whole, with no shift inside a page.
- Bad, because it makes one request per issue against a rate limit, and the key list has the same paging problem.

### The gouqi crate

- Good, because less HTTP code is ours.
- Bad, because it reads the changelog from an endpoint that Data Center does not have, does not handle 429, and does not say it supports Data Center.

### Notification mail from Jira

- Good, because the mail plugins already read it.
- Bad, because the mail holds a cut and summarized text, comes once per watcher event, and misses what the user does not watch.

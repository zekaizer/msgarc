---
status: accepted
date: 2026-11-28
---

# Ingest mail with an IMAP plugin built on the imap crate, mail-parser and rustls

## Context and Problem Statement

The first real source is a mail account, not a messenger (D8). Mail servers offer POP3 and IMAP. The plugin must run as its own executable under protocol v1 (ADR 0001), continue from a cursor alone, keep a mail thread together with the replies the user sent, and decode the bodies that Korean mail still carries in legacy character sets. It ships next to `msgarc` as a static binary on Linux and on Windows. Which protocol does it speak, and on which libraries?

## Decision Drivers

- A position that fits in a small cursor and survives a crash, as the cursor rule demands.
- Sent mail in the archive, so that a thread holds both sides.
- No system TLS library: the release binaries are static, and the host already uses rustls with the ring provider.
- Bodies in EUC-KR, ISO-2022-KR and UTF-8, headers in RFC 2047 encoded words, and HTML-only mails.
- A blocking client: the plugin is a short-lived process that does one thing at a time.

## Considered Options

- IMAP with the `imap` crate (3.0 alpha, no default features) over a rustls stream, and `mail-parser` with `full_encoding`
- IMAP with `async-imap` on tokio
- POP3 with a small client of our own
- A hand-written IMAP client

## Decision Outcome

Chosen option: "IMAP with the `imap` crate over a rustls stream, and `mail-parser`", because IMAP gives every mailbox, the sent folder included, and a `UIDVALIDITY` and `UID` pair per mailbox that makes a cursor of a few numbers, while the `imap` crate is a blocking client that takes any `Read + Write` stream, so the plugin supplies the same rustls and ring stack as the host.

- The plugin is a crate of its own, `msgarc-plugin-imap`, so that the host does not build its dependencies. It depends on `msgarc-protocol` and on nothing else of ours.
- `imap` is pinned to an exact alpha version; an upgrade is a deliberate change.
- `mail-parser` decodes the MIME structure, the character sets and the encoded words, and turns HTML into text.

### Consequences

- Good, because a crash costs at most the mails after the last cursor, and a server that renumbers a mailbox (`UIDVALIDITY` changes) is detected and read again from the start.
- Good, because the plugin needs no OpenSSL and builds static on musl, like the host.
- Bad, because the `imap` crate is an alpha release with a small maintainer base; the plugin uses only `LOGIN`, `LIST`, `EXAMINE`, `UID SEARCH` and `UID FETCH`, which keeps a replacement small.
- Bad, because IMAP needs a password or an app password; OAuth 2 is not supported.
- Neutral, because mail deleted on the server stays in the archive: the plugin writes no `delete` records, which is what a backup wants (P1).

### Confirmation

The plugin's tests run it as a process against a fake IMAP server and check the records it writes. The live check runs `msgarc` with the plugin against GreenMail.

## Pros and Cons of the Options

### IMAP with async-imap on tokio

- Good, because it is maintained by a project that uses it in production.
- Bad, because a one-shot plugin then needs an async runtime for a sequence of blocking steps.

### POP3 with a small client of our own

- Good, because the protocol is simpler.
- Bad, because POP3 reaches the inbox only, so the user's own replies never enter a thread.
- Bad, because `UIDL` values are not ordered: the cursor would have to hold every id seen so far.

### A hand-written IMAP client

- Good, because no alpha dependency.
- Bad, because the response grammar (literals, untagged responses, quoted strings) is the part that is easy to get wrong.

---
status: accepted
date: 2026-11-28
---

# Read POP3 with a small client of our own, as a second binary of one mail plugin crate

## Context and Problem Statement

Some mail accounts offer POP3 only, and POP3 is the simplest reference for a mail source. ADR 0004 put IMAP in a crate of its own, `msgarc-plugin-imap`. A POP3 plugin turns a mail into an item exactly as the IMAP plugin does, connects over the same rustls stack and writes the same records; only the protocol on the wire differs. A Rust plugin may depend on `msgarc-protocol` and on nothing else of ours, so a shared library crate is not an option. Where does the POP3 plugin live, and what speaks POP3?

## Decision Drivers

- One mapping of a mail to an item for both plugins, so that the same mail looks the same in either source.
- The rule that a plugin depends on no crate of ours but `msgarc-protocol`.
- No OpenSSL and no copyleft dependency in the release binaries.
- A cursor that survives a crash although POP3 message numbers change and `UIDL` values carry no order.

## Considered Options

- A crate `msgarc-plugin-mail` with the binaries `msgarc-plugin-imap` and `msgarc-plugin-pop3`, a POP3 client of our own
- A second crate `msgarc-plugin-pop3` that copies the mapping
- The `pop3` crate
- The `rust-pop3-client` crate

## Decision Outcome

Chosen option: "A crate `msgarc-plugin-mail` with two binaries, a POP3 client of our own", because the mapping, the connection and the record output are then one library module used by two binaries, and the five POP3 commands the plugin needs (`USER`, `PASS`, `UIDL`, `RETR`, `QUIT`) are a few dozen lines that the tests drive against a fake server.

- The crate `msgarc-plugin-imap` of ADR 0004 becomes `msgarc-plugin-mail`. The binary names do not change, so configurations and release archives keep working.
- POP3 is spoken over TLS from the first byte (POP3S, port 995), or in plain text to a loopback host, as IMAP is.
- The plugin never sends `DELE`.
- The cursor holds the last `UIDL` values the plugin wrote, newest last. A run lists `UIDL`, finds the newest of them that the server still has, and reads the messages after it. When none is left, it reads the maildrop from the start, and the host drops what it already has.

### Consequences

- Good, because a fix to the mapping reaches both plugins.
- Good, because the POP3 plugin needs no dependency beyond those of the IMAP plugin.
- Bad, because POP3 reaches the maildrop only: the user's own replies are not in the archive, and a thread holds the other side only.
- Bad, because some servers act on `RETR`: they mark a message as downloaded and, by the account's settings, archive or delete it. The plugin cannot prevent that; the documentation says to check the setting first.
- Neutral, because ADR 0004 still holds for IMAP; this ADR changes only the name and layout of the crate.

### Confirmation

The plugin's tests run the binary against a fake POP3 server. The live check runs `msgarc` with it against a POP3 server in a container.

## Pros and Cons of the Options

### A second crate that copies the mapping

- Good, because each plugin stays a crate of one binary.
- Bad, because the mapping, quote removal and thread rules would drift apart.

### The `pop3` crate

- Bad, because it reaches TLS through OpenSSL.

### The `rust-pop3-client` crate

- Good, because it uses rustls.
- Bad, because it is MPL-2.0 licensed and adds a client for five commands.

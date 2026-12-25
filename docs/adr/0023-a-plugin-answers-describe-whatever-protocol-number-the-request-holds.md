---
status: accepted
date: 2026-12-25
---

# A plugin answers `describe` whatever protocol number the request holds, so that a host learns the plugin's number first

## Context and Problem Statement

Every request carries `protocol`, and the plugin's side of `msgarc-protocol` refuses a request of a number that is not its own, `describe` included. The host refuses an answer to `describe` of a number other than its own. Once a second number exists, a host that still supports the first, as [versioning](../dev/versioning.md) expects, must put a number into its first request before it knows which one the plugin speaks: with protocol 3, a `describe` that carries 3 makes every plugin of protocol 2 exit with an error that the host sees only as an exit code, and one that carries 2 does the same to a plugin of protocol 3. How does a host learn the number of a plugin?

## Decision Drivers

- A host can support more than one number without guessing.
- A plugin built for protocol 2, also one on another machine behind `ssh`, still runs under a later host.
- While there is one number, every plugin built from now on is ready for the next one.

## Considered Options

- A plugin answers `describe` whatever number the request holds, with the number it speaks
- The answer to `describe` lists every number the plugin speaks
- The host tries one number after another
- No change until a second number exists

## Decision Outcome

Chosen option: "a plugin answers `describe` whatever number the request holds, with the number it speaks", because the host learns the number from the request it sends first anyway, no field is added, and the plugins built on `msgarc-protocol` answer so without a change of their own.

- `msgarc_protocol::request()` takes a request of any number for `describe`, and still refuses another number for every other op.
- The plugin answers with the number it speaks. The host still refuses an answer of a number it does not support.
- A host that supports several numbers sends the later ops of the plugin with the number of the answer.
- Adding a value to a closed set of the protocol takes a new number: the `role` of a recipient, `stored` of an attachment, the `code` of an `error`, and the `type` of a line. A reader of the earlier number refuses the value.

### Consequences

- Good, because a later host can run the plugins of protocol 2 built from now on, on this machine or another.
- Bad, because a plugin built before this decision refuses a `describe` of another number, and a later host can tell it only by its failure.
- Bad, because a later number keeps the request of `describe` readable for a plugin of an earlier one: it may add fields to it and change none.

### Confirmation

A test of `msgarc-protocol` reads a request of `describe` of protocol 1, 2 and 3, and refuses every other op of protocol 1 and 3.

## Pros and Cons of the Options

### The answer lists every number the plugin speaks

- Good, because a plugin that speaks several numbers says so in one answer.
- Bad, because the plugin must still answer a `describe` of a number it does not speak, which is the chosen option with a field more.

### The host tries one number after another

- Good, because plugins stay as they are.
- Bad, because every number the plugin does not speak costs a process start and a failure in its log, at every ingest.

### No change until a second number exists

- Good, because nothing changes now.
- Bad, because the plugins built until then, deployed on other machines too, cannot answer the host that brings the second number.

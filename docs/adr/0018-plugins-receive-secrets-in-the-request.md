---
status: accepted
date: 2026-12-07
---

# Plugins receive secrets in the request, so that a plugin on another machine gets them over its ssh connection

## Context and Problem Statement

A plugin reads a password or a token from an environment variable that the source's `env` list names, and the host copies that variable from its own environment into the plugin's. A source with `plugin = "ssh"` runs the plugin on another machine, and the variable reaches only the local `ssh` process. The user then has to set the secret on that machine, where an OpenSSH session on Windows gets it only from the system environment or the user's registry environment, both stored in plain text. How does a secret that the daemon holds reach a plugin on another machine?

## Decision Drivers

- One way to pass a secret, whether the plugin runs on this machine or another.
- The configuration file never holds a secret's value.
- No setting on the remote machine beyond what remote execution needs today.
- A plugin built for the current protocol keeps working.

## Considered Options

- A `secrets` object in the request line
- `SetEnv` or `SendEnv` of `ssh`
- The host copies a secret file into the remote state folder
- Each remote machine sets its own variables, as today

## Decision Outcome

Chosen option: "a `secrets` object in the request line", because the request already crosses the ssh connection unchanged, so a remote plugin and a local one read the secret the same way, and nothing has to be set up on the remote machine.

- `[[source]]` takes `secrets`, a list of variable names. When it runs the plugin, the host reads each name from its own environment and sends the values in the request as `"secrets": {"<name>": "<value>"}`.
- The host sends `secrets` with every operation except `describe`, which needs no secret. Only `fetch` must have them all: a name that is not set, or whose value is not UTF-8, fails a `fetch` before the plugin starts, and the message gives the name only. `annotate` runs only after a `fetch` of the same ingest, so it has them all too. `attachment` and `discard` run without the secrets the host cannot read, unset or not UTF-8, because they work on what the archive and the state folder already hold, and the removal of owned originals must not wait for a password of a retired account.
- A name listed in `secrets` is not passed as an environment variable. A name may not be in both `env` and `secrets`, nor twice in `secrets`, and letter case does not tell two names apart, as on Windows. The host reads each value under the name as written, so on Linux letter case matters when it reads the environment, though these rules ignore it.
- A plugin looks a secret up in `secrets` first and in its environment second, so that it still runs under an older host. In `secrets` it matches the name exactly, else without letter case. The keys `password_env` and `token_env` keep their names and now name a secret that may come from either place.
- The field is optional, so the protocol number stays 2. A plugin that rejects unknown request fields breaks. The protocol already asks plugins to ignore them.

### Consequences

- Good, because a secret reaches a remote plugin through the ssh channel and is held in its memory only.
- Good, because a local plugin no longer has the secret in its environment, so the processes it starts do not inherit it.
- Bad, because the host key check of `ssh` now guards the secrets too: with `StrictHostKeyChecking` off, a host that takes the remote machine's name receives them.
- Bad, because whoever can replace the remote plugin's executable receives the secrets. That person could already read the messages the plugin sends.

### Confirmation

Host tests check that a listed name reaches the plugin in the request and not in its environment, that `describe` carries no secret, that an unset name or a value that is not UTF-8 fails a `fetch` before the plugin starts, and that `attachment` and `discard` run without an unset name. The mail and Jira plugin tests pass the password or the token through the request.

## Pros and Cons of the Options

### `SetEnv` or `SendEnv` of `ssh`

- Good, because plugins stay unchanged.
- Bad, because `SetEnv` puts the value in the `ssh` arguments, which are in the configuration file, and `SendEnv` needs `AcceptEnv` in the remote server's configuration.
- Bad, because the value becomes part of the remote process's environment.

### A secret file in the remote state folder

- Bad, because the secret is stored on the remote disk, and changing it means copying it again.

### Each remote machine sets its own variables

- Good, because nothing changes.
- Bad, because every remote machine keeps its own copy of each secret, in plain text on Windows.

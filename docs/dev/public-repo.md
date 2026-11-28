# Public repository rules

This repository is public, and the tool it builds handles private messages. Nothing that identifies the author's data, employer or machines may be committed.

## What may be committed

- Test fixtures, examples and docs use synthetic data only: invented names, rooms and messages, `example.com` addresses, placeholder hosts. Never paste a real message, sender, room name or export file.
- Docs describe environments generically ("shared serving", "a gateway"). Employer names, internal hostnames, internal URLs, internal model names and device specifics go to `CLAUDE.local.md` or `.local/`.
- Commit messages, PR descriptions and issue text follow the same rule: no real message content, no private terms.

## Where private material lives

Everything real stays under `.local/`, which is ignored:

- real exports and real `config.toml` files,
- archive DBs and logs,
- evaluation query sets built from real conversations,
- `denylist.txt`, the list of private terms.

Reference these from `.local/`; do not copy them into `tests/` or `docs/`. `CLAUDE.local.md` holds machine- and person-specific notes and is ignored as well.

## Enforcement

`.githooks/check-private` runs at three points:

- `pre-commit`: the staged changes.
- `commit-msg`: the commit message.
- `pre-push`: every commit in the pushed range, including what a merge commit adds and including content that a later commit removed again; the commit messages and authors; the name of the pushed ref; the message of an annotated tag.

It fails on:

- forbidden paths, at any depth and in any letter case, even when forced past `.gitignore`: `.local/`, `CLAUDE.local.md`, `.env*`, `*.db`, `*.sqlite`, `*.sqlite3` and their `-wal`, `-shm` and `-journal` companions, `*.pem`, `*.key`;
- any term from `.local/denylist.txt`, in file names, added content, commit messages, author names and addresses, ref names and tag messages;
- private key headers and common token prefixes;
- e-mail addresses in file content, other than reserved example domains (`example.com`, `*.example`, `*.test`), noreply addresses, and `git@host` SSH remotes. Commit author addresses are not subject to this rule.

The denylist:

- One fixed string per line, matched case-insensitively. A line that starts with `#` is a comment; a comment after a term on the same line is not supported.
- It lives in the main worktree and is shared by linked worktrees.
- The check fails when the file is missing, so that running without a denylist is a deliberate choice.
- When a new private term comes up (a person's name, a hostname, a product name), add it before writing code or docs around it.

Never bypass the hooks with `--no-verify`. If a hook blocks a legitimate change, fix the hook or the denylist.

What the hooks cannot catch:

- A real message that contains no denylist term. They cannot tell a real Korean message from a synthetic one; the synthetic-data rule above is the only guard.
- A term written in a different Unicode normalization form (for example decomposed Hangul copied from a macOS file name) or in a non-UTF-8 encoding of non-ASCII text.
- Issue and pull request text, which is not part of any commit.

Commits made through the GitHub web interface, such as web edits and merges, skip the local hooks. The `private data` job of `.github/workflows/ci.yml` runs `check-private` on every commit of the branch on each push to `main` and each pull request. The denylist is private, so that job runs with an empty one: it catches forbidden paths, private key headers, token prefixes and e-mail addresses, but not the private terms.

## Setup, once per clone

```bash
git config core.hooksPath .githooks
```

```bash
mkdir -p .local && touch .local/denylist.txt
```

Then fill the denylist: employer name and its abbreviations, internal hostnames and domains, internal product or model names, real names of people who appear in archived chats, chat room names, your home directory path.

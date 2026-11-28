---
status: accepted
date: 2026-11-28
---

# Read Outlook PST archives with Microsoft's outlook-pst, and build test files with pstsmith

## Context and Problem Statement

Mail that an organization archived in Outlook sits in PST files on the user's work PC. The archive cannot leave that PC, so msgarc runs there and reads the files in place; nobody but the user can open the real files. Outlook keeps the mail as MAPI properties, not as MIME messages. Which library reads PST, how are the plugin's tests fed without real files, and how does the user find out whether the real archive reads well?

## Decision Drivers

- No Outlook, MAPI or COM: the same binary runs on Windows and Linux and is tested in CI.
- A license and a build that fit the static release binaries.
- Test files that are synthetic and made at test time, never committed real data.
- A way for the user to judge the real archive without showing its content to anyone.

## Considered Options

- `outlook-pst` (Microsoft, MIT) to read; `pstsmith` (MIT), as a dev-dependency only, to write test files
- The forks `outlook-pst-fixed`, `outlook-pst-ost` or `outlook-pst-rw` to read
- libpff (C, LGPL) to read
- Converting with `readpst` (GPL) to mbox and reading mbox

## Decision Outcome

Chosen option: "`outlook-pst` to read and `pstsmith` to write test files", because the reader is Microsoft's own implementation of the published MS-PST specification, pure Rust with three small dependencies, and `pstsmith` turns the existing synthetic test mails (EML) into PST files, so that the PST plugin is tested against the same mails as the IMAP and POP3 plugins.

- The plugin is a third binary of `msgarc-plugin-mail`, `msgarc-plugin-pst`, and shares its mapping rules (ADR 0005).
- Both crates are pinned to exact versions. `pstsmith` is a dev-dependency and never reaches a release binary.
- `msgarc-plugin-pst --stats FILE` reads a file and prints counts only: folders, messages, failures, and the shares of Message-ID, reply headers, body kinds and sender address kinds. It is how the user judges a real archive.
- A message whose body is only compressed RTF is written with an empty body and counted by `--stats`. Reading RTF is decided once `--stats` shows how many messages need it.
- One source reads several PST files, a folder of them or a list. The same mail in two files has one `id` and is stored once.

### Consequences

- Good, because the plugin runs wherever msgarc runs and needs nothing else installed.
- Good, because a test file holds exactly the mails a test writes, including their folders.
- Bad, because the reader is unproven on real archives here. Forks claim fixes for real-world files; `--stats` reports the messages the reader cannot open, and a fork or another reader is considered only on that evidence.
- Bad, because a test file comes from one writer. A reader bug that the writer's files do not trigger is found only by `--stats` on a real file.
- Bad, because OST files (Outlook's offline cache) are not a target: only PST.

### Confirmation

The plugin's tests write PST files with `pstsmith` and run the plugin binary on them. The user runs `--stats` on the real archive and shares the counts.

## Pros and Cons of the Options

### The forks of outlook-pst

- Good, because they claim fixes for real-world files and the newer OST layout.
- Bad, because each has a single maintainer of unknown standing; the claims are unverified here.

### libpff

- Good, because it has read many real archives over many years.
- Bad, because it is C under the LGPL: a static binary then has to allow relinking, and the build needs a C toolchain on both targets.

### readpst to mbox

- Good, because the mail mapping would be reused as it is.
- Bad, because the user installs a GPL tool that is hard to find for Windows, and a conversion step stands between the archive and the archive's import.

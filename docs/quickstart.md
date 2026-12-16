# Quickstart

This guide takes you from a download to Claude Code searching your own mail. It has five steps:

1. Install msgarc and its plugins.
2. Ingest a small sample and search it from the CLI.
3. Connect Claude Code.
4. Add your mail account.
5. Keep the archive up to date on its own.

Steps 1 to 3 need no account. The commands are given for Linux (bash) and Windows 11 (PowerShell).

## 1. Install

Each release has one archive per platform. It holds `msgarc` and six plugins: `msgarc-plugin-jsonl`, `msgarc-plugin-imap`, `msgarc-plugin-pop3`, `msgarc-plugin-pst`, `msgarc-plugin-teams` and `msgarc-plugin-jira`. Every executable runs on its own and needs no runtime.

`msgarc` goes on your `PATH`. The plugins go into the `plugins` folder of the data folder, where the configuration below refers to them by a path relative to that folder. A plugin name without a path would be looked up in the daemon's `PATH` instead, and on Linux the `PATH` of a daemon that systemd starts at logon need not hold `~/.local/bin`.

Take the newest version from the [releases page](https://github.com/zekaizer/msgarc/releases). Releases `0.0.z` are published as pre-releases, and GitHub's `releases/latest` links skip pre-releases, so the commands below name the version.

**Linux**

```bash
VERSION=v0.0.2
```

```bash
curl -LO "https://github.com/zekaizer/msgarc/releases/download/$VERSION/msgarc-x86_64-unknown-linux-musl.tar.gz"
```

```bash
curl -LO "https://github.com/zekaizer/msgarc/releases/download/$VERSION/msgarc-x86_64-unknown-linux-musl.tar.gz.sha256"
```

```bash
sha256sum -c msgarc-x86_64-unknown-linux-musl.tar.gz.sha256 && tar -xzf msgarc-x86_64-unknown-linux-musl.tar.gz
```

```bash
install -D -m 755 msgarc-x86_64-unknown-linux-musl/msgarc ~/.local/bin/msgarc
```

```bash
install -d -m 700 ~/.local/share/msgarc ~/.local/share/msgarc/plugins && install -m 755 msgarc-x86_64-unknown-linux-musl/msgarc-plugin-* ~/.local/share/msgarc/plugins/
```

The data folder is created with mode 700 because the daemon warns about an archive that other users can read.

**Windows 11**

```powershell
$version = "v0.0.2"
$asset = "msgarc-x86_64-pc-windows-msvc.zip"
$base = "https://github.com/zekaizer/msgarc/releases/download/$version"
Invoke-WebRequest "$base/$asset" -OutFile $asset
Invoke-WebRequest "$base/$asset.sha256" -OutFile "$asset.sha256"
if ((Get-FileHash $asset -Algorithm SHA256).Hash.ToLower() -ne (Get-Content "$asset.sha256").Split()[0]) { throw "checksum mismatch" }
Expand-Archive $asset -DestinationPath .
```

```powershell
$bin = "$env:LOCALAPPDATA\Programs\msgarc"
$plugins = "$env:LOCALAPPDATA\msgarc\plugins"
New-Item -ItemType Directory -Force $bin, $plugins | Out-Null
Copy-Item msgarc-x86_64-pc-windows-msvc\msgarc.exe $bin
Copy-Item msgarc-x86_64-pc-windows-msvc\msgarc-plugin-*.exe $plugins
[Environment]::SetEnvironmentVariable("Path", [Environment]::GetEnvironmentVariable("Path", "User") + ";$bin", "User")
```

Open a new terminal so that the new `PATH` applies, then check the installation:

```bash
msgarc --version
```

If Linux does not find `msgarc`, your shell's `PATH` lacks `~/.local/bin`; add it in your shell's startup file.

## 2. Try it on a sample

`msgarc-plugin-jsonl` reads `*.jsonl` files whose lines are items of the [plugin protocol](../crates/msgarc-protocol/PROTOCOL.md). It lets you see the whole path before you connect a real account.

Create a folder `msgarc-sample` in your home folder and save this as `msgarc-sample/chat.jsonl` in UTF-8:

```json
{"type": "item", "id": "s1", "container": {"id": "team", "name": "Team chat"}, "sender": {"name": "Kim Minsu"}, "ts": "2026-11-23T09:12:00+09:00", "text": "주간회의는 화요일 오전 10시로 옮깁니다"}
{"type": "item", "id": "s2", "container": {"id": "team", "name": "Team chat"}, "sender": {"name": "Park Jiyoung"}, "ts": "2026-11-23T09:14:00+09:00", "text": "네, 회의실은 3층 대회의실로 잡겠습니다", "reply_to": "s1"}
{"type": "item", "id": "s3", "container": {"id": "team", "name": "Team chat"}, "sender": {"name": "Kim Minsu"}, "ts": "2026-11-24T18:40:00+09:00", "text": "배포 일정은 다음 주 목요일로 확정"}
{"type": "item", "id": "s4", "container": {"id": "family", "name": "Family"}, "sender": {"name": "Lee Sora"}, "ts": "2026-11-25T20:05:00+09:00", "text": "토요일 저녁 7시에 식당 예약했어"}
```

Create the configuration file. It lives in `~/.config/msgarc/config.toml` on Linux and in `%APPDATA%\msgarc\config.toml` on Windows. On Linux, create it empty so that only you can read it, then open it in an editor; the daemon warns about a configuration that other users can read.

```bash
install -d -m 700 ~/.config/msgarc && install -m 600 /dev/null ~/.config/msgarc/config.toml
```

**Linux**

```toml
[[source]]
name   = "sample"
plugin = "plugins/msgarc-plugin-jsonl"

[source.config]
path = "/home/me/msgarc-sample"
```

**Windows 11**

```toml
[[source]]
name   = "sample"
plugin = "plugins/msgarc-plugin-jsonl.exe"

[source.config]
path = 'C:\Users\me\msgarc-sample'
```

Replace `/home/me` or `C:\Users\me` with your home folder. `[source.config]` goes to the plugin exactly as written, so write an absolute path there: msgarc expands `${VAR}` only in its own path settings, such as `plugin`. On Windows, write a path in single quotes so that its backslashes stay as they are.

A source's `name` is its identity in the archive: a renamed source is ingested again from the beginning, under the new name. Choose names you will keep. To stop reading a source, set `enabled = false` in its block instead of deleting the block: the restrictions of a source live in its block, so the archived items of a deleted block are shown only to the CLI and to an MCP scope with `clearances = ["*"]`.

Start the daemon, ingest and index the sample, and wait for the run to finish:

```bash
msgarc start
```

```bash
msgarc run --wait
```

```bash
msgarc status
```

Search it. A search term of two or more syllables matches anywhere inside a word, so `회의` finds both `주간회의는` and `대회의실로`:

```bash
msgarc search 회의
```

Each line starts with the item id. Show the conversation around a hit, or its reply thread:

```bash
msgarc context 1 --after 2
```

```bash
msgarc context 2 --thread
```

## 3. Connect Claude Code

Claude Code starts `msgarc mcp` and talks to it over stdio; `msgarc mcp` forwards each tool call to the running daemon.

```bash
claude mcp add --scope user msgarc -- msgarc mcp
```

`--scope user` is Claude Code's own option: it makes the server available in every project. It is unrelated to msgarc's scopes below; to pick one of those, write `msgarc mcp --scope NAME` as the command.

Start a new Claude Code session and ask, for example, "Search my message archive for when the weekly meeting is." Claude Code calls the `search` tool, then `context` around the hit, and answers with the room, the sender and the time of the messages it used.

Two things decide what Claude Code sees:

- **Restrictions and scopes.** Claude Code sends tool results to its model, so whatever this connection sees can leave your machine. A source can carry a restriction such as `corp`, and every MCP connection belongs to a scope that lists the restrictions it may see. Without any `[[mcp.scope]]`, a connection sees only unrestricted items. Restrict what must not reach the model before you connect a client like this. See [Scopes and restrictions](design/mcp.md#scopes-and-restrictions-r26).
- **The daemon.** The tools answer only while the daemon runs. If it does not, a tool call returns "daemon is not running, `msgarc start` required".

To serve the tools over HTTP instead, for a client that cannot start a process, see [Bind and authentication](design/mcp.md#bind-and-authentication-r18-r19). Every HTTP request needs a token from `msgarc token new --scope NAME`.

## 4. Add your mail

`msgarc-plugin-imap` reads a mail account over IMAP. It only reads: it opens each mailbox read-only and leaves the `\Seen` flags alone. By default it reads `INBOX` and every mailbox the server marks as sent mail; to read others, list them in `mailboxes`.

Add the account to the configuration, next to the sample source. On Windows the plugin is `plugins/msgarc-plugin-imap.exe`.

```toml
[[source]]
name    = "mail"
plugin  = "plugins/msgarc-plugin-imap"
secrets = ["MSGARC_IMAP_PASSWORD"]

[source.config]
host         = "imap.example.com"
user         = "me@example.com"
password_env = "MSGARC_IMAP_PASSWORD"
```

The password never goes into the configuration. `password_env` names the environment variable that holds it, and `secrets` lists that variable: the daemon reads it from its own environment and hands the value to the plugin with each request, so the daemon itself must have the variable. Many providers require an app password for IMAP instead of the account password.

The daemon reads the configuration only when it starts. Stop it, then start it again from a shell that holds the password. Each command below reads the password without echoing it or leaving it in the shell history.

**Linux**

```bash
msgarc stop
```

```bash
read -rs MSGARC_IMAP_PASSWORD && export MSGARC_IMAP_PASSWORD && msgarc start
```

**Windows 11**

```powershell
msgarc stop
$env:MSGARC_IMAP_PASSWORD = [Net.NetworkCredential]::new("", (Read-Host -AsSecureString)).Password
msgarc start
```

Then ingest the new source:

```bash
msgarc run --source mail --wait
```

The first run reads the whole account; later runs fetch only new mail. `msgarc status` shows the result of each source's last run. A result that ends with a number of warnings means that the plugin passed over or cut something and went on, such as a mail the server refuses to send. [When something goes wrong](#when-something-goes-wrong) says where to read the warnings.

Other mail sources work the same way: `msgarc-plugin-pop3` for a POP3 maildrop and `msgarc-plugin-pst` for archived Outlook PST files. Their keys are in [Mail plugins](design/plugins.md#mail-plugins). Messages of Microsoft Teams are read from the cache of the desktop client by `msgarc-plugin-teams`; its keys are in [Teams plugin](design/plugins.md#teams-plugin). Issues, comments and changes of a Jira Data Center server are read by `msgarc-plugin-jira`; its keys are in [Jira plugin](design/plugins.md#jira-plugin).

Old PST files can stay a cold archive: msgarc keeps only an index of them, in a file of its own, and reads the texts from the PST files when you ask. One source is one group of files:

```toml
[[source]]
name   = "mail-2015-2020"
plugin = "msgarc-plugin-pst"
cold   = true
[source.config]
paths     = ["/data/pst/old"]
recursive = true
```

A search covers a cold source only where you name it (`msgarc search WORDS --source mail-2015-2020`), and otherwise says how many mails it may hold. While a PST file is away its mails are found without their texts.

Make the files of a cold source read-only, after you closed them in Outlook. msgarc only reads them, and a file that changes is indexed again from the start. Outlook opens a PST file for writing or not at all, so to look into one with Outlook, open a copy outside the folders of the source.

The rest is in [Cold archive](design/cold-archive.md).

A mail plugin also says what a mail is. Spam that the server flagged, bounces and automatic replies become `noise`, which a search leaves out unless you add `--category noise`; review notices and invitations become `auto`. Rules of your own go into the source's configuration, and after a change the next run applies them to the mail already archived:

```toml
[[source.config.categories]]
category = "noise/bulk"
sender   = "newsletter@"
```

The conditions and the built-in rules are in [Categories of a mail](design/plugins.md#categories-of-a-mail).

## 5. Keep it up to date

A schedule runs the stages every day, and a run that was missed while the machine was off runs at the next start. Add one to the configuration:

```toml
[[schedule]]
name   = "nightly"
at     = ["02:30"]
stages = ["ingest", "index"]
```

A source that should be read more often gets an entry of its own, with an interval instead of times of the day:

```toml
[[schedule]]
name          = "mail-poll"
every_minutes = 15
source        = "mail"
stages        = ["ingest", "index"]
```

A daemon started at logon does not see the variables of your shell, so the password has to be stored where that daemon gets it. Then `msgarc autostart enable` registers the daemon to start at every logon.

**Linux**

`autostart enable` installs the systemd user service `msgarc`, and systemd starts the daemon. Give the service the password through a file that only you can read. Create the file:

```bash
install -m 600 /dev/null ~/.config/msgarc/secrets.env
```

Write the password into it as one line, `MSGARC_IMAP_PASSWORD='...'`; the single quotes keep spaces, quotes and backslashes as they are. Then point the service at the file with a drop-in, which `autostart enable` leaves in place:

```bash
install -d ~/.config/systemd/user/msgarc.service.d && printf '[Service]\nEnvironmentFile=%%h/.config/msgarc/secrets.env\n' > ~/.config/systemd/user/msgarc.service.d/secrets.conf
```

Stop the daemon that runs now, so that systemd starts the next one with the new schedule and the password:

```bash
msgarc stop
```

```bash
msgarc autostart enable
```

From now on, `msgarc start` starts the service, and a variable set in the shell no longer reaches the daemon. The service runs while you are logged in. To keep it running without a login session, run the `loginctl enable-linger` command that `autostart enable` prints.

**Windows 11**

`autostart enable` adds `msgarc start` to your user's Run registry key, and the daemon it starts inherits your user environment variables. Store the password as one; Windows keeps it unencrypted in your user registry hive, readable by your own processes:

```powershell
[Environment]::SetEnvironmentVariable("MSGARC_IMAP_PASSWORD", [Net.NetworkCredential]::new("", (Read-Host -AsSecureString)).Password, "User")
msgarc stop
msgarc start
msgarc autostart enable
```

`msgarc stop` and `msgarc start` here load the new schedule; the daemon that runs keeps running after `autostart enable`.

## Next steps

- **Semantic search.** With an OpenAI-compatible embedding endpoint, `search` also finds messages that say the same thing in other words. Add `[embed]` and the `embed` stage, and check the endpoint with `msgarc embed check`. See [Embedding](design/embedding.md).
- **Attachments and disk space.** The mail plugins keep the originals of attachments in the data folder. `msgarc attachment find` lists them and `msgarc attachment get` writes one to a file. When the disk runs short, `msgarc usage --by sender` shows who takes the space, and `msgarc prune` removes unwanted mail or only its attachments, for good; try it with `--dry-run` first.
- **Counts and whole texts.** The archive is one SQLite file that the stock `sqlite3` reads while the daemon runs: items per sender or per month, the whole text of a long mail, its headers. The queries are in [Querying with the sqlite3 CLI](design/storage.md#querying-with-the-sqlite3-cli-r9-ic1).
- **The full configuration.** The main keys are in [Configuration file](design/overview.md#configuration-file), with links to the rest, and every subcommand in [Subcommands](design/overview.md#subcommands).
- **Your own source.** Any program that speaks the [plugin protocol](../crates/msgarc-protocol/PROTOCOL.md) on stdin and stdout can be a source.

## When something goes wrong

- Exit code 3 means the daemon is not running. Start it with `msgarc start`.
- The logs are in `logs` in the data folder: `~/.local/share/msgarc` on Linux, `%LOCALAPPDATA%\msgarc` on Windows. `daemon.log` records each run and whether it failed. When a whole job fails, its line `job failed: ...` gives the reason. When the plugin of one source fails, the job ends, and its line `job ended: ...` marks that source `failed` without the reason. That reason is in `msgarc status`, on the line of the source's last run, and in the output of `msgarc run --wait`. When that reason is "the plugin exited with code 1", the plugin's own message is in `plugin-<source name>.log`, such as a password variable that is not set or a folder that does not exist.
- A run that ended with warnings prints their number, as in `ingest mail: 259 items, 2 warnings (see plugin-mail.log in logs in the data folder)`, and `msgarc status` shows the same number in the `last:` line of the source until its next run. Each warning is a line that starts with `[warn]` in `plugin-<source name>.log`. It says what the plugin passed over or cut. The file grows with every run, so the warnings of the last run are at its end.
- `msgarc plugin list` shows the path each plugin resolved to, and `msgarc plugin check NAME` checks that a source's plugin answers. `msgarc plugin check NAME --fetch` also reads the source from the start up to the plugin's first cursor, such as the first batch of mail, and prints what it counted and how long it took; it stores nothing. The plugin runs with the environment of your shell, filtered as the daemon filters its own, so a source that works here and not in the daemon points at the daemon's environment.

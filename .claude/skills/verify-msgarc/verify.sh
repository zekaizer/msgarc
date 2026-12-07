#!/usr/bin/env bash
# Launches, inspects, drives and tears down one isolated msgarc instance for verification.
# Usage is in SKILL.md next to this file. Unix only (Linux); Windows has no helper.
set -euo pipefail

SKILL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SKILL_DIR/../../.." && pwd)"
BIN="${MSGARC_BIN_DIR:-$REPO/target/debug}"

die() { echo "verify: $*" >&2; exit 1; }

# The instance lives under /tmp, not $TMPDIR: the control socket path may not exceed 107 bytes.
root_of() { echo "/tmp/msgarc-verify-$1"; }
evidence_of() { echo "$REPO/target/verify-msgarc/$1"; }

load() {
  [ $# -ge 1 ] || die "a run id is required"
  RUN="$1"
  ROOT="$(root_of "$RUN")"
  EVIDENCE="$(evidence_of "$RUN")"
  [ -f "$ROOT/run.env" ] || die "no instance $RUN (missing $ROOT/run.env)"
  # shellcheck disable=SC1091
  . "$ROOT/run.env"
  export XDG_CONFIG_HOME MSGARC_CONTROL
}

msgarc() { "$BIN/msgarc" "$@"; }

# The commit the binaries come from; edits under this skill folder do not change them.
build_rev() {
  echo "$(git -C "$REPO" rev-parse --short HEAD)$(git -C "$REPO" diff --quiet HEAD -- . ":(exclude)${SKILL_DIR#"$REPO"/}" || echo -dirty)"
}

status_value() { msgarc status 2>/dev/null | sed -n "s/^$1//p" | head -1; }

# The login of the fake mail server and the variables the mail sources read their passwords from.
MAIL_USER='tester@example.com'
PASSWORD_ENV='MSGARC_VERIFY_MAIL_PASSWORD'
WRONG_ENV='MSGARC_VERIFY_MAIL_WRONG'

# The seed mails by source_item_id, as the plugin of each mode delivers them.
seed_mail_ids() {
  case "$1" in
    pop3) echo "t1@example.com t3@example.com k1@example.com $LUNCH_ID" ;;
    imap) echo "t1@example.com t3@example.com k1@example.com $LUNCH_ID t2@example.com" ;;
    pst) echo "t1@example.com t3@example.com k1@example.com $PST_LUNCH_ID t2@example.com" ;;
  esac
}
LUNCH_ID='sha:358c69e6f88f769c1176a60e9cecd676'
# The PST plugin derives another sha: id for the same mail.
PST_LUNCH_ID='sha:b0c91f0042789de9b120171c44da13da'

# Writes the PST files of the pst mode: pst/archive-2026.pst with the seed mailbox and a Deleted Items
# folder, pst/broken.pst that is no PST, and pst-later/archive-later.pst for a later run.
write_pst_seed() {
  local seed="$SKILL_DIR/seed" gen="$REPO/target/debug/examples/pst-seed"
  mkdir "$ROOT/pst" "$ROOT/pst-later"
  "$gen" "$ROOT/pst/archive-2026.pst" "Inbox=$seed/mailbox/INBOX" "Sent Items=$seed/mailbox/보낸편지함" \
    "Deleted Items=$seed/mailbox-deleted" || die "pst-seed failed"
  printf 'not a PST file at all' > "$ROOT/pst/broken.pst"
  "$gen" "$ROOT/pst-later/archive-later.pst" "Inbox=$seed/mailbox/INBOX" "Inbox=$seed/mailbox-later" ||
    die "pst-seed failed"
}

# The [[source]] tables of the pst mode: `mail`, which up ingests, `mail-deleted` with Deleted Items,
# and disabled sources that misconfigure it.
pst_sources() {
  local plugin="$BIN/msgarc-plugin-pst"
  cat <<EOF
[[source]]
name = 'mail'
plugin = '$plugin'
[source.config]
paths = ['$ROOT/pst']

[[source]]
name = 'mail-deleted'
plugin = '$plugin'
enabled = false
[source.config]
paths = ['$ROOT/pst']
include_deleted = true

[[source]]
name = 'bad-key'
plugin = '$plugin'
enabled = false
[source.config]
path = '$ROOT/pst'

[[source]]
name = 'bad-path'
plugin = '$plugin'
enabled = false
[source.config]
paths = ['$ROOT/pst/nowhere.pst']
EOF
}

# Starts the fake POP3 or IMAP server of this run and records its pid and port in run.env.
start_mail_server() {
  cp -r "$SKILL_DIR/seed/mailbox" "$ROOT/mailbox"
  env "$PASSWORD_ENV=$MAIL_PASSWORD" python3 -I "$SKILL_DIR/fake_mail.py" "$MODE" --maildir "$ROOT/mailbox" \
    --user "$MAIL_USER" --password-env "$PASSWORD_ENV" --log "$ROOT/mail-server.log" \
    --port-file "$ROOT/mail.port" < /dev/null > "$ROOT/mail-server.err" 2>&1 &
  MAIL_PID=$!
  echo "MAIL_PID='$MAIL_PID'" >> "$ROOT/run.env"
  for _ in $(seq 100); do [ -s "$ROOT/mail.port" ] && break; sleep 0.1; done
  [ -s "$ROOT/mail.port" ] || { cmd_down "$RUN" >&2; die "the fake $MODE server did not start; see $ROOT/mail-server.err"; }
  MAIL_PORT="$(cat "$ROOT/mail.port")"
  echo "MAIL_PORT='$MAIL_PORT'" >> "$ROOT/run.env"
}

# The [[source]] tables of a mail mode: `mail`, which up ingests, and disabled sources that
# misconfigure it one way each.
mail_sources() {
  local plugin="$BIN/msgarc-plugin-$MODE" server="host = '127.0.0.1'
port = $MAIL_PORT
tls = false
user = '$MAIL_USER'"
  cat <<EOF
[[source]]
name = 'mail'
plugin = '$plugin'
secrets = ['$PASSWORD_ENV']
[source.config]
$server
password_env = '$PASSWORD_ENV'

[[source]]
name = 'bad-key'
plugin = '$plugin'
enabled = false
secrets = ['$PASSWORD_ENV']
[source.config]
$server
password_env = '$PASSWORD_ENV'
mailbox = 'INBOX'

[[source]]
name = 'bad-plain'
plugin = '$plugin'
enabled = false
secrets = ['$PASSWORD_ENV']
[source.config]
host = 'mail.example.com'
tls = false
user = '$MAIL_USER'
password_env = '$PASSWORD_ENV'

[[source]]
name = 'bad-nopass'
plugin = '$plugin'
enabled = false
[source.config]
$server
password_env = '$PASSWORD_ENV'

[[source]]
name = 'bad-pass'
plugin = '$plugin'
enabled = false
secrets = ['$WRONG_ENV']
[source.config]
$server
password_env = '$WRONG_ENV'
EOF
}

# Starts the daemon of this run, with the mail passwords in its environment, and records its pid
# and MCP URL in run.env in place of earlier ones.
start_daemon() {
  local out="$1"
  ( if [ -n "${MAIL_PASSWORD:-}" ]; then export "$PASSWORD_ENV=$MAIL_PASSWORD" "$WRONG_ENV=$MAIL_WRONG"; fi
    msgarc start ) >> "$out" || die "the daemon did not start; see $ROOT/data/logs/daemon.log"
  local pid http
  pid="$(status_value 'daemon: running, pid ')"
  http="$(status_value 'mcp: ')"
  [ -n "$pid" ] && [ -n "$http" ] || die "the daemon did not come up; see $ROOT/data/logs/daemon.log"
  sed -i -e '/^DAEMON_PID=/d' -e '/^MCP_URL=/d' "$ROOT/run.env"
  { echo "DAEMON_PID='$pid'"; echo "MCP_URL='$http'"; } >> "$ROOT/run.env"
  DAEMON_PID="$pid"; MCP_URL="$http"
}

cmd_up() {
  command -v python3 >/dev/null || die "python3 is required"
  MODE="${VERIFY_MAIL:-baseline}"
  case "$MODE" in baseline|pop3|imap|pst) ;; *) die "VERIFY_MAIL is pop3, imap or pst, not $MODE" ;; esac
  (cd "$REPO" && cargo build -q --bins) || die "cargo build failed"
  if [ "$MODE" = pst ]; then
    (cd "$REPO" && cargo build -q -p msgarc-plugin-mail --example pst-seed) || die "cargo build of pst-seed failed"
  fi
  RUN="$(date +%Y%m%d-%H%M%S)-$$"
  ROOT="$(root_of "$RUN")"
  EVIDENCE="$(evidence_of "$RUN")"
  mkdir -m 700 "$ROOT"
  mkdir -p "$EVIDENCE" "$ROOT/config/msgarc" "$ROOT/in"
  local cloud internal
  cloud="$("$BIN/msgarc" token new --scope cloud)"
  internal="$("$BIN/msgarc" token new --scope internal)"
  local plugin="$BIN/msgarc-plugin-jsonl"
  # With VERIFY_EMBED_URL, an OpenAI-compatible endpoint the user runs, the embed stage and semantic
  # search are on. VERIFY_QUERY_PREFIX is the content of a TOML basic string.
  local embed=""
  if [ -n "${VERIFY_EMBED_URL:-}" ]; then
    embed="[embed]
base_url = '$VERIFY_EMBED_URL'
model = '${VERIFY_EMBED_MODEL:-qwen3-embedding-0.6b}'
query_prefix = \"${VERIFY_QUERY_PREFIX:-Instruct: Given a question, retrieve the messages that answer it\\nQuery:}\"
batch_size = 4
timeout_seconds = 600
query_timeout_ms = 30000
"
  fi
  umask 077
  {
    echo "XDG_CONFIG_HOME='$ROOT/config'"
    echo "MSGARC_CONTROL='$ROOT/c.sock'"
    echo "CLOUD_TOKEN='$(echo "$cloud" | sed -n 's/^token: //p')'"
    echo "INTERNAL_TOKEN='$(echo "$internal" | sed -n 's/^token: //p')'"
    echo "EMBED_URL='${VERIFY_EMBED_URL:-}'"
    echo "BUILD_REV='$(build_rev)'"
    echo "MODE='$MODE'"
  } > "$ROOT/run.env"
  local sources
  if [ "$MODE" = baseline ]; then
    cp -r "$SKILL_DIR/seed/chat" "$SKILL_DIR/seed/mail" "$ROOT/in/"
    sources="[[source]]
name = 'chat-main'
plugin = '$plugin'
[source.config]
path = '$ROOT/in/chat'

[[source]]
name = 'work-mail'
plugin = '$plugin'
[source.config]
path = '$ROOT/in/mail'
kind = 'email'
restrictions = ['corp']"
  elif [ "$MODE" = pst ]; then
    write_pst_seed
    sources="$(pst_sources)"
  else
    # Synthetic passwords of this run, with a space as real ones may have.
    MAIL_PASSWORD="$(head -c 9 /dev/urandom | base64 | tr '/+' 'xy') pass"
    MAIL_WRONG="not $MAIL_PASSWORD"
    { echo "MAIL_PASSWORD='$MAIL_PASSWORD'"; echo "MAIL_WRONG='$MAIL_WRONG'"; } >> "$ROOT/run.env"
    start_mail_server
    # A failed `up` leaves no fake server behind; `down` stops it otherwise.
    trap 'if [ -z "${UP_DONE:-}" ] && is_mail_server; then kill "$MAIL_PID"; fi' EXIT
    sources="$(mail_sources)"
  fi
  cat > "$ROOT/config/msgarc/config.toml" <<EOF
[storage]
data_dir = '$ROOT/data'

$sources

[mcp.http]
bind = '127.0.0.1:0'

[mcp.stdio]
default_scope = 'cloud'

[[mcp.scope]]
name = 'cloud'
$(echo "$cloud" | grep '^token_sha256')

[[mcp.scope]]
name = 'internal'
clearances = ['corp']
show_addresses = true
$(echo "$internal" | grep '^token_sha256')

[[mcp.scope]]
name = 'corp-names'
clearances = ['corp']

$embed
EOF
  load "$RUN"
  : > "$EVIDENCE/up.txt"
  # Recorded before the seed run, so that `down` can stop this daemon whatever the run does.
  start_daemon "$EVIDENCE/up.txt"
  if ! msgarc run --wait >> "$EVIDENCE/up.txt" 2>&1; then
    cmd_down "$RUN" >&2
    die "the seed run failed and the instance was removed; see $EVIDENCE/up.txt and daemon.log there"
  fi
  UP_DONE=1
  echo "$RUN"
}

cmd_doctor() {
  load "$@"
  local ok=1
  check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; ok=0; fi; }
  check "instance folder $ROOT is private" '[ "$(stat -c %a "$ROOT")" = 700 ]'
  check "the daemon answers at $MSGARC_CONTROL" 'msgarc status >/dev/null 2>&1'
  check "it is the daemon this run started (pid $DAEMON_PID)" '[ "$(status_value "daemon: running, pid ")" = "$DAEMON_PID" ]'
  check "MCP HTTP is at $MCP_URL" '[ "$(status_value "mcp: ")" = "$MCP_URL" ]'
  check "the binary was built from $BUILD_REV" '[ "$(build_rev)" = "$BUILD_REV" ]'
  if [ -n "${EMBED_URL:-}" ]; then
    check "the embed stage ran and left no chunk without a vector" 'status_value "embed: " | grep -q ", 0 chunks without a vector"'
    check "semantic search is not marked unavailable" '! msgarc status 2>/dev/null | grep -q "semantic search is unavailable"'
  fi
  if [ "${MODE:-baseline}" = baseline ]; then
    check "the archive holds the seed (8 items)" '[ "$(python3 -I -c "import sqlite3,sys; print(sqlite3.connect(\"file:\"+sys.argv[1]+\"?mode=ro\",uri=True).execute(\"SELECT count(*) FROM items\").fetchone()[0])" "$ROOT/data/archive.db")" = 8 ]'
  else
    if [ "$MODE" != pst ]; then
      check "the fake $MODE server of this run (pid $MAIL_PID) greets at 127.0.0.1:$MAIL_PORT" 'is_mail_server && python3 -I -c "import socket,sys; s=socket.create_connection((\"127.0.0.1\",int(sys.argv[1])),5); sys.exit(not s.recv(64).startswith((b\"+OK\",b\"* OK\")))" "$MAIL_PORT"'
    fi
    local ids; ids="$(seed_mail_ids "$MODE")"
    check "the archive holds the $(echo "$ids" | wc -w) seed mails of $MODE as source_item_id 1 to $(echo "$ids" | wc -w)" '[ "$(python3 -I -c "import sqlite3,sys; print(\" \".join(r[0] for r in sqlite3.connect(\"file:\"+sys.argv[1]+\"?mode=ro\",uri=True).execute(\"SELECT src_item_id FROM items WHERE id <= ? ORDER BY id\", (len(sys.argv[2].split()),))))" "$ROOT/data/archive.db" "$ids")" = "$ids" ]'
  fi
  [ $ok = 1 ]
}

# cli RUN NAME -- ARGS...: runs `msgarc ARGS` and records command, stdout, stderr and exit code.
cmd_cli() {
  load "$1"; local name="$2"; shift 2; [ "${1:-}" = "--" ] && shift
  local out="$EVIDENCE/$name.txt" code=0
  { echo "\$ msgarc $*"; } > "$out"
  msgarc "$@" > "$EVIDENCE/$name.stdout" 2> "$EVIDENCE/$name.stderr" || code=$?
  { echo "--- stdout"; cat "$EVIDENCE/$name.stdout"; echo "--- stderr"; cat "$EVIDENCE/$name.stderr"; echo "--- exit $code"; } >> "$out"
  rm -f "$EVIDENCE/$name.stdout" "$EVIDENCE/$name.stderr"
  cat "$out"
}

# mcp RUN NAME stdio|http [new|legacy] [SCOPE-or-TOKEN] [--header 'K: V']... < steps
#   stdio: SCOPE is passed as --scope (omit for the default scope).
#   http:  the third word is cloud, internal, none, or a literal token.
cmd_mcp() {
  load "$1"; local name="$2" transport="$3" protocol="${4:-new}" who="${5:-}"; shift $(( $# < 5 ? $# : 5 ))
  local transcript="$EVIDENCE/$name.mcp.txt"
  if [ "$transport" = stdio ]; then
    local command="$BIN/msgarc mcp${who:+ --scope $who}"
    python3 -I "$SKILL_DIR/mcp_client.py" --transport stdio --command "$command" --protocol "$protocol" --transcript "$transcript" | tee "$EVIDENCE/$name.out"
  else
    local token
    case "$who" in
      cloud) token="$CLOUD_TOKEN" ;; internal) token="$INTERNAL_TOKEN" ;; none|"") token="" ;; *) token="$who" ;;
    esac
    python3 -I "$SKILL_DIR/mcp_client.py" --transport http --url "$MCP_URL" ${token:+--token "$token"} --protocol "$protocol" --transcript "$transcript" "$@" | tee "$EVIDENCE/$name.out"
  fi
}

cmd_logs() {
  load "$@"
  cp "$ROOT/data/logs/audit.log" "$EVIDENCE/audit.log" 2>/dev/null || true
  cp "$ROOT/data/logs/daemon.log" "$EVIDENCE/daemon.log" 2>/dev/null || true
  cp "$ROOT/mail-server.log" "$EVIDENCE/mail-server.log" 2>/dev/null || true
  local log
  for log in "$ROOT"/data/logs/plugin-*.log; do [ -f "$log" ] && cp "$log" "$EVIDENCE/"; done
  echo "$EVIDENCE"
}

# Whether MAIL_PID is still the fake server this run started: its command line names fake_mail.py
# and this run's folder.
is_mail_server() {
  [ -n "${MAIL_PID:-}" ] && kill -0 "$MAIL_PID" 2>/dev/null &&
    tr '\0' ' ' < "/proc/$MAIL_PID/cmdline" 2>/dev/null | grep -q "fake_mail.py .*--maildir $ROOT/mailbox "
}

# restart RUN: stops the daemon and starts it again, so that it reads the configuration again.
cmd_restart() {
  load "$@"
  msgarc stop > /dev/null
  for _ in $(seq 100); do kill -0 "$DAEMON_PID" 2>/dev/null || break; sleep 0.1; done
  ! kill -0 "$DAEMON_PID" 2>/dev/null || die "the daemon (pid $DAEMON_PID) did not stop"
  start_daemon "$EVIDENCE/restart.txt"
  echo "restarted: pid $DAEMON_PID, mcp $MCP_URL"
}

cmd_down() {
  load "$@"
  cmd_logs "$RUN" > /dev/null
  msgarc stop > /dev/null 2>&1 || true
  for _ in $(seq 100); do kill -0 "${DAEMON_PID:-}" 2>/dev/null || break; sleep 0.1; done
  # Only the daemon this run started, by its recorded pid; never by name.
  if [ -n "${DAEMON_PID:-}" ] && kill -0 "$DAEMON_PID" 2>/dev/null && [ "$(cat /proc/"$DAEMON_PID"/comm 2>/dev/null)" = msgarc ]; then
    kill "$DAEMON_PID"
  fi
  if is_mail_server; then kill "$MAIL_PID"; fi
  rm -rf "$ROOT"
  echo "removed $ROOT; evidence kept in $EVIDENCE"
}

case "${1:-}" in
  up) shift; cmd_up "$@" ;;
  doctor) shift; cmd_doctor "$@" ;;
  cli) shift; cmd_cli "$@" ;;
  mcp) shift; cmd_mcp "$@" ;;
  logs) shift; cmd_logs "$@" ;;
  restart) shift; cmd_restart "$@" ;;
  down) shift; cmd_down "$@" ;;
  *) die "usage: [VERIFY_MAIL=pop3|imap|pst] verify.sh up | doctor RUN | cli RUN NAME -- ARGS | mcp RUN NAME stdio|http [new|legacy] [WHO] | logs RUN | restart RUN | down RUN" ;;
esac

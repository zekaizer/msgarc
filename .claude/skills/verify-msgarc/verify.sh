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

cmd_up() {
  command -v python3 >/dev/null || die "python3 is required"
  (cd "$REPO" && cargo build -q --bins) || die "cargo build failed"
  RUN="$(date +%Y%m%d-%H%M%S)-$$"
  ROOT="$(root_of "$RUN")"
  EVIDENCE="$(evidence_of "$RUN")"
  mkdir -m 700 "$ROOT"
  mkdir -p "$EVIDENCE" "$ROOT/config/msgarc" "$ROOT/in"
  cp -r "$SKILL_DIR/seed/chat" "$SKILL_DIR/seed/mail" "$ROOT/in/"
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
  cat > "$ROOT/config/msgarc/config.toml" <<EOF
[storage]
data_dir = '$ROOT/data'

[[source]]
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
labels = ['corp']

[mcp.http]
bind = '127.0.0.1:0'

[mcp.stdio]
default_scope = 'cloud'

[[mcp.scope]]
name = 'cloud'
$(echo "$cloud" | grep '^token_sha256')

[[mcp.scope]]
name = 'internal'
allow_labels = ['corp']
show_addresses = true
$(echo "$internal" | grep '^token_sha256')

[[mcp.scope]]
name = 'corp-names'
allow_labels = ['corp']

$embed
EOF
  {
    echo "XDG_CONFIG_HOME='$ROOT/config'"
    echo "MSGARC_CONTROL='$ROOT/c.sock'"
    echo "CLOUD_TOKEN='$(echo "$cloud" | sed -n 's/^token: //p')'"
    echo "INTERNAL_TOKEN='$(echo "$internal" | sed -n 's/^token: //p')'"
    echo "EMBED_URL='${VERIFY_EMBED_URL:-}'"
    echo "BUILD_REV='$(build_rev)'"
  } > "$ROOT/run.env"
  load "$RUN"
  msgarc start > "$EVIDENCE/up.txt" || die "the daemon did not start; see $ROOT/data/logs/daemon.log"
  local pid http
  pid="$(status_value 'daemon: running, pid ')"
  http="$(status_value 'mcp: ')"
  [ -n "$pid" ] && [ -n "$http" ] || die "the daemon did not come up; see $ROOT/data/logs/daemon.log"
  # Recorded before the seed run, so that `down` can stop this daemon whatever the run does.
  { echo "DAEMON_PID='$pid'"; echo "MCP_URL='$http'"; } >> "$ROOT/run.env"
  if ! msgarc run --wait >> "$EVIDENCE/up.txt" 2>&1; then
    cmd_down "$RUN" >&2
    die "the seed run failed and the instance was removed; see $EVIDENCE/up.txt and daemon.log there"
  fi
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
  check "the archive holds the seed (8 items)" '[ "$(python3 -I -c "import sqlite3,sys; print(sqlite3.connect(\"file:\"+sys.argv[1]+\"?mode=ro\",uri=True).execute(\"SELECT count(*) FROM items\").fetchone()[0])" "$ROOT/data/archive.db")" = 8 ]'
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
  echo "$EVIDENCE"
}

cmd_down() {
  load "$@"
  cmd_logs "$RUN" > /dev/null
  msgarc stop > /dev/null 2>&1 || true
  for _ in $(seq 100); do kill -0 "$DAEMON_PID" 2>/dev/null || break; sleep 0.1; done
  # Only the daemon this run started, by its recorded pid; never by name.
  if kill -0 "$DAEMON_PID" 2>/dev/null && [ "$(cat /proc/"$DAEMON_PID"/comm 2>/dev/null)" = msgarc ]; then
    kill "$DAEMON_PID"
  fi
  rm -rf "$ROOT"
  echo "removed $ROOT; evidence kept in $EVIDENCE"
}

case "${1:-}" in
  up) shift; cmd_up "$@" ;;
  doctor) shift; cmd_doctor "$@" ;;
  cli) shift; cmd_cli "$@" ;;
  mcp) shift; cmd_mcp "$@" ;;
  logs) shift; cmd_logs "$@" ;;
  down) shift; cmd_down "$@" ;;
  *) die "usage: verify.sh up | doctor RUN | cli RUN NAME -- ARGS | mcp RUN NAME stdio|http [new|legacy] [WHO] | logs RUN | down RUN" ;;
esac

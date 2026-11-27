#!/bin/bash
# Ends the local ssh client while a remote process is running and reports whether that process survives.
#   linger.sh <ssh host> <remote path of spike-platform.exe> <remote directory for pid files>
set -u
host=$1 exe=$2 dir=$3

remote() { ssh -o BatchMode=yes "$host" "$@" | tr -d '\r' | tr '\n' ' '; }
state() {
    remote "\$p = Get-Content '$dir\\linger-$1.pid'; if (Get-Process -Id \$p -ErrorAction SilentlyContinue) { 'alive' } else { 'gone' }; if (Test-Path '$dir\\linger-$1.pid.exit') { '(' + (Get-Content '$dir\\linger-$1.pid.exit') + ')' }"
}

for mode in write read sleep; do
    for signal in KILL TERM; do
        remote "Remove-Item '$dir\\linger-$mode.pid*' -ErrorAction SilentlyContinue" >/dev/null
        # stdin stays open for as long as the holder runs, as it does while the host waits for a plugin
        sleep 120 > >(ssh -T -o BatchMode=yes "$host" "$exe linger $dir\\linger-$mode.pid $mode" >/dev/null 2>&1) &
        holder=$!
        sleep 4
        client=$(pgrep -n -x ssh)
        echo "## $mode, SIG$signal to the local ssh client: before: $(state $mode)"
        kill -"$signal" "$client"
        start=$(date +%s)
        for wait in 2 8 20; do
            sleep "$wait"
            echo "   +$(($(date +%s) - start))s: $(state $mode)"
        done
        kill "$holder" 2>/dev/null
        remote "\$p = Get-Content '$dir\\linger-$mode.pid'; Stop-Process -Id \$p -Force -ErrorAction SilentlyContinue" >/dev/null
    done
done

#!/usr/bin/env python3
"""Runs a stdio MCP server and appends every line that crosses stdin and stdout to a log file.

    tee.py <log file> <command> [args...]
"""
import subprocess
import sys
import threading

log_path, command = sys.argv[1], sys.argv[2:]
log = open(log_path, "ab", buffering=0)
child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)


def pump(source, sink, tag):
    for line in iter(source.readline, b""):
        log.write(tag + line)
        sink.write(line)
        sink.flush()
    sink.close()


threading.Thread(target=pump, args=(child.stdout, sys.stdout.buffer, b"< "), daemon=True).start()
pump(sys.stdin.buffer, child.stdin, b"> ")
sys.exit(child.wait())

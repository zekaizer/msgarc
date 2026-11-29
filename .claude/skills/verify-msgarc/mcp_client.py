#!/usr/bin/env python3
"""Drives msgarc MCP like an MCP client and writes a transcript.

    mcp_client.py --transport stdio --command 'msgarc mcp --scope cloud' --protocol new --transcript FILE
    mcp_client.py --transport http --url http://127.0.0.1:PORT/mcp --token TOKEN --protocol legacy --transcript FILE

Reads one step per line from stdin:

    discover                     server/discover (new protocol only)
    list                         tools/list
    call <tool> <json args>      tools/call; prints the tool result text
    raw <json>                   any JSON-RPC message, sent as written (no _meta added)

Blank lines and lines starting with # are skipped. With --protocol legacy the client first sends
initialize and notifications/initialized. With --protocol new every request carries the 2026-07-28
_meta and, over HTTP, the MCP-Protocol-Version, Mcp-Method and Mcp-Name headers.

Each step prints one line to stdout: `ok <json>` for a result, `tool-error <text>` for a tool result
with isError, `rpc-error <json>` for a JSON-RPC error, `http <status> <body>` for a non-200 HTTP reply.
The transcript holds every message sent and received; over HTTP, each response header whose name
starts with Mcp- comes as a `<< header Name: value` line before the body. Exit code 0 unless the
transport failed.
"""
import argparse
import json
import queue
import shlex
import subprocess
import sys
import threading
import urllib.error
import urllib.request

NEW = "2026-07-28"
LEGACY = "2025-11-25"


def meta():
    return {
        "io.modelcontextprotocol/protocolVersion": NEW,
        "io.modelcontextprotocol/clientInfo": {"name": "verify-msgarc", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    }


def mcp_headers(headers):
    return [(name, value) for name, value in headers.items() if name.lower().startswith("mcp-")]


class Stdio:
    def __init__(self, command, timeout):
        self.timeout = timeout
        self.p = subprocess.Popen(shlex.split(command), stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        assert self.p.stdin and self.p.stdout
        self.stdin, self.stdout = self.p.stdin, self.p.stdout
        self.lines = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.stdout:
            self.lines.put(line.decode())
        self.lines.put(None)

    def exchange(self, message, reply):
        self.stdin.write((json.dumps(message, ensure_ascii=False) + "\n").encode())
        self.stdin.flush()
        if not reply:
            return None, None, []
        line = self.lines.get(timeout=self.timeout)
        if line is None:
            raise RuntimeError(f"msgarc mcp exited with {self.p.wait()}")
        return 200, json.loads(line), []

    def close(self):
        self.stdin.close()
        return self.p.wait(timeout=self.timeout)


class Http:
    def __init__(self, url, token, headers, new, timeout):
        self.url, self.token, self.headers, self.new, self.timeout = url, token, headers, new, timeout

    def exchange(self, message, _reply):
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if self.new and "method" in message:
            headers["MCP-Protocol-Version"] = NEW
            headers["Mcp-Method"] = message["method"]
            name = message.get("params", {}).get("name")
            if name:
                headers["Mcp-Name"] = name
        elif not self.new:
            headers["MCP-Protocol-Version"] = LEGACY
        headers.update(self.headers)
        data = json.dumps(message, ensure_ascii=False).encode()
        request = urllib.request.Request(self.url, data=data, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                body = response.read().decode()
                return response.status, (json.loads(body) if body else None), mcp_headers(response.headers)
        except urllib.error.HTTPError as error:
            return error.code, error.read().decode(errors="replace"), mcp_headers(error.headers)

    def close(self):
        return 0


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--transport", choices=["stdio", "http"], required=True)
    parser.add_argument("--command", help="stdio: the command that starts msgarc mcp")
    parser.add_argument("--url", help="http: the /mcp URL")
    parser.add_argument("--token", help="http: the Bearer token")
    parser.add_argument("--header", action="append", default=[], help="http: an extra 'Name: value'")
    parser.add_argument("--protocol", choices=["new", "legacy"], default="new")
    parser.add_argument("--transcript", required=True)
    parser.add_argument("--timeout", type=float, default=60)
    args = parser.parse_args()

    new = args.protocol == "new"
    if args.transport == "stdio":
        peer = Stdio(args.command, args.timeout)
    else:
        extra = dict(h.split(":", 1) for h in args.header)
        peer = Http(args.url, args.token, {k.strip(): v.strip() for k, v in extra.items()}, new, args.timeout)

    log = open(args.transcript, "a", encoding="utf-8")
    ids = iter(range(1, 1_000_000))

    def send(message, reply=True):
        log.write(">> " + json.dumps(message, ensure_ascii=False) + "\n")
        status, answer, headers = peer.exchange(message, reply)
        for name, value in headers:
            log.write(f"<< header {name}: {value}\n")
        if reply:
            text = answer if isinstance(answer, str) else json.dumps(answer, ensure_ascii=False)
            log.write(f"<< {status} {text}\n")
        log.flush()
        return status, answer

    def request(method, params=None):
        params = dict(params or {})
        if new:
            params["_meta"] = meta()
        return send({"jsonrpc": "2.0", "id": next(ids), "method": method, "params": params})

    if not new:
        send({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": LEGACY, "capabilities": {}, "clientInfo": {"name": "verify-msgarc", "version": "0"}}})
        send({"jsonrpc": "2.0", "method": "notifications/initialized"}, reply=args.transport == "http")

    for line in sys.stdin:
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        verb, _, rest = line.partition(" ")
        if verb == "discover":
            status, answer = request("server/discover")
        elif verb == "list":
            status, answer = request("tools/list")
        elif verb == "call":
            tool, _, arguments = rest.partition(" ")
            status, answer = request("tools/call", {"name": tool, "arguments": json.loads(arguments or "{}")})
        elif verb == "raw":
            status, answer = send(json.loads(rest))
        else:
            print(f"bad-step {line}")
            continue
        if status != 200 or isinstance(answer, str):
            print(f"http {status} {answer}")
        elif "error" in answer:
            print("rpc-error " + json.dumps(answer["error"], ensure_ascii=False))
        elif verb == "call":
            result = answer["result"]
            text = result.get("content", [{}])[0].get("text", "")
            print(("tool-error " if result.get("isError") else "ok ") + text)
        else:
            print("ok " + json.dumps(answer["result"], ensure_ascii=False))
        sys.stdout.flush()
    code = peer.close()
    log.write(f"## exit {code}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())

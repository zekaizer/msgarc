#!/usr/bin/env python3
"""Drives spike-mcp as a 2026-07-28 client and as a legacy client, over stdio and HTTP.

    probe.py <path to spike-mcp> [port]

Prints one line per check and exits non-zero if any check fails.
"""
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request

NEW = "2026-07-28"
LEGACY = "2025-11-25"
failed = 0


def check(name, ok, detail=""):
    global failed
    failed += not ok
    print(f"{'PASS' if ok else 'FAIL'}  {name}  {detail}")


def meta(version):
    return {
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": {"name": "probe", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    }


def request(id_, method, params=None, version=None):
    params = dict(params or {})
    if version:
        params["_meta"] = meta(version)
    return {"jsonrpc": "2.0", "id": id_, "method": method, "params": params}


INITIALIZE = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": LEGACY,
        "capabilities": {},
        "clientInfo": {"name": "probe", "version": "0"},
    },
}
INITIALIZED = {"jsonrpc": "2.0", "method": "notifications/initialized"}
CALL = {"name": "search", "arguments": {"query": "회의", "limit": 3}}


class Stdio:
    def __init__(self, exe):
        self.p = subprocess.Popen([exe, "stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        assert self.p.stdin and self.p.stdout
        self.stdin, self.stdout = self.p.stdin, self.p.stdout

    def send(self, message, expect_reply=True):
        self.stdin.write((json.dumps(message, ensure_ascii=False) + "\n").encode())
        self.stdin.flush()
        return json.loads(self.stdout.readline()) if expect_reply else None

    def close(self):
        self.stdin.close()
        return self.p.wait(timeout=5)


def stdio_checks(exe):
    s = Stdio(exe)
    r = s.send(request(1, "server/discover", version=NEW))
    res = r.get("result", {})
    check("stdio new: server/discover answers", NEW in res.get("supportedVersions", []), json.dumps(res.get("supportedVersions")))
    r = s.send(request(2, "tools/list", version=NEW))
    res = r.get("result", {})
    names = [t["name"] for t in res.get("tools", [])]
    check("stdio new: tools/list without initialize", names == ["search", "sources"], str(names))
    check("stdio new: ttlMs and cacheScope", (res.get("ttlMs"), res.get("cacheScope")) == (3600000, "private"), f"{res.get('ttlMs')} {res.get('cacheScope')}")
    r = s.send(request(3, "tools/call", CALL, version=NEW))
    text = r.get("result", {}).get("content", [{}])[0].get("text", "")
    check("stdio new: tools/call returns Korean text", "주간회의" in text and "query=회의" in text, text)
    check("stdio new: result carries resultType", r.get("result", {}).get("resultType") == "complete", str(r.get("result", {}).get("resultType")))
    check("stdio new: process exits on stdin EOF", s.close() == 0)

    s = Stdio(exe)
    r = s.send(INITIALIZE)
    check("stdio legacy: initialize negotiates", r.get("result", {}).get("protocolVersion") == LEGACY, str(r.get("result", {}).get("protocolVersion")))
    s.send(INITIALIZED, expect_reply=False)
    r = s.send(request(2, "tools/list"))
    res = r.get("result", {})
    check("stdio legacy: tools/list", len(res.get("tools", [])) == 2)
    check("stdio legacy: no cache hints sent", "ttlMs" not in res and "cacheScope" not in res, str(sorted(res.keys())))
    r = s.send(request(3, "tools/call", CALL))
    check("stdio legacy: tools/call", "주간회의" in r.get("result", {}).get("content", [{}])[0].get("text", ""))
    s.close()


def post(url, body, headers):
    data = json.dumps(body, ensure_ascii=False).encode()
    base = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    req = urllib.request.Request(url, data=data, headers={**base, **headers}, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            raw = resp.read()
            return resp.status, dict(resp.headers), (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            parsed = json.loads(raw)
        except ValueError:
            parsed = raw.decode(errors="replace")
        return e.code, dict(e.headers), parsed


def http_checks(exe, port):
    server = subprocess.Popen([exe, "http", f"127.0.0.1:{port}"], stderr=subprocess.DEVNULL)
    url = f"http://127.0.0.1:{port}/mcp"
    try:
        for _ in range(50):
            try:
                urllib.request.urlopen(url, timeout=0.2)
            except urllib.error.HTTPError:
                break
            except OSError:
                time.sleep(0.1)

        new = {"MCP-Protocol-Version": NEW}
        st, _, r = post(url, request(1, "server/discover", version=NEW), {**new, "Mcp-Method": "server/discover"})
        check("http new: server/discover", st == 200 and NEW in r["result"]["supportedVersions"], f"{st} {r['result'].get('supportedVersions') if st == 200 else r}")
        st, h, r = post(url, request(2, "tools/list", version=NEW), {**new, "Mcp-Method": "tools/list"})
        res = r.get("result", {}) if st == 200 else {}
        check("http new: tools/list without initialize", st == 200 and len(res.get("tools", [])) == 2, f"{st}")
        check("http new: single JSON body", h.get("content-type", h.get("Content-Type", "")).startswith("application/json"), str(h.get("content-type", h.get("Content-Type"))))
        check("http new: no session id issued", not any(k.lower() == "mcp-session-id" for k in h))
        check("http new: ttlMs and cacheScope", (res.get("ttlMs"), res.get("cacheScope")) == (3600000, "private"), f"{res.get('ttlMs')} {res.get('cacheScope')}")
        st, _, r = post(url, request(3, "tools/call", CALL, version=NEW), {**new, "Mcp-Method": "tools/call", "Mcp-Name": "search"})
        text = r.get("result", {}).get("content", [{}])[0].get("text", "") if st == 200 else str(r)
        check("http new: tools/call", st == 200 and "주간회의" in text, f"{st} {text}")
        st, _, r = post(url, request(4, "tools/call", CALL, version=NEW), {**new, "Mcp-Method": "tools/call", "Mcp-Name": "sources"})
        check("http new: header/body mismatch is rejected", st != 200 or "error" in r, f"{st} {json.dumps(r, ensure_ascii=False)[:160]}")

        st, h, r = post(url, INITIALIZE, {})
        check("http legacy: initialize", st == 200 and r["result"]["protocolVersion"] == LEGACY, f"{st}")
        check("http legacy: no session id issued", not any(k.lower() == "mcp-session-id" for k in h), str([k for k in h if k.lower().startswith("mcp")]))
        st, _, _ = post(url, INITIALIZED, {"MCP-Protocol-Version": LEGACY})
        check("http legacy: initialized notification accepted", st in (200, 202), str(st))
        st, _, r = post(url, request(2, "tools/list"), {"MCP-Protocol-Version": LEGACY})
        res = r.get("result", {}) if st == 200 else {}
        check("http legacy: tools/list without session", st == 200 and len(res.get("tools", [])) == 2, f"{st} {'' if st == 200 else r}")
        st, _, r = post(url, request(3, "tools/call", CALL), {"MCP-Protocol-Version": LEGACY})
        text = r.get("result", {}).get("content", [{}])[0].get("text", "") if st == 200 else str(r)
        check("http legacy: tools/call without session", st == 200 and "주간회의" in text, f"{st}")
        st, _, r = post(url, request(5, "tools/list"), {})
        check("http legacy: tools/list with no version header at all", st == 200, f"{st}")

        st, _, r = post(url, request(6, "tools/list", version=NEW), {**new, "Mcp-Method": "tools/list", "Origin": "http://evil.example"})
        check("http: foreign Origin is rejected", st == 403, f"{st}")
        st, _, r = post(url, request(7, "tools/list", version=NEW), {**new, "Mcp-Method": "tools/list", "Origin": f"http://localhost:{port}"})
        check("http: loopback Origin is accepted", st == 200, f"{st}")
        st, _, r = post(url, request(8, "tools/list", version=NEW), {**new, "Mcp-Method": "tools/list", "Host": "evil.example"})
        check("http: foreign Host is rejected", st == 403, f"{st}")
        req = urllib.request.Request(url, method="GET", headers={"Accept": "text/event-stream"})
        try:
            st = urllib.request.urlopen(req, timeout=5).status
        except urllib.error.HTTPError as e:
            st = e.code
        check("http: GET (SSE stream) is refused", st == 405, f"{st}")
    finally:
        server.terminate()
        server.wait(timeout=5)


if __name__ == "__main__":
    exe = sys.argv[1]
    stdio_checks(exe)
    http_checks(exe, int(sys.argv[2]) if len(sys.argv) > 2 else 17801)
    sys.exit(1 if failed else 0)

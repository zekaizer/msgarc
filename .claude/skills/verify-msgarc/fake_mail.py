#!/usr/bin/env python3
"""A loopback POP3 or IMAP server over plain TCP that serves a folder of .eml files.

    python3 -I fake_mail.py pop3|imap --maildir DIR --user USER --password-env VAR \
        --log FILE --port-file FILE

It binds 127.0.0.1 on a free port, writes the port to --port-file once it listens, and serves
until it is killed. The password is read from the variable VAR, so that it is not on the command
line. Each mailbox is a subfolder of DIR; its mails are its *.eml files in name order, read again
on every connection, so that a mail copied in is served by the next session.

- POP3 serves DIR/INBOX as the maildrop. The UIDL of a mail is its file name without `.eml`.
  It answers USER, PASS, STAT, UIDL, RETR, DELE (+OK, nothing is deleted) and QUIT.
- IMAP serves every subfolder. A mail's UID is its place in name order, from 1. A file `.flags`
  in a mailbox holds its LIST attributes (such as `\\Sent`), a file `.uidvalidity` its
  UIDVALIDITY (1 without one). Names beyond ASCII are spoken in modified UTF-7 (RFC 3501). It
  answers CAPABILITY, LOGIN, LIST, EXAMINE, SELECT, UID SEARCH, UID FETCH and LOGOUT; any other
  command gets BAD.

Every command received is appended to --log as `<connection> <command>`, the password replaced
by `****`.
"""

import argparse
import base64
import os
import socketserver
import sys
import threading
from pathlib import Path

LOCK = threading.Lock()
COUNTER = [0]


def record(log, conn, line):
    with LOCK:
        with open(log, "a", encoding="utf-8") as f:
            f.write(f"{conn} {line}\n")


def mails(folder):
    """The raw mails of `folder` in name order, with CRLF line ends."""
    out = []
    for path in sorted(folder.glob("*.eml")):
        raw = path.read_bytes().replace(b"\r\n", b"\n").replace(b"\n", b"\r\n")
        out.append((path.stem, raw))
    return out


def utf7_encode(name):
    out, run = [], []

    def flush():
        if run:
            data = "".join(run).encode("utf-16-be")
            out.append("&" + base64.b64encode(data).decode().rstrip("=").replace("/", ",") + "-")
            run.clear()

    for c in name:
        if " " <= c <= "~":
            flush()
            out.append("&-" if c == "&" else c)
        else:
            run.append(c)
    flush()
    return "".join(out)


def words(line):
    """The arguments of a command: quoted strings and parenthesized lists stay whole."""
    out, i = [], 0
    while i < len(line):
        c = line[i]
        if c == " ":
            i += 1
        elif c == '"':
            i += 1
            word = []
            while i < len(line) and line[i] != '"':
                if line[i] == "\\":
                    i += 1
                word.append(line[i])
                i += 1
            out.append("".join(word))
            i += 1
        elif c == "(":
            depth, start = 0, i
            while i < len(line):
                depth += {"(": 1, ")": -1}.get(line[i], 0)
                i += 1
                if depth == 0:
                    break
            out.append(line[start:i])
        else:
            start = i
            while i < len(line) and line[i] != " ":
                i += 1
            out.append(line[start:i])
    return out


def in_set(spec, uids):
    """The UIDs of `spec` (`1,3:5`, `7:*`) among `uids`; `n:*` holds the highest UID (RFC 3501)."""
    top = max(uids, default=0)
    found = set()
    for part in spec.split(","):
        low, _, high = part.partition(":")
        value = lambda s: top if s == "*" else int(s)  # noqa: E731
        a = value(low)
        b = value(high) if high else a
        found.update(u for u in uids if min(a, b) <= u <= max(a, b))
    return sorted(found)


class Handler(socketserver.StreamRequestHandler):
    def setup(self):
        super().setup()
        with LOCK:
            COUNTER[0] += 1
            self.conn = COUNTER[0]

    def send(self, text):
        self.wfile.write(text if isinstance(text, bytes) else text.encode())
        self.wfile.flush()

    def lines(self):
        while True:
            line = self.rfile.readline()
            if not line:
                return
            yield line.decode("utf-8", "replace").rstrip("\r\n")

    def handle(self):
        try:
            (self.pop3 if self.server.protocol == "pop3" else self.imap)()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def pop3(self):
        cfg = self.server
        user, authenticated = None, False
        self.send("+OK fake POP3 ready\r\n")
        for line in self.lines():
            command, _, argument = line.partition(" ")
            command = command.upper()
            record(cfg.log, self.conn, "PASS ****" if command == "PASS" else line)
            drop = mails(cfg.maildir / "INBOX")
            if command == "USER":
                user = argument
                self.send("+OK\r\n")
            elif command == "PASS":
                authenticated = user == cfg.user and argument == cfg.password
                self.send("+OK logged in\r\n" if authenticated else "-ERR [AUTH] wrong\r\n")
            elif command == "QUIT":
                self.send("+OK bye\r\n")
                return
            elif not authenticated:
                self.send("-ERR log in first\r\n")
            elif command == "STAT":
                self.send(f"+OK {len(drop)} {sum(len(raw) for _, raw in drop)}\r\n")
            elif command == "UIDL":
                listing = "".join(f"{i} {uidl}\r\n" for i, (uidl, _) in enumerate(drop, 1))
                self.send("+OK\r\n" + listing + ".\r\n")
            elif command == "RETR" and argument.isdigit() and 1 <= int(argument) <= len(drop):
                raw = drop[int(argument) - 1][1]
                body = b"".join(
                    (b"." if l.startswith(b".") else b"") + l + b"\r\n"
                    for l in raw.rstrip(b"\r\n").split(b"\r\n")
                )
                self.send(f"+OK {len(raw)} octets\r\n".encode() + body + b".\r\n")
            elif command == "RETR":
                self.send("-ERR no such message\r\n")
            elif command == "DELE":
                self.send("+OK marked\r\n")
            else:
                self.send("-ERR unknown\r\n")

    def mailboxes(self):
        """(wire name, folder, attributes, uidvalidity), INBOX first, then by name."""
        out = []
        for folder in sorted(p for p in self.server.maildir.iterdir() if p.is_dir()):
            flags = folder / ".flags"
            validity = folder / ".uidvalidity"
            out.append((
                utf7_encode(folder.name),
                folder,
                flags.read_text().split() if flags.exists() else [],
                int(validity.read_text()) if validity.exists() else 1,
            ))
        out.sort(key=lambda m: m[0] != "INBOX")
        return out

    def imap(self):
        cfg = self.server
        selected = None
        self.send("* OK [CAPABILITY IMAP4rev1] fake ready\r\n")
        for line in self.lines():
            tag, _, rest = line.partition(" ")
            args = words(rest)
            command = args[0].upper() if args else ""
            record(cfg.log, self.conn, f"{tag} LOGIN {args[1] if len(args) > 1 else ''} ****"
                   if command == "LOGIN" else line)
            reply = b""
            if command == "CAPABILITY":
                reply = b"* CAPABILITY IMAP4rev1\r\n"
            elif command == "LOGIN":
                if args[1:3] != [cfg.user, cfg.password]:
                    self.send(f"{tag} NO [AUTHENTICATIONFAILED] wrong\r\n")
                    continue
            elif command == "LIST":
                reply = "".join(
                    f'* LIST ({" ".join(attrs)}) "/" "{wire}"\r\n'
                    for wire, _, attrs, _ in self.mailboxes()
                ).encode()
            elif command in ("EXAMINE", "SELECT"):
                found = [m for m in self.mailboxes() if len(args) > 1 and m[0] == args[1]]
                if not found:
                    self.send(f"{tag} NO no such mailbox\r\n")
                    continue
                selected = found[0]
                count = len(mails(selected[1]))
                reply = (f"* {count} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {selected[3]}] ok\r\n"
                         f"* OK [UIDNEXT {count + 1}] ok\r\n").encode()
            elif command == "UID" and selected and len(args) > 2:
                box = mails(selected[1])
                uids = list(range(1, len(box) + 1))
                sub = args[1].upper()
                if sub == "SEARCH":
                    found = in_set(args[3], uids) if args[2].upper() == "UID" else uids
                    reply = ("* SEARCH" + "".join(f" {u}" for u in found) + "\r\n").encode()
                elif sub == "FETCH":
                    for uid in in_set(args[2], uids):
                        raw = box[uid - 1][1]
                        reply += (f'* {uid} FETCH (UID {uid} INTERNALDATE "28-Nov-2026 09:00:00 +0900" '
                                  f"BODY[] {{{len(raw)}}}\r\n").encode() + raw + b")\r\n"
                else:
                    self.send(f"{tag} BAD unknown UID {sub}\r\n")
                    continue
            elif command == "LOGOUT":
                self.send(f"* BYE bye\r\n{tag} OK done\r\n")
                return
            else:
                self.send(f"{tag} BAD unknown {command}\r\n")
                continue
            self.send(reply + f"{tag} OK done\r\n".encode())


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True
    allow_reuse_address = True


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("protocol", choices=["pop3", "imap"])
    parser.add_argument("--maildir", required=True, type=Path)
    parser.add_argument("--user", required=True)
    parser.add_argument("--password-env", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--port-file", required=True)
    args = parser.parse_args()
    password = os.environ.get(args.password_env)
    if not password:
        sys.exit(f"fake_mail: {args.password_env} is not set")
    # A session of its own, so that the shell that started it can end without ending it.
    os.setsid()
    server = Server(("127.0.0.1", 0), Handler)
    server.protocol, server.maildir, server.log = args.protocol, args.maildir, args.log
    server.user, server.password = args.user, password
    tmp = args.port_file + ".tmp"
    with open(tmp, "w") as f:
        f.write(f"{server.server_address[1]}\n")
    os.replace(tmp, args.port_file)
    server.serve_forever()


if __name__ == "__main__":
    main()

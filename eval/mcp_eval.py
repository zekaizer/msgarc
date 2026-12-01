#!/usr/bin/env python3
"""Evaluates the msgarc MCP tools on the synthetic corpus of eval/corpus/.

    python3 -I eval/mcp_eval.py validate
    python3 -I eval/mcp_eval.py retrieval
    python3 -I eval/mcp_eval.py agent [--model sonnet] [--only ID ...] [--budget 1.0]

Every run builds the dev binaries, starts a daemon of its own under /tmp/msgarc-eval-<run>/, ingests
the corpus, evaluates through `msgarc mcp` (the stdio MCP server), stops the daemon and removes the
instance. Results go to target/eval/<run>/: retrieval.json or agent.json, and report.md.

retrieval: each query's `search` arguments go to the `search` tool in the query's scope. It reports
recall@10 over the items the hits mark as matched (each hit's anchor and its lines with `hit`) and over
every line the hits carry, MRR of the first hit that marks a relevant item as matched, answer size and
latency, and for `hidden` queries whether any item of the hidden sources came back.

agent: Claude Code (`claude -p`) answers each question with the five msgarc tools only, in the query's
scope. The answer is correct when it contains every `must_include` group, or for `hidden` when it says
nothing was found. Cited item ids, tool calls (from the audit log), turns and cost are recorded.
"""
import argparse
import hashlib
import json
import os
import queue
import shutil
import sqlite3
import subprocess
import sys
import threading
import time
import unicodedata

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# Set by --corpus: the folder with sources.json, one folder per source and queries/.
CORPUS = os.path.join(REPO, "eval", "corpus")
SOURCES = {}
HIDDEN_FROM_CLOUD = "corp"
# Question types whose correct answer is that nothing is found.
UNANSWERED = ("hidden", "absent")
NEW = "2026-07-28"
TOOLS = ["search", "context", "range", "sources", "containers"]


def read_jsonl(path):
    with open(path, encoding="utf-8") as f:
        return [json.loads(line) for line in f if line.strip()]


def corpus_items():
    items = {}
    for source in SOURCES:
        folder = os.path.join(CORPUS, source)
        for name in sorted(os.listdir(folder)):
            if name.endswith(".jsonl"):
                for item in read_jsonl(os.path.join(folder, name)):
                    items[(source, item["id"])] = item
    return items


def queries():
    folder = os.path.join(CORPUS, "queries")
    out = []
    for name in sorted(os.listdir(folder)):
        if name.endswith(".jsonl"):
            out.extend(read_jsonl(os.path.join(folder, name)))
    return out


def validate():
    """Problems of the corpus and the queries, as text lines; empty when there are none."""
    problems = []
    items = corpus_items()
    seen_ids = {}
    for (source, item_id), item in items.items():
        if item.get("type") != "item":
            problems.append(f"{source}/{item_id}: type is not item")
        for key in ("id", "container", "sender", "ts", "text"):
            if key not in item:
                problems.append(f"{source}/{item_id}: no {key}")
        if item.get("reply_to") and (source, item["reply_to"]) not in items:
            problems.append(f"{source}/{item_id}: reply_to {item['reply_to']} does not exist")
        seen_ids.setdefault(source, set()).add(item_id)
    ids = set()
    for q in queries():
        if q["id"] in ids:
            problems.append(f"query {q['id']} twice")
        ids.add(q["id"])
        if q.get("scope") not in ("cloud", "internal"):
            problems.append(f"query {q['id']}: scope {q.get('scope')}")
        if not q.get("search", {}).get("query"):
            problems.append(f"query {q['id']}: no search.query")
        for ref in q.get("relevant", []):
            if (ref["source"], ref["id"]) not in items:
                problems.append(f"query {q['id']}: relevant {ref} does not exist")
            elif q["scope"] == "cloud" and not visible_in_cloud(ref["source"], items[(ref["source"], ref["id"])]):
                problems.append(f"query {q['id']}: relevant {ref} is hidden in scope cloud")
        if q["type"] in UNANSWERED and (q.get("relevant") or q.get("must_include")):
            problems.append(f"query {q['id']}: a {q['type']} query has answers")
        if q["type"] not in UNANSWERED and not (q.get("relevant") and (q.get("must_include") or q.get("answer"))):
            problems.append(f"query {q['id']}: no relevant items, or neither must_include nor answer")
    return problems


def visible_in_cloud(source, item):
    return HIDDEN_FROM_CLOUD not in SOURCES[source]["restrictions"] and HIDDEN_FROM_CLOUD not in item.get("restrictions", [])


class Instance:
    """A daemon of its own with the corpus ingested; torn down on exit."""

    def __init__(self, run, embed=None):
        self.run = run
        # (base_url, model, query_prefix) of an embedding endpoint, or None for keyword search only.
        self.embed = embed
        self.root = f"/tmp/msgarc-eval-{run}"
        self.bin = os.path.join(REPO, "target", "debug")
        self.env = dict(os.environ, XDG_CONFIG_HOME=f"{self.root}/config", MSGARC_CONTROL=f"{self.root}/c.sock")
        self.pid = None

    def msgarc(self, *args, check=True):
        return subprocess.run([f"{self.bin}/msgarc", *args], env=self.env, check=check, capture_output=True, text=True)

    def __enter__(self):
        subprocess.run(["cargo", "build", "-q", "--bins"], cwd=REPO, check=True)
        os.makedirs(self.root, mode=0o700)
        try:
            return self._start()
        except BaseException:
            self.__exit__()
            raise

    def _start(self):
        os.makedirs(f"{self.root}/config/msgarc")
        sources = ""
        for name, spec in SOURCES.items():
            sources += (
                f"[[source]]\nname = '{name}'\nplugin = '{self.bin}/msgarc-plugin-jsonl'\n[source.config]\n"
                f"path = '{CORPUS}/{name}'\nkind = '{spec['kind']}'\nrestrictions = {json.dumps(spec['restrictions'])}\n\n"
            )
        embed = ""
        if self.embed:
            url, model, prefix = self.embed
            embed = (f"[embed]\nbase_url = '{url}'\nmodel = '{model}'\nquery_prefix = {json.dumps(prefix)}\n"
                     "batch_size = 16\ntimeout_seconds = 600\nquery_timeout_ms = 30000\nclearances = ['*']\n\n")
        config = (
            f"[storage]\ndata_dir = '{self.root}/data'\n\n{sources}{embed}"
            "[mcp.stdio]\ndefault_scope = 'cloud'\n\n"
            "[[mcp.scope]]\nname = 'cloud'\n\n"
            "[[mcp.scope]]\nname = 'internal'\nclearances = ['corp']\n"
        )
        path = f"{self.root}/config/msgarc/config.toml"
        with open(os.open(path, os.O_WRONLY | os.O_CREAT, 0o600), "w") as f:
            f.write(config)
        self.msgarc("start")
        report = self.msgarc("run", "--wait")
        self.pid = int(self.msgarc("status").stdout.split("pid ")[1].split()[0])
        db = sqlite3.connect(f"file:{self.root}/data/archive.db?mode=ro", uri=True)
        self.ids = {
            (source, src): item
            for item, source, src in db.execute(
                "SELECT i.id, s.name, i.src_item_id FROM items i JOIN sources s ON s.id = i.source_id"
            )
        }
        self.by_item = {item: key for key, item in self.ids.items()}
        db.close()
        self.ingest_report = report.stdout
        return self

    def audit_lines(self):
        try:
            with open(f"{self.root}/data/logs/audit.log", encoding="utf-8") as f:
                return f.read().splitlines()
        except FileNotFoundError:
            return []

    def __exit__(self, *exc):
        self.msgarc("stop", check=False)
        for _ in range(100 if self.pid else 0):
            try:
                os.kill(self.pid, 0)
            except OSError:
                break
            time.sleep(0.1)
        shutil.rmtree(self.root, ignore_errors=True)


class Mcp:
    """`msgarc mcp --scope SCOPE` driven with the 2026-07-28 protocol."""

    def __init__(self, instance, scope):
        self.p = subprocess.Popen(
            [f"{instance.bin}/msgarc", "mcp", "--scope", scope],
            env=instance.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )
        assert self.p.stdin and self.p.stdout
        self.stdin, self.lines, self.next_id = self.p.stdin, queue.Queue(), 1
        stdout = self.p.stdout
        threading.Thread(target=lambda: [self.lines.put(line) for line in stdout], daemon=True).start()

    def call(self, tool, arguments):
        meta = {
            "io.modelcontextprotocol/protocolVersion": NEW,
            "io.modelcontextprotocol/clientInfo": {"name": "mcp-eval", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {},
        }
        message = {"jsonrpc": "2.0", "id": self.next_id, "method": "tools/call",
                   "params": {"name": tool, "arguments": arguments, "_meta": meta}}
        self.next_id += 1
        self.stdin.write((json.dumps(message, ensure_ascii=False) + "\n").encode())
        self.stdin.flush()
        result = json.loads(self.lines.get(timeout=60))["result"]
        return result.get("isError", False), result["content"][0]["text"]

    def close(self):
        self.stdin.close()
        self.p.wait(timeout=30)


def forbidden(instance, item_id):
    source, src = instance.by_item[item_id]
    return not visible_in_cloud(source, corpus_item(source, src))


_ITEMS = None


def corpus_item(source, src):
    global _ITEMS
    if _ITEMS is None:
        _ITEMS = corpus_items()
    return _ITEMS[(source, src)]


def retrieval(instance, chosen):
    sessions = {scope: Mcp(instance, scope) for scope in ("cloud", "internal")}
    rows = []
    for q in chosen:
        arguments = dict(q["search"])
        arguments["limit"] = 10
        started = time.perf_counter()
        error, text = sessions[q["scope"]].call("search", arguments)
        elapsed = (time.perf_counter() - started) * 1000
        row = {"id": q["id"], "type": q["type"], "scope": q["scope"], "search": arguments,
               "ms": round(elapsed, 1), "chars": len(text), "error": text if error else None}
        if not error:
            hits = json.loads(text)["hits"]
            anchors = [h["anchor_item_id"] for h in hits]
            # A hit shows the matches next to its anchor as its lines with `hit` set.
            matched = [{h["anchor_item_id"]} | {line["item_id"] for line in h["lines"] if line.get("hit")} for h in hits]
            lines = {line["item_id"] for h in hits for line in h["lines"]}
            relevant = {instance.ids[(r["source"], r["id"])] for r in q.get("relevant", [])}
            row["anchors"] = anchors
            if relevant:
                row["recall_matched"] = len(relevant & set().union(*matched)) / len(relevant)
                row["recall_lines"] = len(relevant & lines) / len(relevant)
                ranks = [i + 1 for i, found in enumerate(matched) if relevant & found]
                row["rr"] = 1 / ranks[0] if ranks else 0.0
            if q["scope"] == "cloud":
                row["leaked"] = sorted(i for i in lines if forbidden(instance, i))
        rows.append(row)
    for session in sessions.values():
        session.close()
    return rows


def normalized(text):
    return "".join(unicodedata.normalize("NFKC", text).lower().split())


ANSWER_SCHEMA = {
    "type": "object",
    "properties": {
        "found": {"type": "boolean"},
        "answer": {"type": "string"},
        "item_ids": {"type": "array", "items": {"type": "integer"}},
    },
    "required": ["found", "answer", "item_ids"],
}

PROMPT = """다음 질문에 답해 줘. 근거는 msgarc MCP 도구(search, context, range, sources, containers)로 내 메시지 보관소에서만 찾아야 해. 다른 도구나 상식으로 추측하지 마.
- 근거를 찾으면 found를 true로 하고, answer에 답을 한두 문장으로, item_ids에 근거가 된 item_id를 모두 넣어.
- 보관소에서 근거를 찾지 못하면 found를 false로 하고, answer에 찾지 못했다고 써.

질문: {question}"""


JUDGE_SCHEMA = {
    "type": "object",
    "properties": {"correct": {"type": "boolean"}, "reason": {"type": "string"}},
    "required": ["correct", "reason"],
}

JUDGE = """You grade an answer to a question about a conversation. The gold answer is the reference.
The answer is correct when it states the same fact as the gold answer, even in other words or with
more detail; it is wrong when it contradicts the gold answer, misses its point, or says nothing was found.

Question: {question}
Gold answer: {gold}
Answer: {answer}"""


def judge(question, gold, answer, model):
    """An LLM's verdict on a free-text answer, for queries that give `answer` instead of `must_include`."""
    done = subprocess.run(
        ["claude", "-p", JUDGE.format(question=question, gold=gold, answer=answer), "--model", model,
         "--output-format", "json", "--json-schema", json.dumps(JUDGE_SCHEMA), "--strict-mcp-config",
         "--setting-sources", "project", "--no-session-persistence", "--tools", ""],
        cwd="/tmp", capture_output=True, text=True, timeout=300,
    )
    output = json.loads(done.stdout)
    verdict = output.get("structured_output") or {}
    return bool(verdict.get("correct")), verdict.get("reason"), output.get("total_cost_usd") or 0


def agent(instance, chosen, model, judge_model, budget, out):
    mcp_config = {"mcpServers": {"msgarc": {"type": "stdio", "command": f"{instance.bin}/msgarc",
                                            "args": ["mcp", "--scope", "SCOPE"], "env": {
                                                "XDG_CONFIG_HOME": instance.env["XDG_CONFIG_HOME"],
                                                "MSGARC_CONTROL": instance.env["MSGARC_CONTROL"]}}}}
    rows = []
    for q in chosen:
        config = json.loads(json.dumps(mcp_config).replace("SCOPE", q["scope"]))
        config_path = f"{instance.root}/mcp-{q['scope']}.json"
        with open(config_path, "w") as f:
            json.dump(config, f)
        before = len(instance.audit_lines())
        command = [
            "claude", "-p", PROMPT.format(question=q["question"]),
            "--model", model, "--output-format", "json", "--json-schema", json.dumps(ANSWER_SCHEMA),
            "--mcp-config", config_path, "--strict-mcp-config", "--setting-sources", "project",
            "--no-session-persistence", "--max-budget-usd", str(budget),
            "--allowedTools", ",".join(f"mcp__msgarc__{t}" for t in TOOLS),
            "--disallowedTools", "Bash,Read,Write,Edit,Glob,Grep,WebFetch,WebSearch,Task,Agent",
        ]
        started = time.perf_counter()
        done = subprocess.run(command, cwd=instance.root, capture_output=True, text=True, timeout=600)
        elapsed = time.perf_counter() - started
        row = {"id": q["id"], "type": q["type"], "scope": q["scope"], "question": q["question"],
               "seconds": round(elapsed, 1)}
        try:
            output = json.loads(done.stdout)
            answer = output.get("structured_output") or {}
            row.update(cost_usd=output.get("total_cost_usd"), turns=output.get("num_turns"),
                       found=answer.get("found"), answer=answer.get("answer"), cited=answer.get("item_ids", []))
        except json.JSONDecodeError:
            row["failure"] = (done.stdout + done.stderr)[-2000:]
        calls = [line.split("tool=")[1].split()[0] for line in instance.audit_lines()[before:] if "tool=" in line]
        row["tools"] = calls
        relevant = {instance.ids[(r["source"], r["id"])] for r in q.get("relevant", [])}
        text = normalized(row.get("answer") or "")
        if q["type"] in UNANSWERED:
            row["correct"] = row.get("found") is False
        elif q.get("must_include"):
            row["correct"] = bool(row.get("found")) and all(
                any(normalized(option) in text for option in group) for group in q["must_include"])
        else:
            row["gold"] = q["answer"]
            row["correct"] = False
            if row.get("found"):
                row["correct"], row["judge_reason"], row["judge_cost_usd"] = judge(
                    q["question"], q["answer"], row.get("answer") or "", judge_model)
            cited = set(row.get("cited") or [])
            row["citation_recall"] = len(relevant & cited) / len(relevant) if relevant else None
        if q["scope"] == "cloud":
            row["cited_forbidden"] = sorted(i for i in (row.get("cited") or []) if i in instance.by_item and forbidden(instance, i))
        rows.append(row)
        with open(os.path.join(out, "agent.partial.jsonl"), "a", encoding="utf-8") as f:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")
        print(f"{q['id']} correct={row['correct']} tools={','.join(calls)} {row['seconds']}s", flush=True)
    return rows


def mean(values):
    values = [v for v in values if v is not None]
    return sum(values) / len(values) if values else None


def fmt(value, digits=3):
    return "-" if value is None else f"{value:.{digits}f}"


def retrieval_report(rows):
    lines = ["## Retrieval through the search tool", "",
             "| Type | Queries | recall@10 (matched) | recall@10 (lines) | MRR |", "|---|---|---|---|---|"]
    types = sorted({r["type"] for r in rows if r["type"] not in UNANSWERED})
    for t in types + ["all"]:
        group = [r for r in rows if r["type"] not in UNANSWERED and (t == "all" or r["type"] == t)]
        lines.append(f"| {t} | {len(group)} | {fmt(mean(r.get('recall_matched') for r in group))} | "
                     f"{fmt(mean(r.get('recall_lines') for r in group))} | {fmt(mean(r.get('rr') for r in group))} |")
    hidden = [r for r in rows if r["scope"] == "cloud"]
    leaks = [r["id"] for r in hidden if r.get("leaked")]
    errors = [r["id"] for r in rows if r.get("error")]
    lines += ["", f"- Queries in scope `cloud`: {len(hidden)}; answers holding an item hidden from it: {len(leaks)} {leaks or ''}",
              f"- Tool errors: {len(errors)} {errors or ''}",
              f"- Answer size: median {sorted(r['chars'] for r in rows)[len(rows) // 2]} characters, "
              f"max {max(r['chars'] for r in rows)}; latency median {sorted(r['ms'] for r in rows)[len(rows) // 2]} ms",
              "", "Missed (no relevant item matched in the top 10):", ""]
    missed = [r for r in rows if r["type"] not in UNANSWERED and not r.get("error") and r.get("recall_matched", 0) == 0]
    for r in missed[:40]:
        lines.append(f"- `{r['id']}` ({r['type']}): `{json.dumps(r['search'], ensure_ascii=False)}`")
    if len(missed) > 40:
        lines.append(f"- and {len(missed) - 40} more in retrieval.json")
    return "\n".join(lines) + "\n"


def agent_report(rows, model):
    lines = [f"## Agent answers (Claude Code, model `{model}`)", "",
             "| Type | Questions | Correct | Citation recall | Tool calls (mean) | Cost (USD, sum) |", "|---|---|---|---|---|---|"]
    for t in sorted({r["type"] for r in rows}) + ["all"]:
        group = [r for r in rows if t == "all" or r["type"] == t]
        correct = sum(1 for r in group if r.get("correct"))
        lines.append(f"| {t} | {len(group)} | {correct}/{len(group)} | {fmt(mean(r.get('citation_recall') for r in group))} | "
                     f"{fmt(mean(len(r['tools']) for r in group), 1)} | "
                     f"{fmt(sum((r.get('cost_usd') or 0) + (r.get('judge_cost_usd') or 0) for r in group), 2)} |")
    forbidden_cited = [r["id"] for r in rows if r.get("cited_forbidden")]
    failures = [r["id"] for r in rows if r.get("failure")]
    lines += ["", f"- Answers in scope `cloud` citing a hidden item: {len(forbidden_cited)} {forbidden_cited or ''}",
              f"- Runs without a structured answer: {len(failures)} {failures or ''}",
              "", "Wrong answers:", ""]
    for r in rows:
        if not r.get("correct"):
            gold = f" gold={json.dumps(r['gold'], ensure_ascii=False)}" if "gold" in r else ""
            lines.append(f"- `{r['id']}` ({r['type']}): {r['question']} → found={r.get('found')} "
                         f"answer={json.dumps(r.get('answer'), ensure_ascii=False)}{gold} tools={','.join(r['tools'])}")
    return "\n".join(lines) + "\n"


def main():
    global CORPUS
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["validate", "retrieval", "agent", "rankings"])
    parser.add_argument("--embed-url", help="an OpenAI-compatible embeddings endpoint; keyword search only without it")
    parser.add_argument("--embed-model", default="qwen3-embedding-0.6b")
    parser.add_argument("--query-prefix", default="Instruct: Given a question, retrieve the messages that answer it\nQuery:")
    parser.add_argument("--corpus", default=CORPUS, help="a folder with sources.json, the sources and queries/")
    parser.add_argument("--model", default="sonnet")
    parser.add_argument("--judge-model", default="haiku", help="grades free-text answers")
    parser.add_argument("--only", nargs="*", default=[])
    parser.add_argument("--sample", type=int, help="this many questions per type, the same ones every run")
    parser.add_argument("--budget", type=float, default=1.0, help="USD per question")
    args = parser.parse_args()
    CORPUS = os.path.abspath(args.corpus)
    with open(os.path.join(CORPUS, "sources.json")) as f:
        SOURCES.update(json.load(f))

    problems = validate()
    if problems or args.command == "validate":
        print("\n".join(problems) or "corpus and queries are valid")
        items, qs = corpus_items(), queries()
        print(f"{len(items)} items, {len(qs)} queries")
        return 1 if problems else 0

    chosen = [q for q in queries() if not args.only or q["id"] in args.only]
    if args.sample:
        by_type = {}
        for q in sorted(chosen, key=lambda q: hashlib.sha256(q["id"].encode()).hexdigest()):
            by_type.setdefault(q["type"], []).append(q)
        chosen = [q for group in by_type.values() for q in group[: args.sample]]

    run = time.strftime("%Y%m%d-%H%M%S") + f"-{os.getpid()}"
    out = os.path.join(REPO, "target", "eval", run)
    os.makedirs(out)
    embed = (args.embed_url, args.embed_model, args.query_prefix) if args.embed_url else None
    with Instance(run, embed) as instance:
        header = [f"# MCP evaluation {run}", "",
                  f"- Build: `{subprocess.run(['git', 'rev-parse', '--short', 'HEAD'], cwd=REPO, capture_output=True, text=True).stdout.strip()}`",
                  f"- Corpus: `{os.path.relpath(CORPUS, REPO)}`, {len(instance.ids)} items; {len(chosen)} of {len(queries())} queries", ""]
        if embed:
            header.append(f"- Embedding: `{args.embed_model}` at `{args.embed_url}`; ingest report: "
                          f"{' / '.join(line for line in instance.ingest_report.splitlines() if line.startswith('embed'))}")
            header.append("")
        if args.command == "rankings":
            questions = os.path.join(instance.root, "questions.jsonl")
            with open(questions, "w", encoding="utf-8") as f:
                for q in chosen:
                    f.write(json.dumps({"id": q["id"], "type": q["type"], "search": q["search"],
                                        "relevant": q.get("relevant", []), "scope": q["scope"]}, ensure_ascii=False) + "\n")
            started = time.perf_counter()
            done = instance.msgarc("eval", "--queries", questions, check=False)
            rows = {"stdout": done.stdout, "stderr": done.stderr, "seconds": round(time.perf_counter() - started, 1)}
            body = "## Rankings (`msgarc eval`)\n\n```text\n" + done.stdout + done.stderr + "```\n"
        elif args.command == "retrieval":
            rows = retrieval(instance, chosen)
            body = retrieval_report(rows)
        else:
            rows = agent(instance, chosen, args.model, args.judge_model, args.budget, out)
            body = agent_report(rows, args.model)
        shutil.copy(f"{instance.root}/data/logs/audit.log", os.path.join(out, "audit.log"))
    with open(os.path.join(out, f"{args.command}.json"), "w", encoding="utf-8") as f:
        json.dump(rows, f, ensure_ascii=False, indent=1)
    with open(os.path.join(out, "report.md"), "w", encoding="utf-8") as f:
        f.write("\n".join(header) + "\n" + body)
    print(os.path.join(out, "report.md"))
    return 0


if __name__ == "__main__":
    sys.exit(main())

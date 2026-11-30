#!/usr/bin/env python3
"""Converts the LoCoMo benchmark into a corpus that mcp_eval.py runs on.

    python3 -I eval/convert_locomo.py .local/eval/locomo/raw/locomo10.json .local/eval/locomo/corpus

LoCoMo (Maharana et al., 2024; github.com/snap-research/locomo) holds 10 long multi-session
conversations between two speakers and questions whose evidence is a list of dialogue ids. It is
licensed CC BY-NC 4.0, so neither the data nor this output enters the repository; keep both under
.local/.

Each conversation becomes one container of the source `locomo`, each turn one item with the id
`<sample>:<dia_id>`. A turn's time is its session's time, as local time, plus one minute per turn,
since LoCoMo times sessions only. Run the conversion in the time zone of the daemon. A shared image becomes `[image: <caption>]` after the text. Questions of
categories 1 to 4 keep their evidence as `relevant` and their answer as `answer`; category 5
(adversarial: the conversation does not say) becomes type `absent`, answered correctly by not
finding anything.
"""
import datetime
import json
import os
import sys

# The category numbers as the LoCoMo code uses them.
CATEGORIES = {1: "multi-hop", 2: "temporal", 3: "open-domain", 4: "single-hop", 5: "absent"}


def session_time(text):
    # "1:56 pm on 8 May, 2023", a wall-clock time without a zone. It is taken as local time here, where
    # the daemon also runs, so that the tools show the date and time the conversation names; in UTC,
    # every session after 15:00 would show the next day in UTC+9.
    return datetime.datetime.strptime(text.strip(), "%I:%M %p on %d %B, %Y").astimezone()


def main(source, out):
    samples = json.load(open(source, encoding="utf-8"))
    os.makedirs(os.path.join(out, "locomo"), exist_ok=True)
    os.makedirs(os.path.join(out, "queries"), exist_ok=True)
    with open(os.path.join(out, "sources.json"), "w") as f:
        json.dump({"locomo": {"kind": "chat", "restrictions": []}}, f, indent=1)
    turns = queries = skipped = 0
    for sample in samples:
        sample_id = sample["sample_id"]
        conversation = sample["conversation"]
        name = f"{conversation['speaker_a']} & {conversation['speaker_b']}"
        dia_ids = set()
        lines = []
        sessions = sorted(
            (int(key.split("_")[1]), key) for key in conversation
            if key.startswith("session_") and not key.endswith("date_time")
        )
        for number, key in sessions:
            start = session_time(conversation[f"{key}_date_time"])
            for index, turn in enumerate(conversation[key]):
                text = turn["text"]
                if turn.get("blip_caption"):
                    text = f"{text} [image: {turn['blip_caption']}]"
                ts = (start + datetime.timedelta(minutes=index)).isoformat()
                lines.append(json.dumps({
                    "type": "item", "id": f"{sample_id}:{turn['dia_id']}",
                    "container": {"id": sample_id, "name": name},
                    "sender": {"id": turn["speaker"].lower(), "name": turn["speaker"]},
                    "ts": ts, "seq": number * 10_000 + index, "text": text,
                }, ensure_ascii=False))
                dia_ids.add(turn["dia_id"])
        with open(os.path.join(out, "locomo", f"{sample_id}.jsonl"), "w", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")
        turns += len(lines)

        rows = []
        for number, qa in enumerate(sample["qa"], 1):
            category = CATEGORIES[qa["category"]]
            # Some evidence entries hold several ids separated by ';' or ','.
            evidence = [
                part.strip() for entry in qa.get("evidence", [])
                for part in entry.replace(";", ",").split(",") if part.strip()
            ]
            relevant = [{"source": "locomo", "id": f"{sample_id}:{e}"} for e in evidence if e in dia_ids]
            row = {"id": f"{sample_id}-q{number:03d}", "type": category, "question": qa["question"],
                   "search": {"query": qa["question"], "mode": "any"}, "scope": "cloud"}
            if category == "absent":
                row.update(relevant=[], must_include=[])
            elif not relevant:
                skipped += 1
                continue
            else:
                row.update(relevant=relevant, answer=str(qa["answer"]))
            rows.append(json.dumps(row, ensure_ascii=False))
        with open(os.path.join(out, "queries", f"{sample_id}.jsonl"), "w", encoding="utf-8") as f:
            f.write("\n".join(rows) + "\n")
        queries += len(rows)
    print(f"{len(samples)} conversations, {turns} turns, {queries} questions, {skipped} without usable evidence")


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:3]))

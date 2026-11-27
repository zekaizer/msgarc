"""A plugin written with no care for encodings: text-mode stdin and print()."""
import json
import sys

request = json.loads(sys.stdin.readline() or "{}")
record = {"type": "item", "body": "주간회의 일정 공유", "echo": request.get("config", {}).get("path", "")}
print(json.dumps(record, ensure_ascii=False))

"""The same plugin, with both streams fixed to UTF-8 and LF in code."""
import json
import sys

sys.stdin.reconfigure(encoding="utf-8")
sys.stdout.reconfigure(encoding="utf-8", newline="\n")
request = json.loads(sys.stdin.readline() or "{}")
record = {"type": "item", "body": "주간회의 일정 공유", "echo": request.get("config", {}).get("path", "")}
print(json.dumps(record, ensure_ascii=False))

#!/usr/bin/env python3
"""One line per exchange: the sequence the client walked against the echo hub."""

import json
import os
import sys

TRANSCRIPT = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "transcript.jsonl"
)

for line in open(TRANSCRIPT):
    record = json.loads(line)
    if record.get("kind") != "exchange":
        continue
    headers = record.get("headers", {})
    body = record.get("request_body") or {}
    auth = "auth" if "authorization" in headers else "NOAUTH"
    extra = ""
    for name in ("content-type", "range", "location", "x-repo-commit", "x-linked-etag", "x-linked-size", "etag"):
        if name in headers:
            extra += f" {name}={headers[name][:70]}"
    print(
        f"{record['label']:<12} #{record['n']:>3} {record['method']:<4} "
        f"{record['path'][:78]:<78} -> {record['response_status']} "
        f"({auth}; {body.get('len', 0)}B){extra}"
    )

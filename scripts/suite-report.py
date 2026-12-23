#!/usr/bin/env python3
"""Merges the results of a suite's shards and compares them with tests/suites/known-failures.json.

  python3 scripts/suite-report.py SUITE RESULTS.jsonl...

Prints a markdown summary. Exits 1 when a case fails that is not a known failure.
"""

import json
import os
import sys

root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
suite, files = sys.argv[1], sys.argv[2:]
with open(os.path.join(root, "tests/suites/known-failures.json")) as f:
    known = json.load(f).get(suite, {})
last = {}
for path in files:
    with open(path) as f:
        for line in f:
            if line.strip():
                r = json.loads(line)
                last[f"{r['example']}#{r['case']}"] = r
by = {s: sorted(k for k, r in last.items() if r["status"] == s) for s in ("pass", "fail", "skip")}
# The registry did not answer, even on the retry: says nothing about the builder.
infra = [k for k in by["fail"] if k not in known and "error class: infra" in last[k]["detail"]]
new = [k for k in by["fail"] if k not in known and k not in infra]
fixed = [k for k in by["pass"] if k in known]


def cell(text):
    lines = [l for l in text.splitlines() if l.strip()]
    text = next((l for l in lines if "error" in l.lower()), lines[0] if lines else "")
    return text.replace("|", "\\|").replace("`", "'")[:300]


print(f"### {suite}: {len(by['pass'])} of {len(last) - len(by['skip'])} pass")
print(f"\n{len(by['fail'])} fail ({len(new)} new), {len(by['skip'])} skipped.\n")
if new:
    print("| new failure | detail |\n| --- | --- |")
    for k in new:
        print(f"| {k} | `{cell(last[k]['detail'])}` |")
if infra:
    print("\nA package registry did not answer: " + ", ".join(infra))
second = [k for k in by["pass"] if last[k].get("retried")]
if second:
    print("\nPassed only on the second try: " + ", ".join(second))
if fixed:
    print("\nKnown failures that pass now: " + ", ".join(fixed))
if any(k in known for k in by["fail"]):
    print("\n<details><summary>Known failures</summary>\n")
    for k in by["fail"]:
        if k in known:
            print(f"- {k}: {known[k]}")
    print("\n</details>")
sys.exit(1 if new or not last else 0)

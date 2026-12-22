#!/usr/bin/env python3
"""List where the product states or assumes a rule, and which of those files a claim covers.

    inventory.py > evidence/inventory.tsv

This finds places, not rules. A comment can hold several rules, and a rule nobody wrote down leaves no trace here.
"""
import collections
import csv
import re
import subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
RULE = re.compile(
    r"\b(never|always|must|exactly|at most|at least|only once|cannot|idempotent|no more than|invariant|guarantee[sd]?)\b", re.I)
PANIC = re.compile(r"\.expect\(|\bunreachable!|\bpanic!|\.unwrap\(\)|\b(debug_)?assert(_eq|_ne)?!|\bthrow new\b")
TABLE_RULE = re.compile(r"\b(CHECK|UNIQUE|PRIMARY KEY|REFERENCES|NOT NULL|EXCLUDE)\b")
# The task leaves these out: security, access, abuse and secrets.
EXCLUDED = re.compile(
    r"auth|permission|privile|privacy|secret|token|crypt|sign(ed|ature|ing)|verif|vouch|gate_|_gate|moderat|automod|raid|spam|abuse"
    r"|ban|warn|quarantine|admission|rate_limit|redact|safety|erasure|scope", re.I)

files = subprocess.run(["git", "ls-files", "crates/*/src/*.rs", "wrangler/src/*.ts", "crates/cutover/migrations/*.sql"],
                       cwd=ROOT, capture_output=True, text=True, check=True).stdout.split()
claims = collections.Counter()
for row in csv.DictReader((HERE / "claims.tsv").open(), delimiter="\t"):
    claims[row["code"].split("#")[0]] += 1

totals = collections.defaultdict(collections.Counter)
print("file", "scope", "stated_rules", "assumed_by_panic", "table_rules", "claims", sep="\t")
for name in files:
    if re.search(r"test|acceptance|fixture|/bin/|voice-probe|crates/sqlx", name):
        continue
    lines = re.split(r"\n#\[cfg\(test\)\]\n(?:#\[path[^\n]*\n)?mod ", (ROOT / name).read_text())[0].splitlines()
    comments = [line for line in lines if line.lstrip().startswith(("//", "*", "/*", "--"))]
    code = [line for line in lines if not line.lstrip().startswith(("//", "*", "/*", "--"))]
    found = collections.Counter(
        stated=sum(bool(RULE.search(line)) for line in comments),
        panic=sum(bool(PANIC.search(line)) for line in code),
        table=sum(bool(TABLE_RULE.search(line)) for line in code) if name.endswith(".sql") else 0,
    )
    if not found.total() and not claims[name]:
        continue
    scope = "excluded" if EXCLUDED.search(Path(name).stem) else "in"
    print(name, scope, found["stated"], found["panic"], found["table"], claims[name], sep="\t")
    group = totals[(name.split("/src/")[0].split("/migrations")[0], scope)]
    group.update(found, files=1, covered=claims[name] > 0, claims=claims[name])
for (part, scope), group in sorted(totals.items()):
    print(f"# {part} ({scope}): {group['files']} files, {group['stated']} stated rules, {group['panic']} panics, "
          f"{group['table']} table rules. {group['covered']} files have {group['claims']} claims.")

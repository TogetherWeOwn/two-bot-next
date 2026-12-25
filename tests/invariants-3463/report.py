#!/usr/bin/env python3
"""Check that every claim has one check with the expected verdict, and that every check has a claim. A broken rule
must also fail with the message in evidence/traces.txt, so another failure cannot pass for the known one.

    report.py OUT      reads OUT/verdicts.tsv, writes OUT/results.tsv, exits 1 on a surprise
"""
import collections
import csv
import re
import sys
from pathlib import Path

HERE, OUT = Path(__file__).resolve().parent, Path(sys.argv[1])
claims = {row["claim"]: row for row in csv.DictReader((HERE / "claims.tsv").open(), delimiter="\t")}
verdicts = dict(line.split("\t") for line in (OUT / "verdicts.tsv").read_text().splitlines())
covered = dict(line.split("\t") for line in (OUT / "covered.tsv").read_text().splitlines())

traces = {}
for block in (HERE / "evidence/traces.txt").read_text().strip().split("\n\n"):
    name, *lines = block.splitlines()
    traces[name] = "\n".join(line.strip() for line in lines)
# What each failed test printed.
printed = {}
for log in ("broken.log", "replay.log"):
    for name, text in re.findall(r"^---- (\S+) stdout ----\n(.*?)(?=^---- |^failures:$)", (OUT / log).read_text(), re.M | re.S):
        printed[name.split("::")[-1]] = "\n".join(line.strip() for line in text.splitlines())

surprises = [f"{name}: no claim" for name in sorted(verdicts.keys() - claims.keys())]
counts = collections.Counter()
with (OUT / "results.tsv").open("w") as results:
    print("claim", "proof", "expected", "result", "cases", sep="\t", file=results)
    for name, claim in claims.items():
        path, function = claim["code"].split("#")
        if not re.search(rf"fn {function}\b", (HERE.parents[1] / path).read_text()):
            surprises.append(f"{name}: {claim['code']} does not exist")
        expected = "FAILED" if claim["proof"] == "broken" else "ok"
        result = verdicts.get(name, "did not run")
        if result != expected:
            surprises.append(f"{name}: expected {expected}, got {result}")
        elif expected == "FAILED" and (name not in traces or traces[name] not in printed.get(name, "")):
            surprises.append(f"{name}: failed for another reason than evidence/traces.txt gives")
        counts[claim["proof"]] += result == expected
        print(name, claim["proof"], expected, result, covered.get(name, "-"), sep="\t", file=results)
print(f"{len(claims)} claims:", ", ".join(f"{count} {proof}" for proof, count in counts.items()))
print(*surprises, sep="\n")
sys.exit(bool(surprises))

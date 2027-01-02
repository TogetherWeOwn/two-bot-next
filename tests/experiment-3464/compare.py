"""Counts doubled, lost and changed effects: python3 compare.py before.json after.json > results.md

It also reads the results kept in raw/, which are the same files packed with xz.
"""

import lzma
import re
import sys
from collections import Counter
from collections.abc import Iterable, Sequence

import events
from replay import DELIVERIES
from replay_data import Effects, Results, results

Detail = tuple[str, str, str | None]
Changes = dict[str, list[Detail]]
Measurement = tuple[int, Counter[str], Changes]


def row_kind(row: str):
    """The table, and the event type in the tables that hold many."""
    table, _, shape = row.partition("\t")
    found = re.search(r'"event_type": "([^"]*)"', shape)
    return table, found[1] if found else ""


def changes(got: Counter[str], want: Counter[str]) -> tuple[Counter[str], list[Detail]]:
    """Multiset difference by kind of row. A row that only changed counts once: up is doubled, down is lost."""
    result: Counter[str] = Counter()
    details: list[Detail] = []
    extra, missing = Counter(got) - Counter(want), Counter(want) - Counter(got)
    for wanted in sorted({row_kind(k) for k in (*extra, *missing)}):
        more = sorted(k for k in extra.elements() if row_kind(k) == wanted)
        less = sorted(k for k in missing.elements() if row_kind(k) == wanted)
        while more and less:
            new, old = more.pop(), less.pop()
            numbers = [[int(n[0]) for n in re.finditer(r"(?<![\w.])\d+(?![\w.])", row)] for row in (new, old)]
            kind = "changed" if len(numbers[0]) != len(numbers[1]) or numbers[0] == numbers[1] else \
                "doubled" if numbers[0] > numbers[1] else "lost"
            result[kind] += 1
            details.append((kind, old, new))
        for kind, rows in (("doubled", more), ("lost", less)):
            result[kind] += len(rows)
            details += [(kind, row, None) for row in rows]
    return result, details


def rows_of(run: Effects, case: str):
    """The one long voice visit lasts as long as the replay takes, 62 seconds or a bit more. Whole minutes count."""
    rows: Counter[str] = Counter()
    for row, count in run.get(case, {}).items():
        rows[re.sub(r'(durationSeconds\\*": ?)(\d+)', lambda m: f"{m[1]}{int(m[2]) // 60}", row)] += count
    return rows


def label(row: str):
    table, _, shape = row.partition("\t")
    for key in ("event_type", "action", "outcome", "state", "path"):
        if found := re.search(rf'"{key}": "([^"]*)"', shape):
            return f"{table} {found[1]}"
    return table


def load(path: str) -> Results:
    with (lzma.open if path.endswith(".xz") else open)(path, "rt") as file:
        return results(file.read())


def table(title: str, header: Sequence[str], rows: Iterable[Sequence[str]]):
    print(f"\n### {title}\n\n| {' | '.join(header)} |\n|{'---|' * len(header)}")
    for row in rows:
        print(f"| {' | '.join(map(str, row))} |")


def total_changes(got: Effects, want: Effects, cases: list[str]) -> Measurement:
    """All cases of one run against another: (events affected, counts, {case: details})."""
    total: Counter[str] = Counter()
    found: Changes = {}
    for case in cases:
        result, details = changes(rows_of(got, case), rows_of(want, case))
        total += result
        if details:
            found[case] = details
    return len(found), total, found


def spread(numbers: list[int]):
    low, high = min(numbers), max(numbers)
    return str(low) if low == high else f"{low} to {high}"


def summary(measured: list[Measurement]):
    return [spread([m[0] for m in measured])] + [spread([m[1][k] for m in measured]) for k in ("doubled", "lost", "changed")]


def by_event(found: dict[str, Changes]):
    """{case: {delivery: details}} as table rows."""
    for case, deliveries in found.items():
        what = sorted({f"{kind}: {label(row)}" for details in deliveries.values() for kind, row, _ in details})
        yield case, "; ".join(what), ", ".join(deliveries)


def main():
    verbose = "-v" in sys.argv
    files = [load(p) for p in sys.argv[1:] if p != "-v"]
    all_cases = events.build(1_790_000_000_000)[1]
    # A result can be older than events.py and hold a case that is gone from it.
    sent = dict.fromkeys([c.name for c in all_cases] + [c for data in files for r in data["runs"] for c in r.get("effects", {})])
    sent.pop("(shared)", None)
    cases = [*sent, "(shared)"]
    header = ("Delivery", "Compared with", f"Events affected, of {len(sent)}", "Doubled", "Lost", "Changed")
    versions: list[tuple[str, dict[tuple[str, int], Effects], range]] = []
    for data in files:
        runs = {(r["delivery"], r["round"]): r["effects"] for r in data["runs"] if "effects" in r}
        rounds = range(1, max(r["round"] for r in data["runs"]) + 1)
        versions.append((data["label"], runs, rounds))
        print(f"\n## {data['label']}, {len(rounds)} rounds")
        for run in data["runs"]:
            for problem in run.get("exits", []) + ([run["error"]] if "error" in run else []):
                print(f"\n- {run['delivery']}, round {run['round']}: {problem}")
        found: dict[str, Changes] = {}
        rows: list[tuple[str, ...]] = []
        for delivery, (reference, _) in DELIVERIES.items():
            if reference is None:
                continue
            measured = [total_changes(runs[delivery, r], runs[reference, r], cases)
                        for r in rounds if (delivery, r) in runs and (reference, r) in runs]
            if not measured:
                continue
            rows.append((delivery, reference, *summary(measured)))
            for _, _, details in measured:
                for case, changed in details.items():
                    found.setdefault(case, {}).setdefault(delivery, changed)
                    if verbose:
                        for kind, row, new in changed:
                            print(f"{data['label']} | {delivery} | {case} | {kind} | {row} | {new or ''}", file=sys.stderr)
        table("Delivered twice, compared with once", header, rows)
        table("By event", ("Event", "What doubled, was lost or changed", "In"), by_event(found))
        if ("once", 1) in runs and ("real repeat", 1) in runs:
            once, repeat = (runs[d, 1] for d in ("once", "real repeat"))
            table("Real repeats that leave no second effect", ("Event", "Why"), [
                (c.name, c.note) for c in all_cases if not Counter(repeat.get(c.name, {})) - Counter(once.get(c.name, {}))])
    if len(versions) == 2:
        (old, before, rounds), (new_label, after, _) = versions
        rows, found = [], {}
        for delivery in ("once", "real repeat"):
            measured = [total_changes(after[delivery, r], before[delivery, r], cases)
                        for r in rounds if (delivery, r) in before and (delivery, r) in after]
            if measured:
                rows.append((delivery, old, *summary(measured)))
            for _, _, details in measured:
                for case, changed in details.items():
                    found.setdefault(case, {}).setdefault(delivery, changed)
                    if verbose:
                        for kind, row, now in changed:
                            print(f"{new_label} vs {old} | {delivery} | {case} | {kind} | {row} | {now or ''}", file=sys.stderr)
        print(f"\n## {new_label} compared with {old}, every event delivered once")
        table("Totals", header, rows)
        table("By event", ("Event", "What doubled, was lost or changed", "In"), by_event(found))


if __name__ == "__main__":
    main()

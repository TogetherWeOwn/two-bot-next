"""Summarize paired hosted benchmark metrics and per-dispatch tail components."""

import json
from pathlib import Path
import math
import statistics
import sys


def percentile(values, fraction):
    ordered = sorted(values)
    return ordered[math.ceil(fraction * len(ordered)) - 1]


def show(label, report):
    metrics = report["metrics"]
    evidence = report["evidence"]
    rows = report.get("checkpoint_latency_probe", [])
    data = {
        "side": label,
        "exchanges": metrics["db_round_trips_per_event"],
        "handler_us": metrics["handler_latency_us"],
        "durable_events": evidence["durable_events"],
        "journal_rows": evidence["journal_rows"],
        "commits": evidence["commits"],
    }
    if rows:
        sorted_rows = sorted(rows, key=lambda row: row["stages"]["handler_total_us"])
        boundary = math.ceil(0.99 * len(sorted_rows)) - 1
        tail = sorted_rows[boundary:]
        stages = sorted({key for row in rows for key in row["stages"]})
        data["tail"] = [
            {"sequence": row["sequence"], **row["stages"], "server_commit_us": row["server_commit_us"]}
            for row in tail
        ]
        data["stage_us"] = {
            stage: {
                "p50": percentile([row["stages"][stage] for row in rows], 0.50),
                "p99": percentile([row["stages"][stage] for row in rows], 0.99),
                "handler_tail_median": statistics.median(row["stages"][stage] for row in tail),
            }
            for stage in stages
        }
        data["server_commit_us"] = {
            "p99": percentile([row["server_commit_us"] for row in rows], 0.99),
            "handler_tail_median": statistics.median(row["server_commit_us"] for row in tail),
        }
    return data


def main():
    directory = Path(sys.argv[1])
    base, candidate = [json.loads((directory / f"{side}.json").read_text()) for side in ("main", "pr")]
    assert base["workload"] == candidate["workload"], "workload mismatch"
    for report in (base, candidate):
        evidence = report["evidence"]
        assert evidence["every_event_durable_after_drain"] and evidence["disposable_database_dropped"]
        assert evidence["durable_events"] == evidence["journal_rows"] == 942
        assert evidence["server_xact_rollback"] == 0
    base_p99 = base["metrics"]["handler_latency_us"]["p99"]
    candidate_p99 = candidate["metrics"]["handler_latency_us"]["p99"]
    summary = {
        "main": show("main", base),
        "pr": show("pr", candidate),
        "exchanges_unchanged": base["metrics"]["db_round_trips_per_event"] == candidate["metrics"]["db_round_trips_per_event"],
        "exchange_target_met": candidate["metrics"]["db_round_trips_per_event"] <= 2.3,
        "p99_nondegrading": candidate_p99 <= base_p99,
        "p99_delta_us": candidate_p99 - base_p99,
        "p99_within_ten_percent": candidate_p99 <= base_p99 * 1.10,
    }
    rendered = json.dumps(summary, indent=2)
    (directory / "comparison.json").write_text(rendered + "\n")
    print(rendered)


if __name__ == "__main__":
    main()

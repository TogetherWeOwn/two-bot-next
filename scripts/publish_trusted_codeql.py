#!/usr/bin/env python3
"""Publish a canary verdict from a trusted, operator-owned report directory.

For hosted scans, download only from the successful canary workflow push run
for the reviewed head, and verify GitHub's artifact digest before extracting.
Receipt hashes bind the reports to the receipt after that provenance check.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import time
from urllib.request import Request

from script_intake import decode_json, no_redirect_opener, read_with_overflow
from trusted_codeql import CODEQL_VERSION, LANGUAGES, MAX_SARIF, REPOSITORY, RUST_VERSION, SHA, blocked_findings


CHECK = "Trusted CodeQL canary"
MAX_RESPONSE = 1_000_000


def github(token, endpoint, payload=None):
    body = json.dumps(payload).encode() if payload is not None else None
    request = Request(f"https://api.github.com/repos/{REPOSITORY}/{endpoint}", data=body, headers={
        "Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json",
        "Content-Type": "application/json", "X-GitHub-Api-Version": "2022-11-28",
    })
    with no_redirect_opener(use_proxy=False).open(request, timeout=30) as response:
        raw = read_with_overflow(response, MAX_RESPONSE)
    if len(raw) > MAX_RESPONSE:
        raise ValueError("GitHub response exceeds the size limit")
    return decode_json(raw)


def verdict(directory, pr, head):
    report_file = directory / "receipt.json"
    if not 0 < report_file.stat().st_size <= 4096:
        raise ValueError("missing or oversized scan receipt")
    receipt = decode_json(report_file.read_bytes())
    if receipt["codeql"] != CODEQL_VERSION or receipt["rust"] != RUST_VERSION:
        raise ValueError("canary report used unexpected tools")
    if type(receipt["completed_at"]) is not int or not 0 <= time.time() - receipt["completed_at"] <= 7200:
        raise ValueError("canary receipt is stale or has an invalid completion time")
    if (receipt["repository"], receipt["pr"], receipt["head"]) != (REPOSITORY, pr, head):
        raise ValueError("the receipt belongs to a different PR head")
    if set(receipt["analyses"]) != LANGUAGES.keys():
        raise ValueError("a complete receipt requires exactly two language results")
    scores = {}
    for language, report in receipt["analyses"].items():
        sarif = directory / f"{language}.sarif"
        if not 0 < sarif.stat().st_size <= MAX_SARIF:
            raise ValueError(f"{language} analysis is missing or oversized")
        if hashlib.sha256(sarif.read_bytes()).hexdigest() != report["sha256"]:
            raise ValueError(f"{language} analysis digest differs from its receipt")
        scores[language] = blocked_findings(sarif, language)
        if scores[language] != report["blocked_findings"]:
            raise ValueError(f"{language} severity verdict differs from its receipt")
    return scores


def publish(api, expected_app, expected_base, pr, head, directory):
    scores = verdict(directory, pr, head)
    pull = api(f"pulls/{pr}")
    if (pull["number"] != pr or pull["state"] != "open" or pull["head"]["sha"] != head
            or pull["base"]["ref"] != expected_base or pull["base"]["repo"]["full_name"] != REPOSITORY):
        raise ValueError("the canary PR target or current head changed")
    conclusion = "failure" if any(scores.values()) else "success"
    response = api("check-runs", {
        "name": CHECK, "head_sha": head, "status": "completed", "conclusion": conclusion,
        "external_id": f"trusted-codeql-canary:{pr}:{head}",
        "output": {
            "title": "Isolated CodeQL canary",
            "summary": "\n".join(f"{language} blocking findings: {count}" for language, count in scores.items()),
        },
    })
    if (response["app"]["id"] != expected_app or response["head_sha"] != head
            or response["conclusion"] != conclusion or response["name"] != CHECK):
        raise ValueError("GitHub did not return the expected App check")
    return response["html_url"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pr", type=int, required=True)
    parser.add_argument("--head", required=True)
    parser.add_argument("--app-id", type=int, required=True)
    parser.add_argument("--base", required=True)
    parser.add_argument("--receipt-dir", type=Path, required=True)
    args = parser.parse_args()
    if args.pr < 1 or args.app_id < 1 or not SHA.fullmatch(args.head) or not args.base.startswith("canary/"):
        parser.error("provide a PR, a full commit SHA, the publisher App ID and a canary/ target branch")
    token = os.environ.get("CODEQL_APP_TOKEN")
    if not token:
        parser.error("CODEQL_APP_TOKEN must contain a short-lived canary installation token")
    url = publish(lambda endpoint, body=None: github(token, endpoint, body),
                  args.app_id, args.base, args.pr, args.head, args.receipt_dir)
    print(url)


if __name__ == "__main__":
    main()

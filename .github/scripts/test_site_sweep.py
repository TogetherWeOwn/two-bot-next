#!/usr/bin/env python3
"""Delete finished parallel test sites on Cloudflare. No AI, stdlib only.

Owner rule 2026-12-04 (via MausBot): test sites live on *.workers.dev only and
are cleaned up automatically. Canonical copy:
/home/ubuntu/t3-handoff/tools/test-site-sweep/test_site_sweep.py

Owner tag = name prefix. Every test-site resource is named
    ts-<project>-<key>[-<role>]
where <key> is `pr<N>` for a pull request or a row slug of lower-case
letters and digits only (no hyphens: the first hyphen after the key starts
the role). The Worker
and its D1 databases, R2 buckets, queues, KV namespaces and Hyperdrive configs
share the `ts-<project>-<key>` prefix, so deleting a key deletes all of it
(Worker secrets go with the Worker).

A key is deleted when ANY of:
  * its PR is merged or closed;
  * nothing under it changed for --idle-hours (default 24);
  * it is older than --max-hours (default 72), counted from first creation;
    a longer-lived site is deleted and recreated, never kept.
A ts- Worker with a custom domain breaks the workers.dev-only rule: the domain
is detached and the run exits 2. Site deletion follows the rules above.

Env: CLOUDFLARE_API_TOKEN, CLOUDFLARE_ACCOUNT_ID, GITHUB_TOKEN (PR lookups),
GITHUB_REPOSITORY. Dry run unless --apply (a dry run still writes the
first-seen marker key `__ts_sweep_seen` into ts- KV namespaces).
"""
import argparse
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
import datetime as dt
import json
import os
from pathlib import Path
import re
import sys
from typing import Protocol
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from script_intake import (
    JsonObject,
    JsonValue,
    canonical_json,
    expect_list,
    expect_object,
    has_field,
    no_redirect_opener,
    optional_bool,
    optional_object,
    optional_str,
    parse_json,
    read_with_overflow,
    require_field,
    require_nullable_int,
    require_str,
)
sys.path.pop(0)

CF = "https://api.cloudflare.com/client/v4"
MAX_HTTP_BODY = 16 << 20


@dataclass(frozen=True)
class SweepItem:
    kind: str
    name: str
    resource_id: str
    created: dt.datetime | None
    modified: dt.datetime | None


@dataclass(frozen=True)
class DomainBreach:
    service: str
    hostname: str
    domain_id: str


class CloudflareClient(Protocol):
    a: str
    t: str
    http: Callable[..., tuple[int, object]]

    def get_all(self, path: str, key: str | None = None) -> Sequence[object]: ...
    def kv_seen(self, ns_id: str, now: dt.datetime) -> dt.datetime | None: ...
    def delete(self, path: str) -> tuple[bool, int, object]: ...


def http(method: str, url: str, token: str, body: object = None, ctype: str = "application/json") -> tuple[int, object]:
    data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("Authorization", f"Bearer {token}")
    if data is not None:
        req.add_header("Content-Type", ctype)
    opener = no_redirect_opener()
    try:
        with opener.open(req, timeout=60) as r:
            raw = read_with_overflow(r, MAX_HTTP_BODY)
            if len(raw) > MAX_HTTP_BODY:
                raise RuntimeError(f"{method} {url} exceeded response byte cap")
            try:
                return r.status, (parse_json(raw) if raw else {})
            except (ValueError, RecursionError):
                return r.status, {"raw": raw[:300].decode(errors="replace")}
    except urllib.error.HTTPError as e:
        raw = read_with_overflow(e, MAX_HTTP_BODY)
        try:
            return e.code, parse_json(raw)
        except Exception:
            return e.code, {"raw": raw[:300].decode(errors="replace")}


def ts(s: str | None) -> dt.datetime | None:
    if not s:
        return None
    s = s.replace("Z", "+00:00")
    s = re.sub(r"\.(\d{6})\d+", r".\1", s)
    d = dt.datetime.fromisoformat(s)
    return d if d.tzinfo else d.replace(tzinfo=dt.timezone.utc)


class Cloudflare:
    def __init__(self, token: str, account: str, http: Callable[..., tuple[int, object]] = http):
        self.t, self.a, self.http = token, account, http

    def get_all(self, path: str, key: str | None = None) -> list[JsonObject]:
        out: list[JsonObject] = []
        page = 1
        cursor: str | None = None
        seen: set[str] = set()
        while True:
            sep = "&" if "?" in path else "?"
            q = f"cursor={urllib.parse.quote(cursor)}" if cursor else f"page={page}"
            code, raw_body = self.http("GET", f"{CF}/accounts/{self.a}/{path}{sep}{q}&per_page=100", self.t)
            if code != 200:
                raise RuntimeError(f"GET {path}: {code} {str(raw_body)[:200]}")
            body = expect_object(raw_body, label=f"GET {path} response", error=RuntimeError)
            if optional_bool(body, "success", label=f"GET {path} response", error=RuntimeError) is False:
                raise RuntimeError(f"GET {path}: Cloudflare returned success=false")
            raw_res = require_field(body, "result", label=f"GET {path} response", error=RuntimeError)
            if raw_res is None:
                res_list: list[JsonValue] = []
            elif isinstance(raw_res, JsonObject):  # R2 buckets
                nested_key = key or "buckets"
                inner = require_field(raw_res, nested_key, label=f"GET {path} result", error=RuntimeError)
                res_list = [] if inner is None else expect_list(inner, label=f"GET {path} result.{nested_key}", error=RuntimeError)
            else:
                res_list = expect_list(raw_res, label=f"GET {path} result", error=RuntimeError)
            rows = [expect_object(row, label=f"GET {path} item", error=RuntimeError) for row in res_list]
            first = canonical_json(rows[0]) if rows else None
            if not rows or first is None or first in seen:  # empty, or an endpoint that ignores paging
                return out
            seen.add(first)
            out += rows
            info = optional_object(body, "result_info", label=f"GET {path} response", error=RuntimeError) or JsonObject({})
            next_cursor = optional_str(info, "cursor", label=f"GET {path} result_info", error=RuntimeError)
            if next_cursor:
                cursor = next_cursor
                continue
            total_count = (
                require_nullable_int(info, "total_count", label=f"GET {path} result_info", low=0, error=RuntimeError)
                if has_field(info, "total_count")
                else None
            )
            if len(rows) < 100 or (total_count is not None and len(out) >= total_count):
                return out
            page += 1

    def kv_seen(self, ns_id: str, now: dt.datetime) -> dt.datetime | None:
        """KV namespaces carry no timestamps: keep a first-seen marker inside the
        namespace itself, so age and idle rules apply to it with no outside state."""
        url = f"{CF}/accounts/{self.a}/storage/kv/namespaces/{ns_id}/values/__ts_sweep_seen"
        code, raw_body = self.http("GET", url, self.t)
        if code == 200:
            try:
                marker = expect_object(raw_body, label="kv seen marker")
                return ts(require_str(marker, "seen", label="kv seen marker", non_empty=True))
            except Exception:
                pass  # unreadable marker: rewrite it below
        elif code != 404:
            return None  # cannot read: age unknown, keep it this run
        c, _ = self.http("PUT", url, self.t, json.dumps({"seen": now.strftime("%Y-%m-%dT%H:%M:%SZ")}).encode(), "text/plain")
        return now if c == 200 else None

    def delete(self, path: str) -> tuple[bool, int, object]:
        code, body = self.http("DELETE", f"{CF}/accounts/{self.a}/{path}", self.t)
        return code in (200, 204, 404), code, body


def _row(raw: object, label: str) -> JsonObject:
    return expect_object(raw, label=label, error=RuntimeError)


def inventory(cf: CloudflareClient, prefix: str, now: dt.datetime | None = None) -> list[SweepItem]:
    """All ts- resources as typed SweepItem records."""
    items: list[SweepItem] = []
    for raw in cf.get_all("workers/scripts"):
        w = _row(raw, "worker script")
        worker_id = require_str(w, "id", label="worker script", non_empty=True, error=RuntimeError)
        if worker_id.startswith(prefix):
            items.append(SweepItem(
                kind="worker",
                name=worker_id,
                resource_id=worker_id,
                created=ts(optional_str(w, "created_on", label="worker script", error=RuntimeError)),
                modified=ts(optional_str(w, "modified_on", label="worker script", error=RuntimeError)),
            ))
    for raw in cf.get_all("d1/database"):
        d = _row(raw, "d1 database")
        name = require_str(d, "name", label="d1 database", non_empty=True, error=RuntimeError)
        if name.startswith(prefix):
            items.append(SweepItem(
                kind="d1",
                name=name,
                resource_id=require_str(d, "uuid", label="d1 database", non_empty=True, error=RuntimeError),
                created=ts(optional_str(d, "created_at", label="d1 database", error=RuntimeError)),
                modified=None,
            ))
    for raw in cf.get_all("r2/buckets"):
        b = _row(raw, "r2 bucket")
        name = require_str(b, "name", label="r2 bucket", non_empty=True, error=RuntimeError)
        if name.startswith(prefix):
            items.append(SweepItem(
                kind="r2",
                name=name,
                resource_id=name,
                created=ts(optional_str(b, "creation_date", label="r2 bucket", error=RuntimeError)),
                modified=None,
            ))
    for raw in cf.get_all("queues"):
        q = _row(raw, "queue")
        name = require_str(q, "queue_name", label="queue", non_empty=True, error=RuntimeError)
        if name.startswith(prefix):
            items.append(SweepItem(
                kind="queue",
                name=name,
                resource_id=require_str(q, "queue_id", label="queue", non_empty=True, error=RuntimeError),
                created=ts(optional_str(q, "created_on", label="queue", error=RuntimeError)),
                modified=ts(optional_str(q, "modified_on", label="queue", error=RuntimeError)),
            ))
    for raw in cf.get_all("storage/kv/namespaces"):
        k = _row(raw, "kv namespace")
        title = require_str(k, "title", label="kv namespace", non_empty=True, error=RuntimeError)
        if title.startswith(prefix):
            ns_id = require_str(k, "id", label="kv namespace", non_empty=True, error=RuntimeError)
            seen = cf.kv_seen(ns_id, now or dt.datetime.now(dt.timezone.utc))
            items.append(SweepItem(kind="kv", name=title, resource_id=ns_id, created=seen, modified=None))
    for raw in cf.get_all("hyperdrive/configs"):
        h = _row(raw, "hyperdrive config")
        name = require_str(h, "name", label="hyperdrive config", non_empty=True, error=RuntimeError)
        if name.startswith(prefix):
            items.append(SweepItem(
                kind="hyperdrive",
                name=name,
                resource_id=require_str(h, "id", label="hyperdrive config", non_empty=True, error=RuntimeError),
                created=ts(optional_str(h, "created_on", label="hyperdrive config", error=RuntimeError)),
                modified=ts(optional_str(h, "modified_on", label="hyperdrive config", error=RuntimeError)),
            ))
    return items


def site_key(name: str, prefix: str) -> str:
    return prefix + name[len(prefix):].split("-")[0]


def pr_state(repo: str, number: int, token: str, http: Callable[..., tuple[int, object]] = http) -> str | None:
    code, raw_body = http("GET", f"https://api.github.com/repos/{repo}/pulls/{number}", token)
    if code != 200:
        return None
    body = expect_object(raw_body, label=f"GitHub PR #{number}", error=RuntimeError)
    if optional_str(body, "merged_at", label=f"GitHub PR #{number}", error=RuntimeError):
        return "merged"
    return optional_str(body, "state", label=f"GitHub PR #{number}", error=RuntimeError)


def decide(
    groups: Mapping[str, Sequence[SweepItem]],
    now: dt.datetime,
    idle_h: float,
    max_h: float,
    pr_lookup: Callable[[int], str | None],
    only: str | None = None,
) -> dict[str, str]:
    """groups: key -> items. Returns key -> reason for keys to delete."""
    out: dict[str, str] = {}
    for key, items in groups.items():
        if only and key != only and not any(i.name == only for i in items):
            continue
        times_c = [i.created for i in items if i.created is not None]
        times_m = [t for i in items if (t := (i.modified or i.created)) is not None]
        m = re.search(r"-pr(\d+)$", key)  # key has no hyphen after the prefix
        state = pr_lookup(int(m.group(1))) if m else None
        if state in ("merged", "closed"):
            out[key] = f"PR {state}"
        elif times_c and now - min(times_c) > dt.timedelta(hours=max_h):
            out[key] = f"older than {max_h} h"
        elif times_m and now - max(times_m) > dt.timedelta(hours=idle_h):
            out[key] = f"idle over {idle_h} h"
    return out


ORDER = {"worker": 0, "queue": 1, "hyperdrive": 2, "kv": 3, "d1": 4, "r2": 5}


def remove(cf: CloudflareClient, item: SweepItem) -> tuple[bool, int, object]:
    k = item.kind
    if k == "worker":
        return cf.delete(f"workers/scripts/{item.resource_id}?force=true")
    if k == "d1":
        return cf.delete(f"d1/database/{item.resource_id}")
    if k == "queue":
        return cf.delete(f"queues/{item.resource_id}")
    if k == "kv":
        return cf.delete(f"storage/kv/namespaces/{item.resource_id}")
    if k == "hyperdrive":
        return cf.delete(f"hyperdrive/configs/{item.resource_id}")
    if k == "r2":
        ok, code, body = cf.delete(f"r2/buckets/{item.resource_id}")
        if not ok:  # not empty: expire everything so the next sweep can delete it
            cf.http("PUT", f"{CF}/accounts/{cf.a}/r2/buckets/{item.resource_id}/lifecycle", cf.t,
                    {"rules": [{"id": "ts-sweep-expire", "enabled": True, "conditions": {"prefix": ""},
                                "deleteObjectsTransition": {"condition": {"type": "Age", "maxAge": 86400}},
                                "abortMultipartUploadsTransition": {"condition": {"type": "Age", "maxAge": 86400}}}]})
        return ok, code, body
    raise ValueError(k)


def custom_domain_breaches(cf: CloudflareClient, prefix: str) -> list[DomainBreach]:
    breaches: list[DomainBreach] = []
    for raw in cf.get_all("workers/domains"):
        d = _row(raw, "worker domain")
        service = optional_str(d, "service", label="worker domain", error=RuntimeError) or ""
        if service.startswith(prefix):
            breaches.append(DomainBreach(
                service=service,
                hostname=optional_str(d, "hostname", label="worker domain", error=RuntimeError) or "",
                domain_id=require_str(d, "id", label="worker domain", non_empty=True, error=RuntimeError),
            ))
    return breaches


def main(argv=None, cf=None, now=None, pr_lookup=None) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--project", required=True)
    ap.add_argument("--apply", action="store_true")
    ap.add_argument("--idle-hours", type=float, default=24)
    ap.add_argument("--max-hours", type=float, default=72)
    ap.add_argument("--only", help="limit to one site key or resource name")
    a = ap.parse_args(argv)
    # A shorter hyphen-prefix would let the caller group other projects' sites.
    if a.project != "two-bot-next":
        ap.error("this sweep only supports the two-bot-next project")
    prefix = f"ts-{a.project}-"
    cf = cf or Cloudflare(os.environ["CLOUDFLARE_API_TOKEN"], os.environ["CLOUDFLARE_ACCOUNT_ID"])
    now = now or dt.datetime.now(dt.timezone.utc)
    if pr_lookup is None:
        repo, gh = os.environ.get("GITHUB_REPOSITORY", ""), os.environ.get("GITHUB_TOKEN", "")
        pr_lookup = (lambda n: pr_state(repo, n, gh)) if repo and gh else (lambda n: None)
    rc = 0
    for d in custom_domain_breaches(cf, prefix):
        if a.only and site_key(d.service, prefix) != site_key(a.only, prefix):
            continue
        print(f"BREACH workers.dev-only: {d.service} has custom domain {d.hostname}; detaching")
        if a.apply:
            cf.delete(f"workers/domains/{d.domain_id}")
        rc = 2
    items = inventory(cf, prefix, now)
    groups: dict[str, list[SweepItem]] = {}
    for i in items:
        groups.setdefault(site_key(i.name, prefix), []).append(i)
    doomed = decide(groups, now, a.idle_hours, a.max_hours, pr_lookup, a.only)
    for key in sorted(groups):
        print(f"{key}: {len(groups[key])} resources, " + (f"DELETE ({doomed[key]})" if key in doomed else "keep"))
    deleted = failed = 0
    for key in doomed:
        for it in sorted(groups[key], key=lambda i: ORDER[i.kind]):
            if not a.apply:
                print(f"  would delete {it.kind} {it.name}")
                continue
            ok, code, body = remove(cf, it)
            if not ok and it.kind == "r2" and code == 409:
                print(f"  pending r2 {it.name}: not empty, set to expire in 1 day; next sweep deletes it")
                continue
            detail = "" if ok else f" {str(body)[:200]}"
            print(f"  {'deleted' if ok else 'FAILED'} {it.kind} {it.name} ({code}){detail}")
            deleted += ok
            failed += not ok
    print(f"summary: {len(groups)} test sites, {len(doomed)} due, {deleted} resources deleted, {failed} failed")
    if failed:
        rc = rc or 1
    return rc


if __name__ == "__main__":
    sys.exit(main())

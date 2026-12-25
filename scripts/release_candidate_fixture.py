#!/usr/bin/env python3
"""Seal the offline release-candidate fixture that every reader of the contract tests against.

`assemble` in release_candidate.py seals it, so the bytes are what release-prepare.yml
uploads. The commits, pull requests and baselines are real main history. The payload
files, run IDs and times are made up, and no approval exists for it.

  release-candidate.zip  the artifact archive: one manifest.json
  expected.json          GitHub's records for it, and what a reader must conclude
  music-drain-candidate.zip, music-drain-expected.json
                         the same for a drain, which ships nothing and names no CI run

Run without arguments to rewrite the files after a contract change.
"""

import io
import json
from pathlib import Path
import tempfile
import zipfile

import release_candidate as rc

DIRECTORY = rc.ROOT / "scripts/fixtures/release-candidate"
SOURCE = "0162cca1a3afd8b82a310aa18e4dd5f06790418f"
NIGHTLY = "6b2e5923cfb3eda860bd259c91c4ef645dd04751"
MUSIC = "4afd3763d0d25c3b2211f582d7b1085f27b0febd"
WORKER_VERSION, MUSIC_VERSION = "00000000-2222-4333-8444-555555555555", "11111111-2222-4333-8444-555555555555"
WORKFLOW_SHA, RUN, ARTIFACT = "f" * 40, 20000000001, 7000000001
CREATED, EXPIRES = "2026-12-25T00:00:00Z", "2026-12-28T00:00:00Z"
# main from the source back to the nightly, newest first.
HISTORY = [
    (3660, "ci(agent-check): run one named check on a branch commit before a PR", SOURCE),
    (3625, "test(gateway): wait for Connected after the RESUME checkpoint", "36aac1601d59b95ad345976ad11fc2b3bd2b058d"),
    (3631, "test(gateway): wait for Connected before the HTTP shutdown test stops", "0967645ab9903da0571d7a99d2ca4f820acd0f0d"),
    (3636, "fix(ci): drop positional filters from the final coverage_partition.py command", "7313750a268b373d4990a112dc558a6554d0ca4d"),
    (3627, "ci(metrics): add production-metrics-readback for both /ops/metrics views", "0429bc65e9655d87a9ab3385b1e26e8a09247853"),
    (3655, "feat(live): post the server's live state to the website", "12e8501ad0c24dfbd08ab0227cfd59c27d6c6e61"),
    (3634, "fix(worker): log ops proxy failures and put request IDs on refusals", "63dc31367b47121822efa07ff5409c06b7f25ace"),
    (3638, "fix(help): log each unanswered /help as one failure", "41f8f2aea7da0cc0d06d5b3097841cff0a786bee"),
    (3633, "fix(gateway): pause reading when the dispatch queue is full", "4afd3763d0d25c3b2211f582d7b1085f27b0febd"),
    (3607, "fix(commands): move a due sticky and account for every command in a burst", "599a16cc248e2d12de5eb82fd414b7838e2357a3"),
    (3643, "fix(music): refuse a deploy older than the saved-queue handover", "85aa4d30360cba9a22bb4d94f58e6f03852c2f6f"),
    (3637, "fix(giveaway): refuse to extend a giveaway that a draw has claimed", "c0d23c012518e892ed81d8a6a5ddff4a229d6d8a"),
    (3623, "fix(voice): answer and record presses above the in-flight limit", "7ab96588978150fccd28bdd6ef2966de1c58e196"),
    (3630, "fix(voice): answer every lobby press in a burst and change the role once", "bc88127952bc36888bd883d2c94b2456bcfe1a42"),
    (3486, "fix(onboarding): let a full queue drain before the gateway stops", "62fd80241321cb37738b1386aa31a87a776783b9"),
]


def draft():
    rows = [{"number": number, "title": title, "commit": commit} for number, title, commit in HISTORY]
    since_music = rows[:[row["commit"] for row in rows].index(MUSIC)]
    components = {
        "worker": {"baseline": NIGHTLY, "version": WORKER_VERSION, "adds": rows, "removes": [], "build_id": f"{RUN}-1",
                   "deploy_id": f"2026.12.25.1+{SOURCE[:7]}"},
        "migrations": {"baseline": NIGHTLY, "version": WORKER_VERSION, "adds": rows, "removes": []},
        "music": {"baseline": MUSIC, "baseline_action": "release", "version": MUSIC_VERSION, "adds": since_music, "removes": [],
                  "action": "release"},
        "publication": {"baseline": NIGHTLY, "previous_tag": "v2026.1224.0-nightly.746", "adds": rows, "removes": [],
                        "channel": "nightly", "tag": "v2026.1225.0-nightly.747", "prerelease": True, "make_latest": False,
                        "name": "two-bot-next Nightly 2026.1225.0-nightly.747"},
    }
    return {
        "schema": rc.SCHEMA, "repository": rc.REPO, "repository_id": rc.REPOSITORY_ID, "source_sha": SOURCE,
        "kind": "release", "urgency": "normal", "risk": "Offline fixture. Restarts the gateway and the music player once.",
        "recovery": "Offline fixture. The run restores the previous Worker; Music needs a recovery candidate.",
        "components": components,
        "settings": {"PRODUCTION_WORKER_URL": "https://production.example.test",
                     "STAGING_WORKER_URL": "https://staging.example.test", "TWO_MUSIC_LYRICS_ENABLED": "1"},
        "pipeline_sha256": rc.sha256(b"offline fixture"),
        "dry_run": {"ci": {"run_id": 20000000000, "attempt": 1},
                    "checks": {scope: list(rc.SCOPE_DRY_RUNS[scope]) for scope in components}},
        "prepared": {"run_id": RUN, "workflow_sha": WORKFLOW_SHA, "actor": "fixture"},
        "created_at": CREATED, "expires_at": EXPIRES,
    }


def drain_draft():
    """Stops the Music version that was live before release candidates existed."""
    music = {"baseline": MUSIC, "baseline_action": "release", "adds": [], "removes": [], "action": "drain", "version": MUSIC_VERSION}
    return draft() | {
        "source_sha": MUSIC, "kind": "recovery", "urgency": "urgent", "risk": "Offline fixture. Stops every Music session.",
        "recovery": "Offline fixture. Promote a commit that staging serves with action production.",
        "components": {"music": music}, "settings": {},
        "dry_run": {"ci": None, "checks": {"music": list(rc.DRAIN_CHECKS)}},
    }


def producer():
    repository = {"id": rc.REPOSITORY_ID, "full_name": rc.REPO}
    return {"id": RUN, "path": rc.PREPARE, "event": "workflow_dispatch", "head_branch": "main", "head_sha": WORKFLOW_SHA,
            "run_attempt": 1, "status": "completed", "conclusion": "success", "repository": repository,
            "head_repository": repository}


def seal(directory, manifest_draft):
    """Write a payload for `manifest_draft` and let the real `assemble` seal it."""
    directory = Path(directory)
    for name in rc.payload_files(manifest_draft["components"]):
        path = directory / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(json.dumps({"source_sha": manifest_draft["source_sha"], "pending_before": [509],
                                     "pending_store_before": []}).encode() if name == rc.PLAN
                         else f"offline fixture for {name}\n".encode())
    (directory / "draft.json").write_bytes(rc.canonical(manifest_draft))
    return rc.assemble(directory)


def pack(raw):
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as bundle:
        bundle.writestr(zipfile.ZipInfo("manifest.json", (2026, 12, 25, 0, 0, 0)), raw)
    return out.getvalue()


def build_one(manifest_draft):
    with tempfile.TemporaryDirectory() as directory:
        raw = seal(directory, manifest_draft)
    archive = pack(raw)
    row = rc.read_candidate(archive, producer(), lambda *_: False, rc.moment(CREATED))
    expected = {
        "fixture": "Offline only. No approval exists for this candidate and it can never be promoted.",
        "artifact": {"id": ARTIFACT, "name": "release-candidate", "digest": f"sha256:{rc.sha256(archive)}", "expired": False,
                     "workflow_run": {"id": RUN}},
        "run": producer(),
        "candidate": row,
        "states": [{"at": CREATED, "state": "ready"}, {"at": "2026-12-27T23:59:59Z", "state": "ready"},
                   {"at": EXPIRES, "state": "expired"}],
    }
    return archive, (json.dumps(expected, indent=1, sort_keys=True) + "\n").encode()


def build():
    files = {}
    for prefix, manifest_draft in (("release-", draft()), ("music-drain-", drain_draft())):
        archive, expected = build_one(manifest_draft)
        files |= {f"{prefix}candidate.zip": archive, f"{prefix.removeprefix('release-')}expected.json": expected}
    return files


if __name__ == "__main__":
    DIRECTORY.mkdir(parents=True, exist_ok=True)
    for name, data in build().items():
        (DIRECTORY / name).write_bytes(data)

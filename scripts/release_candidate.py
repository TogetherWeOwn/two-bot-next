#!/usr/bin/env python3
"""Release candidates: exactly what may ship, who approved it and what it did.

A candidate is one canonical JSON manifest plus the payload files it names. Its
SHA-256 is the release's identity. release-prepare.yml builds it without changing
production. The production workflows ship only a candidate that `admit` accepts.
See docs/release-candidates.md for the contract.
"""

import argparse
import base64
import binascii
from datetime import datetime, timedelta, timezone
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
import zipfile

from build_identity import is_build_id_shape, is_build_revision_shape, is_deploy_id_shape
from digest_resolve import live_revision
from script_intake import decode_json

ROOT = Path(__file__).resolve().parents[1]
REPO, REPOSITORY_ID = "TogetherWeOwn/two-bot-next", 1396224242
SCHEMA, RESULT_SCHEMA = "two-bot-release/1", "two-bot-release-result/1"
PREPARE = ".github/workflows/release-prepare.yml"
APPROVERS = ".github/release-approvers"
NAMESPACE, PRINCIPAL = "two-bot-next-release", "release-owner"
# A type name only says how a key signs. Software can make such a key too, so enrolling one needs the checks in the docs.
SECURITY_KEY = re.compile(
    rf'{PRINCIPAL} namespaces="{NAMESPACE}" sk-(?:ssh-ed25519|ecdsa-sha2-nistp256)@openssh\.com [A-Za-z0-9+/]+=*(?: .*)?')
SECURITY_KEY_TYPES = (b"sk-ssh-ed25519@openssh.com", b"sk-ecdsa-sha2-nistp256@openssh.com")
ARMOR = re.compile(rb"-----BEGIN SSH SIGNATURE-----\n([A-Za-z0-9+/=\n]+)\n-----END SSH SIGNATURE-----\n?")
USER_PRESENT = 0x01  # the FIDO flag for a touch, which the key signs
MAX_LIFETIME = timedelta(hours=168)
MAX_MANIFEST = 1024 * 1024

# Each production workflow promotes one component, and a component covers these scopes.
COMPONENTS = {
    "bot": ("deploy-production.yml", ("worker", "migrations")),
    "music": ("deploy-music-production.yml", ("music",)),
    "publication": ("release.yml", ("publication",)),
}
PLAN, RUNNER = "migrations/production-migrate-manifest.json", "migrations/target/debug/staging-migrate"
NOTES = "publication/notes.md"
SCOPE_FILES = {
    "worker": ("worker/image.tar.gz", "worker/index.js"),
    "migrations": (PLAN, RUNNER),
    "music": ("music/image.tar.gz", "music/index.js", "music/discord-followups.js"),
    "publication": (NOTES,),
}
SCOPE_SETTINGS = {
    "worker": ("PRODUCTION_WORKER_URL", "STAGING_WORKER_URL", "TWO_MUSIC_LYRICS_ENABLED"),
    "migrations": (),
    "music": ("TWO_MUSIC_LYRICS_ENABLED",),
    "publication": (),
}
# The job that changes production for a scope. Nothing else counts as having acted. A drain acts through DRAIN_JOB.
SCOPE_JOBS = {"worker": "deploy", "migrations": "migrate_apply", "music": "production", "publication": "release"}
DRAIN_JOB, DRAIN_CHECKS = "drain", ("live version read from Cloudflare",)
# How GitHub names the jobs that a result needs, to look one up in an earlier attempt.
JOB_TITLES = {
    "gate": "Release gate / Admit an approved candidate", "migrate_apply": "Apply production migrations", "deploy": "Deploy production",
    "rollback": "Roll back production", "guard": "sha guard", "live": "live music release", "staging": "music staging",
    "production": "music production", "drain": "music drain", "quality": "Release quality checks", "test": "Release tests",
    "production_serves": "Production serves the release commit", "release": "Publish GitHub Release",
}
# What release-prepare.yml proves for a scope before a candidate can exist.
SCOPE_DRY_RUNS = {
    "worker": ("container smoke", "wrangler deploy --dry-run"),
    "migrations": ("staging-migrate --plan",),
    "music": ("wrangler deploy --dry-run",),
    "publication": ("release tag is unused",),
}
SCOPE_FIELDS = {
    # `version` is the Cloudflare version that served the baseline. Two builds can share a commit, but not a version.
    "worker": {"build_id", "deploy_id", "version"},
    "migrations": {"pending", "store_pending", "version"},
    "music": {"action", "baseline_action", "version"},
    "publication": {"channel", "tag", "name", "previous_tag", "prerelease", "make_latest"},
}
MIGRATION_PATHS = ("crates/cutover/migrations", "crates/store/migrations", "migrations.lock")
MUSIC_ACTIONS = ("release", "production", "drain")
FIELDS = {"schema", "repository", "repository_id", "source_sha", "kind", "urgency", "risk", "recovery", "components",
          "files", "settings", "pipeline_sha256", "dry_run", "prepared", "created_at", "expires_at"}
PIPELINE = (APPROVERS, "scripts/release_candidate.py", "scripts/build_identity.py", "scripts/digest_resolve.py",
            "scripts/script_intake.py", "scripts/staging_rollout.py", "scripts/worker_container_rollback.py",
            "wrangler/scripts/music-deploy.py", ".github/workflows/release-gate.yml",
            *(f".github/workflows/{workflow}" for workflow, _ in COMPONENTS.values()))
# Where the bot's jobs find the credentials that write. deploy-music-production.yml checks the environment of Music itself.
ENVIRONMENTS = {"worker": "production-release", "migrations": "production-migrate-apply-release"}
# What the rollback job of deploy-production.yml keeps, once its restore has passed every check.
RESTORE_SNAPSHOT, RESTORE_EVIDENCE = "snapshot/production-rollback-snapshot.json", "production-auto-rollback-evidence.json"
SHA256 = re.compile(r"[0-9a-f]{64}")
VERSION_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
PULL = re.compile(r"\(#([1-9][0-9]*)\)$")


class Refused(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise Refused(reason)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def canonical(manifest):
    return (json.dumps(manifest, sort_keys=True, indent=1, ensure_ascii=True) + "\n").encode()


def stamp(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def moment(text):
    return datetime.strptime(text, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)


def is_drain(components):
    """A drain only stops the Music version that is live. It ships nothing, so it needs no build and no green CI."""
    return components.get("music", {}).get("action") == "drain"


def acting_job(components, scope):
    return DRAIN_JOB if scope == "music" and is_drain(components) else SCOPE_JOBS[scope]


def payload_files(components):
    return [] if is_drain(components) else [path for scope in components for path in SCOPE_FILES[scope]]


def parse(raw):
    """The manifest in `raw`, once its shape is exactly the contract's."""
    require(len(raw) <= MAX_MANIFEST, "the manifest is too large")
    try:
        manifest = decode_json(raw)
        require(isinstance(manifest, dict) and set(manifest) == FIELDS, "the manifest has missing or unknown fields")
        require(canonical(manifest) == raw, "the manifest is not in canonical form")
        require(manifest["schema"] == SCHEMA, "the manifest has another schema version")
        require((manifest["repository"], manifest["repository_id"]) == (REPO, REPOSITORY_ID),
                "the manifest is for another repository")
        require(is_build_revision_shape(manifest["source_sha"]), "the source is not a full commit SHA")
        require(manifest["kind"] in ("release", "recovery") and manifest["urgency"] in ("normal", "urgent"),
                "the kind or urgency is unknown")
        require(all(isinstance(manifest[key], str) and manifest[key].strip() for key in ("risk", "recovery")),
                "the risk and recovery notes are required")
        components = manifest["components"]
        require(components and set(components) <= set(SCOPE_FILES), "the scopes are empty or unknown")
        drain = is_drain(components)
        require(not drain or set(components) == {"music"}, "a drain cannot share a candidate with a release")
        for scope, component in components.items():
            require(set(component) == {"baseline", "adds", "removes"} | SCOPE_FIELDS[scope],
                    f"the {scope} component has missing or unknown fields")
            require("version" not in component or VERSION_ID.fullmatch(component["version"]), f"the {scope} version is not a Cloudflare version")
            require(component["baseline"] == "" and scope == "publication"
                    or is_build_revision_shape(component["baseline"]), f"the {scope} baseline is not a commit")
            for row in component["adds"] + component["removes"]:
                require(set(row) == {"number", "title", "commit"} and type(row["number"]) is int
                        and is_build_revision_shape(row["commit"]), f"a {scope} pull request entry is malformed")
        require(set(manifest["files"]) == set(payload_files(components)) and all(
                SHA256.fullmatch(digest) for digest in manifest["files"].values()),
                "the payload files do not match the scopes")
        require(moment(manifest["created_at"]) < moment(manifest["expires_at"]), "the lifetime is not positive")
        check_direction(manifest)
        check_exemption(manifest)
    except (AttributeError, KeyError, TypeError, ValueError, RecursionError) as error:
        raise Refused("the manifest is malformed") from error
    return manifest


def check_direction(manifest):
    """Only a declared recovery may take merged work out of production or stop Music."""
    for scope, component in manifest["components"].items():
        if scope == "music":
            action = component["action"]
            require(action in MUSIC_ACTIONS, "the Music action is unknown")
            require(action != "release" or not component["removes"], "a Music release cannot go back; use production")
            require(manifest["kind"] == "recovery" or not component["removes"] and action != "drain",
                    "going back or draining Music needs kind recovery")
        else:
            require(not component["removes"], f"{scope} cannot go back; merge a revert and release that")


def check_exemption(manifest):
    """Only a drain of exactly the live Music version may lack CI. Everything that ships code names its green run."""
    components, ci = manifest["components"], manifest["dry_run"]["ci"]
    if not is_drain(components):
        require(set(ci) == {"run_id", "attempt"} and all(type(value) is int for value in ci.values()), "the CI run is missing")
        return
    music = components["music"]
    require(ci is None and manifest["settings"] == {} and music["baseline"] == manifest["source_sha"]
            and not music["adds"] + music["removes"],
            "a drain names the live version and nothing to ship")


def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, check=True, capture_output=True, text=True, timeout=60).stdout


def is_ancestor(old, new):
    code = subprocess.run(["git", "merge-base", "--is-ancestor", old, new], cwd=ROOT, capture_output=True, timeout=60).returncode
    require(code in (0, 1), f"git does not know {old} or {new}")
    return code == 0


def main_commit(sha):
    """`sha` itself, once it is the full ID of a commit on main. A tag object or a branch name is not."""
    require(is_build_revision_shape(sha), "the source must be a full commit SHA")
    found = subprocess.run(["git", "rev-parse", "--verify", "--quiet", "--end-of-options", f"{sha}^{{commit}}"],
                           cwd=ROOT, capture_output=True, text=True, timeout=60)
    require(found.returncode == 0 and found.stdout.strip() == sha, "the source is not the ID of a known commit")
    # The full name, because a tag called origin/main would win over the short one.
    require(is_ancestor(sha, "refs/remotes/origin/main"), "the source commit is not on main")
    return sha


def commits(baseline, source):
    return git("rev-list", f"{baseline}..{source}").split() if baseline else []


def github(path):
    try:
        raw = subprocess.run(["gh", "api", "--method", "GET", f"repos/{REPO}/{path}"],
                             check=True, capture_output=True, timeout=60).stdout
        return decode_json(raw)
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        raise Refused(f"GitHub did not answer for {path.split('?')[0]}") from error


def merged_pull(commit):
    """The pull request GitHub says merged into main as exactly `commit`."""
    match = PULL.search(git("log", "-1", "--format=%s", commit).strip())
    require(match, f"{commit} names no pull request")
    pull = github(f"pulls/{match.group(1)}")
    require(pull.get("merged") is True and pull.get("merge_commit_sha") == commit
            and pull["base"]["ref"] == "main" and pull["base"]["repo"]["id"] == REPOSITORY_ID,
            f"pull request {match.group(1)} did not merge into main as {commit}")
    return {"number": pull["number"], "title": pull["title"], "commit": commit}


def green_ci(sha):
    """The newest CI push run on `sha`, once it is a completed success."""
    runs = github(f"actions/workflows/ci.yml/runs?head_sha={sha}&event=push&branch=main&per_page=100")["workflow_runs"]
    runs = [run for run in runs if run["head_sha"] == sha]
    require(runs, f"ci.yml has no push run on {sha}")
    newest = max(runs, key=lambda run: run["run_number"])
    require((newest["status"], newest["conclusion"]) == ("completed", "success"), f"the latest CI run on {sha} is not green")
    return {"run_id": newest["id"], "attempt": newest["run_attempt"]}


def check_environment(name):
    """GitHub creates a missing environment without protection as soon as a job names it. So this looks before any such job starts."""
    try:
        settings = github(f"environments/{name}")
        policies = github(f"environments/{name}/deployment-branch-policies")["branch_policies"]
    except Refused as error:
        raise Refused(f"the environment {name} is missing or unreadable") from error
    rules = settings.get("protection_rules") or []
    require(any(rule["type"] == "required_reviewers" and rule.get("reviewers") for rule in rules)
            and settings.get("can_admins_bypass") is False, f"the environment {name} needs a required reviewer and no admin bypass")
    require((settings.get("deployment_branch_policy") or {}).get("custom_branch_policies") is True
            and [(policy.get("type", "branch"), policy["name"]) for policy in policies] == [("branch", "main")],
            f"the environment {name} must allow deployments from main only")


def pipeline_digest(root=ROOT):
    return sha256("".join(f"{sha256((root / path).read_bytes())}  {path}\n" for path in PIPELINE).encode())


def current_settings(components, env):
    return {} if is_drain(components) else {name: env.get(name, "") for scope in components for name in SCOPE_SETTINGS[scope]}


def script(*command):
    done = subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True, timeout=120)
    return dict(line.split("=", 1) for line in done.stdout.splitlines() if "=" in line)


def previous_release(channel, tag):
    previous = script("node", ".github/scripts/resolve-release.cjs", "previous", "--channel", channel,
                      "--current-tag", tag)["previous_tag"]
    return {"baseline": git("rev-parse", f"{previous}^{{commit}}").strip() if previous else "", "previous_tag": previous}


def live_state(components, env):
    """What each scope's production serves now, in the manifest's own fields."""
    state = {}
    if {"worker", "migrations"} & set(components):
        # The workflow's own read of Cloudflare in this run, by `worker_container_rollback.py live`. It names the version
        # and its commit also when the bot does not answer, so a Worker release can still end an outage.
        require(env.get("WORKER_LIVE"), "the live Worker version was not read from Cloudflare")
        worker = decode_json(env["WORKER_LIVE"].encode())
        answer = live_revision(env.get("PRODUCTION_WORKER_URL", ""))
        require(answer or "migrations" not in components, "the live production revision is unreadable, so no migration can be checked against it")
        require(answer in ("", worker["sha"]), "production answers as another commit than the version that Cloudflare serves")
        state |= {scope: {"baseline": worker["sha"], "version": worker["version"]} for scope in ("worker", "migrations") if scope in components}
    if "music" in components:
        # The workflow's own read of Cloudflare in this run, by `music-deploy.py baseline`. Without it nothing is known.
        require(env.get("MUSIC_LIVE"), "the live Music version was not read from Cloudflare")
        music = decode_json(env["MUSIC_LIVE"].encode())
        state["music"] = {"baseline": music["sha"], "baseline_action": music["action"], "version": music["version"]}
    if "publication" in components:
        publication = components["publication"]
        require(not git("tag", "--list", publication["tag"]).strip(), f"{publication['tag']} already exists")
        state["publication"] = previous_release(publication["channel"], publication["tag"])
    return state


def check_dispatch(env, workflow):
    require(env.get("GITHUB_REPOSITORY") == REPO and env.get("GITHUB_REPOSITORY_ID") == str(REPOSITORY_ID)
            and env.get("GITHUB_EVENT_NAME") == "workflow_dispatch"
            and env.get("GITHUB_REF") == "refs/heads/main" and env.get("GITHUB_REF_PROTECTED") == "true"
            and env.get("GITHUB_WORKFLOW_REF") == f"{REPO}/{workflow}@refs/heads/main",
            f"dispatch {Path(workflow).name} from protected main only")
    require(env.get("GITHUB_RUN_ATTEMPT") == "1", "reruns are refused; dispatch a fresh run")


def check_producer(manifest, run):
    prepared = manifest["prepared"]
    require(run.get("id") == prepared["run_id"] and run.get("path", "").split("@")[0] == PREPARE
            and run.get("event") == "workflow_dispatch" and run.get("head_branch") == "main"
            and run.get("head_sha") == prepared["workflow_sha"] and run.get("run_attempt") == 1
            and (run.get("status"), run.get("conclusion")) == ("completed", "success")
            and all((run.get(key) or {}).get("id") == REPOSITORY_ID for key in ("repository", "head_repository")),
            "the candidate run is not a successful release-prepare run on main")


def check_files(manifest, payload):
    payload = Path(payload)
    found = {str(path.relative_to(payload)) for path in payload.rglob("*") if path.is_symlink() or not path.is_dir()}
    require(found == set(manifest["files"]) | {"manifest.json"}, "the payload has missing or extra files")
    for name, digest in manifest["files"].items():
        path = payload / name
        require(not path.is_symlink() and sha256(path.read_bytes()) == digest, f"{name} is not the approved file")


def check_enrolled(path):
    """Only security-key types are accepted. That is a rule about the format and does not prove where a key lives."""
    keys = [line for line in Path(path).read_text().splitlines() if line.strip() and not line.startswith("#")]
    require(keys, f"no release approval key is enrolled in {APPROVERS}, so nothing can be approved")
    require(all(SECURITY_KEY.fullmatch(key) for key in keys), f"{APPROVERS} may list {PRINCIPAL} security keys only")


def ssh_strings(data, count):
    """The first `count` length-prefixed strings of `data`, and the bytes after them."""
    found = []
    for _ in range(count):
        size = int.from_bytes(data[:4], "big")
        require(len(data) >= 4 + size, "the approval signature is cut short")
        found.append(data[4:4 + size])
        data = data[4 + size:]
    return found, data


def user_present(blob):
    """Whether the security key's signature in this SSHSIG says that somebody touched the key.

    The layout is OpenSSH's PROTOCOL.sshsig and PROTOCOL.u2f. The flag means nothing until the signature over it is verified."""
    require(blob[:10] == b"SSHSIG\0\0\0\1", "the approval is not a version 1 SSH signature")
    (key, _namespace, _reserved, _hash, signature), rest = ssh_strings(blob[10:], 5)
    (key_type,), _ = ssh_strings(key, 1)
    (signature_type, _), flags_and_counter = ssh_strings(signature, 2)
    require(not rest and key_type == signature_type and key_type in SECURITY_KEY_TYPES and len(flags_and_counter) == 5,
            "the approval is not a plain security-key signature, so it cannot show a touch")
    return bool(flags_and_counter[0] & USER_PRESENT)


def check_signature(raw, approval, approvers):
    """`ssh-keygen` proves the key, the namespace and the exact bytes. It accepts a signature without a touch, so that is checked here."""
    require(approval, "the approval is missing")
    try:
        armor = ARMOR.fullmatch(base64.b64decode(approval, validate=True))
        require(armor, "the approval is not one SSH signature")
        blob = base64.b64decode(armor[1].replace(b"\n", b""), validate=True)
    except (binascii.Error, ValueError) as error:
        raise Refused("the approval is not a base64 signature") from error
    present = user_present(blob)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "approval.sig"
        # Written again from the parsed bytes, so ssh-keygen verifies the same signature whose flag was read.
        path.write_bytes(b"-----BEGIN SSH SIGNATURE-----\n" + base64.encodebytes(blob) + b"-----END SSH SIGNATURE-----\n")
        done = subprocess.run(["ssh-keygen", "-Y", "verify", "-f", str(approvers), "-I", PRINCIPAL, "-n", NAMESPACE,
                               "-s", str(path)], input=raw, capture_output=True, timeout=30)
    require(done.returncode == 0, "the approval does not sign this manifest with an enrolled key")
    require(present, "the approval was signed without a touch of the key")


def admit(raw, *, component, digest, approval, approvers, payload, now, live, run, ci, claims, settings, pipeline,
          source="", action=""):
    """The manifest, once every binding holds. Urgent and recovery candidates take the same path."""
    require(sha256(raw) == digest, "the manifest is not the one that was named")
    manifest = parse(raw)
    components = manifest["components"]
    covered = [scope for scope in COMPONENTS[component][1] if scope in components]
    require(covered, f"the approval does not cover {component}")
    if component == "music":
        require((manifest["source_sha"], components["music"]["action"]) == (source, action),
                "the Music commit or action is not the approved one")
    created, expires = moment(manifest["created_at"]), moment(manifest["expires_at"])
    require(created <= now < expires <= created + MAX_LIFETIME, "the candidate expired or has an invalid lifetime")
    check_producer(manifest, run)
    require(manifest["pipeline_sha256"] == pipeline, "the release workflow changed after this candidate was prepared")
    require(manifest["settings"] == settings, "a repository variable changed after this candidate was prepared")
    require(manifest["dry_run"]["ci"] == ci, "CI ran again after this candidate was prepared")
    main_commit(manifest["source_sha"])
    for scope in covered:
        entry = components[scope]
        require(live[scope].items() <= entry.items(), f"{scope} changed in production after this candidate was prepared")
        for rows, span in ((entry["adds"], (entry["baseline"], manifest["source_sha"])),
                           (entry["removes"], (manifest["source_sha"], entry["baseline"]))):
            require([row["commit"] for row in rows] == commits(*span), f"the {scope} pull requests are not the approved ones")
    check_files(manifest, payload)
    require(claims == 0, "this approval was already used")
    check_signature(raw, approval, approvers)
    return manifest


def claim_name(component, digest):
    return f"release-claim-{component}-{digest}"


def count_claims(component, digest):
    return github(f"actions/artifacts?name={claim_name(component, digest)}&per_page=1")["total_count"]


def write_outputs(env, values):
    with open(env["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        for key, value in values.items():
            value = str(value).lower() if isinstance(value, bool) else str(value)
            require("\n" not in value and "\r" not in value, f"{key} is not one line")
            output.write(f"{key}={value}\n")


def gate_outputs(manifest):
    components, files = manifest["components"], manifest["files"]
    outputs = {"source_sha": manifest["source_sha"], "worker": "worker" in components,
               # Every job that acts compares this with the clock again, right before it acts.
               "expires": int(moment(manifest["expires_at"]).timestamp())}
    # Each job that replaces something reads production again right before it does, and compares it with these.
    if serving := components.get("worker") or components.get("migrations"):
        outputs |= {"worker_baseline": serving["baseline"], "worker_version": serving["version"]}
    if "worker" in components:
        outputs |= {key: components["worker"][key] for key in ("build_id", "deploy_id")}
    if migrations := components.get("migrations"):
        outputs["migrations_pending"] = bool(migrations["pending"] or migrations["store_pending"])
        # The digest migrate_apply recomputes with sha256sum in a container that has no Python.
        outputs["plan_sha256"] = sha256("".join(
            f"{files[name]}  {name.removeprefix('migrations/')}\n" for name in (PLAN, RUNNER)).encode())
    if music := components.get("music"):
        outputs |= {"music_baseline": music["baseline"], "music_version": music["version"]}
    if publication := components.get("publication"):
        outputs |= {key: publication[key] for key in ("channel", "tag", "name", "prerelease", "make_latest")}
        outputs["notes_sha256"] = files[NOTES]
    return outputs


def command_admit(args, env):
    workflow = f".github/workflows/{COMPONENTS[args.component][0]}"
    check_dispatch(env, workflow)
    require(re.fullmatch(r"[1-9][0-9]{0,19}", args.candidate_run), "the candidate run ID is malformed")
    require(SHA256.fullmatch(args.digest), "the manifest digest is malformed")
    check_enrolled(ROOT / APPROVERS)
    raw = (Path(args.payload) / "manifest.json").read_bytes()
    require(sha256(raw) == args.digest, "the manifest is not the one that was named")
    proposed = parse(raw)
    for scope in COMPONENTS[args.component][1]:
        if scope in proposed["components"] and scope in ENVIRONMENTS:
            check_environment(ENVIRONMENTS[scope])
    manifest = admit(
        raw, component=args.component, digest=args.digest, approval=env.get("RELEASE_APPROVAL", ""),
        approvers=ROOT / APPROVERS, payload=args.payload, now=datetime.now(timezone.utc),
        live=live_state({scope: entry for scope, entry in proposed["components"].items()
                         if scope in COMPONENTS[args.component][1]}, env),
        run=github(f"actions/runs/{args.candidate_run}"),
        ci=None if is_drain(proposed["components"]) else green_ci(proposed["source_sha"]),
        claims=count_claims(args.component, args.digest), settings=current_settings(proposed["components"], env),
        pipeline=pipeline_digest(), source=args.source_sha, action=args.music_action)
    write_outputs(env, gate_outputs(manifest))
    print(f"admitted {args.component} release {args.digest} of {manifest['source_sha']}")


def publication_entry(channel, sha, env):
    """The version a publication would get. Stable ships only a commit that a nightly already shipped."""
    if channel == "nightly":
        values = script("node", ".github/scripts/resolve-release.cjs", "version", "--channel", "nightly",
                        "--date", datetime.now(timezone.utc).strftime("%Y%m%d"),
                        "--run-number", env["GITHUB_RUN_NUMBER"], "--sha", sha)
        flags = {"prerelease": True, "make_latest": False}
    else:
        nightlies = re.findall(r"^v([0-9]+\.[0-9]+\.[0-9]+)-nightly\.[0-9]+$", git("tag", "--points-at", sha), re.M)
        require(nightlies, f"no nightly shipped {sha}, so it cannot be a stable release")
        values = script("node", ".github/scripts/resolve-release.cjs", "stable", "--version", nightlies[-1])
        flags = {"prerelease": False, "make_latest": True}
    return {"channel": channel, "tag": values["tag"], "name": values["name"], **flags}


def command_resolve(args, env):
    """Turn a request into the manifest's fixed half, before anything is built."""
    check_dispatch(env, PREPARE)
    sha, scopes = main_commit(args.source_sha), [scope.strip() for scope in args.scopes.split(",")]
    require(len(set(scopes)) == len(scopes) and set(scopes) <= set(SCOPE_FILES), "the scopes are repeated or unknown")
    entries = {scope: {} for scope in scopes}
    if "publication" in entries:
        entries["publication"] = publication_entry(args.channel, sha, env)
    if "music" in entries:
        entries["music"] = {"action": args.music_action}
    drain = is_drain(entries)
    require(drain or git("ls-tree", "--name-only", sha, "--", "scripts/release_candidate.py").strip(),
            f"{sha} predates release candidates; merge a revert instead")
    require(not drain or scopes == ["music"], "a drain cannot share a candidate with a release")
    if "worker" in entries:
        deploy = script("python3", "scripts/deploy_id.py", "next", "--environment", "production", "--sha", sha)
        entries["worker"] = {"build_id": f"{env['GITHUB_RUN_ID']}-1", "deploy_id": deploy["DEPLOY_ID"]}
        require(is_build_id_shape(entries["worker"]["build_id"]) and is_deploy_id_shape(entries["worker"]["deploy_id"]),
                "the build identity is malformed")
    live, pulls = live_state(entries, env), {}
    require(not drain or live["music"]["baseline"] == sha, "production does not serve this commit, so there is nothing of it to drain")
    for scope, state in live.items():
        entry = entries[scope]
        entry |= state
        for side, span in (("adds", (entry["baseline"], sha)), ("removes", (sha, entry["baseline"]))):
            rows = commits(*span)
            pulls |= {commit: merged_pull(commit) for commit in rows if commit not in pulls}
            entry[side] = [pulls[commit] for commit in rows]
    if "worker" in entries and "migrations" not in entries:
        require(not git("diff", "--name-only", entries["worker"]["baseline"], sha, "--", *MIGRATION_PATHS).strip(),
                "this Worker release changes migrations; add the migrations scope")
    created = datetime.now(timezone.utc)
    lifetime = timedelta(hours=int(args.expires_hours))
    require(timedelta() < lifetime <= MAX_LIFETIME, "the lifetime must be 1 to 168 hours")
    draft = {
        "schema": SCHEMA, "repository": REPO, "repository_id": REPOSITORY_ID, "source_sha": sha,
        "kind": args.kind, "urgency": args.urgency, "risk": args.risk, "recovery": args.recovery,
        "components": entries, "settings": current_settings(entries, env), "pipeline_sha256": pipeline_digest(),
        "dry_run": {"ci": None if drain else green_ci(sha),
                    "checks": {scope: list(DRAIN_CHECKS if drain else SCOPE_DRY_RUNS[scope]) for scope in entries}},
        "prepared": {"run_id": int(env["GITHUB_RUN_ID"]), "workflow_sha": env["GITHUB_SHA"], "actor": env["GITHUB_ACTOR"]},
        "created_at": stamp(created), "expires_at": stamp(created + lifetime),
    }
    check_direction(draft)
    Path(args.out).mkdir(parents=True)
    (Path(args.out) / "draft.json").write_bytes(canonical(draft))
    if "publication" in entries:
        notes = Path(args.out) / NOTES
        notes.parent.mkdir()
        rows = entries["publication"]["adds"]
        notes.write_text("\n".join(["## What's changed", "", *(f"- {row['title']} (#{row['number']})" for row in rows)]
                                   if rows else [f"Release of `{sha}`."]) + "\n")
    # The build jobs check out this output, never the dispatch input. It exists only when nothing above refused.
    write_outputs(env, {"source_sha": sha, "migrations_baseline": entries.get("migrations", {}).get("baseline", "")}
                  | {scope: scope in entries and not drain for scope in SCOPE_FILES}  # what to build
                  | {key: entries.get("worker", {}).get(key, "") for key in ("build_id", "deploy_id")})
    print(f"resolved {','.join(entries)} at {sha}")


def assemble(payload):
    """Seal the draft and the built files into payload/manifest.json and return its bytes."""
    payload = Path(payload)
    draft = payload / "draft.json"
    manifest = decode_json(draft.read_bytes())
    draft.unlink()
    if migrations := manifest["components"].get("migrations"):
        plan = decode_json((payload / PLAN).read_bytes())
        require(plan["source_sha"] == manifest["source_sha"], "the migration plan is for another commit")
        migrations |= {"pending": plan["pending_before"], "store_pending": plan["pending_store_before"]}
    manifest["files"] = {name: sha256((payload / name).read_bytes()) for name in payload_files(manifest["components"])}
    raw = canonical(manifest)
    (payload / "manifest.json").write_bytes(raw)
    check_files(parse(raw), payload)
    return raw


def describe(manifest, digest):
    lines = [f"### Release candidate `{digest}`", "", f"- Source: `{manifest['source_sha']}`",
             f"- Kind: {manifest['kind']}, {manifest['urgency']}", f"- Expires: {manifest['expires_at']}"]
    if is_drain(manifest["components"]):
        lines.append(f"- Stops Music: drains the live version `{manifest['components']['music']['version']}`. Ships no code")
    for scope, entry in ({} if is_drain(manifest["components"]) else manifest["components"]).items():
        lines.append(f"- {scope}: {len(entry['adds'])} pull requests added, {len(entry['removes'])} removed, "
                     f"from `{entry['baseline'] or 'the first release'}`")
    return "\n".join([*lines, "", "This is not an approval. Nothing in production changed.", ""])


def command_assemble(args, env):
    raw = assemble(args.payload)
    with open(env["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
        summary.write(describe(parse(raw), sha256(raw)))
    print(f"release candidate {sha256(raw)}")


def command_payload(args, _env):
    raw = (Path(args.payload) / "manifest.json").read_bytes()
    require(sha256(raw) == args.digest, "the manifest is not the approved one")
    check_files(parse(raw), args.payload)
    print(f"payload matches release {args.digest}")


def docker(*args):
    return subprocess.run(["docker", *args], check=True, capture_output=True, text=True, timeout=300).stdout


def command_image(args, _env):
    """Load a payload image and write a build context that only labels it, so Wrangler compiles nothing."""
    archive = Path(args.archive)
    loaded = re.findall(r"^Loaded image: (\S+)$", docker("load", "--input", str(archive)), re.M)
    require(len(loaded) == 1, "the image archive must hold one tagged image")
    labels = {"org.opencontainers.image.revision": args.sha}
    if args.build_id:
        labels |= {"com.togetherweown.build-id": args.build_id, "com.togetherweown.deploy-id": args.deploy_id}
    inspected = decode_json(docker("image", "inspect", loaded[0]))[0]
    require((inspected["Os"], inspected["Architecture"]) == ("linux", "amd64")
            and labels.items() <= (inspected["Config"].get("Labels") or {}).items(), "the image has another identity")
    # A registry nobody serves: if the local image is missing, the build fails instead of pulling another.
    local = f"127.0.0.1:1/two-release:{sha256(archive.read_bytes())}"
    docker("image", "tag", loaded[0], local)
    context = Path(args.context)
    context.mkdir(parents=True)
    (context / "Dockerfile").write_text(f'FROM {local}\nLABEL com.togetherweown.release="{args.digest}"\n')


def command_music_config(args, _env):
    config = tomllib.loads(Path(args.config).read_text())
    context = Path(args.context).resolve()
    for environment in config["env"].values():
        for container in environment.get("containers", []):
            container |= {"image": str(context / "Dockerfile"), "image_build_context": str(context)}
    Path(args.out).write_text(json.dumps(config, indent=2) + "\n")


def expected_state(manifest, scope):
    """What production has to report once `scope` shipped."""
    entry = manifest["components"][scope]
    if scope == "migrations":
        return {"cutover": sorted(entry["pending"]), "store": sorted(entry["store_pending"])}
    if scope == "music":
        return {"action": "drain" if entry["action"] == "drain" else "production", "sha": manifest["source_sha"]}
    if scope == "publication":
        return {"tag": entry["tag"], "sha": manifest["source_sha"], "draft": False, "prerelease": entry["prerelease"]}
    return {"sha": manifest["source_sha"]}


def scope_outcome(manifest, scope, results, observed):
    """A scope succeeded only when its own job ran and production then reported the approved state."""
    expected, seen = expected_state(manifest, scope), observed.get(scope)
    result = results.get(acting_job(manifest["components"], scope), "skipped")
    if result in ("failure", "cancelled"):
        return "failed"
    if scope == "migrations" and not any(expected.values()):
        return "no_change" if result == "skipped" else "unverified"
    if result != "success" or not seen:
        return "unverified"
    return "succeeded" if seen == expected else "failed"


def outcome(manifest, component, results, observed):
    """The outcome of a promotion and of each of its scopes. Skipped or unread work is never a success."""
    scopes = {scope: scope_outcome(manifest, scope, results, observed)
              for scope in COMPONENTS[component][1] if scope in manifest["components"]}
    if results.get("rollback") == "success" and observed.get("rollback") and "worker" in scopes:
        baseline = {"sha": manifest["components"]["worker"]["baseline"]}
        seen = observed.get("worker")
        scopes["worker"] = "rolled_back" if seen == baseline else "failed" if seen else "unverified"
        return scopes["worker"], scopes
    if any(result in ("failure", "cancelled") for result in results.values()):
        return "failed", scopes
    return next(name for name in ("failed", "unverified", "succeeded", "no_change") if name in scopes.values()), scopes


def restored_worker(manifest, directory):
    """The Worker version and image that a rollback put back, when its own evidence names exactly what served before the deploy.

    The job's colour proves nothing: it is also green when it found no snapshot or nothing to undo. Nor does the commit that
    answers: a new build of the same commit gives the same answer."""
    try:
        before, after = (decode_json((Path(directory) / name).read_bytes()) for name in (RESTORE_SNAPSHOT, RESTORE_EVIDENCE))
        previous = {"sha": before["serving_sha"], "version": before["serving_version"], "image": before["serving_image"].partition("@")[2]}
        restored = {"sha": after["provenance_sha"], "version": after["restored_version"], "image": after["restored_image_digest"]}
        approved = manifest["components"]["worker"]
        proven = (restored == previous and (previous["sha"], previous["version"]) == (approved["baseline"], approved["version"])
                  and SHA256.fullmatch(previous["image"].removeprefix("sha256:"))
                  and all(before[key] == after[key] for key in ("worker", "application"))
                  and (after["variant"], after["provenance"], after["gate"]) == ("production", "validated", "stable-200-gateway-ready"))
    except (OSError, KeyError, TypeError, AttributeError, ValueError, Refused):
        return None
    return restored if proven else None


def observe(manifest, component, jobs, env, restored):
    """What production reports now. A scope that cannot be read stays absent."""
    observed = {}
    if component == "bot":
        if proof := restored_worker(manifest, restored):
            observed["rollback"] = proof
        if sha := live_revision(env.get("PRODUCTION_WORKER_URL", "")):
            observed["worker"] = {"sha": sha}
        if applied := jobs.get("migrate_apply", {}).get("outputs", {}).get("applied"):
            observed["migrations"] = decode_json(applied)
    elif component == "music":
        if served := jobs.get(acting_job(manifest["components"], "music"), {}).get("outputs", {}).get("served"):
            action, sha = served.split(" ")
            observed["music"] = {"action": action, "sha": sha}
    else:
        tag = manifest["components"]["publication"]["tag"]
        try:
            release = github(f"releases/tags/{tag}")
            observed["publication"] = {"tag": release["tag_name"], "sha": github(f"commits/{tag}")["sha"],
                                       "draft": release["draft"], "prerelease": release["prerelease"]}
        except (Refused, KeyError, TypeError):
            pass
    return observed


def result_name(component, digest):
    return f"release-result-{component}-{digest}"


def first_attempt(manifest, component, results, observed, run_id):
    """The results and evidence of attempt 1. In a later attempt the acting jobs only refuse, which says nothing about production."""
    rows = github(f"actions/runs/{run_id}/attempts/1/jobs?per_page=100")["jobs"]
    first = {row["name"]: row["conclusion"] for row in rows}
    results = {name: first.get(JOB_TITLES[name], "skipped") for name in results}
    if component == "music" and results.get(acting_job(manifest["components"], "music")) == "success":
        observed["music"] = expected_state(manifest, "music")  # the job succeeds only after its own readback
    if component == "bot" and "worker" in manifest["components"]:
        baseline = manifest["components"]["worker"]["baseline"]
        # A later release may answer by now, so another commit is no evidence against this one.
        if observed.get("worker") != {"sha": baseline if results["rollback"] == "success" else manifest["source_sha"]}:
            observed.pop("worker", None)
    return results, observed


def command_result(args, env):
    raw = (Path(args.payload) / "manifest.json").read_bytes()
    require(sha256(raw) == args.digest, "the manifest is not the approved one")
    manifest, jobs, run_id = parse(raw), decode_json(env["JOBS"]), env["GITHUB_RUN_ID"]
    rerun = env["GITHUB_RUN_ATTEMPT"] != "1"
    if rerun and github(f"actions/runs/{run_id}/artifacts?name={result_name(args.component, args.digest)}")["total_count"]:
        write_outputs(env, {"recorded": True})
        print("the first attempt recorded its result, and that one stands")
        return
    results, observed = {name: job["result"] for name, job in jobs.items()}, observe(manifest, args.component, jobs, env, args.restored)
    if rerun:
        results, observed = first_attempt(manifest, args.component, results, observed, run_id)
    overall, scopes = outcome(manifest, args.component, results, observed)
    result = {"schema": RESULT_SCHEMA, "manifest_sha256": args.digest, "component": args.component,
              "source_sha": manifest["source_sha"], "run_id": int(run_id), "jobs": results,
              "observed": observed, "scopes": scopes, "outcome": overall, "finished_at": stamp(datetime.now(timezone.utc))}
    Path(args.out).write_bytes(canonical(result))
    print(json.dumps(result, sort_keys=True))
    if overall != "succeeded":
        print(f"::warning::release {args.digest} ended {overall}")


def read_candidate(archive, run, used, now):
    """One candidate archive as the row `list` prints. Only bytes and GitHub's run record decide it."""
    try:
        with zipfile.ZipFile(io.BytesIO(archive)) as bundle:
            require(bundle.namelist() == ["manifest.json"] and bundle.infolist()[0].file_size <= MAX_MANIFEST,
                    "the archive must hold one manifest.json")
            raw = bundle.read("manifest.json")
        manifest = parse(raw)
        check_producer(manifest, run)
    except (Refused, KeyError, zipfile.BadZipFile) as error:
        return {"candidate_run": run.get("id"), "state": "invalid", "reason": str(error)}
    digest = sha256(raw)
    spent = [name for name, (_, scopes) in COMPONENTS.items() if set(scopes) & set(manifest["components"]) and used(name, digest)]
    state = "used" if spent else "expired" if now >= moment(manifest["expires_at"]) else "ready"
    return {"candidate_run": run["id"], "manifest_sha256": digest, "state": state, "used": spent, "approved": False,
            **{key: manifest[key] for key in ("source_sha", "kind", "urgency", "risk", "recovery", "dry_run", "created_at",
                                              "expires_at")},
            "changes": {scope: {**{key: entry[key] for key in ("baseline", "action", "version") if key in entry},
                                **{side: [row["number"] for row in entry[side]] for side in ("adds", "removes")}}
                        for scope, entry in manifest["components"].items()}}


def command_list(_args, _env):
    """Print every live candidate as one JSON line. This only reads."""
    for artifact in github("actions/artifacts?name=release-candidate&per_page=100")["artifacts"]:
        if artifact["expired"]:
            continue
        run_id = artifact["workflow_run"]["id"]
        archive = subprocess.run(["gh", "api", f"repos/{REPO}/actions/artifacts/{artifact['id']}/zip"],
                                 check=True, capture_output=True, timeout=60).stdout
        require(artifact["digest"] == f"sha256:{sha256(archive)}", f"artifact {artifact['id']} does not match its digest")
        print(json.dumps(read_candidate(archive, github(f"actions/runs/{run_id}"), count_claims, datetime.now(timezone.utc))))


def main(argv=None, env=os.environ):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    commands = parser.add_subparsers(dest="command", required=True)

    def command(name, run, *required, **optional):
        sub = commands.add_parser(name)
        for flag in required:
            sub.add_argument(f"--{flag}", required=True)
        for flag, default in optional.items():
            sub.add_argument(f"--{flag.replace('_', '-')}", default=default)
        sub.set_defaults(run=run)

    command("resolve", command_resolve, "source-sha", "scopes", "kind", "urgency", "risk", "recovery", "music-action",
            "channel", "expires-hours", "out")
    command("assemble", command_assemble, "payload")
    command("admit", command_admit, "component", "candidate-run", "digest", "payload", source_sha="", music_action="")
    command("payload", command_payload, "digest", "payload")
    command("image", command_image, "archive", "context", "sha", "digest", build_id="", deploy_id="")
    command("music-config", command_music_config, "config", "context", "out")
    command("result", command_result, "component", "digest", "payload", "out", restored="")
    command("list", command_list)
    args = parser.parse_args(argv)
    try:
        args.run(args, env)
    except Refused as error:
        print(f"::error::Release refused: {error}")
        return 1
    except (OSError, subprocess.SubprocessError, KeyError, ValueError) as error:
        print(f"::error::Release refused: {type(error).__name__} while reading release evidence")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

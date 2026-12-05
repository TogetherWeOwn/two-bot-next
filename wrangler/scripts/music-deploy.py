#!/usr/bin/env python3
"""Fail-closed Cloudflare checks for deploy-music-production.yml.

Every check reads the deployment Cloudflare is actually serving, never a
local claim:

  live      the environment serves exactly one version, at 100%, tagged SHA
            (with --run, uploaded with that message; with --pool, serving that
            MUSIC_POOL_SIZE or the committed one)
  promote   one staging snapshot: staging serves SHA, uploaded by a successful
            staging run of the workflow on main (the staging-first rule), and a
            committed production pool above zero needs that staging pool at
            zero (the three Discord apps are shared)
  drain     production serves SHA, uploaded by a first-attempt production or
            drain run of the workflow on main, so drain never ships new code
  qualify   deploy-music-staging may arm staging: Cloudflare answers a
            structured 404/10007 for two-music-production (never uploaded), and
            main commits production pool 0
  deploy-followups  upload and verify the private Discord delivery Worker

Run from wrangler/ with Cloudflare credentials in the environment.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

CONFIG = "music.wrangler.toml"
FOLLOWUPS_CONFIG = "music-followups.wrangler.toml"
WORKFLOW = ".github/workflows/deploy-music-production.yml"
POOL = "MUSIC_POOL_SIZE"
RUN_MESSAGE = re.compile(r"music (staging|production|drain) run ([1-9][0-9]{0,19})")


class Refused(Exception):
    pass


def single_version(status: dict) -> str:
    """The only version a deployment serves; refuses splits and partial rollouts."""
    versions = status.get("versions")
    if not isinstance(versions, list) or len(versions) != 1:
        raise Refused("the deployment must serve exactly one version")
    version = versions[0]
    if version.get("percentage") != 100 or not isinstance(version.get("version_id"), str):
        raise Refused("the deployment must serve one version at 100%")
    return version["version_id"]


def require_tag(version: dict, sha: str) -> str:
    """The version's message, once its tag proves it was built from `sha`."""
    annotations = version.get("annotations") or {}
    if annotations.get("workers/tag") != sha:
        raise Refused(f"the live version is not tagged {sha}")
    return str(annotations.get("workers/message") or "")


def uploader(message: str, actions: set[str]) -> tuple[str, str]:
    """The (action, run ID) a version's message names, if `actions` allows it."""
    match = RUN_MESSAGE.fullmatch(message)
    if not match or match.group(1) not in actions:
        raise Refused(f"the live version was not uploaded by a {'/'.join(sorted(actions))} run of this workflow")
    return match.group(1), match.group(2)


def require_run(run: dict, action: str, run_id: str, sha: str, repo: str) -> None:
    """The uploading run: this workflow, from main, the named action on `sha`, finished.

    Staging qualification needs success. A production or drain upload passed
    every pre-upload gate, so a later failure or cancellation must not block a drain.
    """
    finished = ("success",) if action == "staging" else ("success", "failure", "cancelled", "timed_out")
    if (str(run.get("id")) != run_id or run.get("path", "").split("@")[0] != WORKFLOW
            or run.get("event") != "workflow_dispatch" or run.get("head_branch") != "main"
            or (run.get("repository") or {}).get("full_name") != repo
            or (run.get("head_repository") or {}).get("full_name") != repo
            or run.get("display_title") != f"music {action} {sha}"
            or run.get("run_attempt") != 1
            or run.get("status") != "completed" or run.get("conclusion") not in finished):
        raise Refused(f"run {run_id} attempt 1 is not a finished {action} deploy of {sha} from main")


def live_pool(version: dict) -> int | None:
    """The served pool size: absent is an empty pool; a secret or bad value is unknown."""
    bindings = (version.get("resources") or {}).get("bindings")
    if not isinstance(bindings, list):
        return None
    found = [b for b in bindings if isinstance(b, dict) and b.get("name") == POOL]
    if not found:
        return 0
    text = found[0].get("text")
    if len(found) != 1 or found[0].get("type") != "plain_text" or not isinstance(text, str):
        return None
    return int(text) if re.fullmatch(r"[0-3]", text) else 0


def committed_pool(config: dict, env: str) -> int:
    text = config.get("env", {}).get(env, {}).get("vars", {}).get(POOL, "")
    return int(text) if re.fullmatch(r"[0-3]", text) else 0


def require_handoff(production_pool: int, staging_version: dict | None) -> None:
    if production_pool == 0:
        return
    if staging_version is None or live_pool(staging_version) != 0:
        raise Refused("staging still holds the shared music apps; drain it to MUSIC_POOL_SIZE 0 first")


def wrangler(env: str, *args: str, config: str = CONFIG) -> dict:
    command = ["npx", "--no-install", "wrangler", *args, "--config", config, "--env", env, "--json"]
    try:
        out = subprocess.run(command, check=True, capture_output=True, text=True).stdout
        return json.loads(out[out.index("{"):out.rindex("}") + 1])
    except (subprocess.CalledProcessError, ValueError) as error:
        raise Refused(f"could not read the {env} music Worker from Cloudflare") from error


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect would carry the bearer token elsewhere; it surfaces as an HTTPError instead."""

    def redirect_request(self, *args, **kwargs):
        return None


def _open(request: urllib.request.Request):
    return urllib.request.build_opener(_NoRedirect).open(request, timeout=30)


def settings_request(name: str) -> urllib.request.Request:
    account = os.environ.get("CLOUDFLARE_ACCOUNT_ID", "")
    token = os.environ.get("CLOUDFLARE_API_TOKEN", "")
    # A malformed token could echo into a header error; only a plain token is used.
    if not re.fullmatch(r"[0-9a-f]{32}", account) or not re.fullmatch(r"[A-Za-z0-9_-]{20,200}", token):
        raise Refused("Cloudflare account and token are required to inspect script settings")
    return urllib.request.Request(f"https://api.cloudflare.com/client/v4/accounts/{account}/workers/scripts/{name}/settings",
                                  headers={"Authorization": f"Bearer {token}"})


def production_absent() -> bool:
    """True only on Cloudflare's structured 404/10007 for the production music Worker script."""
    # A 404 proves nothing in the wrong account: this one must host production two-bot.
    try:
        with _open(settings_request("two-bot-next-production")):
            pass
    except OSError as error:
        raise Refused("the Cloudflare account does not serve two-bot-next-production") from error
    try:
        with _open(settings_request("two-music-production")):
            return False  # it exists
    except urllib.error.HTTPError as error:
        if error.code != 404:
            raise Refused(f"Cloudflare answered {error.code} for the production music Worker") from error
        try:
            errors = json.loads(error.read(65536)).get("errors")
        except (ValueError, AttributeError) as bad:
            raise Refused("Cloudflare's 404 carried no structured error") from bad
        return isinstance(errors, list) and len(errors) == 1 and isinstance(errors[0], dict) and errors[0].get("code") == 10007
    except OSError as error:
        raise Refused("could not reach Cloudflare to prove production absent") from error


def served(env: str, config: str = CONFIG) -> dict:
    version_id = single_version(wrangler(env, "deployments", "status", config=config))
    return wrangler(env, "versions", "view", version_id, config=config)


def require_private_telemetry(settings: object) -> None:
    if not isinstance(settings, dict):
        raise Refused("Discord delivery script settings are missing")
    observability = settings.get("observability")
    if not isinstance(observability, dict) or observability.get("enabled") is not False:
        raise Refused("Discord delivery observability must be disabled")
    for sink in ("logs", "traces"):
        if sink in observability:
            config = observability[sink]
            if not isinstance(config, dict) or config.get("enabled") is not False or config.get("destinations"):
                raise Refused(f"Discord delivery {sink} must be disabled")
            if sink == "logs" and config.get("invocation_logs") not in (False, None):
                raise Refused("Discord delivery invocation logs must be disabled")
    if settings.get("logpush") or settings.get("tail_consumers") or settings.get("streaming_tail_consumers"):
        raise Refused("Discord delivery telemetry exports must be disabled")


def verify_followups(env: str, sha: str, message: str) -> None:
    live = served(env, FOLLOWUPS_CONFIG)
    if require_tag(live, sha) != message:
        raise Refused(f"{env} Discord delivery does not serve this run's upload")
    try:
        with _open(settings_request(f"two-music-followups-{env}")) as response:
            payload = json.loads(response.read(65536))
    except (OSError, ValueError) as error:
        raise Refused("could not read Discord delivery script settings") from error
    if not isinstance(payload, dict) or payload.get("success") is not True:
        raise Refused("could not verify Discord delivery script settings")
    require_private_telemetry(payload.get("result"))
    print(f"{env} Discord delivery serves {live.get('id')} tagged {sha} with telemetry disabled")


def proven(version: dict, actions: set[str], sha: str, repo: str) -> str:
    """The run ID that uploaded `version`, once GitHub confirms that run."""
    action, run_id = uploader(require_tag(version, sha), actions)
    # The first attempt's own record: only it can upload, and a later (refused)
    # rerun must not erase a legitimate upload's provenance.
    run = json.loads(subprocess.run(["gh", "api", f"repos/{repo}/actions/runs/{run_id}/attempts/1"],
                                    check=True, capture_output=True, text=True).stdout)
    require_run(run, action, run_id, sha, repo)
    return run_id


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("check", choices=["live", "promote", "drain", "qualify", "deploy-followups"])
    parser.add_argument("--env", choices=["staging", "production"], default="production")
    parser.add_argument("--sha", default="")
    parser.add_argument("--repo", default="")
    parser.add_argument("--pool", help="live: also require this served pool size, or the committed one")
    parser.add_argument("--run", help="live: also require this exact upload message")
    args = parser.parse_args(argv)
    try:
        if args.check == "qualify":
            # The apps are shared: staging may hold them only while production does not.
            # Pool 0 can precede a production container's exit, so only a production
            # Worker that was never uploaded proves no production identity is live.
            if committed_pool(tomllib.loads(Path(CONFIG).read_text()), "production") != 0:
                raise Refused("main commits a production pool above 0")
            if not production_absent():
                raise Refused("two-music-production exists, so it may hold the shared music apps")
            print("two-music-production was never uploaded; staging may arm")
            return 0
        if not re.fullmatch(r"[0-9a-f]{40}", args.sha):
            raise Refused("--sha must be a full 40-hex commit")
        if args.check == "deploy-followups":
            if not args.run:
                raise Refused("deploy-followups requires the current upload message")
            subprocess.run(["npx", "--no-install", "wrangler", "deploy", "--config", FOLLOWUPS_CONFIG,
                            "--env", args.env, "--tag", args.sha, "--message", args.run], check=True)
            verify_followups(args.env, args.sha, args.run)
        elif args.check == "live":
            version = served(args.env)
            message = require_tag(version, args.sha)
            if args.run is not None and message != args.run:
                raise Refused(f"{args.env} does not serve the version uploaded by {args.run!r}")
            pool = args.pool
            if pool == "committed":
                pool = str(committed_pool(tomllib.loads(Path(CONFIG).read_text()), args.env))
            if pool is not None and live_pool(version) != int(pool):
                raise Refused(f"{args.env} does not serve MUSIC_POOL_SIZE {pool}")
            print(f"{args.env} serves {version.get('id')} tagged {args.sha}")
        elif args.check == "promote":
            staging = served("staging")
            run_id = proven(staging, {"staging"}, args.sha, args.repo)
            if Path(FOLLOWUPS_CONFIG).is_file():
                verify_followups("staging", args.sha, f"music staging run {run_id}")
            pool = committed_pool(tomllib.loads(Path(CONFIG).read_text()), "production")
            require_handoff(pool, staging)
            print(f"staging serves {args.sha} from run {run_id}; production pool {pool} handoff verified")
        else:
            run_id = proven(served("production"), {"production", "drain"}, args.sha, args.repo)
            print(f"production serves {args.sha} from run {run_id}")
    except (Refused, subprocess.CalledProcessError, ValueError) as error:
        print(f"::error::Refusing music {args.check}: {error}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

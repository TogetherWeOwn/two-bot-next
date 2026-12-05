#!/usr/bin/env python3
"""Load the tested runtime image from the exact main CI attempt."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import zipfile

from bot_promotion import (PromotionError, _command, regular_zip_members,
                           validate_artifact_run)
from build_identity import is_build_id_shape, is_build_revision_shape, parse_deploy_id
from rollback_proof import DIGEST, REPO, ProofError
from staging_qualification import collect, workflow_evidence
from staging_recovery_status import REPOSITORY_ID, github
from staging_rollout import GateError

MAX_ARCHIVE = 64 * 1024 * 1024
CHECK_PATH = ".github/workflows/check.yml"
PRODUCER = "scripts/deploy_runtime_image.py"


def require(condition, reason):
    if not condition:
        raise PromotionError(reason)


def require_current_attempt(api, run_path, attempt, sha):
    current = api(run_path)
    require(current.get("run_attempt") == attempt and current.get("status") == "completed"
            and current.get("conclusion") == "success" and current.get("head_sha") == sha,
            "main CI attempt changed during archive admission")


def select(args, api):
    evidence = workflow_evidence(
        args.sha, api, workflow="check.yml", path=CHECK_PATH, event="push",
        checks=("ci-ok", "container smoke"),
    )
    run_id, attempt = evidence["run_id"], evidence["attempt"]
    run_path = f"actions/runs/{run_id}"
    name = f"two-bot-runtime-{run_id}-{attempt}"
    records = collect(api, f"{run_path}/artifacts", "artifacts", name=name)
    if args.recovery and not records:
        require_current_attempt(api, run_path, attempt, args.sha)
        return None
    require(len(records) == 1, "main CI image archive missing or ambiguous")
    entry = records[0]
    artifact_id = entry.get("id")
    require(type(artifact_id) is int and artifact_id > 0, "invalid image archive ID")
    route = f"actions/artifacts/{artifact_id}"
    meta = api(route)
    require(isinstance(meta, dict) and meta.get("id") == artifact_id
            and all(meta.get(key) == entry.get(key)
                    for key in ("name", "size_in_bytes", "digest", "expired"))
            and meta["name"] == name
            and type(meta["size_in_bytes"]) is int and 0 < meta["size_in_bytes"] <= MAX_ARCHIVE
            and isinstance(meta.get("digest"), str) and DIGEST.fullmatch(meta["digest"]),
            "main CI image archive metadata mismatch")
    validate_artifact_run(meta, run_id=run_id, repo_id=REPOSITORY_ID, head_sha=args.sha)
    if args.recovery and meta.get("expired") is True:
        require_current_attempt(api, run_path, attempt, args.sha)
        return None
    require(meta.get("expired") is False, "main CI image archive expired")
    return run_path, name, attempt, route, meta


def load_archive(args, api, download, docker):
    selected = select(args, api)
    if selected is None:
        print("Exact-main image archive unavailable for the authorized source pin")
        return
    run_path, name, attempt, route, meta = selected
    blob = download(route + "/zip")
    require(len(blob) == meta["size_in_bytes"]
            and "sha256:" + hashlib.sha256(blob).hexdigest() == meta["digest"],
            "main CI image archive digest mismatch")
    with zipfile.ZipFile(io.BytesIO(blob)) as archive:
        members = regular_zip_members(archive)
        require(set(members) == {"image-id", "image.tar.gz"}
                and members["image-id"].file_size == 72
                and 0 < members["image.tar.gz"].file_size <= MAX_ARCHIVE,
                "main CI image archive members invalid")
        image_id = archive.read("image-id").decode("ascii").removesuffix("\n")
        require(DIGEST.fullmatch(image_id), "main CI image config digest invalid")
        # A partial rerun may have changed the accepted attempt during download.
        require_current_attempt(api, run_path, attempt, args.sha)
        args.context.mkdir()
        image_archive = args.context / "image.tar.gz"
        image_archive.write_bytes(archive.read("image.tar.gz"))
    docker("image", "load", "--input", str(image_archive))
    image_archive.unlink()
    tag = name.replace("two-bot-runtime-", "two-bot-next:smoke-", 1)
    inspection = docker("image", "inspect", "--format",
                        '{{.Id}} {{.Os}}/{{.Architecture}} {{index .Config.Labels "org.opencontainers.image.revision"}}',
                        tag)
    require(inspection.decode("ascii").strip() == f"{image_id} linux/amd64 {args.sha}",
            "loaded image identity mismatch")
    # Give Wrangler's local Docker driver a content-specific base tag that
    # cannot fall back to a public registry. The Dockerfile only adds a stamp.
    local = f"127.0.0.1:1/two-bot-runtime:{image_id.split(':')[1]}"
    docker("image", "tag", image_id, local)
    stamp = {"build_id": args.build_id, "deploy_id": args.deploy_id}
    (args.context / "build-identity.json").write_text(json.dumps(stamp) + "\n")
    (args.context / "Dockerfile").write_text(
        f"FROM {local}\n"
        "COPY --chown=0:0 --chmod=0444 build-identity.json /etc/two-bot-build-identity.json\n"
        f'LABEL com.togetherweown.build-id="{args.build_id}" '
        f'com.togetherweown.deploy-id="{args.deploy_id}" '
        f'com.togetherweown.ci-archive="{meta["digest"]}"\n'
    )
    print(f"Admitted runtime image from {run_path} attempt {attempt}: {meta['digest']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--context", type=Path, required=True)
    parser.add_argument("--recovery", action="store_true")
    args = parser.parse_args()
    args.build_id = f"{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}"
    args.deploy_id = os.environ["DEPLOY_ID"]
    try:
        require(is_build_revision_shape(args.sha) and is_build_id_shape(args.build_id)
                and parse_deploy_id(args.deploy_id)[2] == args.sha[:7], "invalid deploy identity")
        require(_command(["git", "rev-parse", "HEAD"], cap=128).decode().strip() == args.sha,
                "deploy checkout mismatch")
        if not _command(["git", "ls-tree", "--full-tree", "--name-only", "HEAD", "--", PRODUCER], cap=256):
            print("Source predates the main CI runtime archive")
            return 0
        load_archive(
            args, github,
            lambda path: _command(["gh", "api", "--method", "GET", f"repos/{REPO}/{path}"],
                                  cap=MAX_ARCHIVE, timeout=120),
            lambda *command: _command(["docker", *command], cap=4096, timeout=120),
        )
    except (OSError, ValueError, ProofError, GateError, subprocess.SubprocessError, zipfile.BadZipFile):
        print("::error::Exact-main runtime image admission failed")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

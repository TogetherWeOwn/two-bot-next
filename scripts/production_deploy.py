"""Deploy build identity for production and previews, and the /readyz revision check."""

import argparse
import json
import sys
import tomllib
from pathlib import Path

from build_identity import (
    DIGITS,
    SHA,
    UNSTAMPED,
    is_build_id_shape,
    is_build_revision_shape,
    is_deploy_id_shape,
    parse_deploy_id,
)

from script_intake import (
    decode_legacy_json,
    json_depth_exceeds as _json_depth_exceeds,
    read_with_overflow,
    unique_object as _unique_json_object,
)

MAX_READYZ_BYTES = 64 * 1024
MAX_STARTUP_EVIDENCE_BYTES = 1024

MAX_READYZ_DEPTH = 100
CAPTURE_FLAGS = (
    "TWO_EVENT_STORE_CAPTURE", "TWO_EVENT_STORE_CHANNEL_ACTIVITY", "TWO_EVENT_STORE_LIFECYCLE",
    "TWO_VOICE_PRESENCE_CAPTURE", "TWO_EVENT_STORE_GUILD_METADATA", "TWO_EVENT_STORE_POLLS",
    "TWO_EVENT_STORE_VOICE_STATUS",
)

class DuplicateKeyError(ValueError):
    """A JSON object repeats a key; the message never carries key/value data."""


def _reject_duplicate_keys(pairs):
    return _unique_json_object(pairs, error=DuplicateKeyError)


def _too_deeply_nested(record, limit=MAX_READYZ_DEPTH):
    stack = [(record, 1)]
    while stack:
        obj, depth = stack.pop()
        if depth > limit:
            return True
        if isinstance(obj, dict):
            for value in obj.values():
                if isinstance(value, (dict, list)):
                    stack.append((value, depth + 1))
        elif isinstance(obj, list):
            for value in obj:
                if isinstance(value, (dict, list)):
                    stack.append((value, depth + 1))
    return False


def load_config(path, environment):
    """The Wrangler config with every local path absolute, and the environment's one container."""
    source = Path(path).resolve()
    config = tomllib.loads(source.read_text())
    if config.get("name") != "two-bot-next":
        sys.exit("render: the Wrangler config is not the two-bot-next Worker")
    containers = config.get("env", {}).get(environment, {}).get("containers", [])
    if len(containers) != 1 or containers[0].get("class_name") != "TwoBotContainer" or containers[0].get("max_instances") != 1:
        sys.exit(f"render: {environment} needs exactly one TwoBotContainer with max_instances = 1")
    # Wrangler validates unused environment definitions too. Resolve every
    # local container path against the source TOML before relocating the JSON.
    declared = [
        *config.get("containers", []),
        *(container for env in config.get("env", {}).values() for container in env.get("containers", [])),
    ]
    for container in declared:
        container["image"] = str((source.parent / container["image"]).resolve())
        container["image_build_context"] = str(source.parent.parent)
    config["main"] = str((source.parent / config["main"]).resolve())
    return config, containers[0]


def preview(args):
    if not (is_build_revision_shape(args.sha) and DIGITS.fullmatch(args.run_id) and DIGITS.fullmatch(args.attempt)):
        sys.exit("preview: needs a 40-hex SHA and a numeric run id and attempt")
    config, container = load_config(args.config, "staging")
    container["image_vars"] = {"BOT_BUILD_REVISION": args.sha, "BOT_BUILD_ID": f"{args.run_id}-{args.attempt}"}
    Path(args.out).write_text(json.dumps(config, indent=2) + "\n")
    return 0


def render(args):
    if not (is_build_revision_shape(args.sha) and DIGITS.fullmatch(args.run_id) and DIGITS.fullmatch(args.attempt)
            and is_deploy_id_shape(args.deploy_id)):
        sys.exit("render: needs a 40-hex SHA, numeric run id and attempt, and a canonical deploy ID")
    if parse_deploy_id(args.deploy_id)[2] != args.sha[:7]:
        sys.exit("render: the deploy ID names a different commit")
    config, container = load_config(args.config, "production")
    container["image_vars"] = {"BOT_BUILD_REVISION": args.sha,
                               "BOT_BUILD_ID": f"{args.run_id}-{args.attempt}",
                               "BOT_DEPLOY_ID": args.deploy_id}
    if args.image_context:
        # The approved image already carries this identity, so its context compiles nothing.
        del container["image_vars"]
        container["image"] = str(Path(args.image_context).resolve() / "Dockerfile")
        container["image_build_context"] = str(Path(args.image_context).resolve())
    production_vars = config["env"]["production"].setdefault("vars", {})
    if not isinstance(production_vars, dict):
        sys.exit("render: production vars have the wrong shape")
    production_vars["CONTAINER_RELEASE"] = args.sha
    for flag in CAPTURE_FLAGS:
        production_vars.pop(flag, None)
    Path(args.out).write_text(json.dumps(config, indent=2) + "\n")
    return 0


def reject(reason):
    print(reason)
    return 1


def _gateway_ready(report):
    components = report.get("components")
    if not isinstance(components, list):
        return False
    return any(
        isinstance(row, list) and row == ["gateway", "ready"] for row in components
    )


def gateway_startup_evidence(value):
    if not isinstance(value, dict):
        return None
    mode, started, ready = (value.get(key) for key in ("mode", "started_unix", "ready_unix"))
    if (mode not in ("resume", "fresh_identify") or type(started) is not int
            or type(ready) is not int or not 0 < started <= ready < 2**53):
        return None
    return {"mode": mode, "started_unix": started, "ready_unix": ready,
            "gap_seconds": ready - started}


def load_gateway_startup(path):
    if not path:
        return None
    try:
        with open(path, "rb") as handle:
            raw = read_with_overflow(handle, MAX_STARTUP_EVIDENCE_BYTES)
        if len(raw) <= MAX_STARTUP_EVIDENCE_BYTES:
            return gateway_startup_evidence(decode_legacy_json(raw, object_pairs_hook=_reject_duplicate_keys))
    except (OSError, ValueError, RecursionError):
        pass
    return None


def readyz(args):
    if args.status not in ("200", "503"):
        return reject(f"/readyz answered {args.status}")
    expected = getattr(args, "deploy_id", None)
    if expected is not None:
        try:
            _date, _n, expected_sha7 = parse_deploy_id(expected)
        except ValueError:
            return reject("readyz needs a canonical deploy ID to judge")
        if expected_sha7 != args.sha[:7]:
            return reject("the expected deploy ID names a different commit")
    expected_build = args.build_id
    try:
        with open(args.body, "rb") as handle:
            raw = read_with_overflow(handle, MAX_READYZ_BYTES)
        if len(raw) > MAX_READYZ_BYTES:
            return reject("/readyz answered over the body cap")
        text = raw.decode("utf-8")
        if _json_depth_exceeds(text, MAX_READYZ_DEPTH):
            return reject("/readyz JSON is too deeply nested")
        report = decode_legacy_json(text, object_pairs_hook=_reject_duplicate_keys)
    except DuplicateKeyError:
        return reject("/readyz carries duplicate JSON object keys")
    except RecursionError:
        return reject("/readyz JSON is too deeply nested")
    except (OSError, ValueError):
        return reject("/readyz did not return JSON")
    if not isinstance(report, dict):
        return reject("/readyz JSON is not an object")
    if _too_deeply_nested(report):
        return reject("/readyz JSON is too deeply nested")
    revision, build_id = report.get("build_revision"), report.get("build_id")
    if not isinstance(revision, str) or not isinstance(build_id, str):
        return reject("/readyz has no build_revision and build_id")
    if revision != UNSTAMPED and not is_build_revision_shape(revision):
        return reject("/readyz build_revision has an unexpected shape")
    if build_id != UNSTAMPED and not is_build_id_shape(build_id):
        return reject("/readyz build_id has an unexpected shape")
    deploy_id = report.get("deploy_id")
    if args.mode == "deploy" and expected is not None:
        if not isinstance(deploy_id, str):
            return reject("/readyz has no deploy_id")
        if deploy_id != UNSTAMPED and not is_deploy_id_shape(deploy_id):
            return reject("/readyz deploy_id has an unexpected shape")
    if revision == args.sha:
        if args.mode == "deploy" and build_id != expected_build:
            return reject(
                f"build_id {build_id} is not this run's build ({expected_build}): "
                "a previous container still serves this SHA"
            )
        if args.mode == "deploy" and expected is not None and deploy_id != expected:
            return reject(
                f"deploy_id {deploy_id} is not this run's deploy ({expected}): "
                "a previous container still serves this SHA"
            )
        if args.status != "200" or not _gateway_ready(report):
            return reject("gateway not ready: /readyz is not 200 with gateway ready; roll back")
        if getattr(args, "require_statbot_capture", False) and report.get("statbot_capture_active") is not True:
            return reject("Statbot capture writers or gateway subscriptions are not ready")
        if getattr(args, "require_fresh_identify", False):
            startup = gateway_startup_evidence(report.get("gateway_startup"))
            if not startup or startup["mode"] != "fresh_identify":
                return reject("Statbot capture changes subscriptions and requires fresh IDENTIFY")
        startup_path = getattr(args, "startup_evidence", None)
        if args.mode == "deploy" and startup_path:
            try:
                startup = gateway_startup_evidence(report.get("gateway_startup"))
                Path(startup_path).write_text(json.dumps(startup) + "\n", encoding="utf-8")
            except OSError:
                pass
        print(f"gateway ready, revision matches the SHA, build {build_id}")
        return 0
    if args.mode == "rollback" and revision == build_id == UNSTAMPED:
        if args.status != "200" or not _gateway_ready(report):
            return reject("gateway not ready: /readyz is not 200 with gateway ready; roll back")
        print("pre-stamp version: build identity unknown, revision not verifiable (recorded; rollback not failed)")
        return 0
    if revision == UNSTAMPED:
        return reject("build_revision is unknown: this build was not stamped")
    return reject("build_revision does not match the SHA")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    commands = parser.add_subparsers(dest="command", required=True)

    render_cmd = commands.add_parser("render", help="write the Wrangler config with build identity")
    render_cmd.add_argument("--config", required=True)
    render_cmd.add_argument("--out", required=True)
    render_cmd.add_argument("--sha", required=True)
    render_cmd.add_argument("--run-id", required=True)
    render_cmd.add_argument("--attempt", required=True)
    render_cmd.add_argument("--deploy-id", required=True)
    render_cmd.add_argument("--image-context", help="deploy the saved image this context wraps")

    preview_cmd = commands.add_parser("preview", help="write the Wrangler config with the preview's build identity")
    for flag in ("--config", "--out", "--sha", "--run-id", "--attempt"):
        preview_cmd.add_argument(flag, required=True)

    readyz_cmd = commands.add_parser("readyz", help="judge one /readyz answer against the revision")
    readyz_cmd.add_argument("--require-fresh-identify", action="store_true")
    readyz_cmd.add_argument("--require-statbot-capture", action="store_true")
    readyz_cmd.add_argument("--status", required=True)
    readyz_cmd.add_argument("--body", required=True)
    readyz_cmd.add_argument("--sha", required=True)
    readyz_cmd.add_argument("--mode", choices=("deploy", "rollback"), required=True)
    readyz_cmd.add_argument("--build-id", required=True)
    readyz_cmd.add_argument("--deploy-id", required=False, default=None)
    readyz_cmd.add_argument("--startup-evidence", help="save startup timing from a passing deploy probe")

    args = parser.parse_args(argv)
    if args.command == "render":
        return render(args)
    if args.command == "preview":
        return preview(args)
    return readyz(args)


if __name__ == "__main__":
    sys.exit(main())

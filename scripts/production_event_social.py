"""Check which paired secrets a protected Worker upload can inherit."""

import os
from pathlib import Path
import sys
import time

from production_deploy import CAPTURE_FLAGS, MEASURED_CAPTURE_FLAGS
from script_intake import decode_json
from staging_rollout import Client, GateError, mapping, require, sequence
from worker_container_rollback import VERSION_ID, serving_version

WORKER = "two-bot-next-production"
SCRIPT = f"/workers/scripts/{WORKER}"
PAIR = {"TWO_EVENT_SOCIAL_WEBHOOK_URL", "TWO_EVENT_SOCIAL_WEBHOOK_SECRET"}


def paired_secret_state(bindings):
    observed = [mapping(binding) for binding in sequence(bindings)
                if mapping(binding).get("name") in PAIR]
    if not observed:
        return False
    require(len(observed) == len(PAIR) and {row.get("name") for row in observed} == PAIR
            and all(row.get("type") == "secret_text" for row in observed),
            "event_social_secret_pair_incomplete")
    return True


def version_binding_state(client, version):
    require(isinstance(version, str) and VERSION_ID.fullmatch(version), "invalid_version_id")
    details = mapping(client.api(f"{SCRIPT}/versions/{version}"))
    require(details.get("id") == version, "event_social_version_mismatch")
    return paired_secret_state(mapping(details.get("resources")).get("bindings"))


def latest_version(client):
    rows = sequence(mapping(client.api(f"{SCRIPT}/versions?per_page=1")).get("items"))
    require(len(rows) <= 1, "event_social_latest_version_ambiguous")
    if not rows:
        return None
    version = mapping(rows[0]).get("id")
    require(isinstance(version, str) and VERSION_ID.fullmatch(version), "invalid_version_id")
    return version


def active_version(client):
    try:
        return serving_version(client, WORKER)
    except GateError as error:
        if str(error) != "worker_deployment_missing":
            raise
        return None


def expected_binding_state(client, activate):
    active = active_version(client)
    inherited = active is not None and version_binding_state(client, active)
    if activate:
        require(active is not None and not inherited, "event_social_activation_requires_serving_off_version")
        # A reviewed activation uploads both settings explicitly.
        return True

    latest = latest_version(client)
    require(active is None or latest is not None, "event_social_latest_version_missing")
    latest_pair = latest is not None and (inherited if latest == active else version_binding_state(client, latest))
    script_pair = paired_secret_state(client.api(f"{SCRIPT}/secrets"))
    require(inherited == latest_pair == script_pair, "event_social_secret_inheritance_unproved")
    require(active == active_version(client) and latest == latest_version(client),
            "event_social_version_mismatch")
    return inherited


def capture_state(client, snapshot, enable):
    active = active_version(client)
    require(active is not None and active == snapshot.get("serving_version"),
            "statbot_prior_pair_changed")
    details = mapping(client.api(f"{SCRIPT}/versions/{active}"))
    require(details.get("id") == active, "statbot_version_mismatch")
    bindings = sequence(mapping(details.get("resources")).get("bindings"))
    secrets = sequence(client.api(f"{SCRIPT}/secrets"))
    require(not any(mapping(row).get("name") in CAPTURE_FLAGS for row in secrets),
            "statbot_secret_binding_refused")
    observed = {}
    for value in bindings:
        row = mapping(value)
        name = row.get("name")
        if name in CAPTURE_FLAGS:
            require(name not in observed and row.get("type") == "plain_text"
                    and row.get("text") in ("0", "1"), "statbot_binding_invalid")
            observed[name] = row["text"]
    enabled = {flag for flag, value in observed.items() if value == "1"}
    require(not enabled or enable and enabled == MEASURED_CAPTURE_FLAGS,
            "statbot_capture_change_requires_explicit_qualified_deploy_or_rollback")
    return enable and not enabled


def main(env):
    try:
        client = Client(env.get("CLOUDFLARE_ACCOUNT_ID"), env.get("CLOUDFLARE_API_TOKEN"),
                        deadline=time.monotonic() + 55)
        root = Path(env["RUNNER_TEMP"])
        snapshot = decode_json((root / "production-rollback-snapshot.json").read_bytes())
        if capture_state(client, snapshot, env["ENABLE_STATBOT_CAPTURE"] == "true"):
            require(env.get("STATBOT_IDENTIFY_ARMED") == "true", "statbot_first_identify_not_armed")
            (root / "statbot-fresh-required").touch()
        active = expected_binding_state(client, env.get("ENABLE_EVENT_SOCIAL") == "true")
        print("true" if active else "false")
        return 0
    except GateError as error:
        print(f"Production bindings check refused ({error})", file=sys.stderr)
        return 1
    except (OSError, ValueError, KeyError, RecursionError):
        print("Production binding evidence is unavailable", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(os.environ))

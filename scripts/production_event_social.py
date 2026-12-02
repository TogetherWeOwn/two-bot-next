"""Check which paired secrets a protected Worker upload can inherit."""

import os
import sys
import time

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
    require(inherited == latest_pair == script_pair and (not inherited or latest == active),
            "event_social_secret_inheritance_unproved")
    require(active == active_version(client) and latest == latest_version(client),
            "event_social_version_mismatch")
    return inherited


def main(env):
    try:
        client = Client(env.get("CLOUDFLARE_ACCOUNT_ID"), env.get("CLOUDFLARE_API_TOKEN"),
                        deadline=time.monotonic() + 55)
        active = expected_binding_state(client, env.get("ENABLE_EVENT_SOCIAL") == "true")
        print("true" if active else "false")
        return 0
    except GateError as error:
        print(f"Event-social binding check refused ({error})", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(os.environ))

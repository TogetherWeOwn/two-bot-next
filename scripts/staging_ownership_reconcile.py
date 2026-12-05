"""Reconcile a stopped active owner after a staging Worker-only rollout."""

import json
import os
from time import monotonic

from rollback_proof import ProofError
from staging_recovery_status import DIGEST, ORIGIN, RUN_ID, VERSION_ID, matches, provider_sample
from staging_recovery_status import read_ownership, verified_plan, verify_dispatch
from staging_rollout import Client, GateError, mapping, require

WORKFLOW = ".github/workflows/staging-ownership-reconcile.yml"


def stopped_owner(state, worker, owner, epoch):
    record = mapping(state.get("owner"))
    require(state.get("deploymentId") == worker and state.get("running") is False
            and record.get("deploymentId") == owner and record.get("phase") == "active"
            and type(record.get("epoch")) is int and record["epoch"] == epoch,
            "stopped_ownership_unproved")


def require_recovery_database(state, fingerprint):
    require(state.get("runtimeDatabaseFingerprint") == fingerprint
            and state.get("runtimeDatabaseStartupGuard") is True, "recovery_database_unverified")


def reconcile(worker, owner, image, epoch, fingerprint, actor, sample, status, takeover):
    before = sample()
    require(before["worker"]["version_id"] == worker, "serving_worker_mismatch")
    require(before["container"]["image_digest"] == image, "serving_image_mismatch")
    current = status(fingerprint)
    stopped_owner(current, worker, owner, epoch)
    require_recovery_database(current, fingerprint)
    require(sample() == before, "provider_state_drift")

    # The exact takeover endpoint requires a fenced owner. This transition
    # uses the active owner's epoch under the shared staging-lifecycle lock.
    stopped_owner(takeover({"action": "takeover", "actor": actor, "expectedEpoch": epoch}),
                  worker, worker, epoch + 1)
    confirmed = status(fingerprint)
    stopped_owner(confirmed, worker, worker, epoch + 1)
    require_recovery_database(confirmed, fingerprint)
    require(sample() == before, "provider_state_drift")
    return {"worker_version": worker, "previous_owner": owner, "epoch": epoch + 1,
            "image_digest": image, "running": False, "source_sha": before["worker"]["source_sha"]}


def run(env):
    worker = env.get("EXPECTED_WORKER")
    owner = env.get("EXPECTED_OWNER")
    image = env.get("EXPECTED_IMAGE")
    epoch = env.get("EXPECTED_EPOCH")
    token = env.get("OWNERSHIP_CONTROL_TOKEN", "")
    require(matches(VERSION_ID, worker) and matches(VERSION_ID, owner) and worker != owner and matches(DIGEST, image)
            and matches(RUN_ID, epoch) and 0 < int(epoch) < 2**53 - 1, "invalid_reconcile_target")
    require(env.get("STAGING_WORKER_URL") in (ORIGIN, ORIGIN + "/") and 32 <= len(token) <= 4096,
            "staging_control_unavailable")
    verify_dispatch(env, workflow=WORKFLOW)
    plan = verified_plan(env.get("PLAN_RUN_ID"))
    account = env.get("CLOUDFLARE_ACCOUNT_ID")
    client = Client(account, env.get("CLOUDFLARE_API_TOKEN"), deadline=monotonic() + 95)
    return reconcile(
        worker, owner, image, int(epoch), plan["target_fingerprint"],
        "github-actions:staging-ownership-reconcile:" + env["GITHUB_RUN_ID"],
        lambda: provider_sample(client, account), lambda fingerprint: read_ownership(token, fingerprint),
        lambda change: read_ownership(token, None, takeover=change),
    )


if __name__ == "__main__":
    try:
        print(json.dumps(run(os.environ), sort_keys=True))
    except (GateError, ProofError) as error:
        print(f"::error::Staging ownership reconciliation refused ({error})")
        raise SystemExit(1) from None
    except (KeyError, OSError, TypeError, ValueError):
        print("::error::Staging ownership reconciliation refused (invalid_evidence)")
        raise SystemExit(1) from None

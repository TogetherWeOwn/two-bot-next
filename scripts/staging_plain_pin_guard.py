"""Refuse a plain staging dispatch that would move staging behind its latest success.

A plain run is judged against its pin, not main's moving tip, so a merge while
it is queued never fails it. The one thing it still must not do is deploy a
source older than the latest successful staging source (a stale queued run),
which would become the newest outcome production promotes.
"""

import os
import subprocess
import sys

from build_identity import staging_source
from rollback_proof import ProofError, run_identity
from staging_qualification import WORKFLOW, check_git, successful
from staging_recovery_status import github, matches
from staging_rollout import GateError, mapping, require, sequence
from worker_container_rollback import SHA

LATEST = "actions/workflows/deploy-staging.yml/runs?branch=main&status=success&per_page=1"


def guard(source, api=None, git=check_git):
    """Return the latest successful staging source the pin is not behind."""
    require(matches(SHA, source), "plain_pin_invalid")
    latest = sequence(mapping((api or github)(LATEST)).get("workflow_runs"))
    # The reviewed qualifier fails closed on the same query.
    require(len(latest) == 1, "staging_history_unproved")
    prior = mapping(latest[0])
    run_identity(prior, WORKFLOW, "workflow_dispatch")
    prior_source = staging_source(prior)
    require(successful(prior) and matches(SHA, prior_source), "staging_history_unproved")
    git("merge-base", "--is-ancestor", prior_source, source)
    return prior_source


def main(env):
    try:
        # A rerun keeps its old workflow head and stale gate outputs; only a fresh dispatch qualifies.
        require(env.get("GITHUB_RUN_ATTEMPT") == "1", "plain_rerun_refused")
        source = env.get("SOURCE_SHA")
        prior = guard(source)
        print(f"Plain staging pin {source} is not behind the latest success {prior}")
        return 0
    except (GateError, ProofError) as error:
        print(f"Plain staging dispatch refused: {error}", file=sys.stderr)
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError):
        print("Plain staging dispatch refused: staging history unavailable or the pin is behind the "
              "latest successful staging source; dispatch a newer pinned SHA", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main(os.environ))

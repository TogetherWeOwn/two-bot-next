"""Stdlib-only runner pins shared by the offline workflow policy checks."""

PUBLIC_RUNNER = "ubuntu-latest"
BOAT_TRUST = (
    "github.repository == 'TogetherWeOwn/two-bot-next' "
    "&& toJSON(github.event.repository.private) == 'false' "
    "&& github.run_attempt == '1' "
    "&& (github.actor == 'Rick7C2' || github.actor == 'togetherweown[bot]' || github.actor == 'two-ops-two-bot-next[bot]') "
    "&& (github.triggering_actor == 'Rick7C2' || github.triggering_actor == 'togetherweown[bot]' "
    "|| github.triggering_actor == 'two-ops-two-bot-next[bot]') "
)
BOAT_MAIN = (
    "(github.event_name == 'push' || github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') "
    "&& github.ref == 'refs/heads/main' && github.ref_protected "
)
BOAT_PR = (
    "github.event_name == 'pull_request' "
    "&& github.event.pull_request.head.repo.full_name == github.repository "
    "&& github.event.pull_request.base.ref == 'main' "
)
BOAT_SELECT = "&& vars.CI_HEAVY_RUNNER == 'boat' && vars.CI_HEAVY_RUNNER || "


def with_boat_main(fallback):
    value = fallback.removeprefix("${{ ").removesuffix(" }}") if fallback != PUBLIC_RUNNER else "'ubuntu-latest'"
    return "${{ " + BOAT_TRUST + "&& " + BOAT_MAIN + BOAT_SELECT + value + " }}"


BOAT_MAIN_RUNNER = with_boat_main(PUBLIC_RUNNER)


def heavy_boat_runner(events, fallback=PUBLIC_RUNNER):
    tail = "'ubuntu-latest'"
    if fallback != PUBLIC_RUNNER:
        existing = fallback.removeprefix("${{ ").removesuffix(" }}")
        tail = ("(github.event_name == 'merge_group' || github.event_name == 'push' "
                "|| github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') "
                f"&& ({existing}) || {tail}")
    return "${{ " + BOAT_TRUST + "&& " + events + "&& vars.CI_HEAVY_RUNNER == 'boat' && 'boat' || " + tail + " }}"


BOAT_MAIN_OR_PR = "(" + BOAT_MAIN.rstrip() + " || " + BOAT_PR.rstrip() + ") "
BOAT_MAIN_OR_PR_RUNNER = heavy_boat_runner(BOAT_MAIN_OR_PR)
BOAT_PR_RUNNER = heavy_boat_runner(BOAT_PR)
RUST_TESTS_RUNNER = BOAT_MAIN_OR_PR_RUNNER
IGNORED_DB_RUNTIME_RUNNER = (
    "${{ (github.event_name != 'pull_request' || "
    "github.event.pull_request.head.repo.full_name == github.repository) "
    "&& vars.CI_BLACKSMITH_2VCPU == 'blacksmith-2vcpu-ubuntu-2404' "
    "&& vars.CI_BLACKSMITH_2VCPU || 'ubuntu-latest' }}"
)
BLACKSMITH_2VCPU_SELECT = (
    "&& github.event.pull_request.head.repo.full_name == github.repository "
    "&& vars.CI_BLACKSMITH_2VCPU == 'blacksmith-2vcpu-ubuntu-2404' "
    "&& vars.CI_BLACKSMITH_2VCPU || 'ubuntu-latest'"
)
PR_GATE_RUNNER = "${{ github.event_name == 'pull_request' " + BLACKSMITH_2VCPU_SELECT + " }}"
PR_SIZE_GATE_RUNNER_INPUT = (
    "${{ toJSON((github.event_name == 'pull_request' || github.event_name == 'pull_request_review') "
    + BLACKSMITH_2VCPU_SELECT + ") }}"
)
HEAVY_BLACKSMITH_PREFIX = (
    "${{ github.repository == 'TogetherWeOwn/two-bot-next' "
    "&& vars.CI_BLACKSMITH_HEAVY == 'true' "
)
HEAVY_BLACKSMITH_PR = (
    "github.event_name == 'pull_request' "
    "&& github.event.pull_request.head.repo.full_name == github.repository "
    "&& github.base_ref == 'main' "
)
HEAVY_BLACKSMITH_SUFFIX = (
    "&& vars.CI_BLACKSMITH_2VCPU == 'blacksmith-2vcpu-ubuntu-2404' "
    "&& 'blacksmith-2vcpu-ubuntu-2404' || 'ubuntu-latest' }}"
)
HEAVY_BLACKSMITH_RUNNER = (
    HEAVY_BLACKSMITH_PREFIX + "&& (" + HEAVY_BLACKSMITH_PR
    + "|| (github.event_name == 'push' || github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') "
    "&& github.ref == 'refs/heads/main') " + HEAVY_BLACKSMITH_SUFFIX
)
IMAGE_SMOKE_RUNNER = HEAVY_BLACKSMITH_PREFIX + "&& " + HEAVY_BLACKSMITH_PR + HEAVY_BLACKSMITH_SUFFIX
SBOM_IMAGE_RUNNER = HEAVY_BLACKSMITH_RUNNER.replace("${{ ", "${{ inputs.allow_blacksmith && ", 1)
BENCHMARK_RUNNER = (
    HEAVY_BLACKSMITH_PREFIX
    + "&& github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main' "
    "&& inputs.blacksmith_probe " + HEAVY_BLACKSMITH_SUFFIX
)
CHECK_PR_GATES = {
    "check", "coverage-plan", "coverage-shard", "patch-coverage", "ignored-db-stores",
    "moderation-db", "parity-docs", "job-inputs", "db-compatibility",
    "container-inputs", "community-db",
    "worker", "ci-ok",
}
SUPPLY_CHAIN_PR_GATES = {"pr-lint", "gitleaks"}
CHECK_HEAVY_PR_JOBS = {
    "audio-receive", "check", "coverage-shard", "patch-coverage", "ignored-db-stores",
    "coverage-build", "coverage-archive-shard",
    "moderation-db", "db-compatibility", "community-db", "worker",
}
# Light PR gates keep the Blacksmith fallback when the Boat switch is off.
BOAT_MAIN_OR_PR_GATE_RUNNER = (
    "${{ " + BOAT_TRUST + "&& " + BOAT_MAIN_OR_PR + "&& vars.CI_HEAVY_RUNNER == 'boat' && 'boat' || "
    + PR_GATE_RUNNER.removeprefix("${{ ")
)
CHECK_RUNNERS = {
    **dict.fromkeys(CHECK_PR_GATES, BOAT_MAIN_OR_PR_GATE_RUNNER),
    **dict.fromkeys(CHECK_HEAVY_PR_JOBS | {"ci-evidence"}, BOAT_MAIN_OR_PR_RUNNER),
    "container": BOAT_PR_RUNNER,
    "fuzz-compile": heavy_boat_runner(BOAT_MAIN_OR_PR, HEAVY_BLACKSMITH_RUNNER),
    "rust-tests": RUST_TESTS_RUNNER,
    "ignored-db-runtime": heavy_boat_runner(BOAT_MAIN_OR_PR, IGNORED_DB_RUNTIME_RUNNER),
}
RELEASE_READ_JOBS = {"sbom-target", "verify-sbom", "verdict"}
# Advisory PR-CI workflows whose every job follows the shared Boat switch.
SWITCHED_WORKFLOW_JOBS = {
    "ci-speed.yml": {"changes", "report"},
    "mutation.yml": {"rust-mutation", "python-mutation", "worker-mutation"},
}


def expected_runner(workflow, job_id):
    if workflow == "sbom.yml" and job_id in {"image", "verify"}:
        events = "(" + BOAT_MAIN.rstrip() + " || inputs.allow_blacksmith && " + BOAT_PR.rstrip() + ") "
        return heavy_boat_runner(events, SBOM_IMAGE_RUNNER)
    if workflow == "release.yml" and job_id in RELEASE_READ_JOBS:
        return BOAT_MAIN_RUNNER
    if (workflow, job_id) == ("pipeline-benchmark.yml", "benchmark"):
        return BENCHMARK_RUNNER
    if (workflow, job_id) == ("reusable-rust-nextest.yml", "nextest"):
        return BOAT_PR_RUNNER
    if workflow == "check.yml":
        return CHECK_RUNNERS.get(job_id, PUBLIC_RUNNER)
    if job_id in SWITCHED_WORKFLOW_JOBS.get(workflow, ()):
        return BOAT_MAIN_OR_PR_RUNNER
    if workflow == "supply-chain.yml" and job_id in SUPPLY_CHAIN_PR_GATES:
        return PR_GATE_RUNNER
    return PUBLIC_RUNNER

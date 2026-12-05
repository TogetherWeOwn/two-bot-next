#!/usr/bin/env python3
"""Dependency-aware selector for the container-smoke CI job.

Decides whether a change can alter the runtime image built from
``Dockerfile`` so PRs that touch only docs, worker UI or unrelated CI
tooling skip the ~15-minute amd64 release build. CI selects the full build
for an undecidable diff, an unrecognized path, or a non-PR event. Selection
neither deploys staging nor proves that an image is eligible for deployment.
Rust sources of the standalone Music player crates can also skip the build.
Fuzz target and seed-only PRs can skip when the tested Docker context excludes
both trees and the diff contains only regular files in those trees.

The dependency-layer file list is not duplicated here: every Dockerfile
COPY source parsed by ``dockerfile_dependency_sources`` must satisfy
``is_image_input`` (enforced by ``test_container_inputs.py``), keeping
``scripts/check-docker-manifests.py`` / ``scripts/test-docker-deps.py``
the single source of truth for that layer.

Cache note: ``cache-from/to: type=gha,scope=two-bot-runtime-amd64`` is
PR-safe by platform ref-scoping, not by the scope string. A pull_request
run restores the base/main cache but its writes stay on the PR merge ref,
invisible to sibling PRs and to main (verified 2026-10-02: per-ref
``index-two-bot-runtime-amd64`` entries for ``refs/heads/main`` alongside
``refs/pull/*/merge``). Skipped runs additionally write no PR-scoped
cache, reducing one-shot cache bloat.
"""

import argparse
import re
import shlex
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Bounded-subprocess policy (docs/bounded-subprocess-checks.md): every child
# wait is finite so a stalled child fails closed here instead of hanging
# until the external CI ceiling. Local Git diffs answer in well under a
# second; 30s bounds the stall without touching valid runs.
GIT_TIMEOUT_SECONDS = 30


class ContainerInputsError(RuntimeError):
    """The change diff timed out or never spawned; the build cannot skip."""

# Exact repo-relative files that can change the runtime image.
EXACT_IMAGE_INPUTS = frozenset({
    "Dockerfile",
    ".dockerignore",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "deny.toml",
    "migrations.lock",
    "wrangler/wrangler.toml",  # pins the deployed image reference
})

# The Dockerfile compiles `two-bot`, which links music-core but none of
# these crates. The offline fixtures check the locked dependency graph.
# Their manifests still feed the Dockerfile's workspace-wide cargo fetch.
PLAYER_SOURCE_CRATES = ("music-audio", "music-nntune", "music-worker", "music-worker-dave")
PLAYER_SOURCE_PREFIXES = tuple(f"crates/{crate}/src/" for crate in PLAYER_SOURCE_CRATES)

# These .dockerignore rules exclude both directories from the source copy.
FUZZ_TARGETS, FUZZ_CORPUS = "fuzz/fuzz_targets", "fuzz/corpus"
FUZZ_CONTEXT_RULES = f"\n{FUZZ_TARGETS}\n{FUZZ_CORPUS}\n".encode("ascii")
FUZZ_CONTEXT_PREFIXES = (f"{FUZZ_TARGETS}/", f"{FUZZ_CORPUS}/")
FUZZ_PATH_COMPONENT = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]*")

# Directory prefixes whose contents can change the image. Workflow edits
# change what the image gate means, so they re-validate the image rather
# than risk a silently stale gate.
IMAGE_INPUT_PREFIXES = (
    "crates/",
    "src/",
    "sql/",
    ".cargo/",
    ".github/workflows/",
)

# Only these scripts can change the image or its gate; any other script is
# CI tooling (release, bench, soak) that never enters the image layers. A
# new script is safe to skip: if it affected the image it would be wired
# through the Dockerfile or a workflow, and that wiring file is an input.
IMAGE_INPUT_SCRIPTS = frozenset({
    "scripts/container-smoke.py",
    "scripts/container-inputs.py",
    "scripts/check-docker-manifests.py",
    "scripts/test-docker-deps.py",
    "scripts/test_check_docker_manifests.py",
    "scripts/test_container_smoke.py",
    "scripts/test-logging-container.py",
    "scripts/test_container_inputs.py",
})

# Changes under these prefixes never enter the image: docs, the Worker
# TypeScript UI (the smoke gate tests the Rust binary, not the Worker),
# host systemd units, and the voice-template fixtures (hermetic fixtures
# validated by the check job; not embedded in the binary).
SAFE_SKIP_PREFIXES = (
    "docs/",
    "deploy/",
    "tests/voice_templates/",
    "wrangler/src/",
    "wrangler/test/",
)

# Root meta files that never enter the image layers, plus the repo-level
# GitHub chrome outside `workflows/` (PR template, CODEOWNERS, dependabot
# config): none of it is read by the build or the smoke gate.
SAFE_SKIP_EXACT = frozenset({
    "LICENSE",
    "CHANGELOG.md",
    ".editorconfig",
    ".gitignore",
    ".gitleaks.toml",
    ".gitleaksignore",
    "release-please-config.json",
    ".release-please-manifest.json",
    ".github/pull_request_template.md",
    ".github/CODEOWNERS",
    ".github/dependabot.yml",
})


def dockerfile_dependency_sources(root=ROOT):
    """COPY sources of the Dockerfile dependency layer (pre ``COPY . .``).

    Same parsing as ``scripts/check-docker-manifests.py``: backslash
    continuations joined, ``COPY <src...> <dst>`` split with shlex.
    """
    docker = (root / "Dockerfile").read_text().replace("\\\n", " ")
    sources = []
    for line in docker.splitlines():
        if line.startswith("COPY . ."):
            break
        if line.startswith("COPY "):
            *srcs, _destination = shlex.split(line)[1:]
            sources.extend(srcs)
    return sources


def is_image_input(path):
    """True when a repo-relative path can change the runtime image."""
    # Match the Git path as reported so an unfamiliar path cannot become
    # eligible for the exception through whitespace or prefix stripping.
    if path.startswith(PLAYER_SOURCE_PREFIXES) and path.endswith(".rs"):
        return False
    # Strip a leading "./" only: lstrip("./") would also eat the dot of
    # dotfiles (".dockerignore" -> "dockerignore") and break exact matches.
    path = path.strip()
    while path.startswith("./"):
        path = path[2:]
    path = path.lstrip("/")
    if path in EXACT_IMAGE_INPUTS or path.startswith(FUZZ_CONTEXT_PREFIXES):
        return True
    if path.startswith(IMAGE_INPUT_PREFIXES):
        return True
    if path.startswith("scripts/"):
        return path in IMAGE_INPUT_SCRIPTS
    if path.startswith("wrangler/"):
        # Worker UI/tests: never compiled into the Rust binary.
        return False
    if path.startswith("tests/") and not path.startswith("tests/voice_templates/"):
        return True
    if path.startswith(SAFE_SKIP_PREFIXES):
        return False
    if path in SAFE_SKIP_EXACT:
        return False
    # Markdown is never compiled into the image; only workflows control
    # the image gate, so only they re-validate it.
    if Path(path).suffix.lower() == ".md" and not path.startswith(".github/"):
        return False
    # Fail-closed: unrecognized paths (e.g. a brand-new top-level
    # directory) build rather than risk a silently stale image.
    return True


def needs_image_build(changed):
    """True when any changed path needs an image rebuild.

    An empty change list needs no build; anything unrecognized builds
    (fail-closed via :func:`is_image_input`).
    """
    return any(is_image_input(path) for path in changed)


def is_fuzz_source_or_seed(path):
    """Match repo-relative Rust targets or files below a named target corpus."""
    directory, _, filename = path.rpartition("/")
    if not all(FUZZ_PATH_COMPONENT.fullmatch(part) for part in path.split("/")):
        return False
    return (path.startswith(f"{FUZZ_TARGETS}/") and filename.endswith(".rs")
            or directory.startswith(f"{FUZZ_CORPUS}/"))


def can_skip_fuzz_image_build(base_ref, changed, root=ROOT):
    """Confirm the exclusions and file identities on the tested checkout."""
    ignore = root / ".dockerignore"
    override = root / "Dockerfile.dockerignore"
    if (override.exists() or override.is_symlink() or ignore.is_symlink()
            or not ignore.is_file()):
        return False
    # Keep the draft SBOM rules last. Its literal command reference exception
    # is disjoint from fuzz; any other negation needs a full build.
    _, exclusions, following = ignore.read_bytes().rpartition(FUZZ_CONTEXT_RULES)
    negations = {rule for rule in map(bytes.strip, following.splitlines()) if rule.startswith(b"!")}
    if not exclusions or negations - {b"!crates/core/tests/reference_docs.rs"}:
        return False

    # check.yml checks out the merge candidate. Its diff must match the PR's
    # base-to-head paths, including both sides of any rename. Raw records
    # distinguish ordinary files from symlinks, gitlinks and mode changes.
    raw = git_diff(root, "--raw", "-z", "--no-renames", "--ignore-submodules=none",
                   f"{base_ref}..HEAD", "--")
    rows = raw.split("\0")
    if rows[-1] or len(rows) % 2 == 0 or sorted(rows[1:-1:2]) != sorted(changed):
        return False
    allowed = {
        (":000000", "100644", "A"),
        (":100644", "100644", "M"),
        (":100644", "000000", "D"),
    }
    for header in rows[0:-1:2]:
        fields = header.split()
        if len(fields) != 5 or (fields[0], fields[1], fields[-1]) not in allowed:
            return False
    return True


def changed_files(base_ref, head_ref, root=ROOT):
    """Repo-relative paths changed between two refs (two-dot diff).

    --no-renames: with rename detection ``git mv src/x.rs docs/x.md`` lists
    only the new path, and an image input would be classified as docs.
    """
    output = git_diff(root, "--name-only", "--no-renames", f"{base_ref}..{head_ref}")
    return [line for line in output.splitlines() if line.strip()]


def git_diff(root, *args):
    try:
        output = subprocess.run(
            ["git", "-C", str(root), "diff", *args],
            capture_output=True, text=True, check=True,
            timeout=GIT_TIMEOUT_SECONDS,
        )
    except subprocess.TimeoutExpired as error:
        raise ContainerInputsError(
            f"container-inputs: git diff timeout after "
            f"{GIT_TIMEOUT_SECONDS}s; next: re-run the selector; if the "
            "stall repeats, inspect the git invocation and runner "
            "state") from error
    except OSError as error:
        raise ContainerInputsError(
            "container-inputs: git diff spawn failed "
            f"({error}); next: re-run the selector on a runner with git "
            "installed") from error
    return output.stdout


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", required=True)
    parser.add_argument("--head-ref", required=True)
    args = parser.parse_args(argv)
    try:
        changed = changed_files(args.base_ref, args.head_ref)
        if changed and all(is_fuzz_source_or_seed(path) for path in changed):
            build = not can_skip_fuzz_image_build(args.base_ref, changed)
        else:
            build = needs_image_build(changed)
    except subprocess.CalledProcessError as exc:
        # Undecidable diff (shallow clone, missing ref): fail closed.
        print(f"container-inputs: git diff failed ({exc.returncode}); "
              "selecting a full build; next: verify the refs exist and "
              "re-run the selector", flush=True)
        return 2
    except ContainerInputsError as exc:
        # Undecidable diff (stalled or unspawnable git): fail closed.
        print(f"{exc}; selecting a full build", flush=True)
        return 2
    print("true" if build else "false")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

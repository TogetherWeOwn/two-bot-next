#!/usr/bin/env python3
"""HARD gate: every test target and fuzz target is built or run by some CI job.

A target that no workflow references is an orphan: it compiles (or rots)
without ever executing, so a regression hides until release. The gate fails
with the orphan list; add the target to a lane or record a reasoned exemption
in EXEMPT below.

Coverage rules, in order:
1. Integration targets (``crates/*/tests/*.rs``) whose file contains
   ``#[ignore]`` must have executable routing evidence in a ``run:`` context
   in ``check.yml`` or ``nightly.yml``: a ``--test <name>`` (or
   ``--test=<name>``) argument in a non-echo, non-comment shell command, or
   membership in an explicit ``for <var> in <list>`` loop whose body runs
   ``--test "$<var>"``, or the gating sweep (:func:`sweep_skip_lists`). A name that appears only in display text (a step or
   job ``name:``), an ``env:`` value, an ``if:`` expression, a comment, an
   ``echo``/``printf`` line, or a ``--skip`` argument is a mention, not a
   route, and the target is orphaned.
2. Integration targets without ``#[ignore]`` are blanket-covered by the
   workspace ``--test '*'`` integration run (asserted present in an
   executable ``run:`` command in ``check.yml``). A crate with Cargo
   autodiscovery disabled must register each suite as a standalone target
   or a module of the shared integration harness.
3. Every fuzz target in ``fuzz/Cargo.toml`` must have a matching
   ``fuzz_targets/<name>.rs`` and the ``fuzz-compile`` job must build them.
4. The workspace lib/bins unit run, the doc-test run and an ``--all-targets``
   build (examples) must each be present.

Detection is a deliberately narrow heuristic, not a shell or YAML
interpreter: it reads ``run:`` values (inline and block scalars, with
backslash continuations joined) and recognizes the command shapes this
repository's workflows use today, including wrapper commands such as
``cov_run ... llvm-cov ... --test <name>`` where ``cargo test`` is not the
leading words. It does not expand shell variables (other than the explicit
for-loop list in rule 1), follow generated commands, or count a bare
test-name filter without ``--test`` as routing an ignored target. A target
routed only through such a shape should be switched to an explicit
``--test <name>`` command, or exempted with a reason.
"""

import argparse
import importlib.util
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

# Targets no CI job may run, each with the reason it stays unrouted. A reason
# is required: an orphan without one is a regression, not an exemption.
EXEMPT = {
    # Manual regen: rewrites docs/commands.md and docs/configuration.md in the
    # checkout, so CI must never run it (ignored-db-runtime documents this).
    "reference_docs": "manual doc regen; rewrites committed files",
}

WORKSPACE_LIB_BINS = "cargo test --workspace --lib --bins"
WORKSPACE_DOC = "cargo test --workspace --doc"
FUZZ_BUILD = "cargo +nightly-2026-10-01 fuzz build"

_RUN_RE = re.compile(r"^(?P<prefix>[ ]*(?:-[ ]+)?)run:[ ]*(?P<value>.*)$")
_BLOCK_SCALAR_RE = re.compile(r"^[|>][+-]?[0-9]*$")
_SKIP_RE = re.compile(r"--skip(?:\s+|=)[\"']?[A-Za-z0-9_-]+")
_TEST_ARG_RE = re.compile(r"--test(?:\s+|=)[\"']?([A-Za-z0-9_-]+)")
_BLANKET_RE = re.compile(r"--test(?:\s+|=)[\"']?\*")
_LOOP_RE = re.compile(
    r"\bfor\s+(?P<var>[A-Za-z_][\w]*)\s+in\s+(?P<list>[^;\n]*?)\s*(?:;|\n)\s*do\b"
    r"(?P<body>.*?)\bdone\b",
    re.DOTALL,
)
# A --test argument only routes a Rust target when the same command invokes
# cargo (directly, or via the cov_run llvm-cov wrapper); a `node --test`
# script or a grep for the literal text must not count.
_INVOCATION_RE = re.compile(r"\b(?:cargo|llvm-cov)\b")
_FN_RE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)")


def ignored_fns(source):
    """``#[ignore]``d fn names; only blank, attribute or comment lines may
    separate the marker from its ``fn`` (else no name, so no route)."""
    names, pending = [], False
    for line in source.splitlines():
        text = line.strip()
        if text.startswith("#[ignore"):
            pending = True
        elif pending and not (not text or text.startswith(("#[", "//"))):
            match = _FN_RE.match(text)
            if match:
                names.append(match.group(1))
            pending = False
    return names


def extract_run_blocks(text):
    """Return the shell text of each ``run:`` value, one entry per step.

    Inline values contribute one line; block scalars (``|``, ``>-`` and
    friends) contribute their indented body. An empty value (such as the
    ``defaults.run`` mapping) is not a shell command and is skipped. Lines
    consumed by a block scalar are not rescanned, so a ``run:``-looking
    line inside a script body cannot start a phantom step.
    """
    lines = text.splitlines()
    blocks = []
    index = 0
    while index < len(lines):
        match = _RUN_RE.match(lines[index])
        index += 1
        if match is None:
            continue
        value = match.group("value").strip()
        marker = value.split("#", 1)[0].strip() if value else ""
        if marker and _BLOCK_SCALAR_RE.match(marker):
            prefix = match.group("prefix")
            # YAML requires block-scalar lines to be indented deeper than
            # the `run` key itself, not the `- ` dash: a later step key
            # (name:, env:, if:) sits at the key column and ends the script.
            parent_col = len(prefix)
            body = []
            while index < len(lines):
                line = lines[index]
                if not line.strip():
                    body.append("")
                    index += 1
                    continue
                indent = len(line) - len(line.lstrip(" "))
                if indent <= parent_col:
                    break
                body.append(line)
                index += 1
            if marker.startswith(">"):
                # Folded scalar: single newlines fold to spaces, so a
                # wrapped command is one logical shell line.
                folded, pending = [], ""
                for line in body:
                    if line.strip():
                        pending = f"{pending} {line.strip()}".strip()
                    elif pending:
                        folded.append(pending)
                        pending = ""
                if pending:
                    folded.append(pending)
                body = folded
            blocks.append(body)
        elif value:
            blocks.append([match.group("value")])
    return blocks


def _logical_lines(body):
    """Join backslash-continued shell lines into single logical lines."""
    logical = []
    pending = ""
    for line in body:
        stripped = line.rstrip()
        if stripped.endswith("\\") and not stripped.endswith("\\\\"):
            pending += stripped[:-1] + " "
            continue
        logical.append(pending + line)
        pending = ""
    if pending:
        logical.append(pending)
    return logical


def _strip_inline_comment(line):
    in_single = in_double = False
    escaped = False
    for position, char in enumerate(line):
        if escaped:
            escaped = False
            continue
        if char == "\\" and not in_single:
            escaped = True
            continue
        if char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif char == "#" and not in_single and not in_double and (
                position == 0 or line[position - 1] in " \t;|&"):
            return line[:position]
    return line


def _split_segments(line):
    """Split a logical line on ``;``, ``&&``, ``||`` and ``|`` outside quotes."""
    segments = []
    start = 0
    depth = 0
    in_single = in_double = False
    escaped = False
    index = 0
    while index < len(line):
        char = line[index]
        if escaped:
            escaped = False
        elif char == "\\" and not in_single:
            escaped = True
        elif char == "'" and not in_double:
            in_single = not in_single
        elif char == '"' and not in_single:
            in_double = not in_double
        elif not in_single and not in_double:
            if char == "(":
                depth += 1
            elif char == ")":
                depth = max(0, depth - 1)
            elif depth == 0 and char == ";":
                segments.append(line[start:index])
                start = index + 1
            elif depth == 0 and line.startswith(("&&", "||"), index):
                segments.append(line[start:index])
                start = index + 2
                index += 1
            elif depth == 0 and char == "|":
                segments.append(line[start:index])
                start = index + 1
        index += 1
    segments.append(line[start:])
    return segments


_WRAPPER_WORDS = ("do", "then", "else", "time", "!", "sudo", "command",
                  "builtin", "env")
_TOKEN_RE = re.compile(r"^\s*(\S+)")


def _is_print_segment(segment):
    """True for echo/printf commands, which print a name without running it.

    Peel shell keywords, ``VAR=value`` prefixes and wrappers such as
    ``sudo``/``env`` (and their flags) so a wrapped or path-qualified
    ``echo`` still counts as a print, not a route.
    """
    rest = segment
    after_wrapper = False
    while True:
        match = _TOKEN_RE.match(rest)
        if match is None:
            return False
        token = match.group(1).lstrip("({!")
        rest = rest[match.end():]
        if token in _WRAPPER_WORDS:
            after_wrapper = token in ("sudo", "env")
            continue
        if re.match(r"[A-Za-z_][\w]*=", token):
            continue
        if after_wrapper and token.startswith("-"):
            continue
        return token.rsplit("/", 1)[-1] in ("echo", "printf")


def executable_block_text(body):
    """Shell text stripped of comments, echo/printf prints and --skip args."""
    kept = []
    for line in _logical_lines(body):
        line = _strip_inline_comment(line)
        for segment in _split_segments(line):
            if not _is_print_segment(segment):
                kept.append(_SKIP_RE.sub("", segment))
    return "\n".join(kept)


SWEEP_RE = re.compile(r"cargo llvm-cov --workspace --lib --bins --tests --features two-bot-core/db --locked"
                      r" --no-fail-fast --no-report -- --ignored --test-threads=1(?: --skip [\w:]+)+")
LEGS_STEP = "      - name: Patch coverage legs (shard instrumented run, no report)\n"
LEGS_IF = ("        if: always() && !cancelled() && steps.prepare_test_databases.outcome == 'success'"
           " && steps.verify_disposable_postgres.outcome == 'success'\n")


def sweep_skip_lists(text):
    """``--skip`` list of the planner's exact ``sweep-ignored`` line, run right
    after ``if selected sweep-ignored; then`` by the coverage-shard legs step
    under its pinned condition and without ``continue-on-error``; else none."""
    spec = importlib.util.spec_from_file_location(
        "plan_coverage_shards", Path(__file__).with_name("plan-coverage-shards.py"))
    planner = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(planner)
    [leg] = [leg for leg in planner.FULL_LEGS if leg["id"] == "sweep-ignored"]
    if not SWEEP_RE.fullmatch(leg["command"]):  # no positional filter or narrowing flag
        return []
    command = 'test_run "$COV" ' + leg["command"].removeprefix("cargo ")
    job = re.split(r"\n  [\w-]+:\n", text.partition("\n  coverage-shard:\n")[2], maxsplit=1)[0]
    head, _, step = job.partition(LEGS_STEP)
    step = step.split("\n      - ", 1)[0]
    if "continue-on-error" in head.split("\n    steps:\n")[0] + step or LEGS_IF not in step.split("run:")[0]:
        return []
    depth, lines = 0, [" ".join(_strip_inline_comment(line).split())
                       for body in extract_run_blocks(step) for line in _logical_lines(body)]
    for line, following in zip(lines, lines[1:]):  # reachable only at top level
        if depth == 0 and (line, following) == ("if selected sweep-ignored; then", command):
            return [re.findall(r"--skip (\S+)", command)]
        if depth == 0 and re.match(r"(?:exit|return)\b", line):
            return []
        code = re.sub(r'"(?:[^"\\]|\\.)*"|\'[^\']*\'', '""', line)  # quoted words never nest
        depth += (len(re.findall(r"\b(?:then|do|case)\b|\{$|<<", code))
                  - len(re.findall(r"\b(?:fi|done|esac)\b|^\}$", code)))
    return []


def sweep_runs_ignored_test(source, skips):
    """True when the sweep runs an ``#[ignore]``d test of ``source``; a skip
    filter hides any fn containing its last segment, or the file via a mod."""
    # The sweep enables only `db` features and llvm-cov sets `cfg(coverage)`;
    # block comments can hide tests, so a file with either is not credited.
    if (set(re.findall(r'feature\s*=\s*"([^"]+)"', source)) - {"db"}
            or "/*" in source or re.search(r"\bcoverage\b", source)):
        return False
    needles = [skip.rstrip(":").rsplit("::", 1)[-1] for skip in skips]
    if any(needle in module for needle in needles
           for module in re.findall(r"\bmod\s+(\w+)", source)):
        return False
    return any(not any(needle in name for needle in needles)
               for name in ignored_fns(source))


def routed_targets(*workflow_texts):
    """Return (executably routed target names, executable texts per workflow)."""
    routed = set()
    executable_texts = []
    for text in workflow_texts:
        blocks = [executable_block_text(body) for body in extract_run_blocks(text)]
        executable_texts.append("\n".join(blocks))
        for block in blocks:
            for segment in block.splitlines():
                for arg in _TEST_ARG_RE.finditer(segment):
                    if _INVOCATION_RE.search(segment[:arg.start()]):
                        routed.add(arg.group(1))
            for loop in _LOOP_RE.finditer(block):
                var = re.escape(loop.group("var"))
                runs_loop_var = any(
                    (arg := re.search(
                        r"--test(?:\s+|=)[\"']?\$(?:\{%s\}|%s\b)" % (var, var),
                        line)) and _INVOCATION_RE.search(line[:arg.start()])
                    for line in loop.group("body").splitlines())
                if runs_loop_var:
                    routed.update(
                        token.strip("\"'")
                        for token in loop.group("list").split())
    return routed, executable_texts


def consolidated_layout(tests, targets):
    """Validate the shared harness entry point and its unconditional modules."""
    harness = {"name": "it", "path": "tests/it/main.rs"}
    if targets.count(harness) != 1:
        raise ValueError("missing or conditional shared integration target")
    if any(path != tests / "it/main.rs" for path in tests.glob("*/main.rs")):
        raise ValueError("unregistered folder-style integration target")
    entry = (tests / harness["path"].removeprefix("tests/")).read_text()
    if entry.strip() != '#[path = "../integration_tests.rs"]\nmod suites;':
        raise ValueError("shared integration target must load the suite registry")
    registry = tests / "integration_tests.rs"
    modules = set()
    module_path = None
    for line in registry.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("//"):
            continue
        path = re.fullmatch(r'#\[path = "([a-z_][a-z0-9_]*)\.rs"\]', line)
        if path and module_path is None:
            module_path = path[1]
            continue
        match = re.fullmatch(r"mod ([a-z_][a-z0-9_]*);", line)
        if not match or match[1] in modules or module_path not in (None, match[1]):
            raise ValueError(f"invalid or duplicate integration module: {line}")
        modules.add(match[1])
        module_path = None
    if module_path is not None:
        raise ValueError(f"integration path has no module: {module_path}.rs")
    standalone = set()
    for target in targets:
        if target == harness:
            continue
        name = target.get("name", "")
        if target != {"name": name, "path": f"tests/{name}.rs"} or name in standalone:
            raise ValueError(f"invalid or duplicate standalone integration target: {name}")
        standalone.add(name)
    if modules & standalone or "integration_tests" in modules | standalone:
        raise ValueError("shared and standalone integration targets must be disjoint")
    sources = {path.stem for path in tests.glob("*.rs")} - {registry.stem}
    if not modules or sources != modules | standalone:
        unregistered = sorted(sources - (modules | standalone))
        missing = sorted((modules | standalone) - sources)
        raise ValueError(f"invalid integration inventory: unregistered={unregistered}, missing={missing}")
    return modules


def check(root=ROOT):
    errors = []
    try:
        check_yml = (root / ".github/workflows/check.yml").read_text()
        nightly_yml = (root / ".github/workflows/nightly.yml").read_text()
    except OSError as exc:
        return [f"workflows unreadable: {exc}"]
    routed, executable_texts = routed_targets(check_yml, nightly_yml)
    # Lane-presence markers must be executable `run:` text, not a mention
    # elsewhere in the workflow YAML (comment, step/job name, env value,
    # echo/printf print). Reuse the same executable texts the routing
    # analysis already computes so a stripped mention cannot keep the gate
    # green while the lane no longer runs.
    check_exec = executable_texts[0]
    nightly_exec = executable_texts[1] if len(executable_texts) > 1 else ""
    blanket_routed = bool(_BLANKET_RE.search(check_exec))
    sweeps = sweep_skip_lists(check_yml)

    manifests = {}
    modules = {}
    for tests in sorted(root.glob("crates/*/tests")):
        manifest = tests.parent / "Cargo.toml"
        if not manifest.is_file():
            continue
        try:
            cargo = tomllib.loads(manifest.read_text())
            manifests[tests] = cargo
            if cargo.get("package", {}).get("autotests") is False:
                modules[tests] = consolidated_layout(tests, cargo.get("test", []))
        except (OSError, ValueError) as exc:
            errors.append(f"{tests.relative_to(root)}: {exc}")

    for path in sorted(root.glob("crates/*/tests/*.rs")):
        name = path.stem
        shared = modules.get(path.parent)
        if shared is not None and name == "integration_tests":
            continue
        source = path.read_text(errors="replace")
        has_ignored = bool(re.search(r"#\[ignore", source))
        if name in EXEMPT:
            if not EXEMPT[name].strip():
                errors.append(f"{name}: exemption reason is empty")
            continue
        if name in routed and (shared is None or name not in shared):
            continue
        cargo = manifests.get(path.parent, {"test": []})
        discovered = "test" not in cargo and "autotests" not in cargo.get("package", {})
        module = shared is not None and name in shared
        if (has_ignored and (discovered or shared is not None)
                and any((not module or not any(skip in f"suites::{name}::" for skip in skips))
                        and sweep_runs_ignored_test(source, skips) for skips in sweeps)):
            continue
        if not has_ignored and blanket_routed:
            continue
        errors.append(f"orphaned test target: {name} "
                      f"({'has #[ignore]d tests' if has_ignored else 'not referenced'}; "
                      "route it to a lane or exempt it with a reason)")

    try:
        manifest = tomllib.loads((root / "fuzz/Cargo.toml").read_text())
        bins = [b["name"] for b in manifest.get("bin", []) if "name" in b]
    except (OSError, tomllib.TOMLDecodeError) as exc:
        return errors + [f"fuzz manifest unreadable: {exc}"]
    for name in bins:
        if not (root / "fuzz" / "fuzz_targets" / f"{name}.rs").is_file():
            errors.append(f"fuzz target {name} has no fuzz/fuzz_targets/{name}.rs")
    if FUZZ_BUILD not in check_exec:
        errors.append("fuzz-compile job does not build all fuzz targets "
                      f"(expected {FUZZ_BUILD!r})")

    for marker, label in ((WORKSPACE_LIB_BINS, "workspace lib/bins unit run"),
                          (WORKSPACE_DOC, "workspace doc-test run"),
                          ("--all-targets", "all-targets build (examples)")):
        if marker not in check_exec and marker not in nightly_exec:
            errors.append(f"missing {label} ({marker!r} not found in check/nightly)")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args()
    errors = check(args.root)
    for error in errors:
        print(f"test inventory: {error}", file=sys.stderr)
    if not errors:
        print("test inventory: every target is routed to a CI job")
    return bool(errors)


if __name__ == "__main__":
    raise SystemExit(main())

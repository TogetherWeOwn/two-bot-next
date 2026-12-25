#!/usr/bin/env python3
"""Plant one valid-TypeScript lint fault at a time, run lint/typecheck, and restore byte-identically."""

from __future__ import annotations

import hashlib
import os
import re
import subprocess
import sys
import time
from pathlib import Path

FLOATING_SNIPPET_TS = (
    "\nasync function __reviewFloatingPromiseProbe(): Promise<void> {\n"
    "  Promise.resolve(1);\n"
    "}\n"
    "void __reviewFloatingPromiseProbe;\n"
)

MISUSED_SNIPPET_TS = (
    "\nfunction __reviewMisusedPromiseProbe(): void {\n"
    "  [1].forEach(async () => {\n"
    "    await Promise.resolve();\n"
    "  });\n"
    "}\n"
    "void __reviewMisusedPromiseProbe;\n"
)

SWITCH_SNIPPET_TS = (
    '\nfunction __reviewSwitchProbe(kind: "a" | "b" | "c"): number {\n'
    "  switch (kind) {\n"
    '    case "a":\n'
    "      return 1;\n"
    '    case "b":\n'
    "      return 2;\n"
    "  }\n"
    "  return 0;\n"
    "}\n"
    "void __reviewSwitchProbe;\n"
)

FLOATING_SNIPPET_MJS = (
    "\nasync function __reviewFloatingPromiseProbe() {\n"
    "  Promise.resolve(1);\n"
    "}\n"
    "void __reviewFloatingPromiseProbe;\n"
)

MISUSED_SNIPPET_MJS = (
    "\nfunction __reviewMisusedPromiseProbe() {\n"
    "  [1].forEach(async () => {\n"
    "    await Promise.resolve();\n"
    "  });\n"
    "}\n"
    "void __reviewMisusedPromiseProbe;\n"
)

CORE_CASES = [
    # (dir_label, rel_path, rule, mode)
    ("src", "src/music/scrobbler.ts", "no-floating-promises", "scrobbler_drop_await"),
    ("src", "src/music/scrobbler.ts", "no-misused-promises", "append_ts"),
    ("src", "src/music/scrobbler.ts", "switch-exhaustiveness-check", "append_ts"),
    ("staging", "staging/b3-probe.ts", "no-floating-promises", "append_ts"),
    ("staging", "staging/b3-probe.ts", "no-misused-promises", "append_ts"),
    ("staging", "staging/b3-probe.ts", "switch-exhaustiveness-check", "append_ts"),
    ("scripts", "scripts/staging-automod-workflow.ts", "no-floating-promises", "append_ts"),
    ("scripts", "scripts/staging-automod-workflow.ts", "no-misused-promises", "append_ts"),
    ("scripts", "scripts/staging-automod-workflow.ts", "switch-exhaustiveness-check", "append_ts"),
    ("test", "test/music-scrobbler.test.ts", "no-floating-promises", "append_ts"),
    ("test", "test/music-scrobbler.test.ts", "no-misused-promises", "append_ts"),
    ("test", "test/music-scrobbler.test.ts", "switch-exhaustiveness-check", "append_ts"),
]

MJS_COVERAGE_CASES = [
    ("staging-mjs", "staging/b3-run.mjs", "no-floating-promises", "append_mjs"),
    ("staging-mjs", "staging/b3-run.mjs", "no-misused-promises", "append_mjs"),
    ("scripts-mjs", "scripts/check-readyz.mjs", "no-floating-promises", "append_mjs"),
    ("scripts-mjs", "scripts/check-readyz.mjs", "no-misused-promises", "append_mjs"),
]

ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def plant(original: str, rule: str, mode: str) -> tuple[str, int]:
    """Return (mutated_text, planted_line_1based)."""
    if mode == "scrobbler_drop_await":
        needle = '      await this.#submit(this.#credential, "playing_now", [payload]);'
        replacement = '      this.#submit(this.#credential, "playing_now", [payload]);'
        count = original.count(needle)
        if count != 1:
            raise RuntimeError(f"Expected 1 occurrence of scrobbler await line, found {count}")
        idx = original.index(needle)
        line_no = original.count("\n", 0, idx) + 1
        return original.replace(needle, replacement, 1), line_no

    base_lines = original.count("\n")
    if mode == "append_ts":
        if rule == "no-floating-promises":
            snippet = FLOATING_SNIPPET_TS
            offset = 3  # Promise.resolve(1);
        elif rule == "no-misused-promises":
            snippet = MISUSED_SNIPPET_TS
            offset = 3  # [1].forEach(async () => {
        elif rule == "switch-exhaustiveness-check":
            snippet = SWITCH_SNIPPET_TS
            offset = 3  # switch (kind) {
        else:
            raise ValueError(f"Unknown rule: {rule}")
    elif mode == "append_mjs":
        if rule == "no-floating-promises":
            snippet = FLOATING_SNIPPET_MJS
            offset = 3
        elif rule == "no-misused-promises":
            snippet = MISUSED_SNIPPET_MJS
            offset = 3
        else:
            raise ValueError(f"Unsupported mjs rule: {rule}")
    else:
        raise ValueError(f"Unknown mode: {mode}")

    if not original.endswith("\n"):
        original_norm = original + "\n"
        base_lines += 1
    else:
        original_norm = original
    return original_norm + snippet, base_lines + offset


def extract_diagnostic(clean_output: str) -> tuple[str, str]:
    """Extract (rule_or_error, location) from oxlint/tsc/npm output."""
    rule = "none"
    loc = "none"
    for line in clean_output.splitlines():
        m_rule = re.search(r"(?:eslint-plugin-typescript|typescript-eslint|typescript)\(([^)]+)\)", line)
        if m_rule and rule == "none":
            rule = f"typescript/{m_rule.group(1)}"
        m_loc = re.search(r"\[([^\]]+:\d+:\d+)\]", line)
        if m_loc and loc == "none":
            loc = m_loc.group(1)
        m_tsc = re.search(r"^([^\s]+\.ts)\((\d+,\d+)\):\s+error\s+(TS\d+):", line)
        if m_tsc and rule == "none":
            rule = m_tsc.group(3)
            loc = f"{m_tsc.group(1)}:{m_tsc.group(2)}"
        if "Missing script:" in line and rule == "none":
            rule = "missing_script"
    return rule, loc


def run_entry(wrangler_dir: Path, script_name: str, env: dict[str, str], log_path: Path) -> tuple[int, float, str, str]:
    t0 = time.monotonic()
    proc = subprocess.run(
        ["npm", "run", script_name],
        cwd=str(wrangler_dir),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    elapsed = time.monotonic() - t0
    clean = ANSI_RE.sub("", proc.stdout)
    log_path.write_text(clean, encoding="utf-8")
    rule, loc = extract_diagnostic(clean)
    return proc.returncode, elapsed, rule, loc


def main() -> int:
    if len(sys.argv) != 4:
        print(f"Usage: {sys.argv[0]} <head_tree> <base_tree> <out_dir>", file=sys.stderr)
        return 2

    head_wrangler = Path(sys.argv[1]).resolve() / "wrangler"
    base_wrangler = Path(sys.argv[2]).resolve() / "wrangler"
    out_dir = Path(sys.argv[3]).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    scrub_path = os.environ.get("SCRUB_PATH") or os.environ["PATH"]
    review_home = os.environ.get("REVIEW_HOME", "/tmp/review-3649/home")
    review_tmp = os.environ.get("REVIEW_TMP", "/tmp/review-3649/tmp")
    review_npm_cache = os.environ.get("REVIEW_NPM_CACHE", "/tmp/review-3649/npm-cache")
    clean_env = {
        "PATH": scrub_path,
        "HOME": review_home,
        "TMPDIR": review_tmp,
        "npm_config_cache": review_npm_cache,
        "CI": "true",
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
    }

    summary_path = out_dir / f"02-faults-{os.environ['SHARD']}.tsv"
    rows = [
        "tree\tdir\tfile\tfault_rule\tplanted_line\tentry\texit_code\twall_s\tdiagnostic_rule\tdiagnostic_loc\tunder_10s\tlog_file"
    ]

    def run_case(tree_label: str, wrangler_dir: Path, dir_label: str, rel_path: str, fault_rule: str, mode: str, entries: list[str]) -> None:
        target = wrangler_dir / rel_path
        orig_bytes = target.read_bytes()
        orig_sha = sha256_bytes(orig_bytes)
        orig_text = orig_bytes.decode("utf-8")
        mutated_text, planted_line = plant(orig_text, fault_rule, mode)

        try:
            target.write_text(mutated_text, encoding="utf-8")
            for entry in entries:
                log_name = f"02-fault-{tree_label}-{dir_label}-{fault_rule}-{entry}.log"
                rc, elapsed, diag_rule, diag_loc = run_entry(
                    wrangler_dir, entry, clean_env, out_dir / log_name
                )
                under_10s = "yes" if elapsed < 10.0 else "no"
                row = (
                    f"{tree_label}\t{dir_label}\t{rel_path}\t{fault_rule}\t{planted_line}\t"
                    f"npm run {entry}\t{rc}\t{elapsed:.3f}\t{diag_rule}\t{diag_loc}\t{under_10s}\t{log_name}"
                )
                rows.append(row)
                print(
                    f"[02] {tree_label:4s} {dir_label:11s} {fault_rule:27s} npm run {entry:9s} "
                    f"rc={rc} wall={elapsed:.3f}s rule={diag_rule} loc={diag_loc}"
                )
        finally:
            target.write_bytes(orig_bytes)
            restored_sha = sha256_bytes(target.read_bytes())
            if restored_sha != orig_sha:
                raise RuntimeError(f"Restore checksum mismatch for {target}")

    shard = os.environ["SHARD"]
    CORE_CASES[:] = [c for c in CORE_CASES if c[0] == shard]
    MJS_COVERAGE_CASES[:] = [c for c in MJS_COVERAGE_CASES if c[0].split("-")[0] == shard]
    # Core 4 directories x 3 rules on head (lint + typecheck) and base (lint + typecheck)
    for dir_label, rel_path, fault_rule, mode in CORE_CASES:
        run_case("head", head_wrangler, dir_label, rel_path, fault_rule, mode, ["lint", "typecheck"])
        run_case("base", base_wrangler, dir_label, rel_path, fault_rule, mode, ["lint", "typecheck"])

    # Coverage probe for .mjs files outside tsconfig.json include on head
    for dir_label, rel_path, fault_rule, mode in MJS_COVERAGE_CASES:
        run_case("head", head_wrangler, dir_label, rel_path, fault_rule, mode, ["lint", "typecheck"])

    summary_path.write_text("\n".join(rows) + "\n", encoding="utf-8")
    print(f"Wrote {summary_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

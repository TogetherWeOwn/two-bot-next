#!/usr/bin/env bash
set -euo pipefail

SELF_PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"

usage() {
  cat >&2 <<'EOF'
Usage: .config/rust-checks.sh <subcommand> [args...]

Shared Rust compiler, linter, formatting, and rustdoc checks used by CI,
Makefile, and local pre-push hooks.

Subcommands:
  fmt               Check formatting for every workspace package in parallel
  clippy-workspace  cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
  clippy-core-db    cargo clippy -p two-bot-core --features db --all-targets --locked -- -D warnings
  check-bot-test    cargo check --profile test -p two-bot --lib --bins --features two-bot-core/db --locked
  rustdoc           RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
  lint              Run clippy-workspace, clippy-core-db, check-bot-test, and rustdoc in parallel lanes
  all               Run fmt alongside lint in parallel lanes
  prepush           Run the CI-equivalent Rust check for pushed commits (trial merge + keep-only rust)
EOF
}

ensure_rust_toolchain() {
  if [ "${TWO_BOT_TOOLCHAIN_READY:-}" = "$PWD" ]; then
    return 0
  fi
  cargo --version >/dev/null
  TWO_BOT_TOOLCHAIN_READY="$PWD"
  export TWO_BOT_TOOLCHAIN_READY
}

run_fmt() {
  ensure_rust_toolchain
  local packages
  if ! packages="$(
    cargo metadata --no-deps --format-version 1 2>/dev/null \
      | python3 -c 'import json, sys; print("\n".join(p["name"] for p in json.load(sys.stdin)["packages"]))' \
      2>/dev/null
  )" || [ -z "$packages" ]; then
    cargo fmt --all -- --check
    return $?
  fi

  (
    local tmpdir
    tmpdir="$(mktemp -d)"
    trap 'rm -rf -- "$tmpdir"' EXIT

    local jobs
    jobs="$(nproc 2>/dev/null || echo 4)"
    local pids=()
    local pkgs=()
    local pkg

    while IFS= read -r pkg; do
      [ -n "$pkg" ] || continue
      while [ "${#pids[@]}" -ge "$jobs" ]; do
        wait -n 2>/dev/null || true
        local alive=()
        local p
        for p in "${pids[@]}"; do
          if kill -0 "$p" 2>/dev/null; then
            alive+=("$p")
          fi
        done
        pids=("${alive[@]}")
      done
      (
        if ! cargo fmt -p "$pkg" -- --check >"$tmpdir/$pkg.log" 2>&1; then
          printf '1\n' >"$tmpdir/$pkg.fail"
        fi
      ) &
      pids+=("$!")
      pkgs+=("$pkg")
    done <<< "$packages"

    wait || true

    local failed=0
    for pkg in "${pkgs[@]}"; do
      if [ -f "$tmpdir/$pkg.fail" ]; then
        failed=1
        cat "$tmpdir/$pkg.log" >&2
      fi
    done
    exit "$failed"
  )
}

run_clippy_workspace() {
  cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
}

run_clippy_core_db() {
  cargo clippy -p two-bot-core --features db --all-targets --locked -- -D warnings
}

run_check_bot_test() {
  cargo check --profile test -p two-bot --lib --bins --features two-bot-core/db --locked
}

run_rustdoc() {
  RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
}

run_lane_step() {
  local target_dir="$1"
  local subcmd="$2"
  env CARGO_TARGET_DIR="$target_dir" CARGO_BUILD_BUILD_DIR="$target_dir/build" \
    bash "$SELF_PATH" "$subcmd"
}

# Cargo names the signal at the end of a line that also holds the whole compiler command, so it
# is easy to miss. Exit 137 (128 + SIGKILL) passes it on to the refusal, also through Boat.
lane_status() {
  local rc="$1"
  local log="$2"
  if [ "$rc" -ne 0 ] \
    && LC_ALL=C grep -aq "^ *process didn't exit successfully: .*(signal: 9, SIGKILL: kill)\$" "$log"; then
    rc=137
  fi
  printf '%s\n' "$rc"
}

run_parallel_lanes() {
  local include_fmt="$1"
  local target_root="${CARGO_TARGET_DIR:-$PWD/target}"
  local clippy_dir="$target_root/clippy"
  local check_dir="$target_root/check"

  ensure_rust_toolchain

  # Both lanes compile the large two-bot test target. Two at once can use up 12 GiB or less.
  local low_mem=0
  if [ -r /proc/meminfo ]; then
    local mem_kb=""
    mem_kb="$(awk '/^MemTotal:/ {print $2; exit}' /proc/meminfo 2>/dev/null || true)"
    if [ -n "$mem_kb" ] && [ "$mem_kb" -le 12582912 ]; then
      low_mem=1
    fi
  fi

  export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-none}"
  export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-none}"

  (
    local tmpdir
    tmpdir="$(mktemp -d)"
    trap 'rm -rf -- "$tmpdir"' EXIT

    local pid_fmt=""
    if [ "$include_fmt" = "1" ]; then
      (
        run_fmt
      ) >"$tmpdir/fmt.log" 2>&1 &
      pid_fmt=$!
    fi

    local failed=0
    local rc_fmt=0
    local rc_clippy=0
    local rc_check=0

    if [ "$low_mem" -eq 1 ]; then
      (
        run_lane_step "$clippy_dir" clippy-workspace && \
        run_lane_step "$clippy_dir" clippy-core-db
      ) >"$tmpdir/clippy.log" 2>&1 || rc_clippy=$?
      rc_clippy="$(lane_status "$rc_clippy" "$tmpdir/clippy.log")"

      if [ -n "$pid_fmt" ]; then
        wait "$pid_fmt" || rc_fmt=$?
        if [ "$rc_fmt" -ne 0 ]; then
          failed=1
          printf '=== Check formatting failed (exit %s) ===\n' "$rc_fmt" >&2
          cat "$tmpdir/fmt.log" >&2
        fi
      fi

      if [ "$rc_clippy" -ne 0 ]; then
        failed="$rc_clippy"
        printf '=== Check lints failed (exit %s) ===\n' "$rc_clippy" >&2
        cat "$tmpdir/clippy.log" >&2
        exit "$failed"
      fi

      (
        run_lane_step "$check_dir" check-bot-test && \
        run_lane_step "$check_dir" rustdoc
      ) >"$tmpdir/check.log" 2>&1 || rc_check=$?
      rc_check="$(lane_status "$rc_check" "$tmpdir/check.log")"

      if [ "$rc_check" -ne 0 ]; then
        if [ "$failed" -eq 0 ] || [ "$rc_check" -eq 75 ] || [ "$rc_check" -eq 137 ]; then
          failed="$rc_check"
        fi
        printf '=== Check two-bot tests / rustdoc failed (exit %s) ===\n' "$rc_check" >&2
        cat "$tmpdir/check.log" >&2
      fi
      exit "$failed"
    fi

    (
      run_lane_step "$clippy_dir" clippy-workspace
      run_lane_step "$clippy_dir" clippy-core-db
    ) >"$tmpdir/clippy.log" 2>&1 &
    local pid_clippy=$!

    (
      run_lane_step "$check_dir" check-bot-test
      run_lane_step "$check_dir" rustdoc
    ) >"$tmpdir/check.log" 2>&1 &
    local pid_check=$!

    if [ -n "$pid_fmt" ]; then
      wait "$pid_fmt" || rc_fmt=$?
      if [ "$rc_fmt" -ne 0 ]; then
        failed=1
        printf '=== Check formatting failed (exit %s) ===\n' "$rc_fmt" >&2
        cat "$tmpdir/fmt.log" >&2
      fi
    fi

    wait "$pid_clippy" || rc_clippy=$?
    wait "$pid_check" || rc_check=$?

    if [ "$rc_clippy" -eq 75 ] && [ "$rc_check" -ne 75 ]; then
      rc_clippy=0
      (
        run_lane_step "$clippy_dir" clippy-workspace && \
        run_lane_step "$clippy_dir" clippy-core-db
      ) >"$tmpdir/clippy.log" 2>&1 || rc_clippy=$?
    elif [ "$rc_check" -eq 75 ] && [ "$rc_clippy" -ne 75 ]; then
      rc_check=0
      (
        run_lane_step "$check_dir" check-bot-test && \
        run_lane_step "$check_dir" rustdoc
      ) >"$tmpdir/check.log" 2>&1 || rc_check=$?
    fi
    rc_clippy="$(lane_status "$rc_clippy" "$tmpdir/clippy.log")"
    rc_check="$(lane_status "$rc_check" "$tmpdir/check.log")"

    if [ "$rc_clippy" -ne 0 ]; then
      failed="$rc_clippy"
      printf '=== Check lints failed (exit %s) ===\n' "$rc_clippy" >&2
      cat "$tmpdir/clippy.log" >&2
    fi

    if [ "$rc_check" -ne 0 ]; then
      if [ "$failed" -eq 0 ] || [ "$rc_check" -eq 75 ] || [ "$rc_check" -eq 137 ]; then
        failed="$rc_check"
      fi
      printf '=== Check two-bot tests / rustdoc failed (exit %s) ===\n' "$rc_check" >&2
      cat "$tmpdir/check.log" >&2
    fi

    exit "$failed"
  )
}

fetch_branch_oid() {
  local root="$1"
  local remote="$2"
  local branch="$3"
  local ref="refs/two-bot-prepush/$BASHPID"

  if [ -z "$remote" ] || [ "${TWO_BOT_PREPUSH_NO_FETCH:-0}" = "1" ]; then
    return 1
  fi
  if ! timeout 15 git -C "$root" fetch --no-tags --quiet --no-write-fetch-head \
    "$remote" "+refs/heads/$branch:$ref" >/dev/null 2>&1; then
    local lookup_rc=0
    timeout 15 git -C "$root" ls-remote --exit-code --heads "$remote" "refs/heads/$branch" >/dev/null 2>&1 || lookup_rc=$?
    # 2 means the remote answered and has no such branch, so a cached copy is stale.
    [ "$lookup_rc" -ne 2 ] || return 2
    return 1
  fi
  local rc=0
  git -C "$root" rev-parse --verify "$ref^{commit}" || rc=$?
  git -C "$root" update-ref -d "$ref"
  return "$rc"
}

resolve_base_oid() {
  local root="$1"
  local remote_name="$2"
  local local_ref="$3"
  local remote_ref="$4"
  local explicit_base="$5"

  if [ -n "$explicit_base" ]; then
    if [ "$explicit_base" = "none" ]; then
      return 0
    fi
    if ! git -C "$root" rev-parse --verify "${explicit_base}^{commit}"; then
      printf 'Push refused: invalid --base revision: %s\n' "$explicit_base" >&2
      return 1
    fi
    return 0
  fi

  if [ -n "${TWO_BOT_BASE_REF:-}" ]; then
    if [ "$TWO_BOT_BASE_REF" = "none" ]; then
      return 0
    fi
    if ! git -C "$root" rev-parse --verify "${TWO_BOT_BASE_REF}^{commit}"; then
      printf 'Push refused: invalid TWO_BOT_BASE_REF revision: %s\n' "$TWO_BOT_BASE_REF" >&2
      return 1
    fi
    return 0
  fi

  if [ "$remote_ref" = "refs/heads/main" ]; then
    return 0
  fi

  if [[ "$local_ref" == refs/heads/* ]]; then
    local branch="${local_ref#refs/heads/}"
    local configured=""
    local live_rc=1
    configured="$(git -C "$root" config --get "branch.$branch.t3-merge-base-ref" 2>/dev/null || true)"
    if [ -n "$configured" ] && git -C "$root" rev-parse --verify -q "${configured}^{commit}" >/dev/null; then
      if [ "$configured" != "refs/remotes/origin/main" ] || [ -z "$remote_name" ]; then
        if [ -n "$remote_name" ] && [[ "$configured" == refs/remotes/*/* ]]; then
          local tracked="${configured#refs/remotes/}"
          live_rc=0
          fetch_branch_oid "$root" "${tracked%%/*}" "${tracked#*/}" || live_rc=$?
          [ "$live_rc" -ne 0 ] || return 0
        fi
        if [ "$live_rc" -ne 2 ]; then
          git -C "$root" rev-parse --verify "${configured}^{commit}"
          return $?
        fi
      fi
    fi
    configured="$(git -C "$root" config --get "branch.$branch.gh-merge-base" 2>/dev/null || true)"
    if [ -n "$configured" ] && [ "$configured" != "main" ]; then
      live_rc=0
      fetch_branch_oid "$root" "$remote_name" "$configured" || live_rc=$?
      [ "$live_rc" -ne 0 ] || return 0
      local candidate
      for candidate in "refs/remotes/${remote_name:-origin}/$configured" "refs/remotes/origin/$configured" "$configured"; do
        if [ "$live_rc" -ne 2 ] && git -C "$root" rev-parse --verify -q "${candidate}^{commit}" >/dev/null; then
          git -C "$root" rev-parse --verify "${candidate}^{commit}"
          return $?
        fi
      done
    fi
  fi

  if fetch_branch_oid "$root" "$remote_name" main; then
    return 0
  fi

  local fallback
  for fallback in "refs/remotes/${remote_name:-origin}/main" "refs/remotes/origin/main" "refs/heads/main"; do
    if git -C "$root" rev-parse --verify -q "${fallback}^{commit}" >/dev/null; then
      git -C "$root" rev-parse --verify "${fallback}^{commit}"
      return $?
    fi
  done
  return 0
}

rust_inputs_changed() {
  local root="$1"
  local base_oid="$2"
  local tree_oid="$3"

  if [ -z "$base_oid" ]; then
    return 0
  fi

  if ! git -C "$root" cat-file -e "${tree_oid}:.github/ci-inputs/not-rust.txt" 2>/dev/null; then
    return 0
  fi

  local base_tree
  if ! base_tree="$(git -C "$root" rev-parse --verify "${base_oid}^{tree}")"; then
    return 2
  fi
  if [ "$base_tree" = "$tree_oid" ]; then
    return 1
  fi

  local all
  if ! all="$(git -C "$root" diff-tree -r --name-only --no-renames "$base_tree" "$tree_oid")"; then
    return 2
  fi
  if [ -z "$all" ]; then
    return 1
  fi

  local not_rust_content
  if ! not_rust_content="$(git -C "$root" show "${tree_oid}:.github/ci-inputs/not-rust.txt")"; then
    return 2
  fi

  local unread_specs=()
  local line
  while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    [[ "$line" == \#* ]] && continue
    unread_specs+=("$line")
  done <<< "$not_rust_content"

  if [ "${#unread_specs[@]}" -eq 0 ]; then
    return 0
  fi

  local unread
  if ! unread="$(git -C "$root" diff-tree -r --name-only --no-renames "$base_tree" "$tree_oid" -- "${unread_specs[@]}")"; then
    return 2
  fi
  if [ "$all" = "$unread" ]; then
    return 1
  fi
  return 0
}

sync_tree_incremental() {
  local root="$1"
  local git_dir="$2"
  local state_dir="$3"
  local tree_oid="$4"

  local tree_dir="$state_dir/tree"
  local index_file="$state_dir/tree.index"
  local oid_file="$state_dir/tree.oid"
  local old_oid=""

  if [ -f "$oid_file" ] && [ -d "$tree_dir" ]; then
    old_oid="$(cat "$oid_file" 2>/dev/null || true)"
  fi

  if [ "$old_oid" = "$tree_oid" ] && [ -d "$tree_dir" ] && [ -f "$index_file" ]; then
    return 0
  fi

  mkdir -p "$tree_dir"
  rm -f "$oid_file"

  if [ -n "$old_oid" ] && [ -f "$index_file" ] && git -C "$root" cat-file -e "${old_oid}^{tree}" 2>/dev/null; then
    GIT_DIR="$git_dir" GIT_INDEX_FILE="$index_file" git read-tree "$tree_oid"

    (
      local tmpdir
      tmpdir="$(mktemp -d)"
      trap 'rm -rf -- "$tmpdir"' EXIT
      local changed_paths="$tmpdir/changed"

      python3 - "$root" "$tree_dir" "$old_oid" "$tree_oid" "$changed_paths" <<'PY'
import os
from pathlib import Path
import shutil
import subprocess
import sys

root, tree_dir, old_oid, new_oid, out_path = sys.argv[1:]
tree_root = Path(tree_dir)
raw = subprocess.check_output(
    ["git", "-C", root, "diff-tree", "-r", "--no-renames", "--raw", "-z", old_oid, new_oid]
)
parts = raw.split(b"\0")
to_checkout = []
i = 0
while i + 1 < len(parts):
    header = parts[i]
    if not header:
        i += 1
        continue
    path_bytes = parts[i + 1]
    i += 2
    status = header.split()[-1].decode("ascii", "replace")
    rel = path_bytes.decode("utf-8", "surrogateescape")
    target = tree_root / rel
    if status.startswith("D"):
        if target.is_symlink() or target.is_file():
            target.unlink(missing_ok=True)
        elif target.is_dir():
            shutil.rmtree(target, ignore_errors=True)
    else:
        if status.startswith("T") and (target.is_symlink() or target.exists()):
            if target.is_dir() and not target.is_symlink():
                shutil.rmtree(target)
            else:
                target.unlink()
        to_checkout.append(path_bytes)

with open(out_path, "wb") as handle:
    for item in to_checkout:
        handle.write(item + b"\0")
PY

      if [ -s "$changed_paths" ]; then
        GIT_DIR="$git_dir" GIT_INDEX_FILE="$index_file" GIT_WORK_TREE="$tree_dir" \
          git checkout-index --force --stdin -z < "$changed_paths"
      fi

      if [ -f "$tree_dir/.github/actions/ci-inputs/inputs.sh" ] && [ -f "$tree_dir/.github/ci-inputs/not-rust.txt" ]; then
        local missing_kept="$tmpdir/missing"
        python3 - "$git_dir" "$index_file" "$tree_dir" "$missing_kept" <<'PY'
import os
from pathlib import Path
import subprocess
import sys

git_dir, index_file, tree_dir, out_path = sys.argv[1:]
tree_root = Path(tree_dir)
env = {**os.environ, "GIT_DIR": git_dir, "GIT_INDEX_FILE": index_file}
all_files = set(
    subprocess.check_output(["git", "ls-files", "-z"], cwd=tree_dir, env=env).split(b"\0")
)
all_files.discard(b"")
not_rust = (tree_root / ".github/ci-inputs/not-rust.txt").read_text(encoding="utf-8")
specs = [line for line in not_rust.splitlines() if line and not line.startswith("#")]
unread = set()
if specs:
    unread = set(
        subprocess.check_output(["git", "ls-files", "-z", "--", *specs], cwd=tree_dir, env=env).split(b"\0")
    )
    unread.discard(b"")
kept = all_files - unread
missing = [
    item for item in sorted(kept)
    if not (tree_root / item.decode("utf-8", "surrogateescape")).exists()
]
with open(out_path, "wb") as handle:
    for item in missing:
        handle.write(item + b"\0")
PY
        if [ -s "$missing_kept" ]; then
          GIT_DIR="$git_dir" GIT_INDEX_FILE="$index_file" GIT_WORK_TREE="$tree_dir" \
            git checkout-index --force --stdin -z < "$missing_kept"
        fi
      fi
    )
  else
    rm -rf "$tree_dir"
    mkdir -p "$tree_dir"
    GIT_DIR="$git_dir" GIT_INDEX_FILE="$index_file" GIT_WORK_TREE="$tree_dir" \
      git read-tree --reset -u "$tree_oid"
  fi

  if [ -f "$tree_dir/.github/actions/ci-inputs/inputs.sh" ] && [ -f "$tree_dir/.github/ci-inputs/not-rust.txt" ]; then
    (
      cd "$tree_dir"
      GIT_DIR="$git_dir" GIT_INDEX_FILE="$index_file" \
        bash .github/actions/ci-inputs/inputs.sh keep-only rust
    )
  fi

  printf '%s\n' "$tree_oid" > "$oid_file"
}

run_tree_on_boat() {
  local boat_id="$1"
  local tree_dir="$2"
  local runner_rel="$3"
  local tree_key
  tree_key="$(printf '%s' "$tree_dir" | sha256sum | cut -c1-16)" || return $?
  [ -n "$tree_key" ] || return 1
  local remote_root="/home/user/two-bot-prepush/$tree_key"
  local extractor_b64
  extractor_b64="$(base64 -w0 <<'PY'
import io
import os
from pathlib import Path, PurePosixPath
import shutil
import sys
import tarfile

remote_root = Path(sys.argv[2])
tree_root = remote_root / "tree"
tree_root.mkdir(parents=True, exist_ok=True)
resolved_tree = tree_root.resolve()

seen_files = set()
seen_dirs = {resolved_tree}

def ensure_dir_chain(path):
    cur = resolved_tree
    for part in path.relative_to(resolved_tree).parts:
        cur = cur / part
        if cur.is_symlink() or (cur.exists() and not cur.is_dir()):
            cur.unlink()
        cur.mkdir(exist_ok=True)
        seen_dirs.add(cur)

data = sys.stdin.buffer.read()
with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tf:
    for member in tf.getmembers():
        rel = member.name.removeprefix("./").rstrip("/")
        if not rel or rel == ".":
            continue
        posix = PurePosixPath(rel)
        if posix.is_absolute() or ".." in posix.parts:
            raise SystemExit(f"refused path outside tree: {member.name}")
        dest = resolved_tree.joinpath(*posix.parts)
        if member.isdir():
            ensure_dir_chain(dest)
        elif member.issym():
            ensure_dir_chain(dest.parent)
            if dest.is_dir() and not dest.is_symlink():
                shutil.rmtree(dest)
            if not dest.is_symlink() or os.readlink(dest) != member.linkname:
                dest.unlink(missing_ok=True)
                os.symlink(member.linkname, dest)
            seen_files.add(dest)
        elif member.isfile() or member.islnk():
            # tar stores the second of two hard-linked files as a link. extractfile follows it.
            payload = tf.extractfile(member).read()
            mode = member.mode & 0o777
            ensure_dir_chain(dest.parent)
            unchanged = False
            if dest.is_file() and not dest.is_symlink():
                try:
                    if dest.stat().st_size == len(payload) and dest.read_bytes() == payload:
                        unchanged = True
                except OSError:
                    unchanged = False
            if not unchanged:
                if dest.is_dir() and not dest.is_symlink():
                    shutil.rmtree(dest)
                elif dest.is_symlink():
                    dest.unlink(missing_ok=True)
                dest.write_bytes(payload)
            if (dest.stat().st_mode & 0o777) != mode:
                dest.chmod(mode)
            seen_files.add(dest)
        else:
            raise SystemExit(f"cannot copy {member.name} to Boat: not a file, folder or link")

for cur_dir, dirs, files in os.walk(resolved_tree, topdown=False):
    cur_path = Path(cur_dir)
    for name in files:
        fp = cur_path / name
        if fp not in seen_files:
            fp.unlink(missing_ok=True)
    for name in dirs:
        dp = cur_path / name
        if dp.is_symlink():
            if dp not in seen_files:
                dp.unlink(missing_ok=True)
        elif dp not in seen_dirs:
            shutil.rmtree(dp, ignore_errors=True)
PY
)" || return $?
  [ -n "$extractor_b64" ] || return 1

  tar -czf - -C "$tree_dir" . | boat ssh "$boat_id" \
    "python3 -c 'import base64, sys; exec(compile(base64.b64decode(sys.argv[1]), \"sync\", \"exec\"))' '$extractor_b64' '$remote_root'" || return $?

  local remote_runner="$remote_root/tree/$runner_rel"
  python3 - "$boat_id" "$remote_root/tree" "CARGO_TARGET_DIR='$remote_root/target' bash '$remote_runner' all" <<'PY' || return $?
import json
import subprocess
import sys

boat_id, cwd, remote_cmd = sys.argv[1:4]
proc = subprocess.Popen(
    ["boat", "exec", boat_id, "--timeout", "0", "--cwd", cwd, remote_cmd],
    stdout=subprocess.PIPE,
    text=True,
    bufsize=1,
)
assert proc.stdout is not None
for raw_line in proc.stdout:
    stripped = raw_line.strip()
    if stripped.startswith("{") and stripped.endswith("}"):
        try:
            frame = json.loads(stripped)
        except ValueError:
            frame = None
        if isinstance(frame, dict):
            ftype = frame.get("type")
            if ftype == "stdout" and isinstance(frame.get("data"), str):
                sys.stdout.write(frame["data"])
                sys.stdout.flush()
                continue
            if ftype == "stderr" and isinstance(frame.get("data"), str):
                sys.stderr.write(frame["data"])
                sys.stderr.flush()
                continue
            if ftype == "attached":
                continue
            if ftype == "exit":
                if frame.get("oomKilled"):
                    sys.stderr.write("boat exec: remote command killed by OOM\n")
                    sys.stderr.flush()
                elif frame.get("signal"):
                    sys.stderr.write(f"boat exec: remote command terminated by signal {frame['signal']}\n")
                    sys.stderr.flush()
                continue
            if frame.get("event") == "error" and isinstance(frame.get("error"), str):
                sys.stderr.write(f"boat exec: {frame['error']}\n")
                sys.stderr.flush()
                continue
            if "stdout" in frame or "stderr" in frame:
                if isinstance(frame.get("stdout"), str) and frame["stdout"]:
                    sys.stdout.write(frame["stdout"])
                    sys.stdout.flush()
                if isinstance(frame.get("stderr"), str) and frame["stderr"]:
                    sys.stderr.write(frame["stderr"])
                    sys.stderr.flush()
                continue
    sys.stdout.write(raw_line)
    sys.stdout.flush()

sys.exit(proc.wait())
PY
}

check_one_commit() {
  local root="$1"
  local git_dir="$2"
  local state_dir="$3"
  local remote_name="$4"
  local local_oid="$5"
  local local_ref="$6"
  local remote_ref="$7"
  local explicit_base="$8"

  local base_oid=""
  if ! base_oid="$(resolve_base_oid "$root" "$remote_name" "$local_ref" "$remote_ref" "$explicit_base")"; then
    return 1
  fi

  local tree_oid=""
  if [ -n "$base_oid" ] && ! git -C "$root" merge-base --is-ancestor "$base_oid" "$local_oid"; then
    local merge_out=""
    local merge_rc=0
    merge_out="$(git -C "$root" merge-tree --write-tree "$base_oid" "$local_oid")" || merge_rc=$?
    if [ "$merge_rc" -ne 0 ]; then
      printf 'Push refused: %s conflicts with base %s.\n' "${local_oid:0:10}" "${base_oid:0:10}" >&2
      printf '%s\n' "$merge_out" >&2
      printf 'Rebase or merge %s, then push again.\n' "${base_oid:0:10}" >&2
      return 1
    fi
    tree_oid="$(printf '%s\n' "$merge_out" | head -n 1)"
  else
    tree_oid="$(git -C "$root" rev-parse "${local_oid}^{tree}")"
  fi

  local changed_rc=0
  rust_inputs_changed "$root" "$base_oid" "$tree_oid" || changed_rc=$?
  if [ "$changed_rc" -eq 1 ]; then
    printf 'pre-push: %s touches only non-Rust CI inputs; skipping Rust checks.\n' "${local_oid:0:10}" >&2
    return 0
  elif [ "$changed_rc" -ne 0 ]; then
    printf 'Push refused: failed to classify changed CI inputs for %s (exit %s).\n' "${local_oid:0:10}" "$changed_rc" >&2
    return 1
  fi

  mkdir -p "$state_dir"
  exec 9>"$state_dir/lock"
  flock 9

  sync_tree_incremental "$root" "$git_dir" "$state_dir" "$tree_oid"

  local check_rc=0
  if [ -n "${TWO_BOT_PREPUSH_BOAT_ID:-}" ]; then
    if [ ! -x "$state_dir/tree/.config/rust-checks.sh" ]; then
      mkdir -p "$state_dir/tree/.config"
      cp "$SELF_PATH" "$state_dir/tree/.config/rust-checks.sh"
      chmod 0755 "$state_dir/tree/.config/rust-checks.sh"
    fi
    run_tree_on_boat "$TWO_BOT_PREPUSH_BOAT_ID" "$state_dir/tree" ".config/rust-checks.sh" 9>&- || check_rc=$?
  else
    local runner="$SELF_PATH"
    if [ -x "$state_dir/tree/.config/rust-checks.sh" ]; then
      runner="$state_dir/tree/.config/rust-checks.sh"
    fi
    (
      cd "$state_dir/tree" && env CARGO_TARGET_DIR="${TWO_BOT_PREPUSH_TARGET_DIR:-$state_dir/target}" \
        bash "$runner" all
    ) 9>&- || check_rc=$?
  fi

  flock -u 9
  exec 9>&-

  if [ "$check_rc" -eq 75 ]; then
    printf 'Push refused: local Cargo build capacity is reserved (exit 75).\n' >&2
    printf 'Re-run with TWO_BOT_PREPUSH_BOAT_ID=<sandbox-id> git push to run the shared Rust check on Boat.\n' >&2
    return 75
  fi
  if [ "$check_rc" -ne 0 ]; then
    printf 'Push refused: shared Rust checks failed for %s' "${local_oid:0:10}" >&2
    if [ -n "$base_oid" ]; then
      printf ' (merged with base %s, pruned with keep-only rust)' "${base_oid:0:10}" >&2
    fi
    printf '.\n' >&2
    if [ "$check_rc" -eq 137 ]; then
      printf 'A compiler was killed (signal 9): the machine probably ran out of memory. The code may be fine.\n' >&2
    fi
    return "$check_rc"
  fi
  return 0
}

run_prepush() {
  local root
  root="$(git rev-parse --show-toplevel)"
  local git_dir
  git_dir="$(git rev-parse --absolute-git-dir)"
  local state_dir="${TWO_BOT_PREPUSH_STATE_DIR:-$root/target/prepush}"

  local explicit_commit=""
  local explicit_base=""
  local remote_name=""
  local positional=()

  while [ "$#" -gt 0 ]; do
    case "$1" in
      --commit)
        explicit_commit="${2:?--commit requires a revision}"
        shift 2
        ;;
      --base)
        explicit_base="${2:?--base requires a revision or none}"
        shift 2
        ;;
      --)
        shift
        positional+=("$@")
        break
        ;;
      *)
        positional+=("$1")
        shift
        ;;
    esac
  done

  if [ "${#positional[@]}" -ge 1 ]; then
    remote_name="${positional[0]}"
  elif [ -n "${TWO_BOT_PREPUSH_REMOTE:-}" ]; then
    remote_name="$TWO_BOT_PREPUSH_REMOTE"
  elif [ -z "$explicit_commit" ] && git -C "$root" remote get-url origin >/dev/null 2>&1; then
    remote_name="origin"
  fi

  if [ -n "$explicit_commit" ]; then
    local resolved
    resolved="$(git -C "$root" rev-parse --verify "${explicit_commit}^{commit}")"
    check_one_commit "$root" "$git_dir" "$state_dir" "$remote_name" "$resolved" "" "" "$explicit_base"
    return $?
  fi

  if [ -t 0 ]; then
    local head_oid
    head_oid="$(git -C "$root" rev-parse --verify "HEAD^{commit}")"
    local head_ref
    head_ref="$(git -C "$root" symbolic-ref -q HEAD || true)"
    check_one_commit "$root" "$git_dir" "$state_dir" "$remote_name" "$head_oid" "$head_ref" "" "$explicit_base"
    return $?
  fi

  local seen_oids=()
  local checked_refs=()
  local local_ref local_oid remote_ref
  while IFS=' ' read -r local_ref local_oid remote_ref _ || [ -n "${local_oid:-}" ]; do
    [ -n "${local_oid:-}" ] || continue
    case "$local_oid" in
      0000000000000000000000000000000000000000) continue ;;
    esac
    local already=0
    local oid
    for oid in "${seen_oids[@]:-}"; do
      if [ "$oid" = "$local_oid:$remote_ref" ]; then
        already=1
        break
      fi
    done
    [ "$already" -eq 0 ] || continue
    seen_oids+=("$local_oid:$remote_ref")
    check_one_commit "$root" "$git_dir" "$state_dir" "$remote_name" "$local_oid" "$local_ref" "$remote_ref" "$explicit_base"
    checked_refs+=("$local_oid $local_ref")
  done

  # Over HTTP(S), git reads the local ref again after this hook and pushes what it finds.
  local entry
  for entry in "${checked_refs[@]}"; do
    local_oid="${entry%% *}"
    local_ref="${entry#* }"
    if [ "$(git -C "$root" rev-parse --verify -q "$local_ref")" != "$local_oid" ]; then
      printf 'Push refused: %s moved from %s during the check. Push again.\n' "$local_ref" "${local_oid:0:10}" >&2
      return 1
    fi
  done
}

cmd="${1:-}"
[ -n "$cmd" ] || { usage; exit 2; }
shift

case "$cmd" in
  fmt) run_fmt "$@" ;;
  clippy-workspace) run_clippy_workspace "$@" ;;
  clippy-core-db) run_clippy_core_db "$@" ;;
  check-bot-test) run_check_bot_test "$@" ;;
  rustdoc) run_rustdoc "$@" ;;
  lint) run_parallel_lanes 0 "$@" ;;
  all) run_parallel_lanes 1 "$@" ;;
  prepush) run_prepush "$@" ;;
  *) usage; exit 2 ;;
esac

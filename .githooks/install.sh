#!/usr/bin/env bash
set -euo pipefail

git_dir="$(git rev-parse --absolute-git-dir)"
common_dir="$(cd "$(git rev-parse --git-common-dir)" && pwd)"
chained="$git_dir/two-bot-chained-hooks"
upstream_marker="$chained/.upstream-hooks-path"

worktree_config_enabled() {
  [ "$(git config --file "$common_dir/config" --bool --get extensions.worktreeConfig 2>/dev/null || true)" = "true" ]
}

# Once the extension is on, the main checkout's own value already wins over the shared one.
move_to_main_config() {
  if ! worktree_config_enabled || ! git config --file "$common_dir/config.worktree" --get "$1" >/dev/null 2>&1; then
    git config --file "$common_dir/config.worktree" "$1" "$2"
  fi
}

# Every step can run again, so the next install finishes one that was killed here.
enable_worktree_config() {
  local common_cfg="$common_dir/config"

  local bare_val=""
  bare_val="$(git config --file "$common_cfg" --bool --get core.bare 2>/dev/null || true)"
  if [ "$bare_val" = "true" ]; then
    move_to_main_config core.bare true
  fi

  local worktree_val=""
  worktree_val="$(git config --file "$common_cfg" --get core.worktree 2>/dev/null || true)"
  if [ -n "$worktree_val" ]; then
    move_to_main_config core.worktree "$worktree_val"
  fi

  if ! worktree_config_enabled; then
    git config --file "$common_cfg" extensions.worktreeConfig true
  fi

  if [ "$bare_val" = "true" ]; then
    git config --file "$common_cfg" --unset-all core.bare
  fi
  if [ -n "$worktree_val" ]; then
    git config --file "$common_cfg" --unset-all core.worktree
  fi
}

# Git finds no work tree in a linked worktree while a killed install leaves core.bare shared.
if worktree_config_enabled; then
  enable_worktree_config
fi
root="$(git rev-parse --show-toplevel)"

current="$(git config --type=path --get core.hooksPath 2>/dev/null || true)"

if [ -z "$current" ]; then
  for entry in "$common_dir"/hooks/*; do
    if [ -f "$entry" ] && [ -x "$entry" ] && [[ "$entry" != *.sample ]]; then
      current="$common_dir/hooks"
      break
    fi
  done
fi

if [ -z "$current" ]; then
  if [ "$git_dir" != "$common_dir" ]; then
    enable_worktree_config
    git config --worktree core.hooksPath .githooks
  elif [ "$(git config --bool --get extensions.worktreeConfig 2>/dev/null || true)" = "true" ]; then
    git config --worktree core.hooksPath .githooks
  else
    git config core.hooksPath .githooks
  fi
  exit 0
fi

case "$current" in
  .githooks|"$root/.githooks")
    exit 0
    ;;
esac

if [[ "$current" != /* ]]; then
  current="$root/$current"
fi

while [ -f "$current/.upstream-hooks-path" ]; do
  next="$(cat "$current/.upstream-hooks-path")"
  if [ -z "$next" ] || [ "$next" = "$current" ]; then
    break
  fi
  current="$next"
  if [[ "$current" != /* ]]; then
    current="$root/$current"
  fi
done

# An older installer killed midway lost the upstream path, so start over from the shared setting.
if [ "$current" = "$chained" ]; then
  git config --worktree --unset-all core.hooksPath
  exec bash "${BASH_SOURCE[0]}"
fi

mkdir -p "$chained"
for existing in "$chained"/*; do
  [ -f "$existing" ] || [ -L "$existing" ] || continue
  rm -f -- "$existing"
done
# Renamed into place, because the next install finds the upstream hooks only through this file.
printf '%s\n' "$current" > "$chained/upstream-hooks-path.new"
mv -f -- "$chained/upstream-hooks-path.new" "$upstream_marker"

if [ -d "$current" ]; then
  for entry in "$current"/*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    name="$(basename "$entry")"
    case "$name" in
      pre-commit|pre-push|*.conf|*.previous|*.sample|tmp*) continue ;;
    esac
    if [ -x "$entry" ] && [ ! -d "$entry" ]; then
      target_q="$(printf '%q' "$entry")"
      cat > "$chained/$name" <<EOF
#!/usr/bin/env bash
set -euo pipefail
exec $target_q "\$@"
EOF
      chmod 0755 "$chained/$name"
    fi
  done
fi

cat > "$chained/pre-push" <<EOF
#!/usr/bin/env bash
set -euo pipefail
prev=$(printf '%q' "$current")
state="\$(mktemp -d)"
trap 'rm -rf -- "\$state"' EXIT
export TWO_BOT_PREPUSH_REMOTE="\${1:-}"
export TWO_BOT_PREPUSH_STAMP="\$state/stamp"
export TWO_BOT_PREPUSH_UPDATES="\$state/updates"
cat > "\$TWO_BOT_PREPUSH_UPDATES"
if [ -x "\$prev/pre-push" ]; then
  "\$prev/pre-push" "\$@" < "\$TWO_BOT_PREPUSH_UPDATES"
fi
root="\$(git rev-parse --show-toplevel)"
if [ -x "\$root/.githooks/pre-push" ]; then
  "\$root/.githooks/pre-push" "\$@" < "\$TWO_BOT_PREPUSH_UPDATES"
fi
EOF
chmod 0755 "$chained/pre-push"

cat > "$chained/pre-commit" <<EOF
#!/usr/bin/env bash
set -euo pipefail
prev=$(printf '%q' "$current")
if [ -x "\$prev/pre-commit" ]; then
  exec "\$prev/pre-commit" "\$@"
fi
root="\$(git rev-parse --show-toplevel)"
cd "\$root"
make -n staged-migrations >/dev/null 2>&1 || exit 0
exec make --no-print-directory staged-migrations
EOF
chmod 0755 "$chained/pre-commit"

enable_worktree_config
git config --worktree core.hooksPath "$chained"

#!/usr/bin/env bash
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
git_dir="$(git rev-parse --absolute-git-dir)"
chained="$git_dir/two-bot-chained-hooks"
upstream_marker="$chained/.upstream-hooks-path"

current="$(git config --type=path --get core.hooksPath 2>/dev/null || true)"

if [ -z "$current" ]; then
  if [ "$(git config --bool --get extensions.worktreeConfig 2>/dev/null || true)" = "true" ]; then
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

if [ "$current" = "$chained" ]; then
  exit 0
fi

mkdir -p "$chained"
printf '%s\n' "$current" > "$upstream_marker"

if [ -d "$current" ]; then
  for entry in "$current"/*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    name="$(basename "$entry")"
    case "$name" in
      pre-commit|pre-push|*.conf|*.previous|tmp*) continue ;;
    esac
    if [ -x "$entry" ] && [ ! -d "$entry" ]; then
      ln -sfn "$entry" "$chained/$name"
    fi
  done
fi

cat > "$chained/pre-push" <<EOF
#!/usr/bin/env bash
set -euo pipefail
prev=$(printf '%q' "$current")
updates="\$(mktemp)"
own_stamp=""
if [ -n "\${TWO_BOT_PREPUSH_STAMP:-}" ]; then
  stamp="\$TWO_BOT_PREPUSH_STAMP"
else
  own_stamp="\$(mktemp)"
  stamp="\$own_stamp"
fi
trap 'rm -f -- "\$updates" "\$own_stamp"' EXIT
cat > "\$updates"
if [ -x "\$prev/pre-push" ]; then
  TWO_BOT_PREPUSH_STAMP="\$stamp" TWO_BOT_PREPUSH_REMOTE="\${1:-}" "\$prev/pre-push" "\$@" < "\$updates"
fi
if [ ! -s "\$stamp" ]; then
  root="\$(git rev-parse --show-toplevel)"
  if [ -x "\$root/.githooks/pre-push" ]; then
    TWO_BOT_PREPUSH_STAMP="\$stamp" TWO_BOT_PREPUSH_REMOTE="\${1:-}" "\$root/.githooks/pre-push" "\$@" < "\$updates"
  fi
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

if [ "$(git config --bool --get extensions.worktreeConfig 2>/dev/null || true)" != "true" ]; then
  git config extensions.worktreeConfig true
fi
git config --worktree core.hooksPath "$chained"

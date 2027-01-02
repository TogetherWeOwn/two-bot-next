#!/usr/bin/env bash
# Refuses migration 0511 until the website's leaderboard gate answers on the public
# site. That gate reads this bot's database, so 0511 closes the older boards of both
# services in its one commit. Without the gate, older website versions would go on
# showing members who hid in Discord.
# Reads public headers only. See docs/runbook.md, "Leaderboard hides".
set -euo pipefail

site="https://togetherweown.com"
targets=(
  "/leaderboards/members"
  "/leaderboards/members/"
  "/leaderboards/members?scope=relative"
  "/leaderboards/members?board=sparks"
  "/leaderboards/members/__data.json"
  "/leaderboards/members/__data.json?scope=relative&x-sveltekit-invalidated=01"
  "/leaderboards/%6Dembers"
  "/%6Ceaderboards/members"
)

# An answer the gate withheld must also be a private 503. No answer may come from a cache.
gated() {
  local headers
  headers="$(curl --silent --show-error --max-time 10 --path-as-is \
    --output /dev/null --dump-header - "$site$1" | tr -d '\r' | tr '[:upper:]' '[:lower:]')" || return 1
  if grep -qE '^age:|^cf-cache-status: (hit|stale|revalidated|updating)' <<<"$headers"; then return 1; fi
  # "waiting": the gate read in this bot's database that 0511 has not run yet.
  if grep -qxE 'x-leaderboard-gate: (passed|waiting)' <<<"$headers"; then
    grep -qE '^cache-control:.*no-store' <<<"$headers"
    return
  fi
  grep -qx 'x-leaderboard-gate: withheld' <<<"$headers" &&
    grep -qE '^http/[0-9.]+ 503' <<<"$headers" &&
    grep -qx 'cache-control: private, no-store' <<<"$headers"
}

for target in "${targets[@]}"; do
  for attempt in 1 2 3; do
    if gated "$target"; then continue 2; fi
    if [ "$attempt" -lt 3 ]; then sleep 5; fi
  done
  echo "::error::The website's leaderboard gate does not answer $target. Run the website's deploy first. It attaches the gate, then stops until this migration is applied."
  exit 1
done
echo "The website's leaderboard gate answers every address."

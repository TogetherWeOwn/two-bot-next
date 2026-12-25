#!/usr/bin/env bash
# Compare runtime behavior of playingNow and both interactions.ts waitUntil paths
# on base and head trees (success parity, waitUntil liveness, error handling, log privacy).
# Usage: 03-runtime-compare.sh <head_tree> <base_tree> <out_dir>
set -euo pipefail

if [ "$#" -ne 3 ]; then
  echo "Usage: $0 <head_tree> <base_tree> <out_dir>" >&2
  exit 2
fi

HEAD_TREE="$(cd "$1" && pwd)"
BASE_TREE="$(cd "$2" && pwd)"
OUT_DIR="$3"
mkdir -p "$OUT_DIR"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=common.sh
source "${SCRIPT_DIR}/common.sh"

ensure_node22

run_scrubbed "${BASE_TREE}/wrangler" "${OUT_DIR}/03-runtime-base.json" \
  node --import ./test/cloudflare-loader.mjs "${SCRIPT_DIR}/03-runtime-check.mjs" "${BASE_TREE}/wrangler" base
BASE_RC=$LAST_RC
BASE_WALL=$LAST_WALL_S
printf '[03] base runtime rc=%d wall=%ss\n' "$BASE_RC" "$BASE_WALL"

run_scrubbed "${HEAD_TREE}/wrangler" "${OUT_DIR}/03-runtime-head.json" \
  node --import ./test/cloudflare-loader.mjs "${SCRIPT_DIR}/03-runtime-check.mjs" "${HEAD_TREE}/wrangler" head
HEAD_RC=$LAST_RC
HEAD_WALL=$LAST_WALL_S
printf '[03] head runtime rc=%d wall=%ss\n' "$HEAD_RC" "$HEAD_WALL"

if [ "$BASE_RC" -ne 0 ] || [ "$HEAD_RC" -ne 0 ]; then
  echo "Runtime harness exited non-zero: base=${BASE_RC} head=${HEAD_RC}" >&2
  exit 1
fi

python3 - "${OUT_DIR}/03-runtime-base.json" "${OUT_DIR}/03-runtime-head.json" "${OUT_DIR}/03-runtime-compare.log" <<'PY'
import json, sys
from pathlib import Path

base = json.loads(Path(sys.argv[1]).read_text())
head = json.loads(Path(sys.argv[2]).read_text())
out_lines = []

def check(name, cond, detail=""):
    status = "PASS" if cond else "FAIL"
    out_lines.append(f"{status}\t{name}\t{detail}")
    return cond

ok = True
# Success parity
for key in ("scrobbler_success", "interactions_lyrics_success", "interactions_synced_lyrics_success", "interactions_card_reply_success"):
    ok &= check(f"parity:{key}", base["cases"][key] == head["cases"][key], f"base==head:{base['cases'][key] == head['cases'][key]}")
    ok &= check(f"privacy:{key}", head["cases"][key]["leaks"] == [], f"leaks={head['cases'][key]['leaks']}")

# Liveness checks (waitUntil stays alive until delayed work settles)
for key in ("guild_waituntil_playing_now", "interactions_lyrics_success", "interactions_synced_lyrics_success", "interactions_card_reply_success"):
    c = head["cases"][key]
    alive = (c["settledImmediately"] is False) and (c["settledWhileBlocked"] is False) and (c["settledAfterRelease"] is True)
    ok &= check(f"liveness:{key}", alive, f"imm={c['settledImmediately']} blocked={c['settledWhileBlocked']} after={c['settledAfterRelease']}")

# Delivery failure distinction (both base and head log music_followup_failed, not music_followup_handler_failed)
for key, delivery in (("interactions_lyrics_delivery_failure", "lyrics_initial"), ("interactions_card_reply_delivery_failure", "card_reply")):
    b, h = base["cases"][key], head["cases"][key]
    expected_warn = json.dumps({"event": "music_followup_failed", "request_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV", "delivery": delivery, "outcome": "rpc_failure"}, separators=(",", ":"))
    cond = (
        h["unhandledCount"] == 0
        and expected_warn in h["warns"]
        and all("music_followup_handler_failed" not in w for w in h["warns"])
        and h["leaks"] == []
        and b["warns"] == h["warns"]
    )
    ok &= check(f"delivery_distinction:{key}", cond, f"head_warns={h['warns']}")

# Scrobbler rejection cases: base rejects unhandled, head resolves with music_scrobble_playing_now_failed and no leaks
for key in ("scrobbler_wake_reject", "scrobbler_state_sql_throw"):
    b, h = base["cases"][key], head["cases"][key]
    cond = (
        b["settled"][0]["status"] == "rejected"
        and b["unhandledCount"] >= 1
        and h["settled"][0]["status"] == "fulfilled"
        and h["unhandledCount"] == 0
        and h["warns"] == ["music_scrobble_playing_now_failed"]
        and h["leaks"] == []
        and h["sendsAfterRecovery"] >= 1
    )
    ok &= check(f"reject:{key}", cond, f"base_unhandled={b['unhandledCount']} head_unhandled={h['unhandledCount']} head_warns={h['warns']} sends={h['sendsAfterRecovery']}")

# GuildMusic.reportPlayback (guild.ts:335) alarm rejection
b, h = base["cases"]["guild_waituntil_playing_now"], head["cases"]["guild_waituntil_playing_now"]
cond = (
    b["settledReject"][0]["status"] == "rejected"
    and b["unhandledCount"] >= 1
    and h["settledReject"][0]["status"] == "fulfilled"
    and h["unhandledCount"] == 0
    and h["warns"] == ["music_scrobble_playing_now_failed"]
    and h["leaks"] == []
)
ok &= check("reject:guild_waituntil_playing_now", cond, f"base_unhandled={b['unhandledCount']} head_unhandled={h['unhandledCount']} head_warns={h['warns']}")

# Interactions handler exception cases: base rejects unhandled, head logs music_followup_handler_failed and no leaks
expected_err = {
    "interactions_lyrics_handler_error": ("lyrics_initial", "Error"),
    "interactions_lyrics_handler_non_error": ("lyrics_initial", "unknown"),
    "interactions_card_reply_handler_error": ("card_reply", "TypeError"),
    "interactions_card_reply_handler_non_error": ("card_reply", "unknown"),
}
for key, (delivery, err_name) in expected_err.items():
    b, h = base["cases"][key], head["cases"][key]
    expected_warn = json.dumps({"event": "music_followup_handler_failed", "request_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV", "delivery": delivery, "error": err_name}, separators=(",", ":"))
    cond = (
        b["settled"][0]["status"] == "rejected"
        and b["unhandledCount"] >= 1
        and h["settled"][0]["status"] == "fulfilled"
        and h["unhandledCount"] == 0
        and expected_warn in h["warns"]
        and all("music_followup_failed" not in w for w in h["warns"])
        and h["leaks"] == []
    )
    ok &= check(f"reject:{key}", cond, f"base_unhandled={b['unhandledCount']} head_unhandled={h['unhandledCount']} head_warns={h['warns']}")

Path(sys.argv[3]).write_text("\n".join(out_lines) + "\n", encoding="utf-8")
print("\n".join(out_lines))
raise SystemExit(0 if ok else 1)
PY

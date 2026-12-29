# TWO Bot help journey verification

This directory holds the verification map, synthetic fixture, and deterministic replay verifier for the ordinary member `/help` journey. The CI-run unit tests live in [tests/test_help_journey_replay.py](../../tests/test_help_journey_replay.py).

## Scope

This check covers one member journey:

1. An ordinary guild member (`permissions_bitmask: 0`) runs `/help` with no options.
2. The member follows one listed member command (`/rank`) advertised in the `/help` reply.

The replay accepts the three lines from [`rank_text`](../../crates/core/src/leveling.rs) with no embeds or extra lines. It checks the escaped display name, a position within the member count or `Unranked` with zero XP, and the XP breakdown against the level curve. A stored zero-XP row can still have a numeric rank. The optional Rooms Sparked line added by the Discord adapter falls outside this check.

The offline replay reads the hand-written fixture in [fixtures/member_help_journey.json](fixtures/member_help_journey.json). A change in the bot's real `/help` or `/rank` runtime output does not make this offline replay fail unless a caller passes a fresh Rust bundle with `--rust-payloads`, and that bundle (`help_embed_smoke_payloads`) covers `/help` embeds only, not `/rank`. The live member check in TWO Staging has not been run yet.

All other TWO Bot features remain uncovered by this check. The full uncovered list lives in [journey-map.json](journey-map.json).

## Reused staging artifacts

This verifier reuses the repository's existing staging smoke rules, command inventory, and brand assertions without changing them:

- Branded embed contract: [docs/staging-help-embed-smoke.md](../../docs/staging-help-embed-smoke.md), [scripts/staging_help_embed_smoke.py](../../scripts/staging_help_embed_smoke.py), and [crates/discord/src/help_embed_smoke.rs](../../crates/discord/src/help_embed_smoke.rs).
- Honest offline scope and guild fences: [docs/staging-slash-smoke.md](../../docs/staging-slash-smoke.md), [scripts/staging_smoke_run.py](../../scripts/staging_smoke_run.py), and [scripts/staging_automation_read_smoke.py](../../scripts/staging_automation_read_smoke.py).
- Published command inventory and permission gates: [crates/core/tests/smoke_surface_inventory.rs](../../crates/core/tests/smoke_surface_inventory.rs).

## User steps

### Offline replay

Run the deterministic replay verifier against the isolated synthetic fixture in [fixtures/member_help_journey.json](fixtures/member_help_journey.json):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 verification/help/replay.py
```

Run the full unit test suite in [tests/test_help_journey_replay.py](../../tests/test_help_journey_replay.py) (happy path, missing response, duplicate response, unavailable admin and unpublished commands, brand mismatch, forbidden output, and fence refusals):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests -p 'test_help_journey_replay.py' -v
```

CI runs this file automatically through `python3 scripts/ci/run_script_tests.py`.

To cross-check a freshly generated Rust payload bundle from `help_embed_smoke_payloads` (`/help` embeds only, not `/rank`), pass `--rust-payloads <path>`. To save a redacted receipt tied to the tested build SHA, pass `--evidence <path>`.

### Live private test-guild check

Discord creates slash-command interactions only for real users. Automated scripts must never use Discord user tokens, fabricate slash interactions, or post to the production guild (`326474832151838730`).

To complete the live portion in the private TWO Staging guild (`1545644954272137297`):

1. Confirm staging `/readyz` reports the exact 40-hex build SHA under test.
2. As an ordinary non-staff member in TWO Staging, run `/help`.
3. Confirm a single private branded reply appears with the Ember color (`#FF9C36`), the `Together We Own · Help` footer and Icon 1, and `/rank` listed without a staff permission note.
4. Run `/rank` as the same member and confirm a single private reply shows the member's level, rank, and XP.
5. Save only redacted evidence (build SHA, step verdicts, reply counts, durations, and `help_discovery_callback_accepted` log checks). Exclude raw tokens, credentials, real member IDs, and private guild logs.

## Evidence contract and exit codes

The replay verifier writes redacted JSON receipts under schema `two_bot_help_journey_replay.v1`. Every offline receipt sets `mock: true` and lists the live gaps under `unverified`.

- Exit `0` (`VERDICT PASS`): every step produced one usable reply, passed brand and permission checks, and contained no forbidden output.
- Exit `1` (`VERDICT FAIL`): a step had a missing reply, duplicate reply, empty reply, unavailable or unlisted command, brand mismatch, malformed or inconsistent rank result, or forbidden output.
- Exit `2` (`VERDICT REFUSED`): a fence or input check refused before verification ran (live guild ID, wrong application ID, malformed SHA, duplicate JSON keys, or non-offline mode claim).

## Undo

Remove this check from the reviewer procedure and revert the pull request that adds `verification/help/` and `tests/test_help_journey_replay.py`. No runtime code, database migration, workflow, or existing test changes when these files are removed.

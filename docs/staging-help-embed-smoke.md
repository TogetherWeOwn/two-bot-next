# Staging help embed smoke

This smoke checks Discord's branded embed readback after staging deploys or a manual dispatch.

Discord creates slash-command interactions only for real users, so this smoke
does not invoke `/help` and does not claim to prove gateway interaction
delivery. It proves the rendered-message half that offline builder tests
cannot: Discord returns the sanitized embeds’ branding, title, description and
ordered fields. It does not post buttons or verify callback behavior.

## Flow

1. CI builds `help_embed_smoke_payloads`, a Rust example in the discord crate.
   It sanitizes Help replies and emits the rendered embeds with their kit expectations.
2. `scripts/staging_help_embed_smoke.py` fences the run to the staging guild
   and to a dedicated test bot (TWO Voice Synthetic (staging)): the token
   must belong to a bot account that is none of the product applications and
   a member of exactly the staging guild. It verifies that the configured
   channel is a staging guild text channel, and posts each embed as an
   ordinary test-bot message. The staging product bot's token is never
   used; it stays out of GitHub by the recorded decision in
   [the slash smoke doc](staging-slash-smoke.md#why-it-is-not-a-github-workflow).
3. For each post, it reads `GET /channels/{channel_id}/messages/{message_id}`
   and asserts on that read-back—never the POST response—that:
   - the discovery footer says `Together We Own · Help · Page 1 of N`,
     where `N` is the page count; the detail footer says `Together We Own · Help`;
   - each embed matches its row’s kit colour, footer text and Icon 1 policy. The test bot authors every message.
   - the title, description and ordered fields match the sanitized payload
     after trimming outer whitespace.
4. It deletes each message, pass or fail, and writes evidence containing
   only row results, durations and message IDs. Before each post it records
   the channel's newest message ID as an anchor; if a post's outcome is
   lost (timeout, 5xx or an unreadable answer), it reconciles by deleting
   every newer test-bot message, so a committed-but-unseen post cannot be
   left behind by a later green run.

The payload deliberately uses the maximal command registry and a wide topic
detail, matching the Rust builder tests. It exercises pagination and overflow
rather than simulating staging's current registry size. The synthetic topic
embed uses the same renderer as the product `/help` topic reply. The Actions
payload artifact contains only synthetic fixture embeds, not staging messages.

## Rendered payload inventory

| Rows | Builder | Colour | Footer suffix | Icon |
| --- | --- | --- | --- | --- |
| `help`, `help_topic` | `DiscoveryPlan::first`, `help_detail_response` | Default | Help · Page 1 of N, Help | Icon 1 |
| `help_warn`, `help_error` | `HelpRecovery::response` (expired, cannot build) | Warn, Danger | Help | Icon 1 |
| `announcement`, `echo` | `announcement_embed` (ordinary and Echo titles) | Default, Echo | Announcements, Echo | Icon 1 |
| `rsvp_ok`, `rsvp_error` | `rsvp_reply_embed` (RSVP and attendance) | Ok, Danger | Events | None |
| `voice_ok`, `voice_warn`, `voice_error` | `ephemeral_reply_embed` (shared by Voice replies) | Ok, Warn, Danger | Voice | None |

Hermetic tests cover Help navigation, recovery and overflow, plus Voice outcomes and deferred completion.
Moderation remains text-only. The member runtime and audit tests cover severity labels and the unban exception.
Ephemeral visibility, event and room changes, and DM delivery require separate evidence.
CI checks Rust-generated payloads with the Python reader offline. Live sends pause 1.1 seconds between rows.

## Token source and updates

`crates/discord/src/brand.rs` maps `EmbedKind` onto generated Rust constants
from `TogetherWeOwn/two-design-kit` `v0.2.0`. The kit's
`dist/rust/brand_tokens.rs` is vendored byte-exact at
`crates/discord/src/brand_tokens.rs`; `BRAND_KIT_TAG` records the release.
The upstream generated header stays unchanged, with the tag recorded in the
enclosing module's documentation instead. `/help` uses `EmbedKind::Default`,
the kit ember action colour. Live, echo, ok, warn, danger and neutral kinds
share the same helper. `brand_footer_for` supplies the Help suffix and Icon 1.
Cloudflare Images serves the icon (see below).

The Rust drift test and `scripts/vendor_brand_tokens.py --check` recompute
the pinned digest offline. Python fixtures prove a hand-edited colour fails
without rewriting files or accessing the network. `--check-upstream` compares
the pinned upstream bytes without writing. The smoke payload gets its expected
colour from the same helper, and its Python fixtures check the generated
colour constants used by the rows, so renderer and smoke cannot drift silently.

To update (bump tag → re-vendor → drift green):

```sh
python3 scripts/vendor_brand_tokens.py --tag v0.3.0
python3 scripts/vendor_brand_tokens.py --check
python3 scripts/vendor_brand_tokens.py --check-upstream
cargo test -p two-bot-discord --lib brand
cargo test -p two-bot-discord --lib help_embed_smoke
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/ci -p 'test_vendor_brand_tokens.py'
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_staging_help_embed_smoke.py'
```

On the controller, use the [bounded Cargo wrapper](build-cache.md) for both
compiling commands. Update the tag in module documentation and this guide,
and update smoke fixture colours only when their kit tokens move. Record
the test results in the PR. Never hand-edit `brand_tokens.rs`.

## Icon delivery and rollback contract

`crates/discord/src/brand.rs` owns `BRAND_ICON_URL`:
`https://imagedelivery.net/cNVnKlHCCMxI9vqDkwBbUQ/two-icon1-dark512-4469ca165f03/public`.
This is the approved Icon 1 dark 512×512 PNG, already imported as image
`two-icon1-dark512-4469ca165f03`, served with the existing `public` variant.
No upload, new variant or credential is needed by the bot.

Help, announcement and Echo use this URL through `brand_footer_for` and omit the author icon.
Changing this constant does not synchronize the bot avatar.

Keep `assets/brand/two-icon-1-dark-512.png` unchanged (29,035 bytes; SHA-256
`ff0cd5863ed02b1f405bd3f1bf22b192ea7b9e6dc657792cb6df621f8fce438a`).
The rollback URL is
`https://raw.githubusercontent.com/TogetherWeOwn/two-bot-next/main/assets/brand/two-icon-1-dark-512.png`.
To roll delivery back, restore that URL in the constant and its exact-URL Rust
assertion and Python fixture, through the normal review and release gates.
Do not delete or re-import the Images copy as part of a code rollback.

Use the existing payload builder and smoke above to check the synthetic
round-trip on the changed SHA: all Icon 1 expectations and corresponding read-back footers
must contain the Images URL. Record that SHA and smoke run as synthetic evidence
only: the separate test bot posts these payloads, so a pass does not prove
that the deployed product bot adopted the Images URL.

For runtime Images adoption, record the exact deployed SHA and a separate
observation of the product bot using the Images URL in a branded help footer.
Until that observation exists, runtime adoption remains unproven; if it is
pending at merge, hand the evidence gap to rollout coordination explicitly.
Neither an offline fixture pass nor a historical run using the GitHub URL
proves Images adoption. The synthetic read-back proves the URL field, not a
visual render or image fetch by Discord.

### Product bot callback evidence

Filter the product bot's JSON logs to `msg=help_discovery_callback_accepted`
and the full `build_sha` confirmed as serving by `/readyz`. One event counts
one confirmed discovery page. `callback_kind=slash` identifies `/help` with
no command selector. `callback_kind=component` identifies page navigation.
The event records `brand_kit`, `footer_approved` and `icon_approved` from the
sanitized outbound embed and `ack_us` from gateway receipt to callback
confirmation. The existing callback is the only Discord request. The receipt
contains no member or interaction IDs, tokens, cursor values or embed text.

Use a window with genuine product-bot invocations and a nonzero count of
successful discovery replies. Account for each sampled success with one event
from the serving SHA. Both approval fields must be true on every event. Compute
the nearest-rank p95 of `ack_us` for the slash sample and compare it with
150,000 µs. A missing event, false approval or empty sample leaves the launch
check open. Topic replies, recovery replies and unconfirmed sends produce no
receipt. The event proves Discord accepted the outbound callback. The Discord
client's display and icon fetch remain separate observations.

## CI gate and provisioning

`.github/workflows/help-embed-synthetic.yml` runs only from `main`, by manual
dispatch or as the `help-embed-synthetic` job called by `deploy-staging` after
the deploy. Failed assertions fail that staging run and prevent
`certify-promotion` from certifying it.

Before consumption, a separate main-only `staging-window` job in the existing
`staging` environment checks the [finite-use grant and exact readiness](staging-rollout-gate.md#full-window-workflow-and-recovery-semantics).
The smoke job needs that job and keeps only its test-bot credential. A called run
uses the deploy's exact SHA/deployment/expiry under a disjoint nested group and
never acquires or releases the parent's grant. A standalone run owns the canonical
workflow lock, acquires at most 45 minutes, and releases after smoke success or
failure. Start/assert and cleanup receipts are retained for 14 days. Re-run all
jobs, not only failed jobs; the latter changes the attempt and fails binding.
This source wiring is not activation: the linked inventory, rollback and
live-acceptance holds still apply.

No new credential is created or copied for this smoke. Only an operator or
staging guild admin may place the bindings; agents must never receive, copy
or print any token value:

- GitHub environment: the existing `voice-synthetic`; no new environment
- Environment secret: the existing `TWO_VOICE_SYNTHETIC_BOT_TOKEN` (the
  dedicated test bot's token, already placed for the voice synthetic); no
  new secret
- A dedicated staging text channel named `help-embed-smoke` where the test
  bot has a channel overwrite granting View Channel, Send Messages, Embed
  Links and Read Message History; deleting its own messages needs no Manage
  Messages permission. Nobody creates this channel by hand: the staging
  product bot reconciles it at boot (see below), so the channel always
  exists before the smoke runs
- Repository variable: `DISCORD_STAGING_HELP_SMOKE_CHANNEL_ID`, naming that
  channel
- Repository variable: `HELP_EMBED_SYNTHETIC_REQUIRED=true`, set only after
  the channel variable above

## Boot reconcile (staging only)

At boot, after the command-registry sync, the staging bot finds or creates
the `help-embed-smoke` text channel in the TWO Staging guild and ensures a
member overwrite for the staging test bot with exactly View Channel, Send
Messages, Embed Links and Read Message History. The reconcile runs only
when `TWO_DEPLOY_ENV` is exactly `staging` and the configured guild is the
staging guild; every other combination returns quietly, so production can
never create this channel. It uses the token the process already holds,
never touches the database, and never blocks or fails boot: every error is
logged and startup continues.

The test-bot user ids come from the existing staging setting
`TWO_TEMP_VOICE_SYNTHETIC_HUMAN_IDS`; only listed ids whose guild member
is a bot get the overwrite. If the setting is unset, empty, or holds no
staging-guild bot member, the reconcile logs an error naming the setting
and skips the overwrite while still reporting the channel.

On every successful staging reconciliation the reconcile emits one
structured info line with the channel id and the outcome (`created`,
`already_present` or `overwrite_ensured`). A failed or timed-out pass logs
an error instead. A channel id is a public snowflake and safe to log. If
database initialization fails, boot drains the in-flight pass within a
bounded budget before exiting; the next healthy boot retries it.
The operator reads that id from the staging boot log and places it in
`DISCORD_STAGING_HELP_SMOKE_CHANNEL_ID`, then sets
`HELP_EMBED_SYNTHETIC_REQUIRED=true`.

Until provisioning is complete and the required variable is `true`, missing
bindings produce a notice and a green run. The workflow decides this in a
binding-gate step before any toolchain or payload step runs, so an
unconfigured optional smoke cannot fail on a build problem and block
promotion; the gate sees only whether the token secret is set, never its
value. Once it is `true`, a missing binding fails closed. The token is passed to the called workflow by secret
name, held only in the smoke step's environment and then only in the Python
process environment. It is never a command-line argument, never written to
evidence and never included in error output.

To run it by hand after provisioning, dispatch **help-embed-synthetic** from
`main`. For a local offline check, run the Python fixtures; they use a fake
Discord transport and make no network calls:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_staging_help_embed_smoke.py' -v
```

On the persistent controller, verify the Rust payload contract through the
bounded Cargo wrapper:

```sh
python3 scripts/cargo_cache.py run -- test -p two-bot-discord --lib help_embed_smoke
python3 scripts/cargo_cache.py run -- run -p two-bot-discord --example help_embed_smoke_payloads
```

## Reading a result

- Exit `0` / `VERDICT PASS`: all read-backs matched and all test messages
  were deleted.
- Exit `1` / `VERDICT FAIL`: identity, channel, post, read-back or brand
  failed. Later embed rows still run after successful cleanup.
- Exit `2` / `REFUSED`: a fence stopped the run before any post, for example
  the wrong guild, a missing or malformed token, a missing channel, an
  invalid snowflake or an invalid or already-unbranded payload file.
- Exit `3` / `VERDICT FAIL`: a cleanup delete failed, or a post whose
  outcome was lost could not be reconciled, and a posted message may
  remain in the dedicated test channel. The workflow fails at once on
  this status instead of retrying, so a later clean attempt cannot read
  green over the leftover. A lost post that reconciliation removes (or
  proves absent) stays a retryable exit `1`. Failed cleanup stops further posts.

A brand mismatch in the generated payload fails before posting. A mismatch
only on the read-back means Discord did not serve the posted brand fields as
sent. A cleanup failure leaves the identified message in the dedicated test
channel and fails the row so the leftover is visible rather than silent.

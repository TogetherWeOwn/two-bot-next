# Music voice-node spike (P0): external Lavalink node on a Cloudflare Container vs a small VPS

Status: spike in progress, staging guild only, never production. This document
is the spike report: research, architecture, experiment protocol and the
Container-vs-VPS decision record. Numbers land here after the staging run.

## Why an external node

The bot never joins voice today: no voice gateway, no UDP, no Opus
(`docs/adr/0001-discord-framework.md`). Two facts force the shape of any music
work:

- DAVE end-to-end voice encryption is mandatory since 2026-03-02. A voice
  connection without it is closed with code 4017.
- Lavalink 4.2.x ships Discord's official libdave (4.2.0 first, 4.2.2 current
  for this spike). Songbird 0.6 has an open send-stall issue and no DAVE
  story, so in-process Rust audio is out.

So music means a separate voice node speaking DAVE, driven by the bot over
Lavalink's REST/WS API. The node never holds the bot token: the gateway
forwards the per-guild voice handshake (token, endpoint, sessionId,
channelId) and the node uses only that. Track URLs stay short-lived signed
links, and only the `http` source is enabled on the node.

## The one unknown: outbound UDP from a Cloudflare Container

Bandwidth is not the blocker. Opus runs about 0.07 GB per stream-hour, so 10
streams 24/7 is about 500 GB/mo, inside the included 1 TB.

The unknown is whether a Cloudflare Container can send sustained outbound UDP
to Discord voice servers. What the platform docs say today:

- Outbound handlers (`outbound`, `outboundByHost`) intercept HTTP/HTTPS on
  ports 80/443 only. Traffic on other ports is never routed through them.
- With `enableInternet = false` that non-HTTP traffic is denied and only
  ports 80/443 are available. With `enableInternet = true`, other ports
  bypass the host filters — but no doc states that UDP egress works, and no
  example runs voice/RTP from a Container.
- Inbound TCP via Spectrum exists (August 2026); inbound UDP is a different
  feature and not what the node needs (the node dials out).

The spike answers this empirically: run the Lavalink 4.2.2 image as a second
staging Container (`basic`: 1/4 vCPU, 1 GiB, 4 GB disk — the JVM will not fit
`lite` headroom) with internet enabled, drive it from the staging bot, and
listen. If UDP egress fails, the fallback is a small VPS (OVH VPS-1 Vint
Hill, about $5.35/mo, unlimited traffic — buying it needs an owner OK).

Image note: Lavalink documents a glibc floor of 2.35 for DAVE. The musl
(alpine) image variant cannot initialise libdave and fails with 4017 at
position 0. The spike uses the glibc image only.

## Architecture (staging)

```text
staging bot (TwoBotContainer, lite)
  |  gateway: VOICE_STATE_UPDATE (self: sessionId, channelId)
  |           VOICE_SERVER_UPDATE (token, endpoint)
  v
forwarder (TWO_MUSIC=1, staging GUILD_ID fence)
  |  PATCH /v4/sessions/{id}/players/{guild}
  |  {"voice": {token, endpoint, sessionId, channelId}}
  v
Lavalink 4.2.2 (second Container, basic, glibc image, http source only)
  |  DAVE voice (UDP out to Discord)
  v
staging voice channel
```

Placement and secrecy rules:

- The node is never public: no public route reaches it. The bot talks to it
  over the Durable Object binding / `outboundByHost`, and the node's
  password travels as a Worker secret on its own explicit
  `containerEnvVars` line, never through the flag allowlist.
- The client is lavalink-rs 0.15 or a small REST/WS client — whichever the
  spike validates first. Either way the v4 REST shape above is the contract.
  `crates/core/src/music_voice.rs` (pure, unit-tested) builds its JSON body
  today. No code builds the PATCH path; that is left to the client.
- Staging-only follows the `TWO_VOICE` precedent: `TWO_MUSIC=1` in
  `[env.staging.vars]` only, forwarded via `FORWARDED_FLAGS`, refused
  top-level and in production by `wrangler/scripts/check-env-bindings.py`. Rollback
  is delete-the-line plus redeploy. Every forward additionally checks the
  dispatch guild against the configured staging `GUILD_ID`
  (`music_voice::is_staging_guild`).

## What this slice lands

- `MusicGates`: exact-`"1"` `TWO_MUSIC` gate (mirrors `VoiceGates`).
- `VoicePairing`: per-guild pairing cache. Server and state halves arrive on
  separate dispatches in either order; a bot-leave (`None` channel) drops
  the guild entry; a server refresh replaces the endpoint. A new session id
  starts a new generation and drops the stale server half, unless a server
  half arrived after the pair completed (server-first rejoin, kept): a
  region move followed by an external move therefore transiently re-pairs
  the region half until the new session's own server half lands and heals
  it. `reset` before each `UpdateVoiceState` send keeps our own rejoins
  exact in either order. The voice token rides `Secret<String>`, redacted
  under `Debug`.
- `PlayerVoiceUpdate::voice_body`: the exact v4 JSON body, snowflakes as
  strings.
- The exact v4 PATCH path, `/v4/sessions/{id}/players/{guild}`. `{id}` is the
  Lavalink session, not the Discord voice `sessionId` in the body. This slice
  first landed a builder for it, `PlayerVoiceUpdate::player_path`. No program
  ever called it, so it was removed later. The client has to build the path.
- `is_staging_guild`: the never-forward-outside-staging fence.
- `TWO_MUSIC` in `FORWARDED_FLAGS` so the Worker passes the gate through.
  No staging var is committed yet: the Operator enables it when the node
  is up.

Gateway capture (dry-run, staging only) wraps the voice sink
(`crates/bot/src/music_capture.rs`): `VoiceServerUpdate` plus self
`VoiceStateUpdate` (resolved from the cache identity) feed `VoicePairing`
behind `TWO_MUSIC=1` and the staging fence. Each distinct completed
handshake logs one structured line (guild, channel, `has_token` — never
token/endpoint values) and is dropped; a self leave with a live pairing
logs the clear. Redelivered identical halves (mute toggles, duplicate
dispatches) do not re-log; a changed half logs again as a new handshake.
A gateway disconnect silently drops pending/complete pairing and dedup state,
so both fresh halves are required after reconnect, in either arrival order.
No HTTP, no PATCH, no gateway send in the capture slice.

Still to come (follow-up cards): the REST/WS client, the
`UpdateVoiceState` send path (the bot never issues gateway voice commands
today), the second Container / DO binding / JVM image wiring, and the MVP
command surface (`/play`, `/queue`, `/skip`, `/stop`, `/nowplaying`,
auto-leave, metrics).

## Experiment protocol

This is the music-node placement experiment, not a second B4 voice executor or
an authorization to run. Current qualification timing is evidence-bounded:
retain ≥49/50 audible joins, no4017, both rekeys and actual sustained playback
in the exact-SHA music-placement run log. Two hours is the maximum
investigation, not a minimum endurance wait or proof by elapsed time. Before an
authorized attempt, record its UTC start, deadline and cleanup within the
separate grant; no grant means no start. Exit as soon as all actual receipts and
prescribed coverage are complete. Missing evidence at the maximum is NEEDS
WORK: stop safely, clean up and route the gap, never pass or renew by timeout.

Historical protocol provenance: the original step 3 was “2 hours continuous
playback, no dropouts”, with a “2 h with no dropouts” pass checkbox. Those fixed
waits are superseded by the current receipt-based exit below, not an additional
qualification gate. No measured run is claimed by this correction.

When separately authorized, run from the staging bot against the staging guild,
driven by a human with ears. Every music step records its evidence in the
music-placement run log linked below, for the Container-versus-VPS decision.
That log is not the dedicated temporary-voice acceptance receipt. B4 consumes
the existing exact-SHA dedicated voice evidence table and verdict named by the
canonical checklist, with row/scenario IDs and UTC windows:

- s3-14 and s3-15: channel-change
  audit, leave→join ordering and XP hook, mute-only no-transition, and
  restart/session-reset evidence with no outage-inflated duration or XP.
- s12-01: creator-room,
  control-panel, `/voice` subcommand and leave/sweep evidence.

Attach those existing dedicated receipts; do not repeat their live exercises.
Missing or failing dedicated evidence leaves the applicable rows NEEDS WORK,
even if music placement passes. These pointers appoint no executor and grant
no restart, traffic or other exercise authority.

1. Join reliability: 50 joins, expect at least 49 audible (98%), zero 4017.
2. DAVE rekey: record both join and leave rekeys with 2 humans mid-track;
   playback stays audible across both key changes.
3. Playback: record actual sustained playback with no dropouts, including UTC
   bounds and duration. Complete the receipt within the 2h maximum investigation;
   neither a short join probe nor elapsed time alone proves sustained playback.
4. Footprint: retain a timestamped series of node CPU, RSS and bytes-out samples
   throughout actual playback, including entry, completion and each hourly point
   due while open. Record sampling cadence, gaps, actual duration and measured
   GB/hour; report statistics only for the observed samples, not as proof that
   unsampled peaks were absent. Entry and completion alone are insufficient,
   including for a run shorter than one hour: missing playback-series evidence
   stays NEEDS WORK under the existing attempt maximum and cleanup rule.

Pass criteria (all must hold):

- [ ] no 4017 errors
- [ ] at least 98% of 50 joins audible
- [ ] still audible across both join and leave rekeys with 2 humans mid-track
- [ ] actual sustained playback without dropouts documented with UTC bounds and duration
- [ ] CPU, RSS and measured GB per hour recorded with actual observation bounds

## Decision record: Container vs VPS

| | Cloudflare Container (`basic`) | Small VPS (OVH VPS-1) |
|---|---|---|
| Unit cost | about $6.9/mo (ADR 0001 sizing) | about $5.35/mo, unlimited traffic |
| UDP egress | UNKNOWN — this spike proves it | assumed yes — probe before buying |
| Deploy provenance | staging receipt covers Worker + digest | split: outside the Worker deploy |
| Logs/metrics | needs a Worker mirror (Container stdout is not in Workers Logs) | node-local, needs its own scrape |
| Purchase gate | none (existing account) | owner OK via the host |

Recommendation: Container if the protocol passes fully; VPS if UDP egress
fails or the footprint does not fit `basic`. The numbers below decide.

### Measured numbers (pending the staging run)

| Metric | Container run | VPS run (if needed) |
|---|---|---|
| 4017 count | — | — |
| Audible joins / 50 | — | — |
| Rekey audible | — | — |
| Sustained-playback UTC bounds / duration / dropouts | — | — |
| CPU (avg/p95) | — | — |
| RSS (avg/max) | — | — |
| GB/hour out | — | — |

Run log: link the staging run record here when the Operator card completes.

## Phase 4c qualification run (send-only worker)

`deploy-music-staging.yml` runs the transport half of the Phase 4c gate on `two-
music-staging` only, with `joins` (1 to 50) and a TWO Staging voice
`channel_id`. Production serves one identity, S1, so a one-room run never reads
S1's token: staging's identity 1 plays as S2 and S3 listens. It refuses unless
Cloudflare shows `two-music-production` absent or serving `MUSIC_POOL_SIZE` 1 or less
and `main` commits no more than 1 (`music-deploy.py qualify --production-holds 1`), or when
[its Discord apps](production-deploy.md#when-staging-refuses-to-start-a-player) are unknown or shared; the
shared `deploy-music` queue keeps a production upload from landing mid-run. The
saturation rehearsal plays as S1, so it still requires production never
uploaded. It uploads staging armed (pool 1, a per-run `MUSIC_SMOKE_AUTH` and workers.dev on).
DAVE keys a group only once a second member is in the call, so a player alone never
sends audio. The run first seats S3 in the channel as a silent DAVE listener (the same
worker image with `MUSIC_ROLE=listen`, run on the Actions runner; S3 never reaches
Cloudflare). It then sends one keyed
`POST /smoke` per join (lease, launch, epoch-checked `/receipt`, confirmed stop,
release). Each launch gives Cloudflare's allocator up to 45 seconds for SDK
startup polling within the same lease. Receipt polling gets up to 125 seconds
to leave room for stop and release in the 180-second request. The workflow
stops the listener and applies `scripts/ci/music_gate.py`: every join
recorded, every stop confirmed, zero player inbound media, and zero 4017 closes
on both sides. At least 98 % of joins must both send media and match one of the
listener's observations by the player's Discord-assigned SSRC. Repeated or
unmatched SSRCs make the evidence inconclusive. The run summary omits SSRCs.
A join that fails after connecting has no counters, so the gate fails.
It always re-uploads disarmed from the committed config (pool 0, key replaced,
tokens overwritten, workers.dev off) and verifies pool 0; `joins` 0 runs only
that disarm. Listener ingress proves delivery to a member, not audibility;
audibility, rekeys and sustained playback still need a person in the channel.

### Send cadence

The player counts its own Opus sends (`crates/music-worker/src/cadence.rs`) in the
`music_cadence` log event (`cadence` is a JSON string, every 30 s while playing and
when a voice session ends) and in the receipt's `cadence`, which the gate copies into
the run summary as numbers only. Dropouts show as `frames_sent` below `frames_expected`,
`gap` (send to send, ms), `late_sends`, `underruns` (the output channel ran dry
unpaused), `idle_ticks` (ticks with nothing to send) and `clock_resets` (a tick over 100 ms late; the first tick after a join or resume counts). `ingress_rtcp` counts the player's unrecognised inbound datagrams after IP discovery that are RTCP-shaped, and `ingress_first`, `ingress_type` and `ingress_len` hold the first byte, RTCP type and length of the last one (the length stops at the 75-byte receive buffer, so 75 means 75 or more). `dave_hold_max_us` is the longest audio hold for a DAVE key transition (acknowledged to executed), and `dave_refused_at` is the index of the last check that ended the voice session as `Dave` (`SITES` in `e2ee.rs`; the same name is logged as `music dave refused`). Causes: `lag` (a 5 ms sleep's lateness on the voice runtime) and `cpu`
(cgroup throttling, process CPU, VM steal). A pause, seek, skip or new track resets the gap clock, so only unplanned silence counts.
`soak_seconds` (1 to 900 with `joins` 1, default 0) loops the fixture in real time
through the production encode path (decoded and Opus-encoded live, the decoder seeking
to the start instead of reopening), so the container carries a track's CPU load.
The clock starts at the first frame the voice loop pulls. `MusicBot` passes it as
`MUSIC_SOAK_SECONDS`, widens the receipt wait to match, and renews its activity timer
every minute meanwhile: the player sends no heartbeats, so the SDK would stop the
container after `sleepAfter` (5 minutes). With a soak, the gate fails the run unless
the sender shows no gap above 40 ms, a p99 gap bucket of 25 ms or less, no underrun and
at least 99 % of the soak's frames (`soak_seconds` x 50) sent and of `frames_expected`.
The listener counts the arrival gaps of the player's datagrams (monotonic time at
receipt, nothing decrypted) in the same buckets and prints them in its result line as
`arrival`. Its network is noisy, so it fails the run only on a gap above 250 ms, 0.5 %
or more of gaps above 100 ms, or fewer than 98 % of the sent frames heard; its p99 and
max are reported, not gated. Every number is in the run summary for a before and after table.

## Phase 12 saturation rehearsal

Dispatch the same workflow with `joins` set to `1`, the first fixture room in
`channel_id`, and three more TWO Staging voice channel IDs, comma-separated,
in `saturation_channels`. The run seats its own listeners: Reserved01 in the first
room and S3 in the second. Both stay on the Actions runner, and their tokens never
reach Cloudflare. Before the upload it refuses unless the two players and two
listeners are four different bots and S3 is out of voice. The armed upload uses
pool 3 with S1 and S2 as the first two players. Slot 3 gets a disarmed token: it
takes a lease and never plays.

The keyed smoke (`POST /smoke?receive=2`) launches the players in room order, so
slot 1 plays in the first room and slot 2 in the second, then requests both
playback receipts together. While those requests are open, it checks that the
allocator refuses a fourth room and reports all three occupied rooms. After
confirming the first player's exit, it checks that the fourth room gets the same
identity at a higher epoch. The gate passes only if both players sent Opus frames
and each listener counted media from its own room's player, matched by SSRC, with
zero 4017 closes and no player media ingress. The third and fourth rooms have no
listener: they prove capacity and slot reuse, not playback. The workflow overwrites
all three tokens and verifies pool 0 after the attempt, including on failure.

## TWO Music control path (Phase 5a)

`/music play` sends a signed recording MBID and the caller's guild, channel
and member IDs to `POST /internal/session/play`. The guild object validates
the recording and its duration with the music service before it leases a player. Only
the recording MBID goes to the music service. The player checks the caller's current
Discord voice channel after any cold start. It receives the requester ID for
the in-memory queue cap and refuses commands past their signed deadline.
Pause, resume, skip, stop, seek, previous, now playing and queue use the same voice and epoch
checks over `POST /internal/session/control`. They never start a player. Queue
pages contain up to five upcoming songs. The music service receives only the recording
MBIDs for that page or the current song.

`/music play-next` shares the ten-track member cap, including the playing track,
and goes ahead of every upcoming track. Before enabling the new commands, drain
older players. Remove and move use one-based positions when the edit is applied.
`/music queue` and the card's queue view show those positions, which count only
the waiting songs. The queue view marks the playing song "Now playing" instead.
The number on the player card is the session's song count, not a queue position.
Shuffle and loop use the same lease checks. Queue repeat cycles requested tracks.
A repeating autoplay track yields to pending requests when it finishes.
Seek jumps to an offset in the current song. An offset beyond the audio ends
that song normally. Previous returns to the last song in playback history and
puts the interrupted song next from its beginning.

Signed and private, and dark unless `TWO_MUSIC_ENABLED` is exactly `"1"`;
`wrangler.toml` may commit only `"0"` (`wrangler/scripts/check-env-bindings.py`).

- **two-bot to music:** the container calls `http://music.internal/internal/...`.
  two-bot's `outboundByHost` handler, registered only while enabled so a dark
  container starts exactly as before, forwards it over the `MUSIC_CONTROL`
  service binding to two-music's `MusicControl` entrypoint.
- **music to two-bot:** `http://two-bot.internal/internal/music/...` goes over
  the music Worker's `TWO_BOT` binding to two-bot's `MusicCallback`
  entrypoint, the fenced `TwoBotContainer` route and the Rust receiver.
  One deadline, stamped at the entrypoint, covers admission and forwarding.
  Callbacks never start the container. The Phase 9a.2 Rust receiver serves
  `POST /internal/music/channel-members` for the configured guild. It returns
  only non-bot IDs from a complete, connected voice cache and marks the response
  `no-store`. The lease-bound `/autoplay/candidates` hop reads the enabled
  guild switch revision and verifies each member's current voice state before
  calling `POST /internal/music/favorites-for` with the guild and `user_ids`.
  The response carries up to 350 `favorites` with user ID, recording MBID and
  `candidate_version`. Split oversized batches and skip any member whose list
  still overflows. A lookup caps total results at 4,096 and drops the pick
  if it cannot complete within eight seconds. The music flag and shared
  control key gate the relay.
- `POST /internal/music/favorite` takes `guild_id`, `user_id`,
  `recording_mbid`, the Discord `interaction_id` and `action` (`add` or
  `remove`). Send the identifiers as strings and the MBID in lowercase.
  The caller checks the clicker's current voice state before sending it.
  Writes check current membership, pending deletion and the erasure cutoff
  in the same transaction. The response is 204 on success, including repeat
  adds or removes, and 409 when the membership or erasure fence refuses it.
  After a failed or timed-out request, let the member initiate a new action.
  A retry with a fresh nonce can overwrite a newer action for the same favorite.
- `POST /internal/music/humans-present` takes `guild_id` and `channel_id`
  and returns a `presence` of `occupied`, `empty` or `unverifiable` without
  member IDs. A bot-only channel is empty. A disconnected gateway gives an
  unverifiable answer. An uninterrupted replay can restore a valid snapshot
  after reconnect. A known dispatch gap invalidates both occupancy and roster
  reads until a new full guild snapshot is applied. The gap increments
  `two_bot_gateway_missed_events_total`. Phase 11a.1 connects the channel-empty
  hint and periodic reconciliation to playback.
- `POST /internal/music/command` takes `guild_id` and returns the `/music`
  command's ID as `{"music": "<id>"}`, or 404 until the gateway has published
  it. A player launch asks once and passes the ID as `MUSIC_COMMAND_ID`, so the
  idle card can mention `</music play:ID>`; without it the card keeps plain text.
- `POST /internal/music/confirm` takes the guild, user, recording, candidate
  version and an `attempt_id` equal to the signing nonce. Under the music
  member-write and erasure locks it sends the same body in a signed
  `POST /internal/autoplay/reserve`. The session actor must validate the live
  attempt and echo its ID as a JSON string after reserving the queue turn.
  Confirmation returns the attempt ID and current `show_name` after commit.
  GuildMusic admits the lease and switch revision before the final voice check.
  The private response includes a display name only when confirmation opts in
  and Discord provides one. A definite member refusal lets the same pick try
  another candidate. An uncertain confirmation keeps its fence until expiry.
  When playback drains the queue, the actor captures its empty revision and
  runs one pick for that revision. It shuffles across members, excludes the
  last 50 recordings and tries up to four candidates. An intervening request
  wins the queue turn. With no confirmed pick the idle card prompts listeners
  to queue a track, and the session retains its five-minute idle limit.
- Member-typed search text travels only in the signed body of
  `POST /internal/search` (`{"q": "...", "expires_at_ms": ...}`, at most 160
  characters). No control
  route takes a query string: the two-bot relay refuses any URL with `?`
  before forwarding, and the music Worker never routes one. Callers must keep
  member text in the body, because Workers invocation logs record the URL a
  caller sends even when it is refused.
- Every search carries `"expires_at_ms"` (Unix milliseconds, at most 10 s
  ahead) in the same signed body; one without it gets 400. The bot sets it
  to its own wait: autocomplete's share of Discord's window, at most 1 s, or
  the 2 s command search timeout. The Catalogue refuses the search with 408
  just before ranking once that time has passed, so a search queued behind
  the Durable Object's input gate after its caller gave up costs no ranking.
  The expiry is the first refused millisecond. Both clocks are the host's: a
  bot clock behind the Worker's by more than the wait fails the search closed,
  and an expiry more than 10 s past the Worker's clock gets 400 (#3027).
- A search is live: the Catalogue asks NNTune's `GET /v1/search?type=track`
  and returns each row with `available`. A song NNTune lacks is offered as a
  "Request:" autocomplete choice whose value is `request:<recording ID>`.
  Choosing it sends `POST /internal/request` (`{"mbid": "...",
  "expires_at_ms": ...}`) to the Catalogue, which creates the request in
  NNTune and answers 200 with `outcome`, `title` and `artist`, or the bare
  status 402 (limit reached), 403 (not allowed), 409 (already available or not
  found) or 502. Only an NNTune outage (5xx, 429, unreachable) falls back to
  the local index, whose rows are all playable. Requests count against the bot
  key's plan, not the member's. Free-text play skips songs NNTune lacks.
- `/music 247`, `/music autoplay` and `/music accent` require Manage Server or
  Administrator and work outside voice. They send `POST /internal/settings/v2`
  with `guild_id` and one setting. `GuildMusic` verifies the signed change,
  rejects another guild or an invalid shape with 400, and returns the saved
  preferences without storing the actor. During a rolling deploy, the legacy
  settings endpoint still accepts a boolean autoplay switch and maps it to
  Community Radio or Off.
- The card's Settings gear opens a private panel answered by the Music Worker
  itself. Members can open it; toggling 24/7, Auto Pause or Small Album Art
  Size needs the same Manage Server or Administrator bit, read from the signed
  interaction. Small Album Art Size exists only here: two-bot's signed route
  refuses it and its replies omit it, because two-bot rejects unknown fields.
  The paused card's 24/7 button turns 24/7 on for staff. As in Euphony,
  turning Auto Pause on also turns 24/7 on. Any change except autoplay asks
  live players to re-read the settings at once; the 30-second heartbeat and
  room check still catch a missed request.
- Neither Worker serves these routes publicly. Each hop forwards only
  `GET`/`POST` under `/internal/`, the exact target, `content-type`, the
  `x-music-*` headers and at most 64 KiB each way; failures are bare 503s.
- **Envelope** (`crates/music-core/src/control.rs`): HMAC-SHA256 with the
  32-byte `MUSIC_CONTROL_HMAC` over direction, method, exact target, body
  SHA-256, timestamp and nonce. Receivers allow 60 s of skew and claim each
  nonce once for 120 s in Durable Object SQLite (`claimNonce`).
- **Config:** `MUSIC_CONTROL_HMAC` is an optional Worker secret on both sides.
  Both routes stay dark unless it is 64 lowercase hex alongside the flag
  and, on two-bot, the `MUSIC_CONTROL` binding.
  two-bot passes it to its container only then, at container start: enabling
  or rotating it takes effect after the next container restart.
  `wrangler/music.wrangler.toml` binds `TWO_BOT` to `two-bot-next-staging`
  and, in production, `two-bot-next-production` (docs/production-deploy.md,
  "TWO Music").
  two-bot's reverse binding lands once `two-music-staging` exists, because
  Cloudflare refuses a binding to a missing Worker; until then the handler
  answers 503.

### Application emojis (Phase 8.3)

The card's buttons and menus use Euphony's icon set as Discord
application emojis, one inventory per application, keyed by icon name (`Play`,
`Pause`, `SkipNext`, `NowPlaying` and so on). Keep each inventory with the
application ID as staging identities are renamed for production. When an icon
is added, run this once per identity with its bot token injected as
`MUSIC_DISCORD_BOT_TOKEN`.

```sh
python3 scripts/provision_music_emojis.py "$application_id" --apply assets/music-emojis
```

The [icons](../assets/music-emojis/) are static 128 × 128 PNGs. The Euphony
brand icon and every other piece of Euphony branding stay out. The tool checks
the token's application, creates only missing icons and verifies the resulting
inventory before printing `{application_id: {name: id}}` as JSON. Run one instance at a
time for each application. If Discord refuses an upload, fix the cause and rerun. The
next run inventories the application again before deciding what to upload.

Omit `--apply` to verify the inventory before rollout. That mode performs
reads and exits unsuccessfully if the inventory is incomplete or ambiguous.
The map contains public IDs. Keep the bot token in the credential channel.

Combine the inventories under their application IDs in
`wrangler/src/music/emojis.json`, which the Worker bundles. A variable would hit
Cloudflare's 5 KB cap. Set `MUSIC_PLACEHOLDER_IMAGE_URL` to the approved
HTTPS fallback artwork for playback cards. If the setting is absent or invalid,
cards use available track artwork. Tracks without artwork use text and keep the
same controls. The Worker passes only the selected application's inventory to
its playback container. A missing inventory uses button labels, and a card
Discord refuses is resent once with labels only. Active
publishers refresh the card look when a setting changes and on each heartbeat.

### Session leases (Phase 5a.1)

- `GuildMusic` (one per guild, pinned to `MUSIC_GUILD_ID`) is the single writer
  for identity leases. A lease reuses the identity already in the channel,
  else a free one; every assignment increments the epoch. Leases last 90 s
  and heartbeats renew them every 30 s; stale epochs are refused.
- An expired identity is reassigned only after its container's exit is
  confirmed. The slot stays fenced while the stop runs; an unconfirmed stop,
  or a claim abandoned by a reset, retries from the alarm, and renewals never
  postpone that retry. An absent or invalid `MUSIC_POOL_SIZE` is an empty pool.
- A channel keeps its identity until that container's exit is confirmed, so
  a spare identity never joins it. Failed stops are retried once a minute,
  whoever asks.
- Shrinking `MUSIC_POOL_SIZE` drains the removed identities: their renewals
  are refused and their channels stay held until exit is confirmed.
- One deployment serves one guild with one credential pool, held by the
  object named for that guild. Change
  `MUSIC_GUILD_ID` only after draining: set `MUSIC_POOL_SIZE` to 0 and confirm
  every music container has exited, because a new guild opens a fresh allocator.
- `MusicBot` (one per guild and identity) starts the container with only that
  identity's token and epoch, and fences every epoch it launched or stopped.
  Heartbeats reach `music.internal/heartbeat`, attributed by the platform
  container ID and a per-launch key; a beat from an older epoch never stops
  the current process. Without beats the 5 min
  inactivity timeout stops the container, and only the running process's exit
  ends its lease.
- A slot needs its Discord application ID in `MUSIC_BOT_APP_<slot>` when the
  NNTune account gets fixed grants. If the ID is missing or malformed, the first
  song ends the session and the container logs `music_app_id_unusable` with the
  slot. Accounts with renewable grants, and qualification runs, play without it.
- Remaining staging proof: a long session, missed heartbeats, cooldown and
  verified exit, plus the DO billable-duration measurement, once the staging
  worker image and Container config land.

### Resume after a replacement

A release replaces the container, so the queue must outlive the process. The
player posts its session to `music.internal/resume` every 5 s and once more on
SIGTERM. A save is restored only when its player says `replaced` or its process
exits non-zero, so a lost message never brings back a session that ended on
purpose, and a drain discards. Periodic saves also cover a crash or a SIGKILL,
where no last word is sent. A lease reaped without an exit is not restored.

- New Worker code goes live before the old container is replaced, and either
  side may be a release older after a rollback. The Worker passes the save
  through unread.
- A replaced player says `replaced` after leaving voice, and the Worker ends the
  lease then rather than waiting for the process to exit.
- The Worker restores only when two-bot confirms a listener; an unverifiable
  answer is retried until the save goes stale. A restored session keeps its
  original open time, so members erased during it stay hidden.
- A restored song is not recorded in history a second time, and a restore that
  dies within a minute is not restored again.

### Card cleanup and guild settings (Phase 5a.1b)

- A live lease records its card's marker with `GuildMusic` before the create
  (`cardBegin`, at most 4 per lease and 256 per guild), then the message ID or
  a definitive failure (`cardSettled`). Records hold no member data.
- When the lease ends, the alarm deletes the card with that identity's token.
  A delivered ended card is the exception: its record also holds up to 10 song
  IDs and lengths (no member data), so it stays 10 minutes for Restore Queue,
  Start Autoplay and Join Voice, or until a new card starts in the
  channel or one of its buttons succeeds. Once a member's Restore Queue has
  begun, the card keeps every song the queue has not accepted for the rest of
  those ten minutes, also across a Worker restart or a new card. While the channel's
  queue is coming back, Restore Queue only waits for it.
- Start Autoplay turns radio on only after the player took the Join. Until then no
  room's setting changes, so a refused or interrupted start has nothing to undo.
- A lost enqueue reply can leave an accepted song on the card. A retry can
  repeat it if it is already playing, has finished, or goes to a different
  member or room. Only matching upcoming requests by the same member are deduplicated.
- Before a planned rollback, let members finish pending restores or wait out
  the ten-minute card lifetime. An older Worker ignores `cards.restoring` and
  may clear a pending list when a replacement card appears. Upgrading again
  cannot recover a list that was cleared.
- A card is this bot's message with a `twm:<marker>:<revision>:<action>`
  button. A recorded ID is deleted only after reading it back as the card.
  Then every copy found in history from the create boundary is deleted. The
  record is retired only after two separate passes that the bot could read
  before their first page and after their last (for an ambiguous create,
  passes begun an hour after its latest `cardBegin`), or when Discord answers
  Unknown Channel (10003). Records of one identity and channel that are due in
  the same alarm share a history page and its permission checks when the page
  covers each record's own position. A last page is shared only after its
  closing permission check passes, and an empty last page is never shared:
  Discord also answers with one when history is unreadable. Each record still
  counts its own passes.
  Any other 404, and any page entry that is not a
  whole message in the channel, is retried.
- Caller contract: report a create's message ID with `cardSettled` only once
  every create attempt for that marker has an outcome; while any attempt is
  ambiguous, leave the record unresolved.
- Failures back off from 2 min to 4 h, then retry daily (the daily sweep).
  After 24 h one `music_card_cleanup_exhausted` error is logged and reported
  to ops (an undelivered report repeats on the card's next daily retry). A catalogue with no refresh for 24 h reports `music_catalogue_stale`
  the same way (retried every 6 h). two-music sends a signed
  `/internal/music/ops-alert` callback over its `TWO_BOT` binding carrying only
  the event and guild ID. two-bot posts one fixed message per event and guild
  per window (24 h and 6 h) when `OPS_ALERT_FORWARDING=on`.
- Guild settings include `stay_247` (off), `pause_when_empty` (on),
  `autoplay_mode` (`off`, `similar` or `radio`, default `off`), and card accent
  (`cover` or `off`, default `cover`; an older `state` value reads as `cover`). An existing enabled favorites switch
  carries over as Community Radio. Similar has no candidates until its local
  catalogue picker is wired.
- The Rust card renderer takes the music service's optional `cover_dominant_color`
  as the player card's accent, exactly as given. With no color, or accent `off`,
  the card has no accent. The playback session owns passing live settings and metadata to
  the renderer and refreshing active cards after a setting change.

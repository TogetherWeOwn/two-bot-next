# Home gate matrix

Which feature gate turns each supervised job and each built-in command on, what
the live identity fence does to it, and what a member gets. The test
`home_gate_matrix_tests` (crates/bot) fails when job names, env gates, fences,
the live clearance list or command rows drift. Live state and member value are
not tested.

State measured on 2026-12-06 from the public `/readyz` of production build
`47d101ffa` (18 jobs, 9 parked). It describes one process window, not a promise.
Command publication cannot be read from `/readyz`, so command state below is
derived from the code, not observed.

## How a gate resolves

A feature turns on only when every layer agrees. Each layer can only narrow.

1. **Env gate.** Set in the Worker env and forwarded by
   [`container-env.ts`](../wrangler/src/container-env.ts) (a few flags only with
   their secret). Production `[env.production.vars]` sets only `TWO_RETENTION_MODE`,
   `TWO_MUSIC_ENABLED` and `TWO_COMMUNITY_SCORECARD` of the variables below;
   `/readyz` shows no secret or dashboard var enables a parked job.
2. **Identity fence** ([`activation.rs`](../crates/core/src/activation.rs)). The live
   guild/application pair may activate only `LIVE_CLEARED_CAPABILITIES`.
3. **Staging-guild allowlist.** `SelfRoleService::boot`, `MemberRuntime::from_env`
   and two CLIs share one allowlist and refuse every guild but the staging guild.
   Member moderation has no capability check of its own; only its commands do.

Live-cleared: `self_roles`, `mod_preflight`, `lfg_pilot`.
Live-refused: `announcements`, `automations`, `automod`, `moderation`, `tickets`.

Before `tickets` is cleared, finish [what waited for it](runbook.md#what-may-wait-until-tickets-goes-live).

## Jobs

Fence: a capability name, `staging-guild` for the allowlist, or `none`. The last
two jobs are conditional and absent from `/readyz` until their gate is set.

| Job | Env gate | Fence | Live state | Member value |
| --- | --- | --- | --- | --- |
| `counter` | gateway prerequisites (token, database, guild id) | none | running | Member counts on the website home. |
| `rank` | gateway prerequisites (token, database, guild id) | none | running | Rank snapshot for the website leaderboard. Reads Discord only; it never changes a role. |
| `scheduled_events` | gateway prerequisites (token, database, guild id) | none | running | Guild events mirrored to the website. |
| `settings` | database only | none | running | Dashboard setting changes apply within 15 s, no restart. |
| `presence_probe` | on unless `TWO_PRESENCE_PROBE=0` | none | running | Online-presence series behind community stats. |
| `community_scorecard` | `TWO_COMMUNITY_SCORECARD` | none | gate set after the measurement above; runs from the next deploy | Weekly scorecard and `/attendance`. |
| `inactivity` | `TWO_INACTIVITY_DAYS` (default valid) | none | running | Inactivity sweep for the community. |
| `audit_retry` | `DISCORD_AUDIT_LOG_CHANNEL_ID`, `DISCORD_VOICE_LOG_CHANNEL_ID`, `DISCORD_MODERATION_LOG_CHANNEL_ID` (any one) | none | **parked** (no destination at boot) | Staff audit mirror retry. No member-facing effect. |
| `scheduled_messages` | `TWO_AUTOMATIONS` | automations | **parked** (gate unset, fence refuses) | `/schedule` posts fire on time. |
| `member_unban_sweep` | `TWO_MODERATION` | staging-guild | **parked** (gate unset, allowlist refuses) | Timed bans expire on schedule. |
| `self_role_recovery` | `TWO_SELF_ROLE_PANELS` | staging-guild | **parked** (no panels, allowlist refuses) | Self-role panels heal after a crash. |
| `feeds` | `TWO_ANNOUNCEMENTS`, `TWO_FEED_POLL_SECONDS` | announcements | **parked** (gate unset, fence refuses) | YouTube and RSS relays post to channels. |
| `giveaway_countdown` | `TWO_AUTOMATIONS` | automations | **parked** (gate unset, fence refuses) | Live countdown on giveaway posts. |
| `giveaway_draw` | `TWO_AUTOMATIONS` | automations | **parked** (gate unset, fence refuses) | Winners drawn and announced when a giveaway ends. |
| `lfg_sweep` | `TWO_ANNOUNCEMENTS` or `TWO_LFG_PILOT_CHANNEL_ID` | announcements or lfg_pilot | env decides: runs with the LFG pilot (**parked** when measured) | LFG posts close 15 minutes after their start and refresh. |
| `retention` | `TWO_RETENTION_MODE` | none | running (`execute`) | Stored activity expires on schedule (privacy promise). |
| `voice_heat` | `TWO_RETENTION_MODE` | none | running (needs `execute`) | Voice activity heat for room seeding. |
| `event_social` | `TWO_EVENT_SOCIAL_WEBHOOK_URL`, `TWO_EVENT_SOCIAL_WEBHOOK_SECRET` | none | running | Event promotion webhook delivery. |
| `retention_alerts` | `TWO_RETENTION_ALERT_WEBHOOK_URL`, `TWO_RETENTION_ALERT_WEBHOOK_SECRET` | none | not registered (gate unset) | Private delivery of retention alerts. No member-facing effect. |
| `member_count` | `TWO_MEMBER_COUNT` | none | not registered (gate unset); home guild only | Private count of who would be a Member by shared voice time. Changes no role. |
| `retention_unqueued` | `TWO_RETENTION_MODE` | none | running (needs `execute`) | Count of servers whose removal was missed. No member-facing effect. |
| `automod_expiry` | `TWO_AUTOMOD` | automod | not registered (gate unset); idle on live while `automod` is refused | Repeat-offence history expires. |
| `steam_import` | `TWO_BOT_STEAM_IMPORT_ENABLED` | none | not registered (gate unset) | Steam game snapshot for the website. |

`lfg_sweep` runs wherever `/lfg` works: with `announcements` on or in the LFG
pilot. Without it, started games stay open and fill the limit of 20 open posts.

## Commands

Gate keys are the router's publish gates. A row's commands publish when its
env var is on and the fence leaves it on. The `live fence` column is the result
for the live pair with every env gate on.

| Gate | Env var | Live fence | Commands |
| --- | --- | --- | --- |
| always | none | open | `/rank` `/leaderboard` `/help` `/privacy` `/reopen` `/welcome-preview` `/game-mix` `/next-event` (live and staging guilds only) |
| scorecard | `TWO_COMMUNITY_SCORECARD` | open | `/attendance` |
| automations | `TWO_AUTOMATIONS` | refused | `/command` `/command-remove` `/command-list` `/command-inspect` `/command-clone` `/command-disable` `/command-enable` `/command-edit` `/schedule` `/schedule-remove` `/schedule-list` `/sticky` `/sticky-remove` `/giveaway` |
| announcements | `TWO_ANNOUNCEMENTS` | refused | `/rsvp` `/rsvp-attendance` `/lfg` `/lfg-close` `/lfg-edit` `/lfg-list` `/feed-add` `/feed-remove` `/feed-pause` `/feed-resume` `/feed-list` `/feed-inspect` |
| moderation | `TWO_MODERATION` | refused | `/ban` `/tempban` `/tempban-list` `/kick` `/timeout` `/warn` `/purge` `/slowmode` `/lockdown` `/unlock` `/purge-preview` `/channel-inspect` `/moderation-recent` |
| voice | `TWO_VOICE` | open | `/create` `/setup` `/ping` `/invite` `/textchannels` `/access` `/reclaim` `/transfer` `/logging` `/export` `/import` `/position` `/group` `/inheritpermissions` `/defaultlimit` `/alwaysprivate` `/name` `/private` `/public` `/limit` `/unlimit` `/myroom` `/room-access-inspect` |

Optional commands, published only after boot enables them:

| Optional | Enabled by | Commands | Live |
| --- | --- | --- | --- |
| mod preflight | live-cleared `mod_preflight` and a parsed token | `/mod-preflight` | published |
| LFG pilot | `TWO_LFG_PILOT_CHANNEL_ID` on the live pair | `/lfg-find`, plus `/lfg` `/lfg-close` `/lfg-list` while announcements are off | env decides |
| home stats | the three capture flags on a TWO identity | `/stats` | env decides |
| music, game price, event tools | `TWO_MUSIC_ENABLED` with `MUSIC_CONTROL_HMAC`; `TWO_GAME_PRICE` with `GAME_DATA_API_KEY`; `TWO_EVENT_TOOLS` | `/music` `/game-price` `/event-tools` | env decides; production sets `TWO_MUSIC_ENABLED`, so `/music` is likely published |
| lobby beacon | the voice gate and a live voice sink | `/quiet` `/lobby-note` | env decides |

## Activation order for the owner

Each step is its own reviewed change. Only step 1 is made.

1. **`community_scorecard`.** `TWO_COMMUNITY_SCORECARD=1` is set in production.
   Unfenced, posts nothing. Boot also publishes `/attendance`; no second switch is
   needed. It starts storing message, voice, join and rules facts per member. Any
   restart inside a week makes that week's scorecard `INGESTION_INCOMPLETE`. To turn
   it off, revert the variable: a dashboard `0` stops only the weekly job.
2. **`audit_retry`.** Set one `DISCORD_*_LOG_CHANNEL_ID`. Unfenced, staff-facing.
3. **`feeds`.** Add `announcements` to `LIVE_CLEARED_CAPABILITIES`, then set
   `TWO_ANNOUNCEMENTS=1`. Also opens `/rsvp`, `/lfg*` and `/feed-*`.
4. **`scheduled_messages`, `giveaway_countdown`, `giveaway_draw`.** Add
   `automations`, then set `TWO_AUTOMATIONS=1`. Also opens custom commands,
   `/schedule`, `/sticky` and `/giveaway`. Draws pick winners: last of the posters.
5. **`self_role_recovery`.** The allowlist is shared with member moderation, so
   first give `MemberRuntime::from_env` its own staging-only list. Then admit the
   live guild for self-roles (`self_roles` is already cleared) and set
   `TWO_SELF_ROLE_PANELS`.
6. **`member_unban_sweep`.** Clear `moderation`, admit the live guild in the member
   list, then set `TWO_MODERATION=1`. Critical tier: opens bans, kicks and purges.
7. **`automod_expiry`.** First confirm that the deployed bot's `DATABASE_URL` is
   direct, with [the check that never prints it](automod-operator-guide.md#crash-recovery-needs-a-direct-connection).
   Behind a transaction pooler, crash recovery can miss messages. Then clear
   `automod` and set `TWO_AUTOMOD=1`. Critical tier: the gateway only fills the
   job's slot once `automod` is permitted.

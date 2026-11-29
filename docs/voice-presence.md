# Voice-room presence facts (`TWO_VOICE_PRESENCE`)

Room-name templates can show what members are doing: `@@game_name@@`,
`@@num_playing@@`, `@@num_live@@`, `@@stream_name@@`, the party tokens, and
the `PLAYING`, `LIVE`, `LIVE_DISCORD`, `LIVE_EXTERNAL`, `ANY_LIVE`, `GAME`,
`PLAYERS`, `RICH` and `MAX` conditions (`docs/voice-rooms.md` §V5/§V6). Those
inputs come from member presences, which Discord only sends with the
privileged `GUILD_PRESENCES` gateway intent.

## Switch

| Variable | Default | Effect |
| --- | --- | --- |
| `TWO_VOICE_PRESENCE` | off | `1` (exact) together with `TWO_VOICE=1` requests `GUILD_PRESENCES`. |

Turn on the application's **Presence Intent** in the Discord Developer Portal
first (`GET /applications/@me` shows the `GATEWAY_PRESENCE` or
`GATEWAY_PRESENCE_LIMITED` flag). Requesting the intent without that grant
makes Discord close the gateway with 4014, so the switch stays off by default
and a bot without the grant always starts.

## What is read

`crates/core/src/voice_presence.rs` reduces each member's activities to the
first game (with its party size and text) and the first external stream
(Twitch, YouTube), bounded to 128 characters per text. Streaming through
Discord comes from the member's voice state (`self_stream`), which needs no
privileged intent. Nothing is persisted: facts live in the guild's in-memory
voice snapshot, only for members with a game or stream, capped at 100,000
members.

Game titles pass through the guild's `/alias` table, then the majority rule
(`resolve_majority_game`) with the guild's force-single-game and
count-members-without-activity settings, so `@@game_name@@` and the `GAME`
condition agree.

## Re-rendering

A game or stream change for a member who sits in a tracked room clears that
room's last render signature; the template-name tick re-renders it through the
rename coalescer, inside Discord's two-renames-per-ten-minutes budget. The
signature includes the game title, player and live counts, the stream title
and the owner's playing/live flags, so unrelated presence churn (status text,
music) never renames a room.

## Automated voice lobby cards

The managed Worker withholds `TWO_VOICE_LOBBY_BEACON_P0`. Keep it disabled until
Privacy Policy v9 is live, Voice Seeding B1–B5 and web integration W1–W2 are
merged and deployed, and `TWO_RETENTION_MODE=execute` is active. Activation also requires `TWO_VOICE=1`,
the beacon tables and an enabled `lobby_beacon_settings` row for the guild. Use
a dedicated text channel and a zero-permission opt-in role the bot can mention.
Restart to load settings. `TWO_VOICE_PRESENCE` supplies game names when Discord
shares them.

The starter can add or clear the card's note with `/lobby-note`. The `/quiet`
command dismisses the active card and suppresses automatic cards for the current
stay. Use `/quiet always` to save the preference and `/quiet off` to clear it.
Members can use **Get / Drop @Voice Open** on an active card to manage role pings.

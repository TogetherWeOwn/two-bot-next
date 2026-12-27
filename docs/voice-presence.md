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

## Automated voice lobby cards

The managed Worker forwards `TWO_VOICE_LOBBY_BEACON_P0` when configured. It
activates only when set to `1` together with `TWO_RETENTION_MODE=execute`
(`crates/core/src/voice_seeding.rs`). Automated cards also require `TWO_VOICE=1`,
the beacon tables and an enabled `lobby_beacon_settings` row for the guild. Use
a dedicated text channel and a zero-permission opt-in role the bot can mention.
Restart to load settings. `TWO_VOICE_PRESENCE` supplies game names when Discord
shares them.

The starter can add or clear the card's note with `/lobby-note`. The `/quiet`
command dismisses the active card and suppresses automatic cards for the current
stay. Use `/quiet always` to save the preference and `/quiet off` to clear it.
A card that someone else started also closes when only a quiet member is left in
the room.
Members can use **Get / Drop @Voice Open** on an active card to manage role pings.

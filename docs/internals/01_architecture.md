# Architecture

two-bot-next runs the Together We Own Discord bot as one always-on Cloudflare Container.
The durable decisions live in the [architecture decision records](../adr/0001-discord-framework.md)
and the [README](../../README.md#architecture) has the crate map.

## Boundaries

- **One gateway session.** The Rust process in the singleton `lite` Container owns the
  Discord gateway connection; the Worker and Durable Object in `wrangler/` route HTTP,
  keep the Container alive and hold operational state (readiness, alerts, the ownership
  fence, staging lifecycle) in Durable Object SQLite. Preserve that state.
- **Domain logic is framework-free.** `crates/core` holds commands, settings and stores
  behind interfaces; Twilight stays in `crates/discord`.
- **Shared database contract.** The bot and two-web-next share PlanetScale Postgres. A
  schema change stays compatible with two-web-next and with the live release
  (expand/contract), because `deploy-production.yml` applies it before the new code serves.
- **Secrets** are held in `two_bot_core::Secret<T>` and exposed only at the transport
  boundary ([SECURITY.md](../../SECURITY.md)).
- **Deploys.** A maintainer starts each production deploy: `wrangler deploy` builds the
  image from the Dockerfile at that commit ([production deploy reference](../production-deploy.md)).
  A labeled PR preview is the only staging deploy.

## Music starts

For a member-requested start, GuildMusic checks voice presence and room permissions
with the selected player's token before taking a new lease. It repeats the check
after waiting for an expired player to stop. MusicBot checks presence and View
Channel, Connect and Use Application Commands again before dispatch. If Discord cannot verify access, playback does not
start. A member can still move or lose access between Discord's last reply and
dispatch. Pause, Skip and Stop remain available to members in the room.

Automatic recovery checks for a listener in the room before leasing a player.
It restores the saved session without checking an individual requester's permissions.
An unpaused queue can resume playing as soon as the player restores it.

## Trust boundaries

The [threat model](../threat-model.md) and [command wiring security](../command-wiring-security.md)
cover Discord permissions, signed internal actions, the shared database and public-repo hygiene.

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
- **Deploys.** Production gets the image and Worker bundle of one approved
  [release candidate](../release-candidates.md), never a merge by itself ([production deploy reference](../production-deploy.md)).
  A labeled PR preview is the only staging deploy.

## Trust boundaries

The [threat model](../threat-model.md) and [command wiring security](../command-wiring-security.md)
cover Discord permissions, signed internal actions, the shared database and public-repo hygiene.

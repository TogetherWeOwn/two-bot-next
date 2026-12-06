# two-bot-next

[![Release](https://img.shields.io/github/v/release/TogetherWeOwn/two-bot-next)](https://github.com/TogetherWeOwn/two-bot-next/releases)

The Together We Own Discord bot (Owen), rewritten in Rust to run in a single always-on
Cloudflare Container. It replaces [two-bot](https://github.com/TogetherWeOwn/two-bot)
(TypeScript/discord.js), which is now in maintenance mode: fixes only, no new features.

Status: the bot has been live in production on one Cloudflare Container since
2026-10-10. A subset of commands is published; see the
[command publication guide](docs/command-publish.md) for the enabled registry
and its gates. Publication metadata is not proof that every feature is wired
into the runtime: remaining seams and drop decisions are tracked in the
[parity matrix](docs/parity.md). Twilight is the Discord framework; see
[ADR 0001](docs/adr/0001-discord-framework.md).

On-call: the [operations runbook](docs/runbook.md) covers health and logs, redeploy and
rollback, RESUME semantics, kill switches, backups and common failures. The
[observability runbook](docs/runbook-observability.md) explains alert triage and
deployment-to-PR correlation.

Read the [public roadmap](docs/ROADMAP.md) for direction and non-goals. It describes
intentions, not release commitments or live feature availability.

## Architecture

- **`two-bot-core` (`crates/core`)**: framework-free domain logic, compiled command
  definitions and router, settings classification and feature storage interfaces.
  Optional `db` stores use sqlx; pure domain tests need no database.
- **`two-bot-discord` (`crates/discord`)**: Twilight gateway and REST adapters, event
  normalization, gateway recovery and action execution.
- **`two-bot` (`crates/bot`)**: the executable Container service, gateway supervision,
  readiness endpoints and runtime wiring.
- **`two-bot-cutover` (`crates/cutover`)**: migration and backup helpers and shared
  settings persistence for the cutover.
- **Music (`crates/music-*`)**: the music worker, its audio pipeline and the NNTune client,
  deployed by `deploy-music-staging.yml` and `deploy-music-production.yml`.
- **`wrangler/`**: the Cloudflare Worker and Durable Object that route HTTP to the
  singleton `lite` Container and keep it alive on a 60-second schedule. The Rust process
  owns the long-lived Discord gateway connection; the Worker does not.
- **Shared Postgres (PlanetScale in production and staging)**: the bot and two-web-next
  share the database contract. Schema and cutover work lives in `sql/` and the cutover crate.

## Deploys

Deploys run in GitHub Actions; there is nothing to deploy from a laptop. Staging deploys
from `main` by manual dispatch of [`deploy-staging.yml`](.github/workflows/deploy-staging.yml),
which admits the runtime image tested by CI on `main`. The protected
[`deploy-production.yml`](.github/workflows/deploy-production.yml) promotes the latest
successful staging commit automatically after a 30-minute soak, on a daily schedule, or by
dispatch; see the [production deploy reference](docs/production-deploy.md).

## Secrets (never committed)

Store credentials and credential-bearing URLs in `two_bot_core::Secret<T>`, whose `Debug`
and `Display` print `[REDACTED]`. Secret values live in GitHub Actions secrets and Worker
secrets (`DISCORD_TOKEN`, `DATABASE_URL`), never in this repository.

## Security

See [SECURITY.md](SECURITY.md). Please report vulnerabilities privately via
GitHub's private vulnerability reporting.


## Documentation

- [Development](./docs/operations/00_development.md)
- [Docs map](./docs/README.md)
- [Operations runbook](./docs/runbook.md)
- [Production deploy reference](./docs/production-deploy.md)
- [Threat model](./docs/threat-model.md)

[All docs](./docs/README.md) has the full list.

## Contributing

We have limited review capacity. Small, focused fixes are the most likely to be merged. Features need an approved discussion first.

- Read [CONTRIBUTING.md](./CONTRIBUTING.md) before you report a bug or open a pull request.
- Put feature requests in [Ideas](https://github.com/TogetherWeOwn/two-bot-next/discussions/categories/ideas).
- Build from source with the [development runbook](./docs/operations/00_development.md#first-checkout). The [architecture overview](./docs/internals/01_architecture.md) explains how it works.

## License

The source code in this repository is licensed under the [BUSL-1.1 License](./LICENSE).

## Trademarks and forks

The BUSL-1.1 license applies **only to the source code**. It does not grant any rights to TODO(owner): legal entity's trademarks, branding, or trade dress, including the **two-bot-next** name, wordmark, logos, and application icons.

If you fork, redistribute, or build on two-bot-next's source code:

- **Use your own branding.** Replace the two-bot-next name, wordmark, logos, and application icons in any public fork, redistributed build, website, package, or app store listing.
- **Be explicitly clear that your project is unofficial.** Do not use the two-bot-next name, wordmark, logo, or branding in your own projects without making it unmistakably clear that your project is unofficial and not affiliated with or endorsed by TODO(owner): legal entity

Using our name, wordmark, logo, or branding in a way that suggests official status or affiliation is trademark infringement and unlawful. **Any project indicating or implying that it is an official version of two-bot-next when it is not will be pursued to the full extent of the law.**

See [TRADEMARK.md](./TRADEMARK.md) for the full trademark and branding policy.

# two-bot-next docs

## Using Owen

- [User guide](./user/README.md)
- [Install](./user/install.md)
- [FAQ](./user/faq.md)

## References

- [Find a doc](README.md)
- [Public direction](ROADMAP.md)
- [Framework](adr/0001-discord-framework.md)
- [Sequencing](adr/0002-m2-m3-sequencing.md)
- [Deferred items](adr/0003-m3-deferred.md)
- [Commands](commands.md)
- [Settings](configuration.md)
- [Parity ledger](parity.md)
- [Process](process-history-contract.md)

## Operations

- [Runbook](runbook.md)
- [Observability](runbook-observability.md)
- [Metrics](metrics.md)
- [Readiness](container-readiness.md)
- [Startup](startup-diagnostics.md)
- [Backups](backup.md)
- [Backfill](backfill-runbook.md)
- [Deploy preflight](preflight.md)
- [Deploy](production-deploy.md)
- [Releases](releases.md)
- [Logging](logging.md)
- [Event catalog](observability-event-catalog.md)
- [Ops dashboard](ops-dashboard.md)
- [Sub health](eventsub-subscription-health-queries.md)

## Storage

- [Event store](event-store.md)
- [Database roles](database-roles.md)
- [Database TLS](database-tls.md)
- [Migrations](migrations.md)
- [Legacy data copy](legacy-copy.md)
- [Legacy verify](legacy-verify.md)
- [Member erasure](privacy.md)
- [Membership](membership-contract.md)
- [Send admission](discord-send-admission.md)
- [Signing v2](internal-action-signing-v2.md)
- [Action ingress](internal-actions-receiver.md)
- [Bot-site contract](bot-site-contract.md)

## Commands and moderation

- [Publication](command-publish.md)
- [Automod ops](automod-operator-guide.md)
- [Automod corpus](automod-corpus.md)
- [Lane recovery](channel-lane-reconciliation.md)
- [Disable gate](moderation-disable-preflight.md)
- [Raid response](raid-response.md)
- [Home gates](home-gate-matrix.md)
- [Onboarding ops](onboarding-operator-guide.md)
- [Feed ops](feed-supervisor.md)
- [EventSub ops](eventsub-runbook.md)
- [Game mix report](game-activity-report.md)

## Voice

- [Room spec](voice-rooms.md)
- [Conditions](voice-conditions-core.md)
- [Presence facts](voice-presence.md)
- [Config apply](voice-config-apply.md)
- [Staging synthetic](voice-synthetic.md)
- [Music spike](music-voice-node-spike.md)

## Staging

- [Claim](staging-migrate-claim.md)
- [Slash smoke](staging-slash-smoke.md)
- [Help](staging-help-embed-smoke.md)
- [User flow](synthetic-user-flow.md)

## Cutover

- [Rollback delta](rollback-delta.md)
- [Signal queries](watch-signal-queries.md)
- [Error-budget alerts](error-budget-alerts.md)

## Engineering

- [CI security](ci-security.md)
- [Delivery](dora-metrics.md)
- [Unwrap backlog](unwrap-backlog.md)
- [Threat model](threat-model.md)
- [Wiring gates](command-wiring-security.md)

---

## Working on two-bot-next

Start with the [development runbook](./operations/00_development.md),
[contribution policy](../CONTRIBUTING.md), and [trademark policy](../TRADEMARK.md).

Internal docs preserve architectural decisions, trust boundaries, conventions, and cross-cutting
traps that the source alone does not explain. Most code changes do not need an internal
documentation update. Follow the [documentation rules](../AGENTS.md#documentation) before adding
anything.

### Internals (in reading order)

- [00 · Glossary](./internals/00_glossary.md)
- [01 · Architecture](./internals/01_architecture.md)
- [15 · Testing](./internals/15_testing.md)
- [17 · Scripts](./internals/17_scripts.md)

### Runbooks

- [00 · Development and local builds](./operations/00_development.md)
- [03 · Release](./operations/03_release.md)

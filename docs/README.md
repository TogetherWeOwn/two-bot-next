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
- [Containment](containment.md)
- [Baseline](b1-baseline.md)
- [Process](process-history-contract.md)
- [MCP](mcp.md)
- [Tokens](admin-registry.md)

## Operations

- [Runbook](runbook.md)
- [Observability](runbook-observability.md)
- [Metrics](metrics.md)
- [Readiness](container-readiness.md)
- [Startup](startup-diagnostics.md)
- [Recovery](gateway-recovery.md)
- [Failures](gateway-failure-classification.md)
- [Capture](deferred-capture-poison.md)
- [Backups](backup.md)
- [Backfill](backfill-runbook.md)
- [Deploy preflight](preflight.md)
- [Deploy](production-deploy.md)
- [Releases](releases.md)
- [Logging](logging.md)
- [Log volume](log-volume-guard.md)
- [Event catalog](observability-event-catalog.md)
- [Ops dashboard](ops-dashboard.md)
- [Gateway alerts](worker-gateway-failure-alerts.md)
- [Sub health](eventsub-subscription-health-queries.md)
- [Audit reads](ops-control.md)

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
- [REST guard](rest-guard.md)
- [Audit domain](audit-core.md)
- [Audit mirror](audit-service.md)
- [Audit persistence](audit-store.md)
- [Signing v2](internal-action-signing-v2.md)
- [Action persistence](internal-action-store.md)
- [Action ingress](internal-actions-receiver.md)
- [Announcements](internal-action-executor.md)
- [Settings actions](internal-action-settings.md)
- [Channel executor](internal-channel-moderation.md)
- [Event executors](internal-event-executors.md)
- [Member executors](internal-member-execution.md)
- [Moderation executor](internal-member-moderation.md)
- [Bot-site contract](bot-site-contract.md)

## Commands and moderation

- [Publication](command-publish.md)
- [Reply lifecycle](interaction-replies.md)
- [Prefix gates](prefix-gate-matrix.md)
- [Actor admission](automation-admission.md)
- [Automod ops](automod-operator-guide.md)
- [Automod runtime](automod-runtime.md)
- [Automod corpus](automod-corpus.md)
- [Automod expiry](automod-repeat-expiry.md)
- [Corpus](classifier-golden.md)
- [Attribution PII](classifier-pii-absence.md)
- [Channel access](channel-access-acceptance.md)
- [Channel locking](channel-lockdown-acceptance.md)
- [Channel runtime](channel-moderation-runtime.md)
- [Lane recovery](channel-lane-reconciliation.md)
- [Member moderation](member-moderation.md)
- [Disable gate](moderation-disable-preflight.md)
- [Hierarchy](moderation-hierarchy-order.md)
- [Moderation MAC](moderation-mac-acceptance.md)
- [Raid boundaries](raid-port.md)
- [Raid response](raid-response.md)
- [Custom commands](custom-commands.md)
- [Self-role storage](self-roles.md)
- [Settings tests](internal-settings-acceptance.md)
- [Settings refresh](settings-catalog-acceptance.md)
- [Live keys](ticket-feed-self-role-live-keys-acceptance.md)
- [Community jobs](community-jobs.md)
- [Home gates](home-gate-matrix.md)
- [Giveaways](giveaways.md)
- [Snapshot edges](community-snapshot-edges.md)
- [Member journey](member-journey-parity.md)
- [Onboarding ops](onboarding-operator-guide.md)
- [Onboarding domain](onboarding-port.md)
- [Leveling domain](leveling-port.md)
- [LFG](lfg-port.md)
- [Inputs](lfg-interaction-contract.md)
- [Feed ops](feed-supervisor.md)
- [Feed domain](feeds-port.md)
- [EventSub ops](eventsub-runbook.md)
- [Stream funnel](stream-funnel.md)
- [Game mix report](game-activity-report.md)
- [Redirect safety](redirect-configuration.md)
- [Queue order](schedule-queue-order.md)
- [Skips](scheduled-events-skip-acceptance.md)
- [Event reminders](event-reminders.md)
- [Sticky debounce](sticky-debounce-acceptance.md)
- [Ticket runtime](tickets.md)
- [Ticket life](ticket-lifecycle-observability.md)

## Voice

- [Room spec](voice-rooms.md)
- [Conditions](voice-conditions-core.md)
- [Presence facts](voice-presence.md)
- [Config apply](voice-config-apply.md)
- [Staging synthetic](voice-synthetic.md)
- [Music spike](music-voice-node-spike.md)

## Staging

- [Joins](expected-joins-acceptance.md)
- [E2E matrix](staging-e2e-command-matrix.md)
- [E2E log](staging-e2e-run-record.md)
- [Health](staging-health-contract-probe.md)
- [Claim](staging-migrate-claim.md)
- [Slash smoke](staging-slash-smoke.md)
- [Help](staging-help-embed-smoke.md)
- [Voice](staging-voice-event-verification.md)
- [Replies](smoke-expected-responses.md)
- [Smoke log](smoke-run-record.md)
- [Smoke map](smoke-surface-inventory.md)
- [User flow](synthetic-user-flow.md)
- [Binary lifecycle](alive-acceptance.md)
- [Presence probe](presence-probe-acceptance.md)
- [REST pacing](pacing-backoff-acceptance.md)
- [Retention runtime](testing/retention-runtime.md)

## Cutover

- [Rollback delta](rollback-delta.md)
- [Signal queries](watch-signal-queries.md)
- [Error-budget alerts](error-budget-alerts.md)

## Engineering

- [Quality gates](quality-gates.md)
- [CI security](ci-security.md)
- [Delivery](dora-metrics.md)
- [Subprocess](bounded-subprocess-checks.md)
- [Build cache](build-cache.md)
- [Flakes](flake-ledger.md)
- [Load fixtures](load-sensitive-test-fixtures.md)
- [Properties](property-tests.md)
- [Pipeline](pipeline-benchmark.md)
- [Unwrap backlog](unwrap-backlog.md)
- [Threat model](threat-model.md)
- [Wiring gates](command-wiring-security.md)
- [Rejection telemetry](rejection-telemetry.md)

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

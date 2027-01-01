# Security

Report vulnerabilities through GitHub's
[private vulnerability reporting](https://github.com/TogetherWeOwn/two-bot-next/security/advisories/new). The
[security policy](.github/SECURITY.md) covers disclosure and safe harbor.

The rest of this file is for agents and maintainers auditing two-bot-next or triaging
reports. It defines who is trusted with what, which boundaries a real finding
crosses, and what is intended. The reasoning behind each boundary lives in
[architecture](docs/internals/01_architecture.md), the [threat model](docs/threat-model.md),
in their area.

## The model in one paragraph

two-bot-next is a public repository for a live Discord bot. The trust boundaries are
Discord permissions and command authorization, signed internal actions (HMAC keys in
`SigningKey` and `KeyRing`), the shared PlanetScale Postgres the bot and two-web-next use,
the Worker and Durable Object in front of the Container, and public-repo hygiene (no
secrets, private links or account identifiers here). The full analysis is the
[threat model](docs/threat-model.md).

## Music starts

The selected player checks that the requesting member is in the voice channel and has
View Channel, Connect and Use Application Commands there. A failed Discord check
refuses the start. The Worker does not try another player's credentials after a refusal.
Discord cannot make its last permission check atomic with playback.

## Secret handling

Store credentials and credential-bearing URLs in `two_bot_core::Secret<T>`. `Debug`
(including pretty and nested output) and `Display` always produce `[REDACTED]`, without
invoking the inner formatter. There is no implicit `Deref`, `AsRef`, or serialization. Call
`expose()` only at the signing, authorization-header, connection, or transport boundary;
never log its result. Full URL redaction is intentional: userinfo, query parameters and
Discord webhook paths can all contain credentials. This does not change secret storage,
rotate keys, encrypt memory, or provide zeroization.

Do not print raw sqlx connection errors, parser errors, task panics, or remote HTTP bodies.
They can echo credentials. Database URLs are parsed through
`database_url::connect_options`; re-audit the query-key allowlist in `database_url.rs` on
SQLx upgrades.


## How to audit and triage

- Name the precondition first: a server member, server staff (a moderator or staff role), a holder
  of an internal-action signing key (two-web-next), or the operator.
- Read tests and comments beside the code before calling a behaviour a defect.
  They show author intent and are evidence, not a decision: a test can pin a
  behaviour nobody chose, and a comment can be stale. Only this file and the
  docs say what is intended. If only a test or comment supports a behaviour,
  report it and say so.
- Follow the claim to its effect. A guard in a caller, a schema, or a version
  check elsewhere often means the cited lines cannot do what the report says.
- Rate severity by what the attacker gains.
- Score severity with CVSS v3.1 and report it with GitHub's advisory levels: critical (9.0–10.0),
  high (7.0–8.9), moderate (4.0–6.9) or low (0.1–3.9).
- Check the reported commit against `main`. Reports often trail fixes.
- Prove a finding with a failing test at the lowest layer that shows it, as
  [Testing](docs/internals/15_testing.md#what-to-test) describes. Do not run a PoC against
  the production TogetherWeOwn server, the TWO Staging server, and the shared PlanetScale database or any live environment; use a dev server on seeded data.
- Treat report attachments as untrusted. Extract them into an empty directory
  outside the worktree and read PoCs before running anything.
- Fix confirmed findings rather than filing them. Keep advisory details out of
  public PRs until the fix ships.
- When a boundary here changes, update this file and the internal doc that
  explains it in the same PR.

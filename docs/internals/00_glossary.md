# Glossary

- **Owen**: the bot's name in Discord.
- **Room**: a temporary voice channel with tracked ownership, distinct from the creator channel that produces it.
- **Owner** and **caretaker**: the member currently responsible for a room, and the longest-present member who inherits it when the owner leaves.
- **Cutover**: moving a feature from two-bot (TypeScript) to this bot; the [parity matrix](../parity.md) tracks it.
- **Staging soak**: the time a staging build runs before production may promote it.
- **Promotion**: deploying a staging-qualified commit to production through `deploy-production.yml`.
- **Ownership fence**: the Durable Object record that keeps one gateway session per bot token.

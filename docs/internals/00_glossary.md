# Glossary

- **Owen**: the bot's name in Discord.
- **Room**: a temporary voice channel with tracked ownership, distinct from the creator channel that produces it.
- **Owner** and **caretaker**: the member currently responsible for a room, and the longest-present member who inherits it when the owner leaves.
- **Cutover**: the finished move from two-bot (TypeScript) to this bot, live since 2026-10-10; the `cutover` crate keeps its migration and backup tools and the [parity matrix](../parity.md) its record.
- **Preview**: a same-repository PR labeled `preview`, deployed by `deploy-preview.yml` to the shared staging Worker (TWO Staging). It is the only staging deploy.
- **Ownership fence**: the Durable Object record that keeps one gateway session per bot token.

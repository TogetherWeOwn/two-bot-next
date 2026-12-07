---
name: test-app
description: Verify a user-visible two-bot-next change against the staging bot.
---

A behavior members see in Discord is verified on staging (the TWO Staging guild), not locally: the bot needs a Discord token and the shared database. Push the PR and let CI pass; after merge, staging is deployed by dispatching `deploy-staging.yml`. Reproduce the command or event in the TWO Staging guild and report the build revision from `/readyz`, what you did, and what you saw. Never test against the production guild.

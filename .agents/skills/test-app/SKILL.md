---
name: test-app
description: Verify a user-visible two-bot-next change against the staging bot.
---

A behavior members see in Discord is verified on staging (the TWO Staging guild), not locally: the bot needs a Discord token and the shared database. Push the PR, let CI pass, and label it `preview`: `deploy-preview.yml` deploys the PR head to staging (one preview at a time; removing the label returns staging to `main`). Reproduce the command or event in the TWO Staging guild and report the PR head SHA you labeled (a preview's `/readyz` shows build revision `unknown`), what you did, and what you saw. Never test against the production guild.

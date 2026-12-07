---
title: Project Conventions
model: gpt-6-1-sol
reasoning: low
input: incremental
tools:
  - browse_code
  - modify_pr
include:
  - "**/*.rs"
  - "wrangler/src/**"
  - "scripts/**"
  - ".github/scripts/**"
exclude:
  - "**/tests/**"
  - "scripts/test*"
  - "scripts/ci/test*"
  - ".github/scripts/test*"
requires:
  - Check
maxBudgetPerRun: 5
maxBudgetPerPR: 25
conclusion: neutral
showToolCalls: true
---

# Project conventions review

- Hold credentials and credential-bearing URLs in `two_bot_core::Secret<T>`; never log `expose()` results, raw sqlx errors, panics or remote HTTP bodies.
- Library and runtime modules use structured tracing, not stdout or `dbg!` (workspace clippy lints).
- Keep Twilight types in `crates/discord`; `crates/core` stays framework-free.
- A schema change stays compatible with two-web-next's shared contract and lands in `sql/` and `migrations.lock`.
- Keep private links, tracker identifiers and account identifiers out of this public repository. Never commit secret values; secret names only.

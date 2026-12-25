# Release runbook

How two-bot-next ships. The whole flow lives in `.github/workflows/release.yml`; this page explains the parts a person has to know or set up once.

## Channels

| Channel | What it produces |
| --- | --- |
| nightly | A prerelease tagged `vYYYY.MMDD.N-nightly.RUN` (N is that day's next free counter, RUN the prepare run number) |
| stable | A nightly's exact commit, promoted as `vYYYY.MMDD.N` for that nightly's day. If that day already has a stable tag, N goes up by one. Stable never ships a commit nightly has not run |

Both start by hand and need the owner's approval of a [release candidate](../release-candidates.md). Agents may prepare a candidate. They cannot approve or publish one.

## How a version is decided

The version comes from the tag and is stamped into the build in memory. Nothing is committed before or after the release: the project lists no version files, so the tag is the version.

Versions are calendar based (`YYYY.MMDD.N`). Keep this format: the existing tags use it.

## One-time setup

The workflow uses its own `GITHUB_TOKEN`; it needs no App, environment or registry. Approval needs [one-time protection](../release-candidates.md#turn-promotion-on). Optional: add `DISCORD_RELEASE_WEBHOOK_URL` for announcements.

## Cutting a stable release

1. Confirm the nightly is healthy and production serves its commit. The `production_serves` job checks that and fails otherwise.
2. Prepare a candidate with scope `publication` and channel `stable`, and have the owner approve it.
3. Dispatch `release.yml` with the approval, then read the result artifact.

## Recovering

A failed run used up its approval. Fix the cause and prepare a new candidate. If the tag was made before the failure, the next version moves on.

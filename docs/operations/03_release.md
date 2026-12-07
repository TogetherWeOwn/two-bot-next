# Release runbook

How two-bot-next ships. The whole flow lives in `.github/workflows/release.yml`; this page explains the parts a person has to know or set up once.

## Channels

| Channel | Trigger | What it produces |
| --- | --- | --- |
| nightly | Scheduled (`17 9 * * *`) or manual `nightly` | A prerelease tagged `vYYYY.MMDD.N-nightly.RUN` (N is that day's next free counter, RUN the workflow run number), only when `main` is at least 20 hours and one commit past the last nightly |
| stable | Push a `vYYYY.MMDD.N` tag, or manual `stable` | The latest nightly's exact commit, promoted as `vYYYY.MMDD.N` for that nightly's day. If that day already has a stable tag, N goes up by one. Stable never ships a commit nightly has not run |
| preview | Manual only | An untagged draft release for any branch, never published |

Set the repository variable `PAUSE_NIGHTLY=true` to stop scheduled nightlies. Manual runs still work.

Agents may start a release themselves (a manual `nightly`, `stable` or `preview` run of `release.yml`) whenever they are working toward a specific release; it needs no separate approval. The scheduled nightly keeps its `17 9 * * *` (UTC) schedule.

## How a version is decided

The version comes from the tag and is stamped into the build in memory. Nothing is committed before the release. After a stable release, the `finalize` job commits `chore(release): prepare vX.Y.Z` to `main` as the Release App, retrying a rebase up to five times, because `main` moves while the job runs.

Versions are calendar based (`YYYY.MMDD.N`). Package manifests get the same version with the month's leading zero dropped (`2026.0105.0` becomes `2026.105.0`), because semver forbids leading zeros. Keep this format: the existing tags use it.

This project lists no version files, so there is no finalize job: the tag is the version.

## One-time setup

1. Create a GitHub App with contents write on this repository. Store `RELEASE_APP_ID` and `RELEASE_APP_PRIVATE_KEY` as secrets.
2. Create an environment named `production` that admits only `main` and `v*` tags. Publishing and production deploys use it.
3. Register the trusted publisher (OIDC, no stored token) for the registry this project uses, naming workflow `release.yml` and environment `production`.
4. Optional: add `DISCORD_RELEASE_WEBHOOK_URL` for announcements.

## Cutting a stable release

1. Confirm the latest nightly is healthy.
2. Run the workflow with channel `stable` (or push the tag).
3. Watch `release`, the publish or deploy job, and `finalize`.

## Recovering

- A failed publisher is never cancelled by a newer run. Fix the cause and re-run the failed jobs.
- A release stuck as a draft holds no tag. Delete it and start again.
- If the finalize push fails five times, make the version bump by hand with `node .github/scripts/set-release-version.cjs X.Y.Z`.

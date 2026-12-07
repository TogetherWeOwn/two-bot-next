# Releases

`release.yml` cuts a CalVer version, `vYYYY.MMDD.N` (for example `v2026.1206.0`),
and publishes it as a GitHub Release. Deploys never create a version tag, and
crate versions in `Cargo.toml` are not release versions.

## Channels

- **Nightly** runs daily at 09:17 UTC (set the repository variable
  `PAUSE_NIGHTLY` to `true` to skip scheduled runs). It tags the latest commit
  on `main` as a prerelease, but only when `deploy-staging.yml` already
  succeeded for that exact commit. With no staging run it reports that and
  skips, not fails.
- **Stable** is a manual `release.yml` dispatch (`channel: stable`, which
  releases the commit of the latest nightly) or a pushed `vYYYY.MMDD.N` tag.
  It requires production to be serving that exact commit, read from `/readyz`
  `build_revision` (`scripts/digest_resolve.py`), so promote it with
  `deploy-production.yml` first.
- **Preview** is a manual dry-run channel that stays a draft and publishes
  nothing.

`release.yml` never deploys. It checks that the staging or production deploy it
describes already happened, runs the release quality and test jobs, then tags
and publishes. Notes come from the Conventional Commit subjects (squash-merged
PR titles) since the previous release.

## Deploys

A merge to `main` runs CI and does not deploy. Staging is a manual
`deploy-staging.yml` dispatch. Production deploys through
`deploy-production.yml`: a manual dispatch, or automatic promotion of a soaked,
green staging commit when it is enabled. See
[production-deploy.md](production-deploy.md).

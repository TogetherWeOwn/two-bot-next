# Releases

`release.yml` cuts a CalVer version, `vYYYY.MMDD.N` (for example `v2026.1206.0`),
and publishes it as a GitHub Release. Deploys never create a version tag, and
crate versions in `Cargo.toml` are not release versions.

## Channels

- **Nightly** is a prerelease of the approved commit on `main`.
- **Stable** releases a commit that a nightly already shipped. It requires production to be serving
  that exact commit, read from `/readyz` `build_revision` (`scripts/digest_resolve.py`), so promote
  it first. If `/readyz` is unreadable, the script falls
  back to the newest successful production Deployment record, which can name a
  different commit than the one serving traffic.

Both need an approved [release candidate](release-candidates.md) with the `publication` scope.
Nothing is published or announced on a schedule, a tag or a merge.

`release.yml` never deploys. It runs the release quality and test jobs, tags the approved commit,
publishes the approved notes, and announces the release. The notes list the pull requests since
the previous release.

## Deploys

A merge does not deploy production. Staging is a PR preview (label a PR `preview`). See
[production-deploy.md](production-deploy.md).

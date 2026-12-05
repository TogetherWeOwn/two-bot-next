# Container scan and release SBOMs

`check.yml` calls the same read-only `sbom.yml` used by releases, through
the `supply-chain` job ([`check.yml`](../.github/workflows/check.yml),
`supply-chain` job, `if: needs.job-inputs.outputs.supply != 'false'`). (The
reusable SBOM workflow was renamed from `supply-chain.yml` because main's
TOG-11810 fold uses that filename for the native pr-lint + gitleaks gate,
which has no `workflow_call` trigger.) It
builds the Dockerfile on GitHub-hosted `ubuntu-latest` in this public
repository (explicit selectors in [`sbom.yml`](../.github/workflows/sbom.yml);
see the [public runner contract](ci-security.md#public-hosted-runner-contract)), without
registry push or deployment,
then inventories the exact image and all packages in the workspace Cargo.lock
(including workspace, optional and development dependencies). The Rust BOM is
not a claim that every locked package is linked into the runtime executable.
The image BOM inventories OS/image packages; Rust binaries are not reliably
recoverable by image analysis, so the separate lockfile scan is intentional.

Both gates run in the `image` job and use SHA-pinned Trivy Action 0.36.0 with
Trivy v0.69.3 (see the `uses: aquasecurity/trivy-action@... # 0.36.0` pins
and `version: v0.69.3` in [`sbom.yml`](../.github/workflows/sbom.yml)). Before
checking out the source to scan, [`scripts/install-trivy.sh`](../scripts/install-trivy.sh)
downloads the Linux/amd64 archive directly from the pinned GitHub release and
checks its committed SHA-256 before extracting or executing the binary. Revalidate
that pin against both the release checksum file and GitHub asset digest when
bumping. Downloads require HTTPS (including redirects), allow at most three
redirects and two retries, and cap the archive at 100 MiB. Each attempt has a
10-second connect and 120-second total timeout; the whole retry sequence has a
360-second deadline (with a five-second kill grace). Curl errors and HTTP status
remain visible without logging signed redirect URLs or response bodies. A failed
download, checksum, extraction or version check publishes no PATH entry and fails
the job. All four pinned actions skip duplicate setup only after this install;
the runtime gate's failure-tolerant condition also requires a successful install.
The binary lives only in a fresh runner-temp directory; no shared cache is used.
Offline installer and wiring fixtures run through `scripts/ci/test_trivy_install.py`
in the existing `check` lane's Python discovery.

Both gates fail on HIGH/CRITICAL in OS and library dependencies,
**including unfixed findings**. A fresh vulnerability DB is downloaded by Trivy
on every run. No shared cache is written or read: the BuildKit GitHub-Actions
cache is disabled and every Trivy step sets `cache: false`, so a poisoned
cross-run DB or layer cache cannot make the gate pass. Scanner errors also
fail; no `continue-on-error` or blanket `ignore-unfixed` is allowed. The
`verify` job validates the handed-off BOMs and retains SBOMs and JSON findings
in the `supply-chain` Actions artifact for 14 days, including on a
vulnerability failure. The required `ci-ok` aggregate (`check.yml`, `ci-ok`
job) accepts a skipped `supply-chain` job only when the selector deselected
it (`supply=false`); a selected job that failed, was cancelled, or skipped
unexpectedly fails `ci-ok`, so scan failure cannot leave that merge check
green.

## Selection and `ci-ok` (selector is authoritative)

The `supply` output of `scripts/job-inputs.py` (the `job-inputs` job in
`check.yml`) decides whether the `supply-chain` job runs on a draft, a
behind pull request or a ready Markdown change eligible for affected checks.
The full suite includes the scan for other ready, up-to-date PR heads,
main pushes without verified tree reuse, the Sunday schedule, and manual
dispatch. An undecidable diff selects the scan.
On PRs the scan is selected by Rust sources (`crates/`, `src/`), `sql/`,
`.cargo/`, `tests/`, and `scripts/`. Each of those selects `rust`, except
`tests/voice_templates/` coverage and validator-test assets (`coverage.json`,
`test_validator.py`, plus docs-only `README.md`), which select no matrix job
and are validated by the check job's always-on voice-template step;
`corpus.json` and `validate.py` there still select `rust`, and `supply`
follows `rust` because Rust changes alter the shipped binary the scan
inventories. It is
also selected by dependency manifests (`Cargo.toml`, `Cargo.lock`, `deny.toml`,
`rust-toolchain.toml`, `migrations.lock`), the runtime image inputs
(`Dockerfile`, `.dockerignore`, which select `supply` directly),
`.github/workflows/**` (workflow edits revalidate everything), `deploy/`,
and the selectors or their regression suites themselves; any other
unrecognised path fails closed to full jobs. The only `.github/` files that
select nothing are `CODEOWNERS`, `dependabot.yml` and the PR template.
Docs-only and worker-UI-only PRs skip it. A draft can defer the scan when
GitHub confirms it is still an open draft at the event head and both Docker
contexts exclude the changed inputs. Both deferral rules check the event-base
diff of the scanned head and the common-ancestor diff of the tested merge.
The integration-test rule also checks the event-base diff of the tested merge.
Eligible diffs contain only allowlisted offline soak files or top-level Rust
integration-test sources in the `bot`, `core`, `discord`, and `store` test
trees. The command-reference generator input, nested helpers, fixtures,
manifests, deletions, and uncertain changes keep regular selection.
Integration-test deferral requires the reviewed scanner workflow, which
inventories the isolated lockfile and the built images. A change to that
workflow keeps the scan selected until the scanner inputs are reviewed and
the pinned blob in the selector is updated. `cargo-deny check all` continues
to run, and the ready-for-review run scans the lockfile and images.
The full policy lives in
`scripts/job-inputs.py`, which is authoritative when this guide and the
selector disagree.

Not every Markdown change deselects the scan: docs whose content is read by
PR-run code (for example `docs/parity.md`, `docs/cutover.md`,
`docs/commands.md`, `docs/configuration.md`, `docs/voice-rooms.md`,
`docs/metrics.md`, `docs/startup-diagnostics.md` and the other pinned inputs
listed in `scripts/job-inputs.py`) select `rust` (and therefore `supply`) or
`worker` as their readers require. Any deletion forces full jobs.

No job both checks out the untrusted `inputs.ref` and executes a local script
afterwards (CodeQL cache-poisoning gate). The `image` job runs the offline
fixtures from the trusted root checkout *before* the `source` checkout, then
builds, scans and hands the lockfile, provenance, BOMs, findings and the saved
image to the `verify` job through the short-lived `sbom-partial` artifact.
The handoff name carries the run ID and attempt (`sbom-partial-<run_id>-<run_attempt>`,
same scheme as the scanned image tag): v4 artifacts are immutable and same-named
uploads coexist, so a bare name lets a `rerun failed jobs` retry download the
previous attempt's BOMs/image instead of the current attempt's.
Validation, evidence and preflight run only in `verify`, which never checks
out `inputs.ref`.

## Exceptions

`.trivyignore.yaml` starts empty. Fix dependencies or upgrade base-image digests
before proposing an exception. Each narrowly scoped YAML vulnerability entry
must have `id`, an effective scope selector supported by the pinned scanner,
`statement` with reason and review evidence, and `expired_at` (at most 30 days).
A package/version/architecture in a statement is not selector enforcement;
OS findings without a package path cannot be scoped by inventing a file path.
Verify the approved scope and expiry with positive and negative selector tests
before activating an exception. A Code Reviewer must approve the exact SHA;
security exceptions also need CISO agreement. Do not ignore a whole severity,
a whole ecosystem or every unfixed finding. An expired exception restores the
gate. New findings must be triaged on the same PR, never bypassed to get green.

### Exact-tuple preflight (no acceptance, no suppression)

`scripts/vulnerability-preflight.py` binds the raw pinned-Trivy v0.69.3 image
report to the source SHA, immutable image ID, Debian 13.8/amd64 metadata (the
measured release of the digest-pinned distroless runtime) and complete, lossless
filesystem evidence (below). It checks each HIGH/CRITICAL finding against both
the scan inventory and the image's `status.d` package inventory, including PURL
package/version, architecture, distro and epoch. Duplicate qualifiers/rows,
missing/null PURLs, inventory mismatches and failed/partial evidence fail closed.
Trivy's normalized `Version` and `SrcVersion` are not full Debian binary/source
versions; the check uses installed versions and package IDs.

No tuple is accepted. The Bookworm conditional decision in
[CISO revision 3](/TOG/issues/TOG-11261#document-vulnerability-disposition)
(17 tuples expiring 2026-10-08) retired with the Bookworm runtime and does not
carry over to Debian 13 tuples. Every row is `not-accepted` with
`suppressed: false`, and `suppressed_count` is always 0. A new HIGH/CRITICAL
tuple keeps the gate red until a base-digest update fixes it or the CISO
re-dispositions it on that thread; any exception still follows the rules above.

CI retains `vulnerability-preflight.json` and its checksum, including after
failed image gates. Successful preflight means only that observations were
bound and classified; **it is not a vulnerability PASS**. Both Trivy gates,
their exit codes and the empty ignore file are unchanged.

## Exact-image applicability evidence

After the vulnerability gates, including when either fails, CI runs
`scripts/runtime-image-evidence.py` against the immutable image ID recorded with
the BOMs. The `supply-chain` artifact retains `runtime-image-evidence.json` and
its separate SHA-256 checksum. These diagnostic files are not release assets and
do not affect ignore selectors or waive findings.

Nothing executes inside the image: the distroless runtime has no shell, package
manager or `getcap`. The script creates one named, never-started container
(`--network none --no-healthcheck`), streams `docker export` of its merged
filesystem (120-second client timeout) and removes only that container
(30-second timeout), even after a failure. Only the daemon's exact
missing-container response for that name confirms absence after a failed
create; other cleanup errors or timeouts fail the job. Docker inspection does
not record image environment values.

From the exported tar stream, schema version 2 records:

- installed packages from `/var/lib/dpkg/status.d/<package>`: exactly one deb822
  paragraph per regular UTF-8 file, with `Package`, `Version` and `Architecture`,
  a file name equal to `Package` (or `Package:Arch`) and a `Status` that is absent
  or exactly `install ok installed`. A classic `/var/lib/dpkg/status`, duplicate,
  multi-paragraph, malformed, non-installed or empty inventories fail closed;
- SUID/SGID files, file capabilities (`security.capability` pax xattrs) and
  shells, package managers or privilege tools present on standard paths, with
  links resolved inside the image;
- the runtime binary's size, mode, owner, SHA-256, ELF interpreter and
  `DT_NEEDED` libraries, each resolved through image symlinks to a file and to
  its owning packages via `status.d/*.md5sums`. An unresolved library fails closed.

The report is written before export and again at the end, and is checksummed
even on failure. Failed export, cleanup or parsing leaves `complete: false` with
an explicit `collection_error` and a nonzero step. `complete: true` means the
filesystem was fully read, not that the vulnerability gates passed. Observations
of the scanned image do not prove production kernel, privilege or namespace
controls, or exploit reachability.

## Release and dry-run

When the production promote publishes a release, `release.yml` resolves the explicit Git tag ref
`refs/tags/vX.Y.Z` through the read-only Git API, peels annotated tags, and
checks out the resulting commit SHA, never an ambiguous same-named branch. It
rebuilds/scans that commit and attaches `rust-workspace.cdx.json`,
`container-image.cdx.json`, `SHA256SUMS`, `source-sha.txt` and `image-id.txt` to
that GitHub Release **only if both gates and inventory validation succeed**.
Before upload, checksums and source SHA must match the selected commit, and the
release tag is resolved again: a moved tag fails rather than receiving stale BOMs.
The source SHA and local image ID bind the files to this build. They do not
claim this image is the deployment's digest (there is no image push here).
An asset failure does not erase the published release; inspect the failed run
and use the explicit repair input below. Publication isn't atomic with
the tag; require the assets before treating the release as fully delivered.

```sh
# A PR the selector picks (see Selection above), plus every main push and
# scheduled run, gets check.yml's SBOM dry-run. A deselected PR skips the
# supply-chain job, so there is no supply-chain artifact to download.
# The 40-minute job has contents: read, no deploy secrets and no publishing path.
# No release workflow dispatch or pull_request_target is required.
# On a selected run that completes the handoff and reaches and passes SBOM
# inventory validation, inspect the supply-chain artifact: two nonempty
# CycloneDX BOMs, SHA256SUMS, source SHA/image ID, and both vulnerability reports.
gh run download <run-id> -n supply-chain -D <run-owned-scratch-directory>
# Repair assets on an existing stable release; rebuilds its tag, not current main.
gh workflow run release.yml --ref main -f release_tag=vX.Y.Z
```

Repair works only for a tag built at or after `9d064fa38` (#2004). `verify`
runs `--check-runtime` on every ref, so an older tag fails the zlib-free
composition check at the inventory step by design, with no per-tag waiver.
`v0.2.0` stays without SBOM assets; see `docs/releases.md`.

On a selected PR, the dry-run inventories the exact PR head SHA and records
source SHA and image ID before scanning; `verify` then validates lockfile
coverage and Debian image components and records SHA256SUMS after the image
vulnerability gates.
Image tags include the Actions run ID and attempt. No shared cache exists:
the image build uses no `cache-from`/`cache-to`, and Trivy caching is off
(`cache: false`), so per-run state lives only under `runner.temp`.
Cleanup removes only that run's image tag.
The separate container smoke job also uses a run/attempt-owned tag and binds
both runtime probes and deliberate budget failures to the build action's immutable
image output. This prevents another job's tag from changing the tested image;
it does not change either size budget or establish why a prior size check failed.
The optional release-workflow dry-run input also has no publication tag, even
if a release tag input is supplied; PR verification does not use that dispatch.
The repair path skips
tagging and replaces assets only after the full scan passes. Release
upload uses the short-lived Actions GITHUB_TOKEN with only `contents: write`;
all builder/scanner jobs have only `contents: read` and no repository credential
persisted in their checkout.

## Pins and maintenance

The builder is `rust:1.100-trixie` and the runtime is
`gcr.io/distroless/base-nossl-debian13:nonroot`, both pinned by multi-platform
index SHA-256; the full digests are in `Dockerfile`. Both are Debian 13, so the
binary links against the glibc it runs on. Dependabot's weekly `docker` updates
follow both
references. The distroless `nonroot` tag is unversioned: if no digest bump
arrives after a Debian point release, refresh the pin by hand. There is no
builder argument override, so a build arg cannot select an unpinned base.

On 2026-10-02 the runtime moved off Bookworm under the CEO's TOG-11974 scope
decision. Step A, `debian:trixie-slim` (13.7), still measured 48 HIGH rows over
11 CVEs with no CISO disposition. Step B, the distroless `cc-debian13` image,
measured 0 HIGH/CRITICAL with Trivy v0.69.3. CI re-measures every head; that
note is not a standing PASS.

The runtime uses `base-nossl-debian13` instead of `cc-debian13`. The `cc`
measurements above are prior evidence about a different image. On 2026-11-07,
[CI at source SHA `1eb520da611ae5a952fd85643b616f973336c4ae`](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/42418327142)
passed, including the [Trivy gates and SBOM generation](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/42418327142/job/128541182068),
[inventory verification](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/42418327142/job/128542889707)
and [container smoke](https://github.com/TogetherWeOwn/two-bot-next/actions/runs/42418327142/job/128541189930).
Those results measure that source SHA's dry-run image only; they do not establish
a pushed image's identity, staging-drill qualification or production acceptance,
and are not a standing PASS for later heads. Security review and the staging
drill / Release Manager gates remain.

The base-nossl runtime has seven base Debian packages (base-files,
ca-certificates, libc6, media-types, netbase, tzdata and tzdata-legacy). The
Dockerfile adds two more from the official Debian 13 repository, without apt
installation: `libgcc-s1` (only `libgcc_s.so.1`) and `gcc-14-base`. It copies
the `libgcc_s.so.1` library, the `libgcc-s1` and `gcc-14-base` copyright files
and truthful `dpkg-query -s` records into `/var/lib/dpkg/status.d/<package>`, so
the status.d inventory above lists nine packages. It ships no `zlib1g`,
`libz.so*`, `libssl`, `libzstd`, `libstdc++` or `libgomp`; no zlib is taken from
sid, forky or any other suite. The trusted `verify` job's use of
`scripts/runtime-image-evidence.py` is to require that the binary's `DT_NEEDED`
set is a subset of `libc.so.6`, `libm.so.6` and `libgcc_s.so.1`, that each
resolves inside the image, that no `libz` is present, and that the required
package records and SBOM entries exist. The Trivy HIGH/CRITICAL and unfixed
gates and the empty `.trivyignore.yaml` are unchanged.

The runtime has no shell, apt, dpkg or OpenSSL command. Trust data is the
base's own `ca-certificates` bundle at `/etc/ssl/certs/ca-certificates.crt`;
nothing else is installed or copied in except the release binary and the
`libgcc-s1`/`gcc-14-base` files above. The bot runs as uid/gid 65532 (`nonroot`) from
`/home/nonroot/two-bot`, and the exec-form `HEALTHCHECK` calls the binary's own
`--healthcheck`, so no shell is needed.

The container smoke job reads the binary and trust bundle with `docker cp` from
a never-started container and requires PEM data readable by any account. It
requires non-zero real, effective, saved and filesystem uids for PID 1 (via
`docker top`), and its only exec is the binary's `--healthcheck`. It checks only
that the non-root runtime can read the certificate data; it does not perform an
external TLS handshake. Incident triage has no in-image shell. Use `docker cp` or
`docker export` from the runtime image, or a distroless `debug-nonroot` variant
locally only; never deploy a debug variant. Operator-configured upload hooks
that need shell utilities are not supported in this image.

The Bookworm-only mount-package purge and the Trivy selector diagnostics
retired with the Bookworm runtime.

Offline regressions (no Cargo compile, Docker daemon or database access):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-supply-chain.py
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-runtime-image-evidence.py
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-vulnerability-preflight.py
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test_container_smoke.py
python3 scripts/test-docker-deps.py
node scripts/test-daily-digest.cjs
```

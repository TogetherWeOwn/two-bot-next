#!/usr/bin/env bash
# Build the release player from a git revision, with the production toolchain image.
# usage: build.sh <revision> <name>   (writes $WORK/bin/<name>)
# The bench CA replaces webpki-roots, so NNTune's client accepts the local servers.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
: "${WORK:?set WORK to a scratch directory outside the repository}"
revision=$(git -C "$repo" rev-parse --verify "$1^{commit}") name=$2

docker build -q -t experiment-3456-build --target build "$here" >/dev/null
mkdir -p "$WORK"/{bin,target,tls}
[ -f "$WORK/tls/ca.pem" ] || "$here/tls.sh" "$WORK/tls"
rm -rf "$WORK/src" && mkdir "$WORK/src"
# -m: fresh times, so cargo never takes one revision's files for the other's.
git -C "$repo" archive "$revision" | tar -xm -C "$WORK/src"
docker run --rm -u "$(id -u):$(id -g)" -w /app -e HOME=/tmp \
  -v "$WORK/src:/app" -v "$WORK/target:/target" -v "$WORK/tls/roots:/roots:ro" \
  -v "${CARGO_HOME:-$HOME/.cargo}/registry:/usr/local/cargo/registry" \
  -e CARGO_TARGET_DIR=/target -e CARGO_BUILD_JOBS="${JOBS:-8}" -e CARGO_PROFILE_RELEASE_STRIP=none -e AWS_LC_SYS_USE_SYSTEM=0 \
  experiment-3456-build cargo build --release -p music-worker --config 'patch.crates-io.webpki-roots.path="/roots"'
cp "$WORK/target/release/music-worker" "$WORK/bin/$name"
echo "$revision" > "$WORK/bin/$name.revision"
sha256sum "$WORK/bin/$name"

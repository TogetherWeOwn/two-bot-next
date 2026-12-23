#!/usr/bin/env bash
# Build the release player from a git revision, with the production toolchain image.
# usage: build.sh <revision> <name>         writes $WORK/bin/<name> and a line in $WORK/bin/builds.jsonl
#        build.sh <revision> <name> test    runs that revision's player tests instead
# Each run starts from an empty target folder. The build and the tests have no network.
# The bench CA replaces webpki-roots, so NNTune's client accepts the local servers.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
: "${WORK:?set WORK to a scratch directory outside the repository}"
revision=$(git -C "$repo" rev-parse --verify "$1^{commit}") name=$2

docker build -q -t experiment-3456-build --target build "$here" >/dev/null
mkdir -p "$WORK"/{bin,tls}
rm -rf "$WORK/target" && mkdir "$WORK/target"
[ -f "$WORK/tls/ca.pem" ] || "$here/tls.sh" "$WORK/tls"
rm -rf "$WORK/src" && mkdir "$WORK/src"
git -C "$repo" archive "$revision" | tar -x -C "$WORK/src"
mounts=()
in_builder() {
  docker run --rm --network none "${mounts[@]}" -u "$(id -u):$(id -g)" -w /app -e HOME=/tmp \
    -v "$WORK/src:/app" -v "$WORK/target:/target" -v "$WORK/tls/roots:/roots:ro" \
    -v "${CARGO_HOME:-$HOME/.cargo}/registry:/usr/local/cargo/registry" \
    -e CARGO_TARGET_DIR=/target -e CARGO_BUILD_JOBS="${JOBS:-8}" -e CARGO_PROFILE_RELEASE_STRIP=none -e AWS_LC_SYS_USE_SYSTEM=0 \
    experiment-3456-build cargo "$@"
}
if [ "${3:-}" = test ]; then
  mkdir -p "$WORK/src/wrangler/node_modules"
  mounts=(-v "$repo/wrangler/node_modules:/app/wrangler/node_modules:ro")
  in_builder test --offline --locked -p music-worker -p music-nntune
  exit
fi
in_builder build --release --offline -p music-worker --config 'patch.crates-io.webpki-roots.path="/roots"'
cp "$WORK/target/release/music-worker" "$WORK/bin/$name"
jq -nc --arg name "$name" --arg revision "$revision" --arg sha256 "$(sha256sum < "$WORK/bin/$name" | cut -d' ' -f1)" \
  --arg crates "$(git -C "$repo" rev-parse "$revision:crates")" --arg worker "$(git -C "$repo" rev-parse "$revision:wrangler/src")" \
  --arg lock "$(git -C "$repo" rev-parse "$revision:Cargo.lock")" --arg rustc "$(docker run --rm --network none experiment-3456-build rustc -V)" --argjson bytes "$(stat -c %s "$WORK/bin/$name")" \
  '{$name, $revision, $sha256, $bytes, trees: {$crates, "wrangler/src": $worker, "Cargo.lock": $lock}, rustc: $rustc}' | tee -a "$WORK/bin/builds.jsonl"

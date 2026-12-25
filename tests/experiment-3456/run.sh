#!/usr/bin/env bash
# Run one bench scenario on a private network. usage: run.sh <bench.mjs arguments>
# The player gets production's share of a machine (wrangler `basic`: 1/4 vCPU, 1 GiB) unless CPUS says otherwise.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
: "${WORK:?set WORK to a scratch directory outside the repository}"

[ -z "$(git -C "$repo" status --porcelain -- wrangler/src)" ] || { echo "the Worker source has local changes" >&2; exit 1; }
docker build -q -t experiment-3456-stage --target stage "$here" >/dev/null
[ -f "$WORK/libdave.so" ] || cc -shared -fPIC -O2 -o "$WORK/libdave.so" "$here/dave.c"
if [ ! -f "$WORK/audio/long.flac" ]; then
  mkdir -p "$WORK/audio"
  # Noise gives the encoder real work.
  tone='aevalsrc=0.3*sin(2*PI*220*t)+0.2*sin(2*PI*331*t)|0.3*sin(2*PI*221*t)+0.2*sin(2*PI*330*t):s=44100:d='
  for song in short:2 long:60; do
    ffmpeg -loglevel error -y -f lavfi -i "$tone${song#*:}" -f lavfi -i "anoisesrc=color=pink:amplitude=0.2:seed=3456:r=44100:d=${song#*:}" \
      -filter_complex 'amix=2:normalize=0' -ac 2 -sample_fmt s16 -fflags +bitexact -flags +bitexact "$WORK/audio/${song%:*}.flac"
  done
fi
[ -f "$WORK/hosts" ] || cat > "$WORK/hosts" <<'HOSTS'
127.0.0.1 localhost
162.159.1.1 gateway.discord.gg
162.159.1.2 bench.discord.media
162.159.1.4 api.nntune.com
162.159.1.5 stream.nntune.com
127.0.0.2 music.internal
HOSTS
touch "$WORK/turn.lock"

stage=experiment-3456-$$
trap 'docker rm -f "$stage" "$stage-player" >/dev/null 2>&1' EXIT
docker run -d --name "$stage" --network none --cap-add NET_ADMIN -w /bench \
  -v "$here:/bench:ro" -v "$repo:/repo:ro" -v "$WORK/tls:/tls:ro" -v "$WORK/audio:/audio:ro" -v "$WORK/hosts:/etc/hosts:ro" \
  -v "$WORK/turn.lock:/turn.lock" experiment-3456-stage sleep infinity >/dev/null
docker exec "$stage" sh -ec '
  for n in 1 2 3 4 5; do ip addr add 162.159.1.$n/32 dev lo; done
  ip link set lo mtu 1500 gso_max_size 1500 gso_max_segs 1
  tc qdisc add dev lo root handle 1: prio bands 4 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
  tc filter add dev lo parent 1: protocol ip prio 1 u32 match ip dst 162.159.1.5/32 flowid 1:4
  tc filter add dev lo parent 1: protocol ip prio 2 u32 match ip dst 162.159.1.0/24 flowid 1:3'
# Nothing here may reach the real services, so stop unless loopback is the only way out.
alone() {
  [ "$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$stage")" = none ] \
    && [ "$(docker exec "$stage" ls /sys/class/net)" = lo ] \
    && docker exec "$stage" sh -c 'ip -4 route show default; ip -6 route show default' | { ! grep -q .; } \
    && ! docker exec "$stage" ip route get 1.1.1.1 >/dev/null 2>&1
}
alone || { echo "the stage is not isolated" >&2; exit 1; }
docker run -d --name "$stage-player" --network "container:$stage" --cpus "${CPUS:-0.25}" --memory 1g -v "$here/launcher.mjs:/launcher.mjs:ro" \
  -v "$WORK/bin:/bin-under-test:ro" -v "$WORK/libdave.so:/opt/dave/lib/libdave.so:ro" -v "$WORK/hosts:/etc/hosts:ro" \
  -v "$WORK/tls/bundle.pem:/etc/ssl/certs/ca-certificates.crt:ro" \
  -v "$WORK/tls/ca.pem:/etc/cloudflare/certs/cloudflare-containers-ca.crt:ro" experiment-3456-stage node /launcher.mjs >/dev/null
until docker logs "$stage-player" 2>&1 | grep -q ready; do sleep 0.2; done
# Every timed sample is taken under the lock that all timing runs on the machine share. A caller may hold it already.
case $1 in
  refused | dropped | stopped) HELD='' ;; # counted, not timed
  *) if [ -z "${HELD:-}" ]; then
      exec 9>>"${LOCK:=/tmp/experiment-timing.lock}"
      flock 9
      HELD=$(date -u +%FT%TZ)
    fi ;;
esac
for name in "${@:4}"; do
  (cd "$WORK/bin" && jq -nc --arg name "$name" --arg sha256 "$(sha256sum < "$name" | cut -d' ' -f1)" --arg worker "$(git -C "$repo" rev-parse HEAD:wrangler/src)" \
    '{player: $name, $sha256, "wrangler/src": $worker, isolated: true}')
done
docker exec -e HELD="$HELD" "$stage" node --no-warnings --import /repo/wrangler/test/cloudflare-loader.mjs bench.mjs "$@"

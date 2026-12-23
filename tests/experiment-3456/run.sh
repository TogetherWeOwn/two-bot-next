#!/usr/bin/env bash
# Run one bench scenario on a private network. usage: run.sh <bench.mjs arguments>
# The player gets production's share of a machine (wrangler `basic`: 1/4 vCPU, 1 GiB) unless CPUS says otherwise.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
: "${WORK:?set WORK to a scratch directory outside the repository}"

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
cat > "$WORK/hosts" <<'HOSTS'
127.0.0.1 localhost
162.159.1.1 gateway.discord.gg
162.159.1.2 bench.discord.media
162.159.1.4 api.nntune.com
162.159.1.5 stream.nntune.com
127.0.0.2 music.internal
HOSTS
lock=${LOCK:-/tmp/experiment-timing.lock} # shared by every timing run on the machine
[ -e "$lock" ] || (umask 0; touch "$lock")

stage=experiment-3456-$$
trap 'docker rm -f "$stage" "$stage-player" >/dev/null 2>&1' EXIT
docker run -d --name "$stage" --network none --cap-add NET_ADMIN -w /bench \
  -v "$here:/bench:ro" -v "$repo:/repo:ro" -v "$WORK/tls:/tls:ro" -v "$WORK/audio:/audio:ro" -v "$WORK/hosts:/etc/hosts:ro" \
  -v "$lock:/timing.lock" experiment-3456-stage sleep infinity >/dev/null
docker exec "$stage" sh -ec '
  for n in 1 2 3 4 5; do ip addr add 162.159.1.$n/32 dev lo; done
  ip link set lo mtu 1500 gso_max_size 1500 gso_max_segs 1
  tc qdisc add dev lo root handle 1: prio bands 4 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
  tc filter add dev lo parent 1: protocol ip prio 1 u32 match ip dst 162.159.1.5/32 flowid 1:4
  tc filter add dev lo parent 1: protocol ip prio 2 u32 match ip dst 162.159.1.0/24 flowid 1:3'
docker run -d --name "$stage-player" --network "container:$stage" --cpus "${CPUS:-0.25}" --memory 1g -v "$here/launcher.mjs:/launcher.mjs:ro" \
  -v "$WORK/bin:/bin-under-test:ro" -v "$WORK/libdave.so:/opt/dave/lib/libdave.so:ro" -v "$WORK/hosts:/etc/hosts:ro" \
  -v "$WORK/tls/bundle.pem:/etc/ssl/certs/ca-certificates.crt:ro" \
  -v "$WORK/tls/ca.pem:/etc/cloudflare/certs/cloudflare-containers-ca.crt:ro" experiment-3456-stage node /launcher.mjs >/dev/null
until docker logs "$stage-player" 2>&1 | grep -q ready; do sleep 0.2; done
docker exec "$stage" node --no-warnings --import /repo/wrangler/test/cloudflare-loader.mjs bench.mjs "$@"

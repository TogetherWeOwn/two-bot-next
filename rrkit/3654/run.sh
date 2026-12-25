#!/bin/bash
# usage: run.sh setup | build REV | suite REV | parse | tls | lint
set -uo pipefail
K=$(cd "$(dirname "$0")" && pwd); W=$HOME/w3654; HEAD=78ece30ef660a4069c4d2f16cedb56e4953982ad; PAR=0162cca1a3afd8b82a310aa18e4dd5f06790418f
export CARGO_TERM_COLOR=never PATH=/usr/local/cargo/bin:$HOME/.cargo/bin:$PATH
bin(){ cat $W/bin-$1; }
case $1 in
setup)
  . rrkit/env.sh; mkdir -p $W; co $W/parent 3649; co $W/head 3654; co $W/clean 3654; cd $W/head
  for r in parent head; do npm ci --prefix ../$r/wrangler --omit=dev --ignore-scripts --no-audit --no-fund >/dev/null 2>&1; echo "npm $r $?"; done
  # Same tests on both: the head's tests and fixture over the parent, plus the review tests.
  M=crates/music-worker
  cp ../head/$M/src/tests.rs ../parent/$M/src/tests.rs; cp ../head/$M/tests/fixtures/voice.rs ../parent/$M/tests/fixtures/voice.rs
  for r in head parent; do cat $K/review_tests.rs >> ../$r/$M/src/tests.rs; mkdir -p ../$r/$M/examples; cp $K/review_parse.rs ../$r/$M/examples/; echo "$r $(git -C ../$r rev-parse HEAD)"; done
  echo "files that differ between the two test trees:"; diff -rq ../parent/$M ../head/$M; cat ../head/rust-toolchain.toml;;
build) cd $W/$2; cargo test -p music-worker --lib --examples --locked --no-run 2>&1 | tail -4
  find $PWD/target/debug/build/music-worker -type f -perm -u+x -name 'music_worker-*' ! -name '*.*' > $W/bin-$2; cargo build -q -p music-worker --example review_parse --locked; ls -l target/debug/examples/review_parse >/dev/null && ln -sf target/debug/examples/review_parse ex; cat $W/bin-$2;;
suite) cd $W/$2/crates/music-worker; $(bin $2) > $W/suite-$2.log 2>&1; echo "== $2 exit=$?"; grep -E "panicked|left:|right:|FAILED|test result|channel_path|discord_media" -A1 $W/suite-$2.log;;
parse) python3 $K/corpus.py > $W/corpus
  for r in parent head; do $W/$r/ex < $W/corpus > $W/out-$r & done; wait
  python3 $K/judge.py $W/corpus $W/out-parent $W/out-head;;
tls)
  mkdir -p $W/tls; cd $W/tls; rm -rf case-*
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=review CA" -keyout ca.key -out ca.pem 2>/dev/null
  mk(){ openssl req -newkey rsa:2048 -nodes -subj "/CN=$1" -keyout $1.key -out $1.csr 2>/dev/null; printf "subjectAltName=DNS:$2\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n" > $1.x; openssl x509 -req -in $1.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile $1.x -out $1.pem 2>/dev/null; }
  mk good '*.discord.media'; mk wrong 'other.example'
  for n in $(seq 1 13); do echo "127.0.1.$n c-$n.discord.media"; done | sudo tee -a /etc/hosts >/dev/null
  go(){ # n rev port cert suffix trust
    d=$W/tls/case-$1; mkdir -p $d; touch $d/backend; h=c-$1.discord.media
    sudo python3 $K/tlsproxy.py 127.0.1.$1 $3 $4.pem $4.key $d/backend > $d/wire 2>&1 & sleep 2
    ( [ $6 = yes ] && export SSL_CERT_FILE=$W/tls/ca.pem; export REVIEW_ENDPOINT=$h$5 REVIEW_BACKEND=$d/backend; timeout 25 $(bin $2) review_tls_wire --ignored --nocapture > $d/out 2>&1 )
    sleep 0.3; { echo "== $2 endpoint=$h$5 listener=$3/$4 trusted=$6"; grep -E "REVIEW|panicked" $d/out; grep -E "WIRE|Error" $d/wire || echo "WIRE (no connection)"; } > $d/report; }
  I=/123456789012345678; n=0
  for r in parent head; do for c in "443 :443$I" "443 :443" "443 " "2048 :2048$I" "2048 :2048"; do set -- $c; n=$((n+1)); go $n $r $1 good "${2:-}" yes & done; done
  go 11 head 443 good :443$I no & go 12 head 443 wrong :443$I yes & go 13 head 443 plain :443$I yes &
  sleep 12; for n in $(seq 1 13); do for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s case-$n/report ] && break; sleep 1; done; cat case-$n/report; done; sudo pkill -f [t]lsproxy.py;;
full) cd $W/$2; cargo test -p music-worker --locked --no-fail-fast > $W/full-$2.log 2>&1; echo "full $2 exit=$?"; grep -E '^test result|FAILED$' $W/full-$2.log;;
lint) cd $W/clean; cargo fmt --all -- --check && echo fmt ok; cargo clippy -p music-worker --all-targets --all-features --locked -- -D warnings 2>&1 | tail -3;;
esac

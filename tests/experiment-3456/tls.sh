#!/usr/bin/env bash
# A throwaway CA and one server certificate for the bench hosts, plus the CA as a webpki-roots crate.
set -euo pipefail
out=$1 && mkdir -p "$out/roots/src" && cd "$out"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -subj /CN=bench-ca \
  -addext basicConstraints=critical,CA:TRUE -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=bench -keyout server.key -out server.csr 2>/dev/null
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 -out server.pem 2>/dev/null \
  -extfile <(printf 'subjectAltName=DNS:gateway.discord.gg,DNS:*.discord.media,DNS:api.nntune.com,DNS:stream.nntune.com,DNS:music.internal\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n')
# The public roots stay in the bundle, so loading it costs the player what it costs in production.
cat /etc/ssl/certs/ca-certificates.crt ca.pem > bundle.pem
cat > roots/Cargo.toml <<'TOML'
[package]
name = "webpki-roots"
version = "1.0.11"
edition = "2021"

[dependencies]
pki-types = { package = "rustls-pki-types", version = "1.8" }
TOML
node -e '
const der = new (require("crypto").X509Certificate)(require("fs").readFileSync("ca.pem")).raw;
const read = (at) => { // one DER element: [tag, content start, end]
  let start = at + 2, size = der[at + 1];
  if (size & 0x80) { const n = size & 0x7f; size = der.readUIntBE(start, n); start += n; }
  return [der[at], start, start + size];
};
let at = read(read(0)[1])[1]; // certificate > tbsCertificate
const fields = [];
while (fields.length < 7) { const field = read(at); if (field[0] !== 0xa0) fields.push(field); at = field[2]; }
const list = ([, start, end]) => [...der.subarray(start, end)].join(",");
const [, , , , subject, key] = fields; // serial, algorithm, issuer, validity, subject, key
console.log(`use pki_types::{Der, TrustAnchor};
pub const TLS_SERVER_ROOTS: &[TrustAnchor<\x27static>] = &[TrustAnchor {
    subject: Der::from_slice(&[${list(subject)}]),
    subject_public_key_info: Der::from_slice(&[${list(key)}]),
    name_constraints: None,
}];`);' > roots/src/lib.rs

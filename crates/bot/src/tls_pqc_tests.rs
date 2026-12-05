//! Hybrid post-quantum key exchange guard for the bot's own TLS clients.
//!
//! Every outbound rustls client in the bot (twilight gateway and REST,
//! hyper-rustls connectors, reqwest) builds its `ClientConfig` from the
//! process-wide provider that [`super::ensure_crypto_provider`] installs, and
//! sqlx builds its Postgres config from `aws_lc_rs::default_provider()`. These
//! tests pin that provider to aws-lc-rs with X25519MLKEM768 offered first and
//! classic X25519 kept as the fallback, and fail if `ring` returns.

use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, NamedGroup, RootCertStore, ServerConfig,
    ServerConnection, SignatureScheme,
};

/// RFC 8410 section 10.3 example Ed25519 key (public test vector, PKCS#8).
const RFC8410_ED25519_PKCS8: [u8; 48] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
    0xd4, 0xee, 0x72, 0xdb, 0xf9, 0x13, 0x58, 0x4a, 0xd5, 0xb6, 0xd8, 0xf1, 0xf7, 0x69, 0xf8, 0xad,
    0x3a, 0xfe, 0x7c, 0x28, 0xcb, 0xf1, 0xd4, 0xfb, 0xe0, 0x97, 0xa8, 0x8f, 0x44, 0x75, 0x58, 0x42,
];

/// Server side: records the `supported_groups` of each ClientHello it sees.
#[derive(Debug)]
struct RecordingResolver {
    key: Arc<CertifiedKey>,
    offered: Mutex<Vec<Vec<NamedGroup>>>,
}

impl ResolvesServerCert for RecordingResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let groups = hello.named_groups().unwrap_or_default().to_vec();
        self.offered.lock().expect("offered lock").push(groups);
        Some(Arc::clone(&self.key))
    }
}

/// Client side: the only part of the production config the test replaces.
/// Certificate trust does not influence the key-exchange groups offered.
#[derive(Debug)]
struct AcceptTestServer;

impl ServerCertVerifier for AcceptTestServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

fn group_names(provider: &CryptoProvider) -> Vec<NamedGroup> {
    provider
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect()
}

/// The production client config: `ClientConfig::builder()` on the provider
/// `ensure_crypto_provider` installs, as hyper-rustls, twilight and the
/// executor build it. Only roots and the verifier differ (test server).
fn production_client() -> ClientConnection {
    super::ensure_crypto_provider();
    let mut config = ClientConfig::builder()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    config
        .dangerous()
        .set_certificate_verifier(Arc::new(AcceptTestServer));
    let name = ServerName::try_from("gateway.discord.test").expect("server name");
    ClientConnection::new(Arc::new(config), name).expect("client connection")
}

fn local_server(provider: CryptoProvider) -> (ServerConnection, Arc<RecordingResolver>) {
    let key = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            RFC8410_ED25519_PKCS8.to_vec(),
        )))
        .expect("ed25519 test key");
    let resolver = Arc::new(RecordingResolver {
        // The client verifier accepts any chain, so a placeholder DER suffices.
        key: Arc::new(CertifiedKey::new(
            vec![CertificateDer::from(vec![0x30, 0x00])],
            key,
        )),
        offered: Mutex::new(Vec::new()),
    });
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("server protocol versions")
        .with_no_client_auth()
        .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>);
    let server = ServerConnection::new(Arc::new(config)).expect("server connection");
    (server, resolver)
}

/// Drive both ends in memory until the handshake completes.
fn handshake(client: &mut ClientConnection, server: &mut ServerConnection) {
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            return;
        }
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).expect("client write");
        }
        let mut input = wire.as_slice();
        while !input.is_empty() {
            server.read_tls(&mut input).expect("server read");
            server.process_new_packets().expect("server handshake");
        }
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).expect("server write");
        }
        let mut input = wire.as_slice();
        while !input.is_empty() {
            client.read_tls(&mut input).expect("client read");
            client.process_new_packets().expect("client handshake");
        }
    }
    panic!("TLS handshake did not complete");
}

#[test]
fn production_client_hello_offers_x25519mlkem768_first() {
    let mut client = production_client();
    let (mut server, resolver) = local_server(aws_lc_rs::default_provider());
    handshake(&mut client, &mut server);

    let offered = resolver.offered.lock().expect("offered lock").clone();
    assert_eq!(offered.len(), 1, "one ClientHello, no HelloRetryRequest");
    let groups = &offered[0];
    assert_eq!(
        groups.first(),
        Some(&NamedGroup::X25519MLKEM768),
        "{groups:?}"
    );
    assert!(
        groups.contains(&NamedGroup::X25519),
        "classic fallback offered: {groups:?}"
    );
    assert_eq!(
        client
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        Some(NamedGroup::X25519MLKEM768)
    );
}

#[test]
fn classic_only_server_still_connects_over_x25519() {
    let mut classic = aws_lc_rs::default_provider();
    classic.kx_groups = vec![aws_lc_rs::kx_group::X25519];
    let mut client = production_client();
    let (mut server, resolver) = local_server(classic);
    handshake(&mut client, &mut server);

    let offered = resolver.offered.lock().expect("offered lock").clone();
    assert_eq!(offered[0].first(), Some(&NamedGroup::X25519MLKEM768));
    assert_eq!(
        client
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        Some(NamedGroup::X25519)
    );
    assert_eq!(
        server
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        Some(NamedGroup::X25519)
    );
}

#[test]
fn process_provider_is_aws_lc_rs_with_hybrid_first() {
    super::ensure_crypto_provider();
    let installed = CryptoProvider::get_default().expect("process provider installed");
    let groups = group_names(installed);
    // ring has no ML-KEM group, so a ring provider fails both checks.
    assert_eq!(groups, group_names(&aws_lc_rs::default_provider()));
    assert_eq!(
        groups.first(),
        Some(&NamedGroup::X25519MLKEM768),
        "{groups:?}"
    );
    assert!(groups.contains(&NamedGroup::X25519), "{groups:?}");
}

/// `cargo tree` on the resolved dependency graph, run from the repository root.
fn cargo_tree(args: &[&str]) -> String {
    let output = std::process::Command::new(env!("CARGO"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .arg("tree")
        .arg("--locked")
        .args(args)
        .output()
        .expect("run cargo tree");
    assert!(
        output.status.success(),
        "cargo tree {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("cargo tree output is UTF-8")
}

/// Each crate that carries rustls features must resolve `prefer-post-quantum`
/// on its own: `-p` limits feature unification to that package, so the bot
/// crate's own feature cannot mask a dropped carrier.
#[test]
fn standalone_crates_resolve_prefer_post_quantum_on_rustls() {
    for package in [
        "two-bot-core",
        "two-bot-sqlx",
        "two-bot-discord",
        "two-bot-cutover",
        "music-nntune",
        "music-worker",
    ] {
        let tree = cargo_tree(&[
            "-p",
            package,
            "-e",
            "normal,build",
            "-i",
            "rustls",
            "--depth",
            "0",
            "--format",
            "{p} {f}",
        ]);
        // A host-only copy (proc macros) may lack the feature; the target copy
        // must carry it, with aws_lc_rs and without ring.
        let lines: Vec<&str> = tree.lines().filter(|l| l.starts_with("rustls ")).collect();
        assert!(!lines.is_empty(), "{package}: no rustls resolved: {tree}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("prefer-post-quantum") && l.contains("aws_lc_rs")),
            "{package}: rustls lost prefer-post-quantum standalone: {tree}"
        );
        assert!(
            lines.iter().all(|l| l
                .rsplit(' ')
                .next()
                .is_some_and(|f| !f.split(',').any(|f| f == "ring"))),
            "{package}: rustls gained a ring feature: {tree}"
        );
    }
}

/// `ring` must never be built for any target or feature (rustls, hyper-rustls,
/// sqlx, reqwest): with both providers built, sqlx silently prefers ring and
/// rustls stops picking a crate-feature default. The lockfile may still list
/// `ring` as rustls-webpki's unbuilt optional dependency, so assert on the
/// resolved graph (`cargo tree -i ring` is empty), not on lockfile text, in
/// the main workspace and the separate fuzz workspace.
#[test]
fn resolved_graphs_never_build_ring() {
    for manifest in ["Cargo.toml", "fuzz/Cargo.toml"] {
        let mut args = vec!["--manifest-path", manifest, "-i", "ring"];
        args.extend(["--all-features", "--target", "all"]);
        if manifest == "Cargo.toml" {
            args.push("--workspace");
        }
        let tree = cargo_tree(&args);
        assert!(tree.trim().is_empty(), "{manifest}: ring is built:\n{tree}");
    }
}

/// rustls itself must stay locked on aws-lc-rs and never gain `ring`.
#[test]
fn lockfiles_lock_rustls_on_aws_lc_rs_without_ring() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    for lock in ["Cargo.lock", "fuzz/Cargo.lock"] {
        let path = format!("{root}/{lock}");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}"));
        let rustls: Vec<&str> = text
            .split("[[package]]")
            .filter(|package| package.trim_start().starts_with("name = \"rustls\"\n"))
            .collect();
        assert!(!rustls.is_empty(), "{lock} has no rustls");
        for package in rustls {
            assert!(
                package.contains("\"aws-lc-rs"),
                "{lock}: rustls without aws-lc-rs"
            );
            assert!(
                !package.contains("\"ring"),
                "{lock}: rustls depends on ring again"
            );
        }
    }
}

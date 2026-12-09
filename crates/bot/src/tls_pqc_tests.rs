//! Hybrid post-quantum key exchange guard for the bot's own TLS clients.
//!
//! Every outbound rustls client in the bot (twilight gateway and REST,
//! hyper-rustls connectors, reqwest) builds its `ClientConfig` from the
//! process-wide provider that [`super::ensure_crypto_provider`] installs, and
//! sqlx builds its Postgres config from `aws_lc_rs::default_provider()`. These
//! tests pin that provider to aws-lc-rs with X25519MLKEM768 offered first and
//! classic X25519 kept as the fallback, and fail if `ring` returns.

/// `cargo tree` on the resolved dependency graph, run from the repository root.
fn cargo_tree_output(args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .arg("tree")
        .arg("--locked")
        .args(args)
        .output()
        .expect("run cargo tree")
}

fn cargo_tree(args: &[&str]) -> String {
    let output = cargo_tree_output(args);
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
        // `cargo tree -i` accepts an unknown `-p` and falls back to the default
        // members (the bot's unified graph), so prove the package exists first.
        let root = cargo_tree(&["-p", package, "--depth", "0"]);
        assert!(
            root.starts_with(&format!("{package} v")),
            "{package}: no such workspace package: {root}"
        );
        // `no-proc-macro` drops the host copy of rustls that sqlx's macros
        // build, leaving only the copy linked into the crate itself.
        let tree = cargo_tree(&[
            "-p",
            package,
            "-e",
            "normal,build,no-proc-macro",
            "-i",
            "rustls",
            "--depth",
            "0",
            "--format",
            "{p} {f}",
        ]);
        let lines: Vec<&str> = tree.lines().filter(|l| l.starts_with("rustls ")).collect();
        assert!(!lines.is_empty(), "{package}: no rustls resolved: {tree}");
        for line in lines {
            let features: Vec<&str> = line.rsplit(' ').next().unwrap_or("").split(',').collect();
            assert!(
                features.contains(&"prefer-post-quantum") && features.contains(&"aws_lc_rs"),
                "{package}: rustls lost prefer-post-quantum standalone: {line}"
            );
            assert!(
                !features.contains(&"ring"),
                "{package}: rustls gained a ring feature: {line}"
            );
        }
    }
}

/// `ring` must never be built for any target or feature (rustls, hyper-rustls,
/// sqlx, reqwest): with both providers built, sqlx silently prefers ring and
/// rustls stops picking a crate-feature default. The lockfile may still list
/// `ring` as rustls-webpki's unbuilt optional dependency, so assert on the
/// resolved graph (`cargo tree -i ring` is empty), not on lockfile text, in
/// the main workspace and the separate fuzz workspace. Once `ring` leaves the
/// lockfile altogether, cargo reports that no package matches, which also passes.
#[test]
fn resolved_graphs_never_build_ring() {
    for manifest in ["Cargo.toml", "fuzz/Cargo.toml"] {
        let mut args = vec!["--manifest-path", manifest, "-i", "ring"];
        args.extend(["--all-features", "--target", "all"]);
        if manifest == "Cargo.toml" {
            args.push("--workspace");
        }
        let output = cargo_tree_output(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            assert!(
                stderr.contains("did not match any packages"),
                "{manifest}: cargo tree failed: {stderr}"
            );
            continue;
        }
        let tree = String::from_utf8_lossy(&output.stdout);
        assert!(tree.trim().is_empty(), "{manifest}: ring is built:\n{tree}");
    }
}

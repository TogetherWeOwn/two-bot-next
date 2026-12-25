//! Isolated child processes keep boot configuration out of sibling tests.
use super::*;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::RwLock,
};
use two_bot_core::{Config, Secret};

const PROBE: &str = "RETENTION_BOOT_PROBE";
const PROBE_TEST: &str = "retention_runtime_tests::boot::isolated_boot_probe";

#[test]
fn boot_registers_safe_modes_and_parks_invalid_disabled_or_missing_database() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure retention boot fixtures"
        );
        eprintln!("SKIP retention boot database fixture: TWO_TEST_DATABASE_URL not set");
        return;
    };
    two_bot_testsupport::guard_database_url(&url).expect("guard bootstrap before child process");
    let mut children = Vec::new();
    for mode in [
        "missing",
        "dry-run",
        "execute",
        "off",
        "invalid",
        "execute:missing-db",
        "execute:invalid-db",
        "execute:missing-token",
        "execute:missing-guild",
    ] {
        let (setting, probe) = mode.split_once(':').unwrap_or((mode, mode));
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .args([PROBE_TEST, "--exact", "--nocapture"])
            .env(PROBE, probe)
            .env("TWO_TEST_DATABASE_URL", &url)
            .env("TWO_DATABASE_TLS", "local-only")
            .env("DISCORD_API_BASE", "not a REST origin");
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        if setting != "missing" {
            command.env(crate::retention_jobs::MODE_SETTING, setting);
        }
        let child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run isolated retention boot probe");
        children.push((mode, child));
    }
    let outputs: Vec<_> = children
        .into_iter()
        .map(|(mode, child)| {
            let output = child
                .wait_with_output()
                .expect("run isolated retention boot probe");
            (mode, output)
        })
        .collect();
    for (mode, output) in outputs {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "boot mode {mode} failed:\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("running 1 test"),
            "boot mode {mode}: {stdout}"
        );
        assert!(
            stderr.contains("retention boot probe completed"),
            "boot mode {mode}: {stderr}"
        );
    }
}

async fn readiness(address: std::net::SocketAddr) -> Value {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket
        .write_all(b"GET /readyz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    let (_, body) = response
        .split_once("\r\n\r\n")
        .expect("HTTP readiness response");
    serde_json::from_str(body).expect("readiness JSON")
}

#[tokio::test]
async fn isolated_boot_probe() {
    let Ok(mode) = std::env::var(PROBE) else {
        return;
    };
    let db = database::database()
        .await
        .expect("child bootstrap supplied");
    database::seed(db.pool()).await;
    let before = database::snapshot(db.pool()).await;
    let mut fixture_url = format!("postgres://agent_test:@agent-testdb:5432/{}", db.name());
    two_bot_testsupport::guard_database_url(&fixture_url).unwrap();
    crate::gateway::ensure_crypto_provider();
    if mode == "invalid-db" {
        fixture_url = "invalid".into();
    }
    let config = Config {
        discord_token: (mode != "missing-token").then(|| Secret::new("fixture".to_owned())),
        database_url: (mode != "missing-db").then(|| Secret::new(fixture_url)),
        guild_id: (mode != "missing-guild").then_some(2222),
        listen_addr: "127.0.0.1:0".into(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, _) = watch::channel(false);
    let gateway = server::SharedState::new(
        Arc::new(RwLock::new(crate::gateway::GatewayState::Unconfigured)),
        None,
    );
    let shutdown = stop.clone();
    // Without a token or a server no gateway ever says which servers it is in.
    let connected = mode == "execute";
    let membership = if connected {
        Membership::outside_every_server()
    } else {
        Membership::default()
    };
    let owner = tokio::spawn(async move {
        website_jobs::serve(
            &config,
            listener,
            gateway,
            shutdown,
            None,
            Arc::new(std::sync::OnceLock::new()),
            None,
            None,
            None,
            crate::voice_snapshot::new_shared_cache(),
            Arc::new(membership),
        )
        .await
    });
    let parked = mode.ends_with("-db") || matches!(mode.as_str(), "off" | "invalid");
    let observed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let response = readiness(address).await;
            let jobs = &response["jobs"];
            assert_eq!(jobs["voice_heat"]["parked"], mode != "execute");
            assert_eq!(jobs["retention_unqueued"].is_object(), mode == "execute");
            assert_eq!(jobs["rank"]["parked"], true, "malformed REST");
            let entry = &jobs["retention"];
            assert!(
                entry.is_object(),
                "retention must be registered in real readiness, even when parked: {response}"
            );
            assert_eq!(entry["parked"], parked);
            if parked || !entry["last_success"].is_null() {
                break entry.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("boot must invoke retention within bounded startup jitter");
    if parked {
        assert_eq!(observed["running"], false);
        assert!(observed["last_start"].is_null());
        assert!(observed["last_success"].is_null());
    } else {
        assert!(!observed["last_start"].is_null());
        assert!(!observed["last_success"].is_null());
    }
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(10), owner)
        .await
        .expect("boot owner must join retention shutdown")
        .unwrap()
        .unwrap();
    assert!(
        TcpStream::connect(address).await.is_err(),
        "shutdown closes HTTP owner"
    );
    let after = database::snapshot(db.pool()).await;
    if matches!(mode.as_str(), "execute" | "missing-token" | "missing-guild") {
        assert_ne!(
            after, before,
            "actual boot must invoke destructive work only on the disposable fixture"
        );
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_guild_purge_queue")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let complete: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_deletion_requests WHERE status = 'completed' AND receipt_id IS NOT NULL").fetch_one(db.pool()).await.unwrap();
        assert_eq!((pending, complete), (i64::from(!connected), 1));
    } else {
        assert_eq!(
            after, before,
            "default/dry/invalid/off/missing-db boot cannot delete"
        );
    }
    db.close().await.unwrap();
    eprintln!("retention boot probe completed");
}

//! Loopback acceptance: probe and echo against each other on 127.0.0.1.
//!
//! - Discovery reports the probe's egress address as the echo sees it.
//! - A short RTT run over loopback loses nothing.
//! - Without an echo, discovery fails cleanly and the run still completes
//!   with loss numbers (exit 0 in the binary, `Ok` here).
//! - Duplicates and stray packets never inflate the receipt count.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use two_bot_voice_probe::runner::{run_echo_on, run_probe, EchoStats, ProbeConfig};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn short_probe(echo: SocketAddr) -> ProbeConfig {
    ProbeConfig {
        drain: Duration::from_millis(200),
        discovery_attempts: 2,
        discovery_timeout: Duration::from_millis(200),
        duration: Duration::from_secs(1),
        rate_per_sec: 10,
        ..ProbeConfig::new(echo.to_string())
    }
}

async fn spawn_echo() -> (
    SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<EchoStats>,
) {
    let socket = UdpSocket::bind(loopback(0)).await.unwrap();
    let addr = socket.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        run_echo_on(socket, async move {
            shutdown_rx.await.ok();
        })
        .await
        .unwrap()
    });
    (addr, shutdown_tx, handle)
}

#[tokio::test]
async fn loopback_discovery_reports_egress() {
    let (addr, shutdown, echo) = spawn_echo().await;

    let evidence = run_probe(&short_probe(addr)).await.unwrap();

    shutdown.send(()).ok();
    let stats = echo.await.unwrap();
    assert!(evidence.discovery_ok);
    let egress = evidence.observed_egress.unwrap();
    assert!(egress.starts_with("127.0.0.1:"), "egress was {egress}");
    assert!(stats.discovery_replies >= 1);
}

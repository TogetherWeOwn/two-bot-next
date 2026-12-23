//! Today's way to run more servers: one bot process each. Runs inside the box.

use crate::world;
use anyhow::{ensure, Context, Result};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

/// Bots that may boot at once. A boot costs far more than a minute of traffic.
const BOOTING: usize = 8;
const BOOT_LIMIT: Duration = Duration::from_secs(120);

fn start(server: u64, bot: &str, logs: &str, database: &str) -> Result<Child> {
    let log = std::fs::File::create(format!("{logs}/bot-{server}.log"))?;
    Command::new(bot)
        .env_clear()
        .env("DISCORD_TOKEN", world::token(server))
        .env("GUILD_ID", world::guild(server).to_string())
        .env("DATABASE_URL", database)
        .env("TWO_DATABASE_TLS", "local-only")
        .env("DISCORD_GATEWAY_URL", format!("ws://{}", world::GATEWAY))
        .env("DISCORD_API_BASE", format!("http://{}", world::REST))
        .env("LISTEN_ADDR", address(server))
        .env("LOG_FORMAT", "json")
        // Production's settings from wrangler.toml, plus voice so voice events do their real work.
        .env("TWO_RETENTION_MODE", "execute")
        .env("V12_EFFECTIVE_AT", "2026-12-02T10:21:42Z")
        .env("TWO_VOICE", "1")
        .envs(
            std::env::vars()
                .filter(|(name, _)| name.starts_with("MALLOC_") || name.starts_with("TOKIO_")),
        )
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start bot {server}"))
}

fn address(server: u64) -> String {
    format!("127.0.0.1:{}", 10_000 + server)
}

async fn is_ready(server: u64) -> Result<bool> {
    let mut stream = TcpStream::connect(address(server)).await?;
    stream
        .write_all(b"GET /readyz HTTP/1.1\r\nhost: bot\r\nconnection: close\r\n\r\n")
        .await?;
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).await?;
    Ok(reply.starts_with(b"HTTP/1.1 200"))
}

pub async fn run(servers: u64, bot: &str, logs: &str, database: &str) -> Result<()> {
    let mut bots = Vec::new();
    let mut waiting: Vec<(u64, tokio::time::Instant)> = Vec::new();
    // Each bot repeats its cleanup every 15 minutes from its own start, so bots started together
    // also clean up together.
    let start_every = Duration::from_millis(match std::env::var("START_EVERY_MS") {
        Ok(text) => text.parse()?,
        Err(_) => 0,
    });
    let mut next_start = tokio::time::Instant::now();
    while (bots.len() as u64) < servers || !waiting.is_empty() {
        while waiting.len() < BOOTING
            && (bots.len() as u64) < servers
            && next_start <= tokio::time::Instant::now()
        {
            let server = bots.len() as u64;
            bots.push(start(server, bot, logs, database)?);
            next_start = tokio::time::Instant::now() + start_every;
            waiting.push((server, tokio::time::Instant::now()));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut still = Vec::new();
        for (server, since) in waiting {
            if !is_ready(server).await.unwrap_or(false) {
                ensure!(
                    since.elapsed() < BOOT_LIMIT,
                    "bot {server} was not ready in {BOOT_LIMIT:?}"
                );
                ensure!(
                    bots[server as usize].try_wait()?.is_none(),
                    "bot {server} stopped while booting"
                );
                still.push((server, since));
            }
        }
        waiting = still;
    }
    println!("ready {servers}");
    let mut running: futures_util::stream::FuturesUnordered<_> = bots
        .iter_mut()
        .enumerate()
        .map(|(server, bot)| async move { (server, bot.wait().await) })
        .collect();
    while let Some((server, status)) = futures_util::StreamExt::next(&mut running).await {
        println!("stopped {server} {status:?}");
    }
    Ok(())
}

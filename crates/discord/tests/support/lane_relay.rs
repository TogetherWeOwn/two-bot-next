//! Stop a worker right after PostgreSQL has done one of its statements about the
//! send lane. The worker does not get the answer, so it has not sent anything yet.

#[path = "wire.rs"]
mod wire;

use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use sqlx::postgres::{PgConnectOptions, PgSslMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use wire::{read_frame, read_until_ready};

struct Stop {
    nth: usize,
    done: AtomicUsize,
    reached: Notify,
    go_on: Notify,
}

pub struct LaneRelay {
    options: PgConnectOptions,
    stop: Arc<Stop>,
    _open: JoinSet<()>,
}

impl LaneRelay {
    /// `nth` counts from one. The commit of a statement about the lane counts too.
    pub async fn start(database: &PgConnectOptions, nth: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("its number").port();
        let server = (database.get_host().to_owned(), database.get_port());
        let stop = Arc::new(Stop {
            nth,
            done: AtomicUsize::new(0),
            reached: Notify::new(),
            go_on: Notify::new(),
        });
        let mut open = JoinSet::new();
        let at = Arc::clone(&stop);
        open.spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(&server).await.expect("PostgreSQL");
                connections.spawn(relay(client, server, Arc::clone(&at)));
            }
        });
        let options = database.clone().host("127.0.0.1").port(port);
        Self {
            options: options.ssl_mode(PgSslMode::Disable),
            stop,
            _open: open,
        }
    }

    /// How the worker reaches the database.
    pub fn options(&self) -> PgConnectOptions {
        self.options.clone()
    }

    /// The statement is done, and the worker waits for its answer.
    pub async fn reached(&self) {
        self.stop.reached.notified().await;
    }

    pub fn go_on(&self) {
        self.stop.go_on.notify_one();
    }
}

/// Ends when the worker is gone. PostgreSQL then rolls an open transaction back.
async fn relay(client: TcpStream, server: TcpStream, stop: Arc<Stop>) -> std::io::Result<()> {
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;
    let (mut client, mut server) = (BufReader::new(client), BufReader::new(server));
    let length = client.read_u32().await?;
    let mut startup = length.to_be_bytes().to_vec();
    startup.resize(length as usize, 0);
    client.read_exact(&mut startup[4..]).await?;
    server.write_all(&startup).await?;
    client
        .write_all(&read_until_ready(&mut server).await?)
        .await?;

    let mut about_lane = HashSet::new();
    // Since the last BEGIN or COMMIT.
    let mut asked_lane = false;
    loop {
        let (mut request, mut counts) = (Vec::new(), false);
        loop {
            let frame = read_frame(&mut client).await?;
            request.extend_from_slice(&frame.raw);
            match frame.tag {
                b'P' if frame.text(1).contains("discord_send_admission") => {
                    about_lane.insert(frame.text(0));
                }
                b'B' if about_lane.contains(&frame.text(1)) => {
                    counts = true;
                    asked_lane = true;
                }
                b'Q' => {
                    counts = asked_lane && frame.text(0).starts_with("COMMIT");
                    asked_lane = false;
                    break;
                }
                b'S' => break,
                b'X' => return server.write_all(&request).await,
                _ => {}
            }
        }
        server.write_all(&request).await?;
        let reply = read_until_ready(&mut server).await?;
        if counts && stop.done.fetch_add(1, Ordering::SeqCst) + 1 == stop.nth {
            stop.reached.notify_one();
            tokio::select! {
                () = stop.go_on.notified() => {}
                _ = client.read_u8() => return Ok(()),
            }
        }
        client.write_all(&reply).await?;
    }
}

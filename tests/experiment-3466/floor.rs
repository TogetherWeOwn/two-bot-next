use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = vec![0x81, 0x80 | 126, (body.len() >> 8) as u8, body.len() as u8, 0, 0, 0, 0];
    out.extend_from_slice(body);
    out
}

fn gateway() -> std::io::Result<()> {
    let mut socket = TcpStream::connect("127.0.0.1:9999")?;
    socket.write_all(
        b"GET /?v=10&encoding=json&compress=zlib-stream HTTP/1.1\r\nHost: g\r\nUpgrade: websocket\r\n\
          Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\r\n",
    )?;
    let mut buffer = [0u8; 4096];
    let _ = socket.read(&mut buffer)?;
    socket.write_all(&frame(br#"{"op":2,"d":{"token":"t","intents":0,"properties":{}}}"#))?;
    let every = Duration::from_millis(41_250);
    let mut next = Instant::now() + every;
    loop {
        let left = next.saturating_duration_since(Instant::now());
        if left.is_zero() {
            socket.write_all(&frame(br#"{"op":1,"d":2}"#))?;
            next += every;
            continue;
        }
        socket.set_read_timeout(Some(left))?;
        if matches!(socket.read(&mut buffer), Ok(0)) {
            return Ok(());
        }
    }
}

fn main() {
    let listener = TcpListener::bind("0.0.0.0:8080").unwrap();
    std::thread::spawn(|| loop {
        let _ = gateway();
        std::thread::sleep(Duration::from_millis(200));
    });
    for stream in listener.incoming().flatten() {
        let mut stream = stream;
        let mut buffer = [0u8; 1024];
        let _ = stream.read(&mut buffer);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
    }
}

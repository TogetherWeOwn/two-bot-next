//! Read the messages of a PostgreSQL connection.

use tokio::io::AsyncReadExt;

pub struct Frame {
    pub tag: u8,
    pub raw: Vec<u8>,
}

impl Frame {
    pub fn text(&self, skip: usize) -> String {
        self.raw[5..]
            .split(|byte| *byte == 0)
            .nth(skip)
            .map(|text| String::from_utf8_lossy(text).into_owned())
            .unwrap_or_default()
    }
}

pub async fn read_frame(stream: &mut (impl AsyncReadExt + Unpin)) -> std::io::Result<Frame> {
    let mut head = [0; 5];
    stream.read_exact(&mut head).await?;
    let length = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut raw = head.to_vec();
    raw.resize(length + 1, 0);
    stream.read_exact(&mut raw[5..]).await?;
    Ok(Frame { tag: head[0], raw })
}

/// Everything the server says up to its next `ReadyForQuery`.
pub async fn read_until_ready(
    stream: &mut (impl AsyncReadExt + Unpin),
) -> std::io::Result<Vec<u8>> {
    let mut reply = Vec::new();
    loop {
        let frame = read_frame(stream).await?;
        reply.extend_from_slice(&frame.raw);
        if frame.tag == b'Z' {
            return Ok(reply);
        }
    }
}

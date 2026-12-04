use std::{io, sync::Arc, time::Duration};

use music_core::queue::Track;
use music_nntune::{Client, Playback};
use tokio::{
    runtime::Handle,
    sync::{mpsc::Sender, Mutex},
    time::sleep,
};
use two_bot_music_audio::RangeReader;

use crate::{playback::encode, Failure};

struct Ranges<F> {
    load: F,
    offset: u64,
    bytes: Vec<u8>,
    total: u64,
}

impl<F> RangeReader for Ranges<F>
where
    F: FnMut(u64) -> io::Result<(Vec<u8>, u64)> + Send + Sync,
{
    fn byte_len(&self) -> u64 {
        self.total
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if offset >= self.total {
            return Ok(0);
        }
        if !(self.offset..self.offset + self.bytes.len() as u64).contains(&offset) {
            let (bytes, total) = (self.load)(offset)?;
            if total != self.total {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.offset = offset;
            self.bytes = bytes;
        }
        let bytes = &self.bytes[(offset - self.offset) as usize..];
        let count = bytes.len().min(buffer.len());
        buffer[..count].copy_from_slice(&bytes[..count]);
        Ok(count)
    }
}

/// Runs on the blocking pool because the FLAC reader needs synchronous random access.
pub fn track(client: Arc<Client>, track: &Track, output: Sender<Vec<u8>>) -> Result<(), Failure> {
    let runtime = Handle::current();
    let playback = Arc::new(Mutex::new(Playback::new(client)));
    let maintain = async || {
        playback
            .lock()
            .await
            .maintain()
            .await
            .map_err(|_| Failure::Audio)
    };
    let run = || {
        let (bytes, total) = runtime.block_on(async {
            let mut play = playback.lock().await;
            play.advance(track).await.map_err(|_| Failure::Audio)?;
            play.read(0).await.map_err(|_| Failure::Audio)
        })?;
        let reader = playback.clone();
        let running = output.clone();
        let handle = runtime.clone();
        let ranges = Ranges {
            load: move |offset| {
                if running.is_closed() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                handle
                    .block_on(reader.blocking_lock().read(offset))
                    .map_err(|_| io::ErrorKind::Other.into())
            },
            offset: 0,
            bytes,
            total,
        };
        encode(ranges, |packet| {
            runtime.block_on(async {
                let permit = loop {
                    maintain().await?;
                    tokio::select! {
                        ready = output.reserve() => break ready,
                        () = sleep(Duration::from_secs(1)) => {}
                    }
                };
                Ok(permit.map(|permit| permit.send(packet)).is_ok())
            })
        })?;
        runtime.block_on(async {
            while !output.is_closed() && output.capacity() != output.max_capacity() {
                maintain().await?;
                sleep(Duration::from_millis(100)).await;
            }
            Ok(())
        })
    };
    let result = if output.is_closed() { Ok(()) } else { run() };
    let result = if output.is_closed() { Ok(()) } else { result };
    let mut play = playback.blocking_lock();
    let ended = runtime.block_on(play.stop()).map_err(|_| Failure::Audio);
    result.and(ended)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_reads_incremental_ranges_and_encodes_the_fixture_once() {
        let flac = include_bytes!("../../music-audio/tests/fixtures/tone-44100.flac");
        let total = flac.len() as u64;
        let reader = Ranges {
            load: |offset: u64| {
                let offset = offset as usize;
                let end = (offset + 137).min(flac.len());
                Ok((flac[offset..end].to_vec(), total))
            },
            offset: 0,
            bytes: Vec::new(),
            total,
        };
        let mut frames = Vec::new();
        encode(reader, |packet| {
            frames.push(packet);
            Ok(true)
        })
        .unwrap();
        assert_eq!(frames, crate::playback::synthetic_opus().unwrap());
        assert!(!frames.is_empty());
    }
}

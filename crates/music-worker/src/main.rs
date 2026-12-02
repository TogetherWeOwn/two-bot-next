use std::{io, time::Duration};

use axum::response::IntoResponse;
use music_worker::{gateway, Failure};
use tokio::time::timeout;
use two_bot_core::Secret;
use two_bot_music_audio::{OpusEncoder, Playback, RangeReader, FRAME_SAMPLES, MAX_PACKET_BYTES};

struct Fixture;

const FLAC: &[u8] = include_bytes!("../../music-audio/tests/fixtures/tone-44100.flac");

impl RangeReader for Fixture {
    fn byte_len(&self) -> u64 {
        FLAC.len() as u64
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let source = FLAC.get(offset as usize..).unwrap_or_default();
        let len = source.len().min(buffer.len());
        buffer[..len].copy_from_slice(&source[..len]);
        Ok(len)
    }
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    tracing_subscriber::fmt()
        .with_env_filter("off,music_worker=info")
        .json()
        .init();
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    let run = std::env::var("MUSIC_STAGING_RUN_ID").map_err(|_| Failure::Config)?;
    let run = axum::http::HeaderValue::try_from(run).map_err(|_| Failure::Config)?;
    let (publish, receipt) = tokio::sync::watch::channel(None);
    tokio::spawn(async move {
        let result = play_fixture().await;
        match result {
            Ok(frames) => tracing::info!(
                opus_frames_sent = frames,
                "synthetic staging playback sent self-deafened"
            ),
            Err(reason) => tracing::error!(?reason, "music staging playback aborted"),
        }
        publish.send_replace(Some(result));
    });
    let app = axum::Router::new().route(
        "/receipt",
        axum::routing::get(move || async move {
            let mut receipt = receipt;
            match receipt
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|seen| *seen)
            {
                Some(Ok(frames)) => (
                    [("x-music-run-id", run)],
                    axum::Json(serde_json::json!({"self_deaf": true, "opus_frames_sent": frames})),
                )
                    .into_response(),
                _ => (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    [("x-music-run-id", run)],
                )
                    .into_response(),
            }
        }),
    );
    axum::serve(listener, app).await?;
    Ok(())
}

async fn play_fixture() -> Result<usize, Failure> {
    let snowflake = |key| {
        std::env::var(key)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(Failure::Config)
    };
    let guild = snowflake("MUSIC_STAGING_GUILD_ID")?;
    let channel = snowflake("MUSIC_STAGING_CHANNEL_ID")?;
    let application = snowflake("MUSIC_STAGING_APPLICATION_ID")?;
    let token =
        Secret::new(std::env::var("MUSIC_STAGING_DISCORD_TOKEN").map_err(|_| Failure::Config)?);
    let opus = synthetic_opus()?;
    timeout(
        Duration::from_secs(75),
        gateway::play(guild, channel, application, &token, &opus),
    )
    .await
    .map_err(|_| Failure::Timeout)?
}

fn synthetic_opus() -> Result<Vec<Vec<u8>>, Failure> {
    let mut playback = Playback::open(Fixture).map_err(|_| Failure::Audio)?;
    let mut chunk = Vec::new();
    let mut pcm = Vec::new();
    while playback.read(&mut chunk).map_err(|_| Failure::Audio)? {
        pcm.extend_from_slice(&chunk);
    }
    let mut encoder = OpusEncoder::new(96_000).map_err(|_| Failure::Audio)?;
    let mut opus = Vec::new();
    let mut frame = [0.0; FRAME_SAMPLES];
    let mut packet = [0; MAX_PACKET_BYTES];
    for samples in pcm.chunks(FRAME_SAMPLES) {
        frame.fill(0.0);
        frame[..samples.len()].copy_from_slice(samples);
        let len = encoder
            .encode(&mut frame, &mut packet)
            .map_err(|_| Failure::Audio)?;
        opus.push(packet[..len].to_vec());
    }
    if opus.is_empty() {
        return Err(Failure::Audio);
    }
    Ok(opus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_flac_yields_bounded_opus_frames() {
        let frames = synthetic_opus().unwrap();
        assert_eq!(frames.len(), 55);
        assert!(frames
            .iter()
            .all(|frame| (1..=MAX_PACKET_BYTES).contains(&frame.len())));
    }
}

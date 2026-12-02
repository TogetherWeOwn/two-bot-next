use std::{future::Future, io, time::Duration};

use axum::http::{HeaderValue, StatusCode};
use futures_util::FutureExt;
use music_worker::{gateway, Failure, LOG_FILTER};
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
        .with_env_filter(LOG_FILTER)
        .json()
        .init();
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    let run = std::env::var("MUSIC_STAGING_RUN_ID").map_err(|_| Failure::Config)?;
    let run = HeaderValue::try_from(run).map_err(|_| Failure::Config)?;
    let playback = play_fixture(|key| std::env::var(key).ok());
    axum::serve(listener, receipt_app(run, playback)).await?;
    Ok(())
}

fn receipt_app(
    run: HeaderValue,
    playback: impl Future<Output = Result<usize, Failure>> + Send + 'static,
) -> axum::Router {
    let playback =
        playback.inspect(|result| tracing::info!(?result, "music staging playback finished"));
    let playback = tokio::spawn(playback)
        .map(|result| result.unwrap_or(Err(Failure::Gateway)))
        .shared();
    axum::Router::new().route(
        "/receipt",
        axum::routing::get(move || async move {
            let response = playback
                .await
                .map(|frames| {
                    axum::Json(serde_json::json!({"self_deaf": true, "opus_frames_sent": frames}))
                })
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
            ([("x-music-run-id", run)], response)
        }),
    )
}

async fn play_fixture(env: impl Fn(&str) -> Option<String>) -> Result<usize, Failure> {
    let snowflake = |key| {
        env(key)
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(Failure::Config)
    };
    let guild = snowflake("MUSIC_STAGING_GUILD_ID")?;
    let channel = snowflake("MUSIC_STAGING_CHANNEL_ID")?;
    let application = snowflake("MUSIC_STAGING_APPLICATION_ID")?;
    let token = Secret::new(env("MUSIC_STAGING_DISCORD_TOKEN").ok_or(Failure::Config)?);
    let opus = synthetic_opus()?;
    // libdave requires the MLS signaling calls to stay on one native thread.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                timeout(
                    Duration::from_secs(75),
                    gateway::play(guild, channel, application, &token, &opus),
                )
                .await
                .map_err(|_| Failure::Timeout)?
            })
    })
    .await
    .map_err(|_| Failure::Gateway)?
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
    Ok(opus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn receipt_reports_success_and_refuses_invalid_playback() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        let run = HeaderValue::from_static("attempt-1");
        let invalid = play_fixture(|_| Some("0".into())).await;
        let cases = [
            (Ok(55), StatusCode::OK),
            (invalid, StatusCode::SERVICE_UNAVAILABLE),
        ];
        for (result, status) in cases {
            let request = Request::get("/receipt").body(Body::empty()).unwrap();
            let app = receipt_app(run.clone(), async move { result });
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["x-music-run-id"], run);
            if status.is_success() {
                let body = to_bytes(response.into_body(), 256).await.unwrap();
                let receipt: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(receipt["self_deaf"], true);
                assert_eq!(receipt["opus_frames_sent"], 55);
            }
        }
    }

    #[test]
    fn synthetic_flac_yields_bounded_opus_frames() {
        let frames = synthetic_opus().unwrap();
        assert_eq!(frames.len(), 55);
        assert!(frames
            .iter()
            .all(|frame| (1..=MAX_PACKET_BYTES).contains(&frame.len())));
    }
}

use std::{future::Future, io, time::Duration};

use axum::http::{HeaderValue, StatusCode};
use futures_util::FutureExt;
use music_worker::{gateway, Failure, Stats, LOG_FILTER};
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
    // MusicBot.launch's contract; the receipt echoes the epoch it was launched for.
    let epoch = std::env::var("MUSIC_EPOCH").map_err(|_| Failure::Config)?;
    let epoch = HeaderValue::try_from(epoch).map_err(|_| Failure::Config)?;
    let playback = play_fixture(|key| std::env::var(key).ok());
    axum::serve(listener, receipt_app(epoch, playback)).await?;
    Ok(())
}

/// `None` counters: the measurement was lost, so the receipt reports them as null.
type Played = (Result<usize, Failure>, Option<Stats>);

/// Serves one playback's receipt. Failures still report their counters.
fn receipt_app(
    epoch: HeaderValue,
    playback: impl Future<Output = Played> + Send + 'static,
) -> axum::Router {
    let playback =
        playback.inspect(|played| tracing::info!(?played, "music staging playback finished"));
    let playback = tokio::spawn(playback)
        .map(|played| played.unwrap_or((Err(Failure::Gateway), None)))
        .shared();
    axum::Router::new().route(
        "/receipt",
        axum::routing::get(move || async move {
            let (result, stats) = playback.await;
            let status = result.map_or(StatusCode::SERVICE_UNAVAILABLE, |_| StatusCode::OK);
            let receipt = serde_json::json!({
                "self_deaf": true, "opus_frames_sent": result.unwrap_or(0),
                "close_4017": stats.map(|stats| stats.close_4017),
                "media_datagrams": stats.map(|stats| stats.media_datagrams),
            });
            (status, [("x-music-epoch", epoch)], axum::Json(receipt))
        }),
    )
}

async fn play_fixture(env: impl Fn(&str) -> Option<String>) -> Played {
    let snowflake = |key| {
        env(key)
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(Failure::Config)
    };
    let prepared = (|| {
        let guild = snowflake("MUSIC_GUILD_ID")?;
        let channel = snowflake("MUSIC_CHANNEL_ID")?;
        let token = Secret::new(env("MUSIC_DISCORD_TOKEN").ok_or(Failure::Config)?);
        Ok((guild, channel, token, synthetic_opus()?))
    })();
    let (guild, channel, token, opus) = match prepared {
        Ok(prepared) => prepared,
        // Nothing connected yet, so zero is a measurement.
        Err(failure) => return (Err(failure), Some(Stats::default())),
    };
    // libdave requires the MLS signaling calls to stay on one native thread.
    tokio::task::spawn_blocking(move || {
        let mut stats = Stats::default();
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(Failure::from)
            .and_then(|runtime| {
                runtime.block_on(async {
                    timeout(
                        Duration::from_secs(75),
                        gateway::play(guild, channel, &token, &opus, &mut stats),
                    )
                    .await
                    .map_err(|_| Failure::Timeout)?
                })
            });
        (result, (!stats.unobserved).then_some(stats))
    })
    .await
    .unwrap_or((Err(Failure::Gateway), None))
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
    async fn receipt_reports_counters_for_success_and_failure() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        let epoch = HeaderValue::from_static("7");
        let invalid = play_fixture(|_| Some("0".into())).await;
        assert!(matches!(invalid, (Err(Failure::Config), _)));
        let counted = Stats {
            close_4017: 1,
            media_datagrams: 2,
            unobserved: false,
        };
        let unavailable = serde_json::Value::Null;
        let cases = [
            (
                (Ok(55), Some(Stats::default())),
                StatusCode::OK,
                55,
                0.into(),
                0.into(),
            ),
            (
                (Err(Failure::Socket), Some(counted)),
                StatusCode::SERVICE_UNAVAILABLE,
                0,
                1.into(),
                2.into(),
            ),
            (
                (Err(Failure::Gateway), None),
                StatusCode::SERVICE_UNAVAILABLE,
                0,
                unavailable.clone(),
                unavailable,
            ),
        ];
        for (played, status, frames, closes, media) in cases {
            let (closes, media): (serde_json::Value, serde_json::Value) = (closes, media);
            let request = Request::get("/receipt").body(Body::empty()).unwrap();
            let app = receipt_app(epoch.clone(), async move { played });
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["x-music-epoch"], epoch);
            let body = to_bytes(response.into_body(), 256).await.unwrap();
            let receipt: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(receipt["self_deaf"], true);
            assert_eq!(receipt["opus_frames_sent"], frames);
            assert_eq!(receipt["close_4017"], closes);
            assert_eq!(receipt["media_datagrams"], media);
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

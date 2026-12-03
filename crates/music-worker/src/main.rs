use std::future::Future;

use axum::http::{HeaderValue, StatusCode};
use futures_util::FutureExt;
use music_worker::{
    playback::{play_fixture, Played},
    Failure, LOG_FILTER,
};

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
    let playback = play_fixture(|key| std::env::var(key).ok(), |config| config);
    axum::serve(listener, receipt_app(epoch, playback)).await?;
    Ok(())
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use music_worker::Stats;
    use serde_json::json;

    #[tokio::test]
    async fn receipt_reports_counters_for_success_and_failure() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        let epoch = HeaderValue::from_static("7");
        let counted = Some(Stats {
            close_4017: 1,
            media_datagrams: 2,
            unobserved: false,
        });
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        let cases = [
            ((Ok(55), counted), StatusCode::OK, 55, json!(1), json!(2)),
            (
                (Err(Failure::Gateway), None),
                unavailable,
                0,
                json!(null),
                json!(null),
            ),
        ];
        for (played, status, frames, closes, media) in cases {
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
}

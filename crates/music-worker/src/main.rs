use std::future::Future;

use axum::http::{HeaderValue, StatusCode};
use futures_util::FutureExt;
use music_worker::{
    playback::{listen, play_fixture, Played},
    Failure, LOG_FILTER,
};

mod now_playing;
mod session;

#[tokio::main]
async fn main() -> Result<(), Failure> {
    tracing_subscriber::fmt()
        .with_env_filter(LOG_FILTER)
        .json()
        .init();
    // The qualification listener runs on the CI runner, not behind MusicBot: no receipt server.
    if std::env::var("MUSIC_ROLE").as_deref() == Ok("listen") {
        let line = listener_line(listen(|key| std::env::var(key).ok()).await);
        std::io::Write::write_all(&mut std::io::stdout().lock(), line.as_bytes())?;
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    // MusicBot.launch's contract; the receipt echoes the epoch it was launched for.
    let epoch = std::env::var("MUSIC_EPOCH").map_err(|_| Failure::Config)?;
    let epoch = valid_epoch(&epoch).ok_or(Failure::Config)?;
    let qualification = std::env::var("MUSIC_QUALIFICATION");
    if !matches!(qualification.as_deref(), Ok("1" | "saturation")) {
        return session::serve(listener, epoch, |name| std::env::var(name).ok()).await;
    }
    let playback = play_fixture(|key| std::env::var(key).ok());
    let eager = qualification.as_deref() == Ok("1");
    axum::serve(listener, receipt_app(epoch, playback, eager)).await?;
    Ok(())
}

/// The one line the workflow's gate reads from the listener's stdout.
fn listener_line((result, stats): Played) -> String {
    let stats = stats.as_ref();
    let line = serde_json::json!({"listener": {
        "ok": result.is_ok(), "failure": result.err().map(|failure| format!("{failure:?}")),
        "media_datagrams": stats.map(|stats| stats.media_datagrams),
        "close_4017": stats.map(|stats| stats.close_4017),
        "joins_heard": stats.map(|stats| stats.heard_ssrcs.len()),
        "heard_ssrcs": stats.map(|stats| &stats.heard_ssrcs),
    }});
    format!("{line}\n")
}

/// A positive decimal of at most 16 digits, as `MusicBot`'s heartbeat accepts.
fn valid_epoch(raw: &str) -> Option<HeaderValue> {
    let digits = (1..=16).contains(&raw.len()) && raw.bytes().all(|byte| byte.is_ascii_digit());
    if !digits || raw.starts_with('0') {
        return None;
    }
    HeaderValue::from_str(raw).ok()
}

/// Serves one playback's receipt. Failures still report their counters.
fn receipt_app(
    epoch: HeaderValue,
    playback: impl Future<Output = Played> + Send + 'static,
    eager: bool,
) -> axum::Router {
    let playback = playback.inspect(|(result, stats)| {
        tracing::info!(
            ?result,
            measured = stats.is_some(),
            "music staging playback finished"
        );
    });
    let playback = async move {
        tokio::spawn(playback)
            .await
            .unwrap_or((Err(Failure::Gateway), None))
    }
    .shared();
    // Saturation starts all three fixtures from their receipt requests, once every container is ready.
    if eager {
        tokio::spawn(playback.clone());
    }
    axum::Router::new().route(
        "/receipt",
        axum::routing::get(move || async move {
            let (result, stats) = playback.await;
            let stats = stats.as_ref();
            let status = result.map_or(StatusCode::SERVICE_UNAVAILABLE, |_| StatusCode::OK);
            let receipt = serde_json::json!({
                "self_deaf": true, "opus_frames_sent": result.unwrap_or(0),
                "failure": result.err().map(|failure| format!("{failure:?}")),
                "close_4017": stats.map(|stats| stats.close_4017),
                "media_datagrams": stats.map(|stats| stats.media_datagrams),
                "ssrc": stats.and_then(|stats| stats.ssrc),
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
    async fn saturation_waits_for_receipt_before_starting_the_fixture() {
        use tower::ServiceExt;

        let (started, mut observed) = tokio::sync::oneshot::channel();
        let app = receipt_app(
            HeaderValue::from_static("7"),
            async move {
                started.send(()).unwrap();
                (Ok(55), None)
            },
            false,
        );
        tokio::task::yield_now().await;
        assert!(matches!(
            observed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let response = app
            .oneshot(
                axum::http::Request::get("/receipt")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(observed.try_recv(), Ok(()));
    }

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
            ssrc: Some(12),
            ..Stats::default()
        });
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        let zero = Some(Stats::default());
        let cases = [
            (
                (Ok(55), counted),
                StatusCode::OK,
                55,
                json!(1),
                json!(2),
                json!(12),
            ),
            (
                (Err(Failure::Config), zero),
                unavailable,
                0,
                json!(0),
                json!(0),
                json!(null),
            ),
            (
                (Err(Failure::Gateway), None),
                unavailable,
                0,
                json!(null),
                json!(null),
                json!(null),
            ),
        ];
        for (played, status, frames, closes, media, ssrc) in cases {
            let request = Request::get("/receipt").body(Body::empty()).unwrap();
            let app = receipt_app(epoch.clone(), async move { played }, false);
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["x-music-epoch"], epoch);
            let body = to_bytes(response.into_body(), 256).await.unwrap();
            let receipt: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(receipt["self_deaf"], true);
            assert_eq!(receipt["opus_frames_sent"], frames);
            assert_eq!(receipt["failure"].is_null(), status == StatusCode::OK);
            // `get`: a missing key must not pass as an explicit null.
            assert_eq!(receipt.get("close_4017"), Some(&closes));
            assert_eq!(receipt.get("media_datagrams"), Some(&media));
            assert_eq!(receipt.get("ssrc"), Some(&ssrc));
        }
    }

    #[test]
    fn listener_line_is_one_json_line_with_its_counters() {
        let stats = Stats {
            media_datagrams: 3,
            heard_ssrcs: vec![5, 9],
            ..Stats::default()
        };
        let heard: serde_json::Value =
            serde_json::from_str(&listener_line((Ok(0), Some(stats)))).unwrap();
        let expected = json!({"ok": true, "failure": null, "media_datagrams": 3, "close_4017": 0, "joins_heard": 2, "heard_ssrcs": [5, 9]});
        assert_eq!(heard, json!({"listener": expected}));
        let lost = listener_line((Err(Failure::Gateway), None));
        assert!(lost.ends_with("}\n") && lost.matches('\n').count() == 1);
        let lost: serde_json::Value = serde_json::from_str(&lost).unwrap();
        assert_eq!(lost["listener"]["failure"], "Gateway");
        assert!(lost["listener"]["media_datagrams"].is_null());
    }

    #[test]
    fn epoch_must_be_a_positive_decimal() {
        assert_eq!(valid_epoch("7").unwrap(), "7");
        assert!(valid_epoch("9999999999999999").is_some());
        for raw in ["", "0", "07", "-1", "1.5", "x", "12345678901234567"] {
            assert!(valid_epoch(raw).is_none(), "{raw}");
        }
    }
}

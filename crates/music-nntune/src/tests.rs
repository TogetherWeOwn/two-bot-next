use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[path = "fixtures/replay.rs"]
mod replay;

#[tokio::test]
async fn saturated_pool_and_canary_requests() {
    let tape = replay::load();
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| {
            client.with_stream(
                "https://stream.nntune.com",
                Some(("fixture-id", "fixture-access")),
            )
        })
        .unwrap();
    let frames = Mutex::new(tape.requests.clone().into_iter());
    let sessions = Mutex::new(HashMap::new());
    client.capture = Some(Box::new(move |request| {
        let frame = frames.lock().unwrap().next().unwrap();
        let auth = &request.headers()[header::AUTHORIZATION];
        assert!(auth.is_sensitive());
        for (name, value) in [
            ("cf-access-client-id", "fixture-id"),
            ("cf-access-client-secret", "fixture-access"),
        ] {
            let header = request.headers().get(name);
            if request.url().host_str() == Some("api.nntune.com") {
                let header = header.unwrap();
                assert!(header.is_sensitive());
                assert_eq!(header, value);
            } else {
                assert!(header.is_none());
            }
        }
        assert_eq!(frame.target, replay::request_target(&request));
        let mut body = replay::request_json(&request);
        if let Some(session) = body.as_object_mut().and_then(|b| b.remove("session_id")) {
            let session = session.as_str().unwrap();
            assert!(session.len() == 32 && session.bytes().all(|b| b.is_ascii_hexdigit()));
            let mut ids = sessions.lock().unwrap();
            let expected = ids
                .entry(frame.session.clone())
                .or_insert(session.to_owned());
            assert_eq!(expected, session);
        }
        assert_eq!(frame.body, body);
        if frame.range.is_some() {
            assert_eq!(request.headers()[header::RANGE], "bytes=0-4194303");
        }
        frame.response().ok_or(Error::Transport)
    }));
    let track = tape.canary_queue().start_next().unwrap().clone();
    let client = Arc::new(client);
    let mut slots = std::array::from_fn::<_, 5, _>(|_| Playback::new(client.clone()));
    let flac = (b"fLaC".to_vec(), 4);
    for (index, action, expected) in &tape.steps {
        let slot = &mut slots[*index];
        replay::make_due(slot, action);
        let result = match action.as_str() {
            "advance" | "quarantine_elapsed" => slot.advance(&track).await,
            "heartbeat" | "renew" | "lease_expired" => slot.maintain().await,
            "read" => slot.read(0).await.map(|range| assert_eq!(range, flac)),
            "stop" => slot.stop().await,
            _ => panic!("unknown fixture action"),
        };
        assert_eq!(&format!("{result:?}"), expected, "slot {index} {action}");
    }
    assert_eq!(client.track(&track).await.unwrap()["mbid"], tape.track);
}

#[tokio::test]
async fn refuses_a_stream_at_another_nntune_origin() {
    let tape = replay::load();
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| client.with_stream("https://other.nntune.com", None))
        .unwrap();
    let frame = tape.requests[0].clone();
    client.capture = Some(Box::new(move |_| {
        frame.clone().response().ok_or(Error::Transport)
    }));
    let track = tape.canary_queue().start_next().unwrap().clone();
    let mut playback = Playback::new(Arc::new(client));
    assert_eq!(playback.advance(&track).await, Err(Error::Contract));
    assert!(playback.wake_at().is_none());
}

#[tokio::test]
async fn fixed_grants_are_replaced_on_the_same_session_without_heartbeat_or_end() {
    let session_id = "0123456789abcdef0123456789abcdef";
    let tape = replay::load();
    let track = tape.canary_queue().start_next().unwrap().clone();
    let track_id = track.recording_mbid.clone();
    let next_track = Track {
        recording_mbid: "00000000-0000-4000-8000-000000000001".into(),
        ..track.clone()
    };
    let next_id = next_track.recording_mbid.clone();
    let issues = Arc::new(AtomicU64::new(0));
    let counter = issues.clone();
    let mut client = Client::new("https://api.nntune.com", "ntk_fixture_only")
        .and_then(|client| client.with_stream("https://stream.nntune.com", None))
        .and_then(|client| client.with_session_id(session_id))
        .unwrap();
    client.capture = Some(Box::new(move |request| {
        assert_eq!(request.url().path(), "/v1/plays");
        let epoch = counter.fetch_add(1, Ordering::Relaxed) + 1;
        let expected_track = if epoch <= 2 { &track_id } else { &next_id };
        assert_eq!(
            replay::request_json(&request),
            json!({"track_id": expected_track, "session_id": session_id})
        );
        Ok(http::Response::new(
            json!({
                "play_id": format!("fixed-{epoch}"),
                "lease_epoch": epoch,
                "grant": "fixture-grant",
                "stream_url": format!("https://stream.nntune.com/play/{expected_track}"),
                "expires_at": now() + 120,
                "lease_expires_at": now() + 120,
                "heartbeat_interval_secs": null,
            })
            .to_string(),
        )
        .into())
    }));
    let client = Arc::new(client);
    let mut playback = Playback::new(client.clone());
    playback.advance(&track).await.unwrap();
    playback.maintain().await.unwrap();
    assert_eq!(issues.load(Ordering::Relaxed), 1);
    playback.play.as_mut().unwrap().lease_expires_at = now() + 1;
    playback.maintain().await.unwrap();
    assert_eq!(issues.load(Ordering::Relaxed), 2);
    playback.stop().await.unwrap();
    let mut next = Playback::new(client);
    next.advance(&next_track).await.unwrap();
    next.stop().await.unwrap();
    assert_eq!(issues.load(Ordering::Relaxed), 3);
}

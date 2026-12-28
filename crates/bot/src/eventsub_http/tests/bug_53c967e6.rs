use super::*;

async fn announcement_counts(events: &[(&str, &str)]) -> Vec<usize> {
    let _receiver_log_serial = RECEIVER_LOG_SERIAL.lock().await;
    let sender = FakeSender::scripted((1..=events.len()).map(|i| Ok(i.to_string())).collect());
    let app = delivery_app(Arc::clone(&sender), vec!["123456".to_owned()]);
    let timestamp = fresh_timestamp();
    let mut notification: serde_json::Value = serde_json::from_str(notification_body()).unwrap();
    let mut counts = Vec::new();

    for &(stream_id, started_at) in events {
        notification["event"]["id"] = stream_id.into();
        notification["event"]["started_at"] = started_at.into();
        let body = serde_json::to_vec(&notification).unwrap();
        let message_id = format!("delivery-{stream_id}");
        let signature = sign(&message_id, &timestamp, &body);
        let request = request_with_content_type(
            EVENTSUB_PATH,
            "application/json",
            "POST",
            TestHeaders {
                message_id: Some(&message_id),
                timestamp: Some(&timestamp),
                signature: Some(&signature),
                message_type: Some("notification"),
            },
            Body::from(body),
        );
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        counts.push(sender.calls().len());
    }

    assert_eq!(counts[0], 1, "the initial delivery must post");
    assert!(sender.calls()[0].contains("https://www.twitch.tv/ourgamenight"));
    counts
}

#[tokio::test]
async fn control_exact_retry_is_silent_and_a_stream_one_nanosecond_later_posts() {
    let counts = announcement_counts(&[
        ("1001", "2026-10-13T20:00:00Z"),
        ("1001", "2026-10-13T20:00:00Z"),
        ("1002", "2026-10-13T20:00:00.000000001Z"),
    ])
    .await;
    assert_eq!(counts, [1, 1, 2]);
}

/// bug 53c967e6: Retries with equivalent start times should announce the stream only once.
#[tokio::test]
async fn bug_53c967e6_retries_with_equivalent_start_times_announce_the_stream_only_once() {
    let counts = announcement_counts(&[
        ("1001", "2026-10-13T20:00:00Z"),
        ("1001", "2026-10-13T20:00:00.000Z"),
        ("1001", "2026-10-13T20:00:00+00:00"),
    ])
    .await;
    assert_eq!(counts, [1, 1, 1], "bug 53c967e6");
}

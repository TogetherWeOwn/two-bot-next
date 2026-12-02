use music_core::card::{render, Status};
use music_core::card_message::*;
use music_core::lease::Session;
use serde_json::json;
#[path = "fixtures/card_data.rs"]
#[allow(dead_code)] // Shared with the renderer tests.
mod data;
use data::*;

#[test]
fn controls_round_trip_and_reject_malformed_ids() {
    let body = render(&card(Status::Playing, None)).body.to_string();
    for (name, action) in [("pause", Action::Pause), ("favorite", Action::Favorite)] {
        let id = format!("twm:{EPOCH}:{REVISION}:{name}");
        assert!(body.contains(&id));
        let parsed = Control::parse(&id);
        assert_eq!(
            parsed,
            Some(Control {
                epoch: EPOCH,
                revision: REVISION,
                action
            })
        );
    }
    let bad = [
        "twm:7:41:",
        "twm:7:41:x",
        "twm:7:41:play:1",
        "twm:+7:41:play",
        "twm::41:play",
    ];
    for id in bad
        .into_iter()
        .chain(["two:7:41:play", "twm:7:99999999999999999999:play"])
    {
        assert_eq!(Control::parse(id), None, "{id}");
    }
}

#[test]
fn create_uses_a_stable_nonce_per_session() {
    let created = create(&SESSION, &card(Status::Playing, None)).body;
    let nonce = created["nonce"].as_str().unwrap().to_owned();
    assert!(nonce.len() <= 25 && created["enforce_nonce"] == true);
    assert_eq!(
        create(&SESSION, &card(Status::Paused, None)).body["nonce"],
        nonce
    );
    for other in [
        Session {
            channel: 31,
            ..SESSION
        },
        Session {
            epoch: 8,
            ..SESSION
        },
    ] {
        assert_ne!(
            create(&other, &card(Status::Playing, None)).body["nonce"],
            nonce
        );
    }
}

#[test]
fn recovery_past_nonce_expiry_keeps_a_newer_card() {
    // Crash after a create with an unknown result: retry inside the window, scan after it.
    assert!(retry_create(1_000, 1_000 + NONCE_TRUST_SECS - 1));
    assert!(!retry_create(1_000, 1_000 + NONCE_TRUST_SECS));
    let created = create(&SESSION, &card(Status::Playing, None)).body;
    let mut edited = card(Status::Stopped, None);
    edited.revision = 99;
    let edited = render(&edited).body;
    let mut newer = card(Status::Playing, None);
    newer.epoch = EPOCH + 1;
    let newer = render(&newer).body;
    let other = json!({"components": [{"type": 1, "components": [{"custom_id": "poll:1"}]}]});
    let messages = [
        (500, &newer),
        (300, &edited),
        (200, &created),
        (100, &other),
    ];
    let found = recover(EPOCH, &messages);
    assert_eq!(
        found,
        Recovery {
            card: Some(200),
            duplicates: vec![300]
        }
    );
    // Deleting at session end touches only this epoch's cards, never the newer session's.
    assert!(![found.card, found.duplicates.first().copied()].contains(&Some(500)));
    assert_eq!(recover(EPOCH + 1, &messages).card, Some(500));
    assert_eq!(recover(EPOCH + 2, &messages), Recovery::default());
}

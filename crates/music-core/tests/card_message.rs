use music_core::card::{render, Status};
use music_core::card_message::*;
use std::time::{Duration, Instant};

use super::card::base::*;
use rand::SeedableRng;
use serde_json::{json, Value};

fn button(body: &Value, row: usize, index: usize) -> Value {
    let rows = body["components"][0]["components"].as_array().unwrap();
    let mut rows = rows.iter().filter(|part| part["type"] == 1);
    rows.nth(row).unwrap()["components"][index].clone()
}

/// The action's wire name: `LoopOff` is `loop_off`.
fn wire(action: Action) -> String {
    let name = format!("{action:?}");
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

#[test]
fn markers_are_random_and_controls_round_trip() {
    let mut rng = rand::rngs::StdRng::seed_from_u64(7);
    let (first, second) = (new_marker(&mut rng), new_marker(&mut rng));
    assert!(
        first.len() == 20 && first != second && first.bytes().all(|b| b.is_ascii_alphanumeric())
    );
    let mut card = card(Status::Playing, None);
    for (status, action) in [
        (Status::Playing, Action::Pause),
        (Status::Paused, Action::Play),
    ] {
        card.status = status;
        let toggle = button(&render(&card).body, 0, 1);
        let parsed = Control::parse(toggle["custom_id"].as_str().unwrap());
        assert_eq!(
            parsed,
            Some(Control {
                marker: MARKER,
                revision: REVISION,
                action
            })
        );
    }
    // Every rendered button parses back to its own action name, so a renamed or added button
    // that the parser does not know fails here.
    let body = render(&card).body;
    let rows = body["components"][0]["components"].as_array().unwrap();
    for row in rows.iter().filter(|part| part["type"] == 1) {
        for control in row["components"].as_array().unwrap() {
            let ids = match control["type"].as_u64().unwrap() {
                2 => vec![control["custom_id"].as_str().unwrap().to_owned()],
                _ => control["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|option| {
                        format!(
                            "twm:{MARKER}:{REVISION}:{}",
                            option["value"].as_str().unwrap()
                        )
                    })
                    .collect(),
            };
            // Browse and Settings are answered by the Worker and have no container action.
            for id in ids
                .iter()
                .filter(|id| !id.ends_with(":browse") && !id.ends_with(":settings"))
            {
                let parsed = Control::parse(id).unwrap_or_else(|| panic!("{id}"));
                assert_eq!(
                    id,
                    &format!("twm:{MARKER}:{REVISION}:{}", wire(parsed.action))
                );
            }
        }
    }
    // The music Worker's interactions.ts decodes the same fixture, so both parsers agree.
    let fixture: Value = serde_json::from_str(include_str!("fixtures/controls.json")).unwrap();
    for case in fixture["valid"].as_array().unwrap() {
        let id = case[0].as_str().unwrap();
        let c = Control::parse(id).unwrap_or_else(|| panic!("{id}"));
        let action = wire(c.action);
        assert_eq!(&json!([id, c.marker, c.revision.to_string(), action]), case);
    }
    for id in fixture["invalid"].as_array().unwrap() {
        let id = id.as_str().unwrap();
        assert_eq!(Control::parse(id), None, "{id}");
    }
}

#[test]
fn create_uses_the_card_marker_as_its_nonce() {
    let created = create(&card(Status::Playing, None)).unwrap().body;
    assert_eq!(
        (&created["nonce"], &created["enforce_nonce"]),
        (&json!(MARKER), &json!(true))
    );
    let mut invalid = card(Status::Playing, None);
    invalid.marker = "not a marker";
    assert!(create(&invalid).is_none());
    let (first, secs) = (Instant::now(), |n| Duration::from_secs(n));
    assert!(retry_create(
        Some(first),
        first + secs(NONCE_TRUST_SECS - 1)
    ));
    assert!(!retry_create(Some(first), first + secs(NONCE_TRUST_SECS)));
    assert!(
        !retry_create(None, first),
        "after a restart, recover instead of retrying"
    );
    assert!(
        !retry_create(Some(first + secs(5)), first),
        "never trust a backwards reading"
    );
}

#[test]
fn recovery_selects_only_this_bots_marked_card_in_the_channel() {
    let created = create(&card(Status::Playing, None)).unwrap().body;
    let mut stopped = card(Status::Stopped, None);
    (stopped.revision, stopped.resumable) = (99, false);
    let stopped = render(&stopped).body;
    let play = button(&stopped, 0, 1);
    assert_eq!(play["disabled"], true);
    assert_eq!(
        Control::parse(play["custom_id"].as_str().unwrap())
            .unwrap()
            .marker,
        MARKER
    );
    let mut newer = card(Status::Playing, None);
    newer.marker = "z9y8x7w6v5u4t3s2r1q0";
    let newer = render(&newer).body;
    let message = |id: u64, author: u64, channel: u64, body: &Value| {
        let (id, author, channel) = (id.to_string(), author.to_string(), channel.to_string());
        let components = body["components"].clone();
        json!({"id": id, "author": {"id": author}, "channel_id": channel, "components": components})
    };
    let mut reply = message(700, 20, 30, &json!({"components": []}));
    reply["referenced_message"] = message(200, 20, 30, &created);
    let poll = json!({"components": [{"type": 1, "components": [{"custom_id": "poll:1"}]}]});
    let messages = [
        reply,
        message(650, 99, 30, &created), // another bot's copy of our buttons
        json!({"id": "660", "author": {"id": "020"}, "channel_id": "30", "components": created["components"]}),
        // `u64::from_str` accepts a leading `+`; a canonical snowflake never has one.
        json!({"id": "110", "author": {"id": "+20"}, "channel_id": "30", "components": created["components"]}),
        json!({"id": "120", "author": {"id": "20"}, "channel_id": "+30", "components": created["components"]}),
        json!({"id": "+130", "author": {"id": "20"}, "channel_id": "30", "components": created["components"]}),
        json!({"id": "670", "author": {"id": "20"}, "channel_id": "30", "components": [{"type": 1,
            "components": [{"type": 3, "custom_id": format!("twm:{MARKER}:41:play")}]}]}), // a select menu
        message(640, 20, 31, &created), // our own card in another channel
        message(500, 20, 30, &newer),
        message(300, 20, 30, &stopped),
        message(200, 20, 30, &created),
        message(200, 20, 30, &created), // a page retry repeats it
        message(100, 20, 30, &poll),
    ];
    // Deleting at session end touches only this bot's cards with this marker in this channel.
    let found = recover(20, 30, MARKER, &messages);
    assert_eq!(
        found,
        Recovery {
            card: Some(200),
            duplicates: vec![300]
        }
    );
    assert_eq!(
        recover(20, 30, "z9y8x7w6v5u4t3s2r1q0", &messages).card,
        Some(500)
    );
    assert_eq!(
        recover(20, 30, "a0a0a0a0a0a0a0a0a0a0", &messages),
        Recovery::default()
    );
}

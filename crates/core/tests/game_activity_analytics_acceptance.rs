//! Game-activity wiring acceptance (TOG-23408, child of TOG-23402).
//!
//! Pins the `two_bot_core::game_activity` mapping contract the Build card
//! implements in the gateway (`crates/bot/src/gateway.rs` `PresenceUpdate`
//! path) plus voice spans (`voice.handle_received` in
//! `crates/bot/src/voice_rooms.rs`).
//!
//! Pure and offline: fixtures only, no Discord client, no SQL, no network,
//! no staging or production database. Guild-level aggregates only (never a
//! per-member row); the series is never published (presence-probe
//! containment precedent `crates/core/src/presence.rs`: guild aggregates,
//! no gateway presence intent, no public-surface reader, operator trend
//! report only).
//!
//! If a migration/store shape is implied, this file asserts the
//! guild-aggregate row shape only — it never creates the migration. Build
//! card must handle the schema tripwires separately: erasure plan, seed,
//! roles, rollback class, cutover mirror + matrix row, replay-fence
//! exclusion.
//!
//! Contract pinned here (Build card implements exactly this):
//! - Presence deltas carry `activities[]` with name + numeric type
//!   (Playing / Streaming / Listening / Watching / Custom / Competing),
//!   timestamps, `application_id`, details / state / party / assets.
//!   Buttons are label-only (no URL survives). Custom status never creates
//!   a session (withheld in large guilds). Streaming URLs survive only for
//!   Twitch / YouTube.
//! - Play intervals sessionize per user + game from those deltas: contiguous
//!   Playing deltas for the same game merge; a game change, a gap timeout,
//!   or a non-Playing activity closes the interval.
//! - Each session carries an in-voice overlap flag derived from voice
//!   sessions (join/leave spans plus Discord `self_stream`); streaming
//!   sessions are flagged as streaming.
//! - The only durable output is guild-level aggregates keyed by
//!   (guild, game): total play ms, in-voice ms, session counts. No
//!   per-member row, no per-member reader, no public-surface view.

use two_bot_core::game_activity::{
    aggregate_guild, is_allowed_stream_url, sanitize_activity, sessionize, ActivitySnapshot,
    ActivityType, GuildGameAggregate, PresenceDelta, VoiceSpan,
};

// Fixed clock so interval math is deterministic across runs.
const T0: i64 = 1_750_000_000_000;
const MIN: i64 = 60_000;

fn playing(name: &str) -> ActivitySnapshot {
    ActivitySnapshot {
        activity_type: ActivityType::Playing,
        name: name.to_owned(),
        application_id: Some("123".to_owned()),
        details: Some("Ranked".to_owned()),
        state: Some("In queue".to_owned()),
        party_size: Some([2, 3]),
        assets: true,
        button_labels: vec!["Join".to_owned()],
        button_urls: vec!["https://evil.example/join".to_owned()],
        stream_url: None,
    }
}

fn delta(at_ms: i64, activities: Vec<ActivitySnapshot>) -> PresenceDelta {
    PresenceDelta {
        user_key: "user-1".to_owned(),
        observed_at_ms: at_ms,
        activities,
    }
}

fn voice_span(join_ms: i64, leave_ms: i64) -> VoiceSpan {
    VoiceSpan {
        user_key: "user-1".to_owned(),
        join_ms,
        leave_ms,
        self_stream: false,
    }
}

#[test]
fn contiguous_playing_deltas_merge_into_one_interval() {
    let deltas = vec![
        delta(T0, vec![playing("Apex Legends")]),
        delta(T0 + 5 * MIN, vec![playing("Apex Legends")]),
        delta(T0 + 10 * MIN, vec![]),
    ];
    let sessions = sessionize(&deltas, &[voice_span(T0 - MIN, T0 + 20 * MIN)], 15 * MIN);
    assert_eq!(sessions.len(), 1, "one merged play interval");
    assert_eq!(sessions[0].game.as_deref(), Some("Apex Legends"));
    assert_eq!(sessions[0].started_at_ms, T0);
    assert_eq!(sessions[0].ended_at_ms, T0 + 5 * MIN);
    assert!(!sessions[0].is_streaming, "play is not streaming");
    assert!(
        sessions[0].in_voice,
        "interval inside the voice span overlaps"
    );
}

#[test]
fn non_playing_activity_types_never_open_play_sessions() {
    for activity_type in [
        ActivityType::Listening,
        ActivityType::Watching,
        ActivityType::Competing,
        ActivityType::Custom,
    ] {
        let snapshot = ActivitySnapshot {
            activity_type,
            ..playing("Spotify")
        };
        let sessions = sessionize(&[delta(T0, vec![snapshot])], &[], 15 * MIN);
        assert!(
            sessions.is_empty(),
            "activity type {activity_type:?} must not sessionize"
        );
    }
}

#[test]
fn buttons_are_label_only_and_custom_never_sessions() {
    let snapshot = playing("Apex Legends");
    let clean = sanitize_activity(&snapshot);
    assert_eq!(clean.button_labels, vec!["Join".to_owned()]);
    assert!(
        clean.button_urls.is_empty(),
        "button URLs must never survive"
    );
    assert!(clean.assets, "assets survive sanitizing");
    let custom = ActivitySnapshot {
        activity_type: ActivityType::Custom,
        ..playing("Custom Status")
    };
    let sessions = sessionize(&[delta(T0, vec![custom])], &[], 15 * MIN);
    assert!(sessions.is_empty(), "Custom never creates a session");
}

#[test]
fn in_voice_overlap_requires_shared_time_with_voice_span() {
    let deltas = vec![delta(T0, vec![playing("Apex Legends")])];
    let inside = sessionize(&deltas, &[voice_span(T0 - MIN, T0 + MIN)], 15 * MIN);
    assert!(inside[0].in_voice);
    let outside = sessionize(
        &deltas,
        &[voice_span(T0 + 60 * MIN, T0 + 70 * MIN)],
        15 * MIN,
    );
    assert!(
        !outside[0].in_voice,
        "disjoint voice span must not flag overlap"
    );
    let other_user = VoiceSpan {
        user_key: "user-2".to_owned(),
        ..voice_span(T0 - MIN, T0 + MIN)
    };
    let stranger = sessionize(&deltas, &[other_user], 15 * MIN);
    assert!(
        !stranger[0].in_voice,
        "another member's voice span must not flag overlap"
    );
}

#[test]
fn aggregates_are_guild_level_only_never_per_member() {
    let deltas = vec![
        delta(T0, vec![playing("Apex Legends")]),
        delta(T0 + 5 * MIN, vec![playing("Apex Legends")]),
        PresenceDelta {
            user_key: "user-2".to_owned(),
            ..delta(T0, vec![playing("Apex Legends")])
        },
    ];
    let aggregates: Vec<GuildGameAggregate> =
        aggregate_guild("guild-1", &sessionize(&deltas, &[], 15 * MIN));
    assert_eq!(aggregates.len(), 1, "one row per (guild, game)");
    let row = &aggregates[0];
    assert_eq!(row.guild_id, "guild-1");
    assert_eq!(row.game.as_deref(), Some("Apex Legends"));
    assert!(row.total_play_ms > 0);
    // Per-user sessionization: user-1's two deltas merge into one interval
    // and user-2's delta is a singleton, so two sessions total.
    assert_eq!(row.session_count, 2);
    let debug = format!("{row:?}");
    assert!(
        !debug.contains("user-1") && !debug.contains("user-2"),
        "aggregate debug must carry no member key, got: {debug}"
    );
    let json = serde_json::to_string(row).expect("aggregate serializes");
    assert!(
        !json.contains("user-1") && !json.contains("user-2"),
        "aggregate JSON must carry no member key, got: {json}"
    );
}

// --- TOG-23408 wiring contract: sanitize + bounds --------------------------

#[test]
fn stream_url_allowlist_covers_subdomains_schemes_and_lookalikes() {
    // Allowed: exact hosts, subdomains, http + https, any case.
    for url in [
        "https://twitch.tv/someone",
        "http://twitch.tv/someone",
        "https://m.twitch.tv/someone",
        "https://player.twitch.tv/x",
        "https://TWITCH.TV/someone",
        "https://youtube.com/watch?v=x",
        "http://youtube.com/watch?v=x",
        "https://gaming.youtube.com/watch?v=x",
        "https://youtu.be/x",
        "https://www.youtu.be/x",
        "https://YOUTU.BE/x",
    ] {
        assert!(
            is_allowed_stream_url(url),
            "allowlisted stream URL rejected: {url}"
        );
        let snapshot = ActivitySnapshot {
            activity_type: ActivityType::Streaming,
            stream_url: Some(url.to_owned()),
            ..playing("Stream")
        };
        assert_eq!(
            sanitize_activity(&snapshot).stream_url.as_deref(),
            Some(url),
            "sanitize must keep allowlisted URL: {url}"
        );
    }
    // Rejected: other hosts, lookalikes, wrong scheme, non-URL text.
    for url in [
        "https://evil.example/stream",
        "https://twitch.evil.example/x",
        "https://youtube.evil.example/x",
        "https://youtu.be.evil.example/x",
        "https://evil-twitch.tv/x",
        "https://evilyoutube.com/x",
        "https://twitch.tv.evil.example/x",
        "ftp://twitch.tv/someone",
        "javascript:alert(1)",
        "not a url",
        "",
        "twitch.tv/someone",
    ] {
        assert!(
            !is_allowed_stream_url(url),
            "non-allowlisted stream URL accepted: {url}"
        );
        let snapshot = ActivitySnapshot {
            activity_type: ActivityType::Streaming,
            stream_url: Some(url.to_owned()),
            ..playing("Stream")
        };
        assert!(
            sanitize_activity(&snapshot).stream_url.is_none(),
            "sanitize must drop URL: {url}"
        );
    }
}

// --- TOG-23408 wiring contract: voice overlap in millis --------------------
// Voice spans come from `voice.handle_received` (join/leave + Discord
// `self_stream`). Overlap is the summed intersection with the session span
// for the same member only, merged so overlapping spans count once,
// half-open (a span ending exactly at session start contributes zero).

fn member_voice(user: &str, join_ms: i64, leave_ms: i64, self_stream: bool) -> VoiceSpan {
    VoiceSpan {
        user_key: user.to_owned(),
        join_ms,
        leave_ms,
        self_stream,
    }
}

#[test]
fn voice_overlapping_spans_count_union_once_and_boundary_is_zero() {
    let deltas = vec![
        PresenceDelta {
            user_key: "user-1".to_owned(),
            observed_at_ms: T0,
            activities: vec![playing("Apex")],
        },
        PresenceDelta {
            user_key: "user-1".to_owned(),
            observed_at_ms: T0 + 30 * MIN,
            activities: vec![playing("Apex")],
        },
    ];
    let voices = vec![
        member_voice("user-1", T0 + 5 * MIN, T0 + 15 * MIN, false),
        member_voice("user-1", T0 + 10 * MIN, T0 + 20 * MIN, false),
    ];
    let sessions = sessionize(&deltas, &voices, 60 * MIN);
    assert_eq!(
        sessions[0].in_voice_ms,
        15 * MIN,
        "union 5..20 counts once as 15 minutes"
    );
    // Half-open: a span ending exactly at session start contributes zero.
    let boundary = vec![member_voice("user-1", T0 - 10 * MIN, T0, false)];
    let sessions = sessionize(&deltas, &boundary, 60 * MIN);
    assert_eq!(
        sessions[0].in_voice_ms, 0,
        "span ending exactly at session start contributes zero"
    );
    assert!(!sessions[0].in_voice);
}

#[test]
fn voice_overlap_is_same_member_only_and_self_stream_needs_overlap() {
    let deltas = vec![PresenceDelta {
        user_key: "user-1".to_owned(),
        observed_at_ms: T0,
        activities: vec![playing("Apex")],
    }];
    // Another member's overlapping span contributes nothing.
    let stranger = vec![member_voice("user-2", T0 - MIN, T0 + MIN, false)];
    let sessions = sessionize(&deltas, &stranger, 15 * MIN);
    assert_eq!(sessions[0].in_voice_ms, 0);
    assert!(!sessions[0].in_voice);
    // `self_stream` with no shared time still contributes nothing: the flag
    // never creates overlap on its own.
    let disjoint_stream = vec![member_voice("user-1", T0 + 60 * MIN, T0 + 70 * MIN, true)];
    let sessions = sessionize(&deltas, &disjoint_stream, 15 * MIN);
    assert_eq!(sessions[0].in_voice_ms, 0);
    assert!(!sessions[0].in_voice);
    // `self_stream` overlapping the session contributes like any span.
    let overlapping_stream = vec![member_voice("user-1", T0 - MIN, T0 + MIN, true)];
    let sessions = sessionize(&deltas, &overlapping_stream, 15 * MIN);
    assert!(sessions[0].in_voice_ms > 0);
    assert!(sessions[0].in_voice);
}

// --- TOG-23408 wiring contract: guild aggregates only ----------------------

// --- TOG-23408 wiring contract: sessionization edges -----------------------

#[test]
fn other_members_non_playing_delta_closes_only_its_own_interval() {
    let deltas = vec![
        PresenceDelta {
            user_key: "user-a".to_owned(),
            observed_at_ms: T0,
            activities: vec![playing("Apex")],
        },
        PresenceDelta {
            user_key: "user-b".to_owned(),
            observed_at_ms: T0 + 2 * MIN,
            activities: vec![playing("Apex")],
        },
        PresenceDelta {
            user_key: "user-b".to_owned(),
            observed_at_ms: T0 + 3 * MIN,
            activities: Vec::new(),
        },
        PresenceDelta {
            user_key: "user-a".to_owned(),
            observed_at_ms: T0 + 5 * MIN,
            activities: vec![playing("Apex")],
        },
        PresenceDelta {
            user_key: "user-a".to_owned(),
            observed_at_ms: T0 + 10 * MIN,
            activities: vec![playing("Apex")],
        },
    ];
    let sessions = sessionize(&deltas, &[], 15 * MIN);
    assert_eq!(sessions.len(), 2, "one session per member");
    assert!(
        sessions
            .iter()
            .any(|s| s.ended_at_ms.saturating_sub(s.started_at_ms) == 10 * MIN),
        "A stays one 10-minute session, got {sessions:?}"
    );
    assert!(
        sessions
            .iter()
            .any(|s| s.ended_at_ms.saturating_sub(s.started_at_ms) == MIN),
        "B is one floor-credited singleton, got {sessions:?}"
    );
}

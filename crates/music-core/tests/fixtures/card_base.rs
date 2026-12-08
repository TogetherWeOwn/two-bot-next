//! The shared card builder for the renderer and card message tests.
use std::{sync::LazyLock, time::Duration};

use music_core::card::*;
use music_core::queue::LoopMode;

/// An opaque per-session card marker, as `card_message::new_marker` makes.
pub const MARKER: &str = "k3v9q2m7x4c8b1n5z6w0";
pub const REVISION: u64 = 41;
pub const PLACEHOLDER: &str = "https://cdn.example.test/music/placeholder.png";
pub const QUALITY: &str = "FLAC 24-bit/96 kHz → Opus 384 kbps";
pub const MEMBER: u64 = 123456789012345678;
pub const UP_NEXT: [(&str, Option<u64>); 4] = [
    ("Second Song", Some(MEMBER)),
    ("Third *Song*", None),
    ("Fourth Song", None),
    ("Fifth Song", None),
];

pub fn emoji(name: &str) -> Option<Emoji> {
    let id = match name {
        "nt_playing" => 9001,
        "nt_playing_still" => 9002,
        "nt_pause" => 9003,
        "nt_play" => 9004,
        "nt_previous" => 9005,
        "nt_skip" => 9006,
        "nt_shuffle_on" => 9007,
        "nt_shuffle_off" => 9010,
        "nt_loop_track" => 9008,
        "nt_loop_queue" => 9009,
        _ => return None,
    };
    Some(Emoji {
        id,
        animated: name == "nt_playing",
    })
}

pub static PLACEHOLDER_IMAGE: LazyLock<Placeholder> =
    LazyLock::new(|| Placeholder::new(PLACEHOLDER).unwrap());

pub fn card(status: Status, track: Option<Track<'static>>) -> Card<'static> {
    Card {
        marker: MARKER,
        revision: REVISION,
        status,
        fetching: false,
        accent: Accent::default(),
        track,
        position: Duration::from_secs(154),
        ended: false,
        leaves_at: None,
        channel: Some(481_516_234_000_000_001),
        song: 3,
        more: 7,
        up_next: &UP_NEXT,
        queue: None,
        shuffle: false,
        loop_mode: LoopMode::Off,
        resumable: true,
        quality: QUALITY,
        refused: false,
        placeholder: Some(&PLACEHOLDER_IMAGE),
        emoji: &emoji,
    }
}

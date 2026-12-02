//! Fixed inputs for the now-playing card fixture tests.
use std::sync::LazyLock;
use std::time::Duration;

use music_core::card::*;
use music_core::queue::LoopMode;

pub const EPOCH: u64 = 7;
pub const REVISION: u64 = 41;
pub const ACTIONS: [&str; 9] = [
    "previous", "play", "pause", "skip", "stop", "queue", "shuffle", "loop", "favorite",
];
pub const PLACEHOLDER: &str = "https://cdn.example.test/music/placeholder.png";
pub const COVER: &str = "https://img.nntune.example/v1/art/9f3c?w=600&sig=a%2Bb";
pub const QUALITY: &str = "FLAC 24-bit/96 kHz → Opus 384 kbps";
pub const UP_NEXT: [&str; 4] = ["Second Song", "Third *Song*", "Fourth Song", "Fifth Song"];
/// Image values NNTune must never return: each is a contract failure.
pub const MALFORMED: [&str; 8] = [
    "",
    "http://img.nntune.example/a.png",
    "https://",
    "https:///a.png",
    "//img.nntune.example/a.png",
    "https://user@img.nntune.example/a.png",
    "https://img.nntune.example/a b.png",
    "attachment://cover.png",
];

pub fn emoji(name: &str) -> Option<Emoji> {
    let id = match name {
        "nt_playing" => 9001,
        "nt_playing_still" => 9002,
        "nt_pause" => 9003,
        "nt_play" => 9004,
        "nt_previous" => 9005,
        "nt_skip" => 9006,
        _ => return None,
    };
    Some(Emoji {
        id,
        animated: name == "nt_playing",
    })
}

pub fn no_emoji(_: &str) -> Option<Emoji> {
    None
}

pub static PLACEHOLDER_IMAGE: LazyLock<Placeholder> =
    LazyLock::new(|| Placeholder::new(PLACEHOLDER).unwrap());

/// A track with hostile text, so every snapshot also proves escaping.
pub fn track(art: Art<'static>, source: Source<'static>) -> Option<Track<'static>> {
    Some(Track {
        title: "Night <@123> Drive @everyone <t:1:R>",
        artists: "The Example & Friend",
        album: Some("Long Roads"),
        year: Some(2024),
        number: Some((3, 11)),
        duration: Duration::from_secs(4 * 60 + 5),
        art,
        source,
    })
}

pub fn card(status: Status, track: Option<Track<'static>>) -> Card<'static> {
    Card {
        epoch: EPOCH,
        revision: REVISION,
        status,
        track,
        ends_at: Some(1_800_000_245),
        up_next: &UP_NEXT,
        shuffle: false,
        loop_mode: LoopMode::Off,
        resumable: true,
        quality: QUALITY,
        placeholder: &PLACEHOLDER_IMAGE,
        emoji: &emoji,
    }
}

//! Fixed inputs for the now-playing card fixture tests.
use std::sync::LazyLock;
use std::time::Duration;

use music_core::card::*;
use music_core::queue::LoopMode;

pub const EPOCH: u64 = 7;
pub const REVISION: u64 = 41;
#[allow(dead_code)] // Only the card_message tests use it.
pub const SESSION: music_core::lease::Session = music_core::lease::Session {
    guild: 10,
    identity: 20,
    channel: 30,
    epoch: EPOCH,
};
pub const ACTIONS: [&str; 9] = [
    "previous", "play", "pause", "skip", "stop", "queue", "shuffle", "loop", "favorite",
];
pub const PLACEHOLDER: &str = "https://cdn.example.test/music/placeholder.png";
pub const COVER: &str = "https://img.nntune.example/v1/art/9f3c?w=600&sig=a%2Bb";
pub const QUALITY: &str = "FLAC 24-bit/96 kHz → Opus 384 kbps";
/// An opted-in name with Markdown and a bidi override.
pub const NAME: &str = "Ri_ck*\u{202e}";
/// Raw text that must never reach a card unescaped.
pub const UNESCAPED: [&str; 7] = [
    "1. The",
    "<@123>",
    "<t:1:R>",
    "Third *Song*",
    "Ri_ck",
    "\u{2028}",
    "\u{202e}",
];
/// Shuffle and loop states with their expected labels and provisioned glyphs.
pub type Mode = (bool, LoopMode, [&'static str; 2], [Option<&'static str>; 2]);
pub const MODES: [Mode; 3] = [
    (
        true,
        LoopMode::Track,
        ["Shuffle: on", "Loop: track"],
        [Some("nt_shuffle_on"), Some("nt_loop_track")],
    ),
    (
        false,
        LoopMode::Queue,
        ["Shuffle: off", "Loop: queue"],
        [None, Some("nt_loop_queue")],
    ),
    (
        false,
        LoopMode::Off,
        ["Shuffle: off", "Loop: off"],
        [None, None],
    ),
];
/// Allowed Components V2 child types per parent (0 is the message itself).
pub fn allowed(parent: u64) -> &'static [u64] {
    match parent {
        0 => &[17],
        17 => &[1, 9, 10, 14],
        9 => &[10],
        1 => &[2],
        _ => &[],
    }
}
pub const PLAYING_STATUS: &str = "<a:nt_playing:9001> Playing · ends <t:1800000245:R>";
pub const UP_NEXT: [&str; 4] = ["Second Song", "Third *Song*", "Fourth Song", "Fifth Song"];
/// Image values NNTune must never return: each is a contract failure.
pub const MALFORMED: [&str; 30] = [
    "",
    "http://img.nntune.example/a.png",
    "https://",
    "https:///a.png",
    "//img.nntune.example/a.png",
    "https://user@img.nntune.example/a.png",
    "https://img.nntune.example/a b.png",
    "attachment://cover.png",
    "https://img.nntune.example:abc/a.png",
    "https://img.nntune.example:0/a.png",
    "https://img.nntune.example:65536/a.png",
    "https://img.nntune.example\\a.png",
    "https://localhost/a.png",
    "https://:443/a.png",
    "https://img.nntune.example:demo@img.nntune.example/a.png",
    "https://img..nntune.example/a.png",
    "https://img.nntune.example@img.nntune.example/a.png",
    "https://img.nntune.example:pw@img.nntune.example/a.png",
    "https:/img.nntune.example/a.png?u=https://img.nntune.example/a.png",
    "https://-img.nntune.example/a.png",
    "https://img.nntune.example/<a>.png",
    "https://art.nntune.example/%ZZ.png",
    "https://art.nntune.example/a%2",
    "https://art.nntune.example.1/cover.png",
    "https:/img.nntune.example/a.png",
    "https://256.1.1.1/a.png",
    "https://1.2.3.4/a.png",
    "https://img.nntune.example:+1/a.png",
    "https://img.nntune.example:99999/a.png",
    "https://img.nntune.example/\u{e9}.png",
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
        "nt_loop_track" => 9008,
        "nt_loop_queue" => 9009,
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
        artists: "1. The Example\u{2028}& Friend\u{202e}",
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

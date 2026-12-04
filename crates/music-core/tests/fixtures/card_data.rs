//! Renderer-only inputs for the now-playing card fixture tests; see `card_base.rs`.
use std::time::Duration;

use music_core::card::*;
use music_core::queue::LoopMode;

pub const ACTIONS: [&str; 9] = [
    "previous", "play", "pause", "skip", "stop", "queue", "shuffle", "loop", "favorite",
];
pub const COVER: &str = "https://img.nntune.example/v1/art/9f3c?w=600&sig=a%2Bb";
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
pub const PLAYING_STATUS: &str = "<a:nt_playing:9001> Playing\n-# 4:05";
pub const PAUSED_STATUS: &str = "<:nt_playing_still:9002> Paused\n-# 2:34 / 4:05";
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

pub fn no_emoji(_: &str) -> Option<Emoji> {
    None
}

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
        cover_dominant_color: None,
        source,
    })
}

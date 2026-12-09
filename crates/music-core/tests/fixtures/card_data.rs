//! Renderer-only inputs for the now-playing card fixture tests; see `card_base.rs`.
use std::time::Duration;

use music_core::card::*;
use music_core::queue::LoopMode;

pub const ACTIONS: [&str; 31] = [
    "previous",
    "play",
    "pause",
    "skip",
    "stop",
    "queue",
    "queue_prev",
    "queue_next",
    "queue_last",
    "history",
    "shuffle",
    "loop_off",
    "loop_track",
    "loop_queue",
    "seek_back",
    "seek_forward",
    "favorite",
    "top1",
    "top2",
    "top3",
    "top4",
    "remove1",
    "remove2",
    "remove3",
    "remove4",
    "browse",
    "settings",
    "playlists",
    "autoplay",
    "restore",
    "join",
];
/// The Player options values in Euphony's order; the Worker maps each to a card action.
pub const OPTIONS: [&str; 11] = [
    "add_song",
    "lyrics",
    "synced_lyrics",
    "autoplay",
    "loop_queue",
    "smart_shuffle",
    "radio",
    "loop_track",
    "seek",
    "reconnect",
    "stop",
];
pub const COVER: &str = "https://img.nntune.example/v1/art/9f3c?w=600&sig=a%2Bb";
/// Raw text that must never reach a card unescaped.
pub const UNESCAPED: [&str; 6] = [
    "1. The",
    "<@123>",
    "<t:1:R>",
    "Third *Song*",
    "\u{2028}",
    "\u{202e}",
];
/// Shuffle and loop states: the option that swaps, its new value and its icon.
pub type Mode = (bool, LoopMode, usize, &'static str, &'static str);
pub const MODES: [Mode; 3] = [
    (true, LoopMode::Track, 7, "loop_off", "LoopSongEnabled"),
    (false, LoopMode::Queue, 4, "loop_off", "LoopQueueEnabled"),
    (false, LoopMode::Off, 4, "loop_queue", "LoopQueue"),
];
/// Allowed Components V2 child types per parent (0 is the message itself).
pub fn allowed(parent: u64) -> &'static [u64] {
    match parent {
        0 => &[17],
        17 => &[1, 9, 10, 14],
        9 => &[10],
        1 => &[2, 3],
        _ => &[],
    }
}
pub const PLAYING_STATUS: &str = "<:NowPlaying:9001> **Playing** in <#481516234000000001>\n-# 4:05";
pub const PAUSED_STATUS: &str = "<:Pause:9002> **Paused** in <#481516234000000001>\n-# 2:34 / 4:05";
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

pub fn no_emoji(_: &str) -> Option<u64> {
    None
}

/// A track with hostile text, so every snapshot also proves escaping.
pub fn track(art: Art<'static>, source: Source) -> Option<Track<'static>> {
    Some(Track {
        title: "Night <@123> Drive @everyone <t:1:R>",
        artists: "1. The Example\u{2028}& Friend\u{202e}",
        duration: Duration::from_secs(4 * 60 + 5),
        art,
        cover_dominant_color: None,
        source,
    })
}

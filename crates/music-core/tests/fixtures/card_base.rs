//! The shared card builder for the renderer and card message tests.
use std::{sync::LazyLock, time::Duration};

use music_core::card::*;
use music_core::queue::LoopMode;

/// An opaque per-session card marker, as `card_message::new_marker` makes.
pub const MARKER: &str = "k3v9q2m7x4c8b1n5z6w0";
pub const REVISION: u64 = 41;
pub const PLACEHOLDER: &str = "https://cdn.example.test/music/placeholder.png";
pub const MEMBER: u64 = 123456789012345678;

/// The icons the card asks for, each with the id 9001 plus its place in this list.
const ICONS: [&str; 34] = [
    "Shuffle",
    "Previous",
    "Pause",
    "Play",
    "SkipNext",
    "Queue",
    "AddSong",
    "Lyrics",
    "Autoplay",
    "LoopQueue",
    "LoopQueueEnabled",
    "SmartShuffle",
    "Artist",
    "LoopSong",
    "LoopSongEnabled",
    "SeekForward30",
    "ResetBot",
    "Stop",
    "MyLibrary",
    "Browse",
    "Settings",
    "ToggledOff",
    "Disconnect",
    "Join",
    "QueueResume",
    "PageUp",
    "PageDown",
    "PageTop",
    "PageBottom",
    "History",
    "ReverseOrder",
    "DeleteQueue",
    "HistoryDelete",
    "NowPlaying",
];

pub fn emoji(name: &str) -> Option<u64> {
    ICONS
        .iter()
        .position(|icon| *icon == name)
        .map(|at| 9001 + at as u64)
}

pub static PLACEHOLDER_IMAGE: LazyLock<Placeholder> =
    LazyLock::new(|| Placeholder::new(PLACEHOLDER).unwrap());

/// The smallest live track: no art, no cover colour.
pub fn live_track() -> Track<'static> {
    Track {
        title: "Fixture",
        artists: "Band",
        duration: Duration::from_secs(60),
        art: Art::Absent,
        cover_dominant_color: None,
        source: Source::Autoplay,
    }
}

pub fn card(status: Status, track: Option<Track<'static>>) -> Card<'static> {
    Card {
        marker: MARKER,
        revision: REVISION,
        status,
        accent: Accent::Cover,
        art_size: ArtSize::Small,
        track,
        position: Duration::from_secs(154),
        ended: false,
        leaves_at: None,
        song: 3,
        queued: 7,
        view: View::Player,
        rows: &[],
        shuffle: false,
        loop_mode: LoopMode::Off,
        has_previous: true,
        restorable: false,
        refused: false,
        placeholder: Some(&PLACEHOLDER_IMAGE),
        music_command: None,
        emoji: &emoji,
    }
}

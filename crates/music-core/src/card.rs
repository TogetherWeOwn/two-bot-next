//! Components V2 now-playing card. Pure: callers send the bodies it returns.
//! Each edit carries the whole card, so controls, indicator, status and accent change together.
use std::time::Duration;

use serde_json::{json, Value};

use crate::queue::LoopMode;

pub const PLAYING_ACCENT: u32 = 0x3B8F57;
pub const IDLE_ACCENT: u32 = 0xD45656;
const COMPONENTS_V2: u32 = 1 << 15;
const UP_NEXT: usize = 3;
const TEXT_CHARS: usize = 100;
const MARKDOWN: &str = "\\*_~`|><#[]()-:@";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Playing,
    Paused,
    Stopped,
}

/// NNTune's image field: absent, or the value exactly as returned.
pub enum Art<'a> {
    Absent,
    Returned(&'a str),
}

pub enum Source<'a> {
    Queue,
    Favorites,
    /// Only when `confirm` returned `show_name` on.
    NamedFavorites(&'a str),
}

/// A provisioned application emoji for the asset name that was looked up.
pub struct Emoji {
    pub id: u64,
    pub animated: bool,
}

pub struct Track<'a> {
    pub title: &'a str,
    pub artists: &'a str,
    pub album: Option<&'a str>,
    pub year: Option<u16>,
    pub number: Option<(u16, u16)>,
    pub duration: Duration,
    pub art: Art<'a>,
    pub source: Source<'a>,
}

/// The fixed image for an absent NNTune field, checked once at startup.
pub struct Placeholder(String);

impl Placeholder {
    pub fn new(url: &str) -> Option<Self> {
        https(url).then(|| Self(url.to_owned()))
    }
}

pub struct Card<'a> {
    /// Every button `custom_id` is `twm:<epoch>:<revision>:<action>`, the card's marker.
    pub epoch: u64,
    pub revision: u64,
    pub status: Status,
    pub track: Option<Track<'a>>,
    /// Unix seconds; shown only while playing.
    pub ends_at: Option<u64>,
    pub up_next: &'a [&'a str],
    pub shuffle: bool,
    pub loop_mode: LoopMode,
    pub resumable: bool,
    pub quality: &'a str,
    pub placeholder: &'a Placeholder,
    pub emoji: &'a dyn Fn(&str) -> Option<Emoji>,
}

pub struct Rendered {
    pub body: Value,
    /// NNTune returned a malformed image value: count it and alert ops.
    pub art_contract_failure: bool,
}

pub fn render(card: &Card) -> Rendered {
    let mut art_contract_failure = false;
    let mut parts = vec![text(&status_line(card))];
    match &card.track {
        None => parts.push(text(
            "Nothing is playing. Queue something with `/music play`.",
        )),
        Some(track) => {
            let details = details(track, card.quality);
            match track.art {
                Art::Absent => parts.push(section(details, &card.placeholder.0)),
                Art::Returned(url) if https(url) => parts.push(section(details, url)),
                Art::Returned(_) => {
                    art_contract_failure = true;
                    parts.extend(details);
                }
            }
        }
    }
    if !card.up_next.is_empty() {
        let titles = card.up_next.iter().take(UP_NEXT).enumerate();
        let lines: Vec<_> = titles
            .map(|(i, title)| format!("{}. {}", i + 1, clean(title)))
            .collect();
        parts.push(json!({"type": 14}));
        parts.push(text(&format!("**Up next**\n{}", lines.join("\n"))));
    }
    parts.extend(controls(card));
    let playing = card.status == Status::Playing;
    let accent = if playing { PLAYING_ACCENT } else { IDLE_ACCENT };
    let body = json!({
        "flags": COMPONENTS_V2,
        "allowed_mentions": {"parse": []},
        "components": [{"type": 17, "accent_color": accent, "components": parts}],
    });
    Rendered {
        body,
        art_contract_failure,
    }
}

fn status_line(card: &Card) -> String {
    let (asset, label) = match card.status {
        Status::Playing => ("nt_playing", "Playing"),
        Status::Paused => ("nt_playing_still", "Paused"),
        Status::Stopped => ("nt_playing_still", "Stopped"),
    };
    let mut line = match (card.emoji)(asset) {
        Some(Emoji { id, animated: true }) => format!("<a:{asset}:{id}> {label}"),
        Some(Emoji { id, .. }) => format!("<:{asset}:{id}> {label}"),
        None => label.to_owned(),
    };
    if let (Status::Playing, Some(at)) = (card.status, card.ends_at) {
        line += &format!(" · ends <t:{at}:R>");
    }
    line
}

fn details(track: &Track, quality: &str) -> Vec<Value> {
    let mut facts: Vec<String> = track.album.map(clean).into_iter().collect();
    facts.extend(track.year.map(|year| year.to_string()));
    facts.extend(track.number.map(|(n, of)| format!("Track {n}/{of}")));
    let secs = track.duration.as_secs();
    facts.push(match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        hours => format!("{hours}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    });
    let mut last = clean(quality);
    match track.source {
        Source::Queue => {}
        Source::Favorites => last += "\nFrom a member's favorites",
        Source::NamedFavorites(name) => last += &format!("\nFrom {}'s favorites", clean(name)),
    }
    let heading = format!("### {}\n{}", clean(track.title), clean(track.artists));
    vec![text(&heading), text(&facts.join(" · ")), text(&last)]
}

fn controls(card: &Card) -> [Value; 2] {
    let idle = card.track.is_none();
    let (loop_asset, loop_label) = match card.loop_mode {
        LoopMode::Off => ("nt_loop_off", "Loop: off"),
        LoopMode::Track => ("nt_loop_track", "Loop: track"),
        LoopMode::Queue => ("nt_loop_queue", "Loop: queue"),
    };
    let (shuffle_asset, shuffle_label) = match card.shuffle {
        true => ("nt_shuffle_on", "Shuffle: on"),
        false => ("nt_shuffle_off", "Shuffle: off"),
    };
    let toggle = match card.status {
        Status::Playing => ("pause", "nt_pause", "Pause", false),
        _ => ("play", "nt_play", "Play", !card.resumable),
    };
    let button = |action, asset, label, style, disabled| {
        let custom_id = format!("twm:{}:{}:{action}", card.epoch, card.revision);
        let mut button = json!({"type": 2, "style": style, "label": label, "custom_id": custom_id});
        button["disabled"] = json!(disabled);
        if let Some(Emoji { id, animated }) = (card.emoji)(asset) {
            button["emoji"] = json!({"id": id.to_string(), "name": asset, "animated": animated});
        }
        button
    };
    [
        json!({"type": 1, "components": [
            button("previous", "nt_previous", "Previous", 2, false),
            button(toggle.0, toggle.1, toggle.2, 1, toggle.3),
            button("skip", "nt_skip", "Skip", 2, idle),
            button("stop", "nt_stop", "Stop", 4, false),
            button("queue", "nt_queue", "Queue", 2, false),
        ]}),
        json!({"type": 1, "components": [
            button("shuffle", shuffle_asset, shuffle_label, 2, false),
            button("loop", loop_asset, loop_label, 2, false),
            button("favorite", "nt_favorite", "Favorite", 2, idle),
        ]}),
    ]
}

fn section(details: Vec<Value>, url: &str) -> Value {
    let thumbnail = json!({"type": 11, "media": {"url": url}, "description": "Cover art"});
    json!({"type": 9, "components": details, "accessory": thumbnail})
}

fn text(content: &str) -> Value {
    json!({"type": 10, "content": content})
}

/// Bidi controls are dropped so names cannot reorder the fixed text around them.
const BIDI: [char; 12] = [
    '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}',
    '\u{2069}', '\u{200e}', '\u{200f}', '\u{061c}',
];

/// NNTune and member text is data: one line, bounded, with Markdown, mentions and timestamps escaped.
fn clean(value: &str) -> String {
    let mut out = String::new();
    for (i, c) in value.chars().enumerate() {
        match c {
            _ if i == TEXT_CHARS => return out + "…",
            c if BIDI.contains(&c) => {}
            '\u{2028}' | '\u{2029}' => out.push(' '),
            c if c.is_control() => out.push(' '),
            c if MARKDOWN.contains(c) => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out
}

/// An absolute HTTPS URL: an ASCII DNS host, an optional port, no credentials and only
/// visible ASCII. The value itself is passed through unchanged.
fn https(url: &str) -> bool {
    let Some(rest) = url.get(..8).filter(|s| s.eq_ignore_ascii_case("https://")) else {
        return false;
    };
    let authority = url[rest.len()..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let (host, port) = authority.split_once(':').unwrap_or((authority, "443"));
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    host.contains('.')
        && host.split('.').all(label)
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0)
        && url.len() <= 2048
        && url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
}

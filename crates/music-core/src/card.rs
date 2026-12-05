//! Components V2 now-playing card. Pure: callers send the bodies it returns.
//! Each edit carries the whole card, so controls, indicator, status and accent change together.
use std::time::Duration;

use serde_json::{json, Value};

use crate::queue::LoopMode;

pub const PLAYING_ACCENT: u32 = 0x3B8F57;
pub const IDLE_ACCENT: u32 = 0xD45656;
const LIGHT_SURFACE: [u8; 3] = [0xF2, 0xF3, 0xF5];
const DARK_SURFACE: [u8; 3] = [0x31, 0x33, 0x38];
const COMPONENTS_V2: u32 = 1 << 15;
pub const UP_NEXT: usize = 3;
const TEXT_CHARS: usize = 100;
const IDLE: &str = "Nothing is playing. Queue something with `/music play`.";
const MARKDOWN: &str = "\\*_~`|><#[]()-+.:@";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Playing,
    Paused,
    Stopped,
}

/// The guild's choice of now-playing card accent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Accent {
    #[default]
    State,
    Cover,
}

/// NNTune's image field: absent, or the value exactly as returned.
pub enum Art<'a> {
    Absent,
    Returned(&'a str),
}

pub enum Source {
    Queue,
    Request {
        position: u64,
        member: u64,
    },
    Autoplay,
    Favorites,
    /// Only when `confirm` returned `show_name` on.
    NamedFavorites(u64),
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
    pub number: Option<(u16, Option<u16>)>,
    pub duration: Duration,
    pub art: Art<'a>,
    /// NNTune's optional `cover_dominant_color` for this image revision.
    pub cover_dominant_color: Option<&'a str>,
    pub source: Source,
}

/// The fixed image for an absent NNTune field, checked once at startup.
pub struct Placeholder(String);

impl Placeholder {
    pub fn new(url: &str) -> Option<Self> {
        https(url).then(|| Self(url.to_owned()))
    }
}

pub struct Card<'a> {
    /// The session's opaque card marker: every button `custom_id` is
    /// `twm:<marker>:<revision>:<action>`, so the card is findable after any edit.
    pub marker: &'a str,
    pub revision: u64,
    pub status: Status,
    pub accent: Accent,
    pub track: Option<Track<'a>>,
    /// Unix seconds; shown only while playing.
    pub ends_at: Option<u64>,
    pub up_next: &'a [(&'a str, Option<u64>)],
    pub shuffle: bool,
    pub loop_mode: LoopMode,
    pub resumable: bool,
    pub quality: &'a str,
    pub placeholder: Option<&'a Placeholder>,
    pub emoji: &'a dyn Fn(&str) -> Option<Emoji>,
}

pub struct Rendered {
    pub body: Value,
    /// NNTune returned a malformed image value: count it and alert ops.
    pub art_contract_failure: bool,
}

pub fn render(card: &Card) -> Rendered {
    let mut art_contract_failure = false;
    let mut accent = match card.status {
        Status::Playing => PLAYING_ACCENT,
        Status::Paused | Status::Stopped => IDLE_ACCENT,
    };
    let mut parts = vec![text(&status_line(card))];
    match &card.track {
        None => parts.push(text(IDLE)),
        Some(track) => {
            let details = details(track, card.quality);
            let placeholder = card.placeholder.map(|image| image.0.as_str());
            let image = match track.art {
                Art::Absent => placeholder,
                Art::Returned(url) if https(url) => {
                    if card.accent == Accent::Cover && Some(url) != placeholder {
                        accent = track
                            .cover_dominant_color
                            .and_then(cover_accent)
                            .unwrap_or(accent);
                    }
                    Some(url)
                }
                Art::Returned(_) => {
                    art_contract_failure = true;
                    None
                }
            };
            match image {
                Some(url) => parts.push(section(details, url)),
                None => parts.extend(details),
            }
        }
    }
    if !card.up_next.is_empty() {
        let titles = card.up_next.iter().take(UP_NEXT).enumerate();
        let lines: Vec<_> = titles
            .map(|(i, (title, member))| {
                format!("{} {}", requester_tag(i as u64 + 1, *member), clean(title))
            })
            .collect();
        parts.push(json!({"type": 14}));
        parts.push(text(&format!("**Up next**\n{}", lines.join("\n"))));
    }
    parts.extend(controls(card));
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

fn cover_accent(raw: &str) -> Option<u32> {
    let hex = raw.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let [_, red, green, blue] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    let rgb = clamp_lightness([red, green, blue]);
    let luminance = relative_luminance(rgb);
    [LIGHT_SURFACE, DARK_SURFACE]
        .into_iter()
        .all(|surface| {
            let surface = relative_luminance(surface);
            (luminance.max(surface) + 0.05) / (luminance.min(surface) + 0.05) >= 3.0
        })
        .then(|| u32::from_be_bytes([0, rgb[0], rgb[1], rgb[2]]))
}

fn clamp_lightness(rgb: [u8; 3]) -> [u8; 3] {
    let channels = rgb.map(|channel| f64::from(channel) / 255.0);
    let [red, green, blue] = channels;
    let min = red.min(green).min(blue);
    let max = red.max(green).max(blue);
    let lightness = (max + min) / 2.0;
    let clamped = lightness.clamp(0.35, 0.65);
    if (0.35..=0.65).contains(&lightness) {
        return rgb;
    }
    if rgb[0] == rgb[1] && rgb[1] == rgb[2] {
        return [(clamped * 255.0).round() as u8; 3];
    }
    // At fixed HSL hue and saturation, each channel's distance from lightness
    // scales with the available chroma at the new lightness.
    let chroma_scale = clamped.min(1.0 - clamped) / lightness.min(1.0 - lightness);
    channels.map(|channel| ((clamped + (channel - lightness) * chroma_scale) * 255.0).round() as u8)
}

fn relative_luminance(rgb: [u8; 3]) -> f64 {
    let [red, green, blue] = rgb.map(|channel| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * red + 0.7152 * green + 0.0722 * blue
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
    if let Some(track) = &card.track {
        let source = match track.source {
            Source::Queue => return line,
            Source::Request { position, member } => requester_tag(position, Some(member)),
            Source::Autoplay => "Autoplay".to_owned(),
            Source::Favorites => "Community Radio · from a member's favorites".to_owned(),
            Source::NamedFavorites(member) => {
                format!("Community Radio · from <@{member}>'s favorites")
            }
        };
        line += &format!("\n-# {source}");
    }
    line
}

pub fn requester_tag(position: u64, member: Option<u64>) -> String {
    member.map_or_else(
        || format!("`{position:02}`"),
        |id| format!("`{position:02}`・<@{id}>"),
    )
}

fn details(track: &Track, quality: &str) -> Vec<Value> {
    let mut facts: Vec<String> = track.album.map(clean).into_iter().collect();
    facts.extend(track.year.map(|year| year.to_string()));
    facts.extend(track.number.map(|(n, of)| match of {
        Some(of) => format!("Track {n}/{of}"),
        None => format!("Track {n}"),
    }));
    let secs = track.duration.as_secs();
    facts.push(match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        hours => format!("{hours}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    });
    let heading = format!("### {}\n{}", clean(track.title), clean(track.artists));
    let mut lines = vec![heading, facts.join(" · "), clean(quality)];
    lines.retain(|line| !line.trim().is_empty());
    lines.iter().map(|line| text(line)).collect()
}

fn controls(card: &Card) -> [Value; 2] {
    let idle = card.track.is_none();
    let looping = match card.loop_mode {
        LoopMode::Off => "off",
        LoopMode::Track => "track",
        LoopMode::Queue => "queue",
    };
    let shuffle = if card.shuffle { "on" } else { "off" };
    let toggle = match card.status {
        Status::Playing => ("pause", "nt_pause", "Pause", false),
        _ => ("play", "nt_play", "Play", !card.resumable),
    };
    let button = |action, asset, label, style, disabled| {
        let custom_id = format!("twm:{}:{}:{action}", card.marker, card.revision);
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
            button("shuffle", &format!("nt_shuffle_{shuffle}"), &format!("Shuffle: {shuffle}"), 2, false),
            button("loop", &format!("nt_loop_{looping}"), &format!("Loop: {looping}"), 2, false),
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

/// NNTune and member text is data: one line, bounded, bidi controls dropped (they could reorder
/// the fixed text around a name), Markdown, mentions and timestamps escaped.
fn clean(value: &str) -> String {
    let mut out = String::new();
    for (i, c) in value.chars().enumerate() {
        match c {
            _ if i == TEXT_CHARS => return out + "…",
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}'..='\u{200f}' => {}
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{61c}') => {
                out.push(' ')
            }
            c if MARKDOWN.contains(c) => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out
}

/// An absolute HTTPS URL with valid DNS labels and only visible ASCII. The raw value is sent
/// unchanged, so any URL-parser syntax violation (a repair, credentials, a bad escape) fails it.
fn https(raw: &str) -> bool {
    let clean = std::cell::Cell::new(true);
    let report = |_| clean.set(false);
    let parsed = url::Url::options()
        .syntax_violation_callback(Some(&report))
        .parse(raw);
    let label = |l: &str| (1..=63).contains(&l.len()) && !l.starts_with('-') && !l.ends_with('-');
    let dns = |host: &str| host.contains('.') && host.split('.').all(label);
    parsed.is_ok_and(|url| {
        url.scheme() == "https"
            && matches!(url.host(), Some(url::Host::Domain(host)) if dns(host))
            && url.port() != Some(0)
            && url.username().is_empty()
            && url.password().is_none()
    }) && clean.get()
        && raw.len() <= 2048
        && raw.bytes().all(|b| b.is_ascii_graphic())
}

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
/// Songs per page of the in-place queue view.
/// Four rows with their buttons stay inside Discord's 40-component limit.
pub const QUEUE_PAGE: usize = 4;
const TEXT_CHARS: usize = 100;
const IDLE: &str = "Queue something with `/music play`.";
pub const REFUSED: &str =
    "Music is unavailable right now: the music service refused access, so playback has stopped.";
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

pub struct Track<'a> {
    pub title: &'a str,
    pub artists: &'a str,
    pub album: Option<&'a str>,
    pub year: Option<u16>,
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

/// The card showing its queue instead of the player's up-next list.
#[derive(Clone, Copy)]
pub struct QueuePage {
    pub page: usize,
    pub pages: usize,
}

pub struct Card<'a> {
    /// The session's opaque card marker: every button `custom_id` is
    /// `twm:<marker>:<revision>:<action>`, so the card is findable after any edit.
    pub marker: &'a str,
    pub revision: u64,
    pub status: Status,
    /// A live track whose first audio has not played yet.
    pub fetching: bool,
    pub accent: Accent,
    pub track: Option<Track<'a>>,
    pub position: Duration,
    /// The session is over: show what can be done next instead of a player.
    pub ended: bool,
    /// Unix seconds when a member's pause ends the session; the client counts down.
    pub leaves_at: Option<u64>,
    /// The voice channel the player is in, shown as a mention.
    pub channel: Option<u64>,
    /// This session's song count, starting at one.
    pub song: u64,
    /// Queued songs beyond `up_next`.
    pub more: usize,
    /// One row per song, already `Title — Artist`, with the member who requested it.
    pub up_next: &'a [(&'a str, Option<u64>)],
    /// Set while the queue view is open; `up_next` then holds this page's rows.
    pub queue: Option<QueuePage>,
    pub shuffle: bool,
    pub loop_mode: LoopMode,
    pub resumable: bool,
    pub quality: &'a str,
    /// NNTune refused the account key; an empty card shows `REFUSED`, not the idle hint.
    pub refused: bool,
    pub placeholder: Option<&'a Placeholder>,
    /// The card's own application emoji id for an icon name, when it was provisioned.
    pub emoji: &'a dyn Fn(&str) -> Option<u64>,
}

pub struct Rendered {
    pub body: Value,
    /// NNTune returned a malformed image value: count it and alert ops.
    pub art_contract_failure: bool,
}

pub fn render(card: &Card) -> Rendered {
    if card.ended {
        return render_ended(card);
    }
    let mut art_contract_failure = false;
    let mut accent = match card.status {
        Status::Playing => PLAYING_ACCENT,
        Status::Paused | Status::Stopped => IDLE_ACCENT,
    };
    let mut parts = vec![text(&status_line(card))];
    let mut cover = None;
    match &card.track {
        None => parts.push(text(if card.refused { REFUSED } else { IDLE })),
        Some(track) => {
            let details = details(track, card.quality, card.song);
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
            cover = image;
            match image {
                Some(url) => parts.push(section(details, url)),
                None => parts.extend(details),
            }
        }
    }
    let queue = card.queue.filter(|_| card.track.is_some());
    if let (Some(page), Some(track)) = (queue, &card.track) {
        return render_queue(card, page, track, cover, accent, art_contract_failure);
    }
    if let (Some(at), Status::Paused) = (card.leaves_at, card.status) {
        let room = card
            .channel
            .map_or_else(|| "the voice channel".to_owned(), |id| format!("<#{id}>"));
        parts.push(text(&format!(
            "⏸ Paused. Leaves {room} <t:{at}:R> if nobody presses play."
        )));
    }
    if !card.up_next.is_empty() {
        let titles = card.up_next.iter().take(UP_NEXT).enumerate();
        let lines: Vec<_> = titles
            .map(|(i, row)| up_next_row(card.song + 1 + i as u64, row))
            .collect();
        let more = match card.more {
            0 => String::new(),
            more => format!("\n+ {more} more · press Queue"),
        };
        parts.push(json!({"type": 14}));
        parts.push(text(&format!("**UP NEXT**\n{}{more}", lines.join("\n"))));
    }
    parts.push(json!({"type": 14}));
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

fn render_ended(card: &Card) -> Rendered {
    let button = |action: &str, asset: &str, label: &str, style: u8| {
        let id = format!("twm:{}:{}:{action}", card.marker, card.revision);
        let mut button =
            json!({"type": 2, "style": style, "label": label, "custom_id": id, "disabled": false});
        if let Some(emoji) = icon(card, asset) {
            button["emoji"] = emoji;
        }
        button
    };
    let songs = match card.song {
        1 => "1 song played".to_owned(),
        songs => format!("{songs} songs played"),
    };
    let room = card
        .channel
        .map_or_else(|| "the voice channel".to_owned(), |id| format!("<#{id}>"));
    let parts = [
        text(&format!("**Session ended** · {songs}")),
        text(&format!("The bot left {room}.")),
        json!({"type": 1, "components": [
            button("restore", "Queue", "Restore queue", 1),
            button("autoplay", "Autoplay", "Autoplay favorites", 2),
            button("join", "Play", "Join my voice", 2),
        ]}),
    ];
    Rendered {
        body: json!({
            "flags": COMPONENTS_V2,
            "allowed_mentions": {"parse": []},
            "components": [{"type": 17, "accent_color": IDLE_ACCENT, "components": parts}],
        }),
        art_contract_failure: false,
    }
}

/// The queue view: Manage queue and paging up top, this page's songs, then the usual controls.
fn render_queue(
    card: &Card,
    page: QueuePage,
    track: &Track,
    cover: Option<&str>,
    accent: u32,
    art_contract_failure: bool,
) -> Rendered {
    let id = |action: &str| format!("twm:{}:{}:{action}", card.marker, card.revision);
    let nav = |action: &str, asset: Option<&str>, label: &str, off: bool| {
        let mut button = json!({"type": 2, "style": 2, "label": label, "custom_id": id(action), "disabled": off});
        if let Some(emoji) = asset.and_then(|asset| icon(card, asset)) {
            button["emoji"] = emoji;
        }
        button
    };
    let (first, last) = (page.page <= 1, page.page >= page.pages);
    let mut clear = json!({"label": "Clear queue", "value": "clear_queue", "description": "Remove every waiting song"});
    if let Some(emoji) = icon(card, "Delete") {
        clear["emoji"] = emoji;
    }
    let manage = json!({"type": 3, "custom_id": id("manage"), "placeholder": "Manage queue", "options": [
        {"label": "Reverse queue", "value": "reverse_queue", "description": "Play the queue in the opposite order"},
        clear,
        {"label": "Clear history", "value": "clear_history", "description": "Forget this server's played songs"},
    ]});
    let songs = card.more + card.up_next.len() + 1;
    let mut tag = format!(
        "**QUEUE** · {songs} song{}",
        if songs == 1 { "" } else { "s" }
    );
    if card.shuffle {
        tag += " · Shuffled";
    }
    match card.loop_mode {
        LoopMode::Off => {}
        LoopMode::Track => tag += " · Looping song",
        LoopMode::Queue => tag += " · Looping queue",
    }
    tag += &format!(" · page {}/{}", page.page, page.pages);
    let start = card.song + 1 + ((page.page - 1) * QUEUE_PAGE) as u64;
    let mut current = None;
    if page.page == 1 {
        let artists = clean(track.artists);
        let by = if artists.is_empty() {
            String::new()
        } else {
            format!(" — {artists}")
        };
        let title = clean(track.title);
        current = Some(text(&format!("`{:02}` ▶ **{title}**{by}", card.song)));
    }
    let lines: Vec<_> = card
        .up_next
        .iter()
        .enumerate()
        .map(|(i, row)| up_next_row(start + i as u64, row))
        .collect();
    let mut parts = vec![
        json!({"type": 1, "components": [manage]}),
        json!({"type": 1, "components": [
            nav("history", None, "History", false),
            nav("queue_prev", Some("PageUp"), "Previous", first),
            nav("queue_next", Some("PageDown"), "Next", last),
            nav("queue_last", None, "Last page", last),
        ]}),
        json!({"type": 14}),
        text(&tag),
    ];
    parts.extend(current.map(|line| match cover {
        Some(url) => section(vec![line], url),
        None => line,
    }));
    if !lines.is_empty() {
        parts.push(text(&lines.join("\n")));
        // One button per listed song in each row, numbered like the list.
        for (action, asset, label) in [
            ("top", Some("PageUp"), "Top"),
            ("remove", Some("Delete"), "Remove"),
        ] {
            let buttons: Vec<_> = (0..lines.len().min(QUEUE_PAGE))
                .map(|row| {
                    let number = format!("{label} {:02}", start + row as u64);
                    let already = action == "top" && first && row == 0;
                    nav(&format!("{action}{}", row + 1), asset, &number, already)
                })
                .collect();
            parts.push(json!({"type": 1, "components": buttons}));
        }
    }
    parts.push(json!({"type": 14}));
    parts.extend(controls(card));
    Rendered {
        body: json!({
            "flags": COMPONENTS_V2,
            "allowed_mentions": {"parse": []},
            "components": [{"type": 17, "accent_color": accent, "components": parts}],
        }),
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
    let (asset, label) = match (card.status, &card.track) {
        (Status::Playing, Some(_)) if card.fetching => ("NowPlaying", "Getting this track..."),
        (Status::Playing, _) => ("NowPlaying", "Playing"),
        (Status::Paused, _) => ("Pause", "Paused"),
        (Status::Stopped, Some(_)) => ("Stop", "Stopped"),
        (Status::Stopped, None) => ("Stop", "Nothing playing"),
    };
    let label = format!("**{label}**");
    let mut line = match (card.emoji)(asset) {
        Some(id) => format!("<:{asset}:{id}> {label}"),
        None => label,
    };
    if let (Some(channel), true) = (card.channel, card.track.is_some()) {
        line += &format!(" in <#{channel}>");
    }
    if let Some(track) = &card.track {
        let total = format_duration(track.duration);
        match card.status {
            Status::Playing => line += &format!("\n-# {total}"),
            Status::Paused => {
                let elapsed = format_duration(card.position.min(track.duration));
                line += &format!("\n-# {elapsed} / {total}");
            }
            Status::Stopped => {}
        }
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

fn up_next_row(position: u64, (row, member): &(&str, Option<u64>)) -> String {
    format!("{} {}", requester_tag(position, *member), clean(row))
}

pub fn requester_tag(position: u64, member: Option<u64>) -> String {
    member.map_or_else(
        || format!("`{position:02}`"),
        |id| format!("`{position:02}`・<@{id}>"),
    )
}

pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        hours => format!("{hours}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    }
}

fn details(track: &Track, quality: &str, song: u64) -> Vec<Value> {
    let mut facts: Vec<String> = track.album.map(clean).into_iter().collect();
    facts.extend(track.year.map(|year| year.to_string()));
    // Inline code needs no escaping; backticks and newlines cannot leave it.
    let quality = quality.replace(['`', '\n', '\r'], "");
    // A section holds at most three text displays, so the last one carries several lines.
    let mut last = format!("Song `{song:02}` in this session");
    if !quality.trim().is_empty() {
        last += &format!("\n`{}`", quality.trim());
    }
    let heading = format!("### {}\n{}", clean(track.title), clean(track.artists));
    let mut lines = vec![heading, facts.join(" · "), last];
    lines.retain(|line| !line.trim().is_empty());
    lines.iter().map(|line| text(line)).collect()
}

/// The partial emoji of a button or menu option, absent when the icon was never provisioned.
fn icon(card: &Card, name: &str) -> Option<Value> {
    (card.emoji)(name).map(|id| json!({"id": id.to_string(), "name": name}))
}

fn controls(card: &Card) -> Vec<Value> {
    let idle = card.track.is_none();
    let toggle = match card.status {
        Status::Playing => ("pause", "Pause", "Pause", false),
        _ => ("play", "Play", "Play", !card.resumable),
    };
    let id = |action: &str| format!("twm:{}:{}:{action}", card.marker, card.revision);
    let button = |action, asset, label, style, disabled| {
        let mut button =
            json!({"type": 2, "style": style, "label": label, "custom_id": id(action)});
        button["disabled"] = json!(disabled);
        if let Some(emoji) = icon(card, asset) {
            button["emoji"] = emoji;
        }
        button
    };
    let option = |value, asset, label: &str, hint: &str, current: bool| {
        let hint = if current { "Current setting" } else { hint };
        let mut option = json!({"label": label, "value": value, "description": hint});
        if let Some(emoji) = icon(card, asset) {
            option["emoji"] = emoji;
        }
        option
    };
    let loops = card.loop_mode;
    let options = [
        option(
            "favorite",
            "LikedSongsAdded",
            "Add to favorites",
            "Save this song to your favorites",
            false,
        ),
        option(
            "loop_off",
            "ToggledOff",
            "Loop: off",
            "Play on without repeating",
            loops == LoopMode::Off,
        ),
        option(
            "loop_track",
            if loops == LoopMode::Track {
                "LoopSongEnabled"
            } else {
                "LoopSong"
            },
            "Loop: track",
            "Repeat this song",
            loops == LoopMode::Track,
        ),
        option(
            "loop_queue",
            "LoopQueue",
            "Loop: queue",
            "Repeat the whole queue",
            loops == LoopMode::Queue,
        ),
        option(
            "seek_back",
            "SeekBack10",
            "Back 10 seconds",
            "Rewind a little",
            false,
        ),
        option(
            "seek_forward",
            "SeekForward30",
            "Forward 30 seconds",
            "Skip ahead",
            false,
        ),
    ];
    let shuffle = if card.shuffle { 3 } else { 2 };
    let mut rows = vec![json!({"type": 1, "components": [
        button("previous", "Previous", "Back", 2, false),
        button(toggle.0, toggle.1, toggle.2, 1, toggle.3),
        button("skip", "SkipNext", "Skip", 2, idle),
        button("stop", "Stop", "Stop", 4, false),
        button("queue", "Queue", "Queue", if card.queue.is_some() { 3 } else { 2 }, idle),
    ]})];
    if !idle {
        let menu = json!({"type": 3, "custom_id": id("options"), "placeholder": "Player options", "options": options});
        rows.push(json!({"type": 1, "components": [menu]}));
    }
    rows.push(json!({"type": 1, "components": [
        button("shuffle", "Shuffle", "Shuffle", shuffle, false),
        button("favorite", "LikedSongsAdded", "Favorite", 2, idle),
        button("browse", "Browse", "Browse", 2, false),
        button("settings", "Settings", "Settings", 2, false),
    ]}));
    rows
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

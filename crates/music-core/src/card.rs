//! Components V2 now-playing card. Pure: callers send the bodies it returns.
//! Each edit carries the whole card, so controls, indicator, status and accent change together.
use std::time::Duration;

use serde_json::{json, Value};

use crate::queue::LoopMode;

const COMPONENTS_V2: u32 = 1 << 15;
pub const UP_NEXT: usize = 3;
/// Songs per page of the in-place queue view.
/// Four rows with their buttons stay inside Discord's 40-component limit.
pub const QUEUE_PAGE: usize = 4;
const TEXT_CHARS: usize = 100;
const IDLE: &str = "Use `/music play` to add more songs to the queue\n\u{200b}";
const PLAYER_URL: &str = "https://two.gg/";
pub const REFUSED: &str =
    "Music is unavailable right now: the music service refused access, so playback has stopped.";
const MARKDOWN: &str = "\\*_~`|><#[]()-+.:@";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Playing,
    Paused,
    Stopped,
}

/// Whether the card takes its accent colour from the cover. The guild's choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Accent {
    /// `state` is the previous release's name for this default. Remove the alias a release after it.
    #[default]
    #[serde(alias = "state")]
    Cover,
    Off,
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
    /// The ended card holds a queue to put back.
    pub restorable: bool,
    pub resumable: bool,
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
    let Some(track) = card.track.as_ref().filter(|_| !card.ended) else {
        let parts = vec![
            text(if card.refused { REFUSED } else { IDLE }),
            json!({"type": 1, "components": idle_buttons(card)}),
            bottom_row(card),
        ];
        return Rendered {
            body: container(parts, None),
            art_contract_failure: false,
        };
    };
    let mut art_contract_failure = false;
    let placeholder = card.placeholder.map(|image| image.0.as_str());
    let image = match track.art {
        Art::Absent => placeholder,
        Art::Returned(url) if https(url) => Some(url),
        Art::Returned(_) => {
            art_contract_failure = true;
            None
        }
    };
    let accent = match card.accent {
        Accent::Cover => track.cover_dominant_color.and_then(cover_accent),
        Accent::Off => None,
    };
    if let Some(page) = card.queue {
        return render_queue(card, page, track, image, accent, art_contract_failure);
    }
    let details = details(track, card.song);
    let mut parts = vec![text(&status_line(card, track))];
    match image {
        Some(url) => parts.push(section(details, url)),
        None => parts.extend(details),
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
    Rendered {
        body: container(parts, accent),
        art_contract_failure,
    }
}

fn container(parts: Vec<Value>, accent: Option<u32>) -> Value {
    let mut container = json!({"type": 17, "components": parts});
    if let Some(accent) = accent {
        container["accent_color"] = json!(accent);
    }
    json!({
        "flags": COMPONENTS_V2,
        "allowed_mentions": {"parse": []},
        "components": [container],
    })
}

/// The idle card's buttons: Disconnect while a player is up, what comes next once the session ended.
fn idle_buttons(card: &Card) -> Vec<Value> {
    let labelled =
        |action, icon, label, style| labelled(button(card, action, icon, label, style), label);
    match (card.ended, card.restorable) {
        (false, _) => vec![labelled("stop", "Disconnect", "Disconnect bot", 4)],
        (true, true) => vec![
            labelled("autoplay", "Autoplay", "Start Autoplay", 1),
            labelled("restore", "QueueResume", "Restore Queue", 2),
            labelled("join", "Join", "Join Voice", 1),
        ],
        (true, false) => vec![labelled("join", "Join", "Join Voice", 1)],
    }
}

/// The queue view: Manage queue and paging up top, this page's songs, then the usual controls.
fn render_queue(
    card: &Card,
    page: QueuePage,
    track: &Track,
    cover: Option<&str>,
    accent: Option<u32>,
    art_contract_failure: bool,
) -> Rendered {
    let id = |action: &str| id(card, action);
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
        body: container(parts, accent),
        art_contract_failure,
    }
}

/// A card colour NNTune reported as `#RRGGBB`, exactly as given.
fn cover_accent(raw: &str) -> Option<u32> {
    let hex = raw.strip_prefix('#')?;
    (hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
}

fn status_line(card: &Card, track: &Track) -> String {
    let (asset, label) = match card.status {
        Status::Playing => ("NowPlaying", "Playing"),
        Status::Paused => ("Pause", "Paused"),
        Status::Stopped => ("Stop", "Stopped"),
    };
    let label = format!("**{label}**");
    let mut line = match (card.emoji)(asset) {
        Some(id) => format!("<:{asset}:{id}> {label}"),
        None => label,
    };
    if let Some(channel) = card.channel {
        line += &format!(" in <#{channel}>");
    }
    let total = format_duration(track.duration);
    match card.status {
        Status::Playing => line += &format!("\n-# {total}"),
        Status::Paused => {
            let elapsed = format_duration(card.position.min(track.duration));
            line += &format!("\n-# {elapsed} / {total}");
        }
        Status::Stopped => {}
    }
    let source = match track.source {
        Source::Queue => return line,
        Source::Request { position, member } => requester_tag(position, Some(member)),
        Source::Autoplay => "Autoplay".to_owned(),
        Source::Favorites => "Community Radio · from a member's favorites".to_owned(),
        Source::NamedFavorites(member) => {
            format!("Community Radio · from <@{member}>'s favorites")
        }
    };
    line + &format!("\n-# {source}")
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

fn details(track: &Track, song: u64) -> Vec<Value> {
    let heading = format!("### {}\n{}", clean(track.title), clean(track.artists));
    let lines = [heading, format!("Song `{song:02}` in this session")];
    lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| text(line))
        .collect()
}

/// The partial emoji of a button or menu option, absent when the icon was never provisioned.
fn icon(card: &Card, name: &str) -> Option<Value> {
    (card.emoji)(name).map(|id| json!({"id": id.to_string(), "name": name}))
}

fn controls(card: &Card) -> Vec<Value> {
    let toggle = match card.status {
        Status::Playing => ("pause", "Pause", "Pause", false),
        _ => ("play", "Play", "Play", !card.resumable),
    };
    let id = |action: &str| id(card, action);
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
        button("skip", "SkipNext", "Skip", 2, false),
        button("stop", "Stop", "Stop", 4, false),
        button("queue", "Queue", "Queue", if card.queue.is_some() { 3 } else { 2 }, false),
    ]})];
    let menu = json!({"type": 3, "custom_id": id("options"), "placeholder": "Player options", "options": options});
    rows.push(json!({"type": 1, "components": [menu]}));
    rows.push(json!({"type": 1, "components": [
        button("shuffle", "Shuffle", "Shuffle", shuffle, false),
        button("favorite", "LikedSongsAdded", "Favorite", 2, false),
        button("browse", "Browse", "Browse", 2, false),
        button("settings", "Settings", "Settings", 2, false),
    ]}));
    rows
}

fn id(card: &Card, action: &str) -> String {
    format!("twm:{}:{}:{action}", card.marker, card.revision)
}

/// An icon button; without the icon it shows `label` so it stays usable.
fn button(card: &Card, action: &str, icon_name: &str, label: &str, style: u8) -> Value {
    let mut button = json!({"type": 2, "style": style, "custom_id": id(card, action)});
    match icon(card, icon_name) {
        Some(emoji) => button["emoji"] = emoji,
        None => button["label"] = json!(label),
    }
    button
}

fn labelled(mut button: Value, label: &str) -> Value {
    button["label"] = json!(label);
    button
}

fn bottom_row(card: &Card) -> Value {
    let player = json!({"type": 2, "style": 5, "label": "Player", "url": PLAYER_URL});
    json!({"type": 1, "components": [
        labelled(button(card, "playlists", "MyLibrary", "Playlists", 2), "Playlists"),
        labelled(button(card, "browse", "Browse", "Browse", 2), "Browse"),
        player,
        button(card, "settings", "Settings", "Settings", 2),
    ]})
}

fn section(details: Vec<Value>, url: &str) -> Value {
    let thumbnail = json!({"type": 11, "media": {"url": url}, "description": "Cover art"});
    json!({"type": 9, "components": details, "accessory": thumbnail})
}

fn text(content: &str) -> Value {
    json!({"type": 10, "content": content})
}

/// One line of NNTune text: controls become spaces and bidi controls are dropped (they could
/// reorder the fixed text around a name).
fn flat(value: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}'..='\u{200f}');
    let space = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{61c}');
    value
        .chars()
        .filter(|c| !bidi(*c))
        .map(|c| if space(c) { ' ' } else { c })
        .collect()
}

/// Markdown, mentions and timestamps in member and NNTune text stay text.
fn escape(line: &str) -> String {
    let mut out = String::new();
    for c in line.chars() {
        if MARKDOWN.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// NNTune and member text is data: one line, bounded, escaped.
fn clean(value: &str) -> String {
    let line = flat(value);
    match line.chars().count() > TEXT_CHARS {
        true => escape(&line.chars().take(TEXT_CHARS).collect::<String>()) + "…",
        false => escape(&line),
    }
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

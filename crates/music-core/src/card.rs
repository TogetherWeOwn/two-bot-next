//! Components V2 now-playing card. Pure: callers send the bodies it returns.
//! Each edit carries the whole card, so controls, indicator, status and accent change together.
use std::{ops::Range, time::Duration};

use serde_json::{json, Value};

use crate::queue::LoopMode;

const COMPONENTS_V2: u32 = 1 << 15;
/// Positions per page of the in-place queue view.
pub const QUEUE_PAGE: usize = 6;
/// The player card and the playing song cut a title or artist line here: the first 37 characters and `...`.
const LINE_CHARS: usize = 40;
/// A queue row cuts its title and its artists here: the first 27 characters and `...`.
const ROW_CHARS: usize = 30;
/// Discord's limit for a select option label.
const RADIO_CHARS: usize = 100;
/// A history row's note for a song picked from members' favorites.
pub const RADIO: &str = "Community Radio · from a member's favorites";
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

/// Euphony's "Small Album Art Size": the cover as a thumbnail beside the title, or full width above it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArtSize {
    #[default]
    Small,
    Large,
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
    Request(u64),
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

/// What the card shows below its menus.
#[derive(Clone, Copy)]
pub enum View {
    Player,
    /// One page of the queue; `Card::rows` holds that page's songs.
    Queue {
        page: usize,
        pages: usize,
    },
    /// One page of the songs played before, `songs` in all; `Card::rows` holds that page.
    History {
        page: usize,
        pages: usize,
        songs: usize,
    },
}

pub struct Row<'a> {
    /// Its place in the list, from one: the position `/music queue`, `remove` and `move` use,
    /// or in the history view its place from the newest song.
    pub position: u64,
    pub title: &'a str,
    pub artists: &'a str,
    /// The member who asked for it.
    pub member: Option<u64>,
    /// How it was picked when no member asked, or empty.
    pub note: &'a str,
}

/// The queue view's page count and the waiting songs `page` lists. The session's songs fall into
/// groups of [`QUEUE_PAGE`] from its first song; page one is the rest of the playing `song`'s group.
pub fn queue_page(song: usize, waiting: usize, page: usize) -> (usize, Range<usize>) {
    let song = song.max(1);
    let first = song.div_ceil(QUEUE_PAGE);
    let pages = (song + waiting).div_ceil(QUEUE_PAGE) - first + 1;
    let page = page.clamp(1, pages);
    let group = first + page - 1;
    let start = (QUEUE_PAGE * (group - 1)).saturating_sub(song);
    (pages, start..(QUEUE_PAGE * group - song).min(waiting))
}

/// The history view's page count and the history songs `page` lists, six to a page.
pub fn history_page(songs: usize, page: usize) -> (usize, Range<usize>) {
    let pages = songs.div_ceil(QUEUE_PAGE).max(1);
    let start = (page.clamp(1, pages) - 1) * QUEUE_PAGE;
    (pages, start..(start + QUEUE_PAGE).min(songs))
}

pub struct Card<'a> {
    /// The session's opaque card marker: every button `custom_id` is
    /// `twm:<marker>:<revision>:<action>`, so the card is findable after any edit.
    pub marker: &'a str,
    pub revision: u64,
    pub status: Status,
    pub accent: Accent,
    pub art_size: ArtSize,
    pub track: Option<Track<'a>>,
    pub position: Duration,
    /// The session is over: show what can be done next instead of a player.
    pub ended: bool,
    /// Unix seconds when a member's pause ends the session; the client counts down.
    pub leaves_at: Option<u64>,
    /// This session's song count, starting at one.
    pub song: u64,
    /// The session would accept Previous.
    pub has_previous: bool,
    /// Songs waiting after the playing one.
    pub queued: usize,
    pub view: View,
    /// The open queue page's songs.
    pub rows: &'a [Row<'a>],
    pub shuffle: bool,
    pub loop_mode: LoopMode,
    /// The ended card holds a queue to put back.
    pub restorable: bool,
    /// NNTune refused the account key; an empty card shows `REFUSED`, not the idle hint.
    pub refused: bool,
    pub placeholder: Option<&'a Placeholder>,
    /// The ID of the guild's `/music` command, so the idle text can mention it.
    pub music_command: Option<u64>,
    /// The card's own application emoji id for an icon name, when it was provisioned.
    pub emoji: &'a dyn Fn(&str) -> Option<u64>,
}

pub struct Rendered {
    pub body: Value,
    /// NNTune returned a malformed image value: count it and alert ops.
    pub art_contract_failure: bool,
}

fn idle(music_command: Option<u64>) -> String {
    let play = music_command.map_or("`/music play`".to_owned(), |id| {
        format!("</music play:{id}>")
    });
    format!("Use {play} to add more songs to the queue\n\u{200b}")
}

pub fn render(card: &Card) -> Rendered {
    let Some(track) = card.track.as_ref().filter(|_| !card.ended) else {
        let parts = vec![
            text(&if card.refused {
                REFUSED.to_owned()
            } else {
                idle(card.music_command)
            }),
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
    if let View::Queue { page, pages } | View::History { page, pages, .. } = card.view {
        return render_queue(
            card,
            (page, pages),
            track,
            image,
            accent,
            art_contract_failure,
        );
    }
    let (heading, tag) = player_text(card, track);
    let mut parts = match (image, card.art_size) {
        (Some(url), ArtSize::Large) => vec![
            text(&tag),
            json!({"type": 12, "items": [{"media": {"url": url}}]}),
            text(&heading),
        ],
        (Some(url), ArtSize::Small) => vec![section(vec![text(&format!("{heading}\n{tag}"))], url)],
        (None, _) => vec![text(&format!("{heading}\n{tag}"))],
    };
    parts.push(json!({"type": 14}));
    parts.extend(controls(card, track));
    if let (Some(at), Status::Paused) = (card.leaves_at, card.status) {
        parts.push(text(&format!("-# Disconnects <t:{at}:R>")));
        parts.push(text(
            "-# Want TWO Music to stay connected? Turn on 24/7 mode.",
        ));
        parts.push(
            json!({"type": 1, "components": [button(card, "toggle_247", "ToggledOff", "24/7", 2)]}),
        );
    }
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

/// The queue and history views: Manage queue and paging up top, this page's songs, then the usual controls.
fn render_queue(
    card: &Card,
    (page, pages): (usize, usize),
    track: &Track,
    cover: Option<&str>,
    accent: Option<u32>,
    art_contract_failure: bool,
) -> Rendered {
    let option = |label, value, asset| {
        let mut option = json!({"label": label, "value": value});
        if let Some(emoji) = icon(card, asset) {
            option["emoji"] = emoji;
        }
        option
    };
    let mut options = vec![
        option("Reverse Queue", "reverse_queue", "ReverseOrder"),
        option("Clear Queue", "clear_queue", "DeleteQueue"),
    ];
    if !matches!(card.view, View::History { songs: 0, .. }) {
        options.push(option("Clear History", "clear_history", "HistoryDelete"));
    }
    let manage = json!({"type": 3, "custom_id": id(card, "manage"), "placeholder": "Manage queue", "options": options});
    let nav = |action, asset, label, style, off| {
        let mut button = button(card, action, asset, label, style);
        button["disabled"] = json!(off);
        button
    };
    let played = matches!(card.view, View::History { .. });
    let history = labelled(
        button(
            card,
            "history",
            "History",
            "History",
            if played { 3 } else { 2 },
        ),
        "History",
    );
    let (first, last) = (page <= 1, page >= pages);
    // Euphony's rule from its captures: the queue leaves Previous on, history leaves Next on
    // and lights its jump button. A press with nowhere to go stays on the page.
    let (prev_off, next_off) = if played {
        (first, false)
    } else {
        (false, last)
    };
    let jump = if first {
        nav(
            "queue_last",
            "PageBottom",
            "Last page",
            if played { 1 } else { 2 },
            last,
        )
    } else {
        nav("queue_first", "PageTop", "First page", 1, false)
    };
    let (name, songs) = match card.view {
        View::History { songs, .. } => ("HISTORY", songs),
        _ => ("QUEUE", card.queued + 1),
    };
    let mut parts = Vec::new();
    // Euphony titles an empty history, and says so under the count.
    let empty = matches!(card.view, View::History { songs: 0, .. });
    if empty {
        let icon = (card.emoji)("History")
            .map_or_else(String::new, |id| format!("<:History:{id}>\u{2000}"));
        parts.push(text(&format!("### {icon}History")));
    }
    parts.extend([
        json!({"type": 1, "components": [manage]}),
        json!({"type": 1, "components": [
            history,
            nav("queue_prev", "PageUp", "Previous page", 2, prev_off),
            nav("queue_next", "PageDown", "Next page", 2, next_off),
            jump,
        ]}),
        text(&format!(
            "{name}・{songs} song{}",
            if songs == 1 { "" } else { "s" }
        )),
        json!({"type": 14}),
    ]);
    if first && !played {
        let (heading, tag) = player_text(card, track);
        let details = text(&format!("{heading}\n{tag}"));
        parts.push(match cover {
            Some(url) => section(vec![details], url),
            None => details,
        });
        parts.push(json!({"type": 14}));
    }
    for row in card.rows {
        let by = match flat(row.artists).trim().is_empty() {
            true => String::new(),
            false => format!(" - {}", short(row.artists, ROW_CHARS)),
        };
        parts.push(text(&format!(
            "**{}**{by}\n-# {}",
            short(row.title, ROW_CHARS),
            match (row.member, row.note) {
                (None, note) if !note.is_empty() => format!("`{:02}`・{note}", row.position),
                (member, _) => requester_tag(row.position, member),
            }
        )));
        parts.push(json!({"type": 14}));
    }
    if empty {
        parts.push(text("No recently played tracks"));
    }
    parts.extend(controls(card, track));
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

/// The title block (title, artists, time), and the `01・@member` line shown under or above it.
/// The queue view numbers waiting songs, so there the playing song has no number.
fn player_text(card: &Card, track: &Track) -> (String, String) {
    let total = format_duration(track.duration);
    let time = match card.status {
        Status::Paused if matches!(card.view, View::Player) => format!(
            "{} / {total}",
            format_duration(card.position.min(track.duration))
        ),
        _ => total,
    };
    let looping = match card.loop_mode {
        LoopMode::Track => emoji_tag(card, "LoopSongEnabled"),
        _ => String::new(),
    };
    let label = match card.view {
        View::Player => format!("`{:02}`", card.song),
        _ => "Now playing".to_owned(),
    };
    // The Worker hides a member's tag by its `・`.
    let source = |source: &str| format!("{label}・{source}");
    let tag = match track.source {
        Source::Request(member) => source(&format!("<@{member}>")),
        Source::Autoplay => source("Autoplay"),
        Source::Favorites => source(RADIO),
        Source::NamedFavorites(member) => {
            source(&format!("Community Radio · from <@{member}>'s favorites"))
        }
    };
    let title = short(track.title, LINE_CHARS);
    let heading = match (card.view, emoji_tag(card, "NowPlaying")) {
        (View::Player, _) => format!("## {looping}{title}"),
        (_, playing) if playing.is_empty() => format!("### {title}"),
        // Two no-break spaces keep the gap the icon needs in a heading.
        (_, playing) => format!("### {}\u{a0}\u{a0}{title}", playing.trim_end()),
    };
    let lines = [
        heading,
        short(track.artists, LINE_CHARS),
        format!("-# {time}"),
    ];
    let heading = lines
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (heading, format!("-# {tag}"))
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

/// The partial emoji of a button or menu option, absent when the icon was never provisioned.
fn icon(card: &Card, name: &str) -> Option<Value> {
    (card.emoji)(name).map(|id| json!({"id": id.to_string(), "name": name}))
}

fn controls(card: &Card, track: &Track) -> Vec<Value> {
    let lit = |on: bool| if on { 3 } else { 2 };
    let mut previous = button(card, "previous", "Previous", "Back", 2);
    previous["disabled"] = json!(!card.has_previous);
    let toggle = match card.status {
        Status::Playing => button(card, "pause", "Pause", "Pause", 2),
        _ => button(card, "play", "Play", "Play", 1),
    };
    let transport = [
        button(card, "shuffle", "Shuffle", "Shuffle", lit(card.shuffle)),
        previous,
        toggle,
        button(card, "skip", "SkipNext", "Skip", 2),
        button(
            card,
            "queue",
            "Queue",
            "Queue",
            lit(!matches!(card.view, View::Player)),
        ),
    ];
    let option = |label: &str, value: &str, icon_name: &str| {
        let mut option = json!({"label": label, "value": value});
        if let Some(emoji) = icon(card, icon_name) {
            option["emoji"] = emoji;
        }
        option
    };
    let looped = |label, on: bool, value, icon_name, enabled| match on {
        true => option(label, "loop_off", enabled),
        false => option(label, value, icon_name),
    };
    let artists = flat(track.artists);
    let radio = match artists.is_empty() {
        true => "Start radio".to_owned(),
        false => format!("Start radio: {artists}")
            .chars()
            .take(RADIO_CHARS)
            .collect(),
    };
    let menu = json!({"type": 3, "custom_id": id(card, "options"), "placeholder": "Player options", "options": [
        option("Add song to playlist", "add_song", "AddSong"),
        option("Lyrics", "lyrics", "Lyrics"),
        option("Synced lyrics", "synced_lyrics", "Lyrics"),
        option("Autoplay", "autoplay", "Autoplay"),
        looped("Loop queue", card.loop_mode == LoopMode::Queue, "loop_queue", "LoopQueue", "LoopQueueEnabled"),
        option("Smart Shuffle", "smart_shuffle", "SmartShuffle"),
        option(&radio, "radio", "Artist"),
        looped("Loop song", card.loop_mode == LoopMode::Track, "loop_track", "LoopSong", "LoopSongEnabled"),
        option("Seek Controls", "seek", "SeekForward30"),
        option("Reconnect", "reconnect", "ResetBot"),
        option("Stop", "stop", "Stop"),
    ]});
    vec![
        json!({"type": 1, "components": transport}),
        json!({"type": 1, "components": [menu]}),
        bottom_row(card),
    ]
}

/// An inline custom emoji and the space after it, empty when the icon was never provisioned.
fn emoji_tag(card: &Card, name: &str) -> String {
    (card.emoji)(name).map_or_else(String::new, |id| format!("<:{name}:{id}> "))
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
    let thumbnail = json!({"type": 11, "media": {"url": url}});
    json!({"type": 9, "components": details, "accessory": thumbnail})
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

fn text(content: &str) -> Value {
    json!({"type": 10, "content": content})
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

/// A card line: the first `limit - 3` characters and `...` when it is longer than `limit`.
fn short(value: &str, limit: usize) -> String {
    let line = flat(value);
    match line.chars().count() > limit {
        true => escape(&line.chars().take(limit - 3).collect::<String>()) + "...",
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

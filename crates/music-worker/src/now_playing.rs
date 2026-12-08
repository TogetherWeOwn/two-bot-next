use std::{
    collections::HashMap,
    future::Future,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::http::{HeaderValue, StatusCode};
use futures_util::future::join_all;
use music_core::{
    card::{render, Accent, Art, Card, Placeholder, QueuePage, Source, Status, Track},
    card_message::retry_create,
    queue::{LiveHint, LoopMode, Track as Queued},
};
use music_nntune::{Client, Error};
use music_worker::playback::AudioQuality;
use serde_json::{json, Value};
use tokio::time::{sleep, sleep_until, Instant};

pub struct CardConfig {
    marker: String,
    placeholder: Option<Placeholder>,
    channel: Option<NonZeroU64>,
    cover: AtomicBool,
    assets: HashMap<String, String>,
}

impl CardConfig {
    pub fn from_env(env: &impl Fn(&str) -> Option<String>) -> Option<Arc<Self>> {
        let marker = env("MUSIC_CARD_MARKER")?;
        if marker.len() != 20
            || !marker
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        {
            return None;
        }
        let placeholder = env("MUSIC_PLACEHOLDER_IMAGE_URL").and_then(|url| Placeholder::new(&url));
        let channel = env("MUSIC_CHANNEL_ID").and_then(|id| id.parse().ok());
        let assets = env("MUSIC_CARD_EMOJIS")
            .and_then(|inventory| serde_json::from_str(&inventory).ok())
            .unwrap_or_default();
        let cover = AtomicBool::new(env("MUSIC_CARD_ACCENT").as_deref() == Some("cover"));
        Some(Arc::new(Self {
            marker,
            placeholder,
            channel,
            cover,
            assets,
        }))
    }

    fn emoji(&self, name: &str) -> Option<u64> {
        let raw = self.assets.get(name)?;
        let id = raw.parse::<NonZeroU64>().ok()?.get();
        (id.to_string() == *raw).then_some(id)
    }

    pub fn refresh_accent(&self, accent: &HeaderValue) {
        match accent.as_bytes() {
            b"cover" => self.cover.store(true, Ordering::Relaxed),
            b"state" => self.cover.store(false, Ordering::Relaxed),
            _ => {}
        }
    }

    fn accent(&self) -> Accent {
        if self.cover.load(Ordering::Relaxed) {
            Accent::Cover
        } else {
            Accent::State
        }
    }
}

pub struct View {
    pub favorites: Option<Option<u64>>,
    pub requester: Option<u64>,
    pub opened_ms: u128,
    pub status: Status,
    pub track: Option<Queued>,
    pub position: Duration,
    pub terminal: bool,
    pub play: u64,
    pub seeks: u64,
    pub queue_revision: u64,
    pub row_edits: u64,
    /// Unix seconds when a paused session leaves.
    pub leaves_at: Option<u64>,
    /// Visible rows with the member who requested each.
    pub upcoming: Vec<(Queued, Option<u64>)>,
    /// What each `upcoming` row shows until NNTune can describe it.
    pub upcoming_live: Vec<Option<LiveHint>>,
    /// The playing track's live hint, and whether its first audio is still to come.
    pub live: Option<LiveHint>,
    pub fetching: bool,
    /// `(page, pages)` while the queue view is open; `upcoming` then holds that page.
    pub queue_page: Option<(usize, usize)>,
    /// Every song waiting, including those beyond the visible `upcoming` rows.
    pub queued: usize,
    pub shuffle: bool,
    pub loop_mode: LoopMode,
    pub quality: Option<AudioQuality>,
    /// Songs started, and the `(recording, milliseconds)` the ended card can restore.
    pub songs: u64,
    pub restore: Vec<(String, u64)>,
}

impl View {
    fn same_playback(&self, other: &Self) -> bool {
        self.play == other.play
            && self.seeks == other.seeks
            && self.row_edits == other.row_edits
            && self.leaves_at == other.leaves_at
            && self.queue_page.map(|(page, _)| page) == other.queue_page.map(|(page, _)| page)
            && self.status == other.status
            && self.fetching == other.fetching
            && self.track == other.track
            && self.favorites == other.favorites
            && self.requester == other.requester
            && self.shuffle == other.shuffle
            && self.loop_mode == other.loop_mode
            && self.quality == other.quality
    }
}

/// A live hint in the shape of NNTune's track row, with only the fields it has.
fn hint_fields(hint: &LiveHint) -> Value {
    let mut row = json!({"title": hint.title, "artist": hint.artist});
    if let Some(release) = &hint.release {
        row["release"] = json!(release);
    }
    if let Some(art) = &hint.art_url {
        row["art_url"] = json!(art);
    }
    row
}

fn payload(
    config: &CardConfig,
    view: &View,
    metadata: &HashMap<String, Result<Value, Error>>,
    year: Option<u16>,
    accent: Accent,
    rev: u64,
    refused: bool,
) -> Value {
    let lookup = |track: &Queued| {
        metadata
            .get(&track.recording_mbid)
            .and_then(|row| row.as_ref().ok())
    };
    let hinted = view.live.as_ref().map(hint_fields);
    let data = view
        .track
        .as_ref()
        .and_then(lookup)
        .or(hinted.as_ref())
        .unwrap_or(&Value::Null);
    let text = |field: &str| data.get(field).and_then(Value::as_str);
    let art = data.get("art_url").map_or(Art::Absent, |value| {
        Art::Returned(value.as_str().unwrap_or(""))
    });
    let track = view.track.as_ref().map(|track| Track {
        title: text("title").unwrap_or("Unknown track"),
        artists: text("artist").unwrap_or(""),
        album: text("release"),
        year,
        duration: track.duration,
        art,
        cover_dominant_color: text("cover_dominant_color"),
        source: match (view.requester, view.favorites) {
            (Some(member), _) => Source::Request {
                position: view.play,
                member,
            },
            (_, Some(None)) => Source::Favorites,
            (_, Some(Some(member))) => Source::NamedFavorites(member),
            _ => Source::Autoplay,
        },
    });
    let upcoming: Vec<_> = view
        .upcoming
        .iter()
        .enumerate()
        .map(|(index, (track, member))| {
            let hinted = view
                .upcoming_live
                .get(index)
                .and_then(Option::as_ref)
                .map(hint_fields);
            let row = lookup(track).or(hinted.as_ref());
            let field = |name| row.and_then(|row| row[name].as_str());
            let mut line = match field("artist").filter(|artist| !artist.is_empty()) {
                Some(artist) => format!("{} — {artist}", field("title").unwrap_or("Unknown track")),
                None => field("title").unwrap_or("Unknown track").to_owned(),
            };
            if view.queue_page.is_some() {
                let seconds = track.duration.as_secs();
                line += &format!(" · {}:{:02}", seconds / 60, seconds % 60);
            }
            (line, *member)
        })
        .collect();
    let upcoming: Vec<_> = upcoming
        .iter()
        .map(|(line, member)| (line.as_str(), *member))
        .collect();
    let quality = view.quality.map_or_else(String::new, |format| {
        let rate = format!("{:.3}", f64::from(format.sample_rate) / 1000.0);
        let rate = rate.trim_end_matches('0').trim_end_matches('.');
        let bits = format
            .bits
            .map_or_else(String::new, |bits| format!("{bits}-bit/"));
        format!(
            "FLAC {bits}{rate} kHz → Opus {} kbps",
            format.opus_bitrate / 1000
        )
    });
    // A refused key keeps its own notice: nothing would play after a button.
    let ended = view.terminal && !refused;
    let card = Card {
        marker: &config.marker,
        revision: rev,
        status: view.status,
        fetching: view.fetching,
        accent,
        track,
        position: view.position,
        ended,
        leaves_at: view.leaves_at,
        channel: config.channel.map(NonZeroU64::get),
        song: if ended { view.songs } else { view.play },
        more: view.queued.saturating_sub(upcoming.len()),
        up_next: &upcoming,
        queue: view
            .queue_page
            .map(|(page, pages)| QueuePage { page, pages }),
        shuffle: view.shuffle,
        loop_mode: view.loop_mode,
        resumable: view.track.is_some(),
        quality: &quality,
        refused,
        placeholder: config.placeholder.as_ref(),
        emoji: &|name| config.emoji(name),
    };
    let rendered = render(&card);
    if rendered.art_contract_failure {
        tracing::warn!(event = "music_card_art_contract");
    }
    let fallback = render(&Card {
        emoji: &|_| None,
        ..card
    })
    .body;
    let mut update = json!({ "marker": config.marker, "opened_ms": view.opened_ms,
        "fallback": (fallback != rendered.body).then_some(fallback), "body": rendered.body });
    if ended && !view.restore.is_empty() {
        update["restore"] = json!(view.restore);
    }
    update
}

fn positive_number(value: &Value) -> Option<u16> {
    u16::try_from(value.as_u64()?)
        .ok()
        .filter(|number| *number > 0)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Delivered,
    Backoff(Duration),
    End,
}

pub fn delivery(status: StatusCode, retry_after: Option<&HeaderValue>) -> Delivery {
    match status {
        StatusCode::NO_CONTENT => Delivery::Delivered,
        StatusCode::TOO_MANY_REQUESTS => {
            let seconds = retry_after
                .and_then(|value| value.to_str().ok()?.parse::<f64>().ok())
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .unwrap_or(5.0);
            Delivery::Backoff(Duration::from_secs_f64(seconds.clamp(1.0, 3600.0)))
        }
        status if status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT => {
            Delivery::End
        }
        _ => Delivery::Backoff(Duration::from_secs(5)),
    }
}

#[cfg(test)]
#[test]
fn only_a_well_formed_inventory_id_becomes_an_icon() {
    let config = |inventory: &'static str| {
        CardConfig::from_env(&|key| match key {
            "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
            "MUSIC_CARD_EMOJIS" => Some(inventory.into()),
            _ => None,
        })
        .unwrap()
    };
    let ids = config(r#"{"Play":"1579764554223722597","Pause":"0","Stop":"042"}"#);
    assert_eq!(ids.emoji("Play"), Some(1579764554223722597));
    assert_eq!(
        [ids.emoji("Pause"), ids.emoji("Stop"), ids.emoji("Absent")],
        [None; 3]
    );
    // An inventory that is not a name-to-id map is label-only, never half an icon set.
    for inventory in [r#"{"Play":"1","Queue":7}"#, "[]", "not json", ""] {
        assert_eq!(config(inventory).emoji("Play"), None, "{inventory}");
    }
}

#[cfg(test)]
#[test]
fn delivery_stops_on_permanent_refusal_and_bounds_retry_after() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::CONFLICT,
        StatusCode::PAYLOAD_TOO_LARGE,
    ] {
        assert_eq!(delivery(status, None), Delivery::End);
    }
    for (header, expected) in [("0.25", 1), ("3", 3), ("14400", 3600), ("NaN", 5)] {
        assert_eq!(
            delivery(
                StatusCode::TOO_MANY_REQUESTS,
                Some(&HeaderValue::from_static(header))
            ),
            Delivery::Backoff(Duration::from_secs(expected))
        );
    }
    assert_eq!(
        delivery(StatusCode::REQUEST_TIMEOUT, None),
        Delivery::Backoff(Duration::from_secs(5))
    );
    assert_eq!(delivery(StatusCode::NO_CONTENT, None), Delivery::Delivered);
}

const CATALOG_RETRY: Duration = Duration::from_secs(5);
const QUEUE_EDIT_INTERVAL: Duration = Duration::from_secs(5);
const VIEW_POLL_INTERVAL: Duration = Duration::from_millis(500);

struct PostedCard {
    view: View,
    accent: Accent,
    queue_edit_at: Instant,
}

impl PostedCard {
    fn needs_prompt_edit(&self, view: &View, accent: Accent) -> bool {
        view.terminal || !view.same_playback(&self.view) || accent != self.accent
    }
}

fn retryable(error: &Error) -> bool {
    matches!(
        error,
        Error::Busy | Error::Transport | Error::Status(StatusCode::REQUEST_TIMEOUT)
    ) || matches!(error, Error::Status(status) if status.is_server_error())
}

/// One writer per session. Skip unchanged views, cache only visible track metadata,
/// and use the latest playback state after delays rather than queueing Discord edits.
pub async fn publish<F: Future<Output = Delivery>>(
    config: Arc<CardConfig>,
    client: Arc<Client>,
    view: impl Fn() -> Option<View>,
    send: impl Fn(Value, u64, (u64, (u64, usize))) -> F,
) {
    let mut posted: Option<PostedCard> = None;
    let mut metadata = HashMap::new();
    let mut release = (None, None);
    let mut retry_at = Instant::now();
    let mut retry_delay = CATALOG_RETRY;
    let mut metadata_changed = false;
    let mut first = None;
    let mut revision = 0u64;
    let mut retry_delivery = false;
    while let Some(mut current) = view() {
        // A refusal before the first card still posts its notice.
        let refused = current.terminal && client.refused().is_some();
        if first.is_none() && current.track.is_none() && !refused {
            if current.terminal {
                return;
            }
        } else {
            let now = Instant::now();
            if let Some(last) = posted.as_ref().filter(|last| {
                !retry_delivery
                    && now < last.queue_edit_at
                    && !last.needs_prompt_edit(&current, config.accent())
            }) {
                sleep_until(last.queue_edit_at.min(now + VIEW_POLL_INTERVAL)).await;
                continue;
            }
            let retry = Instant::now() >= retry_at;
            let visible = || {
                current
                    .track
                    .iter()
                    .chain(current.upcoming.iter().map(|(track, _)| track))
            };
            metadata.retain(|id, row: &mut Result<Value, Error>| {
                (!retry || !row.as_ref().is_err_and(retryable))
                    && visible().any(|track| &track.recording_mbid == id)
            });
            let misses = visible().filter(|track| !metadata.contains_key(&track.recording_mbid));
            let fetched = join_all(misses.map(|track| {
                let client = &client;
                async move { (track.recording_mbid.clone(), client.track(track).await) }
            }))
            .await;
            metadata_changed |= fetched.iter().any(|(_, row)| row.is_ok());
            let mut failed = fetched
                .iter()
                .any(|(_, row)| row.as_ref().is_err_and(retryable));
            metadata.extend(fetched);
            let release_id = current
                .track
                .as_ref()
                .and_then(|track| metadata.get(&track.recording_mbid))
                .and_then(|row| row.as_ref().ok())
                .and_then(|row| row["release_mbid"].as_str());
            if release.0.as_deref() != release_id {
                release = (None, None);
                if let Some(id) = release_id.filter(|_| retry) {
                    match client.release(id).await {
                        Err(error) if retryable(&error) => failed = true,
                        result => {
                            let year = result
                                .ok()
                                .and_then(|row| positive_number(&row["release"]["year"]));
                            release = (Some(id.to_owned()), year);
                            metadata_changed |= year.is_some();
                        }
                    }
                }
            }
            if failed {
                retry_at = Instant::now() + retry_delay;
                retry_delay = (retry_delay * 2).min(Duration::from_secs(60));
            } else if retry {
                retry_delay = CATALOG_RETRY;
            }
            let Some(latest) = view() else { return };
            if latest.track != current.track || latest.upcoming != current.upcoming {
                continue;
            }
            current = latest;
            let accent = config.accent();
            let now = Instant::now();
            if retry_delivery
                || posted.as_ref().is_none_or(|last| {
                    last.needs_prompt_edit(&current, accent)
                        || (now >= last.queue_edit_at
                            && (current.upcoming != last.view.upcoming
                                // Row buttons only act on the queue they were drawn from.
                                || (current.queue_page.is_some()
                                    && current.queue_revision != last.view.queue_revision)
                                || current.queued != last.view.queued
                                || metadata_changed))
                })
            {
                revision += 1;
                let now = now.into_std();
                let create = posted.is_none() && retry_create(Some(*first.get_or_insert(now)), now);
                let mut update = payload(
                    &config, &current, &metadata, release.1, accent, revision, refused,
                );
                // Only the refusal notice creates a card for a terminal view.
                update["create"] = json!(create && (!current.terminal || refused));
                let page = current.queue_page.map_or(0, |(page, _)| page);
                let shown = (current.play, (current.queue_revision, page));
                let delivery = send(update, revision, shown).await;
                if current.terminal {
                    return;
                }
                match delivery {
                    Delivery::End => return,
                    Delivery::Backoff(wait) => {
                        // Take a fresh view when the bucket opens, even if the
                        // failed edit's playback change has since been reversed.
                        retry_delivery = true;
                        sleep(wait).await;
                        continue;
                    }
                    Delivery::Delivered => {
                        posted = Some(PostedCard {
                            view: current,
                            accent,
                            queue_edit_at: Instant::now() + QUEUE_EDIT_INTERVAL,
                        });
                        metadata_changed = false;
                        retry_delivery = false;
                    }
                }
            }
        }
        sleep(VIEW_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
#[test]
fn placeholder_configuration_still_requires_a_valid_marker() {
    for marker in [None, Some("short"), Some("ABCDEFGHIJ0123456789")] {
        assert!(CardConfig::from_env(&|key| match key {
            "MUSIC_CARD_MARKER" => marker.map(str::to_owned),
            "MUSIC_PLACEHOLDER_IMAGE_URL" => Some("https://media.example/placeholder".into()),
            _ => None,
        })
        .is_none());
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn refusal_before_the_first_card_posts_one_notice_card() {
    for refused in [true, false] {
        let config = CardConfig::from_env(&|key| {
            (key == "MUSIC_CARD_MARKER").then(|| "abcdefghij0123456789".into())
        })
        .unwrap();
        let status: u16 = if refused { 403 } else { 503 };
        let client = Client::new("https://api.nntune.com", "ntk_fixture")
            .unwrap()
            .with_fixture(move |_| {
                let response = axum::http::Response::builder().status(status);
                Ok(reqwest::Response::from(response.body(Vec::new()).unwrap()))
            });
        let client = Arc::new(client);
        let track = Queued {
            recording_mbid: "10000000-0000-4000-8000-000000000001".into(),
            duration: Duration::from_secs(1),
        };
        let start = music_nntune::Playback::new(client.clone())
            .advance(&track)
            .await;
        assert!(start.is_err());
        let sent = std::cell::RefCell::new(Vec::new());
        let view = || View {
            favorites: None,
            requester: None,
            status: Status::Stopped,
            track: None,
            position: Duration::ZERO,
            terminal: true,
            play: 0,
            seeks: 0,
            queue_revision: 0,
            row_edits: 0,
            leaves_at: None,
            songs: 1,
            restore: Vec::new(),
            queued: 0,
            queue_page: None,
            opened_ms: 0,
            upcoming: Vec::new(),
            upcoming_live: Vec::new(),
            live: None,
            fetching: false,
            shuffle: false,
            loop_mode: LoopMode::Off,
            quality: None,
        };
        publish(
            config,
            client,
            || Some(view()),
            |body, _, _| {
                sent.borrow_mut().push(body);
                std::future::ready(Delivery::Delivered)
            },
        )
        .await;
        let sent = sent.into_inner();
        assert_eq!(sent.len(), usize::from(refused));
        if let Some(card) = sent.first() {
            assert_eq!(card["create"], true);
            assert!(card["body"].to_string().contains(music_core::card::REFUSED));
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn playback_edits_keep_controls_with_cover_placeholder_or_text() {
    const COVER: &str = "https://media.example/cover";
    const PLACEHOLDER: &str = "https://media.example/placeholder";
    // This parses in the Worker, but is outside the renderer's DNS contract.
    const INVALID: &str = "https://localhost/placeholder";
    for (cover, placeholder, expected_image) in [
        (Some(COVER), None, Some(COVER)),
        (Some(COVER), Some(INVALID), Some(COVER)),
        (None, Some(PLACEHOLDER), Some(PLACEHOLDER)),
        (None, None, None),
        (None, Some(INVALID), None),
    ] {
        playback_edits(cover, placeholder, expected_image).await;
    }
}

#[cfg(test)]
async fn playback_edits(
    cover: Option<&'static str>,
    placeholder: Option<&str>,
    expected_image: Option<&str>,
) {
    const MBID: &str = "10000000-0000-4000-8000-000000000001";
    const NEXT: &str = "10000000-0000-4000-8000-000000000002";
    const RELEASE: &str = "10000000-0000-4000-8000-000000000003";
    let cases = [
        (Status::Playing, "<:NowPlaying:1>", "Pause"),
        (Status::Playing, "<:NowPlaying:1>", "Pause"),
        (Status::Paused, "<:Pause:2>", "Play"),
        (Status::Playing, "<:NowPlaying:1>", "Pause"),
        (Status::Stopped, "<:Stop:3>", "Play"),
    ];
    let config = CardConfig::from_env(&|key| match key {
        "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
        "MUSIC_CHANNEL_ID" => Some("4242".into()),
        "MUSIC_CARD_ACCENT" => Some("cover".into()),
        "MUSIC_PLACEHOLDER_IMAGE_URL" => placeholder.map(str::to_owned),
        "MUSIC_CARD_EMOJIS" => Some(r#"{"NowPlaying":"1","Pause":"2","Stop":"3"}"#.into()),
        _ => None,
    })
    .unwrap();
    let client = Client::new("https://api.nntune.com", "ntk_fixture")
        .unwrap()
        .with_fixture(move |request| {
            assert_eq!(request.url().host_str(), Some("api.nntune.com"));
            let body = match request.url().path() {
                path if path == format!("/v1/tracks/{MBID}") => {
                    let mut track = json!({
                        "title": "Fixture", "track_no": 7, "release_mbid": RELEASE,
                        "cover_dominant_color": "#9090d0",
                    });
                    if let Some(url) = cover {
                        track["art_url"] = json!(url);
                    }
                    track
                }
                path if path == format!("/v1/tracks/{NEXT}") => json!({"title": "Next fixture"}),
                path => {
                    assert_eq!(path, format!("/v1/releases/{RELEASE}"));
                    json!({"release": {"year": 2001}})
                }
            };
            Ok(reqwest::Response::from(axum::http::Response::new(
                body.to_string(),
            )))
        });
    let sent = std::cell::RefCell::new(Vec::new());
    publish(
        config,
        Arc::new(client),
        || {
            let index = sent.borrow().len();
            let status = cases[index].0;
            let terminal = status == Status::Stopped;
            let updated = index > 0 && !terminal;
            Some(View {
                favorites: None,
                requester: Some(123),
                opened_ms: 0,
                status,
                terminal,
                position: Duration::from_secs(34),
                play: 1,
                seeks: 0,
                queue_revision: 0,
                row_edits: 0,
                leaves_at: None,
                songs: 1,
                restore: terminal
                    .then(|| (MBID.into(), 60_000))
                    .into_iter()
                    .collect(),
                queued: usize::from(updated),
                queue_page: None,
                track: (!terminal).then(|| Queued {
                    recording_mbid: MBID.into(),
                    duration: Duration::from_secs(60),
                }),
                upcoming: updated
                    .then(|| {
                        (
                            Queued {
                                recording_mbid: NEXT.into(),
                                duration: Duration::from_secs(60),
                            },
                            Some(456),
                        )
                    })
                    .into_iter()
                    .collect(),
                upcoming_live: Vec::new(),
                live: None,
                fetching: false,
                loop_mode: if updated {
                    LoopMode::Track
                } else {
                    LoopMode::Off
                },
                shuffle: updated,
                quality: updated.then_some(AudioQuality {
                    bits: Some(24),
                    sample_rate: 44_100,
                    opus_bitrate: 96_000,
                }),
            })
        },
        |body, _, _| {
            sent.borrow_mut().push(body);
            std::future::ready(Delivery::Delivered)
        },
    )
    .await;
    let sent = sent.into_inner();
    assert_eq!(sent.len(), cases.len());
    let first = sent[0]["body"].to_string();
    assert!(first.contains("2001"));
    assert!(first.contains("<#4242>") && first.contains("Song `01` in this session"));
    assert!(first.contains("`01`・<@123>"), "{first}");
    assert!(!first.contains("UP NEXT"));
    let updated = sent[1]["body"].to_string();
    assert!(updated.contains("`02`・<@456> Next fixture"), "{updated}");
    let updated_parts = sent[1]["body"]["components"][0]["components"]
        .as_array()
        .unwrap();
    let quality = if expected_image.is_some() {
        &updated_parts[1]["components"][2]
    } else {
        &updated_parts[3]
    };
    assert!(quality["content"]
        .as_str()
        .unwrap()
        .ends_with("`FLAC 24-bit/44.1 kHz → Opus 96 kbps`"));
    for (index, (update, (status, indicator, label))) in sent.iter().zip(cases).enumerate() {
        assert_eq!(update["create"], json!(index == 0));
        let body = &update["body"];
        assert_eq!(body["flags"], 1 << 15);
        assert_eq!(body["allowed_mentions"], json!({"parse": []}));
        if status == Status::Stopped {
            // The last edit is the ended card, with what it can restore.
            let ended = body.to_string();
            assert!(ended.contains("1 song played") && ended.contains("<#4242>"));
            assert!(ended.contains(":restore") && ended.contains(":join"));
            assert_eq!(update["restore"], json!([[MBID, 60_000]]));
            continue;
        }
        assert_eq!(update["restore"], Value::Null);
        let card = &body["components"][0];
        let parts = card["components"].as_array().unwrap();
        let content = parts[0]["content"].as_str().unwrap();
        assert!(content.starts_with(indicator));
        let time = match status {
            Status::Playing => "\n-# 1:00",
            Status::Paused => "\n-# 0:34 / 1:00",
            Status::Stopped => "",
        };
        assert!(content.contains(time));
        let image = parts.iter().find(|part| part["type"] == 9);
        assert_eq!(image.is_some(), expected_image.is_some());
        assert_eq!(
            image.and_then(|part| part["accessory"]["media"]["url"].as_str()),
            expected_image
        );
        let toggle = if status == Status::Playing {
            "pause"
        } else {
            "play"
        };
        let controls: Vec<_> = parts.iter().filter(|part| part["type"] == 1).collect();
        assert_eq!(controls[0]["components"][1]["label"], label);
        assert_eq!(controls.len(), 3);
        let shuffle = controls.last().unwrap()["components"][0]["style"].as_u64();
        assert_eq!(shuffle, Some(if index > 0 { 3 } else { 2 }));
        let marker = update["marker"].as_str().unwrap();
        let main = ["previous", toggle, "skip", "stop", "queue"];
        let layout = [
            &main[..],
            &["options"][..],
            &["shuffle", "favorite", "browse", "settings"][..],
        ];
        for (row, actions) in controls.iter().zip(layout) {
            assert_eq!(row["type"], 1);
            assert_eq!(row["components"].as_array().unwrap().len(), actions.len());
            for (button, action) in row["components"].as_array().unwrap().iter().zip(actions) {
                assert_eq!(
                    button["custom_id"],
                    format!("twm:{marker}:{}:{action}", index + 1)
                );
            }
        }
        assert!(!update["fallback"].to_string().contains("NowPlaying"));
        let expected = match status {
            Status::Playing | Status::Paused if cover.is_some() => 0x8282CA,
            Status::Playing => music_core::card::PLAYING_ACCENT,
            Status::Paused | Status::Stopped => music_core::card::IDLE_ACCENT,
        };
        assert_eq!(card["accent_color"], expected);
    }
}

#[cfg(test)]
mod edit_budget_tests {
    use std::{cell::RefCell, future::ready};

    use super::*;

    fn fixture() -> (Arc<CardConfig>, Arc<Client>) {
        let config = CardConfig::from_env(&|key| match key {
            "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
            "MUSIC_PLACEHOLDER_IMAGE_URL" => Some("https://media.example/placeholder".into()),
            _ => None,
        })
        .unwrap();
        let client = Client::new("https://api.nntune.com", "ntk_fixture")
            .unwrap()
            .with_fixture(|request| {
                let path = request.url().path();
                let title = match path.as_bytes().last() {
                    Some(b'1') => "Current fixture",
                    Some(b'2') => "Queue alpha",
                    Some(b'3') => "Queue beta",
                    Some(b'4') => "Queue gamma",
                    _ => {
                        let mut missing = axum::http::Response::new(String::new());
                        *missing.status_mut() = axum::http::StatusCode::NOT_FOUND;
                        return Ok(reqwest::Response::from(missing));
                    }
                };
                Ok(reqwest::Response::from(axum::http::Response::new(
                    json!({"title": title}).to_string(),
                )))
            });
        (config, Arc::new(client))
    }

    fn track(id: u8) -> Queued {
        Queued {
            recording_mbid: format!("10000000-0000-4000-8000-{id:012}"),
            duration: Duration::from_secs(60),
        }
    }

    fn playing(upcoming: Option<u8>) -> View {
        View {
            favorites: None,
            requester: None,
            opened_ms: 0,
            status: Status::Playing,
            track: Some(track(1)),
            position: Duration::ZERO,
            terminal: false,
            play: 1,
            seeks: 0,
            queue_revision: 0,
            row_edits: 0,
            leaves_at: None,
            songs: 1,
            restore: Vec::new(),
            queued: usize::from(upcoming.is_some()),
            queue_page: None,
            upcoming: upcoming.into_iter().map(|id| (track(id), None)).collect(),
            upcoming_live: Vec::new(),
            live: None,
            fetching: false,
            shuffle: false,
            loop_mode: LoopMode::Off,
            quality: None,
        }
    }

    #[test]
    fn a_live_track_card_falls_back_to_its_hint_and_says_it_is_being_fetched() {
        let (config, _) = fixture();
        let hint = |title: &str| LiveHint {
            title: title.into(),
            artist: "Band".into(),
            release: None,
            art_url: None,
        };
        let mut view = playing(Some(2));
        view.live = Some(hint("Fresh"));
        view.upcoming_live = vec![Some(hint("Later"))];
        view.fetching = true;
        let card = |view: &View| {
            payload(
                &config,
                view,
                &HashMap::new(),
                None,
                Accent::State,
                1,
                false,
            )["body"]
                .to_string()
        };
        let fetching = card(&view);
        assert!(fetching.contains("Getting this track..."), "{fetching}");
        assert!(
            fetching.contains("Fresh") && fetching.contains("Later"),
            "{fetching}"
        );
        view.fetching = false;
        assert!(!card(&view).contains("Getting this track..."));
    }

    #[tokio::test(start_paused = true)]
    async fn queue_bursts_publish_the_latest_view_once_per_window() {
        let (config, client) = fixture();
        let start = Instant::now();
        let sent = RefCell::new(Vec::new());
        publish(
            config,
            client,
            || {
                let millis = start.elapsed().as_millis();
                let upcoming = match millis {
                    0..500 => None,
                    500..1_500 | 5_500..6_000 => Some(2),
                    1_500..4_500 | 6_000..10_500 => Some(3),
                    4_500..5_500 => Some(4),
                    _ => return None,
                };
                Some(playing(upcoming))
            },
            |body, revision, _| {
                sent.borrow_mut()
                    .push((start.elapsed(), revision, body["body"].to_string()));
                ready(Delivery::Delivered)
            },
        )
        .await;

        let sent = sent.into_inner();
        assert_eq!(sent.len(), 3);
        assert_eq!((sent[0].0, sent[0].1), (Duration::ZERO, 1));
        assert!(!sent[0].2.contains("Up next"));
        assert_eq!((sent[1].0, sent[1].1), (Duration::from_secs(5), 2));
        assert!(sent[1].2.contains("Queue gamma"));
        assert!(!sent[1].2.contains("Queue alpha") && !sent[1].2.contains("Queue beta"));
        assert_eq!((sent[2].0, sent[2].1), (Duration::from_secs(10), 3));
        assert!(sent[2].2.contains("Queue beta"));
    }

    #[tokio::test(start_paused = true)]
    async fn playback_controls_and_attribution_removal_bypass_the_queue_window() {
        let (config, client) = fixture();
        let start = Instant::now();
        let sent = RefCell::new(Vec::new());
        publish(
            config,
            client,
            || {
                let millis = start.elapsed().as_millis();
                if millis >= 2_500 {
                    return None;
                }
                let mut view = playing((millis >= 500).then_some(2));
                view.favorites = Some((millis < 1_500).then_some(7));
                if millis >= 500 {
                    view.status = Status::Paused;
                }
                if millis >= 1_000 {
                    view.shuffle = true;
                    view.loop_mode = LoopMode::Track;
                }
                if millis >= 2_000 {
                    view.terminal = true;
                    view.status = Status::Stopped;
                }
                Some(view)
            },
            |body, _, _| {
                sent.borrow_mut()
                    .push((start.elapsed(), body["body"].to_string()));
                ready(Delivery::Delivered)
            },
        )
        .await;

        let sent = sent.into_inner();
        assert_eq!(
            sent.iter()
                .map(|(time, _)| time.as_millis())
                .collect::<Vec<_>>(),
            [0, 500, 1_000, 1_500, 2_000]
        );
        assert!(sent[0].1.contains(r#""label":"Pause""#));
        assert!(sent[1].1.contains(r#""label":"Play""#));
        assert!(sent[1].1.contains("Queue alpha"));
        assert!(sent[2].1.contains(r#""style":3"#) && sent[2].1.contains("Current setting"));
        assert!(sent[2].1.contains("<@7>"));
        assert!(!sent[3].1.contains("<@7>"));
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_retry_uses_the_latest_view_when_the_bucket_opens() {
        let (config, client) = fixture();
        let start = Instant::now();
        let sent = RefCell::new(Vec::new());
        publish(
            config,
            client,
            || {
                let millis = start.elapsed().as_millis();
                let upcoming = match millis {
                    0..500 => None,
                    500..1_000 => Some(2),
                    1_000..2_500 => Some(3),
                    2_500..3_000 => Some(4),
                    _ => return None,
                };
                let mut view = playing(upcoming);
                if (500..1_000).contains(&millis) {
                    view.status = Status::Paused;
                }
                Some(view)
            },
            |body, revision, play| {
                sent.borrow_mut()
                    .push((start.elapsed(), revision, play, body));
                ready(if revision == 2 {
                    delivery(
                        StatusCode::TOO_MANY_REQUESTS,
                        Some(&HeaderValue::from_static("2")),
                    )
                } else {
                    Delivery::Delivered
                })
            },
        )
        .await;

        let sent = sent.into_inner();
        assert_eq!(sent.len(), 3);
        let (attempt_at, revision, play, rejected) = &sent[1];
        assert_eq!(
            (*attempt_at, *revision, *play),
            (Duration::from_millis(500), 2, (1, (0, 0)))
        );
        assert!(rejected["body"].to_string().contains("Queue alpha"));
        let (retried_at, revision, play, retried) = &sent[2];
        assert_eq!(
            (*retried_at, *revision, *play),
            (Duration::from_millis(2_500), 3, (1, (0, 0)))
        );
        assert_eq!(retried["create"], json!(false));
        let body = retried["body"].to_string();
        assert!(body.contains("Queue gamma"));
        assert!(!body.contains("Queue alpha") && !body.contains("Queue beta"));
        assert!(body.contains(r#""label":"Pause""#));
    }
}

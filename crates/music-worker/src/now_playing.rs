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

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use futures_util::future::join_all;
use music_core::{
    card::{
        self, render, Accent, Art, ArtSize, Card, Placeholder, Row, Source, Status, Track,
        View as CardView,
    },
    card_message::retry_create,
    queue::{LiveHint, LoopMode, Track as Queued},
};
use music_nntune::{Client, Error};
use serde_json::{json, Value};
use tokio::time::{sleep, sleep_until, Instant};

pub struct CardConfig {
    marker: String,
    placeholder: Option<Placeholder>,
    music_command: Option<u64>,
    cover: AtomicBool,
    large_art: AtomicBool,
    assets: HashMap<String, String>,
}

/// The server's card settings; the card is edited as soon as one changes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Look {
    accent: Accent,
    art_size: ArtSize,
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
        let assets = env("MUSIC_CARD_EMOJIS")
            .and_then(|inventory| serde_json::from_str(&inventory).ok())
            .unwrap_or_default();
        let music_command = env("MUSIC_COMMAND_ID")
            .and_then(|id| id.parse().ok())
            .filter(|id| *id != 0);
        let cover = AtomicBool::new(env("MUSIC_CARD_ACCENT").as_deref() != Some("off"));
        let large_art = AtomicBool::new(env("MUSIC_CARD_ART").as_deref() == Some("large"));
        Some(Arc::new(Self {
            marker,
            placeholder,
            music_command,
            cover,
            large_art,
            assets,
        }))
    }

    fn emoji(&self, name: &str) -> Option<u64> {
        let raw = self.assets.get(name)?;
        let id = raw.parse::<NonZeroU64>().ok()?.get();
        (id.to_string() == *raw).then_some(id)
    }

    /// The heartbeat answer's settings; an absent or unknown value keeps the current one.
    pub fn refresh_look(&self, headers: &HeaderMap) {
        let value = |name| headers.get(name).map(|value| value.as_bytes());
        match value("x-music-card-accent") {
            Some(b"cover") => self.cover.store(true, Ordering::Relaxed),
            Some(b"off") => self.cover.store(false, Ordering::Relaxed),
            _ => {}
        }
        match value("x-music-card-art") {
            Some(b"small") => self.large_art.store(false, Ordering::Relaxed),
            Some(b"large") => self.large_art.store(true, Ordering::Relaxed),
            _ => {}
        }
    }

    fn look(&self) -> Look {
        Look {
            accent: match self.cover.load(Ordering::Relaxed) {
                true => Accent::Cover,
                false => Accent::Off,
            },
            art_size: match self.large_art.load(Ordering::Relaxed) {
                true => ArtSize::Large,
                false => ArtSize::Small,
            },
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
    /// Unix seconds when a paused session leaves.
    pub leaves_at: Option<u64>,
    /// Visible rows with the member who requested each.
    pub upcoming: Vec<(Queued, Option<u64>)>,
    /// What each `upcoming` row shows until NNTune can describe it.
    pub upcoming_live: Vec<Option<LiveHint>>,
    /// The playing track's live hint, and whether its first audio is still to come.
    pub live: Option<LiveHint>,
    /// `(page, pages)` while the queue view is open; `upcoming` then holds that page.
    pub queue_page: Option<(usize, usize)>,
    /// With a page open, the number of songs in the history view that `upcoming` lists a page of.
    pub history: Option<usize>,
    /// How each `upcoming` row of the history view was picked: empty, or one note per row.
    pub notes: Vec<&'static str>,
    /// Every song waiting, including those beyond the visible `upcoming` rows.
    pub queued: usize,
    pub shuffle: bool,
    pub loop_mode: LoopMode,
    /// Whether Previous would be accepted now.
    pub has_previous: bool,
    /// The `(recording, milliseconds)` pairs the ended card can restore.
    pub restore: Vec<(String, u64)>,
}

impl View {
    fn shows_member(&self) -> bool {
        let shows_current =
            self.history.is_none() && self.queue_page.is_none_or(|(page, _)| page == 1);
        (shows_current && (self.requester.is_some() || matches!(self.favorites, Some(Some(_)))))
            || self.upcoming.iter().any(|(_, member)| member.is_some())
    }

    fn same_playback(&self, other: &Self) -> bool {
        self.play == other.play
            && self.seeks == other.seeks
            && self.leaves_at == other.leaves_at
            && self.queue_page.map(|(page, _)| page) == other.queue_page.map(|(page, _)| page)
            && self.history == other.history
            && self.status == other.status
            && self.track == other.track
            && self.favorites == other.favorites
            && self.requester == other.requester
            && self.shuffle == other.shuffle
            && self.loop_mode == other.loop_mode
            && self.has_previous == other.has_previous
    }
}

/// A live hint in the shape of NNTune's track row, with only the fields it has.
fn hint_fields(hint: &LiveHint) -> Value {
    let mut row = json!({"title": hint.title, "artist": hint.artist});
    if let Some(art) = &hint.art_url {
        row["art_url"] = json!(art);
    }
    row
}

fn payload(
    config: &CardConfig,
    view: &View,
    metadata: &HashMap<String, Result<Value, Error>>,
    look: Look,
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
        duration: track.duration,
        art,
        cover_dominant_color: text("cover_dominant_color"),
        source: match (view.requester, view.favorites) {
            (Some(member), _) => Source::Request(member),
            (_, Some(None)) => Source::Favorites,
            (_, Some(Some(member))) => Source::NamedFavorites(member),
            _ => Source::Autoplay,
        },
    });
    let song = usize::try_from(view.play).unwrap_or(usize::MAX);
    let first = match (view.queue_page, view.history) {
        (Some((page, _)), Some(songs)) => card::history_page(songs, page).1.start,
        (Some((page, _)), None) => card::queue_page(song, view.queued, page).1.start,
        _ => 0,
    };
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
            let field = |name| row.and_then(|row| row[name].as_str()).unwrap_or("");
            let title = Some(field("title")).filter(|title| !title.is_empty());
            let title = title.unwrap_or("Unknown track").to_owned();
            let position = (first + index + 1) as u64;
            (position, title, field("artist").to_owned(), *member)
        })
        .collect();
    let rows: Vec<_> = upcoming
        .iter()
        .enumerate()
        .map(|(index, (position, title, artists, member))| Row {
            position: *position,
            title,
            artists,
            member: *member,
            note: view.notes.get(index).copied().unwrap_or(""),
        })
        .collect();
    let ended = view.terminal && !refused;
    let card = Card {
        marker: &config.marker,
        revision: rev,
        status: view.status,
        accent: look.accent,
        art_size: look.art_size,
        track,
        position: view.position,
        ended,
        leaves_at: view.leaves_at,
        song: view.play,
        has_previous: view.has_previous,
        queued: view.queued,
        view: match (view.queue_page, view.history) {
            (Some((page, pages)), Some(songs)) => CardView::History { page, pages, songs },
            (Some((page, pages)), None) => CardView::Queue { page, pages },
            _ => CardView::Player,
        },
        rows: &rows,
        shuffle: view.shuffle,
        loop_mode: view.loop_mode,
        restorable: !view.restore.is_empty(),
        refused,
        placeholder: config.placeholder.as_ref(),
        music_command: config.music_command,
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

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Delivered,
    Backoff(Duration),
    /// A permission refusal (403); retry briefly in case access returns, then stop.
    Forbidden,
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
        StatusCode::FORBIDDEN => Delivery::Forbidden,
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
    for inventory in [r#"{"Play":"1","Queue":7}"#, "[]", "not json", ""] {
        assert_eq!(config(inventory).emoji("Play"), None, "{inventory}");
    }
}

#[cfg(test)]
#[test]
fn delivery_stops_on_permanent_refusal_and_bounds_retry_after() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::NOT_FOUND,
        StatusCode::CONFLICT,
        StatusCode::PAYLOAD_TOO_LARGE,
    ] {
        assert_eq!(delivery(status, None), Delivery::End);
    }
    assert_eq!(delivery(StatusCode::FORBIDDEN, None), Delivery::Forbidden);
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
const MEMBER_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Bounded backoff for consecutive 403s (70s total, inside the 120s nonce window).
const FORBIDDEN_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(40),
];

async fn wait_for_stop(view: &impl Fn() -> Option<View>) {
    loop {
        sleep(VIEW_POLL_INTERVAL).await;
        if view().is_none_or(|latest| latest.terminal) {
            break;
        }
    }
}

struct PostedCard {
    view: View,
    look: Look,
    queue_edit_at: Instant,
    member_check_at: Option<Instant>,
}

impl PostedCard {
    fn needs_prompt_edit(&self, view: &View, look: Look) -> bool {
        view.terminal || !view.same_playback(&self.view) || look != self.look
    }
}

fn retryable(error: &Error) -> bool {
    matches!(
        error,
        Error::Busy | Error::Transport | Error::Status(StatusCode::REQUEST_TIMEOUT)
    ) || matches!(error, Error::Status(status) if status.is_server_error())
}

/// One writer per session. Skip unchanged views, except to have the Worker recheck a card
/// that shows a member for erasures; that resend and its retries keep the button revision.
/// Cache only visible track metadata, and use the latest playback state after delays
/// rather than queueing Discord edits.
pub async fn publish<F: Future<Output = Delivery>>(
    config: Arc<CardConfig>,
    client: Arc<Client>,
    view: impl Fn() -> Option<View>,
    send: impl Fn(Value, u64, u64) -> F,
) {
    let mut posted: Option<PostedCard> = None;
    let mut metadata = HashMap::new();
    let mut retry_at = Instant::now();
    let mut retry_delay = CATALOG_RETRY;
    let mut metadata_changed = false;
    let mut first = None;
    let mut revision = 0u64;
    let mut retry_delivery = false;
    let mut forbidden_retries = 0usize;
    while let Some(mut current) = view() {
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
                    && !last.needs_prompt_edit(&current, config.look())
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
            let failed = fetched
                .iter()
                .any(|(_, row)| row.as_ref().is_err_and(retryable));
            metadata.extend(fetched);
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
            let look = config.look();
            let now = Instant::now();
            let changed = retry_delivery
                || posted.as_ref().is_none_or(|last| {
                    last.needs_prompt_edit(&current, look)
                        || (now >= last.queue_edit_at
                            && (current.upcoming != last.view.upcoming
                                || (current.queue_page.is_some()
                                    && current.queued != last.view.queued)
                                || metadata_changed))
                });
            let member_check = posted
                .as_ref()
                .and_then(|last| last.member_check_at)
                .is_some_and(|at| now >= at);
            if changed || member_check {
                revision += u64::from(changed);
                let now = now.into_std();
                let create = posted.is_none() && retry_create(Some(*first.get_or_insert(now)), now);
                let mut update = payload(&config, &current, &metadata, look, revision, refused);
                update["create"] = json!(create && (!current.terminal || refused));
                if current.terminal && member_check {
                    // The Worker may still hold the previous edit. Retry the same ended
                    // card until the writer is free or the session's shutdown deadline.
                    while let Delivery::Backoff(wait) =
                        send(update.clone(), revision, current.play).await
                    {
                        sleep(wait).await;
                    }
                    return;
                }
                if !changed {
                    update["refresh"] = json!(true);
                }
                // A background check must yield the writer to Stop within the shutdown window.
                let delivery = tokio::select! {
                    result = send(update, revision, current.play) => result,
                    () = wait_for_stop(&view), if !changed => continue,
                };
                if current.terminal {
                    return;
                }
                let wait = match delivery {
                    Delivery::End => return,
                    Delivery::Forbidden => {
                        let Some(&wait) = FORBIDDEN_RETRY_DELAYS.get(forbidden_retries) else {
                            return;
                        };
                        forbidden_retries += 1;
                        Some(wait)
                    }
                    Delivery::Backoff(wait) => Some(wait),
                    Delivery::Delivered => {
                        forbidden_retries = 0;
                        let now = Instant::now();
                        posted = Some(PostedCard {
                            member_check_at: current
                                .shows_member()
                                .then(|| now + MEMBER_CHECK_INTERVAL),
                            view: current,
                            look,
                            queue_edit_at: now + QUEUE_EDIT_INTERVAL,
                        });
                        metadata_changed = false;
                        retry_delivery = false;
                        None
                    }
                };
                if let Some(wait) = wait {
                    retry_delivery = changed;
                    if view().is_some_and(|latest| !latest.terminal) {
                        tokio::select! {
                            () = sleep(wait) => {}
                            () = wait_for_stop(&view) => {}
                        }
                    }
                    continue;
                }
            }
        }
        sleep(VIEW_POLL_INTERVAL).await;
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
            leaves_at: None,
            restore: Vec::new(),
            queued: 0,
            queue_page: None,
            history: None,
            notes: Vec::new(),
            opened_ms: 0,
            upcoming: Vec::new(),
            upcoming_live: Vec::new(),
            live: None,
            shuffle: false,
            loop_mode: LoopMode::Off,
            has_previous: true,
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
    let cases = [
        Status::Playing,
        Status::Playing,
        Status::Paused,
        Status::Playing,
        Status::Stopped,
    ];
    let config = CardConfig::from_env(&|key| match key {
        "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
        "MUSIC_PLACEHOLDER_IMAGE_URL" => placeholder.map(str::to_owned),
        "MUSIC_CARD_EMOJIS" => Some(r#"{"Pause":"2","LoopSongEnabled":"3"}"#.into()),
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
                        "title": "Fixture", "cover_dominant_color": "#9090d0",
                    });
                    if let Some(url) = cover {
                        track["art_url"] = json!(url);
                    }
                    track
                }
                path if path == format!("/v1/tracks/{NEXT}") => json!({"title": "Next fixture"}),
                path => panic!("unexpected request {path}"),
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
            let status = cases[index];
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
                leaves_at: None,
                restore: terminal
                    .then(|| (MBID.into(), 60_000))
                    .into_iter()
                    .collect(),
                queued: usize::from(updated),
                queue_page: None,
                history: None,
                notes: Vec::new(),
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
                loop_mode: if updated {
                    LoopMode::Track
                } else {
                    LoopMode::Off
                },
                shuffle: updated,
                has_previous: updated,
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
    assert!(
        first.contains("## Fixture\\n-# 1:00\\n-# `01`・<@123>"),
        "{first}"
    );
    let updated = sent[1]["body"].to_string();
    assert!(
        updated.contains("## <:LoopSongEnabled:3> Fixture"),
        "{updated}"
    );
    for (index, (update, status)) in sent.iter().zip(cases).enumerate() {
        assert_eq!(update["create"], json!(index == 0));
        let body = &update["body"];
        assert_eq!(body["flags"], 1 << 15);
        assert_eq!(body["allowed_mentions"], json!({"parse": []}));
        if status == Status::Stopped {
            let ended = body.to_string();
            assert!(ended.contains(":restore") && ended.contains(":join"));
            assert_eq!(update["restore"], json!([[MBID, 60_000]]));
            continue;
        }
        assert_eq!(update["restore"], Value::Null);
        let card = &body["components"][0];
        let parts = card["components"].as_array().unwrap();
        let time = match status {
            Status::Paused => "-# 0:34 / 1:00",
            _ => "-# 1:00\\n",
        };
        let details = parts
            .iter()
            .find(|part| part["type"] == 9 || part["type"] == 10);
        assert!(details.unwrap().to_string().contains(time));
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
        assert_eq!(controls.len(), 3);
        let shuffle = controls[0]["components"][0]["style"].as_u64();
        assert_eq!(shuffle, Some(if index > 0 { 3 } else { 2 }));
        let marker = update["marker"].as_str().unwrap();
        let layout = [
            &["shuffle", "previous", toggle, "skip", "queue"][..],
            &["options"][..],
            &["playlists", "browse", "settings"][..],
        ];
        for (row, actions) in controls.iter().zip(layout) {
            let ids: Vec<_> = row["components"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|button| button["custom_id"].as_str())
                .collect();
            let expected: Vec<_> = actions
                .iter()
                .map(|action| format!("twm:{marker}:{}:{action}", index + 1))
                .collect();
            assert_eq!(ids, expected);
        }
        assert!(!update["fallback"].to_string().contains(r#""emoji""#));
        assert_eq!(card["accent_color"], 0x9090D0);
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
            leaves_at: None,
            restore: Vec::new(),
            queued: usize::from(upcoming.is_some()),
            queue_page: None,
            history: None,
            notes: Vec::new(),
            upcoming: upcoming.into_iter().map(|id| (track(id), None)).collect(),
            upcoming_live: Vec::new(),
            live: None,
            shuffle: false,
            loop_mode: LoopMode::Off,
            has_previous: true,
        }
    }

    fn queue_view(upcoming: Option<u8>) -> View {
        View {
            queue_page: Some((1, 1)),
            ..playing(upcoming)
        }
    }

    #[test]
    fn a_live_track_card_falls_back_to_its_hint() {
        let (config, _) = fixture();
        let hint = |title: &str| LiveHint {
            title: title.to_owned().try_into().unwrap(),
            artist: "Band".to_owned().try_into().unwrap(),
            release: None,
            art_url: None,
        };
        let mut view = playing(Some(2));
        view.live = Some(hint("Fresh"));
        view.upcoming_live = vec![Some(hint("Later"))];
        view.queue_page = Some((1, 1));
        let card = |view: &View| {
            payload(
                &config,
                view,
                &HashMap::new(),
                Look {
                    accent: Accent::Off,
                    art_size: ArtSize::Small,
                },
                1,
                false,
            )["body"]
                .to_string()
        };
        let queue = card(&view);
        assert!(
            queue.contains("Fresh") && queue.contains("Later"),
            "{queue}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_player_card_ignores_changes_to_the_queue_count() {
        let (config, client) = fixture();
        let start = Instant::now();
        let sent = RefCell::new(Vec::new());
        publish(
            config,
            client,
            || {
                let millis = start.elapsed().as_millis();
                if millis >= 12_000 {
                    return None;
                }
                Some(View {
                    upcoming: Vec::new(),
                    ..playing((millis >= 500).then_some(2))
                })
            },
            |_, revision, _| {
                sent.borrow_mut().push(revision);
                ready(Delivery::Delivered)
            },
        )
        .await;
        assert_eq!(sent.into_inner(), [1]);
    }

    async fn assert_sent_at(view: impl Fn() -> View, expected: &[u64]) {
        let (config, client) = fixture();
        let start = Instant::now();
        let sent = RefCell::new(Vec::new());
        publish(
            config,
            client,
            || (start.elapsed() < Duration::from_secs(75)).then(&view),
            |body, revision, _| {
                sent.borrow_mut()
                    .push((start.elapsed().as_secs(), revision, body));
                ready(Delivery::Delivered)
            },
        )
        .await;
        let sent = sent.into_inner();
        let times: Vec<_> = sent.iter().map(|(at, ..)| *at).collect();
        assert_eq!(times, expected);
        for (at, revision, body) in &sent {
            assert_eq!(*revision, 1, "buttons already on screen keep working");
            assert_eq!(body["refresh"] == true, *at != 0);
            assert_eq!(body["body"], sent[0].2["body"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unchanged_card_that_shows_a_member_is_sent_again_for_a_fresh_erasure_check() {
        let requested = || View {
            requester: Some(7),
            ..playing(None)
        };
        let radio = || View {
            favorites: Some(Some(7)),
            ..playing(None)
        };
        let queued = || View {
            upcoming: vec![(track(2), Some(7))],
            ..queue_view(Some(2))
        };
        assert_sent_at(requested, &[0, 30, 60]).await;
        assert_sent_at(radio, &[0, 30, 60]).await;
        assert_sent_at(queued, &[0, 30, 60]).await;
        assert_sent_at(|| queue_view(Some(2)), &[0]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn card_rechecks_only_members_visible_on_the_open_page() {
        let history = || View {
            history: Some(0),
            requester: Some(7),
            ..queue_view(None)
        };
        assert_sent_at(history, &[0]).await;
        assert_sent_at(
            || View {
                queue_page: Some((2, 2)),
                queued: 6,
                favorites: Some(Some(7)),
                ..playing(Some(2))
            },
            &[0],
        )
        .await;
        assert_sent_at(
            || View {
                history: Some(1),
                requester: None,
                upcoming: vec![(track(2), Some(8))],
                ..history()
            },
            &[0, 30, 60],
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_backed_off_member_check_keeps_the_revision_until_the_card_changes() {
        let run = async |paused_from: u64, until: u64| {
            let (config, client) = fixture();
            let start = Instant::now();
            let sent = RefCell::new(Vec::new());
            publish(
                config,
                client,
                || {
                    let seconds = start.elapsed().as_secs();
                    (seconds < until).then(|| View {
                        requester: Some(7),
                        status: if seconds < paused_from {
                            Status::Playing
                        } else {
                            Status::Paused
                        },
                        ..playing(None)
                    })
                },
                |body, revision, _| {
                    let resumes = body["body"].to_string().contains(r#""label":"Play""#);
                    let mut sent = sent.borrow_mut();
                    sent.push((start.elapsed().as_secs(), revision, resumes));
                    ready(match sent.len() {
                        2 => delivery(
                            StatusCode::TOO_MANY_REQUESTS,
                            Some(&HeaderValue::from_static("2")),
                        ),
                        3 => delivery(StatusCode::BAD_GATEWAY, None),
                        _ => Delivery::Delivered,
                    })
                },
            )
            .await;
            sent.into_inner()
        };
        assert_eq!(
            run(u64::MAX, 70).await,
            [
                (0, 1, false),
                (30, 1, false),
                (32, 1, false),
                (37, 1, false),
                (67, 1, false)
            ]
        );
        assert_eq!(
            run(33, 70).await,
            [
                (0, 1, false),
                (30, 1, false),
                (32, 1, false),
                (37, 2, true),
                (67, 2, true)
            ]
        );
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
                Some(queue_view(upcoming))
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
        assert!(sent[2].1.contains(r#""style":3"#) && sent[2].1.contains(r#""value":"loop_off""#));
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
                let mut view = queue_view(upcoming);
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
            (Duration::from_millis(500), 2, 1)
        );
        assert!(rejected["body"].to_string().contains("Queue alpha"));
        let (retried_at, revision, play, retried) = &sent[2];
        assert_eq!(
            (*retried_at, *revision, *play),
            (Duration::from_millis(2_500), 3, 1)
        );
        assert_eq!(retried["create"], json!(false));
        let body = retried["body"].to_string();
        assert!(body.contains("Queue gamma"));
        assert!(!body.contains("Queue alpha") && !body.contains("Queue beta"));
        assert!(body.contains(r#""label":"Pause""#));
    }

    #[tokio::test(start_paused = true)]
    async fn a_transient_forbidden_recovers_and_keeps_the_button_revision() {
        let (config, client) = fixture();
        let start = Instant::now();
        let sent = RefCell::new(Vec::new());
        publish(
            config,
            client,
            || {
                let seconds = start.elapsed().as_secs();
                if seconds >= 180 {
                    return None;
                }
                let mut view = playing(None);
                view.requester = Some(7);
                if seconds >= 90 {
                    view.play = 2;
                    view.track = Some(track(2));
                }
                Some(view)
            },
            |body, revision, play| {
                let seconds = start.elapsed().as_secs();
                sent.borrow_mut()
                    .push((seconds, revision, play, body["refresh"] == true));
                ready(
                    if (20..50).contains(&seconds) || (110..140).contains(&seconds) {
                        delivery(StatusCode::FORBIDDEN, None)
                    } else {
                        Delivery::Delivered
                    },
                )
            },
        )
        .await;
        assert_eq!(
            sent.into_inner(),
            [
                (0, 1, 1, false),
                (30, 1, 1, true),
                (40, 1, 1, true),
                (60, 1, 1, true),
                (90, 2, 2, false),
                (120, 2, 2, true),
                (130, 2, 2, true),
                (150, 2, 2, true),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_sustained_forbidden_stops_after_bounded_retries() {
        let run = async |rate_limit_at: Option<usize>| {
            let (config, client) = fixture();
            let start = Instant::now();
            let sent = RefCell::new(Vec::new());
            publish(
                config,
                client,
                || {
                    (start.elapsed() < Duration::from_secs(600)).then(|| View {
                        requester: Some(7),
                        ..playing(None)
                    })
                },
                |_, _, _| {
                    let mut sent = sent.borrow_mut();
                    let attempt = sent.len();
                    sent.push(start.elapsed().as_secs());
                    ready(match attempt {
                        0 => Delivery::Delivered,
                        n if Some(n) == rate_limit_at => delivery(
                            StatusCode::TOO_MANY_REQUESTS,
                            Some(&HeaderValue::from_static("2")),
                        ),
                        _ => delivery(StatusCode::FORBIDDEN, None),
                    })
                },
            )
            .await;
            sent.into_inner()
        };
        assert_eq!(run(None).await, [0, 30, 40, 60, 100]);
        assert_eq!(run(Some(2)).await, [0, 30, 40, 42, 62, 102]);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_during_a_long_backoff_posts_the_ended_card_within_shutdown() {
        for (member_check, backoff_at, stop_at) in [(true, 30, 31), (false, 5, 6)] {
            let (config, client) = fixture();
            let start = Instant::now();
            let sent = RefCell::new(Vec::new());
            publish(
                config,
                client,
                || {
                    let seconds = start.elapsed().as_secs();
                    let mut view = if member_check {
                        View {
                            requester: Some(7),
                            ..playing(None)
                        }
                    } else {
                        queue_view((seconds >= backoff_at).then_some(2))
                    };
                    if seconds >= stop_at {
                        view.terminal = true;
                        view.status = Status::Stopped;
                        view.track = None;
                        view.upcoming.clear();
                        view.restore = vec![(track(1).recording_mbid, 1_000)];
                    }
                    Some(view)
                },
                |body, _, _| {
                    let mut sent = sent.borrow_mut();
                    sent.push((start.elapsed().as_secs(), body["restore"].is_array()));
                    ready(if sent.len() == 2 {
                        Delivery::Backoff(Duration::from_secs(60))
                    } else {
                        Delivery::Delivered
                    })
                },
            )
            .await;
            let sent = sent.into_inner();
            assert_eq!(
                sent,
                [(0, false), (backoff_at, false), (stop_at, true)],
                "member_check={member_check}"
            );
            assert!(
                start.elapsed() < Duration::from_secs(stop_at + 6),
                "member_check={member_check} exceeded shutdown limit: {:?}",
                start.elapsed()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_a_long_backoff_exits_without_waiting() {
        let (config, client) = fixture();
        let start = Instant::now();
        let attempts = RefCell::new(0usize);
        publish(
            config,
            client,
            || {
                (start.elapsed() < Duration::from_secs(31)).then(|| View {
                    requester: Some(7),
                    ..playing(None)
                })
            },
            |_, _, _| {
                let mut attempts = attempts.borrow_mut();
                *attempts += 1;
                ready(if *attempts == 2 {
                    Delivery::Backoff(Duration::from_secs(60))
                } else {
                    Delivery::Delivered
                })
            },
        )
        .await;
        assert_eq!(*attempts.borrow(), 2);
        assert!(start.elapsed() < Duration::from_secs(37));
    }
}

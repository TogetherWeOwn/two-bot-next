use std::{
    future::Future,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::http::{HeaderValue, StatusCode};
use music_core::{
    card::{render, Accent, Art, Card, Emoji, Placeholder, Source, Status, Track},
    card_message::retry_create,
    queue::{LoopMode, Track as Queued},
};
use music_nntune::Client;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};

pub struct CardConfig {
    marker: String,
    placeholder: Placeholder,
    cover: AtomicBool,
    assets: Value,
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
        let placeholder = Placeholder::new(&env("MUSIC_PLACEHOLDER_IMAGE_URL")?)?;
        let assets = env("MUSIC_CARD_EMOJIS")
            .and_then(|inventory| serde_json::from_str(&inventory).ok())
            .unwrap_or_default();
        let cover = AtomicBool::new(env("MUSIC_CARD_ACCENT").as_deref() == Some("cover"));
        Some(Arc::new(Self {
            marker,
            placeholder,
            cover,
            assets,
        }))
    }

    fn emoji(&self, name: &str) -> Option<Emoji> {
        let asset = &self.assets[name];
        let raw = asset["id"].as_str()?;
        let id = raw.parse::<NonZeroU64>().ok()?.get();
        let animated = asset["animated"].as_bool()?;
        (id.to_string() == raw && animated == (name == "nt_playing"))
            .then_some(Emoji { id, animated })
    }

    pub fn refresh_accent(&self, accent: &HeaderValue) {
        match accent.as_bytes() {
            b"cover" => self.cover.store(true, Ordering::Relaxed),
            b"state" => self.cover.store(false, Ordering::Relaxed),
            _ => {}
        }
    }
}

pub struct View {
    pub favorites: Option<Option<String>>,
    pub status: Status,
    pub track: Option<Queued>,
    pub position: Duration,
    pub terminal: bool,
    pub play: u64,
}

fn payload(
    config: &CardConfig,
    view: &View,
    data: &Value,
    accent: Accent,
    rev: u64,
    create: bool,
) -> Value {
    let text = |field: &str| data.get(field).and_then(Value::as_str);
    let art = data.get("art_url").map_or(Art::Absent, |value| {
        Art::Returned(value.as_str().unwrap_or(""))
    });
    let track = view.track.as_ref().map(|track| Track {
        title: text("title").unwrap_or("Unknown track"),
        artists: text("artist").unwrap_or(""),
        album: text("release"),
        year: None,
        number: None,
        duration: track.duration,
        art,
        cover_dominant_color: text("cover_dominant_color"),
        source: match &view.favorites {
            None => Source::Queue,
            Some(None) => Source::Favorites,
            Some(Some(name)) => Source::NamedFavorites(name),
        },
    });
    let card = Card {
        marker: &config.marker,
        revision: rev,
        status: view.status,
        accent,
        track,
        position: view.position,
        up_next: &[],
        shuffle: false,
        loop_mode: LoopMode::Off,
        resumable: view.track.is_some(),
        quality: "",
        placeholder: &config.placeholder,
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
    json!({ "marker": config.marker, "create": create && !view.terminal,
        "fallback": (fallback != rendered.body).then_some(fallback), "body": rendered.body })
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

/// One writer per session. Skip unchanged views, cache only the current track's metadata,
/// and use the latest playback state after delays rather than queueing Discord edits.
pub async fn publish<F: Future<Output = Delivery>>(
    config: Arc<CardConfig>,
    client: Arc<Client>,
    view: impl Fn() -> Option<View>,
    send: impl Fn(Value) -> F,
) {
    let mut posted = None;
    let mut metadata = Value::Null;
    let mut cached = None;
    let mut first = None;
    let mut revision = 0u64;
    while let Some(mut current) = view() {
        if first.is_none() && current.track.is_none() {
            if current.terminal {
                return;
            }
        } else {
            if cached != current.track {
                metadata = match &current.track {
                    Some(track) => client.track(track).await.unwrap_or(Value::Null),
                    None => Value::Null,
                };
                cached.clone_from(&current.track);
                let Some(latest) = view() else { return };
                if latest.track != current.track {
                    continue;
                }
                current = latest;
            }
            let accent = if config.cover.load(Ordering::Relaxed) {
                Accent::Cover
            } else {
                Accent::State
            };
            let state = (current.status, current.play, accent);
            if posted.as_ref() != Some(&state) || current.terminal {
                revision += 1;
                let now = Instant::now().into_std();
                let create = posted.is_none() && retry_create(Some(*first.get_or_insert(now)), now);
                let update = payload(&config, &current, &metadata, accent, revision, create);
                let delivery = send(update).await;
                if current.terminal {
                    return;
                }
                match delivery {
                    Delivery::End => return,
                    Delivery::Backoff(wait) => sleep(wait).await,
                    Delivery::Delivered => posted = Some(state),
                }
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn playback_edits_keep_the_accent_and_swap_the_indicator_and_labels() {
    const MBID: &str = "10000000-0000-4000-8000-000000000001";
    let cases = [
        (Status::Playing, "<a:nt_playing:1>", "Pause"),
        (Status::Paused, "<:nt_playing_still:2>", "Play"),
        (Status::Playing, "<a:nt_playing:1>", "Pause"),
        (Status::Stopped, "<:nt_playing_still:2>", "Play"),
    ];
    let config = CardConfig::from_env(&|key| match key {
        "MUSIC_CARD_MARKER" => Some("abcdefghij0123456789".into()),
        "MUSIC_CARD_ACCENT" => Some("cover".into()),
        "MUSIC_PLACEHOLDER_IMAGE_URL" => Some("https://media.example/placeholder".into()),
        "MUSIC_CARD_EMOJIS" => Some(r#"{"nt_playing":{"id":"1","animated":true},"nt_playing_still":{"id":"2","animated":false}}"#.into()),
        _ => None,
    }).unwrap();
    let client = Client::new("https://api.nntune.com", "ntk_fixture").unwrap().with_fixture(|request| {
        assert_eq!(request.url().host_str(), Some("api.nntune.com"));
        assert_eq!(request.url().path(), format!("/v1/tracks/{MBID}"));
        Ok(reqwest::Response::from(axum::http::Response::new(br##"{"title":"Fixture","art_url":"https://media.example/cover","cover_dominant_color":"#9090d0"}"##.to_vec())))
    });
    let sent = std::cell::RefCell::new(Vec::new());
    publish(
        config,
        Arc::new(client),
        || {
            let status = cases[sent.borrow().len()].0;
            let terminal = status == Status::Stopped;
            Some(View {
                favorites: None,
                status,
                terminal,
                position: Duration::from_secs(34),
                play: 1,
                track: (!terminal).then(|| Queued {
                    recording_mbid: MBID.into(),
                    duration: Duration::from_secs(60),
                }),
            })
        },
        |body| {
            sent.borrow_mut().push(body);
            std::future::ready(Delivery::Delivered)
        },
    )
    .await;
    let sent = sent.into_inner();
    let cover = &sent[0]["body"]["components"][0]["accent_color"];
    assert_ne!(cover, &json!(music_core::card::PLAYING_ACCENT));
    for (index, (update, (status, indicator, label))) in sent.iter().zip(cases).enumerate() {
        assert_eq!(update["create"], json!(index == 0));
        let card = &update["body"]["components"][0];
        let content = card["components"][0]["content"].as_str().unwrap();
        assert!(content.starts_with(indicator));
        let time = match status {
            Status::Playing => " Playing\n-# 1:00",
            Status::Paused => " Paused\n-# 0:34 / 1:00",
            Status::Stopped => " Stopped",
        };
        assert_eq!(content, format!("{indicator}{time}"));
        assert!(card.to_string().contains(&format!(r#""label":"{label}""#)));
        assert!(!update["fallback"].to_string().contains("nt_playing"));
        let expected = if status == Status::Stopped {
            json!(music_core::card::IDLE_ACCENT)
        } else {
            cover.clone()
        };
        assert_eq!(card["accent_color"], expected);
    }
}

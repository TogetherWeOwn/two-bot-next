use music_core::card::*;
use serde_json::{json, Value};
#[path = "fixtures/card_base.rs"]
pub(super) mod base;
#[path = "fixtures/card_data.rs"]
mod data;
use base::*;
use data::*;

/// Compare with `fixtures/<name>.json`; `BLESS_CARDS=1` rewrites it.
fn snapshot(name: &str, body: &Value) {
    let path = format!("{}/tests/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let actual = serde_json::to_string_pretty(body).unwrap() + "\n";
    if std::env::var_os("BLESS_CARDS").is_some() {
        std::fs::write(&path, &actual).unwrap();
    }
    assert_eq!(actual, std::fs::read_to_string(&path).unwrap(), "{name}");
}

/// Discord's Components V2 message limits, checked on every layout.
fn validate(body: &Value, revision: u64) {
    assert_eq!(body["flags"], 1 << 15);
    assert_eq!(body["allowed_mentions"], json!({"parse": []}));
    assert!(body.get("content").is_none() && body.get("embeds").is_none());
    let (mut count, mut chars) = (0, 0);
    let marker = format!("twm:{MARKER}:{revision}:");
    walk(body, 0, &mut |node| {
        count += 1;
        let text = |key: &str| node[key].as_str().unwrap().to_owned();
        let children = node["components"].as_array().map_or(0, Vec::len);
        match node["type"].as_u64().unwrap() {
            1 => assert!((1..=5).contains(&children)),
            2 => {
                assert!(text("label").chars().count() <= 80);
                let id = text("custom_id");
                assert!(ACTIONS.contains(&id.strip_prefix(&marker).unwrap()), "{id}");
            }
            9 => assert!((1..=3).contains(&children) && node["accessory"]["type"] == 11),
            10 => {
                let content = text("content");
                assert!(!content.trim().is_empty(), "empty Text Display");
                chars += content.chars().count();
            }
            3 => {
                let manage = text("custom_id") == format!("{marker}manage");
                assert!(manage || text("custom_id") == format!("{marker}options"));
                let values = node["options"].as_array().unwrap();
                assert!((1..=25).contains(&values.len()));
                assert!(values.iter().all(|o| {
                    let value = o["value"].as_str().unwrap();
                    ACTIONS.contains(&value) || (manage && MANAGE.contains(&value))
                }));
            }
            11 | 14 | 17 => {}
            other => panic!("unexpected component {other}"),
        }
    });
    assert!(count <= 40 && chars <= 4000, "{count} parts, {chars} chars");
}

fn walk(value: &Value, kind: u64, visit: &mut impl FnMut(&Value)) {
    for node in value["components"].as_array().into_iter().flatten() {
        let child = node["type"].as_u64().unwrap();
        assert!(allowed(kind).contains(&child), "{child} inside {kind}");
        visit(node);
        walk(node, child, visit);
    }
    if let Some(accessory) = value.get("accessory") {
        assert!(kind == 9 && accessory["type"] == 11, "accessory on {kind}");
        visit(accessory);
    }
}

fn parts(body: &Value) -> &Vec<Value> {
    body["components"][0]["components"].as_array().unwrap()
}

fn toggle(body: &Value) -> &Value {
    &parts(body).iter().find(|part| part["type"] == 1).unwrap()["components"][1]
}

const MANAGE: [&str; 3] = ["reverse_queue", "clear_queue", "clear_history"];

#[test]
fn queue_view_pages_in_place_and_keeps_the_controls() {
    let mut card = card(Status::Playing, track(Art::Returned(COVER), Source::Queue));
    card.queue = Some(QueuePage { page: 1, pages: 3 });
    let first = render(&card).body;
    validate(&first, REVISION);
    snapshot("card_queue_first", &first);
    let text = first.to_string();
    assert!(text.contains("Manage queue") && text.contains("page 1/3") && text.contains("▶"));
    let disabled = |body: &Value, label: &str| {
        let mut found = None;
        walk(body, 0, &mut |n| {
            if n["label"] == label {
                found = Some(n["disabled"] == true);
            }
        });
        found.unwrap()
    };
    assert!(disabled(&first, "Previous") && !disabled(&first, "Next"));
    // The song already on top cannot move; the Worker still has room for its Lyrics button.
    assert!(disabled(&first, "Top 04") && !disabled(&first, "Remove 04"));
    let rows = [("Row", None); QUEUE_PAGE];
    card.up_next = &rows;
    let full = render(&card).body;
    validate(&full, REVISION);
    let mut parts_used = 0;
    walk(&full, 0, &mut |_| parts_used += 1);
    assert!(parts_used < 40, "{parts_used}");
    assert!(full["components"][0]["components"]
        .to_string()
        .contains("Cover art"));
    card.queue = Some(QueuePage { page: 3, pages: 3 });
    let last = render(&card).body;
    validate(&last, REVISION);
    assert!(
        !last.to_string().contains("▶"),
        "the playing row is page one only"
    );
    assert!(!disabled(&last, "Previous") && disabled(&last, "Last page"));
}

#[test]
fn only_a_paused_card_counts_down_to_leaving() {
    let mut card = card(Status::Paused, track(Art::Absent, Source::Queue));
    card.leaves_at = Some(1_800_000_000);
    let notice = "<t:1800000000:R> if nobody presses play";
    assert!(render(&card).body.to_string().contains(notice));
    card.status = Status::Playing;
    assert!(!render(&card).body.to_string().contains(notice));
}

#[test]
fn layouts_match_fixtures_and_discord_limits() {
    let named = track(Art::Returned(COVER), Source::NamedFavorites(MEMBER));
    let placeholder = track(Art::Absent, Source::Favorites);
    let malformed = track(
        Art::Returned("http://x"),
        Source::Request {
            position: 3,
            member: MEMBER,
        },
    );
    let cases = [
        ("card_playing", Status::Playing, named),
        ("card_paused_placeholder", Status::Paused, placeholder),
        ("card_playing_malformed", Status::Playing, malformed),
        ("card_stopped_idle", Status::Stopped, None),
    ];
    for (name, status, track) in cases {
        let mut card = card(status, track);
        card.resumable = status != Status::Stopped;
        if status == Status::Paused {
            card.emoji = &no_emoji;
        }
        let rendered = render(&card);
        validate(&rendered.body, REVISION);
        assert_eq!(rendered.art_contract_failure, name.ends_with("malformed"));
        snapshot(name, &rendered.body);
        let text = rendered.body.to_string();
        assert!(UNESCAPED.iter().all(|raw| !text.contains(raw)), "{text}");
    }
    let autoplay = render(&card(Status::Playing, track(Art::Absent, Source::Autoplay))).body;
    assert_eq!(
        parts(&autoplay)[0]["content"],
        format!("{PLAYING_STATUS}\n-# Autoplay")
    );
}

#[test]
fn refused_stopped_card_replaces_the_idle_hint_with_the_notice() {
    let mut card = card(Status::Stopped, None);
    card.refused = true;
    let rendered = render(&card);
    validate(&rendered.body, REVISION);
    assert_eq!(parts(&rendered.body)[1]["content"], REFUSED);
}

#[test]
fn a_live_track_shows_getting_it_until_its_first_audio() {
    let status = |fetching| {
        let mut card = card(Status::Playing, track(Art::Absent, Source::Queue));
        card.fetching = fetching;
        parts(&render(&card).body)[0]["content"].to_string()
    };
    let fetching = status(true);
    assert!(fetching.contains("**Getting this track...**"));
    assert!(status(false).contains("**Playing**"));
}

#[test]
fn absent_art_and_placeholder_use_the_text_only_fixture() {
    let request = Source::Request {
        position: 3,
        member: MEMBER,
    };
    let mut card = card(Status::Playing, track(Art::Absent, request));
    card.placeholder = None;
    card.accent = Accent::Cover;
    card.track.as_mut().unwrap().cover_dominant_color = Some("#9090d0");
    let rendered = render(&card);
    validate(&rendered.body, REVISION);
    assert!(!rendered.art_contract_failure);
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/card_playing_malformed.json")).unwrap();
    assert_eq!(rendered.body, expected);
}

#[test]
fn image_urls_are_used_exactly_as_returned() {
    let thumbnail = |art| {
        let mut card = card(Status::Playing, track(art, Source::Queue));
        card.quality = " "; // An empty line must not become an empty Text Display.
        let rendered = render(&card);
        validate(&rendered.body, REVISION);
        let url = parts(&rendered.body)[1]["accessory"]["media"]["url"].as_str();
        (url.map(str::to_owned), rendered.art_contract_failure)
    };
    assert_eq!(thumbnail(Art::Returned(COVER)), (Some(COVER.into()), false));
    let port = "https://img.nntune.example:8443/a.png";
    assert_eq!(thumbnail(Art::Returned(port)), (Some(port.into()), false));
    let upper = "HTTPS://Img.NNTune.example/A.PNG";
    assert_eq!(thumbnail(Art::Returned(upper)), (Some(upper.into()), false));
    assert_eq!(thumbnail(Art::Absent), (Some(PLACEHOLDER.into()), false));
    for url in MALFORMED {
        assert_eq!(thumbnail(Art::Returned(url)), (None, true), "{url:?}");
        assert!(Placeholder::new(url).is_none());
    }
}

#[test]
fn one_edit_swaps_play_pause_status_and_accent() {
    let mut card = card(Status::Playing, track(Art::Absent, Source::Queue));
    let playing = render(&card).body;
    card.status = Status::Paused;
    card.revision += 1;
    let paused = render(&card).body;
    validate(&paused, REVISION + 1);
    assert_eq!(playing["components"][0]["accent_color"], PLAYING_ACCENT);
    assert_eq!(paused["components"][0]["accent_color"], IDLE_ACCENT);
    let status = |body| parts(body)[0]["content"].clone();
    assert_eq!(status(&playing), PLAYING_STATUS);
    assert_eq!(status(&paused), PAUSED_STATUS);
    let id = |body| toggle(body)["custom_id"].as_str().unwrap().to_owned();
    assert_eq!(id(&playing), format!("twm:{MARKER}:{REVISION}:pause"));
    assert_eq!(id(&paused), format!("twm:{MARKER}:{}:play", REVISION + 1));
    assert_eq!(toggle(&paused)["emoji"]["name"], "Play");
    assert_eq!(toggle(&playing)["emoji"]["name"], "Pause");
    for (shuffle, mode, icon, current) in MODES {
        (card.shuffle, card.loop_mode) = (shuffle, mode);
        let body = render(&card).body;
        validate(&body, REVISION + 1);
        let row = &parts(&body).last().unwrap()["components"];
        assert_eq!(row[0]["label"], "Shuffle");
        assert_eq!(row[0]["style"], if shuffle { 3 } else { 2 });
        assert_eq!(row[0]["emoji"]["name"], "Shuffle");
        let menu = &parts(&body)[parts(&body).len() - 2]["components"][0];
        let marked = |o: &&Value| o["description"] == "Current setting";
        let options = menu["options"].as_array().unwrap();
        assert_eq!(options.iter().filter(marked).count(), 1);
        let current_option = options.iter().find(marked).unwrap();
        assert_eq!(current_option["value"], current);
        assert_eq!(current_option["emoji"]["name"], icon);
    }
    card.status = Status::Stopped;
    assert_eq!(toggle(&render(&card).body)["disabled"], false);
    card.resumable = false;
    assert_eq!(toggle(&render(&card).body)["disabled"], true);
}

#[test]
fn cover_accent_clamps_lightness_and_keeps_playback_status() {
    let accent = |body: &Value| body["components"][0]["accent_color"].as_u64();
    let mut track = track(Art::Returned(COVER), Source::Queue).unwrap();
    track.cover_dominant_color = Some("#9090d0");
    let mut card = card(Status::Playing, Some(track));
    assert_eq!(accent(&render(&card).body), Some(u64::from(PLAYING_ACCENT)));

    card.accent = Accent::Cover;
    let playing = render(&card).body;
    assert_eq!(accent(&playing), Some(0x8282CA));
    assert_eq!(parts(&playing)[0]["content"], PLAYING_STATUS);
    card.status = Status::Paused;
    let paused = render(&card).body;
    assert_eq!(accent(&paused), Some(0x8282CA));
    assert_eq!(parts(&paused)[0]["content"], PAUSED_STATUS);
    assert_eq!(toggle(&paused)["label"], "Play");

    card.track.as_mut().unwrap().cover_dominant_color = Some("#FF0000");
    card.status = Status::Playing;
    assert_eq!(accent(&render(&card).body), Some(0xFF0000));
    card.status = Status::Stopped;
    card.track = None;
    assert_eq!(accent(&render(&card).body), Some(u64::from(IDLE_ACCENT)));
}

#[test]
fn cover_accent_falls_back_when_metadata_or_artwork_cannot_be_used() {
    let mut art = track(Art::Returned(COVER), Source::Queue).unwrap();
    art.cover_dominant_color = Some("#0a2814");
    let mut card = card(Status::Paused, Some(art));
    card.accent = Accent::Cover;
    let accent = |card: &Card| render(card).body["components"][0]["accent_color"].as_u64();
    assert_eq!(accent(&card), Some(0x248F47));

    for color in [
        None,
        Some("#f00"),
        Some("#+f0000"),
        Some("#ff0000 "),
        Some(" ff0000"),
        Some("#FＦ000"),
        Some("#27fac0"), // Too little contrast on the light surface.
        Some("#0000ff"), // Too little contrast on the dark surface.
        Some("#000000"),
        Some("#ffffff"),
    ] {
        card.track.as_mut().unwrap().cover_dominant_color = color;
        assert_eq!(accent(&card), Some(u64::from(IDLE_ACCENT)), "{color:?}");
    }
    card.track.as_mut().unwrap().cover_dominant_color = Some("#ff0000");
    for art in [
        Art::Absent,
        Art::Returned(PLACEHOLDER),
        Art::Returned("http://invalid.example/cover"),
    ] {
        card.track.as_mut().unwrap().art = art;
        assert_eq!(accent(&card), Some(u64::from(IDLE_ACCENT)));
    }
}

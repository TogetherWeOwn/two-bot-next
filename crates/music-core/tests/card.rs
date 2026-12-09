use std::time::Duration;

use music_core::card::*;
use music_core::queue::LoopMode;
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
            2 if node["style"] == 5 => {
                assert!(node["url"].as_str().unwrap().starts_with("https://"))
            }
            2 => {
                // An icon-only button is fine; without its icon the label keeps it usable.
                assert!(node.get("emoji").is_some() || !text("label").is_empty());
                assert!(node["label"]
                    .as_str()
                    .is_none_or(|label| label.chars().count() <= 80));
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
                    assert!(o["label"].as_str().unwrap().chars().count() <= 100);
                    OPTIONS.contains(&value)
                        || value == "loop_off"
                        || (manage && MANAGE.contains(&value))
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

/// The `index`th component of the player card's `row`th action row.
fn control(body: &Value, row: usize, index: usize) -> &Value {
    &parts(body)
        .iter()
        .filter(|part| part["type"] == 1)
        .nth(row)
        .unwrap()["components"][index]
}

/// Every Text Display's content, in order. Button and option labels are plain text, not Markdown.
fn text_of(body: &Value) -> String {
    let mut lines = Vec::new();
    walk(body, 0, &mut |node| {
        lines.extend(node["content"].as_str().map(str::to_owned))
    });
    lines.join("\n")
}

const MANAGE: [&str; 3] = ["reverse_queue", "clear_queue", "clear_history"];

#[test]
fn queue_view_pages_in_place_and_keeps_the_controls() {
    let mut card = card(
        Status::Playing,
        track(Art::Returned(COVER), Source::Autoplay),
    );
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
    // The song already on top cannot move.
    assert!(disabled(&first, "Top 04") && !disabled(&first, "Remove 04"));
    let rows = [("Row", None); QUEUE_PAGE];
    card.up_next = &rows;
    let full = render(&card).body;
    validate(&full, REVISION);
    let mut parts_used = 0;
    walk(&full, 0, &mut |_| parts_used += 1);
    assert!(parts_used < 40, "{parts_used}");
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
    let mut card = card(Status::Paused, track(Art::Absent, Source::Autoplay));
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
    let malformed = track(Art::Returned("http://x"), Source::Request(MEMBER));
    let cases = [
        ("card_playing", Status::Playing, named),
        ("card_paused_placeholder", Status::Paused, placeholder),
        ("card_playing_malformed", Status::Playing, malformed),
        ("card_stopped_idle", Status::Stopped, None),
        ("card_ended", Status::Stopped, None),
    ];
    for (name, status, track) in cases {
        let mut card = card(status, track);
        card.ended = name == "card_ended";
        if status == Status::Paused {
            card.emoji = &no_emoji;
        }
        let rendered = render(&card);
        validate(&rendered.body, REVISION);
        assert_eq!(rendered.art_contract_failure, name.ends_with("malformed"));
        snapshot(name, &rendered.body);
        let text = text_of(&rendered.body);
        assert!(UNESCAPED.iter().all(|raw| !text.contains(raw)), "{text}");
    }
}

#[test]
fn an_ended_card_offers_restore_only_with_something_to_restore() {
    let actions = |restorable| {
        let mut card = card(Status::Stopped, None);
        (card.ended, card.restorable) = (true, restorable);
        let body = render(&card).body;
        validate(&body, REVISION);
        let row = parts(&body)[1]["components"].as_array().unwrap().clone();
        let id = |button: &Value| {
            button["custom_id"]
                .as_str()
                .unwrap()
                .rsplit(':')
                .next()
                .unwrap()
                .to_owned()
        };
        row.iter().map(id).collect::<Vec<_>>()
    };
    assert_eq!(actions(true), ["autoplay", "restore", "join"]);
    assert_eq!(actions(false), ["join"]);
}

#[test]
fn refused_stopped_card_replaces_the_idle_hint_with_the_notice() {
    let mut card = card(Status::Stopped, None);
    card.refused = true;
    let rendered = render(&card);
    validate(&rendered.body, REVISION);
    assert_eq!(parts(&rendered.body)[0]["content"], REFUSED);
}

#[test]
fn absent_art_and_placeholder_use_the_text_only_fixture() {
    let mut card = card(Status::Playing, track(Art::Absent, Source::Request(MEMBER)));
    card.placeholder = None;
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
        let card = card(Status::Playing, track(art, Source::Autoplay));
        let rendered = render(&card);
        validate(&rendered.body, REVISION);
        let url = parts(&rendered.body)[0]["accessory"]["media"]["url"].as_str();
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
fn one_edit_swaps_play_and_pause() {
    let mut card = card(Status::Playing, track(Art::Absent, Source::Autoplay));
    let playing = render(&card).body;
    card.status = Status::Paused;
    card.revision += 1;
    let paused = render(&card).body;
    validate(&paused, REVISION + 1);
    let id = |body| {
        control(body, 0, 2)["custom_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(id(&playing), format!("twm:{MARKER}:{REVISION}:pause"));
    assert_eq!(id(&paused), format!("twm:{MARKER}:{}:play", REVISION + 1));
    assert_eq!(control(&paused, 0, 2)["emoji"]["name"], "Play");
    assert_eq!(control(&playing, 0, 2)["emoji"]["name"], "Pause");
}

#[test]
fn loop_and_shuffle_show_by_swapping_a_value_and_an_icon() {
    let mut card = card(Status::Playing, track(Art::Absent, Source::Autoplay));
    for (shuffle, mode, option, value, icon) in MODES {
        (card.shuffle, card.loop_mode) = (shuffle, mode);
        let body = render(&card).body;
        validate(&body, REVISION);
        assert_eq!(control(&body, 0, 0)["style"], if shuffle { 3 } else { 2 });
        let swapped = &control(&body, 1, 0)["options"][option];
        assert_eq!(
            (swapped["value"].as_str(), swapped["emoji"]["name"].as_str()),
            (Some(value), Some(icon))
        );
    }
}

#[test]
fn the_previous_release_name_for_the_default_accent_still_reads() {
    let read = |name: &str| serde_json::from_value::<Accent>(json!(name)).unwrap();
    assert_eq!(
        (read("state"), read("cover"), read("off")),
        (Accent::Cover, Accent::Cover, Accent::Off)
    );
}

#[test]
fn the_player_card_follows_its_layout() {
    let mut long = track(Art::Absent, Source::Autoplay).unwrap();
    long.title = "Get Lucky (feat. Pharrell Williams and Nile Rodgers)";
    long.artists = "Daft Punk, Pharrell Williams, Nile Rodgers, Panda Bear";
    let mut card = card(Status::Paused, Some(long));
    card.song = 1;
    card.has_previous = false;
    card.position = Duration::from_secs(47);
    let body = render(&card).body;
    validate(&body, REVISION);
    let expected = [
        "## Get Lucky \\(feat\\. Pharrell Williams an...",
        "Daft Punk, Pharrell Williams, Nile Ro...",
        "-# 0:47 / 4:05",
        "-# `01`・Autoplay",
    ];
    assert!(text_of(&body).starts_with(&expected.join("\n")));
    // Previous waits until the session accepts it; the paused toggle is Play, lit.
    assert_eq!(control(&body, 0, 1)["disabled"], true);
    assert_eq!(
        (
            control(&body, 0, 2)["emoji"]["name"].as_str(),
            control(&body, 0, 2)["style"].as_u64()
        ),
        (Some("Play"), Some(1))
    );
    assert_eq!(
        control(&body, 1, 0)["options"][6]["label"],
        "Start radio: Daft Punk, Pharrell Williams, Nile Rodgers, Panda Bear"
    );
    card.status = Status::Playing;
    (card.song, card.has_previous) = (2, true);
    assert!(text_of(&render(&card).body).contains("-# 4:05\n"));
    assert_eq!(control(&render(&card).body, 0, 1)["disabled"], false);
    card.loop_mode = LoopMode::Track;
    let heading = text_of(&render(&card).body);
    assert!(heading.starts_with("## <:LoopSongEnabled:"), "{heading}");
}

#[test]
fn the_cover_colour_is_the_accent_exactly_as_given() {
    let accent = |color: Option<&'static str>, mode| {
        let mut track = track(Art::Returned(COVER), Source::Autoplay).unwrap();
        track.cover_dominant_color = color;
        let mut card = card(Status::Playing, Some(track));
        card.accent = mode;
        render(&card).body["components"][0]["accent_color"].as_u64()
    };
    assert_eq!(accent(Some("#0D0C0D"), Accent::Cover), Some(0x0D0C0D));
    assert_eq!(accent(Some("#FFFFFF"), Accent::Cover), Some(0xFFFFFF));
    assert_eq!(accent(Some("#0D0C0D"), Accent::Off), None);
    for color in [
        None,
        Some("#f00"),
        Some("#+f0000"),
        Some(" ff0000"),
        Some("#FＦ000"),
    ] {
        assert_eq!(accent(color, Accent::Cover), None, "{color:?}");
    }
}

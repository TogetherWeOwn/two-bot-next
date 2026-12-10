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
            12 => assert_eq!(node["items"].as_array().unwrap().len(), 1),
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

/// Every Text Display's content, in order.
fn text_of(body: &Value) -> String {
    let mut lines = Vec::new();
    walk(body, 0, &mut |node| {
        lines.extend(node["content"].as_str().map(str::to_owned))
    });
    lines.join("\n")
}

/// The button with this action in any row.
fn button_for(body: &Value, action: &str) -> Value {
    let mut found = None;
    let id = format!("twm:{MARKER}:{REVISION}:{action}");
    walk(body, 0, &mut |node| {
        if node["custom_id"] == id.as_str() {
            found = Some(node.clone());
        }
    });
    found.unwrap()
}

const MANAGE: [&str; 3] = ["reverse_queue", "clear_queue", "clear_history"];

fn rows(positions: std::ops::RangeInclusive<u64>) -> Vec<Row<'static>> {
    positions
        .map(|position| Row {
            position,
            title: "A Rather Long Song Title That Needs Cutting",
            artists: "Short",
            member: (position % 2 == 0).then_some(MEMBER),
            note: "",
        })
        .collect()
}

#[test]
fn queue_view_pages_in_place_and_keeps_the_controls() {
    let mut card = card(
        Status::Playing,
        track(Art::Returned(COVER), Source::Autoplay),
    );
    let page_rows = rows(4..=6);
    card.song = 3;
    card.rows = &page_rows;
    card.view = View::Queue { page: 1, pages: 3 };
    let first = render(&card).body;
    validate(&first, REVISION);
    snapshot("card_queue_first", &first);
    let text = text_of(&first);
    assert!(
        text.contains("QUEUE・8 songs") && text.contains("### <:NowPlaying:9034>\u{a0}\u{a0}"),
        "{text}"
    );
    assert!(
        text.contains("**A Rather Long Song Title Th...** - Short"),
        "{text}"
    );
    assert!(
        text.contains("-# `04`・<@123456789012345678>") && text.contains("-# `05`\n"),
        "{text}"
    );
    let disabled = |body: &Value, action: &str| button_for(body, action)["disabled"] == true;
    assert!(
        !disabled(&first, "queue_prev")
            && !disabled(&first, "queue_next")
            && !disabled(&first, "queue_last")
    );
    card.view = View::Queue { page: 3, pages: 3 };
    let last = render(&card).body;
    validate(&last, REVISION);
    assert!(
        !text_of(&last).contains("### "),
        "the playing song is page one only"
    );
    assert!(!disabled(&last, "queue_prev") && disabled(&last, "queue_next"));
    assert_eq!(button_for(&last, "queue_first")["style"], 1);
    // The queue button is lit while the view is open.
    assert_eq!(button_for(&last, "queue")["style"], 3);
    card.song = 1;
    let full = rows(2..=6);
    card.rows = &full;
    card.view = View::Queue { page: 1, pages: 3 };
    let mut parts_used = 0;
    walk(&render(&card).body, 0, &mut |_| parts_used += 1);
    assert!(parts_used < 40, "{parts_used}");
}

#[test]
fn history_view_lists_played_songs_without_the_playing_one() {
    let mut card = card(
        Status::Playing,
        track(Art::Returned(COVER), Source::Autoplay),
    );
    let played = rows(1..=2);
    card.rows = &played;
    card.view = View::History {
        page: 1,
        pages: 1,
        songs: 2,
    };
    let body = render(&card).body;
    validate(&body, REVISION);
    let text = text_of(&body);
    assert!(
        text.contains("HISTORY・2 songs") && !text.contains("### "),
        "{text}"
    );
    assert!(
        text.contains("-# `01`\n") && text.contains("-# `02`・<@123456789012345678>"),
        "{text}"
    );
    assert_eq!(button_for(&body, "history")["style"], 3);
    assert_eq!(button_for(&body, "queue")["style"], 3);
    // One page of history: Previous is off, Next stays on, the jump button is lit and off.
    let off = |action: &str| button_for(&body, action)["disabled"] == true;
    assert!(off("queue_prev") && !off("queue_next") && off("queue_last"));
    assert_eq!(button_for(&body, "queue_last")["style"], 1);
    // Clear History is offered while the history has songs and left out of an empty history view.
    let manage = |body: &Value| -> Vec<String> {
        let menu = button_for(body, "manage");
        let options = menu["options"].as_array().unwrap();
        options
            .iter()
            .map(|o| o["value"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(manage(&body), MANAGE);
    card.rows = &[];
    card.view = View::History {
        page: 1,
        pages: 1,
        songs: 0,
    };
    let empty = render(&card).body;
    validate(&empty, REVISION);
    assert_eq!(manage(&empty), MANAGE[..2]);
    // Euphony's empty history: a heading above Manage queue, and a line under the separator.
    snapshot("card_history_empty", &empty);
    let text = text_of(&empty);
    assert!(
        text.starts_with("### <:History:") && text.contains("\u{2000}History\n"),
        "{text}"
    );
    assert!(
        text.contains("HISTORY・0 songs\nNo recently played tracks"),
        "{text}"
    );
    card.rows = &played;
    let radio = [Row {
        note: RADIO,
        ..rows(5..=5).remove(0)
    }];
    card.rows = &radio;
    let text = text_of(&render(&card).body);
    assert!(text.contains(&format!("-# `05`・{RADIO}")), "{text}");
    assert_eq!(history_page(14, 3), (3, 12..14));
}

#[test]
fn queue_pages_are_groups_of_six_positions_from_the_first_song() {
    // (playing song, waiting songs, page) -> (pages, listed waiting songs)
    for ((song, waiting, page), expected) in [
        ((2, 48, 1), (9, 0..4)),
        ((2, 48, 2), (9, 4..10)),
        ((2, 48, 9), (9, 46..48)),
        ((1, 0, 1), (1, 0..0)),
        ((6, 3, 1), (2, 0..0)),
        ((7, 3, 1), (1, 0..3)),
    ] {
        assert_eq!(
            queue_page(song, waiting, page),
            expected,
            "{song} {waiting} {page}"
        );
    }
}

#[test]
fn layouts_match_fixtures_and_discord_limits() {
    let mut cover = track(Art::Returned(COVER), Source::NamedFavorites(MEMBER)).unwrap();
    cover.cover_dominant_color = Some("#0D0C0D");
    let malformed = Source::Request(MEMBER);
    let cases = [
        ("card_playing", Status::Playing, Some(cover)),
        (
            "card_paused_placeholder",
            Status::Paused,
            track(Art::Absent, Source::Favorites),
        ),
        (
            "card_playing_malformed",
            Status::Playing,
            track(Art::Returned("http://x"), malformed),
        ),
        ("card_stopped_idle", Status::Stopped, None),
    ];
    for (name, status, track) in cases {
        let mut card = card(status, track);
        if status == Status::Paused {
            (card.emoji, card.leaves_at) = (&no_emoji, Some(1_800_000_000));
        }
        let rendered = render(&card);
        validate(&rendered.body, REVISION);
        assert_eq!(rendered.art_contract_failure, name.ends_with("malformed"));
        snapshot(name, &rendered.body);
        let text = text_of(&rendered.body);
        assert!(UNESCAPED.iter().all(|raw| !text.contains(raw)), "{text}");
    }
    let mut ended = card(Status::Stopped, None);
    ended.ended = true;
    let join_only = render(&ended).body;
    validate(&join_only, REVISION);
    assert_eq!(
        control(&join_only, 0, 0)["custom_id"],
        format!("twm:{MARKER}:{REVISION}:join")
    );
    assert!(join_only["components"][0].get("accent_color").is_none());
    assert!(text_of(&join_only).contains("Use `/music play` to add"));
    ended.music_command = Some(1234);
    assert!(text_of(&render(&ended).body).contains("Use </music play:1234> to add"));
    ended.music_command = None;
    ended.restorable = true;
    let restorable = render(&ended).body;
    validate(&restorable, REVISION);
    snapshot("card_ended", &restorable);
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
    card.leaves_at = Some(1_800_000_000);
    let body = render(&card).body;
    validate(&body, REVISION);
    let text = text_of(&body);
    let expected = [
        "## Get Lucky \\(feat\\. Pharrell Williams an...",
        "Daft Punk, Pharrell Williams, Nile Ro...",
        "-# 0:47 / 4:05",
        "-# `01`・Autoplay",
        "-# Disconnects <t:1800000000:R>",
        "-# Want TWO Music to stay connected? Turn on 24/7 mode.",
    ];
    assert_eq!(text, expected.join("\n"));
    // Previous waits until the session accepts it; the paused toggle is Play, lit.
    assert_eq!(control(&body, 0, 1)["disabled"], true);
    assert_eq!(
        (
            control(&body, 0, 2)["emoji"]["name"].as_str(),
            control(&body, 0, 2)["style"].as_u64()
        ),
        (Some("Play"), Some(1))
    );
    let radio = &control(&body, 1, 0)["options"][6];
    assert_eq!(
        radio["label"],
        "Start radio: Daft Punk, Pharrell Williams, Nile Rodgers, Panda Bear"
    );
    let toggle = parts(&body).last().unwrap();
    assert_eq!(toggle["components"][0]["emoji"]["name"], "ToggledOff");
    card.status = Status::Playing;
    (card.song, card.has_previous) = (2, true);
    assert!(text_of(&render(&card).body).contains("-# 4:05\n"));
    assert_eq!(control(&render(&card).body, 0, 1)["disabled"], false);
}

#[test]
fn large_art_puts_the_cover_full_width_between_the_requester_and_the_title() {
    let cover = "https://cdn.example.test/music/cover.png";
    let mut card = card(
        Status::Playing,
        track(Art::Returned(cover), Source::Request(MEMBER)),
    );
    card.song = 1;
    let small = render(&card).body;
    card.art_size = ArtSize::Large;
    let large = render(&card).body;
    validate(&large, REVISION);
    assert_eq!(parts(&small)[0]["accessory"]["media"]["url"], cover);
    let top: Vec<_> = parts(&large).iter().take(4).collect();
    assert_eq!(
        top.iter()
            .map(|part| part["type"].as_u64())
            .collect::<Vec<_>>(),
        [Some(10), Some(12), Some(10), Some(14)]
    );
    assert_eq!(top[0]["content"], format!("-# `01`・<@{MEMBER}>"));
    assert_eq!(top[1]["items"], json!([{"media": {"url": cover}}]));
    assert_eq!(
        format!(
            "{}\n{}",
            top[2]["content"].as_str().unwrap(),
            top[0]["content"].as_str().unwrap()
        ),
        parts(&small)[0]["components"][0]["content"]
            .as_str()
            .unwrap()
    );
    assert_eq!(parts(&large)[3..], parts(&small)[1..]);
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
        let heading = text_of(&body).lines().next().unwrap().to_owned();
        assert_eq!(
            heading.contains("<:LoopSongEnabled:"),
            mode == LoopMode::Track,
            "{heading}"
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

#[test]
fn refused_stopped_card_replaces_the_idle_hint_with_the_notice() {
    let mut card = card(Status::Stopped, None);
    card.refused = true;
    let rendered = render(&card);
    validate(&rendered.body, REVISION);
    assert_eq!(parts(&rendered.body)[0]["content"], REFUSED);
}

#[test]
fn image_urls_are_used_exactly_as_returned() {
    let thumbnail = |art| {
        let rendered = render(&card(Status::Playing, track(art, Source::Autoplay)));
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

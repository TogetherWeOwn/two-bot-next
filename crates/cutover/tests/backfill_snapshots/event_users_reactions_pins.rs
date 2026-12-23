//! Event users and reaction users are paged by member ID, up to 100 at a time. Pins come newest
//! first, up to 50 at a time, and `before` takes the time of a pin:
//! <https://docs.discord.com/developers/resources/guild-scheduled-event#get-guild-scheduled-event-users>
//! and <https://docs.discord.com/developers/resources/message>.

use super::*;
use std::slice::from_ref;
use two_bot_cutover::backfill_metadata::{HistoricalMessage, HistoryChannel};

/// Discord's page size for pins.
const PIN_PAGE: usize = 50;
const EVENT: &str = "333333333333333333";
const EVENT_USERS: &[&str] = &["--snapshot=scheduled-users", "--event=333333333333333333"];
const PINS: &[&str] = &["--snapshot=pins", "--channel=555555555555555555"];
const EVENT_USER: &str = "SNAPSHOT_SCHEDULED_USER";
const REACTION_USER: &str = "SNAPSHOT_REACTION_USER";
const PIN: &str = "SNAPSHOT_PIN";
const AUTHOR: &str = "777777777777777777";
const FIRST_USER: u64 = 111_111_111_111_111_111;
const SECOND_USER: u64 = 222_222_222_222_222_222;

fn event_users(ids: &[String]) -> Reply {
    let user = |id| {
        json!({
            "guild_scheduled_event_id": EVENT,
            "user": {"id": id, "username": SENTINEL}, "member": {"nick": SENTINEL},
        })
    };
    page(ids.iter().map(user).collect())
}

fn reaction_users(ids: &[String]) -> Reply {
    let user = |id| json!({"id": id, "username": SENTINEL, "global_name": SENTINEL});
    page(ids.iter().map(user).collect())
}

fn pins(pins: &[(&str, &str)], has_more: bool) -> Reply {
    let pin = |(message, pinned_at): &(&str, &str)| {
        json!({
            "pinned_at": pinned_at,
            "message": {
                "id": message, "channel_id": CHANNEL, "content": SENTINEL,
                "author": {"id": AUTHOR, "username": SENTINEL},
            },
        })
    };
    let items: Vec<_> = pins.iter().map(pin).collect();
    page(json!({"items": items, "has_more": has_more}))
}

/// Message IDs from the last day, newest first.
fn recent_messages<const COUNT: usize>() -> [String; COUNT] {
    let day_ago = now() - 86_400;
    std::array::from_fn(|age| id_at(day_ago - i64::try_from(age).unwrap()))
}

/// Keep the messages as the bot does. A pin or reaction is stored only for a kept message.
async fn keep(backfill: &Backfill, messages: &[String]) {
    let channel = HistoryChannel {
        guild: GUILD.parse().unwrap(),
        channel: CHANNEL.parse().unwrap(),
    };
    let message = |id: &String| HistoricalMessage {
        id: id.parse().unwrap(),
        author: Some(AUTHOR.parse().unwrap()),
    };
    let messages: Vec<_> = messages.iter().map(message).collect();
    let kept = channel.record_page(&backfill.pool, None, &messages).await;
    kept.unwrap();
}

/// Follow the printed cursor until there is no more, as an operator does.
async fn catch_up(backfill: &Backfill, args: &[&str]) {
    let mut next = backfill.snapshot(args).await.unwrap();
    while let Some(cursor) = next {
        next = backfill.resume(args, &cursor).await.unwrap();
    }
}

fn cursors<'a>(requests: &'a [Request], key: &str) -> Vec<Option<&'a str>> {
    requests.iter().map(|request| request.query(key)).collect()
}

macro_rules! reactions_to {
    ($message:expr) => {
        &[
            "--snapshot=reaction-users",
            "--channel=555555555555555555",
            "--emoji=fixture-emoji",
            &format!("--message={}", $message),
        ]
    };
}

#[tokio::test]
async fn event_users_paginate_through_rate_limit_client_with_max_100() {
    let (first, second) = (members(FIRST_USER), members(SECOND_USER));
    let script = vec![event_users(&first), event_users(&second), event_users(&[])];
    let backfill = Backfill::start(script).await;
    catch_up(&backfill, EVENT_USERS).await;

    let requests = backfill.discord.all();
    let path = format!("/api/v10/guilds/{GUILD}/scheduled-events/{EVENT}/users");
    assert!(requests.iter().all(|request| request.path == path));
    assert_limits(&requests, PAGE);
    let ends = [&first, &second].map(|page| page.last().map(String::as_str));
    assert_eq!(cursors(&requests, "after"), [None, ends[0], ends[1]]);
    assert_eq!(
        backfill.column(EVENT_USER, "user_id").await,
        [first, second].concat()
    );
    for row in backfill.rows(EVENT_USER, "id").await {
        assert_eq!(row["scheduled_event_id"], EVENT);
    }
    backfill.finish().await;
}

#[tokio::test]
async fn a_page_with_a_user_of_another_event_is_refused() {
    let user =
        |event: &str, id: &str| json!({"guild_scheduled_event_id": event, "user": {"id": id}});
    let own = user(EVENT, "111111111111111111");
    let other = user("999999999999999999", "222222222222222222");
    let backfill = Backfill::start(vec![page(json!([own, other])), page(json!([own]))]).await;

    assert!(backfill.snapshot(EVENT_USERS).await.is_err());
    let stored = backfill.column(EVENT_USER, "user_id").await;
    assert_eq!(stored, [""; 0], "nothing from the refused page is stored");

    assert_eq!(backfill.snapshot(EVENT_USERS).await, Ok(None));
    let stored = backfill.column(EVENT_USER, "user_id").await;
    assert_eq!(stored, ["111111111111111111"]);
    backfill.finish().await;
}

#[tokio::test]
async fn reaction_users_paginate_through_rate_limit_client() {
    let [message] = recent_messages();
    let (first, second) = (members(FIRST_USER), members(SECOND_USER));
    let script = vec![
        reaction_users(&first),
        reaction_users(&second),
        reaction_users(&[]),
    ];
    let backfill = Backfill::start(script).await;
    keep(&backfill, from_ref(&message)).await;
    catch_up(&backfill, reactions_to!(message)).await;

    let requests = backfill.discord.reads();
    let path = format!("/api/v10/channels/{CHANNEL}/messages/{message}/reactions/fixture-emoji");
    assert!(requests.iter().all(|request| request.path == path));
    assert_limits(&requests, PAGE);
    let ends = [&first, &second].map(|page| page.last().map(String::as_str));
    assert_eq!(cursors(&requests, "after"), [None, ends[0], ends[1]]);
    assert_eq!(
        backfill.column(REACTION_USER, "user_id").await,
        [first, second].concat()
    );
    for row in backfill.rows(REACTION_USER, "id").await {
        let place = ["channel_id", "message_id", "target_id"].map(|key| row[key].clone());
        assert_eq!(json!(place), json!([CHANNEL, message, AUTHOR]));
    }
    backfill.finish().await;
}

#[tokio::test]
async fn pins_list_through_rate_limit_client_persists_metadata_only() {
    let messages: [String; 3] = recent_messages();
    let backfill = Backfill::start(vec![
        pins(
            &[
                (&messages[0], "2026-10-03T00:00:00Z"),
                (&messages[1], "2026-10-02T00:00:00Z"),
            ],
            true,
        ),
        pins(&[(&messages[2], "2026-10-01T00:00:00Z")], false),
    ])
    .await;
    keep(&backfill, &messages).await;
    catch_up(&backfill, PINS).await;

    let requests = backfill.discord.reads();
    let path = format!("/api/v10/channels/{CHANNEL}/messages/pins");
    assert!(requests.iter().all(|request| request.path == path));
    assert_limits(&requests, PIN_PAGE);
    let oldest_pin = Some("2026-10-02T00:00:00Z");
    assert_eq!(cursors(&requests, "before"), [None, oldest_pin]);
    let mut expected = messages.to_vec();
    expected.sort();
    assert_eq!(backfill.column(PIN, "message_id").await, expected);
    for row in backfill.rows(PIN, "id").await {
        assert_eq!(row["channel_id"], CHANNEL);
        assert_eq!(row["user_id"], AUTHOR);
    }
    backfill.finish().await;
}

#[tokio::test]
async fn pin_is_stored_only_when_its_message_was_kept() {
    let [kept, missing] = recent_messages();
    let page = pins(
        &[
            (&kept, "2026-10-02T00:00:00Z"),
            (&missing, "2026-10-01T00:00:00Z"),
        ],
        false,
    );
    let backfill = Backfill::start(vec![page]).await;
    keep(&backfill, from_ref(&kept)).await;

    assert_eq!(backfill.snapshot(PINS).await, Ok(None));
    assert_eq!(backfill.column(PIN, "message_id").await, [kept]);
    backfill.finish().await;
}

#[tokio::test]
async fn opted_out_event_and_reaction_users_fill_a_page_but_are_not_stored() {
    let [message] = recent_messages();
    let (event, reaction) = (members(FIRST_USER), members(SECOND_USER));
    let (event_opt_out, event_kept) = event.split_last().unwrap();
    let (returned, reaction_kept) = reaction.split_last().unwrap();
    let backfill = Backfill::start(vec![
        event_users(&event),
        event_users(&[]),
        reaction_users(&reaction),
        reaction_users(&[]),
    ])
    .await;
    keep(&backfill, from_ref(&message)).await;
    backfill.opt_out(event_opt_out).await;
    backfill.opt_out_and_return(returned).await;

    // Each still counts toward a full page, so the catch-up asks for the members after them.
    let next = backfill.snapshot(EVENT_USERS).await.unwrap();
    assert_eq!(next.as_ref(), Some(event_opt_out));
    assert_eq!(backfill.resume(EVENT_USERS, event_opt_out).await, Ok(None));
    let next = backfill.snapshot(reactions_to!(message)).await.unwrap();
    assert_eq!(next.as_ref(), Some(returned));
    let end = backfill.resume(reactions_to!(message), returned).await;
    assert_eq!(end, Ok(None));
    assert_eq!(backfill.discord.reads().len(), 4);

    assert_eq!(backfill.column(EVENT_USER, "user_id").await, event_kept);
    assert_eq!(
        backfill.column(REACTION_USER, "user_id").await,
        reaction_kept
    );
    backfill.finish().await;
}

#[tokio::test]
async fn persisted_rows_hold_ids_timestamps_enums_only() {
    let [message] = recent_messages();
    let user = [FIRST_USER.to_string()];
    let backfill = Backfill::start(vec![
        event_users(&user),
        reaction_users(&user),
        pins(&[(&message, "2026-10-01T00:00:00Z")], false),
    ])
    .await;
    keep(&backfill, from_ref(&message)).await;
    let reactions: &[&str] = reactions_to!(message);
    for args in [EVENT_USERS, reactions, PINS] {
        assert_eq!(backfill.snapshot(args).await, Ok(None));
    }

    let every_row = [
        ("dedup_key", "text"),
        ("event_time", "timestamp with time zone"),
        ("event_type", "text"),
        ("guild_id", "text"),
        ("id", "bigint"),
        ("received_at", "timestamp with time zone"),
        ("user_id", "text"),
    ];
    for (kind, more) in [
        (EVENT_USER, &[("scheduled_event_id", "text")][..]),
        (
            REACTION_USER,
            &[
                ("channel_id", "text"),
                ("entity_type", "integer"),
                ("message_id", "text"),
                ("target_id", "text"),
            ],
        ),
        (PIN, &[("channel_id", "text"), ("message_id", "text")]),
    ] {
        let mut expected = columns(&[&every_row, more].concat());
        expected.sort();
        assert_eq!(backfill.filled_columns(kind).await, expected, "{kind}");
    }
    assert_eq!(backfill.column(EVENT_USER, "user_id").await, user);
    assert_eq!(backfill.column(REACTION_USER, "user_id").await, user);
    assert_eq!(backfill.column(PIN, "user_id").await, [AUTHOR]);
    backfill.finish().await;
}

#[tokio::test]
async fn resume_continues_from_persisted_cursors_per_family() {
    let messages: [String; 3] = recent_messages();
    let (first, second) = (members(FIRST_USER), members(SECOND_USER));
    let last = ["333333333333333333".to_owned()];
    let mut backfill = Backfill::start(vec![
        event_users(&first),
        reaction_users(&second),
        pins(&[(&messages[1], "2026-10-02T00:00:00Z")], true),
        event_users(&second),
        reaction_users(&last),
        pins(&[(&messages[2], "2026-10-01T00:00:00Z")], false),
    ])
    .await;
    keep(&backfill, &messages).await;
    let reactions: &[&str] = reactions_to!(messages[0]);
    let families = [
        ("event_users", EVENT_USERS, first.last().unwrap().as_str()),
        ("reactions", reactions, second.last().unwrap()),
        ("pins", PINS, "2026-10-02T00:00:00Z"),
    ];
    for (family, args, end) in families {
        let cursor = backfill.snapshot(args).await.unwrap().unwrap();
        assert_eq!(cursor, end);
        backfill.checkpoint(family, &cursor).await;
    }

    backfill.restart().await;
    backfill.assert_no_zero_cursor().await;
    let cursor = backfill.cursor("event_users").await.unwrap();
    assert_eq!(cursor, families[0].2);
    let next = backfill.resume(EVENT_USERS, &cursor).await.unwrap();
    backfill.checkpoint("event_users", &next.unwrap()).await;
    assert_eq!(
        backfill.cursor("event_users").await.as_ref(),
        second.last(),
        "event users move on"
    );
    for (family, args, end) in &families[1..] {
        let cursor = backfill.cursor(family).await.unwrap();
        assert_eq!(cursor, *end, "event users must not move {family}");
        assert_eq!(backfill.resume(args, &cursor).await, Ok(None));
    }

    let requests = backfill.discord.reads();
    assert_eq!(requests.len(), 6);
    for (request, key) in requests[3..].iter().zip(["after", "after", "before"]) {
        let index = requests[..3]
            .iter()
            .position(|first| first.path == request.path);
        assert_eq!(request.query(key), Some(families[index.unwrap()].2));
    }
    assert_eq!(
        backfill.column(EVENT_USER, "user_id").await,
        [&first[..], &second].concat()
    );
    assert_eq!(
        backfill.column(REACTION_USER, "user_id").await,
        [&second[..], &last].concat()
    );
    assert_eq!(backfill.rows(PIN, "id").await.len(), 2);
    backfill.finish().await;
}

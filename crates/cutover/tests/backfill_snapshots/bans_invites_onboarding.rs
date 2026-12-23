//! Bans are paged by member ID, up to 100 at a time here. Invites and onboarding are one list
//! each: <https://docs.discord.com/developers/resources/guild>.

use super::*;
use sha2::{Digest, Sha256};
use std::slice::from_ref;
use two_bot_cutover::retention::{fulfill_user_deletion, request_user_deletion};

const BANS: &[&str] = &["--snapshot=bans"];
const INVITES: &[&str] = &["--snapshot=invites"];
const ONBOARDING: &[&str] = &["--snapshot=onboarding"];

fn bans(ids: &[String]) -> Reply {
    let ban = |id| json!({"reason": SENTINEL, "user": {"id": id, "username": SENTINEL}});
    page(ids.iter().map(ban).collect())
}

fn invite(code: &str, channel: &str, inviter: &str) -> Value {
    json!({
        "code": code, "uses": 7, "max_uses": 10, "created_at": "2026-09-01T10:00:00.000Z",
        "inviter": {"id": inviter, "username": SENTINEL},
        "channel": {"id": channel, "name": SENTINEL}, "guild": {"id": GUILD, "name": SENTINEL},
    })
}

fn onboarding(guild: &str) -> Reply {
    page(json!({
        "guild_id": guild, "enabled": true, "mode": 0,
        "default_channel_ids": [CHANNEL, "666666666666666666"],
        "prompts": [{
            "id": "777777777777777777", "title": SENTINEL, "type": 0, "single_select": true,
            "required": true, "in_onboarding": true,
            "options": [{"id": "888888888888888888", "title": SENTINEL, "description": SENTINEL}],
        }],
    }))
}

#[tokio::test]
async fn opted_out_banned_member_fills_a_page_but_is_not_stored() {
    let banned = members(111_111_111_111_111_111);
    let after = "333333333333333333".to_owned();
    let (opted_out, kept) = banned.split_last().unwrap();
    let backfill = Backfill::start(vec![
        limited_for_one_second(),
        bans(&banned),
        bans(from_ref(&after)),
    ])
    .await;
    backfill.opt_out(opted_out).await;

    // The member who opted out still counts toward a full page. Skipping them too early would
    // make the page look like the last one and lose every ban after it.
    let cursor = backfill.snapshot(BANS).await.unwrap();
    assert_eq!(cursor.as_ref(), Some(opted_out));
    let requests = backfill.discord.all();
    assert_eq!(requests.len(), 2, "a 429 asks for the same page again");
    for request in &requests {
        assert_eq!(request.path, format!("/api/v10/guilds/{GUILD}/bans"));
        assert_eq!(request.query("after"), None);
    }
    assert_limits(&requests, PAGE);
    let gap = requests[1].at.duration_since(requests[0].at);
    assert!(
        gap >= Duration::from_secs(1),
        "Retry-After was cut to {gap:?}"
    );
    assert_eq!(backfill.column("SNAPSHOT_BAN", "user_id").await, kept);

    assert_eq!(backfill.resume(BANS, opted_out).await, Ok(None));
    assert_eq!(
        backfill.column("SNAPSHOT_BAN", "user_id").await,
        [kept, &[after]].concat(),
        "everyone but the member who opted out is stored"
    );
    backfill.finish().await;
}

#[tokio::test]
async fn banned_members_with_a_deletion_request_are_not_stored() {
    let [pending, erased, kept] = [
        "111111111111111111",
        "222222222222222222",
        "333333333333333333",
    ]
    .map(str::to_owned);
    let page = [pending.clone(), erased.clone(), kept.clone()];
    let backfill = Backfill::start(vec![bans(&page)]).await;
    let pool = &backfill.pool;
    request_user_deletion(pool, GUILD, &pending).await.unwrap();
    let request = request_user_deletion(pool, GUILD, &erased).await.unwrap();
    fulfill_user_deletion(pool, &request).await.unwrap();

    assert_eq!(backfill.snapshot(BANS).await, Ok(None));
    assert_eq!(backfill.column("SNAPSHOT_BAN", "user_id").await, [kept]);
    backfill.finish().await;
}

#[tokio::test]
async fn invite_rows_hold_metadata_only() {
    let (first, second) = ("777777777777777777", "888888888888888888");
    let backfill = Backfill::start(vec![page(json!([
        invite("fixtureAbc123", CHANNEL, first),
        invite("fixtureDef456", "999999999999999999", second),
    ]))])
    .await;
    assert_eq!(backfill.snapshot(INVITES).await, Ok(None));
    let requests = backfill.discord.all();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, format!("/api/v10/guilds/{GUILD}/invites"));

    assert_eq!(
        backfill.filled_columns("SNAPSHOT_INVITE").await,
        columns(&[
            ("channel_id", "text"),
            ("dedup_key", "text"),
            ("event_time", "timestamp with time zone"),
            ("event_type", "text"),
            ("guild_id", "text"),
            ("id", "bigint"),
            ("invite_code_hash", "text"),
            ("received_at", "timestamp with time zone"),
            ("user_id", "text"),
        ]),
        "no invite code and no text"
    );
    let rows = backfill.rows("SNAPSHOT_INVITE", "user_id").await;
    let stored: Vec<_> = rows
        .iter()
        .map(|row| ["invite_code_hash", "channel_id", "user_id"].map(|key| row[key].clone()))
        .collect();
    let hash = |code: &str| hex::encode(Sha256::digest(code));
    assert_eq!(
        json!(stored),
        json!([
            [hash("fixtureAbc123"), CHANNEL, first],
            [hash("fixtureDef456"), "999999999999999999", second],
        ])
    );
    assert!(
        !json!(rows).to_string().contains("fixture"),
        "a code works for whoever reads it"
    );
    backfill.finish().await;
}

#[tokio::test]
async fn onboarding_rows_hold_ids_enums_metadata_only() {
    let backfill = Backfill::start(vec![onboarding("999999999999999999"), onboarding(GUILD)]).await;
    assert!(backfill.snapshot(ONBOARDING).await.is_err());
    assert_eq!(
        backfill.rows("SNAPSHOT_ONBOARDING", "id").await,
        Vec::<Value>::new(),
        "another server's onboarding is refused"
    );

    assert_eq!(backfill.snapshot(ONBOARDING).await, Ok(None));
    for request in backfill.discord.all() {
        assert_eq!(request.path, format!("/api/v10/guilds/{GUILD}/onboarding"));
    }
    assert_eq!(
        backfill.filled_columns("SNAPSHOT_ONBOARDING").await,
        columns(&[
            ("channel_id", "text"),
            ("dedup_key", "text"),
            ("event_time", "timestamp with time zone"),
            ("event_type", "text"),
            ("guild_id", "text"),
            ("id", "bigint"),
            ("received_at", "timestamp with time zone"),
        ]),
        "no title, description or answer text"
    );
    assert_eq!(
        backfill.column("SNAPSHOT_ONBOARDING", "channel_id").await,
        [CHANNEL, "666666666666666666"]
    );
    backfill.finish().await;
}

#[tokio::test]
async fn bans_invites_onboarding_resume_continues_from_persisted_cursors() {
    let first = members(111_111_111_111_111_111);
    let last = "333333333333333333".to_owned();
    let mut backfill = Backfill::start(vec![
        bans(&first),
        bans(from_ref(&last)),
        bans(&first),
        bans(&first),
    ])
    .await;
    let midnight = now() / 86_400 * 86_400;
    backfill.set_clock(midnight - 1).await;
    let cursor = backfill.snapshot(BANS).await.unwrap().unwrap();
    backfill.checkpoint("bans", &cursor).await;
    backfill.checkpoint("invites", "abc123").await;
    backfill.checkpoint("onboarding", "observed").await;

    backfill.restart().await;
    let resumed = backfill.cursor("bans").await.unwrap();
    assert_eq!(resumed, first[PAGE - 1], "bans never start from zero again");
    for (family, cursor) in [("invites", "abc123"), ("onboarding", "observed")] {
        assert_eq!(backfill.cursor(family).await.as_deref(), Some(cursor));
    }
    backfill.assert_no_zero_cursor().await;
    assert_eq!(backfill.resume(BANS, &resumed).await, Ok(None));
    let everyone = [&first[..], &[last]].concat();
    assert_eq!(backfill.column("SNAPSHOT_BAN", "user_id").await, everyone);

    // Reading a page again on the same UTC day stores nobody twice.
    backfill.snapshot(BANS).await.unwrap();
    assert_eq!(backfill.column("SNAPSHOT_BAN", "user_id").await, everyone);

    // Midnight UTC passes before the next read. A new day may store a member again, but only once.
    backfill.set_clock(midnight).await;
    backfill.snapshot(BANS).await.unwrap();
    let mut stored: Vec<(String, i64)> = sqlx::query_as(
        "SELECT user_id, extract(epoch FROM event_time)::bigint / 86400
         FROM event_store WHERE event_type = 'SNAPSHOT_BAN' ORDER BY 1, 2",
    )
    .fetch_all(&backfill.pool)
    .await
    .unwrap();
    let rows = stored.len();
    stored.dedup();
    assert_eq!(stored.len(), rows, "a member is stored twice in one day");
    stored.dedup_by(|next, kept| next.0 == kept.0);
    let day_before = midnight / 86_400 - 1;
    let expected: Vec<_> = everyone.into_iter().map(|id| (id, day_before)).collect();
    assert_eq!(stored, expected, "the rows from before midnight stay");
    let requests = backfill.discord.all();
    let after: Vec<_> = requests
        .iter()
        .map(|request| request.query("after"))
        .collect();
    assert_eq!(after, [None, Some(resumed.as_str()), None, None]);

    // The other two are one list each. A cursor is refused before any request.
    for list in [INVITES, ONBOARDING] {
        assert!(backfill.resume(list, &resumed).await.is_err());
    }
    assert_eq!(backfill.discord.all().len(), 4);
    backfill.finish().await;
}

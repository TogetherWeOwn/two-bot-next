use super::*;
use serde_json::{json, Value};
use twilight_gateway::Event;
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 100;
const AFK: u64 = 999;
const EXCLUDED_ACTOR: u64 = 77_000;

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap()
}

async fn person(pool: &PgPool, id: u64, bot: bool, left: bool, rank: Option<&str>) {
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, is_bot, left_at)
         VALUES ($1, $2, $3, CASE WHEN $4 THEN now() END)",
    )
    .bind(GUILD.to_string())
    .bind(id.to_string())
    .bind(bot)
    .bind(left)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO member_ranks VALUES ($1, $2, $3, 'now')")
        .bind(GUILD.to_string())
        .bind(id.to_string())
        .bind(rank)
        .execute(pool)
        .await
        .unwrap();
}

/// `members` sit in `room` together for `minutes` at the same time on three dates.
async fn together(pool: &PgPool, room: u64, minutes: i32, members: &[u64]) {
    sqlx::query(
        "WITH visit AS (
           SELECT m, date_trunc('day', now()) - make_interval(days => d) + interval '18 hours' AS at
           FROM unnest($2::text[]) m, generate_series(2, 4) d
         ), boundary AS (
           SELECT m, 'voice_session_start' AS kind, at, NULL AS metadata FROM visit
           UNION ALL
           SELECT m, 'voice_session_end', at + make_interval(mins => $4), json_build_object(
             'startKnown', true, 'startedAt', to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
             'durationSeconds', $4 * 60)::text FROM visit
         )
         INSERT INTO events (guild_id, member_id, event_type, occurred_at, source, metadata, idempotency_key)
         SELECT $1, m, kind, at, 'channel:' || $3, metadata, concat_ws(':', $1, m, kind, at) FROM boundary",
    )
    .bind(GUILD.to_string())
    .bind(members.iter().map(u64::to_string).collect::<Vec<_>>())
    .bind(room.to_string())
    .bind(minutes)
    .execute(pool)
    .await
    .unwrap();
}

fn discord(afk_room: Option<u64>) -> Discord {
    Discord {
        afk: if afk_room.is_some() {
            Afk::Excluded
        } else {
            Afk::None
        },
        afk_room,
        ..Discord::unverified(None)
    }
}

async fn run(pool: &PgPool, discord: Discord) -> Report {
    let excluded = HashSet::from([EXCLUDED_ACTOR]);
    count(pool, GUILD, &excluded, discord, None).await.unwrap()
}

/// Each person here has 90 shared minutes on three dates, but only with someone who must
/// not count. Returns how many of them, and of the others, are still candidates.
async fn excluded_company(pool: &PgPool) -> usize {
    let guild = GUILD.to_string();
    let mut candidates = 0;
    let tables = [
        "INSERT INTO member_exclusions VALUES ($1, $2, 'raid', 'now')",
        "INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)",
        "INSERT INTO leaderboard_hides (guild_id, member_id, source) VALUES ($1, $2, 'discord')",
        "INSERT INTO leaderboard_hides (guild_id, member_id, source) VALUES ($1, $2, 'web')",
        "INSERT INTO leaderboard_hides (guild_id, member_id, source) VALUES ($1, $2, 'support')",
        "INSERT INTO member_beacon_opt_outs (guild_id, member_id) VALUES ($1, $2)",
        "INSERT INTO retention_deletion_requests (request_id, guild_id, user_id) VALUES ('a', $1, $2)",
        // Erased since, so what is left from before does not count. They may start again.
        "INSERT INTO retention_deletion_requests
           (request_id, guild_id, user_id, status, completed_at, receipt_id, deadline_state)
           VALUES ('b', $1, $2, 'completed', now(), 'r', 'met')",
    ];
    for (at, sql) in (0..).zip(tables) {
        let (alone, with) = (60_000 + at, 61_000 + at);
        person(pool, alone, false, false, None).await;
        person(pool, with, false, false, None).await;
        sqlx::query(sql)
            .bind(&guild)
            .bind(with.to_string())
            .execute(pool)
            .await
            .unwrap();
        together(pool, 6_000 + at, 90, &[alone, with]).await;
        candidates += 1;
    }
    candidates += 1; // The erased one.
    person(pool, 62_000, false, false, None).await;
    person(pool, 62_001, true, false, None).await;
    together(pool, 6_100, 90, &[62_000, 62_001]).await;
    person(pool, 62_002, false, false, None).await;
    person(pool, EXCLUDED_ACTOR, false, false, None).await;
    together(pool, 6_101, 90, &[62_002, EXCLUDED_ACTOR]).await;
    person(pool, 62_003, false, false, None).await;
    person(pool, 62_004, false, false, None).await;
    together(pool, AFK, 90, &[62_003, 62_004]).await;
    candidates + 4
}

#[tokio::test]
async fn the_count_leaves_out_everyone_who_must_not_count_on_both_sides() {
    let db = database().await;
    let pool = db.pool();
    let others = excluded_company(pool).await;
    for id in 1..=6 {
        person(pool, id, false, false, None).await;
    }
    together(pool, 1, 45, &[1, 2, 3, 4, 5, 6]).await;
    for id in 11..=20 {
        person(pool, id, false, false, Some("member")).await;
    }
    // Five Members qualify. The other five were made Members by hand and stay so.
    together(pool, 2, 70, &[11, 12, 13, 14, 15]).await;
    // Someone who has left is still company, but is not counted.
    for id in 21..=25 {
        person(pool, id, false, false, Some("prospect")).await;
        person(pool, id + 100, false, true, None).await;
        together(pool, id, 70, &[id, id + 100]).await;
    }
    let roles_read = two_bot_core::now_iso();
    sqlx::query("INSERT INTO rank_snapshots VALUES ($1, 'member', 1, 1, $2)")
        .bind(GUILD.to_string())
        .bind(&roles_read)
        .execute(pool)
        .await
        .unwrap();

    let report = run(pool, discord(Some(AFK))).await;
    let row = |minutes: i64, others_reached: usize| {
        json!({"minutes": minutes, "reached": 5 + others_reached, "not_reached": 16 + others - others_reached,
            "by_role": {"reached_and_member": 5, "reached_not_member": others_reached,
                "member_not_reached": 5, "neither": 11 + others - others_reached}})
    };
    let shown = serde_json::to_value(&report).unwrap();
    assert_eq!(shown["status"], "ready");
    assert_eq!(
        shown["thresholds"],
        json!([row(10, 11), row(30, 11), row(60, 5)])
    );
    // `capture` holds the only boundary figures. A second set could be subtracted from it.
    let mut fields: Vec<_> = shown.as_object().unwrap().keys().collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "afk",
            "as_of_ms",
            "capture",
            "clean_days",
            "readiness",
            "roles_fresh",
            "rule_dates",
            "rule_minutes",
            "status",
            "thresholds"
        ]
    );
    assert_eq!(shown["clean_days"], Value::Null);
    // Without the AFK room two more reach it, and that figure would describe them.
    let unknown = run(pool, Discord::unverified(None)).await;
    assert_eq!(
        (unknown.status, unknown.thresholds),
        (Status::AfkUnverified, None)
    );

    // An old role snapshot says nothing about who is a Member now.
    sqlx::query("UPDATE rank_snapshots SET snapshot_at = '2026-01-01T00:00:00.000Z'")
        .execute(pool)
        .await
        .unwrap();
    let stale = run(pool, discord(Some(AFK))).await;
    assert!(!stale.roles_fresh);
    assert!(stale
        .thresholds
        .unwrap()
        .iter()
        .all(|t| t.by_role.is_none()));

    sqlx::query(
        "INSERT INTO guild_analytics_settings (guild_id, voice_enabled) VALUES ($1, false)",
    )
    .bind(GUILD.to_string())
    .execute(pool)
    .await
    .unwrap();
    let off = run(pool, discord(Some(AFK))).await;
    assert_eq!((off.status, off.thresholds), (Status::Withheld, None));
}

#[tokio::test]
async fn withheld_and_failed_passes_still_forget_old_receipts() {
    let db = database().await;
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO guild_analytics_settings (guild_id, voice_enabled) VALUES ($1, false)",
    )
    .bind(GUILD.to_string())
    .execute(pool)
    .await
    .unwrap();
    for fails in [false, true] {
        let receipts = voice_receipts::VoiceReceipts::new(GUILD);
        let leave = json!({"op":0,"s":1,"t":"VOICE_STATE_UPDATE","d":{
            "guild_id":GUILD.to_string(),"user_id":"5","channel_id":null,"session_id":"s",
            "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_video":false,
            "suppress":false}})
        .to_string();
        let leave = twilight_gateway::parse(leave, twilight_gateway::EventTypeFlags::all());
        receipts.observe(
            &Event::from(leave.unwrap().unwrap()),
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(receipts.held(), 1);
        if fails {
            pool.close().await;
        }
        let nobody = HashSet::new();
        let pass = count(pool, GUILD, &nobody, discord(None), Some(&receipts)).await;
        assert_eq!(pass.is_err(), fails);
        assert_eq!(receipts.held(), 0);
    }
}

fn guild(bot_role: Value, member_managed: bool, afk: Value) -> SharedCache {
    let mut guild: Value =
        serde_json::from_str(include_str!("../tests/fixtures/voice_guild.json")).unwrap();
    let mut role = |id: &str, position: i64, permissions: u64, managed: bool| {
        let mut role = guild["roles"][0].clone();
        role["id"] = json!(id);
        role["position"] = json!(position);
        role["permissions"] = json!(permissions.to_string());
        role["managed"] = json!(managed);
        guild["roles"].as_array_mut().unwrap().push(role);
    };
    role("501", 5, 0, member_managed);
    role("502", 4, 1 << 28, false);
    role("503", 6, 1 << 28, false);
    role("504", 6, 1 << 3, false);
    role("505", 6, 0, false);
    guild["members"][0]["roles"] = bot_role;
    guild["afk_channel_id"] = afk;
    let cache = SharedCache::default();
    let ready = json!({"v":10,"user":{"id":"999","username":"b","discriminator":"0","bot":true,
        "mfa_enabled":false,"email":null,"verified":true,"avatar":null},"guilds":[],
        "session_id":"s","resume_gateway_url":"wss://x","shard":[0,1],"application":{"id":"999","flags":0}});
    for (kind, data) in [("READY", ready), ("GUILD_CREATE", guild)] {
        let packet = json!({"op":0,"s":1,"t":kind,"d":data}).to_string();
        let event = twilight_gateway::parse(packet, twilight_gateway::EventTypeFlags::all());
        cache.update(&Event::from(event.unwrap().unwrap()));
    }
    cache
}

#[test]
fn readiness_compares_the_bots_highest_role_with_member() {
    for (held, managed, role, above, manage) in [
        (json!(["503"]), false, MemberRole::Ok, true, true),
        (json!(["502"]), false, MemberRole::Ok, false, true),
        // High enough through one role, allowed through another.
        (json!(["502", "505"]), false, MemberRole::Ok, true, true),
        (json!(["505"]), false, MemberRole::Ok, true, false),
        (json!(["504"]), false, MemberRole::Ok, true, true),
        (json!([]), false, MemberRole::Ok, false, false),
        (json!(["503"]), true, MemberRole::Managed, true, true),
    ] {
        let cache = guild(held.clone(), managed, json!("200"));
        let read = Discord::read(&cache, GUILD, Some(501));
        assert_eq!((read.afk, read.afk_room), (Afk::Excluded, Some(200)));
        assert_eq!(
            read.readiness,
            Readiness {
                member_role: role,
                bot_above_member: Some(above),
                manage_roles: Some(manage),
            },
            "{held} {managed}"
        );
    }
    let cache = guild(json!(["503"]), false, Value::Null);
    let read = Discord::read(&cache, GUILD, Some(404));
    assert_eq!(read.afk, Afk::None);
    assert_eq!(read.readiness.member_role, MemberRole::Missing);
    assert_eq!(read.readiness.bot_above_member, None);
    // No guild snapshot: nothing is claimed.
    let read = Discord::read(&SharedCache::default(), GUILD, Some(501));
    assert_eq!(read, Discord::unverified(Some(501)));
}

#[test]
fn only_the_exact_switch_in_the_home_guild_turns_it_on() {
    assert!(allowed(LIVE_GUILD_ID, Some("1")));
    for switch in [None, Some(""), Some("0"), Some("true"), Some("1 ")] {
        assert!(!allowed(LIVE_GUILD_ID, switch), "{switch:?}");
    }
    assert!(!allowed("100", Some("1")));
    // Off here, so there is no job, no tally and no field on the summary.
    assert_eq!(latest(), None);
    assert!(voice_receipts::of(LIVE_GUILD_ID).is_none());
    let config = Config {
        discord_token: Some(two_bot_core::Secret::new("t".to_owned())),
        database_url: Some(two_bot_core::Secret::new(
            "postgres://localhost/x".to_owned(),
        )),
        listen_addr: String::new(),
        guild_id: LIVE_GUILD_ID.parse().ok(),
    };
    assert!(register(&config, Arc::default()).is_none());
}

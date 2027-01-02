#![cfg(feature = "db")]

//! Database proof restricted to the named disposable agent-testdb service.
//! Create an empty two_bot_test_local bootstrap as described in CONTRIBUTING.md,
//! then run the tests:
//! TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_local \
//! python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db --test leveling_store
//! No DATABASE_URL or inherited application credentials are consulted.
//!
//! Ports the runtime half of legacy `test/unit.leveling.test.ts` against the
//! sqlx store in `leveling_store` (message cooldown, voice minutes +
//! cooldown, tie-breaks, ceiling behaviour, reward replacement, rank text).

use time::OffsetDateTime;
use two_bot_core::leveling::{
    leaderboard_reply, rank_reply, total_xp_for_level, LevelRoleReward, VoiceSeedingRank, XpSource,
    MAX_STORED_XP,
};
use two_bot_core::leveling_store as store;
use two_bot_core::voice_seeding_store::{
    leaderboard_opted_out, replace_web_hides, set_leaderboard_opt_out, set_support_coverage,
    support_coverage, HideSource, WebHides,
};
use two_bot_testsupport::TestDatabase;

const MIGRATION: &str = include_str!("../../cutover/migrations/0002_leveling.sql");
const GUILD: &str = "1545644954272137297";
const CONFIRMED: Option<&str> = Some(two_bot_testsupport::KNOWN_LIST);
const A: &str = "100000000000000001";
const B: &str = "100000000000000002";

fn at(seconds: i64) -> String {
    two_bot_core::format_iso_millis(1_786_771_200_000 + seconds * 1000)
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("explicit DB test requires TWO_TEST_DATABASE_URL (test bootstrap only)");
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated test database");
    for _ in 0..2 {
        sqlx::raw_sql(MIGRATION)
            .execute(fixture.pool())
            .await
            .expect("migration re-runs cleanly");
    }
    sqlx::query(two_bot_testsupport::KNOWN_HIDES)
        .bind(GUILD)
        .execute(fixture.pool())
        .await
        .expect("known website hides");
    fixture
}

#[tokio::test]
async fn message_awards_enforce_durable_minute_cooldown(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let channel = "200000000000000001";
    let first = store::award_message(&pool, GUILD, A, &at(0), Some(channel), None, false).await?;
    let blocked =
        store::award_message(&pool, GUILD, A, &at(59), Some(channel), None, false).await?;
    let second = store::award_message(&pool, GUILD, A, &at(60), Some(channel), None, false).await?;
    assert_eq!(first.awarded, 15);
    assert_eq!(blocked.awarded, 0);
    assert_eq!(second.awarded, 15);
    assert_eq!(store::profile(&pool, GUILD, A).await?.message_xp, 30);
    let awards: Vec<(String, i32)> =
        sqlx::query_as("SELECT source, xp FROM xp_awards WHERE guild_id = $1 ORDER BY id")
            .bind(GUILD)
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        awards,
        vec![("message".to_owned(), 15), ("message".to_owned(), 15),]
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}

/// Discord sends a message again when the bot stopped before its checkpoint.
#[tokio::test]
async fn a_message_that_comes_back_says_which_level_it_reached(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let channel = Some("200000000000000001");
    let seeded = store::award(&pool, GUILD, A, XpSource::Voice, 90, &at(-600), None).await?;
    assert_eq!(seeded.total_xp, 90);
    let first = store::award_message(&pool, GUILD, A, &at(0), channel, None, false).await?;
    assert!(first.leveled_up);
    // A seasonal loss is an `xp_awards` row too, and leaves the lifetime XP alone.
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at, decision)
         VALUES ($1, $2, 'decay', 40, $3::text::timestamptz, 'seasonal_decay')",
    )
    .bind(GUILD)
    .bind(A)
    .bind(at(90))
    .execute(&pool)
    .await?;
    let later = store::award_message(&pool, GUILD, A, &at(120), channel, None, false).await?;
    assert_eq!((later.total_xp, later.leveled_up), (120, false));

    let replay = store::award_message(&pool, GUILD, A, &at(0), channel, None, false).await?;
    assert_eq!((replay.awarded, replay.total_xp), (0, 120));
    assert_eq!((replay.previous_level, replay.level), (0, 1));
    assert!(replay.leveled_up);

    // Neither of these is the message that reached level 1.
    let replay_later =
        store::award_message(&pool, GUILD, A, &at(120), channel, None, false).await?;
    assert!(!replay_later.leveled_up);
    let elsewhere = Some("200000000000000002");
    let another = store::award_message(&pool, GUILD, A, &at(0), elsewhere, None, false).await?;
    assert!(!another.leveled_up);

    assert_eq!(store::profile(&pool, GUILD, A).await?.xp, 120);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn voice_awards_use_completed_minutes_and_voice_cooldown(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let channel = "300000000000000001";
    let first = store::award_voice(&pool, GUILD, A, 125, &at(0), Some(channel)).await?;
    let blocked = store::award_voice(&pool, GUILD, A, 600, &at(30), Some(channel)).await?;
    let second = store::award_voice(&pool, GUILD, A, 60, &at(60), Some(channel)).await?;
    assert_eq!(first.awarded, 10);
    assert_eq!(blocked.awarded, 0);
    assert_eq!(second.awarded, 5);
    assert_eq!(store::profile(&pool, GUILD, A).await?.voice_xp, 15);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn profile_and_leaderboard_break_xp_ties_by_member_id(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    for member in [B, A] {
        sqlx::query(
            "INSERT INTO member_levels
               (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at)
             VALUES ($1, $2, 100, 100, 0, 0, $3::text::timestamptz)",
        )
        .bind(GUILD)
        .bind(member)
        .bind(at(0))
        .execute(&pool)
        .await?;
    }
    let board = store::leaderboard(&pool, GUILD, 10).await?;
    assert_eq!(
        board
            .iter()
            .map(|e| (e.member_id.clone(), e.rank))
            .collect::<Vec<_>>(),
        vec![(A.to_owned(), 1), (B.to_owned(), 2)]
    );
    assert_eq!(store::profile(&pool, GUILD, A).await?.rank, Some(1));
    assert_eq!(store::profile(&pool, GUILD, B).await?.rank, Some(2));
    let reply = leaderboard_reply(&board);
    assert!(reply.suppress_mentions);
    assert_eq!(
        reply.content,
        "**TWO XP Leaderboard**\n**1.** <@100000000000000001> · level **1** · 100 XP\n**2.** <@100000000000000002> · level **1** · 100 XP"
    );
    assert_eq!(store::leaderboard(&pool, GUILD, 0).await?.len(), 1);
    assert_eq!(store::leaderboard(&pool, GUILD, 100).await?.len(), 2);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn profile_without_xp_row_is_unranked_on_empty_and_populated_boards(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let now = two_bot_core::parse_iso_millis(&at(0)).expect("fixture time");
    for member_count in [0, 1] {
        if member_count == 1 {
            store::award_message(&pool, GUILD, B, &at(0), None, None, false).await?;
            store::award_message(&pool, "other-guild", A, &at(0), None, None, false).await?;
        }
        let profile = store::profile(&pool, GUILD, A).await?;
        assert_eq!(profile.rank, None);
        assert_eq!(profile.member_count, member_count);
        assert_eq!(
            store::visible_rank(&pool, GUILD, A, A, now, CONFIRMED).await?,
            Some((0, None, member_count, VoiceSeedingRank::default()))
        );
        assert_eq!(
            (
                profile.xp,
                profile.level,
                profile.message_xp,
                profile.voice_xp,
                profile.imported_xp
            ),
            (0, 0, 0, 0, 0)
        );
        assert_eq!(profile.next_level_xp, 100);
        assert_eq!(
            rank_reply(&profile, "New Member").content,
            "**New Member**\nLevel **0** · Rank **Unranked** (no XP recorded)\nXP **0** · 0/100 this level · **100** to level 1"
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM member_levels WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(GUILD)
        .bind(A)
        .fetch_one(&pool)
        .await?;
        assert_eq!(rows, 0, "profile read must not create an XP row");
    }
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn profile_with_stored_zero_xp_keeps_numeric_rank_and_tie_order(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool();
    let higher = "100000000000000003";
    let awarded = store::award_message(pool, GUILD, higher, &at(0), None, None, false).await?;
    for member in [B, A] {
        sqlx::query(
            "INSERT INTO member_levels (guild_id, member_id, xp, updated_at)
             VALUES ($1, $2, 0, $3::text::timestamptz)",
        )
        .bind(GUILD)
        .bind(member)
        .bind(at(0))
        .execute(pool)
        .await?;
    }
    for (member, rank) in [(A, 2), (B, 3)] {
        let profile = store::profile(pool, GUILD, member).await?;
        assert_eq!(
            (profile.xp, profile.level, profile.rank),
            (0, 0, Some(rank))
        );
        assert_eq!(profile.member_count, 3);
        assert!(rank_reply(&profile, "Zero XP")
            .content
            .contains(&format!("Rank **#{rank}** of **3**")));
    }
    let board = store::leaderboard(pool, GUILD, 10).await?;
    assert_eq!(
        board
            .iter()
            .map(|e| (e.member_id.as_str(), e.rank))
            .collect::<Vec<_>>(),
        vec![(higher, 1), (A, 2), (B, 3)]
    );
    let now = two_bot_core::parse_iso_millis("2026-12-01T00:00:00.000Z").expect("fixture time");
    sqlx::query(
        "INSERT INTO member_voice_seeding_stats
           (guild_id, member_id, rooms_sparked_lifetime, current_streak_days,
            best_streak_days, last_qualified_day)
         VALUES ($1, $2, 3, 2, 2, '2026-11-30'), ($1, $3, 3, 2, 2, '2026-11-30')",
    )
    .bind(GUILD)
    .bind(A)
    .bind(B)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO member_badges (guild_id, member_id, badge_key, source_window)
         VALUES ($1, $2, 'founding_regular', '2026-Q4'), ($1, $3, 'founding_regular', '2026-Q4')",
    )
    .bind(GUILD)
    .bind(A)
    .bind(B)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(A)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO member_exclusions (guild_id, member_id, reason, updated_at)
         VALUES ($1, $2, 'raid', now()::text)",
    )
    .bind(GUILD)
    .bind(B)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO leaderboard_hides (guild_id, member_id)
         VALUES ($1, $2), ('other-guild', $3)",
    )
    .bind(GUILD)
    .bind(higher)
    .bind(A)
    .execute(pool)
    .await?;

    // A's stored XP predates their opt-out: B neither sees nor counts it, and
    // `higher` is hidden in Discord. Each still privately reads their own rank,
    // counting themselves.
    assert_eq!(
        store::visible_rank(pool, GUILD, B, B, now, CONFIRMED).await?,
        Some((0, Some(1), 1, VoiceSeedingRank::default()))
    );
    assert_eq!(
        store::visible_rank(pool, GUILD, A, A, now, CONFIRMED).await?,
        Some((0, Some(1), 2, VoiceSeedingRank::default()))
    );
    assert_eq!(
        store::visible_rank(pool, GUILD, higher, higher, now, CONFIRMED).await?,
        Some((awarded.total_xp, Some(1), 2, VoiceSeedingRank::default()))
    );
    for hidden in [A, higher] {
        assert_eq!(
            store::visible_rank(pool, GUILD, B, hidden, now, CONFIRMED).await?,
            None
        );
    }

    sqlx::query("DELETE FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2")
        .bind(GUILD)
        .bind(A)
        .execute(pool)
        .await?;
    let progress = VoiceSeedingRank {
        rooms_sparked: 3,
        streak_days: 2,
        founding_regular: true,
    };
    assert_eq!(
        store::visible_rank(pool, GUILD, A, A, now, CONFIRMED).await?,
        Some((0, Some(1), 2, progress))
    );
    sqlx::query("DELETE FROM leaderboard_hides WHERE guild_id = $1 AND member_id = $2")
        .bind(GUILD)
        .bind(higher)
        .execute(pool)
        .await?;
    assert_eq!(
        store::visible_rank(pool, GUILD, higher, higher, now, CONFIRMED).await?,
        Some((awarded.total_xp, Some(1), 3, VoiceSeedingRank::default()))
    );
    assert_eq!(
        store::visible_rank(pool, GUILD, B, B, now, CONFIRMED).await?,
        Some((0, Some(3), 3, VoiceSeedingRank::default()))
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}

/// What everyone sees: the seasonal rows, another member's rank and count, and
/// whether the target's XP can be looked up.
async fn board_seen_by_others(
    pool: &sqlx::PgPool,
    now: i64,
) -> Result<(Vec<String>, Option<(Option<u64>, u64)>, Option<u64>), two_bot_core::LevelingStoreError>
{
    let board = store::seasonal_leaderboard(pool, GUILD, "2026-Q4", 10, CONFIRMED).await?;
    let other = store::visible_rank(pool, GUILD, B, B, now, CONFIRMED).await?;
    let target = store::visible_rank(pool, GUILD, B, A, now, CONFIRMED).await?;
    Ok((
        board.into_iter().map(|entry| entry.member_id).collect(),
        other.map(|(_, rank, count, _)| (rank, count)),
        target.map(|(xp, ..)| xp),
    ))
}

#[tokio::test]
async fn each_hide_removes_a_member_from_xp_rows_counts_and_lookups_until_all_clear(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool();
    for (member, xp) in [(A, 900), (B, 400)] {
        sqlx::query(
            "INSERT INTO member_levels (guild_id, member_id, xp, imported_xp, updated_at)
             VALUES ($1, $2, $3, $3, now())",
        )
        .bind(GUILD)
        .bind(member)
        .bind(xp)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO member_season_xp (guild_id, member_id, season_id, seasonal_xp, updated_at)
             VALUES ($1, $2, '2026-Q4', $3, now())",
        )
        .bind(GUILD)
        .bind(member)
        .bind(xp)
        .execute(pool)
        .await?;
    }
    let now = two_bot_core::parse_iso_millis("2026-12-01T00:00:00.000Z").expect("fixture time");
    let (guild, member) = (GUILD.parse().unwrap(), A.parse().unwrap());
    let shown = (
        vec![A.to_owned(), B.to_owned()],
        Some((Some(2), 2)),
        Some(900),
    );
    let hidden = (vec![B.to_owned()], Some((Some(1), 1)), None);
    assert_eq!(board_seen_by_others(pool, now).await?, shown);

    let set = async |hide: &str, on: bool| -> Result<(), sqlx::Error> {
        let source = match hide {
            "discord" => HideSource::Discord,
            "web" => HideSource::Web,
            "support" => HideSource::Support,
            _ => {
                let statement = if on {
                    "INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)"
                } else {
                    "DELETE FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2"
                };
                sqlx::query(statement)
                    .bind(GUILD)
                    .bind(A)
                    .execute(pool)
                    .await?;
                return Ok(());
            }
        };
        set_leaderboard_opt_out(pool, guild, member, source, on).await?;
        Ok(())
    };
    // Whichever hides hold, alone or together, the member privately reads
    // their own XP and the rank they would have, counting themselves.
    let own = async || {
        store::visible_rank(pool, GUILD, A, A, now, CONFIRMED)
            .await
            .map(|own| own.map(|(xp, rank, count, _)| (xp, rank, count)))
    };
    let mine = Some((900, Some(1), 2));
    assert_eq!(own().await?, mine, "shown");
    let hides = ["discord", "web", "support", "analytics"];
    for first in hides {
        for second in hides {
            set(first, true).await?;
            assert_eq!(board_seen_by_others(pool, now).await?, hidden, "{first}");
            assert_eq!(own().await?, mine, "{first}");
            if second != first {
                set(second, true).await?;
                assert_eq!(
                    board_seen_by_others(pool, now).await?,
                    hidden,
                    "{first} and {second}"
                );
                assert_eq!(own().await?, mine, "{first} and {second}");
                set(first, false).await?;
                assert_eq!(
                    board_seen_by_others(pool, now).await?,
                    hidden,
                    "{second} must outlive {first}"
                );
            }
            assert_eq!(own().await?, mine, "{second}");
            set(second, false).await?;
            assert_eq!(board_seen_by_others(pool, now).await?, shown, "{second}");
        }
    }
    for hide in hides {
        set(hide, true).await?;
    }
    assert_eq!(board_seen_by_others(pool, now).await?, hidden, "all four");
    assert_eq!(own().await?, mine, "all four");
    for hide in hides {
        set(hide, false).await?;
    }
    assert_eq!(board_seen_by_others(pool, now).await?, shown, "none");
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn boards_need_the_confirmed_website_list_and_confirmed_support_coverage(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool();
    let guild = GUILD.parse().unwrap();
    let member = A.parse().unwrap();
    let clock = OffsetDateTime::now_utc().unix_timestamp() * 1000;
    let hidden = async || leaderboard_opted_out(pool, guild, member, HideSource::Web).await;
    let withheld = async |list: Option<i64>| {
        let list = list.map(two_bot_core::format_iso_millis);
        let list = list.as_deref();
        let answers = [
            store::seasonal_leaderboard(pool, GUILD, "2026-Q4", 10, list)
                .await
                .err(),
            store::seasonal_sparks(pool, GUILD, "2026-Q4", 10, list)
                .await
                .err(),
            store::visible_rank(pool, GUILD, B, A, clock, list)
                .await
                .err(),
            // A member's own rank waits for both checks too.
            store::visible_rank(pool, GUILD, A, A, clock, list)
                .await
                .err(),
        ];
        let unknown = answers
            .iter()
            .filter(|error| {
                matches!(
                    error,
                    Some(two_bot_core::LevelingStoreError::VisibilityUnknown)
                )
            })
            .count();
        let answered = answers.iter().filter(|error| error.is_none()).count();
        assert!(unknown == 4 || answered == 4, "{answers:?}");
        unknown == 4
    };
    sqlx::raw_sql("UPDATE web_contract_meta SET web_hides_synced_at = NULL")
        .execute(pool)
        .await?;
    assert!(withheld(None).await, "never synced");

    let list = [A.to_owned(), A.to_owned()];
    assert_eq!(
        replace_web_hides(pool, guild, clock + 120_000, &list).await?,
        WebHides::Refused,
        "a list from the future would block every correct one"
    );
    assert_eq!(
        replace_web_hides(pool, guild, clock - 5_000, &list).await?,
        WebHides::Applied
    );
    assert!(hidden().await? && !withheld(Some(clock - 5_000)).await);
    assert!(withheld(None).await, "the website did not confirm the list");
    assert!(
        withheld(Some(clock - 6_000)).await,
        "it confirmed another list"
    );
    for late in [clock - 5_000, clock - 9_000] {
        assert_eq!(
            replace_web_hides(pool, guild, late, &[]).await?,
            WebHides::Superseded,
            "a repeated or older list is skipped, never applied"
        );
    }
    assert!(
        hidden().await? && !withheld(Some(clock - 5_000)).await,
        "neither changed anything"
    );
    assert_eq!(
        replace_web_hides(pool, guild, clock - 1_000, &[]).await?,
        WebHides::Applied
    );
    assert!(!hidden().await?);

    set_leaderboard_opt_out(pool, guild, member, HideSource::Web, true).await?;
    assert_eq!(
        replace_web_hides(pool, guild, clock - 500, &[]).await?,
        WebHides::Applied
    );
    assert!(hidden().await?, "a hide saved after the read survives it");

    assert!(set_support_coverage(pool, guild, false).await?);
    assert_eq!(support_coverage(pool, guild).await?, (0, false));
    assert!(
        withheld(Some(clock - 500)).await,
        "no support hides on record proves nothing"
    );
    assert!(set_support_coverage(pool, guild, true).await?);
    assert!(!withheld(Some(clock - 500)).await);
    assert!(hidden().await?, "coverage changes no hide");

    sqlx::raw_sql("UPDATE web_contract_meta SET guild_id = '2'")
        .execute(pool)
        .await?;
    assert_eq!(
        replace_web_hides(pool, guild, clock, &[]).await?,
        WebHides::Refused
    );
    assert!(!set_support_coverage(pool, guild, true).await?);
    assert!(
        withheld(Some(clock - 500)).await,
        "another guild's database"
    );

    // Once a purge emptied the guild, no list of it lands again: fresh, repeated
    // or older, unbound, bound to it or to another guild. Another guild's list
    // still lands.
    sqlx::query("DELETE FROM leaderboard_hides")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE web_contract_meta SET purged_guild_ids = ARRAY[$1]")
        .bind(GUILD)
        .execute(pool)
        .await?;
    for bound in [None, Some("2"), Some(GUILD)] {
        sqlx::query("UPDATE web_contract_meta SET guild_id = $1")
            .bind(bound)
            .execute(pool)
            .await?;
        for at in [clock, clock - 500, clock - 9_000] {
            assert_eq!(
                replace_web_hides(pool, guild, at, &list).await?,
                WebHides::GuildPurged
            );
        }
    }
    assert!(
        !hidden().await?,
        "no member ID of the purged guild came back"
    );
    sqlx::query("UPDATE web_contract_meta SET guild_id = NULL")
        .execute(pool)
        .await?;
    assert_eq!(
        replace_web_hides(pool, guild + 1, clock, &list).await?,
        WebHides::Applied,
        "another guild"
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn an_outdated_list_landing_mid_read_shows_nobody_it_would_unhide(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool();
    let guild = GUILD.parse().unwrap();
    sqlx::query(
        "INSERT INTO member_season_xp (guild_id, season_id, member_id, seasonal_xp, updated_at)
         VALUES ($1, '2026-Q4', $2, 900, now())",
    )
    .bind(GUILD)
    .bind(A)
    .execute(pool)
    .await?;
    let clock = OffsetDateTime::now_utc().unix_timestamp() * 1000;
    assert_eq!(
        replace_web_hides(pool, guild, clock - 5_000, &[A.to_owned()]).await?,
        WebHides::Applied
    );
    let confirmed = two_bot_core::format_iso_millis(clock - 5_000);

    // The website read this list while the member was shown for a moment. It
    // commits after the board passed its check and before it reads the rows.
    let mut late = pool.begin().await?;
    sqlx::raw_sql("LOCK TABLE leaderboard_hides IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *late)
        .await?;
    sqlx::raw_sql(
        "DELETE FROM leaderboard_hides;
         UPDATE web_contract_meta SET web_hides_synced_at = now()",
    )
    .execute(&mut *late)
    .await?;
    let reader = pool.clone();
    let board = tokio::spawn(async move {
        store::seasonal_leaderboard(&reader, GUILD, "2026-Q4", 10, Some(&confirmed)).await
    });
    while !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT FROM pg_locks
                        WHERE NOT granted AND relation = 'leaderboard_hides'::regclass)",
    )
    .fetch_one(pool)
    .await?
    {
        assert!(!board.is_finished(), "the board did not wait for the list");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    late.commit().await?;
    assert_eq!(board.await.expect("board task")?, []);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn stamped_visibility_detects_every_hide_source_and_contract_change(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool();
    let guild = GUILD.parse().unwrap();
    let clock = OffsetDateTime::now_utc().unix_timestamp() * 1000;
    let at_ms = clock;
    for statement in [
        "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at)
         VALUES ($1, $2, 900, 900, 0, 0, now()), ($1, $3, 400, 400, 0, 0, now())",
        "INSERT INTO member_season_xp (guild_id, season_id, member_id, seasonal_xp, updated_at)
         VALUES ($1, '2026-Q4', $2, 900, now()), ($1, '2026-Q4', $3, 400, now())",
        "INSERT INTO voice_seeding_daily
           (guild_id, member_id, utc_day, season_id, eligible_solo_seconds, qualified_starter_day, sparks_started)
         VALUES ($1, $2, '2026-12-01', '2026-Q4', 900, true, 2),
                ($1, $3, '2026-12-01', '2026-Q4', 900, true, 1)",
    ] {
        sqlx::query(statement)
            .bind(GUILD)
            .bind(A)
            .bind(B)
            .execute(pool)
            .await?;
    }
    let synced_ms = clock - 5_000;
    assert_eq!(
        replace_web_hides(pool, guild, synced_ms, &[]).await?,
        WebHides::Applied
    );
    let confirmed = two_bot_core::format_iso_millis(synced_ms);

    let (board, s0) = store::seasonal_leaderboard_stamped(pool, GUILD, "2026-Q4", 10).await?;
    assert_eq!(board.len(), 2);
    assert!(store::visibility_unchanged(pool, GUILD, &s0, &confirmed).await?);
    assert!(!store::visibility_unchanged(pool, GUILD, &s0, "").await?);
    assert!(!store::visibility_unchanged(pool, GUILD, &s0, "not-a-timestamp").await?);

    // Discord hide -> unchanged is false.
    set_leaderboard_opt_out(pool, guild, A.parse().unwrap(), HideSource::Discord, true).await?;
    assert!(!store::visibility_unchanged(pool, GUILD, &s0, &confirmed).await?);

    // Repeated switch (Discord -> Web -> Discord) advances revision every time.
    let (sparks, s1) = store::seasonal_sparks_stamped(pool, GUILD, "2026-Q4", 10).await?;
    assert_eq!(sparks.len(), 1);
    assert_eq!(sparks[0].0, B);
    assert!(s1.hides_revision > s0.hides_revision);
    assert!(store::visibility_unchanged(pool, GUILD, &s1, &confirmed).await?);

    sqlx::query("DELETE FROM member_leaderboard_opt_outs WHERE guild_id = $1 AND member_id = $2")
        .bind(GUILD)
        .bind(A)
        .execute(pool)
        .await?;
    let (_, s2) = store::visible_rank_stamped(pool, GUILD, B, A, at_ms).await?;
    assert!(s2.hides_revision > s1.hides_revision);
    assert!(!store::visibility_unchanged(pool, GUILD, &s1, &confirmed).await?);

    // privacy_opt_outs and member_exclusions also bump revision.
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(A)
        .execute(pool)
        .await?;
    assert!(!store::visibility_unchanged(pool, GUILD, &s2, &confirmed).await?);
    let (_, s3) = store::visible_rank_stamped(pool, GUILD, A, A, at_ms).await?;
    assert!(s3.hides_revision > s2.hides_revision);
    sqlx::query(
        "INSERT INTO member_exclusions (guild_id, member_id, reason, updated_at)
         VALUES ($1, $2, 'raid', '2026-12-01T00:00:00Z')",
    )
    .bind(GUILD)
    .bind(A)
    .execute(pool)
    .await?;
    assert!(!store::visibility_unchanged(pool, GUILD, &s3, &confirmed).await?);

    // Web sync timestamp change invalidates prior stamp even with identical confirmed timestamp.
    let (_, s4) = store::seasonal_leaderboard_stamped(pool, GUILD, "2026-Q4", 10).await?;
    assert_eq!(
        replace_web_hides(pool, guild, synced_ms + 1_000, &[A.to_owned()]).await?,
        WebHides::Applied
    );
    assert!(!store::visibility_unchanged(pool, GUILD, &s4, &confirmed).await?);

    // Clearing support confirmation or purging guild fails closed.
    let (_, s5) = store::seasonal_leaderboard_stamped(pool, GUILD, "2026-Q4", 10).await?;
    let confirmed_new = two_bot_core::format_iso_millis(synced_ms + 1_000);
    assert!(store::visibility_unchanged(pool, GUILD, &s5, &confirmed_new).await?);
    sqlx::query("UPDATE web_contract_meta SET support_hides_confirmed_at = NULL WHERE singleton")
        .execute(pool)
        .await?;
    assert!(!store::visibility_unchanged(pool, GUILD, &s5, &confirmed_new).await?);
    assert!(matches!(
        store::seasonal_leaderboard_stamped(pool, GUILD, "2026-Q4", 10).await,
        Err(two_bot_core::LevelingStoreError::VisibilityUnknown)
    ));
    sqlx::query(
        "UPDATE web_contract_meta
         SET support_hides_confirmed_at = now(), purged_guild_ids = ARRAY[$1]
         WHERE singleton",
    )
    .bind(GUILD)
    .execute(pool)
    .await?;
    assert!(!store::visibility_unchanged(pool, GUILD, &s5, &confirmed_new).await?);

    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn awards_and_retention_cleanup_never_deadlock(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool();
    for voice in [false, true] {
        let mut gate = pool.begin().await?;
        sqlx::raw_sql("LOCK TABLE member_levels IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *gate)
            .await?;
        let cleaner = pool.clone();
        let cleanup = tokio::spawn(async move {
            let mut tx = cleaner.begin().await?;
            sqlx::raw_sql(
                "LOCK TABLE member_levels, member_season_xp, xp_awards, xp_cooldowns
                 IN SHARE ROW EXCLUSIVE MODE",
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await
        });
        wait_for_member_levels_queue(pool, 1).await?;
        let writer = pool.clone();
        let award = tokio::spawn(async move {
            if voice {
                store::award_voice(&writer, GUILD, B, 60, &at(0), None).await
            } else {
                store::award_message(&writer, GUILD, A, &at(0), None, None, false).await
            }
        });
        wait_for_member_levels_queue(pool, 2).await?;
        gate.commit().await?;
        cleanup.await.expect("cleanup task")?;
        assert!(award.await.expect("award task")?.awarded > 0);
    }
    fixture.close().await.expect("drop test database");
    Ok(())
}

async fn wait_for_member_levels_queue(pool: &sqlx::PgPool, length: i64) -> Result<(), sqlx::Error> {
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
             WHERE NOT granted AND relation = 'member_levels'::regclass",
        )
        .fetch_one(pool)
        .await?;
        if waiting == length {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{length} sessions never queued on member_levels");
}

#[tokio::test]
async fn ceiling_rejection_preserves_cooldown_and_rank_text_reads(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    sqlx::query(
        "INSERT INTO member_levels
           (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at)
         VALUES ($1, $2, $3, 0, 0, $3, $4::text::timestamptz)",
    )
    .bind(GUILD)
    .bind(A)
    .bind(MAX_STORED_XP as i64)
    .bind(at(0))
    .execute(&pool)
    .await?;
    let blocked = store::award_message(&pool, GUILD, A, &at(60), None, None, false).await?;
    assert_eq!(blocked.awarded, 0);
    assert_eq!(blocked.total_xp, MAX_STORED_XP);
    let cooldowns: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM xp_cooldowns WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD)
    .bind(A)
    .fetch_one(&pool)
    .await?;
    assert_eq!(cooldowns, 0);

    let text = rank_reply(&store::profile(&pool, GUILD, A).await?, "Player One").content;
    assert!(text.contains("Player One"), "rank text names the member");
    assert!(text.contains("Rank **#1**"), "sole member ranks first");
    assert!(text.contains("to level "), "rank text names the next level");
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn rewards_replace_atomically_and_reject_bad_rows(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    store::replace_role_rewards(
        &pool,
        GUILD,
        &[
            LevelRoleReward {
                level: 10,
                role_id: "400000000000000010".to_owned(),
            },
            LevelRoleReward {
                level: 5,
                role_id: "400000000000000005".to_owned(),
            },
        ],
    )
    .await?;
    assert_eq!(
        store::role_rewards(&pool, GUILD).await?,
        vec![
            LevelRoleReward {
                level: 5,
                role_id: "400000000000000005".to_owned()
            },
            LevelRoleReward {
                level: 10,
                role_id: "400000000000000010".to_owned()
            },
        ]
    );
    store::replace_role_rewards(
        &pool,
        GUILD,
        &[LevelRoleReward {
            level: 20,
            role_id: "400000000000000020".to_owned(),
        }],
    )
    .await?;
    assert_eq!(
        store::role_rewards(&pool, GUILD).await?,
        vec![LevelRoleReward {
            level: 20,
            role_id: "400000000000000020".to_owned()
        }]
    );
    let bad = store::replace_role_rewards(
        &pool,
        GUILD,
        &[LevelRoleReward {
            level: 0,
            role_id: "400000000000000001".to_owned(),
        }],
    )
    .await;
    assert!(bad.is_err());
    assert_eq!(store::role_rewards(&pool, GUILD).await?.len(), 1);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn level_up_crosses_threshold_and_plans_grants(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    for step in 0..6 {
        store::award_message(&pool, GUILD, A, &at(step * 86_400), None, None, false).await?;
    }
    store::award(
        &pool,
        GUILD,
        A,
        two_bot_core::leveling::XpSource::Message,
        9,
        &at(6 * 86_400),
        None,
    )
    .await?;
    let award = store::award_message(&pool, GUILD, A, &at(7 * 86_400), None, None, false).await?;
    assert!(award.leveled_up);
    assert_eq!((award.previous_level, award.level), (0, 1));
    assert_eq!(award.total_xp, 114);
    assert_eq!(total_xp_for_level(1), 100);

    store::replace_role_rewards(
        &pool,
        GUILD,
        &[LevelRoleReward {
            level: 1,
            role_id: "400000000000000001".to_owned(),
        }],
    )
    .await?;
    let rewards = store::role_rewards(&pool, GUILD).await?;
    let profile = store::profile(&pool, GUILD, A).await?;
    assert_eq!(profile.level, 1);
    let plan = two_bot_core::leveling::plan_reward_roles(
        profile.level,
        &rewards,
        &[],
        two_bot_core::leveling::level_role_writes_allowed(false),
        false,
    )
    .expect("one rung is under the cap");
    assert_eq!(plan.grant, vec!["400000000000000001".to_owned()]);
    assert!(plan.revoke.is_empty());
    let bad = store::award_message(&pool, GUILD, A, "not-a-timestamp", None, None, false).await;
    assert!(matches!(
        bad,
        Err(two_bot_core::LevelingStoreError::InvalidTimestamp(_))
    ));
    let ghost = store::profile(&pool, GUILD, "100000000000000099").await?;
    assert_eq!((ghost.xp, ghost.rank), (0, None));
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn concurrent_empty_ladder_replacements_keep_one_ladder(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let five = [LevelRoleReward {
        level: 5,
        role_id: "400000000000000005".to_owned(),
    }];
    let ten = [LevelRoleReward {
        level: 10,
        role_id: "400000000000000010".to_owned(),
    }];
    for round in 0..10 {
        sqlx::query("TRUNCATE level_role_rewards")
            .execute(&pool)
            .await?;
        let (left, right) = tokio::join!(
            store::replace_role_rewards(&pool, GUILD, &five),
            store::replace_role_rewards(&pool, GUILD, &ten),
        );
        left?;
        right?;
        let ladder = store::role_rewards(&pool, GUILD).await?;
        assert!(
            ladder == five || ladder == ten,
            "round {round}: union of independent ladders: {ladder:?}"
        );
    }
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn concurrent_first_message_awards_have_one_winner(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let pool = pool.clone();
        tasks.spawn(async move {
            store::award_message(&pool, GUILD, A, &at(0), None, None, false).await
        });
    }
    let mut winners = 0;
    while let Some(result) = tasks.join_next().await {
        let award = result.expect("award task")?;
        winners += u64::from(award.awarded == 15);
        assert_eq!(award.total_xp, 15, "losers read the committed winner's XP");
    }
    assert_eq!(winners, 1);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM xp_awards")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn concurrent_message_and_voice_awards_emit_one_level_up(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    sqlx::query(
        "INSERT INTO member_levels (guild_id, member_id, xp, imported_xp, updated_at)
                 VALUES ($1, $2, 99, 99, $3::text::timestamptz)",
    )
    .bind(GUILD)
    .bind(A)
    .bind(at(0))
    .execute(&pool)
    .await?;
    let timestamp = at(60);
    let (message, voice) = tokio::join!(
        store::award_message(&pool, GUILD, A, &timestamp, None, None, false),
        store::award_voice(&pool, GUILD, A, 60, &timestamp, None),
    );
    let (message, voice) = (message?, voice?);
    assert_eq!((message.awarded, voice.awarded), (15, 5));
    assert_eq!(
        u64::from(message.leveled_up) + u64::from(voice.leveled_up),
        1
    );
    let profile = store::profile(&pool, GUILD, A).await?;
    assert_eq!(
        (
            profile.xp,
            profile.message_xp,
            profile.voice_xp,
            profile.imported_xp
        ),
        (119, 15, 5, 99)
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn zero_and_oversized_awards_write_nothing() -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let short = store::award_voice(&pool, GUILD, A, 59, &at(0), None).await?;
    let oversized = store::award(
        &pool,
        GUILD,
        A,
        two_bot_core::leveling::XpSource::Voice,
        MAX_STORED_XP + 1,
        &at(0),
        None,
    )
    .await?;
    assert_eq!((short.awarded, oversized.awarded), (0, 0));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM member_levels),
                (SELECT COUNT(*) FROM xp_cooldowns),
                (SELECT COUNT(*) FROM xp_awards)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (0, 0, 0));
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn audit_and_reward_write_failures_roll_back_everything(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let failed = store::award(
        &pool,
        GUILD,
        A,
        two_bot_core::leveling::XpSource::Voice,
        i32::MAX as u64 + 1,
        &at(0),
        None,
    )
    .await;
    assert!(matches!(
        failed,
        Err(two_bot_core::LevelingStoreError::Db(_))
    ));
    assert_eq!(store::current_award(&pool, GUILD, A).await?.total_xp, 0);
    assert_eq!(
        store::award_message(&pool, GUILD, A, &at(0), None, None, false)
            .await?
            .awarded,
        15
    );
    let original = [LevelRoleReward {
        level: 1,
        role_id: "400000000000000001".to_owned(),
    }];
    store::replace_role_rewards(&pool, GUILD, &original).await?;
    let duplicate_role = [
        LevelRoleReward {
            level: 2,
            role_id: "400000000000000002".to_owned(),
        },
        LevelRoleReward {
            level: 3,
            role_id: "400000000000000002".to_owned(),
        },
    ];
    assert!(store::replace_role_rewards(&pool, GUILD, &duplicate_role)
        .await
        .is_err());
    assert_eq!(store::role_rewards(&pool, GUILD).await?, original);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn short_messages_do_not_consume_daily_ladder_rungs(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    for index in 0..6 {
        let channel = format!("2000000000000000{:02}", 10 + index);
        let award = store::award_message(
            &pool,
            GUILD,
            A,
            &at(index * 61),
            Some(channel.as_str()),
            Some(2),
            false,
        )
        .await?;
        assert_eq!(award.awarded, 0, "short #{index} must earn zero");
    }
    let normal = store::award_message(
        &pool,
        GUILD,
        A,
        &at(6 * 61),
        Some("200000000000000099"),
        Some(40),
        false,
    )
    .await?;
    assert_eq!(normal.awarded, 15);
    assert_eq!(store::profile(&pool, GUILD, A).await?.message_xp, 15);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn short_attempt_completes_on_single_connection_pool(
) -> Result<(), two_bot_core::LevelingStoreError> {
    let fixture = database().await;
    let pool = fixture.pool().clone();
    let channel = "200000000000000099";
    let first =
        store::award_message(&pool, GUILD, A, &at(0), Some(channel), Some(40), false).await?;
    assert_eq!(first.awarded, 15);
    let single = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with(fixture.pool().connect_options().as_ref().clone())
        .await
        .expect("single-connection fixture pool");
    let short =
        store::award_message(&single, GUILD, A, &at(61), Some(channel), Some(2), false).await?;
    assert_eq!(short.awarded, 0, "short must earn zero");
    assert_eq!(
        store::profile(&single, GUILD, A).await?.message_xp,
        15,
        "short must grant no XP"
    );
    let decision: Option<String> = sqlx::query_scalar(
        "SELECT decision FROM xp_awards
          WHERE guild_id = $1 AND member_id = $2 ORDER BY id DESC LIMIT 1",
    )
    .bind(GUILD)
    .bind(A)
    .fetch_one(&single)
    .await?;
    assert_eq!(decision.as_deref(), Some("short_message"));
    single.close().await;
    fixture.close().await.expect("drop test database");
    Ok(())
}

//! Atomic beacon creation budget across gateway workers and process restarts.

use crate::lobby_beacon::{Timing, BEACON_MEMBER_COOLDOWN_SECONDS};
use crate::privacy::lock_member_change;
use crate::temporal::Moment;
use sqlx::PgPool;

pub struct BeaconSettings {
    pub channel: u64,
    pub role: u64,
    pub timing: Timing,
    pub excluded: std::collections::HashSet<u64>,
}

impl BeaconSettings {
    /// A disabled or invalid row cannot activate beacon delivery.
    pub async fn load(pool: &PgPool, guild: u64) -> Result<Option<Self>, sqlx::Error> {
        type SettingsRow = (String, String, i32, i32, Vec<String>);
        let row: Option<SettingsRow> = sqlx::query_as(
            "SELECT beacon_channel_id, opt_in_role_id, solo_dwell_seconds,
                    ping_cooldown_seconds, excluded_channel_ids
             FROM lobby_beacon_settings WHERE guild_id=$1 AND auto_beacon_enabled",
        )
        .bind(guild.to_string())
        .fetch_optional(pool)
        .await?;
        Ok(row.and_then(|(channel, role, dwell, ping, excluded)| {
            Some(Self {
                channel: snowflake(&channel)?,
                role: snowflake(&role).filter(|&role| role != guild)?,
                timing: Timing::new(dwell.try_into().ok()?, ping.try_into().ok()?)?,
                excluded: excluded
                    .iter()
                    .map(|id| snowflake(id))
                    .collect::<Option<_>>()?,
            })
        }))
    }
}

/// A durable open card. An unconfirmed publication retains the original nonce.
pub struct StoredBeacon {
    pub id: u64,
    pub channel: u64,
    pub starter: u64,
    pub text_channel: u64,
    pub message: Option<u64>,
    pub peak: usize,
    pub sparked: bool,
    pub created_at: Moment,
}

pub async fn load_open(pool: &PgPool, guild: u64) -> Result<Vec<StoredBeacon>, sqlx::Error> {
    type BeaconRow = (
        String,
        String,
        String,
        String,
        String,
        i32,
        bool,
        time::OffsetDateTime,
    );
    let rows: Vec<BeaconRow> = sqlx::query_as(
        "SELECT id, voice_channel_id, starter_id, text_channel_id, message_id,
                peak_humans, sparked, created_at
         FROM lobby_beacons WHERE guild_id=$1 AND status='open'",
    )
    .bind(guild.to_string())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(id, voice, starter, text, message, peak, sparked, created)| {
                let id = snowflake(&id)?;
                Some(StoredBeacon {
                    id,
                    channel: snowflake(&voice)?,
                    starter: snowflake(&starter)?,
                    text_channel: snowflake(&text)?,
                    message: snowflake(&message).filter(|&message| message != id),
                    peak: peak.max(1) as usize,
                    sparked,
                    created_at: created.into(),
                })
            },
        )
        .collect())
}

/// Starters of open cards who opted out after the card was created. Their
/// opt-out may have come from another process, such as the operator tool.
pub async fn opted_out_starters(pool: &PgPool, guild: u64) -> Result<Vec<u64>, sqlx::Error> {
    let starters: Vec<String> = sqlx::query_scalar(
        "SELECT starter_id FROM lobby_beacons b WHERE guild_id=$1 AND status='open'
         AND EXISTS (SELECT FROM privacy_opt_out_audit a WHERE a.guild_id=$1
                     AND a.member_id=b.starter_id AND a.opted_out_at >= b.created_at)",
    )
    .bind(guild.to_string())
    .fetch_all(pool)
    .await?;
    Ok(starters.iter().filter_map(|id| snowflake(id)).collect())
}

fn snowflake(value: &str) -> Option<u64> {
    value.parse().ok().filter(|&id| id != 0)
}

pub struct Scope {
    pub guild: u64,
    pub text_channel: u64,
    pub role: u64,
    pub timing: Timing,
}

/// Reserve one channel/starter pair. A successful result's boolean indicates
/// whether this creation owns the guild's role notification budget. A starter
/// who opted out of analytics gets no card, because a card needs a stored row.
pub async fn reserve(
    pool: &PgPool,
    scope: &Scope,
    id: u64,
    channel: u64,
    starter: u64,
) -> Result<Option<bool>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_member_change(&mut tx, &scope.guild.to_string(), &starter.to_string()).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lobby-beacon:{}", scope.guild))
        .execute(&mut *tx)
        .await?;
    let ping = sqlx::query_scalar(
            "INSERT INTO lobby_beacons (id,guild_id,voice_channel_id,starter_id,text_channel_id,message_id,status,pinged_role,created_at)
             SELECT $1,$2,$3,$4,$5,$1,'open',NOT EXISTS (
                SELECT FROM lobby_beacons WHERE guild_id=$2 AND pinged_role AND created_at > now()-make_interval(secs => $6)
             ), now()
             WHERE EXISTS (SELECT FROM lobby_beacon_settings WHERE guild_id=$2 AND beacon_channel_id=$5
                           AND opt_in_role_id=$8 AND auto_beacon_enabled AND NOT ($3=ANY(excluded_channel_ids)))
             AND NOT EXISTS (SELECT FROM member_beacon_opt_outs WHERE guild_id=$2 AND member_id=$4)
             AND NOT EXISTS (SELECT FROM privacy_opt_outs WHERE guild_id=$2 AND member_id=$4)
             AND NOT EXISTS (SELECT FROM retention_deletion_requests
                             WHERE guild_id=$2 AND user_id=$4 AND status='pending')
             AND NOT EXISTS (SELECT FROM lobby_beacons WHERE guild_id=$2 AND starter_id=$4 AND created_at > now()-make_interval(secs => $7))
             ON CONFLICT DO NOTHING RETURNING pinged_role"
        ).bind(id.to_string()).bind(scope.guild.to_string()).bind(channel.to_string())
            .bind(starter.to_string()).bind(scope.text_channel.to_string())
            .bind(scope.timing.ping.as_secs_f64()).bind(BEACON_MEMBER_COOLDOWN_SECONDS as f64)
            .bind(scope.role.to_string()).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    Ok(ping)
}

pub async fn record_message(
    pool: &PgPool,
    guild: u64,
    id: u64,
    message: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE lobby_beacons SET message_id=$3 WHERE guild_id=$1 AND id=$2 AND message_id=id",
    )
    .bind(guild.to_string())
    .bind(id.to_string())
    .bind(message.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

/// Release a reservation only when the Discord transport confirmed no delivery.
pub async fn cancel(pool: &PgPool, guild: u64, id: u64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM lobby_beacons WHERE guild_id=$1 AND id=$2 AND message_id=id")
        .bind(guild.to_string())
        .bind(id.to_string())
        .execute(pool)
        .await?;
    Ok(())
}

/// Save a card's progress. Closing it deletes the row if the starter opted
/// out while it was open: the opt-out left it so the card could be closed.
pub async fn record_progress(
    pool: &PgPool,
    guild: u64,
    id: u64,
    peak: usize,
    sparked: bool,
    closed: bool,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Wait for a running opt-out before the statements below read its receipt.
    sqlx::query("LOCK TABLE lobby_beacons IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE lobby_beacons SET peak_humans=$3, sparked=$4,
           status=CASE WHEN $5 THEN 'closed' ELSE status END,
           closed_at=CASE WHEN $5 THEN now() ELSE closed_at END
         WHERE guild_id=$1 AND id=$2 AND status='open'",
    )
    .bind(guild.to_string())
    .bind(id.to_string())
    .bind(i32::try_from(peak).unwrap_or(i32::MAX))
    .bind(sparked)
    .bind(closed)
    .execute(&mut *tx)
    .await?;
    if closed {
        sqlx::query(
            "DELETE FROM lobby_beacons b WHERE guild_id=$1 AND id=$2 AND status='closed'
             AND EXISTS (SELECT FROM privacy_opt_out_audit a WHERE a.guild_id=$1
                         AND a.member_id=b.starter_id AND a.opted_out_at >= b.created_at)",
        )
        .bind(guild.to_string())
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn set_permanent_quiet(
    pool: &PgPool,
    guild: u64,
    member: u64,
    quiet: bool,
) -> Result<(), sqlx::Error> {
    let sql = if quiet {
        "INSERT INTO member_beacon_opt_outs (guild_id, member_id, opted_out_at)
         VALUES ($1,$2,now()) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM member_beacon_opt_outs WHERE guild_id=$1 AND member_id=$2"
    };
    sqlx::query(sql)
        .bind(guild.to_string())
        .bind(member.to_string())
        .execute(pool)
        .await?;
    Ok(())
}

/// Which of `members` saved `/quiet always`.
pub async fn permanently_quiet(
    pool: &PgPool,
    guild: u64,
    members: &[u64],
) -> Result<Vec<u64>, sqlx::Error> {
    let members: Vec<String> = members.iter().map(u64::to_string).collect();
    let quiet: Vec<String> = sqlx::query_scalar(
        "SELECT member_id FROM member_beacon_opt_outs WHERE guild_id=$1 AND member_id=ANY($2)",
    )
    .bind(guild.to_string())
    .bind(members)
    .fetch_all(pool)
    .await?;
    Ok(quiet.iter().filter_map(|id| snowflake(id)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restores_receipts_and_settles_guild_scoped_cards_and_preferences() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let fixture =
            two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
                .await
                .expect("disposable test database");
        let pool = fixture.pool();
        assert!(BeaconSettings::load(pool, 1).await.is_err());
        sqlx::raw_sql(include_str!(
            "../tests/fixtures/lobby_beacon_reservation.sql"
        ))
        .execute(pool)
        .await
        .expect("fixture schema");
        for guild in [2, 3, 4, 5, 6, 7] {
            assert!(BeaconSettings::load(pool, guild)
                .await
                .expect("settings")
                .is_none());
        }
        let settings = BeaconSettings::load(pool, 1)
            .await
            .expect("settings")
            .expect("enabled row");
        assert_eq!((settings.channel, settings.role), (2, 3));
        assert_eq!(settings.timing.dwell.as_secs(), 75);
        assert_eq!(settings.timing.ping.as_secs(), 1800);
        assert!(settings.excluded.contains(&90));
        let scope = Scope {
            guild: 1,
            text_channel: settings.channel,
            role: settings.role,
            timing: settings.timing,
        };
        assert_eq!(
            reserve(pool, &scope, 4, 10, 92)
                .await
                .expect("pending deletion"),
            None
        );
        set_permanent_quiet(pool, 1, 20, true)
            .await
            .expect("quiet on");
        set_permanent_quiet(pool, 1, 20, true)
            .await
            .expect("quiet on retry");
        assert_eq!(
            reserve(pool, &scope, 4, 10, 20).await.expect("opt-out"),
            None
        );
        set_permanent_quiet(pool, 2, 20, false)
            .await
            .expect("other guild");
        assert_eq!(
            reserve(pool, &scope, 4, 10, 20).await.expect("opt-out"),
            None
        );
        set_permanent_quiet(pool, 1, 20, false)
            .await
            .expect("quiet off");
        assert_eq!(
            reserve(pool, &scope, 4, 10, 20).await.expect("reservation"),
            Some(true)
        );
        assert_eq!(
            reserve(pool, &scope, 5, 11, 21).await.expect("reservation"),
            Some(false)
        );
        cancel(pool, 2, 4).await.expect("other guild");
        cancel(pool, 1, 5).await.expect("failed delivery");
        record_message(pool, 2, 4, 70).await.expect("other guild");
        let cards = load_open(pool, 1).await.expect("pending receipt");
        assert_eq!(cards.len(), 1);
        assert_eq!((cards[0].id, cards[0].message), (4, None));

        record_message(pool, 1, 4, 71)
            .await
            .expect("confirmed delivery");
        record_message(pool, 1, 4, 72)
            .await
            .expect("duplicate settlement");
        cancel(pool, 1, 4).await.expect("delivered card");
        record_progress(pool, 1, 4, 3, true, false)
            .await
            .expect("open progress");
        let cards = load_open(pool, 1).await.expect("confirmed receipt");
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(
            (card.message, card.channel, card.starter, card.text_channel),
            (Some(71), 10, 20, 2)
        );
        assert_eq!((card.peak, card.sparked), (3, true));
        assert!(card.created_at > time::OffsetDateTime::UNIX_EPOCH.into());
        assert!(load_open(pool, 2).await.expect("other guild").is_empty());
        record_progress(pool, 1, 4, 3, true, true)
            .await
            .expect("close card");
        assert!(load_open(pool, 1).await.expect("open cards").is_empty());
        fixture.close().await.expect("clean up fixture");
    }

    #[tokio::test]
    async fn reservation_is_unique_and_ping_and_member_cooldowns_are_independent() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let fixture =
            two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
                .await
                .expect("disposable test database");
        let pool = fixture.pool();
        sqlx::raw_sql(include_str!(
            "../tests/fixtures/lobby_beacon_reservation.sql"
        ))
        .execute(pool)
        .await
        .expect("fixture schema");
        let scope = Scope {
            guild: 1,
            text_channel: 2,
            role: 3,
            timing: Timing::default(),
        };
        let attempt = |id, channel, member| reserve(pool, &scope, id, channel, member);
        let (one, two) = tokio::join!(attempt(4, 10, 20), attempt(5, 11, 21));
        assert_ne!(
            one.expect("first contender"),
            two.expect("second contender")
        );
        assert_eq!(attempt(6, 10, 30).await.expect("channel collision"), None);
        sqlx::query(
            "UPDATE lobby_beacons SET created_at=now()-interval '16 minutes' WHERE starter_id='20'",
        )
        .execute(pool)
        .await
        .expect("age the open card beyond the member cooldown");
        assert_eq!(attempt(6, 12, 20).await.expect("starter collision"), None);
        assert_eq!(attempt(6, 90, 30).await.expect("excluded channel"), None);
        assert_eq!(attempt(6, 12, 91).await.expect("permanent quiet"), None);
        sqlx::query(
            "UPDATE lobby_beacons
             SET status='closed', closed_at=now(), created_at=now()-interval '14 minutes'",
        )
        .execute(pool)
        .await
        .expect("age rows");
        assert_eq!(attempt(6, 12, 20).await.expect("member cooldown"), None);
        sqlx::query("UPDATE lobby_beacons SET created_at=now()-interval '16 minutes'")
            .execute(pool)
            .await
            .expect("age rows");
        assert_eq!(
            attempt(6, 12, 20).await.expect("member cooldown elapsed"),
            Some(false)
        );
        sqlx::query("UPDATE lobby_beacons SET created_at=now()-interval '31 minutes'")
            .execute(pool)
            .await
            .expect("age rows");
        assert_eq!(
            attempt(7, 13, 30).await.expect("guild cooldown elapsed"),
            Some(true)
        );
        fixture.close().await.expect("clean up fixture");
    }
}

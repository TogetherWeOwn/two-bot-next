//! Reads what the Member count needs, in one read-only snapshot. Writes nothing.

use std::collections::HashMap;

use futures_util::TryStreamExt as _;
use sqlx::{Connection as _, PgPool};
use time::OffsetDateTime;
use two_bot_core::member_evidence::{VoiceRow, VoiceRowKind};

/// More rows than this fail the read. A part of the rows would give wrong counts.
const MAX_ROWS: usize = 250_000;
/// Older rows are not read. Retention removes them near this age anyway.
const LOOKBACK_DAYS: i32 = 400;

/// Someone whose voice time may count, also as company for others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Person {
    pub in_guild: bool,
    pub is_member: bool,
    /// When their last deletion finished. Nothing up to then counts.
    pub deleted_at_ms: Option<i64>,
}

impl Person {
    #[must_use]
    pub fn counts_at(&self, at_ms: i64) -> bool {
        self.deleted_at_ms.is_none_or(|deleted| at_ms > deleted)
    }
}

#[derive(Debug, Default)]
pub struct Evidence {
    /// Voice analytics are off, or the guild's data is queued for removal. The rest is empty.
    pub withheld: bool,
    pub people: HashMap<u64, Person>,
    /// Saved voice boundaries of `people` only.
    pub rows: Vec<VoiceRow>,
    /// When the roles behind `is_member` were read, in milliseconds.
    pub ranks_at_ms: Option<i64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EndMetadata {
    #[serde(default)]
    start_known: bool,
    started_at: Option<String>,
}

fn millis(at: OffsetDateTime) -> i64 {
    (at.unix_timestamp_nanos() / 1_000_000) as i64
}

/// Leaves out bots, known raid accounts, everyone who has opted out of tracking, the
/// leaderboard or the lobby beacon, and everyone whose deletion is pending. After a
/// completed deletion only later rows count.
pub async fn read(pool: &PgPool, guild: u64) -> Result<Evidence, sqlx::Error> {
    let guild = guild.to_string();
    let mut connection = pool.acquire().await?;
    let mut tx = connection
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '20s'")
        .execute(&mut *tx)
        .await?;
    let (withheld, ranks_at): (bool, Option<String>) = sqlx::query_as(
        "SELECT EXISTS (SELECT FROM guild_analytics_settings WHERE guild_id = $1 AND NOT voice_enabled)
             OR EXISTS (SELECT FROM retention_guild_purge_queue WHERE guild_id = $1),
           (SELECT min(snapshot_at) FROM rank_snapshots WHERE guild_id = $1)",
    )
    .bind(&guild)
    .fetch_one(&mut *tx)
    .await?;
    let mut evidence = Evidence {
        withheld,
        ranks_at_ms: ranks_at.as_deref().and_then(two_bot_core::parse_iso_millis),
        ..Evidence::default()
    };
    if withheld {
        return Ok(evidence);
    }

    let mut people = sqlx::query_as::<_, (String, bool, bool, Option<OffsetDateTime>)>(
        "SELECT m.member_id, m.left_at IS NULL, coalesce(r.rank_key = 'member', false),
           (SELECT max(d.completed_at) FROM retention_deletion_requests d
             WHERE d.guild_id = m.guild_id AND d.user_id = m.member_id)
         FROM members m LEFT JOIN member_ranks r USING (guild_id, member_id)
         WHERE m.guild_id = $1 AND NOT m.is_bot
           AND NOT EXISTS (SELECT FROM member_exclusions x WHERE (x.guild_id, x.member_id) = (m.guild_id, m.member_id))
           AND NOT EXISTS (SELECT FROM privacy_opt_outs x WHERE (x.guild_id, x.member_id) = (m.guild_id, m.member_id))
           AND NOT EXISTS (SELECT FROM member_leaderboard_opt_outs x WHERE (x.guild_id, x.member_id) = (m.guild_id, m.member_id))
           AND NOT EXISTS (SELECT FROM member_beacon_opt_outs x WHERE (x.guild_id, x.member_id) = (m.guild_id, m.member_id))
           AND NOT EXISTS (SELECT FROM retention_deletion_requests d
             WHERE d.guild_id = m.guild_id AND d.user_id = m.member_id AND d.status = 'pending')",
    )
    .bind(&guild)
    .fetch(&mut *tx);
    while let Some((id, in_guild, is_member, deleted)) = people.try_next().await? {
        let Ok(id) = id.parse::<u64>() else { continue };
        evidence.people.insert(
            id,
            Person {
                in_guild,
                is_member,
                deleted_at_ms: deleted.map(millis),
            },
        );
    }
    drop(people);

    type Row = (i64, String, bool, OffsetDateTime, String, Option<String>);
    let mut rows = sqlx::query_as::<_, Row>(
        "SELECT id, member_id, event_type = 'voice_session_start', occurred_at, source, metadata
         FROM events
         WHERE guild_id = $1 AND member_id IS NOT NULL
           AND event_type IN ('voice_session_start', 'voice_session_end')
           AND occurred_at > now() - make_interval(days => $2)
         LIMIT $3",
    )
    .bind(&guild)
    .bind(LOOKBACK_DAYS)
    .bind(MAX_ROWS as i64 + 1)
    .fetch(&mut *tx);
    let mut read = 0;
    while let Some((id, member, start, at, source, metadata)) = rows.try_next().await? {
        read += 1;
        if read > MAX_ROWS {
            return Err(sqlx::Error::InvalidArgument(
                "too many voice rows for one count".into(),
            ));
        }
        let Ok(member) = member.parse::<u64>() else {
            continue;
        };
        let at_ms = millis(at);
        let person = evidence.people.get(&member);
        if !person.is_some_and(|person| person.counts_at(at_ms)) {
            continue;
        }
        let kind = if start {
            VoiceRowKind::Start
        } else {
            let end = metadata.and_then(|text| serde_json::from_str::<EndMetadata>(&text).ok());
            VoiceRowKind::End(
                end.filter(|end| end.start_known)
                    .and_then(|end| two_bot_core::parse_iso_millis(&end.started_at?)),
            )
        };
        evidence.rows.push(VoiceRow {
            id,
            member,
            room: source
                .strip_prefix("channel:")
                .and_then(|room| room.parse().ok()),
            at_ms,
            kind,
        });
    }
    drop(rows);
    tx.rollback().await?;
    Ok(evidence)
}

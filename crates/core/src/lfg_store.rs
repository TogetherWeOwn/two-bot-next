//! LFG sqlx store: `lfg_posts`, `lfg_roles`, `lfg_signups` persistence.
//!
//! Behind the `db` feature so pure-domain unit tests never need a Postgres
//! driver. Ports the LFG half of legacy `src/announcements/store.ts` to
//! Postgres (`$n` placeholders, `::timestamptz` casts): the `putLfg` upsert
//! with its guild-fence `WHERE`, ordered role/signup listings, the
//! advisory-locked `signupLfg` transaction, `leaveLfg`, and the open-only
//! `closeLfg` update. Capacity decisions delegate to
//! [`crate::lfg::adjudicate_signup`] so the outcome order stays identical to
//! the pure function callers unit-test.
//!
//! Deliberately out of scope: `event_rsvps` + feed tables from the same
//! legacy migration file (TOG-10083 / TOG-10085 own those) and the
//! `announcements_audit_log` writes (the shared audit table lands with the
//! S6 store port, TOG-9811 — [`crate::lfg::SignupOutcome`] and the close/leave
//! booleans carry everything those rows need).

use crate::automation_quota::{lock_quota, AutomationQuota, QuotaWriteError};

use super::lfg::{
    adjudicate_signup, iso_millis_utc, LfgPost, LfgRole, LfgSignup, LfgStatus, SignupOutcome,
};
pub use crate::giveaway_store::{
    claim_history, clear_search_progress, save_search_progress, search_progress,
};

/// Map an integer column the DDL CHECK-constrains (slots 1–99, position ≥ 0).
fn decode_range(column: &'static str, value: i32) -> Result<u8, sqlx::Error> {
    u8::try_from(value)
        .map_err(|e| sqlx::Error::Decode(Box::new(ColumnRange { column, source: e })))
}

#[derive(Debug)]
struct ColumnRange {
    column: &'static str,
    source: std::num::TryFromIntError,
}

impl std::fmt::Display for ColumnRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "column {} out of range: {}", self.column, self.source)
    }
}

impl std::error::Error for ColumnRange {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Insert or replace a post plus its roles in one transaction (legacy
/// `putLfg`): the post upserts with a guild fence (a row id that belongs to
/// another guild is never overwritten), then — when `replace_roles` — the
/// role set is deleted and re-inserted in position order. Pass
/// `replace_roles = false` for the post-accept path (legacy re-saves the
/// post with its `messageId` without touching roles).
pub async fn put_lfg(
    pool: &sqlx::PgPool,
    post: &LfgPost,
    roles: &[LfgRole],
    replace_roles: bool,
) -> Result<(), QuotaWriteError> {
    let mut tx = pool.begin().await?;
    lock_quota(&mut tx, &post.guild_id, AutomationQuota::OpenLfgPosts).await?;
    let existing: Option<(String, String)> =
        sqlx::query_as("SELECT guild_id, status FROM lfg_posts WHERE id = $1")
            .bind(&post.id)
            .fetch_optional(&mut *tx)
            .await?;
    if existing
        .as_ref()
        .is_some_and(|(guild, _)| guild != &post.guild_id)
    {
        return Err(sqlx::Error::RowNotFound.into());
    }
    let already_open = existing
        .as_ref()
        .is_some_and(|(_, status)| status == "open");
    if post.status == LfgStatus::Open && !already_open {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM lfg_posts WHERE guild_id = $1 AND status = 'open'",
        )
        .bind(&post.guild_id)
        .fetch_one(&mut *tx)
        .await?;
        if count >= AutomationQuota::OpenLfgPosts.limit() {
            return Err(QuotaWriteError::Capacity(AutomationQuota::OpenLfgPosts));
        }
    }
    let result = sqlx::query(
        "INSERT INTO lfg_posts
           (id, guild_id, channel_id, message_id, title, starts_at, status, created_by, created_at, closed_at)
         VALUES ($1, $2, $3, $4, $5, $6::timestamptz, $7, $8, $9::timestamptz, $10::timestamptz)
         ON CONFLICT (id) DO UPDATE SET
           channel_id = excluded.channel_id, message_id = excluded.message_id,
           title = excluded.title, starts_at = excluded.starts_at, status = excluded.status,
           closed_at = excluded.closed_at
         WHERE lfg_posts.guild_id = excluded.guild_id",
    )
    .bind(&post.id)
    .bind(&post.guild_id)
    .bind(&post.channel_id)
    .bind(&post.message_id)
    .bind(&post.title)
    .bind(&post.starts_at)
    .bind(post.status.as_str())
    .bind(&post.created_by)
    .bind(&post.created_at)
    .bind(&post.closed_at)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound.into());
    }
    if replace_roles {
        if roles.iter().any(|role| role.lfg_id != post.id) {
            return Err(
                sqlx::Error::Protocol("LFG roles must belong to the post".to_owned()).into(),
            );
        }
        sqlx::query("DELETE FROM lfg_roles WHERE lfg_id = $1")
            .bind(&post.id)
            .execute(&mut *tx)
            .await?;
        for role in roles {
            sqlx::query(
                "INSERT INTO lfg_roles (lfg_id, role_key, label, slots, position)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&role.lfg_id)
            .bind(&role.role_key)
            .bind(&role.label)
            .bind(i32::from(role.slots))
            .bind(role.position as i32)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Result of a metadata-only edit. Refusals and no-ops never rewrite a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LfgEditOutcome {
    Missing,
    Closed,
    Unchanged { starts_at: String },
    Updated { starts_at: String },
}

/// Edit validated metadata without upserting a post or touching roles/signups.
/// The domain lock orders this with signup/close; the row lock also prevents a
/// concurrent lifecycle writer from being overwritten. Omitted timestamps keep
/// their original database precision rather than round-tripping through millis.
pub async fn edit_lfg_metadata(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    title: Option<&str>,
    starts_at: Option<&str>,
) -> Result<LfgEditOutcome, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg:{guild_id}:{id}"))
        .execute(&mut *tx)
        .await?;
    let row: Option<(String, time::OffsetDateTime)> = sqlx::query_as(
        "SELECT status, starts_at FROM lfg_posts WHERE guild_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(guild_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, old_starts_at)) = row else {
        tx.commit().await?;
        return Ok(LfgEditOutcome::Missing);
    };
    if status != "open" {
        tx.commit().await?;
        return Ok(LfgEditOutcome::Closed);
    }
    let updated: Option<time::OffsetDateTime> = sqlx::query_scalar(
        "UPDATE lfg_posts
         SET title = COALESCE($3, title), starts_at = COALESCE($4::timestamptz, starts_at)
         WHERE guild_id = $1 AND id = $2 AND status = 'open'
           AND (($3::text IS NOT NULL AND title IS DISTINCT FROM $3)
             OR ($4::timestamptz IS NOT NULL AND starts_at IS DISTINCT FROM $4::timestamptz))
         RETURNING starts_at",
    )
    .bind(guild_id)
    .bind(id)
    .bind(title)
    .bind(starts_at)
    .fetch_optional(&mut *tx)
    .await?;
    if updated.is_some() {
        arm_lfg_message_refresh(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(match updated {
        Some(starts_at) => LfgEditOutcome::Updated {
            starts_at: iso_millis_utc(starts_at),
        },
        None => LfgEditOutcome::Unchanged {
            starts_at: iso_millis_utc(old_starts_at),
        },
    })
}

/// Capacity-only edit result. Refusals and equal targets perform no writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfgSeatEditOutcome {
    Missing,
    Closed,
    Started,
    MissingRole,
    InvalidSeats,
    Shrink,
    Unchanged,
    Updated,
}

/// Increase one existing role in place, with its required audit in the same
/// transaction. Never round-trip post timestamps or replace role/signup rows; the
/// post row only records that its message needs a refresh.
/// Lock order matches metadata/signup/close: post advisory, post row, role row.
pub async fn increase_lfg_seats(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    role_key: &str,
    seats: u8,
    audit: &crate::rsvp::RsvpAudit,
) -> Result<LfgSeatEditOutcome, sqlx::Error> {
    if seats == 0 || seats > super::lfg::MAX_ROLE_SLOTS {
        return Ok(LfgSeatEditOutcome::InvalidSeats);
    }
    if !super::lfg::valid_role_key(role_key) {
        return Ok(LfgSeatEditOutcome::MissingRole);
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg:{guild_id}:{id}"))
        .execute(&mut *tx)
        .await?;
    let row: Option<(String, time::OffsetDateTime)> = sqlx::query_as(
        "SELECT status, starts_at FROM lfg_posts WHERE guild_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(guild_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, starts_at)) = row else {
        return Ok(LfgSeatEditOutcome::Missing);
    };
    if status != "open" {
        return Ok(LfgSeatEditOutcome::Closed);
    }
    let slots: Option<i32> = sqlx::query_scalar(
        "SELECT slots FROM lfg_roles WHERE lfg_id = $1 AND role_key = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(role_key)
    .fetch_optional(&mut *tx)
    .await?;
    // Read the clock after every lock wait, including the role row. Transaction
    // start time can predate admission and must not authorize a late edit.
    if starts_at <= time::OffsetDateTime::now_utc() {
        return Ok(LfgSeatEditOutcome::Started);
    }
    let Some(slots) = slots else {
        return Ok(LfgSeatEditOutcome::MissingRole);
    };
    match i32::from(seats).cmp(&slots) {
        std::cmp::Ordering::Less => return Ok(LfgSeatEditOutcome::Shrink),
        std::cmp::Ordering::Equal => return Ok(LfgSeatEditOutcome::Unchanged),
        std::cmp::Ordering::Greater => {}
    }
    sqlx::query("UPDATE lfg_roles SET slots = $3 WHERE lfg_id = $1 AND role_key = $2")
        .bind(id)
        .bind(role_key)
        .bind(i32::from(seats))
        .execute(&mut *tx)
        .await?;
    if !crate::rsvp_store::insert_audit_row(&mut *tx, audit).await? {
        return Err(sqlx::Error::Protocol(
            "LFG seat audit identity conflict".into(),
        ));
    }
    arm_lfg_message_refresh(&mut tx, id).await?;
    tx.commit().await?;
    Ok(LfgSeatEditOutcome::Updated)
}

/// Save a message ID discovered by recovery sweep. For closed posts (or open posts
/// already awaiting refresh), repair is immediately eligible; for other open posts,
/// atomically arms a delayed verification intent (`verify_open_at`) so an interrupted
/// or lock-contended recovery still verifies and closes a concurrently deleted post
/// without issuing an immediate extra edit on the next tick.
pub async fn save_recovered_lfg_message_id(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    message_id: &str,
    verify_open_at: time::OffsetDateTime,
) -> Result<(), sqlx::Error> {
    let result = sqlx::query(
        "UPDATE lfg_posts
         SET close_refresh_pending = close_refresh_pending OR message_id IS NULL,
             close_refresh_attempts =
                 CASE WHEN message_id IS NOT NULL THEN close_refresh_attempts ELSE 0 END,
             close_refresh_next_at =
                 CASE
                     WHEN message_id IS NOT NULL THEN close_refresh_next_at
                     WHEN status = 'open' AND NOT close_refresh_pending THEN $4
                     ELSE NULL
                 END,
             message_id = $3
         WHERE guild_id = $1 AND id = $2
           AND (message_id IS NULL OR message_id = $3)",
    )
    .bind(guild_id)
    .bind(id)
    .bind(message_id)
    .bind(verify_open_at)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

/// Save an accepted message without replacing roles, signups or a concurrent
/// close. Binding a message to an already-closed row for the first time also
/// re-arms close-refresh repair in the same statement: the saved message may
/// still carry live signup controls, and the no-message refresh may already
/// have settled the original intent. The repair is eligible immediately: the
/// attempts and the wait of a row without a message belong to the search for it,
/// which ends here. Re-saving the same identifier leaves the retry state untouched.
pub async fn save_lfg_message_id(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    message_id: &str,
) -> Result<(), sqlx::Error> {
    let result = sqlx::query(
        "UPDATE lfg_posts
         SET close_refresh_pending = close_refresh_pending
                 OR (status = 'closed' AND message_id IS NULL),
             close_refresh_attempts =
                 CASE WHEN message_id IS NOT NULL THEN close_refresh_attempts ELSE 0 END,
             close_refresh_next_at =
                 CASE WHEN message_id IS NOT NULL THEN close_refresh_next_at END,
             message_id = $3
         WHERE guild_id = $1 AND id = $2
           AND (message_id IS NULL OR message_id = $3)",
    )
    .bind(guild_id)
    .bind(id)
    .bind(message_id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

/// Fetch one post by guild + id (legacy `getLfg`); `None` when missing or
/// fenced to another guild.
pub async fn get_lfg(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
) -> Result<Option<LfgPost>, sqlx::Error> {
    type PostRow = (
        String,
        String,
        String,
        Option<String>,
        String,
        time::OffsetDateTime,
        String,
        String,
        time::OffsetDateTime,
        Option<time::OffsetDateTime>,
    );
    let row: Option<PostRow> = sqlx::query_as(
        "SELECT id, guild_id, channel_id, message_id, title, starts_at, status,
                created_by, created_at, closed_at
         FROM lfg_posts WHERE guild_id = $1 AND id = $2",
    )
    .bind(guild_id)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(
        |(
            id,
            guild_id,
            channel_id,
            message_id,
            title,
            starts_at,
            status,
            created_by,
            created_at,
            closed_at,
        )| {
            let status = LfgStatus::from_stored(&status).unwrap_or(LfgStatus::Closed);
            Ok(LfgPost {
                id,
                guild_id,
                channel_id,
                message_id,
                title,
                starts_at: iso_millis_utc(starts_at),
                status,
                created_by,
                created_at: iso_millis_utc(created_at),
                closed_at: closed_at.map(iso_millis_utc),
            })
        },
    )
    .transpose()
}

/// Read-only projection of host-approved public group openings for one Game Data
/// API game and platform.
///
/// Enforces explicit `game_data_id`, lowercase `platform`, `public_listing = TRUE`,
/// `listing_approved_at IS NOT NULL`, `status = 'open'`, future `starts_at`,
/// valid Discord message snowflake, and positive configured seat count in SQL.
/// Never selects `created_by` or any `lfg_signups.user_id` column, and never
/// mutates posts, roles, or signups. Pass the UTC timestamp sampled when the
/// read begins as `checked_at` so `checkedAt` can never skew into the future.
pub async fn list_public_group_openings(
    pool: &sqlx::PgPool,
    game_id: &str,
    platform: &str,
    checked_at: time::OffsetDateTime,
) -> Result<crate::lfg_opening::GroupOpeningFeed, sqlx::Error> {
    use crate::lfg_opening::{is_valid_platform_slug, project_group_feed, GroupOpeningRecord};
    let platform_slug = platform.trim().to_ascii_lowercase();
    if game_id.trim().is_empty() || !is_valid_platform_slug(&platform_slug) {
        return Ok(crate::lfg_opening::GroupOpeningFeed { data: Vec::new() });
    }
    type OpeningRow = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        time::OffsetDateTime,
        bool,
        Option<time::OffsetDateTime>,
        String,
        i64,
        i64,
    );
    let rows: Vec<OpeningRow> = sqlx::query_as(
        "SELECT p.id, p.guild_id, p.channel_id, p.message_id, p.game_data_id,
                p.platform, p.title, p.starts_at, p.public_listing,
                p.listing_approved_at, p.status,
                COALESCE(r.places, 0)::bigint AS places,
                COALESCE(s.taken, 0)::bigint AS taken
         FROM lfg_posts p
         LEFT JOIN (
             SELECT lfg_id, SUM(slots)::bigint AS places
             FROM lfg_roles
             GROUP BY lfg_id
         ) r ON r.lfg_id = p.id
         LEFT JOIN (
             SELECT lfg_id, COUNT(*)::bigint AS taken
             FROM lfg_signups
             GROUP BY lfg_id
         ) s ON s.lfg_id = p.id
         WHERE p.game_data_id = $1
           AND p.platform = $2
           AND p.public_listing = TRUE
           AND p.listing_approved_at IS NOT NULL
           AND p.status = 'open'
           AND p.message_id ~ '^[0-9]{17,20}$'
           AND p.guild_id ~ '^[0-9]{17,20}$'
           AND p.channel_id ~ '^[0-9]{17,20}$'
           AND isfinite(p.starts_at)
           AND p.starts_at > $3
           AND COALESCE(r.places, 0) >= 1
         ORDER BY p.starts_at ASC, p.id ASC",
    )
    .bind(game_id)
    .bind(&platform_slug)
    .bind(checked_at)
    .fetch_all(pool)
    .await?;
    let checked_at_iso = iso_millis_utc(checked_at);
    let records: Vec<GroupOpeningRecord> = rows
        .into_iter()
        .map(
            |(
                id,
                guild_id,
                channel_id,
                message_id,
                game_data_id,
                platform,
                title,
                starts_at,
                public_listing,
                listing_approved_at,
                status,
                places,
                taken,
            )| GroupOpeningRecord {
                id,
                guild_id,
                channel_id,
                message_id,
                game_id: game_data_id,
                platform,
                title,
                starts_at: iso_millis_utc(starts_at),
                public_listing,
                listing_approved_at: listing_approved_at.map(iso_millis_utc),
                status: LfgStatus::from_stored(&status).unwrap_or(LfgStatus::Closed),
                places,
                taken,
                checked_at: checked_at_iso.clone(),
            },
        )
        .collect();
    Ok(project_group_feed(
        &records,
        game_id,
        &platform_slug,
        checked_at,
    ))
}

/// Read one current-channel keyset page, plus one lookahead, without loading
/// signup/role/member data or taking any mutation/delivery locks. Today's LFG
/// policy has no start-time expiry unless a cutoff is requested. Every
/// visibility, identity and start-time predicate is applied in SQL before LIMIT.
pub async fn list_lfg_channel(
    pool: &sqlx::PgPool,
    guild_id: &str,
    channel_id: &str,
    after: Option<&crate::lfg_list::ListCursor>,
    starts_after: Option<time::OffsetDateTime>,
) -> Result<Vec<crate::lfg_list::ListPost>, sqlx::Error> {
    type ListRow = (String, String, String, Option<i64>, time::OffsetDateTime);
    let rows: Vec<ListRow> = sqlx::query_as(
        "SELECT id, title, message_id,
                CASE WHEN isfinite(starts_at)
                     THEN trunc(extract(epoch FROM starts_at))::bigint END,
                created_at
         FROM lfg_posts
         WHERE guild_id = $1 AND channel_id = $2 AND status = 'open'
           AND message_id ~ '^[1-9][0-9]{0,19}$'
           AND (length(message_id) < 20 OR message_id COLLATE \"C\" <= $5)
           AND isfinite(created_at)
           AND ($6::timestamptz IS NULL OR (isfinite(starts_at) AND starts_at > $6))
           AND ($3::timestamptz IS NULL OR (created_at, id) > ($3, $4))
         ORDER BY created_at ASC, id ASC LIMIT 6",
    )
    .bind(guild_id)
    .bind(channel_id)
    .bind(after.map(|cursor| cursor.created_at))
    .bind(after.map(|cursor| cursor.id.as_str()))
    .bind(u64::MAX.to_string())
    .bind(starts_after)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, title, message_id, starts_at, created_at)| crate::lfg_list::ListPost {
                id,
                title,
                message_id,
                starts_at,
                created_at,
            },
        )
        .collect())
}

/// Delete a post (cascades to roles + signups). Legacy `deleteLfg`: the
/// failed-post path removes fenced durable state after an unreconciled
/// Discord error.
pub async fn delete_lfg(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM lfg_posts WHERE guild_id = $1 AND id = $2")
        .bind(guild_id)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Close the open posts whose message was deleted and return how many. The
/// message is gone, so this owes no edit. A sign-up that is saved at the same
/// moment stays in the closed post, as it does with [`close_lfg`].
pub async fn close_deleted_lfg_posts(
    pool: &sqlx::PgPool,
    guild_id: &str,
    channel_id: &str,
    message_ids: &[String],
    closed_at: &str,
) -> Result<u64, sqlx::Error> {
    if message_ids.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    // Creation holds the runtime lock until it saves Discord's reply. Include
    // unbound posts, then recheck the IDs in a fresh snapshot after locking.
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM lfg_posts
          WHERE guild_id = $1 AND channel_id = $2 AND status = 'open'
            AND (message_id IS NULL OR message_id = ANY($3))
          ORDER BY id",
    )
    .bind(guild_id)
    .bind(channel_id)
    .bind(message_ids)
    .fetch_all(&mut *tx)
    .await?;
    if ids.is_empty() {
        return Ok(0);
    }
    // Same order as creation and signup. Bulk deletions lock posts in ID order.
    for prefix in ["lfg-runtime", "lfg"] {
        for id in &ids {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("{prefix}:{guild_id}:{id}"))
                .execute(&mut *tx)
                .await?;
        }
    }
    let result = sqlx::query(
        "UPDATE lfg_posts
         SET status = 'closed', closed_at = $1::timestamptz,
             close_refresh_pending = FALSE, close_refresh_attempts = 0,
             close_refresh_next_at = NULL
         WHERE guild_id = $2 AND channel_id = $3 AND message_id = ANY($4)
           AND id = ANY($5) AND status = 'open'",
    )
    .bind(closed_at)
    .bind(guild_id)
    .bind(channel_id)
    .bind(message_ids)
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

/// Roles in position order (legacy `listLfgRoles`).
pub async fn list_lfg_roles(pool: &sqlx::PgPool, id: &str) -> Result<Vec<LfgRole>, sqlx::Error> {
    let rows: Vec<(String, String, String, i32, i32)> = sqlx::query_as(
        "SELECT lfg_id, role_key, label, slots, position
         FROM lfg_roles WHERE lfg_id = $1 ORDER BY position",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(lfg_id, role_key, label, slots, position)| {
            Ok(LfgRole {
                lfg_id,
                role_key,
                label,
                slots: decode_range("slots", slots)?,
                position: usize::try_from(position).map_err(|e| {
                    sqlx::Error::Decode(Box::new(ColumnRange {
                        column: "position",
                        source: e,
                    }))
                })?,
            })
        })
        .collect()
}

/// Signups in join order (legacy `listLfgSignups`).
pub async fn list_lfg_signups(
    pool: &sqlx::PgPool,
    id: &str,
) -> Result<Vec<LfgSignup>, sqlx::Error> {
    let rows: Vec<(String, String, String, time::OffsetDateTime)> = sqlx::query_as(
        "SELECT lfg_id, user_id, role_key, joined_at
         FROM lfg_signups WHERE lfg_id = $1 ORDER BY joined_at, user_id",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(lfg_id, user_id, role_key, joined_at)| LfgSignup {
            lfg_id,
            user_id,
            role_key,
            joined_at: iso_millis_utc(joined_at),
        })
        .collect())
}

/// Signup transaction (legacy `signupLfg`): advisory-lock the post, read
/// status/role/current-signup/fill, adjudicate via
/// [`adjudicate_signup`], and upsert only on joined/moved. The `used` count
/// excludes the requesting user, so switching roles can never self-block.
pub async fn signup_lfg(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    role_key: &str,
    user_id: &str,
    joined_at: &str,
) -> Result<SignupOutcome, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg:{guild_id}:{id}"))
        .execute(&mut *tx)
        .await?;
    let post: Option<(String,)> = sqlx::query_as(
        "SELECT CASE WHEN starts_at <= $3::timestamptz THEN 'closed' ELSE status END
             FROM lfg_posts WHERE guild_id = $1 AND id = $2",
    )
    .bind(guild_id)
    .bind(id)
    .bind(joined_at)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status,)) = post else {
        tx.commit().await?;
        return Ok(SignupOutcome::Missing);
    };
    let status = LfgStatus::from_stored(&status).unwrap_or(LfgStatus::Closed);
    let role: Option<(i32,)> =
        sqlx::query_as("SELECT slots FROM lfg_roles WHERE lfg_id = $1 AND role_key = $2")
            .bind(id)
            .bind(role_key)
            .fetch_optional(&mut *tx)
            .await?;
    let slots = role
        .map(|(slots,)| decode_range("slots", slots))
        .transpose()?;
    let existing: Option<(String,)> =
        sqlx::query_as("SELECT role_key FROM lfg_signups WHERE lfg_id = $1 AND user_id = $2")
            .bind(id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let used: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM lfg_signups WHERE lfg_id = $1 AND role_key = $2 AND user_id <> $3",
    )
    .bind(id)
    .bind(role_key)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    let outcome = adjudicate_signup(
        true,
        status,
        slots,
        existing.as_ref().map(|(key,)| key.as_str()),
        role_key,
        used.0.max(0) as u64,
    );
    if matches!(outcome, SignupOutcome::Joined | SignupOutcome::Moved)
        && existing.as_ref().map(|(key,)| key.as_str()) != Some(role_key)
    {
        sqlx::query(
            "INSERT INTO lfg_signups (lfg_id, user_id, role_key, joined_at)
             VALUES ($1, $2, $3, $4::timestamptz)
             ON CONFLICT (lfg_id, user_id) DO UPDATE SET
               role_key = excluded.role_key, joined_at = excluded.joined_at",
        )
        .bind(id)
        .bind(user_id)
        .bind(role_key)
        .bind(joined_at)
        .execute(&mut *tx)
        .await?;
        arm_lfg_message_refresh(&mut tx, id).await?;
    } else if outcome == SignupOutcome::Joined {
        // A returning member whose member_join was missed can confirm their
        // existing seat by selecting the same role again. Renew joined_at only
        // when a recorded leave would otherwise free this seat and this click
        // is strictly after that leave, so normal repeat clicks and stale
        // replays leave joined_at, tuple state and queue order untouched.
        let renewed = sqlx::query(
            "UPDATE lfg_signups s
             SET joined_at = $3::timestamptz
             FROM members m
             WHERE s.lfg_id = $1 AND s.user_id = $2
               AND m.guild_id = $4 AND m.member_id = s.user_id
               AND m.left_at >= s.joined_at
               AND $3::timestamptz > m.left_at",
        )
        .bind(id)
        .bind(user_id)
        .bind(joined_at)
        .bind(guild_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if renewed > 0 {
            arm_lfg_message_refresh(&mut tx, id).await?;
        }
    }
    tx.commit().await?;
    Ok(outcome)
}

/// Leave a post (legacy `leaveLfg`); `false` when the user was not signed up.
pub async fn leave_lfg(pool: &sqlx::PgPool, id: &str, user_id: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query("DELETE FROM lfg_signups WHERE lfg_id = $1 AND user_id = $2")
        .bind(id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let removed = result.rows_affected() > 0;
    if removed {
        arm_lfg_message_refresh(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(removed)
}

/// Record, in the transaction that changes what a post shows (its roster, title,
/// time or seats), that the saved message does not show it yet. The edit that
/// follows clears this. After a crash or a failed edit the lifecycle worker
/// finds it and edits the message instead.
/// Shares the `close_refresh_*` columns with [`close_lfg`]: a post has one
/// message, and one edit shows all of its saved state. A backoff that is already
/// running is kept, so further changes cannot speed up a failing repair.
async fn arm_lfg_message_refresh(tx: &mut sqlx::PgConnection, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE lfg_posts SET close_refresh_pending = TRUE WHERE id = $1")
        .bind(id)
        .execute(tx)
        .await?;
    Ok(())
}

/// Arm durable message repair for an open post whose initial recovery edit failed
/// transiently. Call under the post's runtime lock.
pub async fn arm_open_lfg_refresh(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg:{guild_id}:{id}"))
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE lfg_posts
         SET close_refresh_pending = TRUE,
             close_refresh_next_at = NULL
         WHERE guild_id = $1 AND id = $2 AND status = 'open' AND message_id IS NOT NULL",
    )
    .bind(guild_id)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Free the seats that people who have left the server still hold on an open
/// post that has not started. Whoever signed up after that leave is back, so
/// their seat stays. Call this under the post's runtime lock: a refresh that
/// already read the old roster would otherwise settle this edit.
pub async fn free_departed_lfg_seats(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    now: time::OffsetDateTime,
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg:{guild_id}:{id}"))
        .execute(&mut *tx)
        .await?;
    let freed = sqlx::query(
        "DELETE FROM lfg_signups s USING lfg_posts p, members m
         WHERE p.guild_id = $1 AND p.id = $2 AND p.status = 'open' AND p.starts_at > $3
           AND s.lfg_id = p.id AND m.guild_id = p.guild_id AND m.member_id = s.user_id
           AND m.left_at >= s.joined_at",
    )
    .bind(guild_id)
    .bind(id)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if freed > 0 {
        arm_lfg_message_refresh(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(freed)
}

/// Close a post (legacy `closeLfg`): open-only update, so a second close
/// reports `false` (`already_closed_or_missing`). A successful transition
/// also arms the close-refresh retry state in the same statement, so a later
/// failed PATCH or restart still leaves a durable repair intent behind; the
/// lifecycle worker clears it only on a confirmed edit or a definitive
/// Unknown Message outcome.
pub async fn close_lfg(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    closed_at: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg:{guild_id}:{id}"))
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query(
        "UPDATE lfg_posts
         SET status = 'closed', closed_at = $1::timestamptz,
             close_refresh_pending = TRUE, close_refresh_attempts = 0,
             close_refresh_next_at = NULL
         WHERE guild_id = $2 AND id = $3 AND status = 'open'",
    )
    .bind(closed_at)
    .bind(guild_id)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Durable retry state for the message of one post: whether its last close,
/// join, leave or edit still needs a confirmed PATCH, how many attempts ran, and
/// when the next attempt is eligible (`None` means now). Historical rows predate
/// the columns and read back not pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseRefreshState {
    pub pending: bool,
    pub attempts: i32,
    pub next_at: Option<time::OffsetDateTime>,
}

/// Read the retry state for one fenced post; `None` when the post is missing
/// or fenced to another guild.
pub async fn get_lfg_close_refresh(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
) -> Result<Option<CloseRefreshState>, sqlx::Error> {
    let row: Option<(bool, i32, Option<time::OffsetDateTime>)> = sqlx::query_as(
        "SELECT close_refresh_pending, close_refresh_attempts, close_refresh_next_at
         FROM lfg_posts WHERE guild_id = $1 AND id = $2",
    )
    .bind(guild_id)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(pending, attempts, next_at)| CloseRefreshState {
        pending,
        attempts,
        next_at,
    }))
}

/// Clear the retry state after a confirmed edit, a definitive Unknown Message
/// outcome, or when a closed post has no saved message to repair. Never touches
/// the status, roster or audit history.
pub async fn clear_lfg_close_refresh(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE lfg_posts
         SET close_refresh_pending = FALSE, close_refresh_attempts = 0,
             close_refresh_next_at = NULL
         WHERE guild_id = $1 AND id = $2 AND close_refresh_pending",
    )
    .bind(guild_id)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Defer the next attempt after a retryable failure, recording the grown
/// attempt count and the next eligible instant. The row stays pending; only
/// [`clear_lfg_close_refresh`] settles it.
pub async fn defer_lfg_close_refresh(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    attempts: i32,
    next_at: time::OffsetDateTime,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE lfg_posts
         SET close_refresh_attempts = $3, close_refresh_next_at = $4
         WHERE guild_id = $1 AND id = $2 AND close_refresh_pending",
    )
    .bind(guild_id)
    .bind(id)
    .bind(attempts)
    .bind(next_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Put a post whose message was not found yet behind the others that the sweep
/// has work for. The search goes on at `next_at`, after so many `unclear` answers in
/// all. A worker that knows less takes nothing back. Without effect once somebody has
/// saved the message.
pub async fn defer_lfg_search(
    pool: &sqlx::PgPool,
    guild_id: &str,
    id: &str,
    unclear: i32,
    next_at: time::OffsetDateTime,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE lfg_posts
         SET close_refresh_attempts = GREATEST(close_refresh_attempts, $3),
             close_refresh_next_at = GREATEST(close_refresh_next_at, $4)
         WHERE guild_id = $1 AND id = $2 AND message_id IS NULL
           AND (status = 'open' OR close_refresh_pending)",
    )
    .bind(guild_id)
    .bind(id)
    .bind(unclear)
    .bind(next_at)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lfg::{parse_role_spec, spec_roles};

    /// Only the agent test host or the ephemeral CI service container.
    /// Never accept an application database URL or inherited credentials.
    /// CI shares the single `agent_test` service database with the gateway
    /// suite (which asserts that database name); tests stay isolated through
    /// unique post IDs plus per-test cleanup.
    fn test_database_url() -> &'static str {
        if std::env::var("TWO_LFG_TESTDB_CI").as_deref() == Ok("1") {
            "postgres://agent_test@127.0.0.1:5432/agent_test"
        } else {
            "postgres://agent_test@agent-testdb:5432/two_bot_test_tog10084"
        }
    }

    async fn test_pool() -> sqlx::PgPool {
        let pool = sqlx::PgPool::connect(test_database_url())
            .await
            .expect("agent-testdb reachable");
        sqlx::migrate!("../cutover/migrations")
            .run(&pool)
            .await
            .expect("migrations apply");
        pool
    }

    fn test_post(id: &str) -> LfgPost {
        LfgPost {
            id: id.to_owned(),
            guild_id: "111111111111111111".to_owned(),
            channel_id: "222222222222222222".to_owned(),
            message_id: None,
            title: "Friday raid".to_owned(),
            starts_at: "2026-09-11T20:00:00.000Z".to_owned(),
            status: LfgStatus::Open,
            created_by: "444444444444444444".to_owned(),
            created_at: "2026-09-10T10:00:00.000Z".to_owned(),
            closed_at: None,
        }
    }

    fn test_roles(id: &str) -> Vec<LfgRole> {
        spec_roles(
            id,
            &parse_role_spec("tank:Tank:1,dps:DPS:1").expect("parses"),
        )
    }

    async fn reset(pool: &sqlx::PgPool, id: &str) {
        sqlx::query("DELETE FROM lfg_posts WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .expect("cleanup");
    }

    /// Mirrors legacy `LFG role slots reject overflow and let a member move
    /// atomically`: overflow refused, same-role re-signup joins, switching
    /// roles moves, and the signup list reflects the move.
    #[tokio::test]
    async fn slots_reject_overflow_and_moves_are_atomic() {
        let pool = test_pool().await;
        let id = "lfg-store-overflow";
        reset(&pool, id).await;
        let mut post = test_post(id);
        let roles = test_roles(id);
        put_lfg(&pool, &post, &roles, true).await.expect("insert");

        post.message_id = Some("333333333333333333".to_owned());
        put_lfg(&pool, &post, &[], false).await.expect("re-save");
        assert_eq!(
            list_lfg_roles(&pool, id).await.expect("roles").len(),
            2,
            "re-save without replace keeps roles"
        );

        let join = |role: &'static str, user: &'static str| {
            signup_lfg(
                &pool,
                &post.guild_id,
                id,
                role,
                user,
                "2026-09-10T11:00:00.000Z",
            )
        };
        assert_eq!(
            join("tank", "u1").await.expect("signup"),
            SignupOutcome::Joined
        );
        assert_eq!(
            join("tank", "u2").await.expect("signup"),
            SignupOutcome::Full
        );
        assert_eq!(
            signup_lfg(
                &pool,
                &post.guild_id,
                id,
                "tank",
                "u1",
                "2026-09-10T12:00:00Z"
            )
            .await
            .expect("repeat signup"),
            SignupOutcome::Joined
        );
        assert_eq!(
            list_lfg_signups(&pool, id).await.expect("signups")[0].joined_at,
            "2026-09-10T11:00:00.000Z"
        );
        assert_eq!(
            join("dps", "u1").await.expect("signup"),
            SignupOutcome::Moved
        );
        let signups = list_lfg_signups(&pool, id).await.expect("signups");
        assert_eq!(
            signups
                .iter()
                .map(|s| (s.user_id.as_str(), s.role_key.as_str()))
                .collect::<Vec<_>>(),
            [("u1", "dps")]
        );
        assert!(leave_lfg(&pool, id, "u1").await.expect("leave"));
        assert!(!leave_lfg(&pool, id, "u1").await.expect("repeat leave"));
        assert!(list_lfg_signups(&pool, id)
            .await
            .expect("signups")
            .is_empty());
        assert_eq!(
            join("tank", "u2").await.expect("signup"),
            SignupOutcome::Joined
        );
        reset(&pool, id).await;
    }

    /// Mirrors legacy `closing an LFG disables future signups`: close locks
    /// the post, the second close reports false, and unknown roles/posts
    /// answer missing.
    #[tokio::test]
    async fn close_locks_signups_and_second_close_is_false() {
        let pool = test_pool().await;
        let id = "lfg-store-close";
        reset(&pool, id).await;
        let post = test_post(id);
        put_lfg(&pool, &post, &test_roles(id), true)
            .await
            .expect("insert");

        assert_eq!(
            signup_lfg(
                &pool,
                &post.guild_id,
                "no-such-post",
                "tank",
                "u1",
                "2026-09-10T11:00:00.000Z"
            )
            .await
            .expect("signup"),
            SignupOutcome::Missing
        );
        assert_eq!(
            signup_lfg(
                &pool,
                &post.guild_id,
                id,
                "nope",
                "u1",
                "2026-09-10T11:00:00.000Z"
            )
            .await
            .expect("signup"),
            SignupOutcome::Missing
        );
        assert!(!leave_lfg(&pool, id, "ghost").await.expect("leave"));

        assert!(
            close_lfg(&pool, &post.guild_id, id, "2026-09-10T12:00:00.000Z")
                .await
                .expect("close")
        );
        assert!(
            !close_lfg(&pool, &post.guild_id, id, "2026-09-10T12:00:00.000Z")
                .await
                .expect("close")
        );
        assert_eq!(
            signup_lfg(
                &pool,
                &post.guild_id,
                id,
                "tank",
                "u1",
                "2026-09-10T13:00:00.000Z"
            )
            .await
            .expect("signup"),
            SignupOutcome::Closed
        );
        let stored = get_lfg(&pool, &post.guild_id, id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(stored.status, LfgStatus::Closed);
        assert_eq!(
            stored.closed_at.as_deref(),
            Some("2026-09-10T12:00:00.000Z")
        );
        reset(&pool, id).await;
    }

    #[tokio::test]
    async fn simultaneous_signups_cannot_overfill() {
        let pool = test_pool().await;
        let id = "lfg-store-concurrent";
        reset(&pool, id).await;
        let post = test_post(id);
        put_lfg(&pool, &post, &test_roles(id), true)
            .await
            .expect("insert");
        let (first, second) = tokio::join!(
            signup_lfg(
                &pool,
                &post.guild_id,
                id,
                "tank",
                "u1",
                "2026-09-10T11:00:00Z"
            ),
            signup_lfg(
                &pool,
                &post.guild_id,
                id,
                "tank",
                "u2",
                "2026-09-10T11:00:00Z"
            ),
        );
        let outcomes = [first.expect("first"), second.expect("second")];
        assert_eq!(
            outcomes
                .iter()
                .filter(|&&o| o == SignupOutcome::Joined)
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|&&o| o == SignupOutcome::Full)
                .count(),
            1
        );
        assert_eq!(list_lfg_signups(&pool, id).await.expect("signups").len(), 1);
        reset(&pool, id).await;
    }

    /// Round trip: post fields (incl. timestamps) survive Postgres, roles
    /// come back in position order, the guild fence holds, and deletes
    /// cascade.
    #[tokio::test]
    async fn post_round_trips_and_fence_holds() {
        let pool = test_pool().await;
        let id = "lfg-store-roundtrip";
        reset(&pool, id).await;
        let post = test_post(id);
        put_lfg(&pool, &post, &test_roles(id), true)
            .await
            .expect("insert");

        let stored = get_lfg(&pool, &post.guild_id, id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(stored, post);
        assert_eq!(
            get_lfg(&pool, "999999999999999999", id).await.expect("get"),
            None
        );
        assert!(!delete_lfg(&pool, "999999999999999999", id)
            .await
            .expect("delete"));

        let mut foreign_post = post.clone();
        foreign_post.guild_id = "999999999999999999".to_owned();
        let foreign_roles = spec_roles(id, &parse_role_spec("other:Other:2").expect("parses"));
        assert!(put_lfg(&pool, &foreign_post, &foreign_roles, true)
            .await
            .is_err());
        assert_eq!(
            get_lfg(&pool, &post.guild_id, id).await.expect("get"),
            Some(post.clone())
        );
        let roles = list_lfg_roles(&pool, id).await.expect("roles");
        assert_eq!(
            roles
                .iter()
                .map(|r| (r.role_key.as_str(), r.position))
                .collect::<Vec<_>>(),
            [("tank", 0), ("dps", 1)]
        );

        assert!(leave_lfg(&pool, id, "nobody").await.is_ok());
        assert!(delete_lfg(&pool, &post.guild_id, id).await.expect("delete"));
        assert_eq!(get_lfg(&pool, &post.guild_id, id).await.expect("get"), None);
        assert!(list_lfg_roles(&pool, id).await.expect("roles").is_empty());
    }

    #[tokio::test]
    async fn public_group_openings_enforces_approval_constraints_and_leaves_signups_unchanged() {
        use crate::lfg_opening::{select_group_opening, GroupOpening};
        let pool = test_pool().await;
        let ids = [
            "lfg-open-legacy",
            "lfg-open-private",
            "lfg-open-withdrawn",
            "lfg-open-closed",
            "lfg-open-started",
            "lfg-open-full",
            "lfg-open-ok",
        ];
        for id in ids {
            reset(&pool, id).await;
        }
        let game = "gda_test_3955";
        let now = time::OffsetDateTime::from_unix_timestamp(1_798_891_200).unwrap();
        let insert_post =
            |id: &'static str, title: &'static str, starts: &'static str, status: &'static str| {
                let mut p = test_post(id);
                p.message_id = Some("333333333333333333".to_owned());
                p.title = title.to_owned();
                p.starts_at = starts.to_owned();
                p.status = LfgStatus::from_stored(status).unwrap();
                p
            };
        let approve = |id: &'static str, approved_at: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "UPDATE lfg_posts
                     SET game_data_id = $2, platform = 'pc', public_listing = TRUE,
                         listing_approved_at = $3::timestamptz
                     WHERE id = $1",
                )
                .bind(id)
                .bind(game)
                .bind(approved_at)
                .execute(&pool)
                .await
                .expect("approve");
            }
        };

        // Existing/default post stays unlisted even when title matches game & platform.
        put_lfg(
            &pool,
            &insert_post(
                "lfg-open-legacy",
                "gda_test_3955 pc raid",
                "2027-01-02T14:00:00Z",
                "open",
            ),
            &test_roles("lfg-open-legacy"),
            true,
        )
        .await
        .expect("insert legacy");

        // DB constraint rejects public_listing = TRUE without game_data_id/platform/approval.
        let invalid = sqlx::query("UPDATE lfg_posts SET public_listing = TRUE WHERE id = $1")
            .bind("lfg-open-legacy")
            .execute(&pool)
            .await;
        assert!(
            invalid.is_err(),
            "public listing without approval metadata must fail"
        );

        // Private post with metadata but public_listing = FALSE.
        put_lfg(
            &pool,
            &insert_post(
                "lfg-open-private",
                "Private raid",
                "2027-01-02T14:00:00Z",
                "open",
            ),
            &test_roles("lfg-open-private"),
            true,
        )
        .await
        .expect("insert private");
        sqlx::query(
            "UPDATE lfg_posts SET game_data_id = $2, platform = 'pc', public_listing = FALSE
             WHERE id = $1",
        )
        .bind("lfg-open-private")
        .bind(game)
        .execute(&pool)
        .await
        .expect("set private metadata");

        // Withdrawn post (approved then withdrawn).
        put_lfg(
            &pool,
            &insert_post(
                "lfg-open-withdrawn",
                "Withdrawn raid",
                "2027-01-02T14:00:00Z",
                "open",
            ),
            &test_roles("lfg-open-withdrawn"),
            true,
        )
        .await
        .expect("insert withdrawn");
        approve("lfg-open-withdrawn", "2027-01-02T11:00:00Z").await;
        sqlx::query(
            "UPDATE lfg_posts SET public_listing = FALSE, listing_approved_at = NULL WHERE id = $1",
        )
        .bind("lfg-open-withdrawn")
        .execute(&pool)
        .await
        .expect("withdraw");

        // Closed and started approved posts disappear.
        for (id, starts, status) in [
            ("lfg-open-closed", "2027-01-02T14:00:00Z", "closed"),
            ("lfg-open-started", "2027-01-02T12:00:00Z", "open"),
        ] {
            put_lfg(
                &pool,
                &insert_post(id, id, starts, status),
                &test_roles(id),
                true,
            )
            .await
            .expect("insert");
            approve(id, "2027-01-02T11:00:00Z").await;
        }

        // Earlier full group + later open group.
        put_lfg(
            &pool,
            &insert_post("lfg-open-full", "Full raid", "2027-01-02T13:00:00Z", "open"),
            &test_roles("lfg-open-full"),
            true,
        )
        .await
        .expect("insert full");
        approve("lfg-open-full", "2027-01-02T11:00:00Z").await;
        signup_lfg(
            &pool,
            "111111111111111111",
            "lfg-open-full",
            "tank",
            "member-1",
            "2027-01-02T11:10:00Z",
        )
        .await
        .expect("signup 1");
        signup_lfg(
            &pool,
            "111111111111111111",
            "lfg-open-full",
            "dps",
            "member-2",
            "2027-01-02T11:11:00Z",
        )
        .await
        .expect("signup 2");

        put_lfg(
            &pool,
            &insert_post("lfg-open-ok", "Open raid", "2027-01-02T15:00:00Z", "open"),
            &test_roles("lfg-open-ok"),
            true,
        )
        .await
        .expect("insert ok");
        approve("lfg-open-ok", "2027-01-02T11:00:00Z").await;
        signup_lfg(
            &pool,
            "111111111111111111",
            "lfg-open-ok",
            "tank",
            "member-3",
            "2027-01-02T11:12:00Z",
        )
        .await
        .expect("signup 3");

        let signups_before = list_lfg_signups(&pool, "lfg-open-ok")
            .await
            .expect("before");
        let feed = list_public_group_openings(&pool, game, "pc", now)
            .await
            .expect("list openings");
        let signups_after = list_lfg_signups(&pool, "lfg-open-ok").await.expect("after");
        assert_eq!(
            signups_after, signups_before,
            "read must leave signups unchanged"
        );

        let returned_ids: Vec<&str> = feed.data.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(returned_ids, ["lfg-open-full", "lfg-open-ok"]);
        let raw_json = serde_json::to_string(&feed).expect("serialize");
        for (label, forbidden) in [
            ("signup_1", "member-1"),
            ("signup_2", "member-2"),
            ("signup_3", "member-3"),
            ("creator", "444444444444444444"),
        ] {
            assert!(!raw_json.contains(forbidden), "leaked {label} identity");
        }

        // Open group wins over earlier full group.
        assert!(matches!(
            select_group_opening(&feed, game, "PC", now),
            GroupOpening::Open { ref id, places: 2, open: 1, .. } if id == "lfg-open-ok"
        ));
        // Full-only feed loses its join link.
        let full_only = crate::lfg_opening::GroupOpeningFeed {
            data: feed.data.iter().take(1).cloned().collect(),
        };
        let full_json = serde_json::to_value(select_group_opening(&full_only, game, "PC", now))
            .expect("serialize full");
        assert_eq!(full_json["state"], "full");
        assert!(full_json.get("destination").is_none());

        for id in ids {
            reset(&pool, id).await;
        }
    }
}

//! Resumable per-family backfill cursors (TOG-22852 AC4).
//!
//! A crash must never restart a window from zero: each endpoint family
//! checkpoints its opaque Discord pagination cursor via
//! [`put_backfill_cursor`], and the worker resumes via
//! [`get_backfill_cursor`] on boot. An untouched family has no row —
//! [`get_backfill_cursor`] returns `None` (resume-from-start), never a
//! synthesized zero cursor.
//!
//! Privacy fence (hard, same as event-store S1): rows carry ids, cursors and
//! timestamps only (`family`, `cursor`, `updated_at`). No message bodies, no
//! custom-status text, no payload columns. Both the Rust validation below and
//! the SQL `CHECK` in `0408_backfill_cursors.sql` refuse empty/zero cursors,
//! so a zero restart can never be persisted.
//!
//! The SQL here is byte-for-byte the SQL the
//! `crates/store/tests/backfill_cursors.rs` acceptance target uses, so the
//! wrapper and the tests can never drift apart.

use sqlx::{Pool, Postgres};

/// The nine backfill families from the TOG-22852 plan.
pub const BACKFILL_FAMILIES: &[&str] = &[
    "audit",
    "members",
    "history",
    "event_users",
    "reactions",
    "pins",
    "bans",
    "invites",
    "onboarding",
];

/// True when `family` is a known backfill family.
#[must_use]
pub fn is_backfill_family(family: &str) -> bool {
    BACKFILL_FAMILIES.contains(&family)
}

/// Upsert SQL, byte-for-byte the acceptance target's `put`.
const PUT_SQL: &str = "INSERT INTO backfill_cursors (family, cursor, updated_at)
         VALUES ($1, $2, now())
         ON CONFLICT (family) DO UPDATE
           SET cursor = excluded.cursor, updated_at = now()";

/// Read SQL, byte-for-byte the acceptance target's `get`.
const GET_SQL: &str = "SELECT cursor FROM backfill_cursors WHERE family = $1";

/// Cursor-store failure: a database error, or a cursor that fails
/// validation. Validation runs before any SQL, so an invalid write never
/// touches the database.
///
/// Fail closed: the `Db` variant keeps its `sqlx::Error` payload (the
/// frozen acceptance suite constructs it directly, and `?` conversions need
/// the `From` impl), but its `Display`, `Debug` and `source()` never touch
/// it, so no SQLSTATE, message, connection URL or statement detail can
/// surface through error formatting. Structured callers that need a failure
/// token use their own fixed `db_class`/`db_cause` values, never this
/// error's text.
pub enum BackfillCursorError {
    Db(sqlx::Error),
    Invalid(&'static str),
}

impl std::fmt::Display for BackfillCursorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(_) => write!(f, "backfill cursor database error: database error"),
            Self::Invalid(reason) => write!(f, "invalid backfill cursor: {reason}"),
        }
    }
}

impl std::fmt::Debug for BackfillCursorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(_) => write!(f, "Db"),
            Self::Invalid(reason) => write!(f, "Invalid({reason:?})"),
        }
    }
}

impl std::error::Error for BackfillCursorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        None
    }
}

impl From<sqlx::Error> for BackfillCursorError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// Checkpoint `family`'s cursor. Overwrites any previous cursor for the
/// family and stamps `updated_at`; other families are untouched. Refuses
/// unknown families and empty/zero cursors before any SQL.
pub async fn put_backfill_cursor(
    pool: &Pool<Postgres>,
    family: &str,
    cursor: &str,
) -> Result<(), BackfillCursorError> {
    if !is_backfill_family(family) {
        return Err(BackfillCursorError::Invalid("unknown backfill family"));
    }
    if cursor.is_empty() || cursor == "0" {
        return Err(BackfillCursorError::Invalid(
            "cursor must be a non-zero opaque id",
        ));
    }
    sqlx::query(PUT_SQL)
        .bind(family)
        .bind(cursor)
        .execute(pool)
        .await?;
    Ok(())
}

/// The durable cursor for `family`: the last checkpoint
/// [`put_backfill_cursor`] committed. `None` means the family never
/// checkpointed — resume from the start, not from zero. The read path takes
/// any family name verbatim so a new family reads as cursorless instead of
/// failing.
pub async fn get_backfill_cursor(
    pool: &Pool<Postgres>,
    family: &str,
) -> Result<Option<String>, BackfillCursorError> {
    let cursor: Option<String> = sqlx::query_scalar(GET_SQL)
        .bind(family)
        .fetch_optional(pool)
        .await?;
    Ok(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_error_display_and_debug_hide_sqlx_text() {
        let err: BackfillCursorError =
            sqlx::Error::InvalidArgument("fixture member display name".into()).into();
        for shown in [err.to_string(), format!("{err:?}")] {
            assert!(!shown.contains("fixture"), "{shown}");
        }
        assert!(std::error::Error::source(&err).is_none());
    }
}

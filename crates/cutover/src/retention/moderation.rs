use std::collections::{BTreeMap, BTreeSet};

use sqlx::PgPool;
use time::OffsetDateTime;

use super::windows::{utc_month_bound_from, V12Cutover, SAFETY_MONTHS};
use super::RetentionMode;

const BATCH_PER_TABLE: u32 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimestampStorage {
    Timestamptz,
    Text,
}

impl TimestampStorage {
    const fn pg_data_type(self) -> &'static str {
        match self {
            Self::Timestamptz => "timestamp with time zone",
            Self::Text => "text",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequiredTimestampCol {
    name: &'static str,
    storage: TimestampStorage,
}

impl RequiredTimestampCol {
    const fn timestamptz(name: &'static str) -> Self {
        Self {
            name,
            storage: TimestampStorage::Timestamptz,
        }
    }

    const fn text(name: &'static str) -> Self {
        Self {
            name,
            storage: TimestampStorage::Text,
        }
    }

    const fn as_col(self) -> TimestampCol {
        TimestampCol {
            name: self.name,
            storage: self.storage,
            nullable: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimestampCol {
    name: &'static str,
    storage: TimestampStorage,
    nullable: bool,
}

impl TimestampCol {
    const fn nullable_timestamptz(name: &'static str) -> Self {
        Self {
            name,
            storage: TimestampStorage::Timestamptz,
            nullable: true,
        }
    }

    const fn nullable_text(name: &'static str) -> Self {
        Self {
            name,
            storage: TimestampStorage::Text,
            nullable: true,
        }
    }

    fn cast_sql(self) -> String {
        match self.storage {
            TimestampStorage::Timestamptz => self.name.to_owned(),
            TimestampStorage::Text => format!("{}::timestamptz", self.name),
        }
    }

    fn validity_sql(self) -> Option<String> {
        match (self.storage, self.nullable) {
            (TimestampStorage::Timestamptz, _) => None,
            (TimestampStorage::Text, false) => {
                Some(format!("pg_input_is_valid({}, 'timestamptz')", self.name))
            }
            (TimestampStorage::Text, true) => Some(format!(
                "({0} IS NULL OR pg_input_is_valid({0}, 'timestamptz'))",
                self.name
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgeAnchor {
    Single(RequiredTimestampCol),
    CreatedOrCompleted {
        created: RequiredTimestampCol,
        completed: TimestampCol,
    },
}

impl AgeAnchor {
    fn time_sql(self) -> String {
        match self {
            Self::Single(col) => col.as_col().cast_sql(),
            // PostgreSQL GREATEST ignores NULL, so a settled row with NULL completion ages from creation.
            Self::CreatedOrCompleted { created, completed } => format!(
                "GREATEST({}, {})",
                created.as_col().cast_sql(),
                completed.cast_sql()
            ),
        }
    }

    fn columns(self) -> Vec<TimestampCol> {
        match self {
            Self::Single(col) => vec![col.as_col()],
            Self::CreatedOrCompleted { created, completed } => vec![created.as_col(), completed],
        }
    }

    fn contains(self, column: &str) -> bool {
        match self {
            Self::Single(col) => col.name == column,
            Self::CreatedOrCompleted { created, completed } => {
                created.name == column || completed.name == column
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NonAnchorReason {
    ExternalOrigin,
    ImmutableInsertMirror,
    ScheduledTarget,
    TransientLease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NonAnchorTimestamp {
    col: TimestampCol,
    reason: NonAnchorReason,
}

impl NonAnchorTimestamp {
    const fn external_origin(col: RequiredTimestampCol) -> Self {
        Self {
            col: col.as_col(),
            reason: NonAnchorReason::ExternalOrigin,
        }
    }

    const fn insert_mirror(col: RequiredTimestampCol) -> Self {
        Self {
            col: col.as_col(),
            reason: NonAnchorReason::ImmutableInsertMirror,
        }
    }

    const fn scheduled_target(col: RequiredTimestampCol) -> Self {
        Self {
            col: col.as_col(),
            reason: NonAnchorReason::ScheduledTarget,
        }
    }

    const fn transient_lease(col: TimestampCol) -> Self {
        Self {
            col,
            reason: NonAnchorReason::TransientLease,
        }
    }
}

struct SafetyExpiry {
    table: &'static str,
    anchor: AgeAnchor,
    cooldown: Option<TimestampCol>,
    non_anchors: &'static [NonAnchorTimestamp],
    settled: &'static str,
}

impl SafetyExpiry {
    fn time_sql(&self) -> String {
        self.anchor.time_sql()
    }

    fn valid_sql(&self) -> Option<String> {
        let mut checks = Vec::new();
        for col in self.anchor.columns() {
            if let Some(check) = col.validity_sql() {
                checks.push(check);
            }
        }
        if let Some(col) = self.cooldown {
            if let Some(check) = col.validity_sql() {
                checks.push(check);
            }
        }
        (!checks.is_empty()).then(|| checks.join(" AND "))
    }

    fn settled_sql(&self, clock: &str) -> String {
        let Some(col) = self.cooldown else {
            return self.settled.to_owned();
        };
        let cast = col.cast_sql();
        if col.nullable {
            format!(
                "({}) AND ({} IS NULL OR {cast} <= {clock})",
                self.settled, col.name
            )
        } else {
            format!("({}) AND ({cast} <= {clock})", self.settled)
        }
    }

    fn candidates_sql(&self, clock: &str, bound: &str) -> (String, Option<String>) {
        let table = self.table;
        let time = self.time_sql();
        let settled = self.settled_sql(clock);
        let valid = self.valid_sql();
        let candidates = match &valid {
            // PostgreSQL CASE gates casts behind pg_input_is_valid so one malformed
            // text timestamp cannot abort the whole transaction.
            Some(valid) => format!(
                "SELECT r.ctid FROM {table} AS r
                 WHERE CASE WHEN {valid} THEN {time} < {bound} AND ({settled}) ELSE FALSE END
                 ORDER BY CASE WHEN {valid} THEN {time} END, r.ctid LIMIT {BATCH_PER_TABLE}"
            ),
            None => format!(
                "SELECT r.ctid FROM {table} AS r
                 WHERE {time} < {bound} AND ({settled})
                 ORDER BY {time}, r.ctid LIMIT {BATCH_PER_TABLE}"
            ),
        };
        (candidates, valid)
    }

    fn declared_timestamps(&self) -> Vec<TimestampCol> {
        let mut cols = self.anchor.columns();
        if let Some(col) = self.cooldown {
            cols.push(col);
        }
        cols.extend(self.non_anchors.iter().map(|entry| entry.col));
        cols
    }
}

/// Rows removed (or, in dry run, selected) and rows skipped for a timestamp
/// that cannot be parsed. Skipped rows are retained until repaired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModerationSweep {
    pub expired: u64,
    pub unparsable: u64,
}

const EXPIRIES: &[SafetyExpiry] = &[
    SafetyExpiry {
        table: "join_risk_flags",
        anchor: AgeAnchor::Single(RequiredTimestampCol::text("joined_at")),
        cooldown: None,
        non_anchors: &[
            NonAnchorTimestamp::external_origin(RequiredTimestampCol::text("account_created_at")),
            NonAnchorTimestamp::insert_mirror(RequiredTimestampCol::text("created_at")),
        ],
        settled: "TRUE",
    },
    SafetyExpiry {
        table: "containment_incidents",
        anchor: AgeAnchor::CreatedOrCompleted {
            created: RequiredTimestampCol::text("started_at"),
            completed: TimestampCol::nullable_text("completed_at"),
        },
        cooldown: Some(TimestampCol::nullable_text("cooldown_until")),
        non_anchors: &[],
        settled: "state NOT IN ('containing', 'uncertain')",
    },
    SafetyExpiry {
        table: "containment_events",
        anchor: AgeAnchor::Single(RequiredTimestampCol::text("occurred_at")),
        cooldown: None,
        non_anchors: &[NonAnchorTimestamp::insert_mirror(
            RequiredTimestampCol::text("created_at"),
        )],
        settled: "NOT EXISTS (SELECT 1 FROM containment_incidents
            WHERE trigger_audit_entry_id = r.audit_entry_id)",
    },
    SafetyExpiry {
        table: "moderation_audit",
        anchor: AgeAnchor::Single(RequiredTimestampCol::timestamptz("created_at")),
        cooldown: None,
        non_anchors: &[],
        settled: "NOT EXISTS (SELECT 1 FROM moderation_idempotency AS claim
            WHERE claim.guild_id = r.guild_id AND claim.idempotency_key = r.idempotency_key
              AND claim.state <> 'done')",
    },
    SafetyExpiry {
        table: "moderation_warnings",
        anchor: AgeAnchor::Single(RequiredTimestampCol::timestamptz("created_at")),
        cooldown: None,
        non_anchors: &[],
        settled: "TRUE",
    },
    SafetyExpiry {
        table: "moderation_scheduled_unbans",
        anchor: AgeAnchor::CreatedOrCompleted {
            created: RequiredTimestampCol::timestamptz("created_at"),
            completed: TimestampCol::nullable_timestamptz("completed_at"),
        },
        cooldown: None,
        non_anchors: &[
            NonAnchorTimestamp::scheduled_target(RequiredTimestampCol::timestamptz("execute_at")),
            NonAnchorTimestamp::transient_lease(TimestampCol::nullable_timestamptz("claimed_at")),
        ],
        settled: "state IN ('done', 'cancelled', 'superseded') AND NOT dispatch_uncertain",
    },
    SafetyExpiry {
        table: "moderation_member_bans",
        anchor: AgeAnchor::CreatedOrCompleted {
            created: RequiredTimestampCol::timestamptz("created_at"),
            completed: TimestampCol::nullable_timestamptz("completed_at"),
        },
        cooldown: None,
        non_anchors: &[],
        settled: "state IN ('accepted', 'rejected')
            AND NOT EXISTS (SELECT 1 FROM moderation_scheduled_unbans AS job
                WHERE job.guild_id = r.guild_id AND job.user_id = r.user_id
                  AND (job.state NOT IN ('done', 'cancelled', 'superseded') OR job.dispatch_uncertain))
            AND NOT EXISTS (SELECT 1 FROM moderation_member_bans AS intent
                WHERE intent.guild_id = r.guild_id AND intent.user_id = r.user_id AND intent.state = 'prepared')",
    },
    SafetyExpiry {
        table: "automod_delivery_claims",
        anchor: AgeAnchor::CreatedOrCompleted {
            created: RequiredTimestampCol::timestamptz("claimed_at"),
            completed: TimestampCol::nullable_timestamptz("completed_at"),
        },
        cooldown: None,
        non_anchors: &[],
        settled: "result_json IS NOT NULL",
    },
    SafetyExpiry {
        table: "automod_processed_messages",
        anchor: AgeAnchor::Single(RequiredTimestampCol::text("processed_at")),
        cooldown: None,
        non_anchors: &[],
        settled: "NOT EXISTS (SELECT 1 FROM automod_delivery_claims AS claim
            WHERE claim.guild_id = r.guild_id AND claim.message_id = r.message_id AND claim.result_json IS NULL)",
    },
    SafetyExpiry {
        table: "automod_violations",
        anchor: AgeAnchor::Single(RequiredTimestampCol::text("updated_at")),
        cooldown: None,
        non_anchors: &[],
        settled: "NOT EXISTS (SELECT 1 FROM automod_delivery_claims AS claim
            WHERE claim.guild_id = r.guild_id AND claim.matched_author_id = r.user_id AND claim.result_json IS NULL)",
    },
    SafetyExpiry {
        table: "voice_vote_kick_audit",
        anchor: AgeAnchor::Single(RequiredTimestampCol::timestamptz("occurred_at")),
        cooldown: None,
        non_anchors: &[],
        settled: "TRUE",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct SchemaColumn {
    name: String,
    data_type: String,
    nullable: bool,
}

fn is_timestamp_column_name(name: &str) -> bool {
    name.ends_with("_at")
        || name.ends_with("_until")
        || name.ends_with("_time")
        || name.ends_with("_timestamp")
}

fn is_completion_or_mutation_column(name: &str) -> bool {
    matches!(
        name,
        "completed_at"
            | "updated_at"
            | "closed_at"
            | "resolved_at"
            | "settled_at"
            | "finished_at"
            | "ended_at"
            | "modified_at"
    ) || name.ends_with("_completed_at")
        || name.ends_with("_updated_at")
        || name.ends_with("_closed_at")
        || name.ends_with("_resolved_at")
        || name.ends_with("_settled_at")
}

fn validate_expiries_against_schema(
    expiries: &[SafetyExpiry],
    schema: &BTreeMap<String, Vec<SchemaColumn>>,
) -> Vec<String> {
    let mut violations = Vec::new();
    let mut seen_tables = BTreeSet::new();

    for expiry in expiries {
        if !seen_tables.insert(expiry.table) {
            violations.push(format!(
                "duplicate table `{}` in crates/cutover/src/retention/moderation.rs EXPIRIES",
                expiry.table
            ));
            continue;
        }
        if expiry.settled.contains("::timestamptz") || expiry.settled.contains("now()") {
            violations.push(format!(
                "`{}` settled predicate in crates/cutover/src/retention/moderation.rs must not contain raw `::timestamptz` or `now()`; declare the column in `SafetyExpiry::cooldown` instead",
                expiry.table
            ));
        }

        let Some(table_columns) = schema.get(expiry.table) else {
            violations.push(format!(
                "table `{}` in crates/cutover/src/retention/moderation.rs EXPIRIES does not exist in schema",
                expiry.table
            ));
            continue;
        };

        let by_name: BTreeMap<&str, &SchemaColumn> = table_columns
            .iter()
            .map(|col| (col.name.as_str(), col))
            .collect();

        let mut declared = BTreeSet::new();
        for col in expiry.declared_timestamps() {
            if !declared.insert(col.name) {
                violations.push(format!(
                    "`{}.{}` is declared more than once in crates/cutover/src/retention/moderation.rs EXPIRIES",
                    expiry.table, col.name
                ));
                continue;
            }
            let Some(actual) = by_name.get(col.name) else {
                violations.push(format!(
                    "`{}.{}` is declared in crates/cutover/src/retention/moderation.rs EXPIRIES but does not exist in schema",
                    expiry.table, col.name
                ));
                continue;
            };
            if actual.data_type != col.storage.pg_data_type() {
                violations.push(format!(
                    "`{}.{}` declared storage {:?} (`{}`) does not match schema type `{}` in crates/cutover/src/retention/moderation.rs",
                    expiry.table,
                    col.name,
                    col.storage,
                    col.storage.pg_data_type(),
                    actual.data_type
                ));
            }
            if actual.nullable != col.nullable {
                violations.push(format!(
                    "`{}.{}` declared nullable={} does not match schema nullable={} in crates/cutover/src/retention/moderation.rs",
                    expiry.table, col.name, col.nullable, actual.nullable
                ));
            }
        }

        for actual in table_columns {
            let is_ts =
                actual.data_type.starts_with("timestamp") || is_timestamp_column_name(&actual.name);
            if !is_ts {
                continue;
            }
            if is_completion_or_mutation_column(&actual.name)
                && !expiry.anchor.contains(&actual.name)
            {
                let ignored_note = expiry
                    .non_anchors
                    .iter()
                    .find(|entry| entry.col.name == actual.name)
                    .map(|entry| format!(" (listed as non-anchor {:?})", entry.reason))
                    .unwrap_or_default();
                violations.push(format!(
                    "`{}.{}` records completion or last change{ignored_note} and must be anchored in `AgeAnchor::CreatedOrCompleted` in crates/cutover/src/retention/moderation.rs",
                    expiry.table, actual.name
                ));
                continue;
            }
            if !declared.contains(actual.name.as_str()) {
                violations.push(format!(
                    "`{}.{}` (`{}`) is a timestamp column not declared in crates/cutover/src/retention/moderation.rs EXPIRIES; anchor it in `AgeAnchor` or classify it in `cooldown`/`non_anchors`",
                    expiry.table, actual.name, actual.data_type
                ));
            }
        }
    }

    let incidents_pos = expiries
        .iter()
        .position(|e| e.table == "containment_incidents");
    let events_pos = expiries
        .iter()
        .position(|e| e.table == "containment_events");
    if let (Some(incidents), Some(events)) = (incidents_pos, events_pos) {
        if incidents > events {
            violations.push(
                "`containment_incidents` must precede `containment_events` in EXPIRIES because of its foreign key"
                    .to_owned(),
            );
        }
    }

    violations
}

/// Check every moderation retention table against the live PostgreSQL catalog.
/// Returns actionable violations, or an empty vector when every table's
/// timestamp columns and completion anchors match the schema.
pub async fn schema_violations(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    let tables: Vec<&str> = EXPIRIES.iter().map(|expiry| expiry.table).collect();
    let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull
         FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
         WHERE n.nspname = 'public'
           AND c.relname = ANY($1)
           AND a.attnum > 0
           AND NOT a.attisdropped
         ORDER BY c.relname, a.attname",
    )
    .bind(tables)
    .fetch_all(pool)
    .await?;

    let mut schema: BTreeMap<String, Vec<SchemaColumn>> = BTreeMap::new();
    for (table, name, data_type, nullable) in rows {
        schema.entry(table).or_default().push(SchemaColumn {
            name,
            data_type,
            nullable,
        });
    }
    Ok(validate_expiries_against_schema(EXPIRIES, &schema))
}

/// Once v12 takes effect, a separate transaction keeps a safety backlog from
/// rolling back privacy receipts or raw expiry. Dry run reports the bounded
/// selection without changing it. A row whose timestamp text cannot be parsed
/// is retained and counted in [`ModerationSweep::unparsable`].
pub async fn sweep(
    pool: &PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
) -> Result<ModerationSweep, sqlx::Error> {
    sweep_with_clock(pool, mode, cutover, None).await
}

/// [`sweep`] evaluated at a caller-supplied UTC instant for deterministic
/// cutoff and boundary checks.
pub async fn sweep_at(
    pool: &PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
    at: OffsetDateTime,
) -> Result<ModerationSweep, sqlx::Error> {
    sweep_with_clock(pool, mode, cutover, Some(at)).await
}

async fn sweep_with_clock(
    pool: &PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
    at: Option<OffsetDateTime>,
) -> Result<ModerationSweep, sqlx::Error> {
    let eval_at = at.unwrap_or_else(OffsetDateTime::now_utc);
    if cutover.active_at(eval_at).is_none() {
        return Ok(ModerationSweep::default());
    }
    let mut tx = pool.begin().await?;
    if mode == RetentionMode::DryRun {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("SET LOCAL statement_timeout = '4s'")
        .execute(&mut *tx)
        .await?;
    if mode == RetentionMode::Execute {
        sqlx::query("SET LOCAL lock_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        let mut locks: Vec<_> = EXPIRIES.iter().map(|expiry| expiry.table).collect();
        locks.push("moderation_idempotency");
        locks.sort_unstable();
        let lock = format!(
            "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
            locks.join(", ")
        );
        sqlx::query(sqlx::AssertSqlSafe(lock))
            .execute(&mut *tx)
            .await?;
    }

    let mut report = ModerationSweep::default();
    let clock = if at.is_some() {
        "$1::timestamptz"
    } else {
        "now()"
    };
    let bound = utc_month_bound_from(clock, SAFETY_MONTHS);
    for expiry in EXPIRIES {
        let (candidates, valid) = expiry.candidates_sql(clock, &bound);
        report.expired += match mode {
            RetentionMode::DryRun => {
                let sql = format!("SELECT count(*) FROM ({candidates}) AS candidates");
                let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
                if let Some(ts) = at {
                    query = query.bind(ts);
                }
                query.fetch_one(&mut *tx).await? as u64
            }
            RetentionMode::Execute => {
                let sql = format!("DELETE FROM {} WHERE ctid IN ({candidates})", expiry.table);
                let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
                if let Some(ts) = at {
                    query = query.bind(ts);
                }
                query.execute(&mut *tx).await?.rows_affected()
            }
        };
        if let Some(valid) = valid {
            let sql = format!(
                "SELECT count(*) FROM (SELECT 1 FROM {} AS r
                 WHERE ({valid}) IS NOT TRUE LIMIT {BATCH_PER_TABLE}) AS unparsable",
                expiry.table
            );
            report.unparsable += sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                .fetch_one(&mut *tx)
                .await? as u64;
        }
    }
    tx.commit().await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMITTED_LAYOUT: &str = include_str!("../absent_servers_layout.txt");

    fn parse_layout(layout: &str) -> BTreeMap<String, Vec<SchemaColumn>> {
        let mut schema = BTreeMap::new();
        for line in layout.lines() {
            let Some((head, cols_str)) = line.split_once(": ") else {
                continue;
            };
            let Some(table) = head
                .split_whitespace()
                .next()
                .and_then(|rel| rel.strip_prefix("public."))
            else {
                continue;
            };
            let mut cols = Vec::new();
            for raw in cols_str.split(", ") {
                let stripped = match raw.rsplit_once(" #") {
                    Some((prefix, num)) if num.bytes().all(|b| b.is_ascii_digit()) => prefix,
                    _ => raw,
                };
                let (without_null, nullable) = match stripped.strip_suffix(" not null") {
                    Some(prefix) => (prefix, false),
                    None => (stripped, true),
                };
                let (name, data_type) = without_null
                    .split_once(' ')
                    .expect("layout column must have name and type");
                cols.push(SchemaColumn {
                    name: name.to_owned(),
                    data_type: data_type.to_owned(),
                    nullable,
                });
            }
            schema.insert(table.to_owned(), cols);
        }
        schema
    }

    #[test]
    fn expiries_match_committed_schema_layout() {
        let schema = parse_layout(COMMITTED_LAYOUT);
        let violations = validate_expiries_against_schema(EXPIRIES, &schema);
        assert!(
            violations.is_empty(),
            "moderation retention schema violations:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn generated_sql_anchors_completion_and_guards_text_casts() {
        let by_table: BTreeMap<&str, &SafetyExpiry> =
            EXPIRIES.iter().map(|entry| (entry.table, entry)).collect();

        assert_eq!(
            by_table["moderation_member_bans"].time_sql(),
            "GREATEST(created_at, completed_at)"
        );
        assert_eq!(by_table["moderation_member_bans"].valid_sql(), None);

        assert_eq!(
            by_table["automod_delivery_claims"].time_sql(),
            "GREATEST(claimed_at, completed_at)"
        );
        assert_eq!(by_table["automod_delivery_claims"].valid_sql(), None);

        assert_eq!(
            by_table["moderation_scheduled_unbans"].time_sql(),
            "GREATEST(created_at, completed_at)"
        );

        assert_eq!(
            by_table["containment_incidents"].time_sql(),
            "GREATEST(started_at::timestamptz, completed_at::timestamptz)"
        );
        assert_eq!(
            by_table["containment_incidents"].valid_sql().as_deref(),
            Some(
                "pg_input_is_valid(started_at, 'timestamptz') \
                 AND (completed_at IS NULL OR pg_input_is_valid(completed_at, 'timestamptz')) \
                 AND (cooldown_until IS NULL OR pg_input_is_valid(cooldown_until, 'timestamptz'))"
            )
        );
        assert_eq!(
            by_table["containment_incidents"].settled_sql("$1::timestamptz"),
            "(state NOT IN ('containing', 'uncertain')) AND (cooldown_until IS NULL OR cooldown_until::timestamptz <= $1::timestamptz)"
        );
    }

    #[test]
    fn schema_check_rejects_creation_only_regressions_from_past_defects() {
        let schema = parse_layout(COMMITTED_LAYOUT);

        let creation_only = [
            SafetyExpiry {
                table: "moderation_member_bans",
                anchor: AgeAnchor::Single(RequiredTimestampCol::timestamptz("created_at")),
                cooldown: None,
                non_anchors: &[],
                settled: "state IN ('accepted', 'rejected')",
            },
            SafetyExpiry {
                table: "automod_delivery_claims",
                anchor: AgeAnchor::Single(RequiredTimestampCol::timestamptz("claimed_at")),
                cooldown: None,
                non_anchors: &[],
                settled: "result_json IS NOT NULL",
            },
        ];
        let violations = validate_expiries_against_schema(&creation_only, &schema);
        assert_eq!(violations.len(), 2, "{violations:?}");
        assert!(
            violations[0].contains("moderation_member_bans.completed_at")
                && violations[0].contains("AgeAnchor::CreatedOrCompleted"),
            "{}",
            violations[0]
        );
        assert!(
            violations[1].contains("automod_delivery_claims.completed_at")
                && violations[1].contains("AgeAnchor::CreatedOrCompleted"),
            "{}",
            violations[1]
        );

        const IGNORED_COMPLETION: &[NonAnchorTimestamp] = &[NonAnchorTimestamp::transient_lease(
            TimestampCol::nullable_timestamptz("completed_at"),
        )];
        let ignored_completion = [SafetyExpiry {
            table: "moderation_member_bans",
            anchor: AgeAnchor::Single(RequiredTimestampCol::timestamptz("created_at")),
            cooldown: None,
            non_anchors: IGNORED_COMPLETION,
            settled: "state IN ('accepted', 'rejected')",
        }];
        let violations = validate_expiries_against_schema(&ignored_completion, &schema);
        assert!(
            violations.iter().any(|msg| {
                msg.contains("moderation_member_bans.completed_at")
                    && msg.contains("TransientLease")
            }),
            "{violations:?}"
        );

        let mut drifted = schema.clone();
        drifted
            .get_mut("moderation_warnings")
            .unwrap()
            .push(SchemaColumn {
                name: "completed_at".to_owned(),
                data_type: "timestamp with time zone".to_owned(),
                nullable: true,
            });
        let violations = validate_expiries_against_schema(EXPIRIES, &drifted);
        assert!(
            violations
                .iter()
                .any(|msg| msg.contains("moderation_warnings.completed_at")),
            "{violations:?}"
        );

        let unguarded_settled = [SafetyExpiry {
            table: "moderation_warnings",
            anchor: AgeAnchor::Single(RequiredTimestampCol::timestamptz("created_at")),
            cooldown: None,
            non_anchors: &[],
            settled: "created_at::timestamptz <= now()",
        }];
        let violations = validate_expiries_against_schema(&unguarded_settled, &schema);
        assert!(
            violations
                .iter()
                .any(|msg| msg.contains("SafetyExpiry::cooldown")),
            "{violations:?}"
        );
    }
}

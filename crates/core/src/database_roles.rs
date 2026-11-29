//! Print-only provisioning and read-only effective privilege verification.

use sqlx::PgPool;

const MATRIX: &str = include_str!("../../../sql/database_role_matrix.sql");
const PLAN: &str = include_str!("../../../sql/database_roles.sql");
const VERIFY: &str = include_str!("../../../sql/verify_database_roles.sql");

/// Which plan to render. `Full` is the default: every allowlisted object must
/// exist. `Bootstrap` skips relations and sequences absent from the database so
/// a partially migrated database can transfer its existing objects first;
/// existing functions stay strict. Bootstrap matches historical ACLs on
/// schemas that predate the privacy trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Full,
    Bootstrap,
}

impl std::str::FromStr for Phase {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "full" => Ok(Phase::Full),
            "bootstrap" => Ok(Phase::Bootstrap),
            _ => Err("unknown phase: expected \"full\" or \"bootstrap\""),
        }
    }
}

/// Absent non-function object in the default phase: fail closed.
const FULL_ABSENCE: &str = "        IF obj.kind <> 'function' AND to_regclass(format('%I.%I', obj.schema_name, obj.name)) IS NULL THEN\n            RAISE EXCEPTION 'missing relation: %.%', obj.schema_name, obj.name;\n        END IF;";
/// Absent non-function object in the bootstrap phase: skip, transfer the rest.
const BOOTSTRAP_ABSENCE: &str = "        IF obj.kind <> 'function' AND to_regclass(format('%I.%I', obj.schema_name, obj.name)) IS NULL THEN\n            RAISE NOTICE 'skipping absent relation: %.%', obj.schema_name, obj.name;\n            CONTINUE;\n        END IF;";

/// No connection or execution: the operator reviews and applies this SQL.
#[must_use]
pub fn plan() -> String {
    plan_for_phase(Phase::Full)
}

/// Render the plan for one phase. No connection, execution or credentials.
#[must_use]
pub fn plan_for_phase(phase: Phase) -> String {
    match phase {
        Phase::Full => PLAN
            .replace("-- @matrix", MATRIX)
            .replace("-- @absent_relation", FULL_ABSENCE),
        Phase::Bootstrap => {
            let matrix = format!(
                "SELECT schema_name, name,
                    CASE WHEN NOT privacy_installed AND name = 'voice_create_reservations'
                             THEN 'admission'
                         WHEN NOT privacy_installed AND name = 'backfill_history_messages'
                             THEN 'table'
                         ELSE kind END AS kind
                 FROM ({MATRIX}) AS matrix
                 CROSS JOIN (SELECT to_regprocedure('public.event_store_check_opt_out()')
                                    IS NOT NULL AS privacy_installed) AS release
                 WHERE privacy_installed OR name <> 'event_store_check_opt_out()'"
            );
            PLAN.replace("-- @matrix", &matrix)
                .replace("-- @absent_relation", BOOTSTRAP_ABSENCE)
        }
    }
}

/// Returns every drift finding. No migrations, repairs or role changes.
/// Transaction-level read-only and fixed search_path prevent accidental writes
/// or resolution through an audit login's custom search path.
pub async fn verify(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql("SET TRANSACTION READ ONLY; SET LOCAL search_path = pg_catalog, pg_temp;")
        .execute(&mut *tx)
        .await?;
    let findings = sqlx::query_scalar(sqlx::AssertSqlSafe(verification_sql()))
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(findings)
}

/// Render the read-only verifier with its checked-in grant matrix.
#[must_use]
pub fn verification_sql() -> String {
    VERIFY.replace("-- @matrix", MATRIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_without_login(sql: &str) {
        assert!(!sql.contains("PASSWORD"));
        assert!(
            !sql.replace("NOLOGIN", "").contains("LOGIN"),
            "plan must create NOLOGIN groups only, never logins"
        );
    }

    #[test]
    fn rendered_plan_has_no_login_or_password_and_uses_one_matrix() {
        for phase in [Phase::Full, Phase::Bootstrap] {
            let rendered = plan_for_phase(phase);
            assert!(!rendered.contains("-- @matrix"));
            assert!(!rendered.contains("-- @absent_relation"));
            assert!(rendered.contains(MATRIX));
            rendered_without_login(&rendered);
            assert!(rendered.contains("CREATE ROLE two_bot_runtime NOLOGIN"));
            assert!(rendered.contains("CREATE ROLE two_bot_migrator_ro NOLOGIN"));
            assert!(rendered.starts_with("-- Print-only operator plan."));
            assert!(rendered.ends_with("COMMIT;\n"));
            // The plan records whether it created temporary membership and
            // revokes only its own grant before COMMIT.
            assert!(rendered.contains("two_bot.roles.preexisting_migrator_membership"));
            assert!(rendered.contains("two_bot.roles.ephemeral_migrator_membership"));
            assert!(rendered.contains("WITH INHERIT TRUE, SET TRUE GRANTED BY CURRENT_USER"));
            assert!(rendered.contains("REVOKE %I FROM %I GRANTED BY CURRENT_USER"));
            assert!(!rendered.contains("REVOKE two_bot_migrator FROM CURRENT_USER;"));
        }
        assert!(VERIFY.replace("-- @matrix", MATRIX).contains(MATRIX));
        assert_eq!(plan(), plan_for_phase(Phase::Full));
    }

    #[test]
    fn bootstrap_skips_absent_relations_and_the_new_trigger() {
        let full = plan_for_phase(Phase::Full);
        let bootstrap = plan_for_phase(Phase::Bootstrap);
        assert!(full.contains(FULL_ABSENCE));
        assert!(bootstrap.contains(BOOTSTRAP_ABSENCE));
        let trigger = "WHERE privacy_installed OR name <> 'event_store_check_opt_out()'";
        assert!(bootstrap.contains(trigger));
        assert!(!full.contains(trigger));
    }

    #[test]
    fn phase_names_parse() {
        assert_eq!("full".parse(), Ok(Phase::Full));
        assert_eq!("bootstrap".parse(), Ok(Phase::Bootstrap));
        assert!("Bootstrap".parse::<Phase>().is_err());
        assert!("".parse::<Phase>().is_err());
    }

    #[test]
    fn matrix_covers_every_migrated_object_and_contract_view() {
        // New tables, sequences and trigger functions must be deliberately
        // included rather than silently receiving wildcard permissions.
        // Enumerate the migrations directory so a new CREATE without a matrix
        // row fails CI. No database connection is needed. Our 0130 custom
        // commands migration is covered automatically: the file lives in-tree.
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let migration_dirs = [
            manifest.join("../cutover/migrations"),
            manifest.join("../store/migrations"),
        ];
        let mut paths = Vec::new();
        for dir in migration_dirs {
            paths.extend(
                std::fs::read_dir(&dir)
                    .expect("migrations directory")
                    .map(|entry| entry.expect("migration entry").path())
                    .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("sql")),
            );
        }
        paths.sort();
        assert!(!paths.is_empty(), "no migrations found");
        for path in paths {
            let migration = std::fs::read_to_string(&path).expect("migration file readable");
            let mut table: Option<String> = None;
            for line in migration.lines() {
                if let Some(rest) = line.strip_prefix("CREATE TABLE ") {
                    let rest = rest.strip_prefix("IF NOT EXISTS ").unwrap_or(rest);
                    let raw = rest.split_whitespace().next().unwrap();
                    let raw = raw.strip_prefix("public.").unwrap_or(raw);
                    let name = raw
                        .trim_matches(|c| c == '"' || c == '(')
                        .trim_end_matches('(')
                        .to_owned();
                    let kind = match name.as_str() {
                        "discord_send_admission" | "live_sequence_watermarks" => "admission",
                        "backfill_history_messages" => "retired_history",
                        "member_erasure_audit" | "invite_campaigns" => "migrator",
                        "voice_heat_hours" => "retained_aggregate",
                        _ => "table",
                    };
                    assert!(
                        MATRIX.contains(&format!("'public', '{name}', '{kind}'")),
                        "missing matrix row for {name} ({kind}) from {}",
                        path.display()
                    );
                    table = Some(name);
                } else if let Some(rest) = line.strip_prefix("CREATE SEQUENCE ") {
                    let rest = rest.strip_prefix("IF NOT EXISTS ").unwrap_or(rest);
                    let name = rest.split_whitespace().next().unwrap();
                    assert!(
                        MATRIX.contains(&format!("'public', '{name}', 'sequence'")),
                        "missing matrix sequence {name} from {}",
                        path.display()
                    );
                } else if let Some(rest) = line.strip_prefix("CREATE OR REPLACE FUNCTION ") {
                    let name = rest.split_whitespace().next().unwrap();
                    assert!(
                        MATRIX.contains(&format!("'public', '{name}', 'function'")),
                        "missing matrix function {name} from {}",
                        path.display()
                    );
                } else {
                    let mut words = line.split_whitespace();
                    if let (Some(column), Some(_)) = (
                        words.next(),
                        words.next().filter(|kind| {
                            ["BIGSERIAL", "SERIAL", "SMALLSERIAL"]
                                .iter()
                                .any(|serial| kind.eq_ignore_ascii_case(serial))
                        }),
                    ) {
                        let table = table.clone().expect("serial column outside table");
                        assert!(MATRIX
                            .contains(&format!("'public', '{table}_{column}_seq', 'sequence'")));
                    }
                }
            }
        }
        fn contract_views(sql: &str) -> Vec<String> {
            let mut views: Vec<String> = sql
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("CREATE OR REPLACE VIEW web_v1.")
                        .map(|rest| rest.split_whitespace().next().unwrap().to_owned())
                })
                .collect();
            views.sort();
            views
        }
        // The standalone Store chain shares 1.1. Only the cutover chain
        // has migration 0483 and can install the 1.2 extension.
        let root_sql = include_str!("../../../sql/web_v1.sql");
        let store_sql = include_str!("../../store/sql/web_v1.sql");
        let (shared_sql, _) = root_sql
            .split_once("-- Voice Seeding contract 1.2")
            .expect("voice seeding extension");
        let heat = "CREATE OR REPLACE VIEW web_v1.voice_heat AS";
        let [root_heat, store_heat] =
            [shared_sql, store_sql].map(|sql| sql.split_once(heat).expect("voice heat suffix").1);
        assert_eq!(root_heat.trim_end(), store_heat.trim_end());
        assert_eq!(contract_views(store_sql), contract_views(shared_sql));
        let root_views = contract_views(root_sql);
        for name in &root_views {
            assert!(MATRIX.contains(&format!("'web_v1', '{name}', 'view'")));
        }
    }
}

//! Runtime Postgres store for two-bot-next.
//!
//! Holds the pool, the checksum migration runner ([`migrations`]), the
//! rollback journal, history backfill persistence, and the read-only `web_v1`
//! contract views ([`apply_web_contract`]). Funnel events and invite
//! snapshots are written by `two-bot-cutover`, not by this crate.

pub mod assistant_cap;
pub mod backfill_cursors;
pub mod backfill_history;
pub mod journal;
pub mod migrations;
pub mod pool;
pub mod web;

pub use assistant_cap::PgAssistantCapLedger;
pub use migrations::{migrate, MigrationError, MIGRATOR, TABLE_NAME};
pub use pool::{
    connect_pool, connect_pool_with_tls, ping, ConnectError, Store, DB_POOL_MAX,
    STATEMENT_TIMEOUT_MS,
};
pub use web::apply_web_contract;

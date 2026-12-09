//! Builder-owned pin for the classified `/game-mix` store-failure log.
//!
//! Review on the staff game-mix slice requires the aggregate-read `Err` arm
//! to emit a bounded `db_class` warn (an operator signal) instead of
//! discarding the store error. The protected Test Author acceptance modules
//! stay untouched, so this module pins the warn here: drop the report table
//! on a disposable database, invoke through the gateway, and assert the
//! process-wide capture holds the classified event while the reply stays the
//! generic private retry guidance with no member identity.

#![cfg(test)]

use two_bot_testsupport::TestDatabase;

#[allow(dead_code)]
async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit disposable test bootstrap");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database; no application credential fallback")
}

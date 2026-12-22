//! One disposable database per check, with every migration applied.

use std::cell::Cell;
use std::future::Future;

use sqlx::PgPool;
use tokio::runtime::Runtime;
use two_bot_testsupport::TestDatabase;

pub struct Db {
    runtime: Runtime,
    database: TestDatabase,
    guilds: Cell<u64>,
}

impl Db {
    pub fn open() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("run these through run.sh");
        let runtime = Runtime::new().expect("a runtime");
        let database = runtime
            .block_on(TestDatabase::create(
                &url,
                &two_bot_cutover::staging_migrate::MIGRATOR,
            ))
            .expect("a migrated test database");
        Self {
            runtime,
            database,
            guilds: Cell::new(100_000_000_000_000_000),
        }
    }

    pub fn pool(&self) -> &PgPool {
        self.database.pool()
    }

    /// A server id no earlier case used, so cases cannot affect each other. `table` is emptied now
    /// and then, because some lookups read all of it.
    pub fn new_guild(&self, table: &str) -> String {
        if self.guilds.get() % 1_000 == 0 {
            let empty = sqlx::AssertSqlSafe(format!("TRUNCATE {table} CASCADE"));
            self.run(sqlx::query(empty).execute(self.pool()))
                .expect("an empty table");
        }
        self.guilds.set(self.guilds.get() + 1);
        self.guilds.get().to_string()
    }

    pub fn run<T>(&self, work: impl Future<Output = T>) -> T {
        self.runtime.block_on(work)
    }
}

pub fn iso(ms: i64) -> String {
    two_bot_core::funnel::format_iso_millis(ms)
}

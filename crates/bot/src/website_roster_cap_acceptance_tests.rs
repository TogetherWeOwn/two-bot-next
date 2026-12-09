//! Acceptance: the website roster read is page-capped like the bot-floor scan.
//!
//! BUILDER CONTRACT: this file is frozen. Build on the acceptance branch,
//! keep every test here verbatim, and make the RED tests pass by changing
//! production code only (`crates/bot/src/website_jobs.rs`). Do not edit the
//! fixtures or assertions: they are the spec. The existing
//! `website_jobs_tests` that call `roster()` directly are not protected;
//! update them for the new signature.
//!
//! Today `roster()` pages `GET /guilds/{guild}/members?limit=1000&after=`
//! until a short page and gathers every member into one unbounded `Vec`, for
//! both the counter and the rank tick. Twenty lines below it,
//! `bot_floor_scan` stops after eleven pages (ten full pages plus one
//! termination probe) and answers `Truncated` instead of a partial count.
//!
//! The contract under test is observed only through `website_jobs::run_once`.
//! No new symbol is named here, so the baseline compiles and fails on
//! behavior, and `roster()` is free to take a page budget and answer
//! `Complete(Vec)` / `Truncated`, mirroring `BotFloorScan`:
//!
//! - Budget: a counter or rank tick reads at most eleven member pages, each
//!   with `limit=1000` and `after=` the previous page's last member id
//!   (`after=0` first). A short page within the budget completes the roster.
//! - RED, truncated: when the eleventh page is still full, completion is
//!   unproven. The tick sends nothing else (no twelfth page, no guild read,
//!   no self-heal read, no role write) and publishes nothing: every website
//!   row, timestamp and the contract pin stay byte-identical. It returns
//!   `Ok(())` like the ungrounded-history skip or `Err(Configuration)` like
//!   the unusable-ladder skip, never a wire or database failure. It logs
//!   exactly one WARN line carrying `job = "counter"` or `job = "rank"`
//!   whose message contains `roster truncated` and `publication skipped`.
//!   Fixtures: exactly 11,000 members (eleven full pages, the boundary) and
//!   11,500 members (a twelve-page roster).
//! - Control, complete: one short page (999 members), a full page plus an
//!   empty probe (1,000), ten full pages plus an empty eleventh (10,000) and
//!   ten full pages plus a short eleventh (10,999) publish exactly what the
//!   unbounded read publishes today, over exactly today's requests.
//! - Control, cursor: a member id that does not strictly increase past the
//!   cursor still refuses the whole tick as `Err(Rest)` with nothing
//!   published: when it reopens the eleventh page, inside a full eleventh
//!   page (an error, never a truncation), and inside an early page.
//!
//! Offline only: a disposable test database (`TWO_TEST_DATABASE_URL`; the
//! tests skip locally without it and CI always supplies it) plus a stateless
//! Discord double. No live Discord.
#![cfg(test)]

use two_bot_core::apply_web_contract;
use two_bot_testsupport::TestDatabase;

#[allow(dead_code)]
const GUILD: &str = "2222";

/// One raid-window joiner on file per `RAID_ANOMALIES` window: present
/// humans who never posted, so every roster listing them excludes them.
#[allow(dead_code)]
const RAID_JOINERS: [u64; 3] = [7, 17, 27];

#[allow(dead_code)]
async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP website roster cap acceptance: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    apply_web_contract(db.pool()).await.unwrap();
    // Ground every raid window so both ticks reach the roster read.
    for (anomaly, id) in two_bot_core::RAID_ANOMALIES.iter().zip(RAID_JOINERS) {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ($1,$2,$3::timestamptz,FALSE)")
            .bind(GUILD)
            .bind(id.to_string())
            .bind(start)
            .execute(db.pool())
            .await
            .unwrap();
    }
    Some(db)
}

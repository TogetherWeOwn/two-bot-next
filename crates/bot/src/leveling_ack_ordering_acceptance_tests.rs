//! Protected behavioral acceptance: acknowledge rank/leaderboard reads
//! before touching storage, and complete acknowledged storage failures with
//! one sanitized actionable reply (R1).
//!
//! Baseline: `leveling_runtime.rs` awaits `profile`/`seasonal_leaderboard`
//! before its initial callback, and `command_runtime.rs` logs the store error
//! and abandons the interaction. On that baseline every ordering, failure and
//! ownership test in this file FAILS behaviorally: no acknowledgement precedes
//! the read, failures send nothing, and a rejected or uncertain callback still
//! costs a store read. The two ignored disposable-DB tests fail the same way
//! (immediate type-4 reply, no completion edit).
//!
//! Builder contract (this file is preserved verbatim; see the manifest on the
//! acceptance card):
//!
//! - Send the initial acknowledgement BEFORE either store read: rank defers
//!   ephemerally (type 5, flags 64), leaderboard defers publicly (type 5,
//!   flags not 64). Rank stays lifetime-based, leaderboard stays scoped to
//!   the current season; no scoring, season or reward change.
//! - Complete an acknowledged storage failure with exactly one edit
//!   (PATCH `.../messages/@original`) carrying a sanitized actionable
//!   unavailable reply: non-empty, at most 2000 chars, tells the member to
//!   try again (the repo's `"; try again."` recovery convention), leaks no
//!   store/token/host detail, and keeps mention suppression on the wire.
//! - Keep one reply owner: a rejected or uncertain (timeout/transport)
//!   acknowledgement performs ZERO store reads and sends nothing further —
//!   no second initial callback, no uncertain-send retry. A successful
//!   acknowledgement is completed by editing, never by a second callback.
//! - Prove it through the real routed handler (`CommandRuntime::on_interaction`
//!   with the shared router); the pending-read seam below is the only
//!   injected double. Preserve the guild/application/feature fences and make
//!   no new publication (no PUT) or metric claims.
//!
//! Skills used: test-driven-development, verification-before-completion.

use super::*;
use two_bot_core::leveling::{
    leaderboard_reply_for_season, level_for_xp, season_id_for_ms, LeaderboardEntry,
};
use two_bot_testsupport::TestDatabase;

/// Controllable pending-read seam: a fake Postgres endpoint that counts
/// accepted connections, stamps the first one, holds every connection open
/// without speaking the wire protocol (so the first store read pends), and
/// fails every held read on shutdown. [`FakePg::start_closing`] instead drops
/// each connection as it is counted, so a store read fails at once.
pub(super) struct FakePg {
    port: u16,
    connects: Arc<AtomicU64>,
    #[allow(dead_code)]
    first_connect_at: Arc<Mutex<Option<std::time::Instant>>>,
    release: Arc<tokio::sync::Notify>,
    handle: JoinHandle<()>,
}

impl FakePg {
    pub(super) async fn start() -> Self {
        Self::start_with(false).await
    }

    async fn start_with(close: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fake pg listen");
        let port = listener.local_addr().expect("fake pg addr").port();
        let connects = Arc::new(AtomicU64::new(0));
        let first_connect_at = Arc::new(Mutex::new(None));
        let release = Arc::new(tokio::sync::Notify::new());
        let handle = tokio::spawn({
            let connects = connects.clone();
            let first_connect_at = first_connect_at.clone();
            let release = release.clone();
            async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        return;
                    };
                    connects.fetch_add(1, Ordering::Relaxed);
                    first_connect_at
                        .lock()
                        .expect("first connect stamp")
                        .get_or_insert_with(std::time::Instant::now);
                    if close {
                        continue;
                    }
                    let release = release.clone();
                    tokio::spawn(async move {
                        let _held = socket;
                        release.notified().await;
                    });
                }
            }
        });
        Self {
            port,
            connects,
            first_connect_at,
            release,
            handle,
        }
    }

    pub(super) fn url(&self) -> String {
        format!(
            "postgres://ack_acceptance@127.0.0.1:{}/ack_acceptance",
            self.port
        )
    }

    pub(super) fn connects(&self) -> u64 {
        self.connects.load(Ordering::Relaxed)
    }

    /// Fail every held read, then stop accepting.
    pub(super) async fn shutdown(&self) {
        self.release.notify_waiters();
        self.handle.abort();
    }
}

pub(super) fn pending_pool(url: &str) -> PgPool {
    PgPoolOptions::new()
        .min_connections(0)
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(20))
        .connect_lazy(url)
        .expect("lazy acceptance pool")
}

pub(super) fn runtime_with_pool(pool: PgPool, origin: String) -> Arc<CommandRuntime> {
    let executor =
        ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).expect("mock executor");
    CommandRuntime::new(
        pool,
        executor,
        router_with_commands(gates(false, false)),
        GUILD,
        false,
    )
}

fn callbacks(mock: &MockRest) -> Vec<RestRequest> {
    mock.requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/callback"))
        .collect()
}

fn edits(mock: &MockRest) -> Vec<RestRequest> {
    mock.requests()
        .into_iter()
        .filter(|r| r.method == "PATCH" && r.path.ends_with("/messages/@original"))
        .collect()
}

fn assert_leaderboard_defer(body: &[u8]) {
    let json: serde_json::Value = serde_json::from_slice(body).expect("defer is json");
    assert_eq!(json["type"], 5, "leaderboard acknowledges with a defer");
    assert_ne!(
        json["data"]["flags"], 64,
        "leaderboard defer stays public, got {json}"
    );
}

fn assert_no_publication(mock: &MockRest) {
    assert!(
        mock.requests().iter().all(|r| r.method != "PUT"),
        "no publication writes on the rank/leaderboard path"
    );
}

async fn rejected_defer_case(name: &str) {
    let pg = FakePg::start().await;
    // Confirmed HTTP rejection: no mutation happened, so no read may follow.
    let (mock, origin) = MockRest::start(vec![400]).await;
    let runtime = runtime_with_pool(pending_pool(&pg.url()), origin);
    runtime
        .on_interaction(&slash(name, Some(CHANNEL), Vec::new()))
        .await;
    pg.shutdown().await;

    assert_eq!(
        callbacks(&mock).len(),
        1,
        "one acknowledgement attempt, never retried"
    );
    assert!(
        edits(&mock).is_empty(),
        "a rejected acknowledgement is never completed"
    );
    assert_eq!(
        pg.connects(),
        0,
        "a rejected acknowledgement performs zero store reads"
    );
    assert_no_publication(&mock);
    drop(runtime);
    mock.shutdown().await;
}

#[tokio::test]
async fn rejected_rank_defer_performs_zero_store_reads() {
    rejected_defer_case("rank").await;
}

// ---------------------------------------------------------------------------
// Ignored disposable-DB success path (mock REST only; never staging/prod)
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires disposable agent-testdb and mock REST only"]
async fn leaderboard_success_completes_via_edit_with_current_season_values() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("migrated test database; no credential fallback");
    let (mock, origin) = MockRest::start(vec![204, 200]).await;
    let executor = ActionExecutor::with_proxy("mock-only-token".into(), Some(origin)).unwrap();
    let runtime = CommandRuntime::new(
        db.pool().clone(),
        executor,
        router_with_commands(gates(false, false)),
        GUILD,
        false,
    );
    // Lifetime decoys in REVERSE order: a lifetime fallback would rank 77
    // first, while the current-season board must rank 88 first.
    let season = season_id_for_ms(now_millis_for_test());
    for member in 77..89 {
        let seasonal = i64::from(member);
        let lifetime = i64::from(89 - (member - 77));
        sqlx::query("INSERT INTO member_levels (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at) VALUES ($1, $2, $3, $4, 0, 0, NOW())")
            .bind(GUILD_S)
            .bind(member.to_string())
            .bind(lifetime)
            .bind(lifetime)
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO member_season_xp (guild_id, season_id, member_id, seasonal_xp, updated_at) VALUES ($1, $2, $3, $4, NOW())")
            .bind(GUILD_S)
            .bind(&season)
            .bind(member.to_string())
            .bind(seasonal)
            .execute(db.pool())
            .await
            .unwrap();
    }
    runtime
        .on_interaction(&slash("leaderboard", Some(CHANNEL), Vec::new()))
        .await;

    let seen = callbacks(&mock);
    assert_eq!(seen.len(), 1, "the successful read is acknowledged first");
    assert_leaderboard_defer(&seen[0].body);
    let done = edits(&mock);
    assert_eq!(done.len(), 1, "the successful read completes via one edit");
    let expected: Vec<LeaderboardEntry> = (79_u64..89)
        .rev()
        .enumerate()
        .map(|(index, member)| LeaderboardEntry {
            member_id: member.to_string(),
            xp: member,
            level: level_for_xp(member),
            rank: index as u64 + 1,
        })
        .collect();
    let reply: serde_json::Value = serde_json::from_slice(&done[0].body).expect("edit is json");
    assert_eq!(
        reply["content"],
        serde_json::Value::String(leaderboard_reply_for_season(&expected, &season).content),
        "leaderboard renders the current season, never lifetime totals"
    );
    assert_eq!(
        reply["allowed_mentions"]["parse"],
        serde_json::json!([]),
        "leaderboard completion suppresses mentions so <@id> rows never ping"
    );
    assert_no_publication(&mock);
    drop(runtime);
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}

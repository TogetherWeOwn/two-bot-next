//! Protected behavioral acceptance: rank/leaderboard visibility, mention
//! safety, hostile-name neutralization and fences (R1 preserved contract).
//!
//! These are GREEN controls on the baseline (the current-season board and
//! hostile-name neutralization already shipped): they pin what the R1 builder
//! must NOT change while moving the acknowledgement before the store reads.
//! The failing-first ordering, failure-completion and reply-ownership pins
//! live in `leveling_ack_ordering_acceptance_tests.rs`; the two files are
//! the paired protected suite and neither may be edited by the builder.
//!
//! Builder contract (this file is preserved verbatim; see the manifest on the
//! acceptance card):
//!
//! - Keep the fences: foreign-guild and application-mismatched interactions
//!   stay silent with zero store reads, and rank/leaderboard keep routing
//!   with every feature gate off (`RowGate::Always` — no new gate).
//! - Keep the reply shapes: rank ephemeral, leaderboard public with
//!   `allowedMentions: { parse: [] }` so `<@id>` rows never ping, hostile
//!   display names single-line, mention-neutralized, markdown-escaped and
//!   length-capped, and the defer itself carrying visibility only.
//! - Update the nearby lifecycle contract together with its tests: the
//!   "leveling sends its own immediate callback" note on
//!   `CommandRuntime::on_interaction`, the log-and-abandon leveling branch
//!   below it, and the shared routed test asserting immediate type-4
//!   replies. Record the defer-then-edit lifecycle where that contract
//!   lives; make no new publication or metric claims.
//!
//! Skills used: test-driven-development, verification-before-completion.

use super::*;
use two_bot_core::leveling::rank_text;

/// Read counter for the fence paths: any store read dials this endpoint.
/// (Intentional compact mirror of the ordering file's seam; the two
/// protected files share no helper module so each stands alone.)
struct FakePg {
    port: u16,
    connects: Arc<AtomicU64>,
    handle: JoinHandle<()>,
}

impl FakePg {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fake pg listen");
        let port = listener.local_addr().expect("fake pg addr").port();
        let connects = Arc::new(AtomicU64::new(0));
        let handle = tokio::spawn({
            let connects = connects.clone();
            async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        return;
                    };
                    connects.fetch_add(1, Ordering::Relaxed);
                    // Never answer: a fenced path must never get this far,
                    // and an unfenced one fails fast on shutdown.
                    drop(socket);
                }
            }
        });
        Self {
            port,
            connects,
            handle,
        }
    }

    fn pool(&self) -> PgPool {
        PgPoolOptions::new()
            .min_connections(0)
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_lazy(&format!(
                "postgres://ack_acceptance@127.0.0.1:{}/ack_acceptance",
                self.port
            ))
            .expect("lazy acceptance pool")
    }

    fn connects(&self) -> u64 {
        self.connects.load(Ordering::Relaxed)
    }

    fn shutdown(&self) {
        self.handle.abort();
    }
}

fn fenced_runtime(pg: &FakePg, origin: String) -> Arc<CommandRuntime> {
    let executor =
        ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).expect("mock executor");
    CommandRuntime::new(
        pg.pool(),
        executor,
        router_with_commands(gates(false, false)),
        GUILD,
        false,
    )
}

#[tokio::test]
async fn foreign_guild_rank_and_leaderboard_stay_silent_with_zero_reads() {
    let pg = FakePg::start().await;
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = fenced_runtime(&pg, origin);
    for name in ["rank", "leaderboard"] {
        let mut foreign = slash(name, Some(CHANNEL), Vec::new());
        foreign.guild_id = Some(Id::new(9999));
        runtime.on_interaction(&foreign).await;
    }
    pg.shutdown();

    assert!(
        mock.requests().is_empty(),
        "foreign-guild interactions stay silent"
    );
    assert_eq!(
        pg.connects(),
        0,
        "the guild fence runs before any store read"
    );
    drop(runtime);
    mock.shutdown().await;
}

#[test]
fn hostile_rank_name_renders_neutralized_single_line() {
    let rendered = rank_text(
        "<@123> @everyone\n**bold** `code` _x_ [y](z)",
        3,
        Some(1),
        9,
        500,
    );
    assert_eq!(
        rendered.lines().count(),
        3,
        "the hostile name collapses to one line, got {rendered:?}"
    );
    for raw in ["<@", "@everyone", "`code`"] {
        assert!(
            !rendered.contains(raw),
            "no raw {raw:?} survives, got {rendered:?}"
        );
    }
    let name_line = rendered.lines().next().expect("rank has a name line");
    let name_slot = name_line
        .strip_prefix("**")
        .and_then(|rest| rest.strip_suffix("**"))
        .expect("the name line keeps the pinned bold wrapper");
    assert!(
        !name_slot.contains("**"),
        "no raw \"**\" survives inside the name slot, got {rendered:?}"
    );
    assert!(
        rendered.contains('\u{200b}'),
        "mentions are neutralized with a zero-width break, got {rendered:?}"
    );
    assert!(
        rendered.contains("\\*\\*bold\\*\\*"),
        "markdown is escaped, got {rendered:?}"
    );
}

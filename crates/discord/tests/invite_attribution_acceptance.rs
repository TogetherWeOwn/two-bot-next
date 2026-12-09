//! Acceptance tests: invite-attribution tracker (snapshot-diff, non-retroactive).
//!
//! Failing-first spec for the parent invite-attribution build: the Builder
//! implements on the parent card until every test below passes. Change NO
//! expectations to make them pass; change the pipeline.
//!
//! Parent acceptance coverage, one observable per bullet:
//!
//! * (a) `INVITE_CREATE` seeds `{code, inviter, uses, max_uses, temporary}`:
//!   the staged seed write carries the cap and temporariness, and the next
//!   join measures growth against the seed.
//! * (b) A single-growth join credits the inviter end to end: `inviter_for` →
//!   `JoinInput.inviter_id` → funnel-row `metadata.inviterId` → buffered
//!   community-facts join write.
//! * (c) A no-movement join on a vanity guild files `vanity` (never an
//!   invite); the same silence on a guild without vanity (e.g. boosted but
//!   vanity-less) files `unknown`.
//! * (d) A join whose code was deleted before the check — failed REST read or
//!   successful read with the code missing — files `unknown` and never credits
//!   the stale inviter.
//! * (e) One join with two growing codes files the deterministic
//!   `ambiguous:a+b` (sorted; never order-dependent) with no inviter.
//! * (g) A pre-install join with no baseline files `unknown`
//!   (non-retroactive) and poisons nothing: later joins attribute normally.
//!
//! Log contract (RED on the current head — the pipeline emits no attribution
//! event today): every handled `MemberAdd` MUST emit exactly one INFO tracing
//! event carrying the filed `source` string, the joining member id, and the
//! credited inviter id when (and only when) a single code grew. Capture is a
//! single global subscriber whose writer fans out to a per-thread buffer, so
//! parallel tests cannot cross-talk (callsite interest is process-global) and
//! no wall clock is involved. Deterministic stamps only.
//!
//! Builder maintenance note: `snap()` below is the ONLY `InviteState` literal
//! in this file. When `max_uses`/`temporary` land on `InviteState`, extend
//! that one literal (assertion-neutral); every other construction spreads from
//! it. Sibling test files carry their own literals and need the same touch.
//!
//! No staging/prod data, no secrets, disposable seams only.

#[path = "support/deferred_capture_compat.rs"]
mod deferred_capture_compat;
use deferred_capture_compat::Healthy;

use std::str::FromStr;
use std::sync::Mutex;

use twilight_model::{
    gateway::{event::Event, payload::incoming::MemberAdd},
    guild::{Member, MemberFlags},
    id::Id,
    user::User,
    util::Timestamp,
};
use two_bot_core::{
    analytics_family::AnalyticsCategory, gateway_funnel::InviteSnapshotWrite, EventType,
    FunnelEvent, FunnelStore, InviteState, MemStore, NoopLeveling, RecordOutcome, Snowflake,
    StoredRow,
};
use two_bot_discord::{DeferredCommunityFacts, NoClassification, Pipeline, ScriptedInvites};

const GUILD: u64 = 100_000_000_000_000_001;
const A: u64 = 900_000_000_000_001_111;
const B: u64 = 900_000_000_000_001_222;
const C: u64 = 900_000_000_000_001_333;
const CH_TEXT: u64 = 200_000_000_000_000_001;
const INVITER: u64 = 900_000_000_000_007_099;

/// Scripted invite counter. Central literal: extend HERE when `max_uses` /
/// `temporary` land (see module docs); every test spreads from this helper.
fn snap(code: &str, uses: u64, inviter: Option<Snowflake>) -> InviteState {
    InviteState {
        code: code.to_owned(),
        uses,
        inviter_id: inviter,
        channel_id: Some(CH_TEXT),
        // Assertion-neutral (module docs): scripted counters carry no cap.
        max_uses: 0,
        temporary: false,
    }
}

fn stamp(s: &str) -> String {
    format!("2026-09-20T{s}.000Z")
}

fn ts(s: &str) -> Timestamp {
    Timestamp::from_str(&format!("2026-09-20T{s}.000+00:00")).expect("fixture stamp")
}

fn user(id: u64) -> User {
    User {
        accent_color: None,
        avatar: None,
        avatar_decoration: None,
        avatar_decoration_data: None,
        banner: None,
        bot: false,
        discriminator: 0,
        email: None,
        flags: None,
        global_name: None,
        id: Id::new(id),
        locale: None,
        mfa_enabled: None,
        name: "member".to_owned(),
        premium_type: None,
        primary_guild: None,
        public_flags: None,
        system: None,
        verified: None,
    }
}

fn join_event(member_id: u64, joined: &str) -> Event {
    Event::MemberAdd(Box::new(MemberAdd {
        guild_id: Id::new(GUILD),
        member: Member {
            avatar: None,
            avatar_decoration_data: None,
            banner: None,
            communication_disabled_until: None,
            deaf: false,
            flags: MemberFlags::empty(),
            joined_at: Some(ts(joined)),
            mute: false,
            nick: None,
            pending: false,
            premium_since: None,
            roles: vec![],
            user: user(member_id),
        },
    }))
}

/// `FunnelStore` that delegates persistence to `MemStore` and records every
/// staged invite-snapshot write for assertions.
#[derive(Debug, Default)]
struct RecordingStore {
    inner: MemStore,
    snapshots: Mutex<Vec<StagedSnapshot>>,
}

#[derive(Debug)]
struct StagedSnapshot {
    #[allow(dead_code)]
    replace_all: bool,
    #[allow(dead_code)]
    states_debug: String,
}

impl RecordingStore {
    fn rows(&self) -> Vec<StoredRow> {
        self.inner.rows()
    }
}

impl FunnelStore for RecordingStore {
    fn mark_bot(&self, guild_id: Snowflake, member_id: Snowflake) {
        self.inner.mark_bot(guild_id, member_id);
    }

    fn record(&self, event: FunnelEvent) -> RecordOutcome {
        self.inner.record(event)
    }

    fn touch_activity(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
        at: &str,
        family: AnalyticsCategory,
    ) {
        self.inner.touch_activity(guild_id, member_id, at, family);
    }

    fn next_message_rung(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
        at: &str,
    ) -> Option<EventType> {
        self.inner.next_message_rung(guild_id, member_id, at)
    }

    fn has_event(&self, guild_id: Snowflake, member_id: Snowflake, event_type: EventType) -> bool {
        self.inner.has_event(guild_id, member_id, event_type)
    }

    fn stage_invite_snapshot(&self, snapshot: InviteSnapshotWrite) {
        self.snapshots
            .lock()
            .expect("snapshot lock")
            .push(StagedSnapshot {
                replace_all: snapshot.replace_all,
                states_debug: format!("{:?}", snapshot.states),
            });
    }
}

type AttrPipeline = Pipeline<
    RecordingStore,
    NoopLeveling,
    DeferredCommunityFacts,
    ScriptedInvites,
    NoClassification,
>;

fn pipeline() -> (AttrPipeline, DeferredCommunityFacts) {
    let buffer = DeferredCommunityFacts::new();
    let pipeline = Pipeline::new(
        RecordingStore::default(),
        Some(NoopLeveling),
        Some(buffer.clone()),
        ScriptedInvites::new(),
        NoClassification,
    );
    (pipeline, buffer)
}

thread_local! {
    static CAPTURE_BUF: std::cell::RefCell<Option<Vec<u8>>> =
        const { std::cell::RefCell::new(None) };
}

/// `io::Write` that appends to the calling thread's capture buffer, when one
/// is armed by `capture_logs`. Events on threads without a buffer are dropped.
struct ThreadLocalSink;

impl std::io::Write for ThreadLocalSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        CAPTURE_BUF.with(|cell| {
            if let Some(vec) = cell.borrow_mut().as_mut() {
                vec.extend_from_slice(buf);
            }
        });
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Install the single process-global INFO subscriber once. Callsite interest
/// and max-level hints are process-global, so a per-test scoped subscriber
/// intermittently misses events under parallel runs; one global subscriber
/// keeps interest enabled while the thread-local writer keeps tests isolated.
fn ensure_global_subscriber() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(|| ThreadLocalSink)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

/// Run `run` under the shared global INFO subscriber and return the lines
/// logged on this thread. `Pipeline::handle` is synchronous, so the
/// attribution event is written on the test's own thread.
fn capture_logs(run: impl FnOnce()) -> Vec<String> {
    ensure_global_subscriber();
    CAPTURE_BUF.with(|cell| *cell.borrow_mut() = Some(Vec::new()));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    let bytes = CAPTURE_BUF.with(|cell| cell.borrow_mut().take().unwrap_or_default());
    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The single attribution log line for one join: names the filed source and
/// the joining member.
fn attribution_line<'a>(logs: &'a [String], source: &str, member_id: u64) -> &'a String {
    let member = member_id.to_string();
    let hits: Vec<&String> = logs
        .iter()
        .filter(|line| line.contains(source) && line.contains(member.as_str()))
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "exactly one attribution log per join (source={source} member={member}): {logs:?}"
    );
    hits[0]
}

fn join_row(pipeline: &AttrPipeline, member_id: u64) -> StoredRow {
    pipeline
        .handlers()
        .store()
        .rows()
        .into_iter()
        .find(|r| r.event_type == EventType::MemberJoin && r.member_id == Some(member_id))
        .expect("member_join row")
}

/// (b) Single-growth join credits the inviter end to end: funnel row source +
/// `metadata.inviterId` + buffered community-facts join write + log.
#[test]
fn single_growth_join_credits_inviter_end_to_end() {
    let (pipeline, buffer) = pipeline();
    pipeline
        .invite_source()
        .push(GUILD, vec![snap("twodev01", 5, Some(INVITER))]);
    pipeline.handle_at(&join_event(A, "12:00:00"), &stamp("12:00:00"));

    pipeline
        .invite_source()
        .push(GUILD, vec![snap("twodev01", 6, Some(INVITER))]);
    let logs = capture_logs(|| {
        pipeline.handle_at(&join_event(B, "12:30:00"), &stamp("12:30:00"));
    });

    let row = join_row(&pipeline, B);
    assert_eq!(row.source, "invite:twodev01");
    assert_eq!(
        row.metadata,
        Some(serde_json::json!({ "inviterId": INVITER.to_string() })),
        "funnel row persists the credited inviter"
    );
    let joins = buffer.take_joins().healthy();
    let fact = joins
        .iter()
        .find(|w| w.member_id == B)
        .expect("buffered join fact");
    assert_eq!(fact.inviter_id, Some(INVITER));
    // RED: no attribution log is emitted today.
    let line = attribution_line(&logs, "invite:twodev01", B);
    assert!(
        line.contains(&INVITER.to_string()),
        "log carries the credited inviter: {line}"
    );
}

/// (c) No-movement join on a vanity guild files `vanity` — never an invite,
/// never an inviter — and a guild without vanity (boosted or plain) files
/// `unknown` for the same silence.
#[test]
fn no_movement_join_files_vanity_or_unknown_never_an_invite() {
    let (vanity_pipeline, buffer) = pipeline();
    vanity_pipeline.set_guild_vanity(GUILD, true);
    vanity_pipeline.invite_source().push(GUILD, vec![]);
    let logs = capture_logs(|| {
        vanity_pipeline.handle_at(&join_event(A, "12:00:00"), &stamp("12:00:00"));
    });
    let row = join_row(&vanity_pipeline, A);
    assert_eq!(row.source, "vanity");
    assert_eq!(row.metadata, None, "vanity credits no inviter");
    assert_eq!(buffer.take_joins().healthy()[0].inviter_id, None);
    // RED: no per-edge log today.
    let line = attribution_line(&logs, "vanity", A);
    assert!(
        !line.contains(&INVITER.to_string()),
        "vanity log must not name an inviter: {line}"
    );

    let (plain, _) = pipeline();
    plain.invite_source().push(GUILD, vec![]);
    let logs = capture_logs(|| {
        plain.handle_at(&join_event(B, "12:30:00"), &stamp("12:30:00"));
    });
    let row = join_row(&plain, B);
    assert_eq!(row.source, "unknown");
    assert_eq!(row.metadata, None);
    attribution_line(&logs, "unknown", B);
}

/// (d) Deleted-before-check: a failed REST read and a successful read with the
/// code missing both file `unknown` and never credit the stale inviter.
#[test]
fn deleted_before_check_files_unknown_never_stale_inviter() {
    let (pipeline, buffer) = pipeline();
    pipeline
        .invite_source()
        .push(GUILD, vec![snap("gone01", 5, Some(INVITER))]);
    pipeline.handle_at(&join_event(A, "12:00:00"), &stamp("12:00:00"));

    // Failed read: no snapshot queued → baseline kept, join still records.
    let logs = capture_logs(|| {
        pipeline.handle_at(&join_event(B, "12:30:00"), &stamp("12:30:00"));
    });
    let row = join_row(&pipeline, B);
    assert_eq!(row.source, "unknown");
    assert_eq!(row.metadata, None, "failed read credits no stale inviter");
    attribution_line(&logs, "unknown", B);

    // Successful read with the code missing: pruned, not credited.
    pipeline.invite_source().push(GUILD, vec![]);
    let logs = capture_logs(|| {
        pipeline.handle_at(&join_event(C, "13:00:00"), &stamp("13:00:00"));
    });
    let row = join_row(&pipeline, C);
    assert_eq!(row.source, "unknown");
    assert_eq!(row.metadata, None, "deleted code credits no stale inviter");
    attribution_line(&logs, "unknown", C);

    assert!(
        buffer
            .take_joins()
            .healthy()
            .iter()
            .all(|w| w.inviter_id.is_none()),
        "no join after the delete carries the stale inviter"
    );
}

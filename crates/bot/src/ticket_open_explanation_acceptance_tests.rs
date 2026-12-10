#![cfg(test)]

//! Protected behavioral acceptance: Open explains in-flight ticket state and
//! the next eligible open time. Real runtime + store, guarded disposable
//! database, loopback Discord only. The builder must not edit this file.
//!
//! Baseline (pre-implementation) behavior, pinned by
//! `ticket_acceptance_tests::ticket_copy_duplicate_and_cooldown_refusals_are_pinned`:
//! every Existing with a channel says "You already have a ticket: <#...>", every
//! Existing without a channel says "Your ticket is still being created or
//! recovered.", and every Cooldown says "Please wait before opening another
//! ticket." This file requires state-aware refusals and a bounded Discord
//! next-try timestamp instead, with identical reserve decisions and zero
//! refusal effects. RED on baseline, GREEN after the paired implementation.
use super::*;
use crate::{
    command_runtime::CommandRuntime,
    discord_test_common::{MockRest, RestRequest, ScriptedResponse},
};
use serde_json::json;
use two_bot_testsupport::TestDatabase;

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        eprintln!("SKIP open-explanation acceptance: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable test database"),
    )
}

fn runtime(pool: PgPool, mock: &MockRest) -> Arc<TicketRuntime> {
    runtime_with_cooldown(pool, mock, COOLDOWN_SECONDS)
}

fn runtime_with_cooldown(
    pool: PgPool,
    mock: &MockRest,
    cooldown_seconds: u64,
) -> Arc<TicketRuntime> {
    let executor =
        ActionExecutor::with_proxy("ticket-test-token".into(), Some(mock.origin())).unwrap();
    let runtime = Arc::new(
        TicketRuntime::new(
            pool,
            executor,
            TicketConfig {
                guild_id: "100".into(),
                category_id: "200".into(),
                panel_channel_id: "700".into(),
                staff_role_id: "300".into(),
                cooldown_seconds,
            },
            HashMap::new(),
        )
        .unwrap(),
    );
    runtime.set_bot_id(400);
    runtime
}

fn button(action: TicketAction, guild: &str, actor: &str, username: &str, id: &str) -> Interaction {
    let custom_id = match action {
        TicketAction::Open => TICKET_OPEN_ID,
        TicketAction::Claim => TICKET_CLAIM_ID,
        TicketAction::Close => TICKET_CLOSE_ID,
    };
    serde_json::from_value(json!({
        "application_id":"400", "attachment_size_limit":10485760, "authorizing_integration_owners":{"0":guild},
        "id":id, "token":format!("ticket-test-{id}"), "type":3, "version":1,
        "guild_id":guild, "channel":{"id":"600","type":0,"name":"ticket-member","permissions":"0"},
        "data":{"custom_id":custom_id,"component_type":2},
        "member":{
            "roles":[], "permissions":"0", "deaf":false,"mute":false,"flags":0,
            "user":{"id":actor,"username":username,"discriminator":"0","avatar":null}
        }
    }))
    .expect("synthetic wire-format ticket button")
}

fn open_button(actor: &str) -> Interaction {
    button(TicketAction::Open, "100", actor, "Member Name", "800")
}

fn category_doc() -> Value {
    json!({"id":"200","guild_id":"100","type":4})
}

/// Refusal-path double: the category fetch succeeds, everything else is a
/// loud 500 so any extra Discord work (channel create/post/delete) is both
/// recorded and would fail the runtime if attempted.
async fn refusal_mock() -> MockRest {
    MockRest::with_responder(|request| {
        if request.method == "GET" && request.path.ends_with("/channels/200") {
            ScriptedResponse::json(200, category_doc())
        } else {
            ScriptedResponse::status(500)
        }
    })
    .await
}

/// Router-path double: defer + category + edit succeed, everything else 500.
async fn router_mock() -> MockRest {
    MockRest::with_responder(|request| {
        if request.path.ends_with("/callback") {
            ScriptedResponse::status(204)
        } else if request.method == "GET" && request.path.ends_with("/channels/200") {
            ScriptedResponse::json(200, category_doc())
        } else if request.method == "PATCH" {
            ScriptedResponse::json(200, json!({"id":"900"}))
        } else {
            ScriptedResponse::status(500)
        }
    })
    .await
}

fn member_reply(result: Result<String>) -> String {
    match result {
        Ok(reply) => reply,
        Err(error) => error.reply(),
    }
}

async fn ticket_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tickets")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn transcript_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM ticket_transcripts")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn assert_only_category_get(requests: &[RestRequest]) {
    assert_eq!(
        requests.len(),
        1,
        "a refusal fetches the category once and does nothing else: {requests:?}"
    );
    assert_eq!(requests[0].method, "GET");
    assert!(
        requests[0].path.ends_with("/channels/200"),
        "unexpected refusal request: {:?}",
        requests[0]
    );
}

fn assert_no_mutating_discord(requests: &[RestRequest]) {
    for request in requests {
        assert!(
            request.method == "GET"
                || request.path.ends_with("/callback")
                || request.method == "PATCH",
            "refusal must not create/post/delete Discord state: {:?}",
            request
        );
        assert!(
            !request.path.ends_with("/channels/600/messages")
                && !request.path.contains("/guilds/100/channels"),
            "no channel or control work on refusal: {request:?}"
        );
    }
    assert!(
        !requests
            .iter()
            .any(|r| r.method == "POST" && !r.path.ends_with("/callback")),
        "no POST work on refusal: {requests:?}"
    );
    assert!(
        !requests.iter().any(|r| r.method == "DELETE"),
        "no DELETE work on refusal: {requests:?}"
    );
    assert!(
        !requests.iter().any(|r| r.method == "PUT"),
        "no permission work on refusal: {requests:?}"
    );
}

/// Parse every complete `<t:SECONDS:STYLE>` token, retaining order and style.
/// Malformed tokens fail rather than masquerading as an omitted timestamp.
fn discord_timestamps(reply: &str) -> Vec<(u64, char)> {
    let mut timestamps = Vec::new();
    let mut rest = reply;
    while let Some(start) = rest.find("<t:") {
        let (token, suffix) = rest[start + 3..]
            .split_once('>')
            .expect("Discord timestamp must be terminated");
        let (seconds, style) = token
            .split_once(':')
            .expect("Discord timestamp must include its style");
        let seconds = seconds.parse().expect("Discord timestamp seconds");
        let mut chars = style.chars();
        let style = chars.next().expect("Discord timestamp style");
        assert!("tTdDfFR".contains(style) && chars.next().is_none());
        timestamps.push((seconds, style));
        rest = suffix;
    }
    timestamps
}

fn assert_next_try_timestamps(reply: &str, expected_seconds: u64) {
    assert_eq!(
        discord_timestamps(reply),
        vec![(expected_seconds, 'F'), (expected_seconds, 'R')],
        "next-try reply needs the complete absolute/relative pair at the same upward-rounded deadline: {reply}"
    );
}

/// Exclude only validated timestamp tokens from disclosure checks. Mentions,
/// channel URLs and bare channel identifiers elsewhere remain observable.
fn without_discord_timestamps(reply: &str) -> String {
    discord_timestamps(reply);
    let mut text = String::new();
    let mut rest = reply;
    while let Some(start) = rest.find("<t:") {
        text.push_str(&rest[..start]);
        rest = rest[start..]
            .split_once('>')
            .expect("validated timestamp")
            .1;
    }
    text.push_str(rest);
    text
}

async fn stored_ticket_state(pool: &PgPool) -> (Vec<Value>, Vec<Value>) {
    let tickets = sqlx::query_scalar("SELECT to_jsonb(t) FROM tickets t ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    let transcripts = sqlx::query_scalar(
        "SELECT to_jsonb(t) FROM ticket_transcripts t ORDER BY to_jsonb(t)::text",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (tickets, transcripts)
}

async fn setup_open(runtime: &TicketRuntime, id: &str, opener: &str, channel: &str) {
    assert!(matches!(
        runtime.store.reserve(id, opener, 0, 0).await.unwrap(),
        OpenResult::Created(_)
    ));
    runtime.store.record_channel(id, channel).await.unwrap();
    runtime.store.activate(id, channel).await.unwrap();
}

async fn setup_closing(runtime: &TicketRuntime, id: &str, opener: &str, channel: &str, now: i64) {
    setup_open(runtime, id, opener, channel).await;
    runtime.store.begin_close(id, now).await.unwrap();
}

async fn wait_for_reply(mock: &MockRest, id: &str) -> Value {
    let suffix = format!("/ticket-test-{id}/messages/@original");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = mock
                .requests()
                .into_iter()
                .find(|request| request.method == "PATCH" && request.path.ends_with(&suffix))
            {
                return serde_json::from_slice(&request.body).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("shared router must finish its deferred reply")
}

fn assert_mentions_suppressed(body: &Value) {
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    for key in ["users", "roles"] {
        assert!(
            body["allowed_mentions"][key].is_null() || body["allowed_mentions"][key] == json!([]),
            "no explicit ping allowlist in {body}"
        );
    }
    assert_ne!(body["allowed_mentions"]["replied_user"], json!(true));
}

// Reserve decisions are unchanged: cooldown boundary is exact and an active
// ticket keeps precedence over cooldown. CONTROL via store decisions only
// (no inner-shape pin, so the enriched projection stays compatible).
#[tokio::test]
async fn cooldown_boundary_and_active_precedence_are_preserved() {
    let Some(db) = database().await else { return };
    let mock = refusal_mock().await;
    let tickets = runtime(db.pool().clone(), &mock);

    // Exact boundary: just-before refuses, exactly-at and after reserve.
    assert!(matches!(
        tickets
            .store
            .reserve("bd-1", "510", 0, COOLDOWN_SECONDS)
            .await
            .unwrap(),
        OpenResult::Created(_)
    ));
    // Close it so only the cooldown (last_created_at = 0) remains.
    tickets.store.record_channel("bd-1", "630").await.unwrap();
    tickets.store.activate("bd-1", "630").await.unwrap();
    let closing = tickets.store.begin_close("bd-1", 1).await.unwrap();
    tickets
        .store
        .save_transcript(
            "bd-1",
            closing.closing_started_at.unwrap(),
            2,
            format_transcript(vec![]),
        )
        .await
        .unwrap();
    tickets.store.finish_cleanup("bd-1", 3).await.unwrap();
    assert!(matches!(
        tickets
            .store
            .reserve("bd-2", "510", 299_999, COOLDOWN_SECONDS)
            .await
            .unwrap(),
        OpenResult::Refused(_)
    ));
    assert!(matches!(
        tickets
            .store
            .reserve("bd-3", "510", 300_000, COOLDOWN_SECONDS)
            .await
            .unwrap(),
        OpenResult::Created(_)
    ));

    // Active precedence: with an active ticket, reserve refuses even where a
    // bare cooldown would also refuse; the refusal is the active-ticket one.
    // Opener 511 holds an active Creating reservation from t=0.
    assert!(matches!(
        tickets
            .store
            .reserve("ap-1", "511", 0, COOLDOWN_SECONDS)
            .await
            .unwrap(),
        OpenResult::Created(_)
    ));
    let active_refusal = tickets
        .store
        .reserve("ap-2", "511", 1, COOLDOWN_SECONDS)
        .await
        .unwrap();
    assert!(
        matches!(active_refusal, OpenResult::Refused(_)),
        "active ticket refuses"
    );
    // Same timestamps without an active ticket would be a cooldown refusal;
    // both refuse, but the runtime renders them differently (state vs time).
    // That rendering split is pinned by the state and cooldown tests above.
    // Rows: bd-1 (closed), bd-3 (active at boundary), ap-1 (active).
    assert_eq!(ticket_count(db.pool()).await, 3);
    assert!(mock.requests().is_empty(), "store-only, no Discord");
    db.close().await.unwrap();
    mock.shutdown().await;
}

// Per-(guild, opener) isolation: the same opener in another guild and another
// member in the same guild are unaffected, and neither learns the other's
// channel. CONTROL.
#[tokio::test]
async fn same_opener_in_other_guild_and_other_member_are_isolated() {
    let Some(db) = database().await else { return };
    let mock = refusal_mock().await;
    let tickets = runtime(db.pool().clone(), &mock);
    setup_open(&tickets, "iso-mine", "500", "640").await;

    // Same opener, other guild: a fresh reserve, not a refusal.
    let other_guild = TicketStore::new(db.pool().clone(), "101".into()).unwrap();
    let cross = other_guild.reserve("iso-cross", "500", 0, 0).await.unwrap();
    assert!(
        matches!(cross, OpenResult::Created(_)),
        "guild isolation: same opener may open elsewhere"
    );

    // Other member, same guild: also a fresh reserve.
    let peer = tickets
        .store
        .reserve("iso-peer", "501", 0, 0)
        .await
        .unwrap();
    assert!(
        matches!(peer, OpenResult::Created(_)),
        "opener isolation: another member may open"
    );

    // Neither new ticket discloses the existing channel.
    let stored: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT id, channel_id FROM tickets WHERE id IN ('iso-cross', 'iso-peer')")
            .fetch_all(db.pool())
            .await
            .unwrap();
    for (id, channel) in stored {
        assert_ne!(
            channel.as_deref(),
            Some("640"),
            "no cross-ticket leak into {id}"
        );
    }
    assert!(mock.requests().is_empty(), "store-only, no Discord");
    db.close().await.unwrap();
    mock.shutdown().await;
}

// Concurrent double Open keeps a single reservation: one Created, one
// Refused, one row. CONTROL: the per-(guild, opener) lock still serializes
// inside the reservation transaction (no extra preflight decides eligibility).
#[tokio::test]
async fn concurrent_double_open_keeps_single_row() {
    let Some(db) = database().await else { return };
    let mock = refusal_mock().await;
    let tickets = runtime(db.pool().clone(), &mock);
    let (first, second) = tokio::join!(
        tickets.store.reserve("race-1", "500", 0, 0),
        tickets.store.reserve("race-2", "500", 0, 0)
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let created = [&first, &second]
        .iter()
        .filter(|r| matches!(r, OpenResult::Created(_)))
        .count();
    let refused = [&first, &second]
        .iter()
        .filter(|r| matches!(r, OpenResult::Refused(_)))
        .count();
    assert_eq!((created, refused), (1, 1), "exactly one reservation wins");
    assert_eq!(ticket_count(db.pool()).await, 1);
    assert!(mock.requests().is_empty(), "store-only, no Discord");
    db.close().await.unwrap();
    mock.shutdown().await;
}

// Invalid stored timestamps and sick stores stay honest: a generic failure,
// never cooldown copy or a fabricated timestamp. CONTROL.
#[tokio::test]
async fn invalid_timestamp_and_store_failure_stay_honest() {
    let Some(db) = database().await else { return };

    // Invalid created_at breaks the reservation's timestamptz ordering, so the
    // store errors and the runtime must not call it a cooldown.
    sqlx::query(
        "INSERT INTO tickets (id, guild_id, opener_id, status, created_at) VALUES ('bad-ts', '100', '500', 'closed', 'not-a-timestamp')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let mock = refusal_mock().await;
    let tickets = runtime(db.pool().clone(), &mock);
    let bad_result = tickets
        .execute(&open_button("500"), TicketAction::Open)
        .await;
    let bad_is_storage = matches!(
        &bad_result,
        Err(Failure::Store(StoreError::Database(_)))
            | Err(Failure::Store(StoreError::InvalidRow(_)))
    );
    let bad_reply = member_reply(bad_result);
    let bad_requests = mock.requests();
    mock.shutdown().await;
    assert!(
        bad_is_storage,
        "invalid row is a store failure: {bad_reply}"
    );
    assert!(
        discord_timestamps(&bad_reply).is_empty(),
        "no fabricated timestamp on store failure: {bad_reply}"
    );
    assert!(
        !bad_reply.to_lowercase().contains("next"),
        "store failure is not a next-try hint: {bad_reply}"
    );
    assert_eq!(bad_requests.len(), 1, "category fetch precedes the failure");

    // Sick store (tables dropped): same honest generic failure, no cooldown.
    sqlx::query("DROP TABLE ticket_transcripts")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("DROP TABLE tickets")
        .execute(db.pool())
        .await
        .unwrap();
    let mock = refusal_mock().await;
    let sick = runtime(db.pool().clone(), &mock);
    let sick_result = sick.execute(&open_button("501"), TicketAction::Open).await;
    let sick_reply = member_reply(sick_result);
    let sick_requests = mock.requests();
    // The disposable database is dropped by close even without its tables.
    db.close().await.unwrap();
    mock.shutdown().await;

    assert!(
        sick_reply.to_lowercase().contains("failed")
            || sick_reply.to_lowercase().contains("try again"),
        "sick store is an honest failure: {sick_reply}"
    );
    assert!(
        discord_timestamps(&sick_reply).is_empty(),
        "no timestamp on store failure: {sick_reply}"
    );
    assert_eq!(sick_requests.len(), 1);
}

// Actual button path: a hostile display name pressing Open on a Closing
// ticket gets a private state-aware refusal with suppressed mentions and no
// Discord work beyond defer + category + edit. RED on the copy (baseline says
// "already have a ticket"), CONTROL on the ephemeral/suppression/no-work
// shape.
#[tokio::test]
async fn router_refusal_is_private_suppressed_and_state_aware_with_hostile_name() {
    let Some(db) = database().await else { return };
    let mock = router_mock().await;
    let tickets = runtime(db.pool().clone(), &mock);
    setup_closing(&tickets, "router-closing", "500", "650", 10).await;
    let commands = CommandRuntime::with_tickets(
        db.pool().clone(),
        tickets.executor.clone(),
        Arc::clone(&tickets),
    );
    let hostile = button(
        TicketAction::Open,
        "100",
        "500",
        "@everyone <@&300> <@501> hostile",
        "810",
    );
    commands.on_interaction(&hostile).await;
    let reply = wait_for_reply(&mock, "810").await;
    let requests = mock.requests();
    let tickets_after = ticket_count(db.pool()).await;
    let transcripts_after = transcript_count(db.pool()).await;
    db.close().await.unwrap();
    mock.shutdown().await;

    assert_eq!(tickets_after, 1, "refusal creates no row");
    assert_eq!(transcripts_after, 0, "refusal captures no transcript");
    let content = reply["content"].as_str().expect("router reply content");
    let lower = content.to_lowercase();
    assert!(
        lower.contains("clos"),
        "router refusal names the closing state: {content}"
    );
    assert!(
        !content.contains("<#650>"),
        "closing channel is not presented as ready: {content}"
    );
    assert!(
        !content.contains("@everyone") && !content.contains("<@&") && !content.contains("<@501>"),
        "hostile name never leaks into the reply: {content}"
    );
    assert_mentions_suppressed(&reply);

    let defers: Vec<Value> = requests
        .iter()
        .filter(|r| r.path.ends_with("/callback"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(defers.len(), 1, "one defer");
    assert_eq!(defers[0]["type"], 5);
    assert_eq!(defers[0]["data"]["flags"], 64, "defer is ephemeral");
    assert_no_mutating_discord(&requests);
    assert!(
        requests
            .iter()
            .any(|r| r.method == "GET" && r.path.ends_with("/channels/200")),
        "refusal still validates the category: {requests:?}"
    );
}

// Cooldown never discloses transcript bodies or another member's channel.
// CONTROL: the bare baseline reply already avoids both; the enriched reply
// must keep that property.
#[tokio::test]
async fn cooldown_does_not_disclose_transcript_or_other_member_channel() {
    assert_cooldown_disclosure_collision(4_102_445_360_000, 4_102_445_660).await;
}

async fn assert_cooldown_disclosure_collision(created: i64, expected_seconds: u64) {
    let Some(db) = database().await else { return };
    const SENTINEL: &str = "SENTINEL_PRIVATE_SUPPORT_DETAIL_MUST_NOT_LEAK";
    let mock = refusal_mock().await;
    let tickets = runtime(db.pool().clone(), &mock);
    // Other member's usable ticket.
    setup_open(&tickets, "leak-other", "501", "660").await;
    // My closed ticket with a transcript body carrying the sentinel.
    assert!(matches!(
        tickets
            .store
            .reserve("leak-mine", "500", created, 0)
            .await
            .unwrap(),
        OpenResult::Created(_)
    ));
    tickets
        .store
        .record_channel("leak-mine", "661")
        .await
        .unwrap();
    tickets.store.activate("leak-mine", "661").await.unwrap();
    let closing = tickets
        .store
        .begin_close("leak-mine", created + 1)
        .await
        .unwrap();
    let snapshot = TranscriptSnapshot {
        content: format!("[1970-01-01T00:00:00.000Z] member: {SENTINEL}"),
        message_count: 1,
    };
    tickets
        .store
        .save_transcript(
            "leak-mine",
            closing.closing_started_at.unwrap(),
            created + 2,
            snapshot,
        )
        .await
        .unwrap();
    tickets
        .store
        .finish_cleanup("leak-mine", created + 3)
        .await
        .unwrap();

    let before = stored_ticket_state(db.pool()).await;
    let reply = member_reply(
        tickets
            .execute(&open_button("500"), TicketAction::Open)
            .await,
    );
    let after = stored_ticket_state(db.pool()).await;
    let requests = mock.requests();
    db.close().await.unwrap();
    mock.shutdown().await;

    assert_eq!(
        after, before,
        "refusal leaves all ticket/transcript state unchanged"
    );
    assert_eq!((after.0.len(), after.1.len()), (2, 1));
    assert_only_category_get(&requests);
    assert_next_try_timestamps(&reply, expected_seconds);
    assert!(
        !reply.contains(SENTINEL),
        "cooldown never leaks transcript bodies: {reply}"
    );
    let non_timestamp_text = without_discord_timestamps(&reply);
    assert!(
        !reply.contains("<#660>") && !non_timestamp_text.contains("660"),
        "cooldown never names another member's channel outside a timestamp: {reply}"
    );
    assert!(
        !reply.contains("<#661>") && !non_timestamp_text.contains("661"),
        "cooldown never names the closed channel outside a timestamp: {reply}"
    );
    for disclosure in [
        "<#660>",
        "<#661>",
        "channel 660",
        "channel 661",
        "https://discord.com/channels/100/660",
        "https://discord.com/channels/100/661",
    ] {
        let contaminated = format!("{reply} {disclosure}");
        let text = without_discord_timestamps(&contaminated);
        assert!(
            text.contains("660") || text.contains("661"),
            "excluding timestamps must not hide channel disclosures: {contaminated}"
        );
    }
}

// Wrong-guild Open still refuses before any storage or Discord work.
// CONTROL.
#[tokio::test]
async fn wrong_guild_still_refuses_before_storage_or_discord() {
    let Some(db) = database().await else { return };
    let mock = refusal_mock().await;
    let tickets = runtime(db.pool().clone(), &mock);
    let foreign = button(TicketAction::Open, "999", "500", "Member Name", "811");
    let result = tickets.execute(&foreign, TicketAction::Open).await;
    assert!(
        matches!(
            result,
            Err(Failure::Store(StoreError::Domain(TicketError::WrongGuild)))
        ),
        "wrong guild is a domain refusal"
    );
    assert_eq!(ticket_count(db.pool()).await, 0);
    assert!(mock.requests().is_empty(), "refused before any Discord");
    db.close().await.unwrap();
    mock.shutdown().await;
}

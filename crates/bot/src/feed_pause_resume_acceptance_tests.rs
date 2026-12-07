//! Protected command/store/poller lifecycle acceptance. No feature emulation:
//! raw slash inputs go through CommandRuntime and the real disposable DB store.
#![cfg(test)]

#[path = "feed_pending_evidence_acceptance_tests.rs"]
mod pending_evidence_acceptance_tests;

use super::*;
use serde_json::Value;
use twilight_model::application::interaction::Interaction;
use two_bot_core::RouterGates;

use crate::command_runtime::{router_with_commands, CommandRuntime};

fn slash(name: &str, id: Option<&str>, permission: u64, guild: &str) -> Interaction {
    serde_json::from_value(json!({
        "application_id":"1111", "authorizing_integration_owners":{"0":guild},
        "id":"7007", "token":"synthetic-feed-lifecycle-token", "type":2, "attachment_size_limit":10485760,
        "guild_id":guild, "channel_id":CHANNEL, "entitlements":[],
        "member":{"user":{"id":"88","username":"fixture-admin","discriminator":"0", "bot":false, "mfa_enabled":false},
                  "permissions":permission.to_string(), "roles":[], "deaf":false, "mute":false, "flags":0, "joined_at":null},
        "data":{"id":"1","name":name,"type":1,
                "options":id.map_or_else(|| json!([]), |id| json!([{"name":"id","type":3,"value":id}]))}
    })).expect("valid synthetic slash interaction")
}

async fn invoke(
    pool: &PgPool,
    name: &str,
    id: Option<&str>,
    permission: u64,
    guild: &str,
) -> String {
    invoke_interaction(pool, &slash(name, id, permission, guild)).await
}

async fn invoke_interaction(pool: &PgPool, interaction: &Interaction) -> String {
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204)],
        ScriptedResponse::json(200, json!({"id":"9001"})),
    )
    .await;
    let runtime = CommandRuntime::new(
        pool.clone(),
        executor(&mock),
        router_with_commands(RouterGates {
            configured_guild: Some(2222),
            scorecard: false,
            automations: true,
            announcements: true,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
        }),
        2222,
        true,
    );
    runtime.on_interaction(interaction).await;
    let requests = mock.requests();
    let mut replies = Vec::new();
    for request in &requests {
        assert!(
            !request.path.contains("/channels/"),
            "lifecycle commands must not post to a channel"
        );
        let body: Value = serde_json::from_slice(&request.body).expect("command response JSON");
        let data = if request.method == "PATCH" {
            &body
        } else {
            &body["data"]
        };
        if let Some(content) = data["content"].as_str() {
            assert_eq!(data["allowed_mentions"]["parse"], json!([]));
            assert!(content.encode_utf16().count() <= 2000);
            replies.push(content.to_owned());
        }
        if request.method == "POST" {
            assert_eq!(
                body["data"]["flags"].as_u64().unwrap_or(0) & 64,
                64,
                "member command replies/defer must be ephemeral"
            );
        }
    }
    mock.shutdown().await;
    assert_eq!(
        replies.len(),
        1,
        "one truthful lifecycle reply, got {replies:?}"
    );
    replies.remove(0)
}

/// Silence-aware invocation for the foreign-guild refusal case. The shared
/// router maps every generic builtin (including `feed-add`/`feed-remove`)
/// from a foreign guild to `SlashOutcome::Ignore`, and `on_interaction`
/// stays silent on `Ignore`, so zero REST requests is the correct
/// no-effects posture — not one reply.
async fn invoke_silent(pool: &PgPool, name: &str, id: Option<&str>, permission: u64, guild: &str) {
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204)],
        ScriptedResponse::json(200, json!({"id":"9001"})),
    )
    .await;
    let runtime = CommandRuntime::new(
        pool.clone(),
        executor(&mock),
        router_with_commands(RouterGates {
            configured_guild: Some(2222),
            scorecard: false,
            automations: true,
            announcements: true,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
        }),
        2222,
        true,
    );
    runtime
        .on_interaction(&slash(name, id, permission, guild))
        .await;
    let requests = mock.requests();
    mock.shutdown().await;
    assert!(
        requests.is_empty(),
        "foreign-guild {name} stays silent, got {} request(s)",
        requests.len()
    );
}

async fn command(pool: &PgPool, name: &str, id: &str) -> String {
    invoke(pool, name, Some(id), 32, GUILD).await
}

async fn enabled(pool: &PgPool, id: &str) -> bool {
    sqlx::query_scalar("SELECT enabled FROM feed_relays WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("relay still exists")
}

async fn snapshot(pool: &PgPool, lifecycle_fields: bool) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
          'relays', (SELECT coalesce(jsonb_agg(CASE WHEN $1 THEN to_jsonb(r)
                       ELSE to_jsonb(r) - 'enabled' - 'updated_at' END ORDER BY id), '[]'::jsonb)
                     FROM feed_relays r),
          'deliveries', (SELECT coalesce(jsonb_agg(to_jsonb(d) ORDER BY feed_id, item_key), '[]'::jsonb)
                         FROM feed_deliveries d))"
    ).bind(lifecycle_fields).fetch_one(pool).await.expect("snapshot every feed/ledger column")
}

async fn accepted(pool: &PgPool, relay: &FeedRelay, index: usize) -> FeedPost {
    let post = seed_pending(pool, relay, index).await;
    assert!(store::mark_delivered(
        pool,
        GUILD,
        &post,
        &format!("pending-seed-{index}"),
        "9001",
        now_millis_for_test()
    )
    .await
    .unwrap());
    store::mark_checked(pool, GUILD, &relay.id, 123456)
        .await
        .unwrap();
    post
}

fn recovery_reply(reply: &str) {
    let lower = reply.to_ascii_lowercase();
    assert!(
        lower.contains("recover") || lower.contains("pending"),
        "explain the recovery refusal: {reply}"
    );
    assert!(
        lower.contains("retry") || lower.contains("try again"),
        "give an actionable retry after recovery: {reply}"
    );
    assert!(
        !lower.starts_with("paused"),
        "must not announce success while still enabled: {reply}"
    );
}

#[tokio::test]
async fn pause_is_idempotent_and_preserves_identity_high_water_and_complete_receipts() {
    let db = fixture().await;
    let relay = feed("pause-history");
    store::add_feed(db.pool(), &relay).await.unwrap();
    store::add_feed(db.pool(), &feed("other-relay"))
        .await
        .unwrap();
    accepted(db.pool(), &relay, 0).await;
    let before = snapshot(db.pool(), false).await;
    let reply = command(db.pool(), "feed-pause", &relay.id).await;
    let paused = !enabled(db.pool(), &relay.id).await;
    let again = command(db.pool(), "feed-pause", &relay.id).await;
    assert_eq!(
        snapshot(db.pool(), false).await,
        before,
        "do not delete/re-add or rewrite delivery evidence"
    );
    assert!(
        enabled(db.pool(), "other-relay").await,
        "pause only the selected relay"
    );
    assert!(
        paused && !enabled(db.pool(), &relay.id).await,
        "pause must commit disabled state: {reply}"
    );
    assert!(reply.to_ascii_lowercase().contains("paused"));
    assert!(
        again.to_ascii_lowercase().contains("already")
            && again.to_ascii_lowercase().contains("paused"),
        "truthful no-op: {again}"
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn lifecycle_commands_refuse_insufficient_permissions_foreign_guilds_and_unknown_ids_without_writes(
) {
    let db = fixture().await;
    for name in ["feed-pause", "feed-resume"] {
        let mut relay = feed(name);
        relay.enabled = name == "feed-pause";
        store::add_feed(db.pool(), &relay).await.unwrap();
        for (permission, guild) in [(0, GUILD), (8192, GUILD), (32, "9999")] {
            let before = snapshot(db.pool(), true).await;
            if guild != GUILD {
                invoke_silent(db.pool(), name, Some(&relay.id), permission, guild).await;
                assert_eq!(
                    snapshot(db.pool(), true).await,
                    before,
                    "refused {name} must not alter either guild"
                );
                continue;
            }
            let reply = invoke(db.pool(), name, Some(&relay.id), permission, guild).await;
            assert_eq!(
                snapshot(db.pool(), true).await,
                before,
                "refused {name} must not alter either guild"
            );
            let lower = reply.to_ascii_lowercase();
            if permission != 32 {
                assert!(
                    lower.contains("manage server") || lower.contains("manage guild"),
                    "same authority as add/remove: {reply}"
                );
            } else {
                assert!(
                    lower.contains("guild") || lower.contains("server"),
                    "foreign-guild refusal: {reply}"
                );
            }
        }
        let before = snapshot(db.pool(), true).await;
        let reply = command(db.pool(), name, "not-a-relay").await;
        assert_eq!(snapshot(db.pool(), true).await, before);
        let lower = reply.to_ascii_lowercase();
        assert!(
            lower.contains("not found") || lower.contains("no feed") || lower.contains("no relay"),
            "unknown ID is not success: {reply}"
        );
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_list_includes_paused_ids_and_status_without_cross_guild_reads_or_writes() {
    let db = fixture().await;
    let active = feed("visible-alpha");
    let mut paused = feed("visible-beta");
    paused.enabled = false;
    let mut foreign = feed("foreign-private-relay");
    foreign.guild_id = "9999".into();
    for relay in [&active, &paused, &foreign] {
        store::add_feed(db.pool(), relay).await.unwrap();
    }
    let before = snapshot(db.pool(), true).await;
    let reply = invoke(db.pool(), "feed-list", None, 32, GUILD).await;
    assert_eq!(
        snapshot(db.pool(), true).await,
        before,
        "discovery is read-only"
    );
    assert!(!reply.contains(&foreign.id));
    for (relay, state) in [(&active, "enabled"), (&paused, "paused")] {
        let row = reply
            .lines()
            .find(|line| line.starts_with(&format!("`{}`", relay.id)))
            .expect("stable lifecycle ID remains discoverable in runtime output");
        assert!(
            row.to_ascii_lowercase().contains(state),
            "missing {state}: {row}"
        );
        assert!(row.contains(&relay.source));
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn repeated_pause_resume_cycles_preserve_receipts_and_state_across_reopened_pools() {
    let db = fixture().await;
    let relay = feed("lifecycle-cycles");
    store::add_feed(db.pool(), &relay).await.unwrap();
    accepted(db.pool(), &relay, 0).await;
    let before = snapshot(db.pool(), false).await;
    for _ in 0..3 {
        for (name, want_enabled) in [("feed-pause", false), ("feed-resume", true)] {
            let peer = db.independent_pool().await.unwrap();
            let reply = command(&peer, name, &relay.id).await;
            let actual = enabled(&peer, &relay.id).await;
            assert_eq!(
                snapshot(&peer, false).await,
                before,
                "cycles must not reset dedup state"
            );
            peer.close().await;
            assert_eq!(
                actual, want_enabled,
                "{name} must persist across restart: {reply}"
            );
        }
    }
    db.close().await.unwrap();
}

async fn pending_refusal(expired: bool, tokenless: bool) {
    let db = fixture().await;
    let relay = feed("pending-pause");
    store::add_feed(db.pool(), &relay).await.unwrap();
    seed_pending(db.pool(), &relay, 0).await;
    if expired {
        expire(db.pool()).await;
    }
    if tokenless {
        sqlx::query("UPDATE feed_deliveries SET claim_token = NULL, claimed_at = NULL")
            .execute(db.pool())
            .await
            .unwrap();
    }
    let before = snapshot(db.pool(), true).await;
    let reply = command(db.pool(), "feed-pause", &relay.id).await;
    assert!(
        enabled(db.pool(), &relay.id).await,
        "never strand pending recovery behind disabled discovery"
    );
    assert_eq!(
        snapshot(db.pool(), true).await,
        before,
        "including original lease/token/timestamps"
    );
    recovery_reply(&reply);
    db.close().await.unwrap();
}

#[tokio::test]
async fn pause_refuses_a_current_pending_lease() {
    pending_refusal(false, false).await;
}

#[tokio::test]
async fn pause_retries_only_after_nonce_recovery_settles_without_a_repost() {
    let db = fixture().await;
    let relay = feed("pause-recovery");
    store::add_feed(db.pool(), &relay).await.unwrap();
    let post = seed_pending(db.pool(), &relay, 0).await;
    expire(db.pool()).await;
    let refusal = command(db.pool(), "feed-pause", &relay.id).await;
    assert!(enabled(db.pool(), &relay.id).await);
    let mock = MockRest::start(vec![me(), history(&post)], ScriptedResponse::status(500)).await;
    let reopened = db.independent_pool().await.unwrap();
    run_once(&reopened, &executor(&mock), GUILD, &Items(Vec::new()))
        .await
        .unwrap();
    assert_eq!(states(&reopened).await, (1, 0));
    assert_eq!(
        post_count(&mock),
        0,
        "accepted nonce is reconciled, never blindly posted"
    );
    let before = snapshot(&reopened, false).await;
    let reply = command(&reopened, "feed-pause", &relay.id).await;
    let paused = !enabled(&reopened, &relay.id).await;
    assert_eq!(snapshot(&reopened, false).await, before);
    mock.shutdown().await;
    reopened.close().await;
    recovery_reply(&refusal);
    assert!(paused, "retry after settlement can pause: {reply}");
    db.close().await.unwrap();
}

#[tokio::test]
async fn completed_pause_fences_fresh_claims_and_stale_polled_snapshot_fetches() {
    let db = fixture().await;
    let relay = feed("pause-stale-snapshot");
    store::add_feed(db.pool(), &relay).await.unwrap();
    let before = snapshot(db.pool(), false).await;
    let reply = command(db.pool(), "feed-pause", &relay.id).await;
    let paused = !enabled(db.pool(), &relay.id).await;
    let reopened = db.independent_pool().await.unwrap();
    let post = plan_post(&relay, &item(0)).unwrap();
    let claim = store::claim_fresh_delivery(
        &reopened,
        GUILD,
        &post,
        "after-completed-pause",
        now_millis_for_test(),
    )
    .await
    .unwrap();
    // Release a baseline's wrongly admitted claim so the stale-fetch observation
    // is not masked by a synthetic pending row. The final snapshot still proves
    // the correct path never left evidence behind.
    if claim.is_some() {
        assert!(
            store::release_unposted(&reopened, GUILD, &post, "after-completed-pause")
                .await
                .unwrap()
        );
    }
    let fetch = CountFetch::new(Vec::new());
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    poll_relay(&reopened, &executor(&mock), &relay, &fetch)
        .await
        .unwrap();
    let fetches = fetch.calls.load(Ordering::SeqCst);
    let wire = mock.requests();
    mock.shutdown().await;
    reopened.close().await;
    assert!(
        paused,
        "pause must complete before admission assertions: {reply}"
    );
    assert_eq!(claim, None, "no new post claim after completed pause");
    assert_eq!(
        fetches, 0,
        "a stale enabled snapshot cannot admit a new fetch after pause"
    );
    assert!(wire.is_empty());
    assert_eq!(
        snapshot(db.pool(), false).await,
        before,
        "no post-pause high-water or ledger writes"
    );
    db.close().await.unwrap();
}

#[derive(Clone)]
struct CountFetch {
    calls: Arc<AtomicUsize>,
    items: Vec<FeedItem>,
}
impl CountFetch {
    fn new(items: Vec<FeedItem>) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            items,
        }
    }
}
impl FeedFetch for CountFetch {
    fn fetch(&self, _feed: FeedRelay) -> FetchFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let items = self.items.clone();
        Box::pin(async move { Ok(items) })
    }
}

#[tokio::test]
async fn pause_uses_the_existing_contended_relay_delivery_fence() {
    let db = fixture().await;
    let relay = feed("pause-contended");
    store::add_feed(db.pool(), &relay).await.unwrap();
    let holder = hold_feed_delivery_advisory_lock(db.pool(), GUILD, &relay.id).await;
    let peer = db.independent_pool().await.unwrap();
    let task_pool = peer.clone();
    let id = relay.id.clone();
    let pause = tokio::spawn(async move { command(&task_pool, "feed-pause", &id).await });
    let queued = wait_for_advisory_waiters(db.pool(), GUILD, &relay.id, 1)
        .await
        .unwrap();
    let enabled_while_held = enabled(db.pool(), &relay.id).await;
    holder.commit().await.unwrap();
    let reply = pause.await.unwrap();
    let paused = !enabled(db.pool(), &relay.id).await;
    peer.close().await;
    assert!(
        queued,
        "pause must acquire the same actual guild/relay advisory lock as claim admission"
    );
    assert!(
        enabled_while_held,
        "cannot confirm pause before its serialized update"
    );
    assert!(paused, "pause commits after fence release: {reply}");
    db.close().await.unwrap();
}

#[tokio::test]
async fn restart_while_paused_fetches_nothing_and_paused_removal_is_still_available() {
    let db = fixture().await;
    let mut relay = feed("paused-restart-remove");
    relay.enabled = false;
    store::add_feed(db.pool(), &relay).await.unwrap();
    let before = snapshot(db.pool(), true).await;
    let peer = db.independent_pool().await.unwrap();
    let fetch = CountFetch::new(vec![item(0)]);
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    run_once(&peer, &executor(&mock), GUILD, &fetch)
        .await
        .unwrap();
    assert_eq!(fetch.calls.load(Ordering::SeqCst), 0);
    assert!(mock.requests().is_empty());
    assert_eq!(snapshot(&peer, true).await, before);
    assert_eq!(
        store::list_feeds(&peer, GUILD, false).await.unwrap().len(),
        1
    );
    let reply = command(&peer, "feed-remove", &relay.id).await;
    assert!(reply.to_ascii_lowercase().contains("removed"));
    assert_eq!(relay_count(&peer, &relay.id).await, 0);
    mock.shutdown().await;
    peer.close().await;
    db.close().await.unwrap();
}

fn slash_options(name: &str, options: Value) -> Interaction {
    let mut wire = serde_json::to_value(slash(name, None, 32, GUILD)).unwrap();
    wire["data"]["options"] = options;
    serde_json::from_value(wire).expect("synthetic raw lifecycle options")
}

async fn audit_snapshot(pool: &PgPool) -> Value {
    sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(to_jsonb(a) ORDER BY guild_id, created_at, id), '[]'::jsonb)
           FROM announcements_audit_log a",
    )
    .fetch_one(pool)
    .await
    .expect("snapshot every announcements audit column")
}

async fn audit_triples(pool: &PgPool) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT action, target_key, outcome FROM announcements_audit_log
          WHERE guild_id = $1 ORDER BY action, target_key, outcome",
    )
    .bind(GUILD)
    .fetch_all(pool)
    .await
    .expect("exact lifecycle audit outcomes")
}

async fn assert_audits(pool: &PgPool, expected: &[(&str, &str, &str)]) {
    let mut expected: Vec<_> = expected
        .iter()
        .map(|(action, target, outcome)| {
            (action.to_string(), target.to_string(), outcome.to_string())
        })
        .collect();
    expected.sort();
    assert_eq!(
        audit_triples(pool).await,
        expected,
        "each invocation emits exactly its own action, relay target and outcome"
    );
}

// A loose find_map accepts duplicated or mixed-typed ids and mutates these
// targets. No pending row on either target can mask that bug with a recovery refusal.
async fn strict_id_refusal(name: &str, options: Value) {
    let db = fixture().await;
    for id in ["strict-primary", "strict-secondary"] {
        let relay = feed(id);
        store::add_feed(db.pool(), &relay).await.unwrap();
        accepted(db.pool(), &relay, 0).await;
        if name == "feed-resume" {
            sqlx::query("UPDATE feed_relays SET enabled = false WHERE id = $1")
                .bind(id)
                .execute(db.pool())
                .await
                .unwrap();
        }
    }
    let pending = feed("strict-unrelated-pending");
    store::add_feed(db.pool(), &pending).await.unwrap();
    seed_pending(db.pool(), &pending, 1).await;
    // Preserve nonempty audit evidence too, rather than checking only an empty log.
    command(db.pool(), "feed-resume", &pending.id).await;
    let before = snapshot(db.pool(), true).await;
    let audits = audit_snapshot(db.pool()).await;
    let reply = invoke_interaction(db.pool(), &slash_options(name, options)).await;
    let after = snapshot(db.pool(), true).await;
    let after_audits = audit_snapshot(db.pool()).await;
    db.close().await.unwrap();

    assert_eq!(
        after, before,
        "malformed {name} changes no relay or delivery column"
    );
    assert_eq!(after_audits, audits, "malformed {name} emits no audit");
    let corrected = format!("/{name} id:<relay-id>");
    assert!(
        reply.to_ascii_lowercase().contains("id") && reply.contains(&corrected),
        "name the invalid id option and show the correct invocation {corrected}: {reply}"
    );
    assert!(reply.chars().count() <= 500, "bounded decode refusal");
    for mention in ["@everyone", "@here", "<@"] {
        assert!(!reply.contains(mention), "mention-safe refusal: {reply}");
    }
}

#[tokio::test]
async fn pause_rejects_two_distinct_string_ids_without_effects() {
    strict_id_refusal(
        "feed-pause",
        json!([
            {"name":"id","type":3,"value":"strict-primary"},
            {"name":"id","type":3,"value":"strict-secondary"}
        ]),
    )
    .await;
}

#[tokio::test]
async fn unknown_options_do_not_hide_a_valid_lifecycle_id() {
    let db = fixture().await;
    let relay = feed("unknown-option-control");
    store::add_feed(db.pool(), &relay).await.unwrap();
    accepted(db.pool(), &relay, 0).await;
    let before = snapshot(db.pool(), false).await;
    for (name, want_enabled) in [("feed-pause", false), ("feed-resume", true)] {
        let reply = invoke_interaction(
            db.pool(),
            &slash_options(
                name,
                json!([
                    {"name":"future-option","type":4,"value":42},
                    {"name":"id","type":3,"value":relay.id},
                    {"name":"another-option","type":3,"value":"ignored"}
                ]),
            ),
        )
        .await;
        assert_eq!(enabled(db.pool(), &relay.id).await, want_enabled, "{reply}");
        assert_eq!(snapshot(db.pool(), false).await, before);
    }
    assert_audits(
        db.pool(),
        &[
            ("feed.pause", &relay.id, "paused"),
            ("feed.resume", &relay.id, "resumed"),
        ],
    )
    .await;
    db.close().await.unwrap();
}

// Restored data may be paused with pending evidence even though new pauses
// refuse enabled+pending. Repeating pause must report the persisted state.
async fn restored_paused_pending(expired: bool, tokenless: bool) {
    let db = fixture().await;
    let relay = feed("restored-paused-pending");
    store::add_feed(db.pool(), &relay).await.unwrap();
    let post = seed_pending(db.pool(), &relay, 0).await;
    if expired {
        expire(db.pool()).await;
    }
    if tokenless {
        sqlx::query(
            "UPDATE feed_deliveries SET claim_token = NULL, claimed_at = NULL WHERE feed_id = $1",
        )
        .bind(&relay.id)
        .execute(db.pool())
        .await
        .unwrap();
    }
    sqlx::query("UPDATE feed_relays SET enabled = false WHERE id = $1")
        .bind(&relay.id)
        .execute(db.pool())
        .await
        .unwrap();
    let before = snapshot(db.pool(), true).await;
    let history = snapshot(db.pool(), false).await;
    let peer = db.independent_pool().await.unwrap();
    let mut replies = Vec::new();
    for _ in 0..2 {
        replies.push(command(&peer, "feed-pause", &relay.id).await);
        assert_eq!(
            snapshot(&peer, true).await,
            before,
            "no lease, nonce, timestamp or lifecycle changes"
        );
        assert!(!enabled(&peer, &relay.id).await);
    }
    let pause_audits = audit_triples(&peer).await;
    let reply = command(&peer, "feed-resume", &relay.id).await;
    assert!(enabled(&peer, &relay.id).await, "{reply}");
    assert_eq!(snapshot(&peer, false).await, history);
    let listed = store::list_feeds(&peer, GUILD, true).await.unwrap();
    assert_eq!(
        listed.len(),
        1,
        "resumed pending recovery is enabled-discoverable"
    );
    assert_eq!(listed[0].id, relay.id);
    // Read eligibility after the existing lease window without rewriting a lease
    // or settling anything: current, expired and tokenless evidence must survive.
    let pending = store::pending_deliveries(&peer, &listed[0], now_millis_for_test() + 120_000, 20)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].item_key, post.item_key);
    assert_eq!(pending[0].nonce, post.nonce);
    assert_eq!(
        states(&peer).await,
        (0, 1),
        "resume does not settle pending delivery"
    );
    assert_eq!(
        snapshot(&peer, false).await,
        history,
        "discovery does not rewrite delivery evidence"
    );
    assert_audits(
        &peer,
        &[
            ("feed.pause", &relay.id, "already_paused"),
            ("feed.pause", &relay.id, "already_paused"),
            ("feed.resume", &relay.id, "resumed"),
        ],
    )
    .await;
    peer.close().await;
    db.close().await.unwrap();
    for reply in replies {
        let lower = reply.to_ascii_lowercase();
        assert!(
            lower.contains("already") && lower.contains("paused"),
            "truthful restored no-op: {reply}"
        );
        assert!(
            !lower.contains("kept enabled"),
            "never claim a paused relay is enabled: {reply}"
        );
    }
    assert_eq!(
        pause_audits,
        vec![
            (
                "feed.pause".into(),
                relay.id.clone(),
                "already_paused".into()
            ),
            (
                "feed.pause".into(),
                relay.id.clone(),
                "already_paused".into()
            ),
        ]
    );
}

#[tokio::test]
async fn already_paused_current_pending_relay_preserves_state_and_resumes_discovery() {
    restored_paused_pending(false, false).await;
}

#[tokio::test]
async fn controlled_store_failure_is_rejected_and_audited_for_each_lifecycle_command() {
    let db = fixture().await;
    let relay = feed("audit-store-failure");
    store::add_feed(db.pool(), &relay).await.unwrap();
    let before = snapshot(db.pool(), true).await;
    // Fixture-local, reversible SQL failure. The independent audit relation stays
    // available; no credentials, network fault or production dependency is used.
    sqlx::query("ALTER TABLE feed_relays RENAME TO fixture_unavailable_feed_relays")
        .execute(db.pool())
        .await
        .unwrap();
    let mut replies = Vec::new();
    for name in ["feed-pause", "feed-resume"] {
        replies.push(command(db.pool(), name, &relay.id).await);
    }
    sqlx::query("ALTER TABLE fixture_unavailable_feed_relays RENAME TO feed_relays")
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(snapshot(db.pool(), true).await, before);
    assert_audits(
        db.pool(),
        &[
            ("feed.pause", &relay.id, "rejected"),
            ("feed.resume", &relay.id, "rejected"),
        ],
    )
    .await;
    db.close().await.unwrap();
    for reply in replies {
        let lower = reply.to_ascii_lowercase();
        assert!(
            lower.contains("could not") || lower.contains("unable") || lower.contains("failed"),
            "truthful store refusal: {reply}"
        );
        assert!(!lower.starts_with("paused") && !lower.starts_with("resumed"));
    }
}

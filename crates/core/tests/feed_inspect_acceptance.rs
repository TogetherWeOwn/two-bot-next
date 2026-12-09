//! Saved-relay inspect acceptance: honest last-attempt freshness.
//!
//! Behavioral contract for a private stable-ID inspect operation inside the
//! existing feed management surface. A saved relay ID, kind, destination,
//! enabled state, safe source detail and last attempted poll render through
//! the real command registry, help, list paging and store seams. A saved
//! message or source is never proof of current remote availability.
//!
//! Baseline shape: the inspect command, plan variants and renderer do not
//! exist yet, so the RED tests below fail on assertions, not on compilation.
//! `BaselineFeedInspect` provides the legacy single-row rendering as the
//! fallback; an inherent `FeedRelay::inspect_text(&self) -> String` with the
//! same signature takes precedence once implemented, and the legacy list
//! renderer stays backward compatible for short lists.
//!
//! Builder contract (one slice):
//! - Register `feed-inspect` in the announcement set with a required string
//!   `id` option (max 128), Manage Server permission, guild-only, no DMs.
//!   The all-on union has 12 announcements, retaining LFG editing and
//!   current-channel LFG discovery alongside feed inspection and the
//!   feed-pause/feed-resume lifecycle pair; help lists inspect under Feed relays.
//! - Add `Inspect { id }` plan routing with the same enabled, configured-guild
//!   and Manage Server gates as the existing trio, plus the same ID shape.
//! - Render one bounded detail reply (at most 2000 UTF-16 units) with the
//!   exact ID, kind, channel destination, enabled state, safe source and last
//!   attempted poll using Discord-localized time (`<t:secs:>`). Never label
//!   the attempt as healthy, successful, fetched or delivered: failed fetches
//!   advance the stored timestamp.
//! - Expose never-attempted, attempted-at and invalid or unknown legacy
//!   timestamps with the same attempt vocabulary in list rows and help.
//!   Invalid values render as unknown, never panic and never claim success.
//! - Redact userinfo, credential-like query values and fragments with an
//!   explicit notice, keep enough non-secret identity to distinguish relays,
//!   suppress mentions and hostile markdown, and never log raw source input.
//! - Keep inspect a pure guild-scoped read: no fetch, schedule change, relay
//!   mutation, audit write, claim renewal or delivery reset. Absent,
//!   wrong-guild, invalid-ID and store-failure paths stay distinct, private
//!   and mutation-free. List paging keeps every whole row reachable.
//!
//! No live Discord, no live services, no sleeps. Store tests use an owned
//! disposable fixture and skip locally when the bootstrap variable is absent.

use two_bot_core::announcement_commands;
use two_bot_core::feeds::{
    feed_list_text, plan_command, FeedCommand, FeedCommandContext, FeedCommandPlan, FeedError,
    FeedKind, FeedRelay,
};

/// Expected inspect command name within the feed management surface.
const INSPECT_COMMAND: &str = "feed-inspect";

/// Words that must never label the stored last-attempt timestamp.
const FORBIDDEN_ATTEMPT_LABELS: [&str; 4] = ["healthy", "success", "fetched", "delivered"];

#[allow(dead_code)]
trait BaselineFeedInspect {
    fn inspect_text(&self) -> String;
}

impl BaselineFeedInspect for FeedRelay {
    fn inspect_text(&self) -> String {
        feed_list_text(std::slice::from_ref(self))
    }
}

fn relay(id: &str, source: &str, last_checked_at: Option<i64>, enabled: bool) -> FeedRelay {
    FeedRelay {
        id: id.into(),
        guild_id: "100000000000000001".into(),
        channel_id: "123456789012345678".into(),
        kind: FeedKind::Rss,
        source: source.into(),
        enabled,
        last_checked_at,
        created_by: "100000000000000002".into(),
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_000,
    }
}

fn attempt_context() -> FeedCommandContext<'static> {
    FeedCommandContext {
        enabled: true,
        configured_guild_id: "100000000000000001",
        guild_id: "100000000000000001",
        channel_id: "123456789012345678",
        actor_id: "100000000000000002",
        can_manage_guild: true,
        now_ms: 1_700_000_000_000,
    }
}

fn assert_no_success_labels(text: &str) {
    let lowered = text.to_ascii_lowercase();
    for label in FORBIDDEN_ATTEMPT_LABELS {
        assert!(
            !lowered.contains(label),
            "attempt must not claim {label}: {text}"
        );
    }
}

fn assert_bounded(text: &str) {
    let units = text.encode_utf16().count();
    assert!(
        units <= 2000,
        "reply exceeds 2000 UTF-16 units ({units}): {text}"
    );
}

fn assert_mentions_suppressed(text: &str) {
    assert!(
        !text.contains("@everyone"),
        "raw mass mention survives: {text}"
    );
    assert!(!text.contains("@here"), "raw mass mention survives: {text}");
}

#[test]
fn plan_gates_preserve_management_and_configured_guild_fences() {
    let mut context = FeedCommandContext {
        enabled: false,
        configured_guild_id: "100000000000000001",
        guild_id: "100000000000000001",
        channel_id: "123456789012345678",
        actor_id: "100000000000000002",
        can_manage_guild: true,
        now_ms: 1_700_000_000_000,
    };
    assert!(matches!(
        plan_command(&context, FeedCommand::List),
        Err(FeedError::Disabled)
    ));
    context.enabled = true;
    context.can_manage_guild = false;
    assert!(matches!(
        plan_command(&context, FeedCommand::List),
        Err(FeedError::PermissionRequired)
    ));
    context.can_manage_guild = true;
    context.guild_id = "999999999999999999";
    assert!(matches!(
        plan_command(&context, FeedCommand::List),
        Err(FeedError::Disabled)
    ));
    context.guild_id = "100000000000000001";
    assert!(matches!(
        plan_command(&context, FeedCommand::List),
        Ok(FeedCommandPlan::List { .. })
    ));
    assert!(matches!(
        plan_command(
            &context,
            FeedCommand::Remove {
                id: "not an id".into(),
            }
        ),
        Err(FeedError::InvalidId)
    ));
}

#[test]
fn inspect_redacts_userinfo_credential_query_and_fragment_with_notice() {
    let hostile = "https://fixture-user:fixture-password@example.org/news/feed.xml?token=fixture-query-secret&api_key=fixture-key-secret&channel_id=UC0123456789#fixture-fragment-secret";
    let feed = relay("relay-hostile-1", hostile, Some(1_700_000_000_000), true);
    let text = feed.inspect_text();
    assert_bounded(&text);
    for secret in [
        "fixture-user",
        "fixture-password",
        "fixture-query-secret",
        "fixture-key-secret",
        "fixture-fragment-secret",
    ] {
        assert!(
            !text.contains(secret),
            "secret value must not survive rendering: {text}"
        );
    }
    // The channel destination (`<#id>`) legitimately contains '#', so the
    // fragment ban applies to the source projection only.
    let source_line = text.lines().find(|line| line.starts_with("Source:"));
    assert!(
        source_line.is_some(),
        "detail must project a Source line: {text}"
    );
    assert!(
        !source_line.is_some_and(|line| line.contains('#')),
        "fragments must not survive the source projection: {text}"
    );
    assert!(
        text.to_ascii_lowercase().contains("redact"),
        "redaction must be explicit: {text}"
    );
    assert!(
        text.contains("example.org"),
        "safe host identity stays visible: {text}"
    );
    assert!(
        text.contains("UC0123456789"),
        "non-secret identity distinguishes relays: {text}"
    );
    assert_no_success_labels(&text);
}

#[test]
fn inspect_suppresses_mentions_embeds_and_hostile_markdown() {
    let hostile =
        "https://example.org/@everyone/news**](https://attacker.example/@here)?format=rss";
    let feed = relay("relay-markdown-1", hostile, None, true);
    let text = feed.inspect_text();
    assert_bounded(&text);
    assert_mentions_suppressed(&text);
    assert!(
        !text.contains("]("),
        "masked-link markdown must not survive: {text}"
    );
    assert!(
        !text.contains("attacker.example"),
        "hostile markdown target must not survive as a link: {text}"
    );
    assert!(
        text.contains("`relay-markdown-1`"),
        "exact ID stays reachable under hostile source: {text}"
    );
}

#[cfg(feature = "db")]
#[tokio::test]
async fn inspect_store_guild_isolation_and_no_mutation_on_read() {
    use two_bot_core::feeds_store;
    use two_bot_testsupport::TestDatabase;

    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        eprintln!("SKIP inspect store isolation: bootstrap variable is absent");
        return;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated disposable fixture");
    let own = relay(
        "store-own-1",
        "https://example.org/store/own.xml",
        Some(1_700_000_000_000),
        true,
    );
    let mut foreign = relay(
        "store-foreign-1",
        "https://example.org/store/foreign.xml",
        None,
        true,
    );
    foreign.guild_id = "999999999999999999".into();
    feeds_store::add_feed(db.pool(), &own)
        .await
        .expect("seed own relay");
    feeds_store::add_feed(db.pool(), &foreign)
        .await
        .expect("seed foreign relay");
    let before: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('relays', (SELECT coalesce(jsonb_agg(to_jsonb(r) ORDER BY id), '[]'::jsonb) FROM feed_relays r), 'deliveries', (SELECT coalesce(jsonb_agg(to_jsonb(d) ORDER BY feed_id, item_key), '[]'::jsonb) FROM feed_deliveries d), 'audit', (SELECT coalesce(jsonb_agg(to_jsonb(a) ORDER BY id), '[]'::jsonb) FROM announcements_audit_log a))",
    )
    .fetch_one(db.pool())
    .await
    .expect("snapshot before read");
    let listed = feeds_store::list_feeds(db.pool(), &own.guild_id, false)
        .await
        .expect("guild-scoped list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "store-own-1");
    assert!(
        !listed.iter().any(|row| row.id == "store-foreign-1"),
        "foreign relays never leak into the owning guild read"
    );
    // Pure rendering over the stored row: the detail must carry attempt
    // vocabulary once implemented, without touching the store.
    let text = listed[0].inspect_text();
    assert!(
        text.to_ascii_lowercase().contains("attempt"),
        "stored-row inspect uses attempt vocabulary: {text}"
    );
    let after: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('relays', (SELECT coalesce(jsonb_agg(to_jsonb(r) ORDER BY id), '[]'::jsonb) FROM feed_relays r), 'deliveries', (SELECT coalesce(jsonb_agg(to_jsonb(d) ORDER BY feed_id, item_key), '[]'::jsonb) FROM feed_deliveries d), 'audit', (SELECT coalesce(jsonb_agg(to_jsonb(a) ORDER BY id), '[]'::jsonb) FROM announcements_audit_log a))",
    )
    .fetch_one(db.pool())
    .await
    .expect("snapshot after read");
    assert_eq!(before, after, "inspect reads change no stored column");
    db.close().await.expect("verify teardown");
}

#[test]
fn inspect_invalid_and_disabled_shapes_are_distinct_at_plan_time() {
    let context = attempt_context();
    assert!(matches!(
        plan_command(
            &context,
            FeedCommand::Remove {
                id: "bad id".into(),
            }
        ),
        Err(FeedError::InvalidId)
    ));
    let mut disabled = attempt_context();
    disabled.enabled = false;
    assert!(matches!(
        plan_command(&disabled, FeedCommand::List),
        Err(FeedError::Disabled)
    ));
    // Absent, invalid and store-failure replies must stay distinct once the
    // inspect route exists; the registry assertion fails until it does.
    let definitions = announcement_commands();
    assert!(
        definitions
            .iter()
            .any(|command| command.name == INSPECT_COMMAND),
        "distinct inspect recovery copy requires the inspect route"
    );
}

#![cfg(test)]

//! Gateway audit recording acceptance: fixtures for member
//! role/nick changes, voice join/leave/move, raw message edit/delete and the
//! 14 audit-log action classes produce stored rows matching the core/legacy
//! contracts. No bodies, names or reasons are stored, and a store failure is
//! logged as a scalar while the event continues.
//!
//! Discord doubles only; the database tests use the guarded disposable
//! Postgres (`TWO_TEST_DATABASE_URL`, agent-testdb or CI service) and skip
//! gracefully without it.

use std::str::FromStr as _;

use twilight_model::{
    channel::{
        message::{MessageFlags, MessageType},
        Message,
    },
    gateway::payload::incoming::{
        GuildAuditLogEntryCreate, MemberAdd, MemberUpdate, MessageDelete, VoiceStateUpdate,
    },
    guild::{
        audit_log::{AuditLogEntry, AuditLogEventType, AuditLogOptionalEntryInfo},
        Member, MemberFlags,
    },
    id::Id,
    user::User,
    util::Timestamp,
    voice::VoiceState,
};
use two_bot_core::audit::{AuditEvent, AuditKind};
use two_bot_core::audit_mirror::{MirrorChannel, MirrorError, MirrorMessage, MirrorOverwrite};
use two_bot_core::audit_store::AuditStore;
use two_bot_core::classify::ModerationAuditAction;
use two_bot_discord::build_cache;
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::jobs::ErrorClass;

const GUILD: u64 = 100_000_000_000_000_001;
const MEMBER: u64 = 900_000_000_000_001_111;
const BOT: u64 = 900_000_000_000_000_099;
const CH_TEXT: u64 = 200_000_000_000_000_001;
const CH_VOICE_A: u64 = 300_000_000_000_000_001;
const AT: &str = "2026-09-30T00:01:02.003Z";

fn guild_str() -> String {
    GUILD.to_string()
}

fn user(id: u64, bot: bool) -> User {
    User {
        accent_color: None,
        avatar: None,
        avatar_decoration: None,
        avatar_decoration_data: None,
        banner: None,
        bot,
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

fn cached_member(user_id: u64, roles: &[u64], nick: Option<&str>) -> Member {
    Member {
        avatar: None,
        avatar_decoration_data: None,
        banner: None,
        communication_disabled_until: None,
        deaf: false,
        flags: MemberFlags::empty(),
        joined_at: None,
        mute: false,
        nick: nick.map(str::to_owned),
        pending: false,
        premium_since: None,
        roles: roles.iter().map(|role| Id::new(*role)).collect(),
        user: user(user_id, false),
    }
}

fn seed_member(cache: &InMemoryCache, user_id: u64, roles: &[u64], nick: Option<&str>) {
    cache.update(&Event::MemberAdd(Box::new(MemberAdd {
        guild_id: Id::new(GUILD),
        member: cached_member(user_id, roles, nick),
    })));
}

fn member_update(roles: &[u64], nick: Option<&str>) -> Event {
    Event::MemberUpdate(Box::new(MemberUpdate {
        avatar: None,
        communication_disabled_until: None,
        guild_id: Id::new(GUILD),
        flags: None,
        deaf: None,
        joined_at: None,
        mute: None,
        nick: nick.map(str::to_owned),
        pending: false,
        premium_since: None,
        roles: roles.iter().map(|role| Id::new(*role)).collect(),
        user: user(MEMBER, false),
    }))
}

fn voice_event(channel: Option<u64>) -> Event {
    Event::VoiceStateUpdate(Box::new(VoiceStateUpdate(VoiceState {
        channel_id: channel.map(Id::new),
        deaf: false,
        guild_id: Some(Id::new(GUILD)),
        member: Some(cached_member(MEMBER, &[], None)),
        mute: false,
        self_deaf: false,
        self_mute: false,
        self_stream: false,
        self_video: false,
        session_id: "mock-voice".to_owned(),
        suppress: false,
        user_id: Id::new(MEMBER),
        request_to_speak_timestamp: None,
    })))
}

fn message_inner(message_id: u64, edited: Option<&str>) -> Message {
    Message {
        activity: None,
        application: None,
        application_id: None,
        attachments: vec![],
        author: user(MEMBER, false),
        call: None,
        channel_id: Id::new(CH_TEXT),
        components: vec![],
        content: "message bodies never enter audit rows".to_owned(),
        edited_timestamp: edited.map(|stamp| {
            Timestamp::from_str(&format!("2026-09-30T{stamp}.000+00:00")).expect("fixture stamp")
        }),
        embeds: vec![],
        flags: Some(MessageFlags::empty()),
        guild_id: Some(Id::new(GUILD)),
        id: Id::new(message_id),
        #[allow(deprecated)]
        interaction: None,
        interaction_metadata: None,
        kind: MessageType::Regular,
        member: None,
        mention_channels: vec![],
        mention_everyone: false,
        mention_roles: vec![],
        mentions: vec![],
        message_snapshots: vec![],
        pinned: false,
        poll: None,
        reactions: vec![],
        reference: None,
        referenced_message: None,
        role_subscription_data: None,
        sticker_items: vec![],
        timestamp: Timestamp::from_str("2026-09-30T00:01:02.003+00:00").expect("fixture stamp"),
        thread: None,
        tts: false,
        webhook_id: None,
    }
}

fn empty_options() -> AuditLogOptionalEntryInfo {
    AuditLogOptionalEntryInfo {
        auto_moderation_rule_name: None,
        auto_moderation_rule_trigger_type: None,
        channel_id: None,
        count: None,
        delete_member_days: None,
        id: None,
        integration_type: None,
        kind: None,
        members_removed: None,
        message_id: None,
        role_name: None,
    }
}

fn audit_entry(action: AuditLogEventType, log_id: u64) -> Event {
    audit_entry_full(action, log_id, None, empty_options())
}

fn audit_entry_full(
    action: AuditLogEventType,
    log_id: u64,
    reason: Option<String>,
    options: AuditLogOptionalEntryInfo,
) -> Event {
    Event::GuildAuditLogEntryCreate(Box::new(GuildAuditLogEntryCreate(AuditLogEntry {
        action_type: action,
        changes: vec![],
        guild_id: Some(Id::new(GUILD)),
        id: Id::new(log_id),
        options: Some(options),
        reason,
        target_id: Some(Id::new(MEMBER)),
        user_id: Some(Id::new(BOT)),
    })))
}

fn event_type_for(action: ModerationAuditAction) -> AuditLogEventType {
    match action {
        ModerationAuditAction::MemberKick => AuditLogEventType::MemberKick,
        ModerationAuditAction::MemberPrune => AuditLogEventType::MemberPrune,
        ModerationAuditAction::MemberBan => AuditLogEventType::MemberBanAdd,
        ModerationAuditAction::MemberUnban => AuditLogEventType::MemberBanRemove,
        ModerationAuditAction::MemberUpdate => AuditLogEventType::MemberUpdate,
        ModerationAuditAction::MemberRoleUpdate => AuditLogEventType::MemberRoleUpdate,
        ModerationAuditAction::MemberMove => AuditLogEventType::MemberMove,
        ModerationAuditAction::MemberDisconnect => AuditLogEventType::MemberDisconnect,
        ModerationAuditAction::MessageDelete => AuditLogEventType::MessageDelete,
        ModerationAuditAction::MessageBulkDelete => AuditLogEventType::MessageBulkDelete,
        ModerationAuditAction::ChannelUpdate => AuditLogEventType::ChannelUpdate,
        ModerationAuditAction::ChannelOverwriteCreate => AuditLogEventType::ChannelOverwriteCreate,
        ModerationAuditAction::ChannelOverwriteUpdate => AuditLogEventType::ChannelOverwriteUpdate,
        ModerationAuditAction::ChannelOverwriteDelete => AuditLogEventType::ChannelOverwriteDelete,
    }
}

// ----------------------------------------------------------------- translate --

#[test]
fn member_update_without_baseline_or_change_records_nothing() {
    let cache = build_cache();
    // No cached member: the baseline is untrustworthy, so no row.
    assert!(translate_with(&member_update(&[12], None), &cache, AT, 7, None, None).is_empty());

    // Seeded with the same roles and nick: no delta, no row.
    seed_member(&cache, MEMBER, &[12], None);
    assert!(translate_with(&member_update(&[12], None), &cache, AT, 7, None, None).is_empty());
}

/// Marker MAC key from the public, non-production vectors shared with the
/// core MAC acceptance tests; no operational key is embedded in test source.
fn fixture_mac_key() -> String {
    let json: serde_json::Value = serde_json::from_str(include_str!(
        "../../core/tests/fixtures/moderation-mac.json"
    ))
    .expect("public MAC vector fixture");
    json.as_array().expect("vector list")[0]["secret"]
        .as_str()
        .expect("fixture vector key")
        .to_owned()
}

#[test]
fn correlated_audit_log_row_matches_moderation_service_shape() {
    let cache = build_cache();
    let secret = fixture_mac_key();
    let bot = BOT.to_string();
    let reason = two_bot_core::mac::moderation_audit_reason(
        Some(secret.as_str()),
        &guild_str(),
        "idem-1",
        "moderation.ban",
        &bot,
        "free-form reasons never enter rows",
    );
    let log_id = 800_000_000_000_000_099;
    let events = translate_with(
        &audit_entry_full(
            AuditLogEventType::MemberBanAdd,
            log_id,
            Some(reason),
            empty_options(),
        ),
        &cache,
        AT,
        7,
        Some(secret.as_str()),
        Some(&bot),
    );
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert!(event
        .entry_id
        .starts_with(&format!("moderation-success:{GUILD}:")));
    assert_eq!(event.action.as_deref(), Some("moderation.ban"));
    assert!(event
        .metadata_json
        .contains("\"origin\":\"moderation_service\""));
    assert!(
        !event
            .metadata_json
            .contains("free-form reasons never enter rows"),
        "reasons never enter rows"
    );
}

// ------------------------------------------------------------------- record --

/// Trivial mirror: recording never delivers, so these bodies never run.
#[derive(Clone, Default)]
struct NoopMirror;

impl two_bot_core::audit_mirror::AuditMirror for NoopMirror {
    async fn post_mirror_checked<Fut, E>(
        &self,
        _channel_id: &str,
        _content: &str,
        _nonce: &str,
        authorize: Fut,
    ) -> Result<Result<String, MirrorError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>> + Send,
        E: Send,
    {
        authorize.await?;
        Ok(Ok("900000".to_owned()))
    }

    async fn channel_document(&self, _channel_id: &str) -> Result<MirrorChannel, MirrorError> {
        Ok(MirrorChannel {
            guild_id: guild_str(),
            everyone: Some(MirrorOverwrite {
                allow: "0".to_owned(),
                deny: "1024".to_owned(),
            }),
        })
    }

    async fn channel_history(
        &self,
        _channel_id: &str,
        _before: Option<&str>,
        _limit: u8,
    ) -> Result<Vec<MirrorMessage>, MirrorError> {
        Ok(vec![])
    }
}

fn deployment_vars() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([
        ("DISCORD_AUDIT_LOG_CHANNEL_ID".to_owned(), "1111".to_owned()),
        ("DISCORD_VOICE_LOG_CHANNEL_ID".to_owned(), "2222".to_owned()),
        (
            "DISCORD_MODERATION_LOG_CHANNEL_ID".to_owned(),
            "3333".to_owned(),
        ),
    ])
}

async fn database(test: &str) -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP {test}: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated agent-testdb fixture"),
    )
}

/// Every translated fixture stores through the shared runtime and reads back.
#[tokio::test]
async fn translated_fixtures_produce_stored_rows() {
    let Some(db) = database("translated_fixtures_produce_stored_rows").await else {
        return;
    };
    let pool = db.pool().clone();
    let runtime = std::sync::Arc::new(
        AuditRuntime::new(
            deployment_vars(),
            guild_str(),
            Box::new(move || {
                let pool = pool.clone();
                Box::pin(async move {
                    Ok(crate::audit_runtime::Parts {
                        pool: pool.clone(),
                        mirror: NoopMirror,
                        bot_user_id: BOT.to_string(),
                    })
                })
            }),
        )
        .unwrap(),
    );

    let cache = build_cache();
    seed_member(&cache, MEMBER, &[11, 12], None);
    cache.update(&voice_event(None));

    let message_id = 4_000_000_000_000_000_011;
    let fixtures: Vec<Event> = vec![
        member_update(&[12, 13], Some("NewNick")),
        voice_event(Some(CH_VOICE_A)),
        Event::MessageUpdate(Box::new(
            twilight_model::gateway::payload::incoming::MessageUpdate(message_inner(
                message_id,
                Some("00:01:03"),
            )),
        )),
        Event::MessageDelete(MessageDelete {
            channel_id: Id::new(CH_TEXT),
            guild_id: Some(Id::new(GUILD)),
            id: Id::new(message_id),
        }),
    ];
    let mut events: Vec<AuditEvent> = fixtures
        .iter()
        .flat_map(|event| translate_with(event, &cache, AT, 9, None, None))
        .collect();
    for (index, action) in ModerationAuditAction::ALL.into_iter().enumerate() {
        events.extend(translate_with(
            &audit_entry(
                event_type_for(action),
                800_000_000_000_000_301 + index as u64,
            ),
            &cache,
            AT,
            9,
            None,
            None,
        ));
    }
    // 1 member + 1 voice + 1 edit + 1 delete + 14 audit-log rows.
    assert_eq!(events.len(), 18);

    record_into(&runtime, &events).await;

    let store = AuditStore::new(db.pool());
    for event in &events {
        let stored = store
            .get(&event.entry_id)
            .await
            .unwrap_or_else(|_| panic!("stored row for {}", event.entry_id));
        assert!(stored.is_some(), "missing stored row {}", event.entry_id);
    }
}

/// A failed store write is a scalar log while the event continues: the call
/// returns normally instead of propagating the failure.
#[tokio::test]
async fn store_failure_is_logged_as_a_scalar_while_the_event_continues() {
    let runtime: AuditRuntime<NoopMirror> = AuditRuntime::new(
        deployment_vars(),
        guild_str(),
        Box::new(|| Box::pin(async { Err(ErrorClass::Database) })),
    )
    .unwrap();
    let event = AuditEvent::new(
        "member-update:1:2:2026-09-30T00:01:02.003Z:fixture".to_owned(),
        AuditKind::MemberUpdate,
        guild_str(),
        AT.to_owned(),
    );
    assert!(runtime.record(&event).await.is_err());
    // The gateway path swallows that failure and continues with the event.
    record_into(&runtime, &[event]).await;
}

#![cfg(test)]

use std::collections::HashMap;
use std::future::{pending, Future};

use super::*;
use serde_json::json;
use two_bot_core::automod_runtime::{
    AutomodMatch, DeliveryKey, LedgerClaim, MessageDeliveryKind, MessageSubject, StoredOutcome,
    TargetFacts, ViolationRecord, STAGING_GUILD_ID,
};
use two_bot_core::AutomodFilter;
use two_bot_discord::automod_activation::FetchedMessage;

// Protected fail-open acceptance lives in its own file: unparseable
// delivery timestamps must refuse instead of anchoring at epoch 0. The
// implementation change must not edit the protected file.
#[path = "fail_open_automod_acceptance_tests.rs"]
mod fail_open_automod_acceptance;

const OWEN: &str = "123456789012345678";
const ROLE: &str = "234567890123456789";
const GUILD: u64 = 1_545_644_954_272_137_297;

fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn enabled_automod_needs_owen_and_valid_roles() {
    assert!(resolve(&vars(&[("TWO_AUTOMOD", "1")]), GUILD).is_err());
    assert!(resolve(
        &vars(&[("TWO_AUTOMOD", "1"), ("TWO_OWEN_USER_ID", "owen")]),
        GUILD
    )
    .is_err());
    assert!(resolve(
        &vars(&[
            ("TWO_AUTOMOD", "1"),
            ("TWO_OWEN_USER_ID", OWEN),
            ("TWO_MODERATION_PROTECTED_ROLE_IDS", "not-a-role"),
        ]),
        GUILD
    )
    .is_err());
}

#[test]
fn owen_and_protection_never_depend_on_the_enforce_flag() {
    let base = [
        ("TWO_AUTOMOD", "1"),
        ("TWO_OWEN_USER_ID", OWEN),
        ("TWO_MODERATION_PROTECTED_ROLE_IDS", ROLE),
    ];
    let mut enforcing = base.to_vec();
    enforcing.push(("TWO_AUTOMOD_ENFORCE", "1"));
    let preview = resolve(&vars(&base), GUILD).unwrap().unwrap();
    let enforce = resolve(&vars(&enforcing), GUILD).unwrap().unwrap();
    assert!(preview.config.dry_run && !enforce.config.dry_run);
    assert_eq!(preview.owen_user_id, OWEN);
    assert_eq!(enforce.owen_user_id, OWEN);
    assert_eq!(preview.protected_role_ids, enforce.protected_role_ids);
    assert!(preview.protected_role_ids.contains(ROLE));
    // Live approval is never inferred from any gate here.
    assert!(!preview.scope.live_approved && !enforce.scope.live_approved);
    assert!(preview.scope.permits(STAGING_GUILD_ID));
    // Any other configured guild falls outside the staging fence.
    let other = resolve(&vars(&base), 42).unwrap().unwrap();
    assert!(!other.scope.permits(STAGING_GUILD_ID));
}

#[test]
fn partial_message_update_decodes_before_twilight_parse() {
    let minimal = json!({
        "op": 0, "s": 7, "t": "MESSAGE_UPDATE",
        "d": {"id": "9", "channel_id": "8", "guild_id": "7",
              "edited_timestamp": "2026-10-02T00:00:01.000000+00:00",
              "content": "edited"}
    })
    .to_string();
    let delivery = partial_edit(&minimal, 1_790_726_400_000).expect("partial edit");
    assert_eq!(delivery.kind, MessageDeliveryKind::Update);
    assert_eq!(delivery.message_id, "9");
    assert_eq!(delivery.channel_id, "8");
    assert_eq!(delivery.guild_id.as_deref(), Some("7"));
    assert!(delivery.snapshot.is_none() && delivery.create_pending_roles.is_none());
    assert!(delivery.edited_timestamp_ms.is_some());
    assert_eq!(delivery.observed_timestamp_ms, 1_790_726_400_000);
}

#[test]
fn only_message_update_dispatches_are_partial_edits() {
    let create =
        json!({"op": 0, "s": 1, "t": "MESSAGE_CREATE", "d": {"id": "9", "channel_id": "8"}})
            .to_string();
    assert!(partial_edit(&create, 0).is_none());
    let junk = r#"{"t":"MESSAGE_UPDATE","d":{"content":"no ids"}}"#;
    assert!(partial_edit(junk, 0).is_none());
    assert!(partial_edit("not json MESSAGE_UPDATE", 0).is_none());
}

struct HangingLedger;

impl AutomodClaimLedger for HangingLedger {
    type Claim = ();
    type Error = String;

    fn ledger_claim(
        &self,
        _: &DeliveryKey,
    ) -> impl Future<Output = Result<LedgerClaim<()>, String>> + Send {
        pending()
    }
    fn ledger_preserve(
        &self,
        _: &(),
        _: &AutomodMatch,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        pending()
    }
    fn ledger_mark_started(&self, _: &()) -> impl Future<Output = Result<bool, String>> + Send {
        pending()
    }
    fn ledger_complete(
        &self,
        _: &(),
        _: &StoredOutcome,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        pending()
    }
    fn ledger_release(&self, _: &()) -> impl Future<Output = Result<bool, String>> + Send {
        pending()
    }
    fn ledger_record(
        &self,
        _: &(),
        _: &MessageSubject,
        _: AutomodFilter,
        _: &str,
    ) -> impl Future<Output = Result<ViolationRecord, String>> + Send {
        pending()
    }
}

struct HangingFacts;

impl AutomodFacts for HangingFacts {
    fn fetch_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> impl Future<Output = Option<FetchedMessage>> + Send {
        pending()
    }
    fn target_facts(&self, _: &MessageSubject) -> impl Future<Output = Option<TargetFacts>> + Send {
        pending()
    }
}

fn delivery(kind: MessageDeliveryKind) -> MessageDelivery {
    MessageDelivery {
        kind,
        guild_id: Some(STAGING_GUILD_ID.to_owned()),
        channel_id: "8".to_owned(),
        message_id: "9".to_owned(),
        snapshot: None,
        create_pending_roles: None,
        edited_timestamp_ms: None,
        observed_timestamp_ms: 1,
    }
}

#[tokio::test]
async fn protected_preview_keeps_dry_run_and_suppresses_member_deliveries() {
    use time::{Duration as TimeDuration, OffsetDateTime};
    use two_bot_core::backup::guild_config::STAGING_BOT_APPLICATION_ID;
    use two_bot_core::settings::{live_channel, OpsRecord, SettingRow, SettingsSnapshot};
    use two_bot_core::{FeatureGates, InteractionRouter, RouterGates};
    use two_bot_discord::automod_activation::ActivationOutcome;

    let boot = vars(&[
        ("TWO_AUTOMOD", "1"),
        ("TWO_AUTOMOD_ENFORCE", "1"),
        ("TWO_MODERATION", "1"),
        ("TWO_OWEN_USER_ID", OWEN),
    ]);
    let config = AutomodConfig::from_map(&boot).expect("valid enforcing boot config");
    let until = OffsetDateTime::now_utc() + TimeDuration::minutes(10);
    let (app, guild) = (STAGING_BOT_APPLICATION_ID, STAGING_GUILD_ID);
    let new =
        |app, guild, until| AutomodRuntime::new_staging_preview(config.clone(), app, guild, until);
    assert!(new("1", guild, until).is_none());
    assert!(new(app, "1", until).is_none());
    assert!(new(app, guild, OffsetDateTime::UNIX_EPOCH).is_none());
    let mut runtime = new(app, guild, until).expect("protected runtime");
    assert!(runtime.dry_run() && runtime.admits(Some(guild)));
    let router = InteractionRouter::new(RouterGates::from_slices(
        Some(GUILD),
        &FeatureGates::from_map(&boot).expect("valid feature gates"),
        &ModerationGates::from_map(&boot).expect("moderation on"),
        Default::default(),
    ));
    router.enable_staging_automod_preview(&runtime);
    assert!(router
        .publish_set(&[])
        .expect("registry")
        .iter()
        .all(|def| def.name != "automod-preview"));
    assert_eq!(
        runtime.inspect(&delivery(MessageDeliveryKind::Create)),
        two_bot_core::automod_runtime::Inspection::Ignore
    );
    crate::gateway::ensure_crypto_provider();
    let executor = ActionExecutor::with_proxy(
        "test-token".to_owned(),
        Some("http://127.0.0.1:9".to_owned()),
    )
    .expect("executor");
    let active = AutomodActivation::new(runtime, HangingLedger, HangingFacts, executor);
    let (mut writer, live) = live_channel();
    let row = |key: &str, value| SettingRow {
        guild_id: guild.into(),
        key: key.into(),
        value,
        version: 1,
    };
    let ops = OpsRecord::parse(&json!({"epoch": 1, "overrides": {"TWO_AUTOMOD_ENFORCE": "1"}}))
        .expect("ops overlay");
    for (i, rows) in [
        vec![
            row("TWO_AUTOMOD_ENFORCE", json!(true)),
            row("TWO_AUTOMOD_BAD_WORDS", json!(["synthetic"])),
        ],
        vec![
            row("TWO_AUTOMOD_ENFORCE", json!(false)),
            row("TWO_AUTOMOD_REPEAT_COUNT", json!(999)),
        ],
        vec![row("TWO_AUTOMOD_SANCTIONS", json!("2:warn"))],
        vec![row("TWO_AUTOMOD_BAD_WORDS", json!(["recovered"]))],
    ]
    .into_iter()
    .enumerate()
    {
        writer.publish(&SettingsSnapshot {
            revision: i as i64 + 1,
            rows,
        });
        if i == 1 {
            writer.apply_ops(Some(&ops), std::time::Instant::now());
        }
        assert_eq!(refresh_live(&active, &boot, guild, &live), i != 2);
        assert_eq!(
            resolve_live_config(&boot, guild, &live).map(|config| config.dry_run),
            (i != 2).then_some(false)
        );
        assert!(active.preview(AutomodRuntime::dry_run));
    }
    for kind in [MessageDeliveryKind::Create, MessageDeliveryKind::Update] {
        let result =
            tokio::time::timeout(Duration::from_secs(1), active.process(delivery(kind), ""))
                .await
                .expect("suppression must precede ledger and REST");
        assert_eq!(result.disposition, FunnelDisposition::None);
        assert!(matches!(result.outcome, ActivationOutcome::Bypassed));
    }
    let intents = two_bot_discord::intents::staging_automod_preview_intents();
    assert_eq!(intents.bits(), 1);
}

/// The running activation applies the live policy in place: the first
/// refresh after a stored write reports a change, a repeat reports none, and
/// repeat history is never rebuilt (no restart, no new activation).
#[tokio::test]
async fn running_activation_applies_live_policy_without_restart() {
    crate::gateway::ensure_crypto_provider();
    let deployment = vars(&[
        ("TWO_AUTOMOD", "1"),
        ("TWO_OWEN_USER_ID", OWEN),
        ("TWO_MODERATION_PROTECTED_ROLE_IDS", ROLE),
    ]);
    let resolved = resolve(&deployment, GUILD)
        .expect("boot resolves")
        .expect("automod on");
    let executor = ActionExecutor::with_proxy(
        "test-token".to_owned(),
        Some("http://127.0.0.1:9".to_owned()),
    )
    .expect("executor builds");
    let activation = AutomodActivation::new(
        AutomodRuntime::new(resolved.config, resolved.scope),
        HangingLedger,
        HangingFacts,
        executor,
    );

    let guild = GUILD.to_string();
    let (mut writer, live) = two_bot_core::settings::live_channel();
    assert!(
        !refresh_live(&activation, &deployment, &guild, &live),
        "empty snapshot changes nothing"
    );
    writer.publish(&two_bot_core::settings::SettingsSnapshot {
        revision: 1,
        rows: vec![two_bot_core::settings::SettingRow {
            guild_id: guild.clone(),
            key: "TWO_AUTOMOD_BAD_WORDS".to_owned(),
            value: json!(["spamword"]),
            version: 1,
        }],
    });
    assert!(
        refresh_live(&activation, &deployment, &guild, &live),
        "stored bad words move the running policy"
    );
    assert!(
        !refresh_live(&activation, &deployment, &guild, &live),
        "unchanged snapshot is a no-op"
    );

    // The foreign delivery has a valid, different policy; the admitted guild
    // rejects its next revision and must keep its own last good policy.
    let foreign = "987654321098765432";
    let row = |guild: &str, key: &str, value| two_bot_core::settings::SettingRow {
        guild_id: guild.into(),
        key: key.into(),
        value,
        version: 2,
    };
    writer.publish(&two_bot_core::settings::SettingsSnapshot {
        revision: 2,
        rows: vec![
            row(foreign, "TWO_AUTOMOD_BAD_WORDS", json!(["foreignword"])),
            row(&guild, "TWO_AUTOMOD_SANCTIONS", json!("2:warn")),
        ],
    });
    assert_eq!(
        resolve_live_config(&deployment, foreign, &live)
            .unwrap()
            .policy
            .bad_words,
        ["foreignword"]
    );
    assert!(!refresh_live(&activation, &deployment, foreign, &live));
    assert!(resolve_live_config(&deployment, &guild, &live).is_none());
    assert!(!refresh_live(&activation, &deployment, &guild, &live));
    assert_eq!(
        activation
            .preview(|runtime| runtime.effective_config())
            .policy
            .bad_words,
        ["spamword"]
    );
    let sample = two_bot_core::automod::AutomodMessage {
        guild_id: guild,
        channel_id: "8".into(),
        message_id: "9".into(),
        author_id: "10".into(),
        author_is_bot: false,
        role_ids: vec![],
        content: "spamword".into(),
        mentioned_user_ids: vec![],
        attachment_names: vec![],
        observed_timestamp_ms: 1,
    };
    let verdict = activation.preview(|runtime| runtime.preview(&sample, 0));
    assert_eq!(verdict.filter, Some(AutomodFilter::BadWords));
}

/// One bad stored value does not take the whole policy down: the offending
/// key falls back to its boot value while the other stored values still
/// apply, so the refresh still reports a change.
#[tokio::test]
async fn refresh_falls_back_per_key_on_a_bad_stored_value() {
    crate::gateway::ensure_crypto_provider();
    let deployment = vars(&[
        ("TWO_AUTOMOD", "1"),
        ("TWO_OWEN_USER_ID", OWEN),
        ("TWO_MODERATION_PROTECTED_ROLE_IDS", ROLE),
    ]);
    let resolved = resolve(&deployment, GUILD)
        .expect("boot resolves")
        .expect("automod on");
    let executor = ActionExecutor::with_proxy(
        "test-token".to_owned(),
        Some("http://127.0.0.1:9".to_owned()),
    )
    .expect("executor builds");
    let activation = AutomodActivation::new(
        AutomodRuntime::new(resolved.config, resolved.scope),
        HangingLedger,
        HangingFacts,
        executor,
    );

    let guild = GUILD.to_string();
    let (mut writer, live) = two_bot_core::settings::live_channel();
    writer.publish(&two_bot_core::settings::SettingsSnapshot {
        revision: 1,
        rows: vec![
            two_bot_core::settings::SettingRow {
                guild_id: guild.clone(),
                key: "TWO_AUTOMOD_BAD_WORDS".to_owned(),
                value: json!(["spamword"]),
                version: 1,
            },
            two_bot_core::settings::SettingRow {
                guild_id: guild.clone(),
                key: "TWO_AUTOMOD_REPEAT_COUNT".to_owned(),
                value: json!(999),
                version: 1,
            },
        ],
    });
    assert!(
        refresh_live(&activation, &deployment, &guild, &live),
        "the good stored value applies while the bad one falls back"
    );
    assert!(
        !refresh_live(&activation, &deployment, &guild, &live),
        "settled fallback refresh is a no-op"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stalled_delivery_times_out_without_becoming_acceptance() {
    crate::gateway::ensure_crypto_provider();
    let mut env = HashMap::new();
    env.insert("TWO_AUTOMOD".to_owned(), "1".to_owned());
    let runtime = AutomodRuntime::new(
        AutomodConfig::from_map(&env).unwrap(),
        AutomodScope {
            guild_id: STAGING_GUILD_ID.to_owned(),
            live_approved: false,
        },
    );
    let executor = ActionExecutor::with_proxy(
        "test-token".to_owned(),
        Some("http://127.0.0.1:9".to_owned()),
    )
    .expect("executor builds");
    let activation = AutomodActivation::new(runtime, HangingLedger, HangingFacts, executor);
    assert_eq!(
        process(
            &activation,
            delivery(MessageDeliveryKind::Create),
            "2026-10-02T00:00:00.000Z"
        )
        .await,
        WorkerVerdict {
            funnel: FunnelDisposition::CaptureOnly,
            trigger: FunnelDisposition::CaptureOnly,
        }
    );
    assert_eq!(
        process(
            &activation,
            delivery(MessageDeliveryKind::Update),
            "2026-10-02T00:00:00.000Z"
        )
        .await,
        WorkerVerdict {
            funnel: FunnelDisposition::None,
            trigger: FunnelDisposition::None,
        }
    );
}

/// The JSON escape introducer (U+005C) without a literal backslash, so the
/// escaped-`t` fixtures below carry a genuine backslash-u escape in the
/// frame text rather than the decoded character.
fn escape_introducer() -> char {
    char::from_u32(0x5C).expect("0x5C is the backslash code point")
}

#[test]
fn escaped_event_name_still_selects_message_update() {
    let escape = escape_introducer();
    let frame =
        format!("{{\"op\":0,\"s\":7,\"t\":\"MESSAGE_{escape}u0055PDATE\",\"d\":{{\"id\":\"9\"}}}}");
    assert!(
        !frame.contains("MESSAGE_UPDATE"),
        "fixture must not contain the plain event name"
    );
    assert!(
        is_message_update_dispatch(&frame),
        "decoded `t` selects the edit path for escaped spellings"
    );
}

#[test]
fn other_events_are_not_selected_even_when_they_mention_the_name() {
    // Converse case: a create whose content mentions MESSAGE_UPDATE is not
    // an edit, so its bytes keep the pre-existing parse path.
    let create = json!({
        "op": 0, "s": 7, "t": "MESSAGE_CREATE",
        "d": {"id": "9", "content": "MESSAGE_UPDATE"}
    })
    .to_string();
    assert!(!is_message_update_dispatch(&create));
    assert!(!is_message_update_dispatch(
        r#"{"op":0,"s":7,"t":"MESSAGE_CREATE","d":{"id":"9"}}"#
    ));
    assert!(is_message_update_dispatch(
        r#"{"op":0,"s":7,"t":"MESSAGE_UPDATE","d":{"id":"9"}}"#
    ));
}

#[test]
fn frames_without_a_decoded_event_name_are_not_selected() {
    assert!(!is_message_update_dispatch("not json"));
    assert!(!is_message_update_dispatch(r#"{"op":0,"s":7}"#));
    assert!(!is_message_update_dispatch(
        r#"{"op":0,"s":7,"t":7,"d":{"id":"9"}}"#
    ));
}

#[test]
fn partial_edit_refuses_duplicate_keys_under_an_escaped_event_name() {
    let escape = escape_introducer();
    // Duplicate `id` under an escaped `t`: refused, never last-wins.
    let refused = format!(
        "{{\"op\":0,\"s\":7,\"t\":\"MESSAGE_{escape}u0055PDATE\",\"d\":{{\"id\":\"9\",\"id\":\"10\",\"channel_id\":\"8\",\"guild_id\":\"7\",\"edited_timestamp\":\"2026-10-02T00:00:01.000000+00:00\",\"content\":\"edited\"}}}}"
    );
    assert!(
        !refused.contains("MESSAGE_UPDATE"),
        "fixture must not contain the plain event name"
    );
    assert!(
        partial_edit(&refused, 0).is_none(),
        "escaped MESSAGE_UPDATE with duplicate keys must be refused"
    );
    // Unique keys under an escaped `t`: still an edit.
    let unique = format!(
        "{{\"op\":0,\"s\":7,\"t\":\"MESSAGE_{escape}u0055PDATE\",\"d\":{{\"id\":\"9\",\"channel_id\":\"8\",\"guild_id\":\"7\",\"edited_timestamp\":\"2026-10-02T00:00:01.000000+00:00\",\"content\":\"edited\"}}}}"
    );
    let delivery = partial_edit(&unique, 0).expect("escaped unique edit decodes");
    assert_eq!(delivery.kind, MessageDeliveryKind::Update);
    assert_eq!(delivery.message_id, "9");
}

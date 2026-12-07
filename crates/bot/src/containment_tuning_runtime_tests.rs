#![cfg(test)]
//! Builder-owned live settings, boot refusal and no-effect regression tests.

use super::*;
use crate::tuning_test_support as support;
use support::{closed_pool, snapshot, vars, Capture, GUILD, SENTINEL};
use tracing::instrument::WithSubscriber;
use tracing::Level;

#[tokio::test]
async fn refused_worker_does_not_claim_alert_or_remove_roles() {
    if support::isolated_log_test() {
        return;
    }
    let logs = Capture::default();
    async {
        for key in [WINDOW_KEY, MAX_AGE_KEY, HEAT_KEY, CHANNEL_KEY] {
            for armed in [false, true] {
                let (executor, trap) = support::no_discord();
                let pool = closed_pool().await;
                let mut deployment = vars(&[(HEAT_KEY, "1"), (CHANNEL_KEY, "223456789012345678")]);
                deployment.insert(key.to_owned(), SENTINEL.to_owned());
                let (_, entries) = mpsc::channel(1);
                let mut worker = ContainmentWorker {
                    guild_id: GUILD,
                    settings: StoreSettings::new(pool.clone(), GUILD, deployment),
                    store: ContainmentStore::from_pool(pool),
                    delivery: RaidDelivery::new(executor.clone(), GUILD),
                    executor,
                    trusted_user_ids: HashSet::new(),
                    protected_user_ids: HashSet::new(),
                    bot_user_id: "999".into(),
                    armed,
                    entries,
                    shutdown: Arc::new(crate::raid_runtime::WorkerShutdown::default()),
                };
                let entry = AuditLogObservation {
                    guild_id: GUILD,
                    entry_id:
                        two_bot_cutover::parse::date_to_snowflake(processing_now_ms(0) as u64)
                            .parse()
                            .expect("fresh entry snowflake"),
                    action: AuditLogEventType::ChannelDelete,
                    executor_id: Some(5001),
                    target_id: Some(6001),
                };
                let start = logs.records().len();
                for _ in 0..3 {
                    tokio::time::timeout(Duration::from_secs(2), worker.handle(entry.clone()))
                        .await
                        .expect("refusal must not wait on effects");
                }
                let before_recovery = logs.records();
                let errors: Vec<_> = before_recovery[start..]
                    .iter()
                    .filter(|record| record.level == Level::ERROR)
                    .collect();
                assert_eq!(
                    errors.len(),
                    1,
                    "no claim attempt, policy failure, alert, or log flood"
                );
                assert_eq!(errors[0].fields["key"], key);
                assert!(errors[0].fields["message"].contains("containment_tuning_refused"));
                support::assert_no_discord(&trap);
                // Positive control: the same entry reaches claim_event after
                // a valid read. The closed pool reports that attempt, without
                // ever connecting to a database or recording a real claim.
                worker.settings.deployment.clear();
                assert!(worker
                    .settings
                    .apply_refresh(Ok(Some(snapshot(&[]))))
                    .is_ok());
                worker.handle(entry).await;
                let after = logs.records();
                assert_eq!(
                    after[start..]
                        .iter()
                        .filter(|record| record
                            .fields
                            .get("message")
                            .is_some_and(|message| message.contains("containment_store_failed")))
                        .count(),
                    1,
                    "valid settings reach the durable-claim boundary"
                );
                support::assert_no_discord(&trap);
            }
        }
    }
    .with_subscriber(logs.subscriber())
    .await;
    assert!(!format!("{:?}", logs.records()).contains(SENTINEL));
}

#[tokio::test]
async fn malformed_cold_lists_refuse_boot_before_identity_or_effects() {
    if support::isolated_log_test() {
        return;
    }
    let logs = Capture::default();
    async {
        let guild = two_bot_cutover::STAGING_GUILD_ID
            .parse()
            .expect("staging fence ID");
        for key in [TRUSTED_KEY, PROTECTED_KEY] {
            let (executor, trap) = support::no_discord();
            let mixed = format!("123456789012345678,{SENTINEL},223456789012345678");
            let input = vars(&[
                ("TWO_ANTI_NUKE", "1"),
                ("TWO_ANTI_NUKE_DRY_RUN", "0"),
                (key, &mixed),
            ]);
            assert!(
                AntiNukeFences::from_vars(&input, guild).armed,
                "positive arming control"
            );
            assert!(start_from_vars(
                closed_pool().await,
                executor,
                guild,
                &input,
                tokio::sync::watch::channel(false).1
            )
            .is_none());
            support::assert_no_discord(&trap);
        }
        // Disabled fences stay disabled; malformed lists grant no activation.
        let (executor, trap) = support::no_discord();
        assert!(start_from_vars(
            closed_pool().await,
            executor,
            guild,
            &vars(&[(TRUSTED_KEY, SENTINEL)]),
            tokio::sync::watch::channel(false).1
        )
        .is_none());
        support::assert_no_discord(&trap);
    }
    .with_subscriber(logs.subscriber())
    .await;
    let records = logs.records();
    let errors: Vec<_> = records
        .iter()
        .filter(|record| record.level == Level::ERROR)
        .collect();
    assert_eq!(errors.len(), 2);
    assert_eq!(
        errors
            .iter()
            .map(|record| record.fields["key"].as_str())
            .collect::<Vec<_>>(),
        [TRUSTED_KEY, PROTECTED_KEY]
    );
    assert!(errors
        .iter()
        .all(|record| record.fields["message"].contains("containment_tuning_refused")));
    assert!(!format!("{records:?}").contains(SENTINEL));
}

#[tokio::test]
async fn production_vars_constructor_defaults_to_dry_run_and_joins_with_live_observer() {
    if support::isolated_log_test() {
        return;
    }
    let logs = Capture::default();
    async {
        let guild = two_bot_cutover::STAGING_GUILD_ID
            .parse()
            .expect("staging fence ID");
        let (executor, mock) = support::containment_identity().await;
        let (shutdown, stopping) = tokio::sync::watch::channel(false);
        // No explicit dry-run override: the production default must install
        // observation without arming role removals. Only startup identity
        // GETs can run; no events are queued for DB-dependent processing.
        let (observer, mut supervisor) = start_from_vars(
            closed_pool().await,
            executor,
            guild,
            &vars(&[("TWO_ANTI_NUKE", "1")]),
            stopping,
        )
        .expect("enabled default dry-run installs a supervised observer");
        assert!(futures_util::poll!(&mut supervisor).is_pending());
        shutdown.send(true).expect("service shutdown");
        tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("constructor must propagate shutdown without sender-drop")
            .expect("constructor supervisor joins cleanly");
        let weak = Arc::downgrade(&observer);
        drop(observer);
        assert!(
            weak.upgrade().is_none(),
            "joined supervisor releases observer"
        );
        support::assert_only_containment_identity(mock).await;
    }
    .with_subscriber(logs.subscriber())
    .await;
    let fences: Vec<_> = logs
        .records()
        .into_iter()
        .filter(|record| {
            record
                .fields
                .get("message")
                .is_some_and(|message| message.contains("containment_fences"))
        })
        .collect();
    assert_eq!(fences.len(), 1, "constructor reports its actual boot fence");
    assert_eq!(
        fences[0].fields["armed"], "false",
        "default is safe dry-run"
    );
}

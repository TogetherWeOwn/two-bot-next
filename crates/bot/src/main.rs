//! two-bot-next container entrypoint.
//!
//! Serves liveness (`/health`) and readiness (`/readyz`) and runs the gateway
//! shard supervisor (S3). Without `DISCORD_TOKEN`, `DATABASE_URL`, or a nonzero
//! `GUILD_ID` the shard stays parked and `/readyz` reports `gateway: down`
//! (HTTP 503) — the Container boots healthy on incomplete staging config.

mod activation;
#[cfg(test)]
mod admission_test_support;
mod audit_gateway;
mod audit_runtime;
mod automod_gateway;
#[cfg(test)]
mod backfill_error_chain_acceptance_tests;
mod backfill_retention_chains;
mod backup_cli;
#[cfg(test)]
mod backup_cli_pool_open_tests;
#[cfg(test)]
mod backup_stable_error_codes_acceptance_tests;
mod command_analytics;
mod command_runtime;
#[cfg(test)]
mod command_runtime_tests;
mod commands_cli;
mod community_classifier;
mod community_jobs;
mod containment_runtime;
#[cfg(test)]
mod containment_runtime_evidence_tests;
#[cfg(test)]
mod containment_runtime_tests;
#[cfg(test)]
mod custom_command_lookup_outage_acceptance_tests;
mod database_roles_cli;
mod db_log;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../discord/tests/common/mod.rs"]
mod discord_test_common;
mod dispatch;
#[cfg(test)]
mod drop_poison_test_serial;
mod erasure_cli;
mod event_cli;
mod event_permission_readback;
mod event_social;
mod eventsub_delivery;
mod eventsub_http;
mod eventsub_reconcile;
mod feed_jobs;
mod game_night;
#[expect(
    clippy::expect_used,
    reason = "deferred while open PR #4028 edits this module; audited 0 outside-data panics"
)]
mod gateway;
mod gateway_capture;
mod gateway_lifecycle_capture;
mod guild_event_tools;

#[cfg(test)]
#[path = "gateway_supervised.rs"]
mod gateway_backoff;
mod gateway_commands;
mod gateway_failure;
mod gateway_intake;
mod gateway_metrics;
mod gateway_replay;
mod gateway_restart;
mod gateway_rsvp;
#[cfg(test)]
mod gateway_tests;
mod giveaway_runtime;
mod home_stats_command;
#[cfg(test)]
mod hotpath_settings_test_support;
mod interaction_admission;
#[cfg(test)]
mod interaction_composition_tests;
mod internal_action_http;
pub use internal_action_http::live_snapshot::LiveSnapshotEndpoint;
mod event_store_metrics;
#[cfg(test)]
mod home_gate_matrix_tests;
mod internal_action_rehearsal;
mod jobs;
mod join_risk_runtime;
#[cfg(test)]
mod join_risk_runtime_tests;
#[cfg(test)]
mod join_risk_tuning_refusal_tests;
mod lfg_jobs;
#[cfg(test)]
mod lfg_jobs_tests;
#[cfg(test)]
mod lfg_lifecycle_jobs_acceptance;
#[cfg(test)]
mod lifecycle_tests;
mod live_feed;
mod logging;
mod member_cli;
mod member_count;
mod member_list;
mod member_runtime;
mod membership;
mod metrics_http;
mod moderation_cli;
mod moderation_recent_command;
mod moderation_release_cli;
mod music_callback;
mod music_capture;
mod n8n_webhook;
mod next_event_command;
#[cfg(test)]
mod observability_event_conformance_tests;
mod onboarding;
#[cfg(test)]
mod onboarding_preview_review_tests;
#[cfg(test)]
mod onboarding_tests;
#[cfg(test)]
mod onboarding_unknown_only_acceptance_tests;
#[cfg(test)]
mod onboarding_worker_failure_acceptance_tests;
#[cfg(test)]
mod ops_audit_acceptance_tests;
mod ops_backfill;
mod ops_http;
mod preflight;
mod privacy_command;
mod privacy_opt_out_question;
mod raid_runtime;
#[cfg(test)]
mod raid_runtime_tests;
mod reaction_queue;
mod repeat_privacy_cli;
mod restore_drill;
mod retention_alerts;
#[cfg(test)]
mod retention_error_chain_acceptance_tests;
mod retention_jobs;
#[cfg(test)]
mod retention_runtime_tests;
mod retention_unqueued;
mod roster_watch;
mod schedule_runtime;
mod scheduled_jobs;
mod scheduled_sticky;
mod server;
mod settings_jobs;
#[cfg(test)]
mod stale_control_expired_reply_acceptance_tests;

#[allow(dead_code)]
mod self_role_handlers;
#[allow(dead_code)]
mod self_role_runtime;
mod shutdown;
#[cfg(test)]
mod smoke_error_contract_tests;
mod staging_help_smoke_reconcile;
mod staging_music_fixture_reconcile;
mod steam_jobs;
mod sticky_cleanup;
#[cfg(test)]
mod ticket_component_admission_acceptance_tests;
mod ticket_runtime;
#[cfg(test)]
#[path = "../../core/tests/support/tracing_capture.rs"]
mod tracing_capture;

#[cfg(test)]
mod tuning_test_support;
mod voice_receipts;
mod voice_snapshot;
mod website_jobs;
#[cfg(test)]
mod website_roster_cap_acceptance_tests;
#[cfg(test)]
mod worker_supervision_acceptance_tests;
#[cfg(test)]
mod worker_supervision_builder_tests;
#[cfg(test)]
mod worker_supervision_review_tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tracing::{info, Instrument};
use two_bot_core::{ComponentStatus, Config, VoiceGates};

use futures_util::FutureExt as _;
use gateway::{
    build_persistent_pipeline, build_shard, build_voice_runtime, ensure_crypto_provider,
    intents_from_env, run_shard, GatewayState, ShardState,
};
use gateway_failure::{step_failure, FailureClass, FailureSlot, GatewayFailure};
use server::SharedState;
use website_jobs::serve;

#[tokio::main]
async fn main() {
    ensure_crypto_provider();
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    if cli_args.first().map(String::as_str) == Some("analytics-rollup") {
        let Err(reason) = analytics_rollup(&cli_args[1..]).await else {
            return;
        };
        eprintln!("{reason}");
        std::process::exit(2);
    }
    if cli_args.first().is_some_and(|arg| arg == "preflight") {
        std::process::exit(preflight::dispatch(&cli_args[1..]).await);
    }
    if cli_args.first().is_some_and(|arg| arg == "moderation") {
        std::process::exit(moderation_cli::dispatch(&cli_args[1..]).await);
    }
    if cli_args.first().is_some_and(|arg| arg == "steam-import") {
        std::process::exit(steam_jobs::dispatch(&cli_args[1..]).await);
    }
    if cli_args.first().map(String::as_str) == Some("rehearse-internal-actions") {
        logging::init();
        if let Err(error_class) = internal_action_rehearsal::serve(&cli_args[1..]).await {
            tracing::error!(error_class, "internal-action startup refused");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().any(|arg| arg == "--healthcheck") {
        std::process::exit(healthcheck().await);
    }

    if cli_args.first().is_some_and(|arg| arg == "commands") {
        std::process::exit(commands_cli::dispatch(&cli_args[1..]).await);
    }
    let row_staging = matches!(cli_args.as_slice(), [flag] if flag == "--row-staging");
    if !row_staging && !cli_args.is_empty() {
        if matches!(cli_args[0].as_str(), "--help" | "-h") {
            print_backup_help_and_exit().await;
        }
        let code = backup_cli::dispatch(&cli_args).await;
        if code != 100 {
            std::process::exit(code);
        }
    }

    two_bot_core::metrics::global().mark_process_started();
    logging::init();
    run(&cli_args, row_staging)
        .instrument(logging::run_span())
        .await;
}

async fn analytics_rollup(args: &[String]) -> Result<(), &'static str> {
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};
    use two_bot::event_capture::{rollup, RollupPeriod};

    let [period, at] = args else {
        return Err("Usage: two-bot analytics-rollup <hour|day> <RFC3339 instant>");
    };
    let period = match period.as_str() {
        "hour" => RollupPeriod::Hour,
        "day" => RollupPeriod::Day,
        _ => return Err("Expected hour or day"),
    };
    let at = OffsetDateTime::parse(at, &Rfc3339).map_err(|_| "Expected an RFC3339 instant")?;
    if !two_bot::event_capture::enabled(
        std::env::var("TWO_VOICE_PRESENCE_CAPTURE").ok().as_deref(),
        std::env::var(retention_jobs::MODE_SETTING).ok().as_deref(),
    ) {
        return Err("Voice and presence analytics is disabled");
    }
    let config = Config::from_env().map_err(|_| "Invalid analytics configuration")?;
    let (Some(guild @ 1..), Some(url)) = (config.guild_id, config.database_url) else {
        return Err("GUILD_ID and DATABASE_URL required");
    };
    let db = two_bot_cutover::connect(url.expose(), 1, true)
        .await
        .map_err(|_| "Analytics database unavailable")?;
    let rows = rollup(db.pool(), guild, at, period)
        .await
        .map_err(|_| "Analytics rollup unavailable")?;
    serde_json::to_writer(std::io::stdout().lock(), &rows)
        .map_err(|_| "Cannot write analytics rollup")
}

async fn run(cli_args: &[String], row_staging: bool) {
    command_analytics::install();
    let receiver_config = two_bot_core::internal_action_config::InternalActionConfig::from_env()
        .unwrap_or_else(|_| {
            tracing::error!(
                error_class = "receiver_config_invalid",
                "internal-action startup refused"
            );
            std::process::exit(1);
        });
    let eventsub_config = two_bot_core::eventsub_receiver_config::EventsubReceiverConfig::from_env(
    )
    .unwrap_or_else(|_| {
        tracing::error!(
            error_class = "receiver_config_invalid",
            "eventsub startup refused"
        );
        std::process::exit(1);
    });
    let eventsub_delivery_config =
        two_bot_core::eventsub_delivery_config::EventsubDeliveryConfig::from_env().unwrap_or_else(
            |_| {
                tracing::error!(
                    error_class = "receiver_config_invalid",
                    "eventsub startup refused"
                );
                std::process::exit(1);
            },
        );
    if eventsub_delivery_config.is_some() && eventsub_config.is_none() {
        tracing::error!(
            error_class = "receiver_config_invalid",
            "eventsub startup refused"
        );
        std::process::exit(1);
    }
    let config = Config::from_env().unwrap_or_else(|err| {
        if receiver_config.is_some() {
            tracing::error!(
                error_class = "receiver_prerequisites_invalid",
                "internal-action startup refused"
            );
            std::process::exit(1);
        }
        tracing::warn!(msg = "config_invalid", reason = %err, "config invalid; continuing with safe defaults");
        Config {
            discord_token: std::env::var("DISCORD_TOKEN")
                .ok()
                .map(two_bot_core::Secret::new),
            database_url: std::env::var("DATABASE_URL")
                .ok()
                .map(two_bot_core::Secret::new),
            listen_addr: std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_owned()),
            guild_id: None,
        }
    });

    let activation = activation::BootActivation::from_config(&config);
    activation.log_refusals();
    if receiver_config.as_ref().is_some_and(|receiver| {
        internal_receiver_prerequisites(&config, receiver.web_jobs_guild()).is_err()
    }) {
        tracing::error!(
            error_class = "receiver_prerequisites_invalid",
            "internal-action startup refused"
        );
        std::process::exit(1);
    }
    let gateway = Arc::new(RwLock::new(GatewayState::new(&config)));
    let listener = server::bind(&config.listen_addr).await.unwrap_or_else(|_| {
        tracing::error!(
            startup_phase = "listener_bind",
            error_class = "listener_bind_failed",
            "container listener failed"
        );
        std::process::exit(1);
    });
    let gateway_url = match std::env::var("DISCORD_GATEWAY_URL") {
        Ok(url) => Some(url),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            tracing::error!(
                startup_phase = "gateway_override",
                error_class = "gateway_override_invalid",
                "DISCORD_GATEWAY_URL must be valid UTF-8"
            );
            std::process::exit(1);
        }
    };
    if gateway_url
        .as_deref()
        .is_some_and(|url| !gateway::is_loopback_gateway(url))
    {
        tracing::error!(
            startup_phase = "gateway_override",
            error_class = "gateway_override_invalid",
            "DISCORD_GATEWAY_URL must be a loopback mock websocket address"
        );
        std::process::exit(1);
    }

    if let Ok((token, _, guild_id)) = gateway_prerequisites(&config) {
        if let Err(error) = commands_cli::publish_on_boot(token, guild_id).await {
            tracing::error!(reason = %error, "boot command registry synchronization failed");
            std::process::exit(1);
        }
    }

    let smoke_reconcile = staging_help_smoke_reconcile::maybe_reconcile_on_boot(
        config
            .discord_token
            .as_ref()
            .map(|secret| secret.expose().clone()),
        config.guild_id,
    );

    let gateway_database_url = gateway_prerequisites(&config).ok().map(|(_, url, _)| url);
    let database_url = if row_staging {
        Some(row_staging_url(&config).unwrap_or_else(|| {
            tracing::error!("row staging requires a lane database and no Discord credentials");
            std::process::exit(1);
        }))
    } else {
        gateway_database_url
    };
    let open_feature_pool = async {
        let url = database_url?;
        let connect = tokio::time::timeout(
            Duration::from_secs(if row_staging { 120 } else { 30 }),
            async {
                let store = two_bot_store::Store::connect(url, true).await?;
                if row_staging {
                    migrate_row_staging(&store).await?;
                }
                Ok::<_, two_bot_store::ConnectError>(store)
            },
        );
        match logging::time_startup("feature_pool", connect).await {
            Ok(Ok(store)) => {
                metrics_http::register_pool(store.pool().clone());
                two_bot_core::database_pool::release_idle(store.pool(), 2);
                Some(store)
            }
            _ => {
                staging_help_smoke_reconcile::drain_reconcile_on_failure(smoke_reconcile).await;
                tracing::error!(
                    startup_phase = "database_init",
                    error_class = "database_connect_failed",
                    "database initialization failed; exiting for supervisor restart"
                );
                std::process::exit(1);
            }
        }
    };
    let open_checkpoint_pool = gateway_database_url.map(|url| {
        let url = url.to_owned();
        tokio::spawn(
            async move {
                logging::time_startup(
                    "checkpoint_pool",
                    two_bot_cutover::connect(&url, gateway::GATEWAY_POOL_MAX, true),
                )
                .await
            }
            .in_current_span(),
        )
    });
    let (store, voice_boot) = tokio::join!(
        open_feature_pool,
        gateway::connect_voice_runtime(&config, VoiceGates::from_env().enabled),
    );
    let state = SharedState::new(
        Arc::clone(&gateway),
        store.as_ref().map(|s| s.pool().clone()),
    )
    .with_gateway_fail_injection(server::gateway_failure_injection_from_env());
    if state.gateway_fail_injected {
        tracing::warn!(
            msg = "gateway_readiness_failure_injection_active",
            "gateway readiness failure injection active; /readyz reports gateway down for the staging rollback drill"
        );
    }

    if let Some(pool) = store.as_ref().map(|s| s.pool().clone()) {
        let vars: std::collections::HashMap<String, String> = std::env::vars().collect();
        let gates = two_bot_core::disable_preflight::DisableGates::from_map(&vars);
        if !gates.moderation || !gates.automations {
            let overridden = two_bot_core::disable_preflight::override_active(&vars, cli_args);
            match two_bot_core::disable_preflight::boot_check(&pool, &gates, overridden).await {
                Ok(two_bot_core::disable_preflight::BootVerdict::Proceed) => {}
                Ok(two_bot_core::disable_preflight::BootVerdict::Refused(owed)) => {
                    tracing::error!(
                        owed = %owed.report(),
                        "moderation_disable_refused: boot refused with moderation/automation disabled while releases are owed; complete or cancel them, or set TWO_ALLOW_OWED_RELEASES=1 to override"
                    );
                    std::process::exit(1);
                }
                Ok(two_bot_core::disable_preflight::BootVerdict::Overridden(owed)) => {
                    tracing::warn!(
                        owed = %owed.report(),
                        "moderation_disable_override: booting with moderation/automation disabled while releases are owed; members may stay banned and channels locked"
                    );
                }
                Err(_) => {
                    tracing::error!(
                        error_class = "moderation_disable_unknown",
                        "moderation_disable_refused: owed-release state unreadable while moderation/automation is disabled; refusing boot"
                    );
                    std::process::exit(1);
                }
            }
        }
    }

    let voice_cache = voice_snapshot::new_shared_cache();
    let membership = Arc::<membership::Membership>::default();
    let voice_clock = voice_snapshot::VoiceOccupancyClock::new();
    let state = state
        .with_event_permission_readback(event_permission_readback::Readback::from_env(
            config.guild_id,
            Arc::clone(&voice_cache),
        ))
        .with_music_callback(music_callback::Readback::from_env(
            config.guild_id,
            Arc::clone(&voice_cache),
        ));
    let mut live_snapshot_owner = None;
    let receiver = match receiver_config {
        Some(mut receiver_config) => {
            let token = internal_receiver_prerequisites(&config, receiver_config.web_jobs_guild())
                .unwrap_or_else(|_| {
                    tracing::error!(
                        error_class = "receiver_prerequisites_invalid",
                        "internal-action startup refused"
                    );
                    std::process::exit(1);
                });
            let Some(db) = store.as_ref() else {
                tracing::error!(
                    error_class = "receiver_store_missing",
                    "internal-action startup refused"
                );
                std::process::exit(1);
            };
            let pool = db.pool().clone();
            let snapshot = receiver_config.take_live_snapshot_key().map(|key| {
                let Some(guild_id) = config.guild_id.and_then(std::num::NonZeroU64::new) else {
                    tracing::error!(
                        error_class = "receiver_prerequisites_invalid",
                        "internal-action startup refused"
                    );
                    std::process::exit(1);
                };
                let guild = twilight_model::id::Id::from(guild_id);
                let (live, _) = two_bot::live_gateway::LiveGateway::for_guild(guild, pool.clone());
                let owner = Arc::new(RwLock::new(live));
                let snapshot = LiveSnapshotEndpoint::new(
                    Arc::clone(&owner),
                    two_bot_core::internal_action_store::InternalActionStore::new(pool.clone()),
                    Some((key, two_bot_core::realtime_wire::Id(guild.into_nonzero()))),
                );
                live_snapshot_owner = Some(owner);
                snapshot
            });
            Some(
                internal_action_http::bind(
                    receiver_config,
                    pool,
                    token,
                    Arc::clone(&voice_cache),
                    Arc::clone(&voice_clock),
                    Arc::clone(&gateway),
                    internal_action_http::ReceiverMode::Standard(snapshot),
                )
                .await
                .unwrap_or_else(|_| {
                    tracing::error!(
                        error_class = "receiver_bind_failed",
                        "internal-action startup refused"
                    );
                    std::process::exit(1);
                }),
            )
        }
        None => None,
    };

    let eventsub_receiver = match eventsub_config {
        Some(eventsub_config) => {
            let delivery = eventsub_delivery_config.map(|delivery_config| {
                let refuse = |error_class: &'static str| -> ! {
                    tracing::error!(error_class, "eventsub startup refused");
                    std::process::exit(1);
                };
                let Some(token) = config
                    .discord_token
                    .as_ref()
                    .map(|secret| secret.expose().as_str())
                    .filter(|token| !token.is_empty())
                else {
                    refuse("receiver_token_missing")
                };
                let Some(db) = store.as_ref() else {
                    refuse("receiver_store_missing")
                };
                let pool = db.pool().clone();
                let proxy = std::env::var("DISCORD_API_BASE")
                    .ok()
                    .filter(|value| !value.is_empty());
                let announcements_permitted = activation.go_live_delivery_permitted();
                eventsub_delivery::build_delivery_deps(
                    pool,
                    token,
                    proxy,
                    &delivery_config,
                    announcements_permitted,
                )
                .unwrap_or_else(|error_class| refuse(error_class))
            });
            Some(
                eventsub_http::bind_with_delivery(eventsub_config, delivery)
                    .await
                    .unwrap_or_else(|_| {
                        tracing::error!(
                            error_class = "receiver_bind_failed",
                            "eventsub startup refused"
                        );
                        std::process::exit(1);
                    }),
            )
        }
        None => None,
    };

    let self_roles = match (gateway_prerequisites(&config), store.as_ref()) {
        (Ok((token, _, guild_id)), Some(db))
            if activation.permitted(two_bot_core::activation::LiveCapability::SelfRoles) =>
        {
            self_role_handlers::SelfRoleService::from_env(db.pool().clone(), token, guild_id).await
        }
        _ => None,
    };
    let member = match (gateway_prerequisites(&config), store.as_ref()) {
        (Ok((_, _, guild_id)), Some(db)) => {
            member_runtime::MemberRuntime::from_env(db.pool().clone(), guild_id)
        }
        _ => None,
    };
    let (shutdown, stopping) = tokio::sync::watch::channel(false);
    let statbot_sizing = event_store_metrics::enabled(
        std::env::var(retention_jobs::MODE_SETTING).ok().as_deref(),
        [
            std::env::var("TWO_EVENT_STORE_CAPTURE").ok().as_deref(),
            std::env::var("TWO_EVENT_STORE_LIFECYCLE").ok().as_deref(),
            std::env::var("TWO_VOICE_PRESENCE_CAPTURE").ok().as_deref(),
        ],
    );
    let sizing_task = config
        .guild_id
        .filter(|guild| statbot_sizing && *guild != 0)
        .zip(store.as_ref())
        .map(|(guild, store)| {
            event_store_metrics::start(store.pool().clone(), guild, stopping.clone())
        });
    let (activity_drained, activity_drain) = tokio::sync::watch::channel(false);
    let (capture, capture_task) = config
        .guild_id
        .zip(store.as_ref())
        .filter(|_| {
            two_bot::event_capture::enabled(
                std::env::var("TWO_VOICE_PRESENCE_CAPTURE").ok().as_deref(),
                std::env::var(retention_jobs::MODE_SETTING).ok().as_deref(),
            )
        })
        .map(|(guild, db)| {
            let gaps = community_jobs::CaptureSpan::global().gaps();
            let drained = activity_drain.clone();
            two_bot::event_capture::Capture::start(guild, db.pool().clone(), drained, gaps)
        })
        .unzip();
    let (voice, flush_task) = match build_voice_runtime(voice_boot, activity_drain).await {
        Some((sink, flush)) => (Some(sink), Some(flush)),
        None => (None, None),
    };
    if let (Some(voice), Some(capture)) = (&voice, &capture) {
        voice.set_event_capture(capture.clone());
    }

    let webhook_secret = eventsub_receiver
        .as_ref()
        .map(|receiver| receiver.secret_snapshot());
    let reconcile_task = eventsub_reconcile::spawn_if_enabled(shutdown.subscribe(), webhook_secret);
    let latch_mark: Arc<std::sync::Mutex<Option<Instant>>> = Arc::new(std::sync::Mutex::new(None));
    let latch_mark_task = Arc::clone(&latch_mark);
    let mut latch_rx = shutdown.subscribe();
    let latch_observer = tokio::spawn(async move {
        let _ = latch_rx.wait_for(|latched| *latched).await;
        *lock_latch_mark(&latch_mark_task) = Some(Instant::now());
    });
    let worker_supervisors: Arc<
        std::sync::Mutex<Vec<(&'static str, tokio::task::JoinHandle<()>)>>,
    > = Arc::new(std::sync::Mutex::new(Vec::new()));

    let automod_slot: automod_gateway::Slot = Arc::default();
    let gateway_task = if let Ok((token, _, guild_id)) = gateway_prerequisites(&config) {
        let token = token.to_owned();
        let failure_slot = state.failure.clone();
        let privileged_intent_grants = Arc::clone(&state.privileged_intent_grants);
        let statbot_capture_writers = Arc::clone(&state.statbot_capture_writers);
        let music_callback = state.music_callback();
        let state = Arc::clone(&gateway);
        let slot = Arc::clone(&automod_slot);
        let voice_cache = Arc::clone(&voice_cache);
        let site_cache = Arc::clone(&voice_cache);
        let gateway_membership = Arc::clone(&membership);
        let self_roles = self_roles.clone();
        let member = member.clone();
        let linger_stop = stopping.clone();
        let worker_shutdown = shutdown.clone();
        let worker_supervisors_task = Arc::clone(&worker_supervisors);
        let gateway_span = logging::gateway_span(guild_id);
        let task = async move {
            let outcome: Result<Result<(), gateway_failure::StepFailure>, _> =
                std::panic::AssertUnwindSafe(async {
                    let db = store.ok_or_else(|| {
                        step_failure(
                            FailureClass::StoreUnavailable,
                            "store_unavailable",
                            sqlx::Error::InvalidArgument(
                                "DATABASE_URL required for gateway checkpoint".into(),
                            ),
                        )
                    })?;
                    let gateway_db = open_checkpoint_pool
                        .ok_or_else(|| {
                            step_failure(
                                FailureClass::GatewayPoolConnectFailed,
                                "gateway_pool_connect",
                                sqlx::Error::InvalidArgument(
                                    "checkpoint pool missing for configured gateway".into(),
                                ),
                            )
                        })?
                        .await
                        .unwrap_or_else(|_| {
                            Err(sqlx::Error::InvalidArgument(
                                "checkpoint pool task failed".into(),
                            ))
                        })
                        .map_err(|error| {
                            step_failure(
                                FailureClass::GatewayPoolConnectFailed,
                                "gateway_pool_connect",
                                error,
                            )
                        })?;
                    let pool = db.pool().clone();
                    let store = two_bot_cutover::gateway_session::GatewaySessionStore::new(
                        gateway_db.pool().clone(),
                        guild_id.to_string(),
                        0,
                    )
                    .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
                        gateway_url.as_deref(),
                    ))
                    .with_refresh_pool(pool.clone());
                    if let Some(capture) = &capture {
                        capture.follow(store.clone());
                    }
                    if let Some(voice) = &voice {
                        voice.follow_gateway(store.clone());
                    }
                    let load_checkpoint = async {
                        logging::time_startup(
                            "checkpoint_boot_state",
                            gateway::load_boot_session(&store),
                        )
                        .await
                        .map_err(|error| {
                            step_failure(
                                FailureClass::CheckpointLoadFailed,
                                "checkpoint_load",
                                error,
                            )
                        })
                    };
                    let gates = match two_bot_core::OnboardingGates::from_env() {
                        Ok(gates) => gates,
                        Err(_) => {
                            let _ = load_checkpoint.await?;
                            return Err(step_failure(
                                FailureClass::OnboardingGatesInvalid,
                                "onboarding_gates",
                                sqlx::Error::InvalidArgument("invalid onboarding gates".into()),
                            ));
                        }
                    };
                    let runtime = command_runtime::CommandRuntime::from_env(
                        pool.clone(),
                        &token,
                        guild_id,
                        self_roles,
                        gates,
                        member,
                        &activation,
                        voice.is_some(),
                    );
                    if voice
                        .as_ref()
                        .is_some_and(|sink| sink.lobby_beacon_enabled())
                    {
                        if let Some(runtime) = &runtime {
                            runtime.enable_lobby_beacon();
                        }
                    }
                    let interactions = runtime.as_ref().and_then(|runtime| {
                        build_interaction_runtime(
                            &pool,
                            guild_id,
                            &gates,
                            runtime.executor(),
                            &activation,
                        )
                    });
                    let load_state = async {
                        let saved = load_checkpoint.await?;
                        let leveling = runtime.as_ref().map(|runtime| runtime.leveling());
                        let pipeline = Arc::new(
                            logging::time_startup(
                                "funnel_state",
                                build_persistent_pipeline(
                                    &store,
                                    guild_id,
                                    token.clone(),
                                    leveling,
                                    voice_cache,
                                ),
                            )
                            .await
                            .map_err(|error| {
                                step_failure(
                                    FailureClass::MilestonesLoadFailed,
                                    "milestones_load",
                                    error,
                                )
                            })?,
                        );
                        Ok::<_, gateway_failure::StepFailure>((saved, pipeline))
                    };
                    let initialize_commands = async {
                        if let Some(runtime) = &runtime {
                            let vars: std::collections::HashMap<String, String> =
                                std::env::vars().collect();
                            let config =
                                gateway_commands::GatewayCommandConfig::from_map_for_activation(
                                    guild_id,
                                    &vars,
                                    activation.permitted(
                                        two_bot_core::activation::LiveCapability::Moderation,
                                    ),
                                )
                                .map_err(|error| {
                                    step_failure(
                                        FailureClass::CustomCommandsInitFailed,
                                        "custom_commands_config",
                                        error,
                                    )
                                })?;
                            logging::time_startup(
                                "custom_command_context",
                                runtime.initialize_custom_commands(config),
                            )
                            .await
                            .map_err(|error| {
                                step_failure(
                                    FailureClass::CustomCommandsInitFailed,
                                    "custom_commands_init",
                                    error,
                                )
                            })?;
                        }
                        let onboarding = match runtime.as_ref() {
                            Some(runtime) => Some(Arc::new(
                                logging::time_startup(
                                    "onboarding_identity",
                                    onboarding::OnboardingRuntime::from_env(
                                        pool.clone(),
                                        runtime.executor(),
                                        guild_id,
                                    ),
                                )
                                .await
                                .map_err(|_| {
                                    step_failure(
                                        FailureClass::OnboardingInitFailed,
                                        "onboarding_init",
                                        sqlx::Error::InvalidArgument(
                                            "onboarding initialization failed".into(),
                                        ),
                                    )
                                })?,
                            )),
                            None => {
                                tracing::warn!(
                                    "command runtime parked; onboarding runtime disabled"
                                );
                                None
                            }
                        };
                        Ok::<_, gateway_failure::StepFailure>(onboarding)
                    };
                    let (loaded, onboarding) = tokio::join!(load_state, initialize_commands);
                    let (saved, pipeline) = loaded?;
                    let onboarding = onboarding?;
                    pipeline.set_voice_transition_observer(voice_clock.clone());
                    if std::env::var("TWO_COMMUNITY_SCORECARD").is_ok_and(|v| v == "1") {
                        if let Err(error) = pipeline.enable_community_facts(pool.clone()) {
                            tracing::warn!(
                                reason = %error,
                                "community facts arming refused; capture disabled"
                            );
                        }
                    }
                    let raid_executor = match runtime.as_ref() {
                        Some(runtime) => runtime.executor(),
                        None => two_bot_discord::ActionExecutor::with_proxy(
                            token.clone(),
                            std::env::var("DISCORD_API_BASE")
                                .ok()
                                .filter(|value| !value.is_empty()),
                        )
                        .map_err(|_| {
                            step_failure(
                                FailureClass::RaidExecutorFailed,
                                "raid_executor",
                                sqlx::Error::InvalidArgument("raid REST executor failed".into()),
                            )
                        })?,
                    };
                    let live_feed = live_feed::LiveFeed::from_env(
                        guild_id,
                        site_cache,
                        Arc::clone(&voice_clock),
                        Arc::clone(&state),
                        raid_executor.clone(),
                        pool.clone(),
                    )
                    .map(|feed| feed.start(worker_shutdown.subscribe()));
                    let feeds_site = live_feed.is_some();
                    if let Some(supervisor) = live_feed {
                        lock_worker_supervisors(&worker_supervisors_task)
                            .push(("live_feed", supervisor));
                    }
                    let (raid, raid_supervisor) = raid_runtime::start_from_env(
                        pool.clone(),
                        raid_executor.clone(),
                        guild_id,
                        worker_shutdown.subscribe(),
                    );
                    lock_worker_supervisors(&worker_supervisors_task)
                        .push(("raid_runtime", raid_supervisor));
                    let (join_chain, risk_supervisor) = join_risk_runtime::chain_from_env(
                        pool.clone(),
                        raid_executor.clone(),
                        guild_id,
                        raid,
                        worker_shutdown.subscribe(),
                    );
                    pipeline.set_join_observer(join_chain);
                    if let Some(supervisor) = risk_supervisor {
                        lock_worker_supervisors(&worker_supervisors_task)
                            .push(("join_risk_runtime", supervisor));
                    }
                    if let Some((containment, supervisor)) = containment_runtime::start_from_env(
                        pool.clone(),
                        raid_executor,
                        guild_id,
                        worker_shutdown.subscribe(),
                    ) {
                        lock_worker_supervisors(&worker_supervisors_task)
                            .push(("containment_runtime", supervisor));
                        pipeline.set_audit_entry_observer(containment);
                    }
                    let vars: std::collections::HashMap<String, String> =
                        std::env::vars().collect();
                    let automod_config = if activation
                        .permitted(two_bot_core::activation::LiveCapability::Automod)
                    {
                        automod_gateway::resolve(&vars, guild_id).map_err(|reason| {
                            tracing::error!(reason, "automod configuration rejected");
                            step_failure(
                                FailureClass::AutomodConfigInvalid,
                                "automod_config",
                                sqlx::Error::InvalidArgument(reason.into()),
                            )
                        })?
                    } else {
                        None
                    };
                    let automod = match automod_config {
                        Some(resolved) => {
                            let executor = match runtime.as_ref() {
                                Some(runtime) => runtime.executor(),
                                None => two_bot_discord::ActionExecutor::with_proxy(
                                    token.clone(),
                                    std::env::var("DISCORD_API_BASE")
                                        .ok()
                                        .filter(|value| !value.is_empty()),
                                )
                                .map_err(|_| {
                                    step_failure(
                                        FailureClass::AutomodExecutorFailed,
                                        "automod_executor",
                                        sqlx::Error::InvalidArgument(
                                            "automod REST executor failed".into(),
                                        ),
                                    )
                                })?,
                            };
                            let mode = resolved.mode();
                            let automod = automod_gateway::build(resolved, pool, executor);
                            automod_gateway::follow(&automod, store.clone());
                            let _ = slot.set(Arc::clone(&automod));
                            if let Some(runtime) = &runtime {
                                runtime.set_automod(Arc::clone(&automod));
                            }
                            info!(mode, "automod activation wired into the gateway loop");
                            Some(automod)
                        }
                        None => None,
                    };
                    if let Some(runtime) = runtime.as_ref() {
                        let funnel = pipeline.handlers().store().clone();
                        runtime.set_member_milestone_reset(Arc::new(move |guild, member| {
                            funnel.forget_member(guild, member);
                        }));
                    }
                    if let (Some(runtime), Some(voice)) = (runtime.as_ref(), voice.as_ref()) {
                        let beacons = Arc::clone(voice);
                        runtime.set_voice_beacon_dismissal(Arc::new(move |guild, member| {
                            beacons.dismiss_member_beacons(guild, member);
                        }));
                        let voice = Arc::clone(voice);
                        runtime.set_voice_kick_vote(Arc::new(move |interaction| {
                            let voice = Arc::clone(&voice);
                            Box::pin(async move { voice.kick_vote(interaction).await })
                        }));
                    }
                    let music = runtime.as_ref().and_then(|runtime| {
                        let dispatcher = Arc::clone(runtime);
                        let owns =
                            Arc::new(move |interaction: &_| dispatcher.music_yielded(interaction));
                        let music = two_bot::music_commands::from_env(
                            guild_id,
                            token.clone(),
                            owns,
                            db.pool().clone(),
                        );
                        music.inspect(|_| runtime.enable_music())
                    });
                    if let (Some(callback), Some(runtime)) = (&music_callback, runtime.as_ref()) {
                        callback.set_identities(runtime.executor().command_identities());
                    }
                    let voice = music_capture::MusicVoiceTap::wrap(voice, Some(guild_id), music);

                    let capture_flag = std::env::var("TWO_EVENT_STORE_CHANNEL_ACTIVITY").ok();
                    let (channel_activity, capture_worker) =
                        two_bot::channel_activity::Capture::start(
                            store.clone(),
                            guild_id,
                            capture_flag.as_deref(),
                            community_jobs::CaptureSpan::global().gaps(),
                        )
                        .unzip();
                    let shard_state = ShardState {
                        snapshot_owner: live_snapshot_owner,
                        feeds_site,
                        capture,
                        capture_guild: gateway_capture::deployment_guild(
                            guild_id,
                            std::env::var("TWO_EVENT_STORE_CAPTURE").ok().as_deref(),
                            std::env::var(retention_jobs::MODE_SETTING).ok().as_deref(),
                        ),
                        lifecycle_guild: gateway_capture::deployment_guild(
                            guild_id,
                            std::env::var("TWO_EVENT_STORE_LIFECYCLE").ok().as_deref(),
                            std::env::var(retention_jobs::MODE_SETTING).ok().as_deref(),
                        ),
                        channel_activity,
                        membership: Some(gateway_membership),
                        fact_capture: community_jobs::CaptureSpan::global(),
                        ..ShardState::for_deployment(Arc::clone(&state), guild_id)
                    };
                    let intents = shard_state.intents(intents_from_env(&activation));
                    if let Some(writers) = server::statbot_capture_writers(&shard_state, intents) {
                        let _ = statbot_capture_writers.set(writers);
                    }
                    info!(
                        msg = "gateway_intents",
                        voice_presences =
                            intents.contains(twilight_model::gateway::Intents::GUILD_PRESENCES),
                        "gateway intents resolved"
                    );
                    pipeline.set_message_content_delivered(
                        intents.contains(twilight_gateway::Intents::MESSAGE_CONTENT),
                    );
                    if let Some(grants) = preflight::boot_intent_grants(
                        &token,
                        db.pool(),
                        activation.application_id(),
                        std::env::var(preflight::INTENT_PREFLIGHT_ENV)
                            .as_deref()
                            .unwrap_or_default(),
                    )
                    .await
                    {
                        let _ = privileged_intent_grants.set(grants);
                    }
                    let shard = build_shard(token, intents, saved.as_ref(), gateway_url.as_deref());
                    info!(
                        msg = "gateway_connecting",
                        resume = saved.is_some(),
                        sequence = saved.as_ref().map(|saved| saved.sequence),
                        checkpoint_age_ms = saved.as_ref().map(|saved| {
                            two_bot_core::funnel::now_millis_for_test()
                                .saturating_sub(saved.updated_at_ms)
                        }),
                        "durable gateway initialized; shard connecting"
                    );
                    let result = run_shard(
                        shard,
                        pipeline,
                        shard_state,
                        store,
                        interactions,
                        onboarding,
                        runtime,
                        automod,
                        voice,
                        async move {
                            server::shutdown_requested(stopping).await;
                        },
                    )
                    .await;
                    if let Some(mut worker) = capture_worker {
                        let wait = std::time::Duration::from_secs(3);
                        if tokio::time::timeout(wait, &mut worker).await.is_err() {
                            worker.abort();
                        }
                    }
                    result.map_err(|error| {
                        step_failure(FailureClass::GatewayRuntimeFailed, "gateway_run", error)
                    })
                })
                .catch_unwind()
                .await;
            let failed = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(failed)) => Some(failed),
                Err(_) => Some(step_failure(
                    FailureClass::GatewayTaskPanicked,
                    "gateway_panic",
                    sqlx::Error::InvalidArgument("gateway task panicked".into()),
                )),
            };
            match failed {
                None => Ok(()),
                Some(failed) => {
                    let linger = shutdown::failure_linger(failed.class);
                    publish_gateway_failure(&state, &failure_slot, &failed, linger_stop, linger)
                        .await;
                    Err(failed.error)
                }
            }
        };
        Some(tokio::spawn(task.instrument(gateway_span)))
    } else {
        *gateway.write().await = GatewayState::Unconfigured;
        if let Err(missing) = gateway_prerequisites(&config) {
            info!(
                msg = "gateway_parked",
                missing,
                status = ?ComponentStatus::Down,
                "gateway prerequisites missing; gateway parked, /readyz reports down"
            );
        }
        None
    };

    let http = serve(
        &config,
        listener,
        state,
        shutdown.clone(),
        self_roles,
        automod_slot,
        receiver,
        eventsub_receiver,
        member,
        voice_cache,
        membership,
    );
    let result = match gateway_task {
        Some(task) => supervise_gateway(task, http, gateway, shutdown).await,
        None => http.await,
    };
    activity_drained.send_replace(true);
    latch_observer.abort();
    let elapsed = lock_latch_mark(&latch_mark)
        .map(|latched_at| latched_at.elapsed())
        .unwrap_or_default();
    eventsub_reconcile::join(reconcile_task, reconcile_join_budget(elapsed)).await;
    let supervisors = lock_worker_supervisors(&worker_supervisors)
        .drain(..)
        .collect::<Vec<_>>();
    join_worker_supervisors(supervisors, &latch_mark).await;
    join_worker_supervisors(
        flush_task
            .into_iter()
            .map(|task| ("game_activity_flush", task))
            .collect(),
        &latch_mark,
    )
    .await;
    join_worker_supervisors(
        capture_task
            .into_iter()
            .map(|task| ("event_capture", task))
            .collect(),
        &latch_mark,
    )
    .await;
    join_worker_supervisors(
        sizing_task
            .into_iter()
            .map(|task| ("event_store_sizing", task))
            .collect(),
        &latch_mark,
    )
    .await;
    if result.is_err() {
        tracing::error!(
            msg = "shutdown_failed",
            startup_phase = "service_supervisor",
            error_class = "container_service_failed",
            "container service failed"
        );
        std::process::exit(1);
    }
}

/// Ordered RSVP surface over the command runtime's governed REST executor:
/// one shared executor (one token key, one pacing lane) serves both the
/// detached command dispatch and the ordered interaction completion. Returns
/// `None` — gateway and funnel still boot — when command-gate parsing fails,
/// so bad env parks only this surface. Mirrors
/// [`command_runtime::CommandRuntime::from_env`]: no permissive defaults,
/// no loopback broadening, no live probe.
fn build_interaction_runtime(
    pool: &sqlx::Pool<sqlx::Postgres>,
    guild_id: u64,
    onboarding: &two_bot_core::OnboardingGates,
    executor: two_bot_discord::ActionExecutor,
    activation: &activation::BootActivation,
) -> Option<Arc<two_bot_discord::interactions::InteractionRuntime>> {
    let features = match two_bot_core::FeatureGates::from_env() {
        Ok(features) => features,
        Err(err) => {
            tracing::warn!(reason = %err, "feature gates invalid; ordered interaction surface parked");
            return None;
        }
    };
    let moderation = if activation.permitted(two_bot_core::activation::LiveCapability::Moderation) {
        match two_bot_core::ModerationGates::from_env() {
            Ok(moderation) => moderation,
            Err(err) => {
                tracing::warn!(reason = %err, "moderation gates invalid; ordered interaction surface parked");
                return None;
            }
        }
    } else {
        two_bot_core::ModerationGates {
            enabled: false,
            owen_user_id: String::new(),
            protected_role_ids: Default::default(),
        }
    };
    let gates = two_bot_core::RouterGates::from_slices(
        Some(guild_id),
        &features,
        &moderation,
        two_bot_core::SurfaceFlags {
            session_picker: onboarding.mode == two_bot_core::OnboardingMode::Session,
            tickets: ticket_runtime::TicketConfig::from_env(guild_id).is_some(),
            scorecard: std::env::var("TWO_COMMUNITY_SCORECARD").is_ok_and(|v| v == "1"),
            ..Default::default()
        },
    );
    let router = two_bot_core::InteractionRouter::new(activation.constrain_router(gates));
    Some(Arc::new(
        two_bot_discord::interactions::InteractionRuntime::with_router(
            router,
            pool.clone(),
            executor.with_rsvp_webhook(game_night::start(pool, guild_id)),
            0,
            two_bot_core::ClassifierConfig::from_env(),
        )
        .with_classifier_provider(Arc::new(community_classifier::LiveClassifier)),
    ))
}

/// The general receiver remains staging-only. Web Jobs pins its own guild.
fn internal_receiver_prerequisites<'a>(
    config: &'a Config,
    web_jobs_guild: Option<&str>,
) -> Result<&'a str, &'static str> {
    let (token, _, guild) = gateway_prerequisites(config)?;
    if guild.to_string()
        != web_jobs_guild.unwrap_or(two_bot_core::backup::guild_config::TWO_STAGING_GUILD_ID)
    {
        return Err("internal-action receiver requires its configured deployment guild");
    }
    Ok(token)
}

/// Publish why the gateway task stopped, then keep serving `/readyz` for
/// `linger` before the task returns (and the supervisor drains and exits). The
/// Worker's 60 s keepalive and the rollout gate's 5 s poll can only report the
/// failure while the listener is still up. A shutdown request ends the linger
/// at once, so SIGTERM never waits on it. The log line carries the failing
/// step, the sanitized reason and the SQLSTATE alongside the fixed class, and
/// `/readyz` serves the same step plus the SQLSTATE code — the class alone
/// could not explain the prod crash loop; the raw SQLx error is never
/// formatted, since it can carry a connection URL.
async fn publish_gateway_failure(
    state: &RwLock<GatewayState>,
    slot: &FailureSlot,
    failed: &gateway_failure::StepFailure,
    stopping: tokio::sync::watch::Receiver<bool>,
    linger: std::time::Duration,
) {
    let class = failed.class;
    let reason = db_log::failure_reason(&failed.error);
    let code = db_log::error_code(&failed.error);
    tracing::error!(
        msg = "gateway_failed",
        startup_phase = gateway_failure::FailurePhase::DurableGateway.as_str(),
        error_class = class.as_str(),
        failed_step = failed.step,
        reason = %reason,
        error_code = code.as_deref().unwrap_or("none"),
        "durable gateway failed; checkpoint unchanged, readiness unavailable"
    );
    slot.record(GatewayFailure::durable_gateway(
        class,
        failed.step,
        code.as_deref().unwrap_or("none"),
    ));
    {
        let mut state = state.write().await;
        if *state != GatewayState::Draining {
            *state = GatewayState::Armed;
        }
    }
    tokio::select! {
        biased;
        _ = server::shutdown_requested(stopping) => {}
        _ = tokio::time::sleep(linger) => {}
    }
}

/// `--help` covers the gateway server and both operator CLI surfaces.
async fn print_backup_help_and_exit() -> ! {
    commands_cli::print_all_usage();
    eprintln!("{}", steam_jobs::USAGE);
    backup_cli::print_server_usage();
    let code = backup_cli::dispatch(&["--help".to_owned()]).await;
    std::process::exit(code);
}

fn row_staging_url(config: &Config) -> Option<&str> {
    if config.discord_token.is_some() || config.guild_id.is_some() {
        return None;
    }
    let url = config.database_url.as_ref()?.expose();
    let target = two_bot_core::database_url::inspect_target(url).ok()?;
    matches!(
        target.database.as_deref(),
        Some("ts-two-bot-next-s1-db" | "ts-two-bot-next-s2-db" | "ts-two-bot-next-s3-db")
    )
    .then_some(url.as_str())
}

async fn migrate_row_staging(store: &two_bot_store::Store) -> Result<(), sqlx::Error> {
    two_bot_cutover::db::migrate_pool(store.pool()).await?;
    store.migrate().await?;
    store.apply_web_contract().await
}

#[tokio::test]
async fn row_staging_migrates_a_disposable_database() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var_os("GITHUB_ACTIONS").is_none(),
            "CI must supply TWO_TEST_DATABASE_URL for the row schema fixture"
        );
        eprintln!("SKIP: TWO_TEST_DATABASE_URL is unset");
        return;
    };
    let fixture =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
            .await
            .expect("disposable database");
    let store = two_bot_store::Store::from_pool(fixture.pool().clone());
    migrate_row_staging(&store).await.expect("apply row schema");
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(store.pool())
        .await
        .expect("fresh member table");
    assert_eq!(members, 0);
    drop(store);
    fixture.close().await.expect("drop the disposable database");
}

#[test]
fn row_staging_refuses_shared_databases_and_discord_credentials() {
    let url = "postgres://fixture@localhost/ts-two-bot-next-s1-db?sslmode=verify-full";
    let mut config = Config {
        discord_token: None,
        database_url: Some(two_bot_core::Secret::new(url.to_owned())),
        listen_addr: "127.0.0.1:8080".to_owned(),
        guild_id: None,
    };
    assert_eq!(row_staging_url(&config), Some(url));
    config.discord_token = Some(two_bot_core::Secret::new("synthetic".to_owned()));
    assert_eq!(row_staging_url(&config), None);
    config.discord_token = None;
    config.guild_id = Some(1);
    assert_eq!(row_staging_url(&config), None);
    config.guild_id = None;
    config.database_url = Some(two_bot_core::Secret::new(
        url.replace("ts-two-bot-next-s1-db", "two_bot"),
    ));
    assert_eq!(row_staging_url(&config), None);
}

/// Validate before spawning: missing bindings park the gateway, whereas a
/// configured task's failures remain fatal. Errors contain binding names only.
fn gateway_prerequisites(config: &Config) -> Result<(&str, &str, u64), &'static str> {
    let token = config
        .discord_token
        .as_ref()
        .map(|secret| secret.expose().as_str())
        .filter(|token| !token.is_empty())
        .ok_or("DISCORD_TOKEN")?;
    let url = config
        .database_url
        .as_ref()
        .map(|secret| secret.expose().as_str())
        .filter(|url| !url.is_empty())
        .ok_or("DATABASE_URL")?;
    let guild_id = config.guild_id.filter(|id| *id != 0).ok_or("GUILD_ID")?;
    Ok((token, url, guild_id))
}

/// Reconcile join budget sharing the service shutdown deadline.
///
/// The reconcile task drains concurrently with the gateway/HTTP drain, so by
/// the time the supervisor returns it has already had `elapsed_since_latch`
/// to stop. Waiting another full [`eventsub_reconcile::SHUTDOWN_DRAIN`] would
/// stack a second drain after [`shutdown::deadline`] (up to ~70 s total).
/// Instead wait at most what is left of the deadline, capped by
/// `SHUTDOWN_DRAIN`. No floor: a zero budget still reaps an already-finished
/// task immediately, and only a still-running task is aborted — the correct
/// drain-exceeded outcome after it already had the full deadline concurrently.
/// This keeps the fatal restart path fast instead of delaying `exit(1)`.
fn reconcile_join_budget(elapsed_since_latch: Duration) -> Duration {
    shutdown::deadline()
        .saturating_sub(elapsed_since_latch)
        .min(eventsub_reconcile::SHUTDOWN_DRAIN)
}

fn lock_latch_mark(
    latch_mark: &std::sync::Mutex<Option<Instant>>,
) -> std::sync::MutexGuard<'_, Option<Instant>> {
    #[expect(
        clippy::expect_used,
        reason = "shutdown latch mark critical sections perform only Option<Instant> reads and writes"
    )]
    latch_mark.lock().expect("latch mark")
}

fn lock_worker_supervisors<'a>(
    supervisors: &'a std::sync::Mutex<Vec<(&'static str, tokio::task::JoinHandle<()>)>>,
) -> std::sync::MutexGuard<'a, Vec<(&'static str, tokio::task::JoinHandle<()>)>> {
    #[expect(
        clippy::expect_used,
        reason = "worker supervisor list critical sections perform only Vec push, extend and drain"
    )]
    supervisors.lock().expect("worker supervisors")
}

/// Join-or-abort retained worker-supervisor handles within what is left of
/// the service shutdown deadline, after [`eventsub_reconcile::join`]. The
/// elapsed time is re-read before each supervisor so the joins share one
/// remaining budget instead of stacking a fresh drain per worker. A zero
/// budget still reaps an already-finished supervisor and only aborts one
/// that outlived the deadline it already had concurrently.
async fn join_worker_supervisors(
    supervisors: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    latch_mark: &std::sync::Mutex<Option<Instant>>,
) {
    for (task_name, mut supervisor) in supervisors {
        let elapsed = lock_latch_mark(latch_mark)
            .map(|latched_at| latched_at.elapsed())
            .unwrap_or_default();
        let budget = shutdown::deadline().saturating_sub(elapsed);
        match tokio::time::timeout(budget, &mut supervisor).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(
                    task = task_name,
                    panicked = error.is_panic(),
                    "worker supervisor ended abnormally during shutdown join"
                );
            }
            Err(_) => {
                tracing::error!(
                    event = "worker_supervisor",
                    error_class = "worker_shutdown_join_exceeded",
                    task = task_name,
                    elapsed_ms = elapsed.as_millis() as u64,
                    budget_ms = budget.as_millis() as u64,
                    "worker supervisor did not finish within the remaining shutdown deadline; aborting it, so its worker drain is cut short"
                );
                supervisor.abort();
                let _ = supervisor.await;
            }
        }
    }
}

/// A configured gateway is essential: never leave a health-only zombie after
/// initialization/dispatch failure, stream termination, or a task panic. Exit
/// nonzero so the Container supervisor can restart from the committed checkpoint.
/// Source: <https://docs.rs/tokio/1/tokio/macro.select.html#cancellation-safety>
async fn supervise_gateway(
    task: tokio::task::JoinHandle<Result<(), sqlx::Error>>,
    http: impl std::future::Future<Output = std::io::Result<()>>,
    state: Arc<RwLock<GatewayState>>,
    shutdown: tokio::sync::watch::Sender<bool>,
) -> std::io::Result<()> {
    supervise_gateway_bounded(task, http, state, shutdown, shutdown::deadline()).await
}

async fn supervise_gateway_bounded(
    mut task: tokio::task::JoinHandle<Result<(), sqlx::Error>>,
    http: impl std::future::Future<Output = std::io::Result<()>>,
    state: Arc<RwLock<GatewayState>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    shutdown_max: std::time::Duration,
) -> std::io::Result<()> {
    let stopping = shutdown.subscribe();
    futures_util::pin_mut!(http);
    let (http_result, gateway_stopped) = tokio::select! {
        biased;
        _ = server::shutdown_requested(stopping) => (None, false),
        _ = &mut task => (None, true),
        result = &mut http => (Some(result), false),
    };
    *state.write().await = GatewayState::Draining;
    shutdown.send_replace(true);
    tokio::time::timeout(shutdown_max, async {
        let drain_http = async {
            match http_result {
                Some(result) => result,
                None => http.await,
            }
        };
        if gateway_stopped {
            // The handle was already consumed by select; do not poll it twice.
            let _ = drain_http.await;
            return Err(std::io::Error::other(
                "gateway task stopped; container restart required",
            ));
        }
        let (gateway_result, http_result) = tokio::join!(&mut task, drain_http);
        match gateway_result {
            Ok(Ok(())) => http_result,
            _ => Err(std::io::Error::other(
                "gateway drain failed; restart required",
            )),
        }
    })
    .await
    .unwrap_or_else(|_| {
        tracing::error!(
            deadline_ms = shutdown_max.as_millis() as u64,
            "shutdown_deadline_exceeded: abandoning in-flight work"
        );
        Err(std::io::Error::other("service shutdown deadline exceeded"))
    })
}

/// Probe /health over plain HTTP using only tokio (no client dependency).
/// Returns the process exit code: 0 when the local server answers 200.
async fn healthcheck() -> i32 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let addr = std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_owned());
    let addr = addr.replacen("0.0.0.0", "127.0.0.1", 1);
    let mut stream = match tokio::net::TcpStream::connect(&addr).await {
        Ok(stream) => stream,
        Err(_) => return 1,
    };
    let request = b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n";
    if stream.write_all(request).await.is_err() {
        return 1;
    }
    let mut response = Vec::with_capacity(128);
    if stream.read_to_end(&mut response).await.is_err() {
        return 1;
    }
    if response.starts_with(b"HTTP/1.0 200") || response.starts_with(b"HTTP/1.1 200") {
        0
    } else {
        1
    }
}

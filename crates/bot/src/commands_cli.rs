//! Dry-run-first operator registry workflow, shared with opt-in boot publication.

// Operator CLI intentionally emits diff/publish reports and help to stdout.
#![allow(clippy::print_stdout)]

mod onboarding_entry;
mod report;

use std::collections::{HashMap, HashSet};

use report::{Report, REGISTRY_OWNER_ACTION, REQUEST_ACTION};
use std::sync::Arc;

use two_bot_core::commands::CommandDefinition;
use two_bot_core::feature_commands::FeatureGates;
use two_bot_core::moderation::ModerationGates;
use two_bot_core::router::{InteractionRouter, RouterGates, SurfaceFlags};
use two_bot_core::send_admission::{is_loopback_http, PgSendAdmission};
use two_bot_core::voice_assistant::AssistantConfig;
use two_bot_core::voice_rooms::VoiceGates;
use two_bot_discord::executor::DiscordError;
use two_bot_discord::{publish_commands, ActionExecutor};

pub const USAGE: &str = "\
  two-bot commands diff [--json] [--guild-id ID] [--application-id ID] [--allow-live-guild]
  two-bot commands publish [--apply] [--json] [--guild-id ID] [--application-id ID] [--allow-live-guild]
      Fetch and compare the guild command list against the compiled, feature-gated
      builtins. Both commands are read-only unless publish receives --apply.
      Env: DISCORD_TOKEN, GUILD_ID, DISCORD_APPLICATION_ID; feature gates as on boot
      (TWO_VOICE=1 adds the voice set; /templateassistant stays unpublished until its slice lands).
      Live Discord targets additionally require TWO_DATABASE_URL (or DATABASE_URL
      when unset), the shared send-admission Postgres. No database is opened for
      loopback DISCORD_API_BASE fixtures, and no gateway is started.
      See docs/command-publish.md before applying a cutover.
  two-bot commands onboarding-entry CHANNEL_ID --apply [--allow-live-guild]
";

/// Top-level `--help` surface: the registry usage plus the sibling CLI
/// usages the entrypoint used to print inline. Lives here (not in
/// `main.rs`) so the workspace `print_stdout` deny only touches CLI modules.
pub fn print_all_usage() {
    print!("{USAGE}");
    println!("{}", crate::preflight::USAGE);
    print!("{}", crate::erasure_cli::USAGE);
    print!("{}", crate::moderation_cli::USAGE);
}

#[derive(Debug, PartialEq, Eq)]
struct Options {
    application: u64,
    guild: u64,
    apply: bool,
}

fn snowflake(raw: Option<&str>, name: &str) -> Result<u64, String> {
    raw.and_then(|s| s.parse::<u64>().ok())
        .filter(|id| *id != 0)
        .ok_or_else(|| format!("{name} must be a nonzero Discord snowflake"))
}

fn guard_guild(guild: u64, allow_live: bool) -> Result<(), String> {
    if guild.to_string() == two_bot_cutover::LIVE_GUILD_ID && !allow_live {
        return Err(
            "Refusing live guild. Use --allow-live-guild only for an approved rollout.".into(),
        );
    }
    Ok(())
}

fn parse(args: &[String], vars: &HashMap<String, String>) -> Result<Options, String> {
    let Some(verb) = args.first().map(String::as_str) else {
        return Err(USAGE.into());
    };
    if !matches!(verb, "diff" | "publish") {
        return Err(USAGE.into());
    }
    let mut guild = vars.get("GUILD_ID").cloned();
    let mut application = vars.get("DISCORD_APPLICATION_ID").cloned();
    let mut apply = false;
    let mut allow_live = false;
    let mut seen = HashSet::new();
    let mut i = 1;
    while i < args.len() {
        if !seen.insert(args[i].as_str()) {
            return Err("duplicate commands option".into());
        }
        match args[i].as_str() {
            "--json" => {}
            "--apply" if verb == "publish" => apply = true,
            "--allow-live-guild" => allow_live = true,
            "--guild-id" | "--application-id" => {
                let key = &args[i];
                i += 1;
                let value = args
                    .get(i)
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| format!("missing value for {key}"))?;
                if key == "--guild-id" {
                    guild = Some(value.clone());
                } else {
                    application = Some(value.clone());
                }
            }
            _ => return Err(format!("unknown commands option\n{USAGE}")),
        }
        i += 1;
    }
    let guild = snowflake(guild.as_deref(), "GUILD_ID/--guild-id")?;
    // This fence precedes token validation, executor construction and any I/O.
    guard_guild(guild, allow_live)?;
    Ok(Options {
        guild,
        application: snowflake(
            application.as_deref(),
            "DISCORD_APPLICATION_ID/--application-id",
        )?,
        apply,
    })
}

fn desired_definitions(
    guild: u64,
    vars: &HashMap<String, String>,
) -> Result<Vec<CommandDefinition>, String> {
    let features = FeatureGates::from_map(vars).map_err(|e| e.to_string())?;
    let moderation = ModerationGates::from_map(vars).map_err(|e| e.to_string())?;
    let surfaces = SurfaceFlags {
        scorecard: vars
            .get("TWO_COMMUNITY_SCORECARD")
            .is_some_and(|v| v == "1"),
        voice: VoiceGates::from_map(vars).enabled,
        voice_assistant: AssistantConfig::from_map(vars).is_some(),
        ..SurfaceFlags::default()
    };
    InteractionRouter::new(RouterGates::from_slices(
        Some(guild),
        &features,
        &moderation,
        surfaces,
    ))
    .publish_set(&[])
    .map_err(|e| e.to_string())
}

/// Two-stage admission mirror of `preflight::admission_transport`: live (non-
/// loopback) targets build `PgSendAdmission` from TWO_DATABASE_URL and route
/// the executor through it; the explicit loopback fixture stays offline and
/// credential-free, and a present-but-failing authority never falls back.
/// Async because building admission opens the Postgres pool.
async fn executor(token: &str, vars: &HashMap<String, String>) -> Result<ActionExecutor, String> {
    if token.is_empty() {
        return Err("DISCORD_TOKEN is required".into());
    }
    // Proxy is the existing executor seam; no credentials are accepted as flags.
    let proxy = vars.get("DISCORD_API_BASE").cloned();
    if proxy.as_deref().is_some_and(is_loopback_http) {
        return ActionExecutor::with_proxy(token.to_owned(), proxy);
    }
    // Primary TWO_DATABASE_URL first; DATABASE_URL (the Container runtime's own
    // name for the same authority) as fallback; a set-but-empty primary is a
    // configuration error, never permission to try another credential.
    let url = match vars.get("TWO_DATABASE_URL") {
        Some(url) if !url.trim().is_empty() => url.clone(),
        Some(_) => {
            return Err("TWO_DATABASE_URL is set but empty".to_owned());
        }
        None => vars
            .get("DATABASE_URL")
            .filter(|url| !url.trim().is_empty())
            .cloned()
            .ok_or_else(|| "set TWO_DATABASE_URL before live command checks".to_owned())?,
    };
    // Threat-model F6: the shared website-jobs fence (validate + TLS
    // enforce/apply + timeouts). Refusals read as the same redacted error.
    // Lazy: no socket opens here; later wires fail closed.
    let tls = crate::website_jobs::admission_tls_policy_from_env()
        .map_err(|_| "cannot configure send-admission Postgres".to_owned())?;
    let pool = crate::website_jobs::admission_pool_with_tls(&url, tls)
        .map_err(|_| "cannot configure send-admission Postgres".to_owned())?;
    let admission = PgSendAdmission::new(pool, token)
        .map_err(|_| "cannot configure send-admission Postgres".to_owned())?;
    ActionExecutor::with_admission(token.to_owned(), proxy, Arc::new(admission))
}

fn configuration_failure(json: bool, error: &str) -> i32 {
    if json {
        println!("{}", serde_json::json!(Report::failure(
            "configuration_error",
            "Check command usage, guild acknowledgement, feature gates and secret bindings; no registry request was sent.",
        )));
    } else {
        eprintln!("{error}");
    }
    2
}

fn render_removals(report: &Report) {
    for removal in &report.removals {
        println!(
            "removal {}: {}/{} (id={})",
            removal.removal_class,
            removal.kind,
            removal.name,
            removal.id.as_deref().unwrap_or("unknown")
        );
    }
    if report.removals_truncated {
        println!("Removal report truncated; classification covered all removals.");
    }
}

pub async fn dispatch(args: &[String]) -> i32 {
    let json = args.iter().any(|arg| arg == "--json");
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        if json {
            return configuration_failure(true, "--help cannot be combined with --json");
        }
        print!("{USAGE}");
        return 0;
    }
    let vars: HashMap<String, String> = std::env::vars().collect();
    if args.first().is_some_and(|verb| verb == "onboarding-entry") {
        return match onboarding_entry::dispatch(&args[1..], &vars).await {
            Ok(()) => 0,
            Err(error) => configuration_failure(false, &error),
        };
    }
    let options = match parse(args, &vars) {
        Ok(options) => options,
        Err(error) => return configuration_failure(json, &error),
    };
    let defs = match desired_definitions(options.guild, &vars) {
        Ok(defs) => defs,
        Err(error) => return configuration_failure(json, &error),
    };
    let executor = match executor(vars.get("DISCORD_TOKEN").map_or("", String::as_str), &vars).await
    {
        Ok(executor) => executor,
        Err(error) => {
            return configuration_failure(
                json,
                &format!("cannot configure command REST client: {error}"),
            )
        }
    };
    let mut report = Report::failure("registry_request_failed", REQUEST_ACTION);
    let result = executor
        .sync_guild_commands_checked(
            options.application,
            options.guild,
            &publish_commands(&defs),
            options.apply,
            |current, diff| {
                report = Report::snapshot(current, diff);
                if options.apply
                    && diff.current_hash != diff.compiled_hash
                    && report.has_unrecognized_removals
                {
                    report.reject("unrecognized_command_removal", REGISTRY_OWNER_ACTION);
                    return Err(DiscordError::Rejected(
                        "unrecognized command removal".into(),
                    ));
                }
                Ok(())
            },
        )
        .await;
    match result {
        Ok((diff, applied)) => {
            report.applied = applied;
            if json {
                println!("{}", serde_json::json!(report));
            } else {
                print!("{}", report::human_diff(&diff));
                render_removals(&report);
                if applied {
                    println!("Published full guild registry.");
                } else if options.apply {
                    println!("Skipped PUT: registry hash matches.");
                } else {
                    println!(
                        "Dry run: no commands written. Use commands publish --apply to overwrite."
                    );
                }
                if report.has_unrecognized_removals {
                    println!("{REGISTRY_OWNER_ACTION}");
                }
            }
            0
        }
        Err(_) => {
            if report.ok {
                report.reject("registry_request_failed", REQUEST_ACTION);
            }
            if json {
                println!("{}", serde_json::json!(report));
            } else if report.has_unrecognized_removals {
                render_removals(&report);
                eprintln!(
                    "Refusing unrecognized command removal; no PUT sent. {REGISTRY_OWNER_ACTION}"
                );
            } else {
                eprintln!("command registry request failed; no successful publication claimed");
            }
            1
        }
    }
}

/// Render a boot-sync failure with its cause attached. The staging crash
/// loop of 2026-10-05 showed the bare line hides the decisive detail (a
/// send-admission storage failure looks identical to a Discord outage). The
/// `tracing::error!` call site keeps its exact message so the observability
/// catalog still matches; the cause rides in the `reason` field as a fixed
/// token ([`discord_class`](crate::db_log::discord_class)), never the
/// executor's error text.
fn boot_sync_error(source: &DiscordError) -> String {
    format!(
        "boot command registry synchronization failed: {}",
        crate::db_log::discord_class(source)
    )
}

/// Optional early sync outside canonical staging. Live opt-in is separate
/// from boot opt-in and checked before DB or REST I/O.
pub async fn publish_on_boot(token: &str, guild: u64) -> Result<(), String> {
    // Only the gateway knows the attached AutoMod scope and the saved commands.
    // An env-only replacement would delete them on restart, even before a
    // subsequent gateway publication could preserve or deliberately withdraw them.
    if two_bot_core::automod_runtime::STAGING_GUILD_ID.parse::<u64>() == Ok(guild) {
        return Ok(());
    }
    let vars: HashMap<String, String> = std::env::vars().collect();
    if vars
        .get("TWO_COMMANDS_PUBLISH_ON_BOOT")
        .is_none_or(|v| v != "1")
    {
        return Ok(());
    }
    guard_guild(
        guild,
        vars.get("TWO_COMMANDS_ALLOW_LIVE_GUILD")
            .is_some_and(|v| v == "1"),
    )?;
    if two_bot_cutover::LIVE_GUILD_ID.parse::<u64>() == Ok(guild)
        && crate::home_stats_command::capture_enabled(|name| vars.get(name).cloned())
    {
        return Ok(());
    }
    let application = snowflake(
        vars.get("DISCORD_APPLICATION_ID").map(String::as_str),
        "DISCORD_APPLICATION_ID",
    )?;
    let defs = desired_definitions(guild, &vars)?;
    let executor = executor(token, &vars)
        .await
        .map_err(|error| format!("cannot configure command REST client: {error}"))?;
    let (diff, applied) = executor
        .sync_guild_commands(application, guild, &publish_commands(&defs), true)
        .await
        .map_err(|error| boot_sync_error(&error))?;
    tracing::info!(hash = %diff.compiled_hash, applied, "boot command registry synchronized");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use two_bot_core::send_admission::AdmissionError;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_owned()).collect()
    }
    fn vars() -> HashMap<String, String> {
        HashMap::from([
            ("GUILD_ID".into(), "2222".into()),
            ("DISCORD_APPLICATION_ID".into(), "1111".into()),
        ])
    }

    #[test]
    fn dry_run_default_and_explicit_apply_only() {
        for verb in ["diff", "publish"] {
            assert!(!parse(&args(&[verb]), &vars()).unwrap().apply);
        }
        assert!(
            parse(&args(&["publish", "--apply"]), &vars())
                .unwrap()
                .apply
        );
        assert!(parse(&args(&["diff", "--apply"]), &vars()).is_err());
        assert!(parse(&args(&["publish", "--aply"]), &vars()).is_err());
        assert!(parse(&args(&["publish", "--guild-id"]), &vars()).is_err());
    }

    #[test]
    fn live_fence_applies_even_to_reads_and_leading_zero_ids() {
        for verb in ["diff", "publish"] {
            for id in [
                two_bot_cutover::LIVE_GUILD_ID.to_owned(),
                format!("0{}", two_bot_cutover::LIVE_GUILD_ID),
            ] {
                let opts = args(&[verb, "--guild-id", &id]);
                assert!(parse(&opts, &vars())
                    .unwrap_err()
                    .contains("Refusing live guild"));
                let mut allowed = opts;
                allowed.push("--allow-live-guild".into());
                assert!(parse(&allowed, &vars()).is_ok());
            }
        }
    }

    #[tokio::test]
    async fn live_target_without_database_fails_closed_before_io() {
        // No DISCORD_API_BASE and no DB vars: must refuse with the admission
        // requirement, never "shared durable Discord send admission required".
        let error = executor("synthetic-token", &vars()).await.unwrap_err();
        assert!(
            error.contains("TWO_DATABASE_URL"),
            "fail-closed admission requirement, got: {error}"
        );
    }

    #[tokio::test]
    async fn set_but_empty_primary_is_a_configuration_error() {
        let mut env = vars();
        env.insert("TWO_DATABASE_URL".into(), "   ".into());
        env.insert("DATABASE_URL".into(), "postgres://db/a".into());
        let error = executor("synthetic-token", &env).await.unwrap_err();
        assert!(
            error.contains("set but empty"),
            "empty primary never falls back, got: {error}"
        );
    }

    #[tokio::test]
    async fn invalid_database_url_fails_before_any_socket() {
        // Unparseable URL: connect_options rejects it with no I/O.
        let mut env = vars();
        env.insert("DATABASE_URL".into(), "bogus".into());
        let error = executor("synthetic-token", &env).await.unwrap_err();
        assert!(
            error.contains("cannot configure send-admission Postgres"),
            "fail-closed on bad URL, got: {error}"
        );
    }

    /// Threat-model F6: the shared admission fence (same helper as the website
    /// jobs) refuses plaintext, unverified and wrong-host URLs before any
    /// socket, with no URL part in the error. The executor wiring reads those
    /// refusals as the same redacted error. Remote plaintext is refused under
    /// either policy, so the wiring assertions hold regardless of the process
    /// `TWO_DATABASE_TLS` setting; happy paths use explicit `LocalOnly`.
    #[tokio::test]
    async fn send_admission_tls_fence_refuses_plaintext_and_wrong_hosts() {
        use two_bot_core::database_tls::TlsPolicy;
        for (url, policy, expected) in [
            (
                "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=disable",
                TlsPolicy::Required,
                "database sslmode does not require TLS",
            ),
            (
                "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db",
                TlsPolicy::Required,
                "database URL must set sslmode under the required TLS policy",
            ),
            (
                "postgres://fixture-user:fixture-db-password@fixture-host/fixture-db?sslmode=verify-full",
                TlsPolicy::Required,
                "local database host is refused under the required TLS policy",
            ),
            (
                "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=verify-full",
                TlsPolicy::LocalOnly,
                "remote database host is refused under the local-only TLS policy",
            ),
        ] {
            let error = crate::website_jobs::admission_pool_with_tls(url, policy).unwrap_err();
            assert_eq!(error, expected, "{url}");
            assert!(!error.contains("fixture"), "TLS refusal echoed the URL");
        }
        for url in [
            "postgres://fixture:fixture-password@127.0.0.1:1/fixture?sslmode=disable",
            "postgres://fixture:fixture-password@127.0.0.1:1/fixture",
        ] {
            let pool =
                crate::website_jobs::admission_pool_with_tls(url, TlsPolicy::LocalOnly).unwrap();
            assert_eq!(pool.size(), 0);
            pool.close().await;
        }
        // Executor wiring: refused before any socket, same redacted error.
        for url in [
            "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=disable",
            "postgres://fixture:fixture-password@127.0.0.1:1/fixture?api_key=fixture-admission-query-secret",
        ] {
            let mut env = vars();
            env.insert("DATABASE_URL".into(), url.into());
            let error = executor("synthetic-token", &env).await.unwrap_err();
            assert_eq!(error, "cannot configure send-admission Postgres", "{url}");
            assert!(!error.contains("fixture"), "wiring error echoed the URL");
        }
    }

    #[tokio::test]
    async fn loopback_fixture_needs_no_database_or_token_admission() {
        let mut env = vars();
        env.insert("DISCORD_API_BASE".into(), "http://127.0.0.1:9".into());
        // No TWO_DATABASE_URL/DATABASE_URL: the offline seam must still build.
        assert!(executor("synthetic-token", &env).await.is_ok());
        assert!(executor("", &env)
            .await
            .unwrap_err()
            .contains("DISCORD_TOKEN"));
    }

    #[test]
    fn boot_sync_failure_keeps_message_and_carries_cause() {
        let rendered = boot_sync_error(&DiscordError::Unavailable(
            AdmissionError::Storage.to_string(),
        ));
        assert!(
            rendered.starts_with("boot command registry synchronization failed"),
            "catalog message preserved, got: {rendered}"
        );
        assert!(
            rendered.ends_with(": admission_storage_unavailable"),
            "cause attached, got: {rendered}"
        );
    }

    #[test]
    fn boot_sync_failure_never_renders_transport_or_provider_text() {
        for (source, token) in [
            (
                DiscordError::Unavailable(
                    "error sending request for url (https://user:secret@example.invalid/)".into(),
                ),
                "unavailable",
            ),
            (
                DiscordError::Rejected("provider text with secret".into()),
                "rejected",
            ),
            (
                DiscordError::Unavailable(AdmissionError::Blocked.to_string()),
                "admission_blocked",
            ),
            (DiscordError::Timeout, "timeout"),
        ] {
            let rendered = boot_sync_error(&source);
            assert!(rendered.ends_with(&format!(": {token}")), "got: {rendered}");
            assert!(!rendered.contains("secret"), "leaked: {rendered}");
        }
    }

    #[test]
    fn desired_registry_reads_voice_and_assistant_gates_without_io() {
        for (voice, endpoint) in [
            ("0", "https://example.invalid/assistant"),
            ("1", ""),
            ("1", "file:///assistant"),
            ("1", "https://example.invalid/assistant"),
        ] {
            let mut env = vars();
            env.insert("TWO_VOICE".into(), voice.into());
            env.insert("TWO_ASSISTANT_ENDPOINT".into(), endpoint.into());
            env.insert(
                "TWO_ASSISTANT_API_KEY".into(),
                "fixture-assistant-credential".into(),
            );
            let definitions = desired_definitions(2222, &env).unwrap();
            let names: Vec<_> = definitions.iter().map(|def| def.name.as_str()).collect();
            for definition in two_bot_core::voice_rooms::voice_commands() {
                assert_eq!(names.contains(&definition.name.as_str()), voice == "1");
            }
            // Unpublished until the assistant slice lands with a handler: the
            // endpoint currently publishes nothing.
            assert!(
                !names.contains(&"templateassistant"),
                "voice={voice} endpoint={endpoint}"
            );
        }
    }

    #[test]
    fn desired_registry_uses_existing_feature_gates() {
        let mut env = vars();
        let default = desired_definitions(2222, &env).expect("desired registry assembles");
        assert_eq!(default.len(), 7);
        assert!(
            default.iter().any(|def| def.name == "reopen"),
            "reopen is core-always in the default registry"
        );
        assert!(
            default.iter().any(|def| def.name == "welcome-preview"),
            "welcome-preview is core-always in the default registry"
        );
        assert!(
            default.iter().any(|def| def.name == "game-mix"),
            "game-mix is core-always in the default registry"
        );
        env.insert("TWO_AUTOMATIONS".into(), "1".into());
        env.insert("TWO_ANNOUNCEMENTS".into(), "1".into());
        env.insert("TWO_COMMUNITY_SCORECARD".into(), "1".into());
        env.insert("TWO_MODERATION".into(), "1".into());
        env.insert("TWO_OWEN_USER_ID".into(), "123456789012345678".into());
        let all_on = desired_definitions(2222, &env).expect("desired registry assembles");
        assert_eq!(
            all_on.len(),
            // 47 all-gate builtins: 7 core + 1 scorecard + 14 automation
            // + 12 announcements + 9 moderation mutations + 4 private reads.
            47
        );
        assert!(
            all_on.iter().any(|def| def.name == "reopen"),
            "reopen survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "game-mix"),
            "game-mix survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "giveaway"),
            "giveaway survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "lfg-edit"),
            "lfg-edit survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "welcome-preview"),
            "welcome-preview survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "lfg-list"),
            "lfg-list survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "feed-inspect"),
            "feed-inspect survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "feed-pause"),
            "feed-pause survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "feed-resume"),
            "feed-resume survives the all-on registry"
        );
        assert!(
            all_on.iter().any(|def| def.name == "tempban-list"),
            "tempban-list survives the all-on registry"
        );
        env.insert("TWO_VOICE".into(), "1".into());
        let with_voice = desired_definitions(2222, &env).expect("desired registry assembles");
        // 47 all-gate builtins plus the 23 voice names (voice `kick`
        // loses first-wins to moderation `/kick`), `/myroom` included.
        assert_eq!(with_voice.len(), 70);
        assert!(
            with_voice.iter().any(|def| def.name == "tempban-list"),
            "tempban-list survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "reopen"),
            "reopen survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "game-mix"),
            "game-mix survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "giveaway"),
            "giveaway survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "lfg-edit"),
            "lfg-edit survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "welcome-preview"),
            "welcome-preview survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "lfg-list"),
            "lfg-list survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "feed-inspect"),
            "feed-inspect survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "feed-pause"),
            "feed-pause survives the voice registry"
        );
        assert!(
            with_voice.iter().any(|def| def.name == "feed-resume"),
            "feed-resume survives the voice registry"
        );
    }

    #[test]
    fn game_price_publication_requires_the_gateway_catalog() {
        let mut env = vars();
        env.insert("TWO_GAME_PRICE".into(), "1".into());
        env.insert("GAME_DATA_API_KEY".into(), "fixture-key".into());
        assert!(desired_definitions(2222, &env)
            .expect("registry")
            .iter()
            .all(|def| def.name != two_bot_core::commands::GAME_PRICE_COMMAND));
    }

    #[test]
    fn desired_registry_gates_lfg_edit_only_on_announcements() {
        for (announcements, other_features, expected_count) in
            [("0", "0", 0), ("0", "1", 0), ("1", "0", 1), ("1", "1", 1)]
        {
            let mut env = vars();
            env.insert("TWO_ANNOUNCEMENTS".into(), announcements.into());
            for gate in [
                "TWO_AUTOMATIONS",
                "TWO_COMMUNITY_SCORECARD",
                "TWO_MODERATION",
            ] {
                env.insert(gate.into(), other_features.into());
            }
            env.insert("TWO_OWEN_USER_ID".into(), "123456789012345678".into());
            let definitions = desired_definitions(2222, &env).expect("desired registry assembles");
            assert_eq!(
                definitions
                    .iter()
                    .filter(|definition| definition.name == "lfg-edit")
                    .count(),
                expected_count,
                "announcements={announcements} other_features={other_features}"
            );
        }
    }

    #[test]
    fn desired_registry_gates_inspection_and_giveaway_only_on_automations() {
        for other_features in ["0", "1"] {
            for voice in ["0", "1"] {
                for automations in [None, Some("0"), Some("1")] {
                    let mut env = vars();
                    for flag in [
                        "TWO_ANNOUNCEMENTS",
                        "TWO_COMMUNITY_SCORECARD",
                        "TWO_MODERATION",
                    ] {
                        env.insert(flag.into(), other_features.into());
                    }
                    env.insert("TWO_OWEN_USER_ID".into(), "123456789012345678".into());
                    env.insert("TWO_VOICE".into(), voice.into());
                    if let Some(value) = automations {
                        env.insert("TWO_AUTOMATIONS".into(), value.into());
                    }
                    let definitions =
                        desired_definitions(2222, &env).expect("desired registry assembles");
                    for name in ["command-inspect", "command-edit", "giveaway"] {
                        assert_eq!(
                            definitions.iter().filter(|def| def.name == name).count(),
                            usize::from(automations == Some("1")),
                            "/{name}: automations={automations:?}, voice={voice}, other_features={other_features}"
                        );
                    }
                    assert_eq!(
                        definitions.iter().filter(|def| def.name == "reopen").count(),
                        1,
                        "/reopen always published: automations={automations:?}, voice={voice}, other_features={other_features}"
                    );
                }
            }
        }
    }
}

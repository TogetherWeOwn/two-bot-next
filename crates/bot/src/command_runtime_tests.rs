//! Acceptance tests for the shared command runtime (TOG-11020; the sticky
//! slice's tests arrived with TOG-10309).
//!
//! Two layers, mirroring `gateway_tests.rs` + `interaction_routing.rs`:
//!
//! 1. In-memory units (always run): option extraction, reply shape, actor
//!    resolution, gate short-circuits, router-refusal answers, the detached
//!    `dispatch` path, and READY registry publication — all through a compact
//!    mock REST double.
//! 2. agent-testdb acceptance: burst coalescing to one re-post,
//!    previous-sticky retirement, `/sticky-remove` clearing state + message,
//!    claim collision, debounce hold, REST-failure cleanup, the feed slice's
//!    CRUD + `announcements_audit_log` journeys, and the schedule slice's
//!    CRUD + `automation_audit_log` journeys. These run in CI via
//!    `TWO_GATEWAY_TEST_DATABASE_URL` (same approved service as the gateway
//!    suite — never the runtime DATABASE_URL).

#![cfg(test)]

#[path = "event_tools_reschedule_tests.rs"]
mod event_tools_reschedule_tests;
#[path = "feed_read_strict_decode_acceptance_tests.rs"]
mod feed_read_strict_decode_acceptance_tests;
#[path = "feed_sticky_strict_decode_acceptance_tests.rs"]
mod feed_sticky_strict_decode_acceptance_tests;
#[path = "reopen_dispatch_review_acceptance_tests.rs"]
mod reopen_dispatch_review_acceptance_tests;

#[path = "leveling_ack_ordering_acceptance_tests.rs"]
mod leveling_ack_ordering_acceptance_tests;
#[path = "leveling_ack_visibility_acceptance_tests.rs"]
mod leveling_ack_visibility_acceptance_tests;
#[path = "live_feed_command_consumer_acceptance_tests.rs"]
mod live_feed_command_consumer_acceptance_tests;
#[path = "live_self_role_consumer_acceptance_tests.rs"]
mod live_self_role_consumer_acceptance_tests;

#[path = "lfg_deleted_message_tests.rs"]
mod lfg_deleted_message_tests;
#[path = "member_authority_cause_acceptance.rs"]
mod member_authority_cause_acceptance;
#[path = "member_dispatch_authority_acceptance.rs"]
mod member_dispatch_authority_acceptance;
#[path = "member_strict_decode_acceptance.rs"]
mod member_strict_decode_acceptance;
#[path = "moderation_recent_acceptance.rs"]
mod moderation_recent_acceptance;
#[path = "sticky_change_tests.rs"]
mod sticky_change_tests;
#[path = "sticky_claim_tests.rs"]
mod sticky_claim_tests;
#[path = "sticky_cleanup_tests.rs"]
mod sticky_cleanup_tests;
#[path = "sticky_lane_tests.rs"]
mod sticky_lane_tests;
#[path = "sticky_lock_tests.rs"]
mod sticky_lock_tests;
#[path = "sticky_rate_limit_tests.rs"]
mod sticky_rate_limit_tests;
#[path = "sticky_restart_tests.rs"]
mod sticky_restart_tests;
#[path = "sticky_save_tests.rs"]
mod sticky_save_tests;
#[path = "sticky_stop_tests.rs"]
mod sticky_stop_tests;
#[path = "sticky_text_change_tests.rs"]
mod sticky_text_change_tests;
#[path = "sticky_uncertain_acceptance_tests.rs"]
mod sticky_uncertain_acceptance_tests;
#[path = "sticky_under_answer_tests.rs"]
mod sticky_under_answer_tests;
#[path = "sticky_under_message_tests.rs"]
mod sticky_under_message_tests;
#[path = "sticky_unsaved_preview_acceptance_tests.rs"]
mod sticky_unsaved_preview_acceptance_tests;
#[path = "tempban_inventory_acceptance_tests.rs"]
mod tempban_inventory_acceptance_tests;
#[path = "text_command_burst_tests.rs"]
mod text_command_burst_tests;

#[path = "custom_command_list_pages_acceptance.rs"]
mod custom_command_list_pages_acceptance;
#[path = "help_delivery_lane_tests.rs"]
mod help_delivery_lane_tests;
#[path = "help_detail_acceptance.rs"]
mod help_detail_acceptance;
#[path = "help_focus_acceptance.rs"]
mod help_focus_acceptance;

#[path = "game_mix_acceptance_tests.rs"]
mod game_mix_acceptance_tests;
#[path = "game_mix_browse_acceptance_tests.rs"]
mod game_mix_browse_acceptance_tests;
#[path = "game_mix_content_acceptance_tests.rs"]
mod game_mix_content_acceptance_tests;

#[path = "game_mix_store_error_log_tests.rs"]
mod game_mix_store_error_log_tests;
#[path = "giveaway_admission_edge_acceptance_tests.rs"]
mod giveaway_admission_edge_acceptance_tests;
#[path = "giveaway_create_entry_acceptance_tests.rs"]
mod giveaway_create_entry_acceptance_tests;
#[path = "giveaway_list_facts_acceptance_tests.rs"]
mod giveaway_list_facts_acceptance_tests;
#[path = "giveaway_slow_read_tests.rs"]
mod giveaway_slow_read_tests;
#[path = "home_stats_acceptance_tests.rs"]
mod home_stats_acceptance_tests;
#[path = "mod_preflight_acceptance.rs"]
mod mod_preflight_acceptance;
#[path = "privacy_action_scope_acceptance_tests.rs"]
mod privacy_action_scope_acceptance_tests;
#[path = "privacy_opt_out_question_tests.rs"]
mod privacy_opt_out_question_tests;
#[path = "schedule_absolute_acceptance_tests.rs"]
mod schedule_absolute_acceptance;
#[path = "schedule_absolute_correction_tests.rs"]
mod schedule_absolute_correction_tests;
#[path = "schedule_delivery_truth_acceptance_tests.rs"]
mod schedule_delivery_truth_acceptance_tests;
#[path = "schedule_preview_dispatch_acceptance.rs"]
mod schedule_preview_dispatch_acceptance;
#[path = "schedule_refused_run_tests.rs"]
mod schedule_refused_run_tests;
#[path = "schedule_strict_decode_acceptance_tests.rs"]
mod schedule_strict_decode_acceptance_tests;

use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use twilight_model::application::command::CommandType;
use twilight_model::application::interaction::application_command::{
    CommandData, CommandDataOption, CommandOptionValue,
};
use twilight_model::application::interaction::message_component::MessageComponentInteractionData;
use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use twilight_model::channel::message::component::ComponentType;
use twilight_model::channel::message::{Message, MessageFlags, MessageType};
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::incoming::{BanRemove, InteractionCreate, Ready};
use twilight_model::guild::{MemberFlags, Permissions, UnavailableGuild};
use twilight_model::id::{AnonymizableId, Id};
use twilight_model::oauth::{ApplicationFlags, ApplicationIntegrationMap, PartialApplication};
use twilight_model::user::{CurrentUser, User};
use twilight_model::util::Timestamp;
use two_bot_core::funnel::now_millis_for_test;
use two_bot_core::settings::{live_channel, SettingRow, SettingsSnapshot};
use two_bot_core::sticky::{store, ActivityOutcome, PutSticky};
use two_bot_core::{
    RouterGates, RouterRefusal, ANNOUNCEMENTS_DISABLED_REPLY, AUTOMATIONS_DISABLED_REPLY,
    MANAGE_EVENTS_REQUIRED, MANAGE_SERVER_REQUIRED,
};
use two_bot_discord::ActionExecutor;

use crate::command_runtime::{
    actor_id, feed_add_options_strict, feed_remove_option_strict, router_with_commands,
    sticky_options_strict, CommandRuntime, RegistrySyncError,
};
use crate::feed_jobs::ANNOUNCEMENTS_KEY;
use crate::internal_action_http::MODERATION_METRICS_LOCK;
use crate::member_runtime::{sweep_job, MemberRuntime};
use crate::privacy_command::{deletion_request_id, privacy_action, PrivacyAction};
use crate::schedule_runtime::schedule_options_strict;

const GUILD: u64 = 2222;
const GUILD_S: &str = "2222";
const CHANNEL: u64 = 3333;
const CHANNEL_S: &str = "3333";

#[derive(Debug, Clone)]
struct RestRequest {
    method: String,
    path: String,
    body: Vec<u8>,
    #[allow(dead_code)]
    received_at: std::time::Instant,
}

struct RestResponse {
    status: u16,
    body: Option<String>,
    delay: Duration,
}

impl RestResponse {
    fn status(status: u16) -> Self {
        Self {
            status,
            body: None,
            delay: Duration::ZERO,
        }
    }
}

struct MockRest {
    recorded: Arc<Mutex<Vec<RestRequest>>>,
    handle: JoinHandle<()>,
}

impl MockRest {
    /// `script` statuses are consumed in request order; once empty every
    /// request gets 200 with `{"id": "<counter>"}` for message posts (a real
    /// snowflake the store can record) or `{}` otherwise.
    async fn start(script: Vec<u16>) -> (Self, String) {
        Self::start_script(script.into_iter().map(RestResponse::status).collect()).await
    }

    async fn start_script(script: Vec<RestResponse>) -> (Self, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock listen");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(script.into_iter().collect::<VecDeque<_>>()));
        let posts = Arc::new(AtomicU64::new(0));
        let (rec, scr, ctr) = (recorded.clone(), script.clone(), posts.clone());
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (rec, scr, ctr) = (rec.clone(), scr.clone(), ctr.clone());
                tokio::spawn(async move {
                    let Some(request) = read_rest_request(&mut stream).await else {
                        return;
                    };
                    rec.lock().expect("recorded").push(RestRequest {
                        method: request.0.clone(),
                        path: request.1.clone(),
                        body: request.2.clone(),
                        received_at: std::time::Instant::now(),
                    });
                    let response = scr
                        .lock()
                        .expect("script")
                        .pop_front()
                        .unwrap_or_else(|| RestResponse::status(200));
                    tokio::time::sleep(response.delay).await;
                    let status = response.status;
                    let body = response.body.unwrap_or_else(|| {
                        if status == 200 && request.0 == "POST" && request.1.ends_with("/messages")
                        {
                            let n = ctr.fetch_add(1, Ordering::Relaxed);
                            format!("{{\"id\":\"{}\"}}", 9_000_000_000_000_000_000u64 + n)
                        } else if status == 200
                            && request.0 == "PUT"
                            && request.1.ends_with("/commands")
                        {
                            String::from_utf8(request.2).unwrap()
                        } else if status == 200
                            && (request.1.ends_with("/callback")
                                || request.1.ends_with("/messages/@original"))
                        {
                            "{\"id\":\"99\"}".to_owned()
                        } else {
                            "{}".to_owned()
                        }
                    });
                    let reason = match status {
                        200 => "OK",
                        201 => "Created",
                        204 => "No Content",
                        400 => "Bad Request",
                        403 => "Forbidden",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        _ => "Internal Server Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                });
            }
        });
        (Self { recorded, handle }, origin)
    }

    fn requests(&self) -> Vec<RestRequest> {
        self.recorded.lock().expect("recorded").clone()
    }

    async fn posts_to(&self, suffix: &str) -> Vec<RestRequest> {
        self.requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path.ends_with(suffix))
            .collect()
    }

    fn deletes(&self) -> Vec<RestRequest> {
        self.requests()
            .into_iter()
            .filter(|r| r.method == "DELETE")
            .collect()
    }

    fn deferred_reply(&self) -> serde_json::Value {
        let requests = self.requests();
        let callbacks: Vec<_> = requests
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/callback"))
            .collect();
        assert_eq!(callbacks.len(), 1, "exactly one initial acknowledgement");
        assert_eq!(requests[0].path, callbacks[0].path, "defer before effects");
        let json: serde_json::Value = serde_json::from_slice(&callbacks[0].body).unwrap();
        assert_eq!(json["type"], 5);
        assert_eq!(json["data"]["flags"], 64, "ephemeral defer");
        let edits: Vec<_> = requests.iter().filter(|r| r.method == "PATCH").collect();
        assert_eq!(edits.len(), 1, "one completion, not a second callback");
        assert_eq!(
            edits[0].path,
            "/api/v10/webhooks/1111/sticky-test-token/messages/@original"
        );
        let reply: serde_json::Value = serde_json::from_slice(&edits[0].body).unwrap();
        assert_eq!(reply["allowed_mentions"]["parse"], serde_json::json!([]));
        reply
    }

    async fn shutdown(self) {
        self.handle.abort();
    }
}

/// Read one HTTP/1.1 request (request line, headers, content-length body).
async fn read_rest_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
        let n = stream.read_buf(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf.split_off(header_end + 4);
    while body.len() < content_length {
        if stream.read_buf(&mut body).await.ok()? == 0 {
            break;
        }
    }
    body.truncate(content_length);
    Some((method, path, body))
}

fn gates(automations: bool, announcements: bool) -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD),
        scorecard: false,
        automations,
        announcements,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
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

pub(crate) fn message(id: u64, channel: u64, bot: bool, guild: Option<u64>) -> Message {
    Message {
        activity: None,
        application: None,
        application_id: None,
        attachments: vec![],
        author: user(77, bot),
        call: None,
        channel_id: Id::new(channel),
        components: vec![],
        content: "member activity".to_owned(),
        edited_timestamp: None,
        embeds: vec![],
        flags: Some(MessageFlags::empty()),
        guild_id: guild.map(Id::new),
        id: Id::new(9_100_000_000_000_000_000 + id),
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
        timestamp: Timestamp::from_str("2026-09-30T12:00:00.000+00:00").expect("stamp"),
        thread: None,
        tts: false,
        webhook_id: None,
    }
}

#[allow(deprecated)]
pub(crate) fn slash(
    name: &str,
    channel: Option<u64>,
    options: Vec<CommandDataOption>,
) -> Interaction {
    Interaction {
        app_permissions: None,
        application_id: Id::new(1111),
        attachment_size_limit: 10_485_760,
        authorizing_integration_owners: ApplicationIntegrationMap {
            guild: Some(AnonymizableId::Id(Id::new(GUILD))),
            user: None,
        },
        channel: channel.map(|id| {
            serde_json::from_value::<twilight_model::channel::Channel>(serde_json::json!({
                "id": id.to_string(),
                "guild_id": GUILD.to_string(),
                "type": 0,
                "name": "commands",
            }))
            .expect("slash fixture channel")
        }),
        channel_id: channel.map(Id::new),
        context: None,
        data: Some(InteractionData::ApplicationCommand(Box::new(CommandData {
            guild_id: Some(Id::new(GUILD)),
            id: Id::new(1),
            name: name.to_owned(),
            kind: CommandType::ChatInput,
            options,
            resolved: None,
            target_id: None,
        }))),
        entitlements: Vec::new(),
        guild: None,
        guild_id: Some(Id::new(GUILD)),
        guild_locale: None,
        id: Id::new(7),
        kind: InteractionType::ApplicationCommand,
        locale: None,
        member: Some(twilight_model::guild::PartialMember {
            avatar: None,
            avatar_decoration_data: None,
            banner: None,
            communication_disabled_until: None,
            deaf: false,
            flags: MemberFlags::empty(),
            joined_at: None,
            mute: false,
            nick: None,
            permissions: Some(Permissions::MANAGE_GUILD),
            premium_since: None,
            roles: Vec::new(),
            user: Some(user(88, false)),
        }),
        message: None,
        token: "sticky-test-token".to_owned(),
        user: Some(user(99, false)),
    }
}

fn lfg_select(values: Vec<String>) -> Interaction {
    let mut interaction = slash("lfg", Some(CHANNEL), Vec::new());
    interaction.kind = InteractionType::MessageComponent;
    interaction.data = Some(InteractionData::MessageComponent(Box::new(
        MessageComponentInteractionData {
            custom_id: two_bot_core::lfg::lfg_custom_id("lfg-test-post"),
            component_type: ComponentType::TextSelectMenu,
            resolved: None,
            values,
        },
    )));
    interaction.member.as_mut().unwrap().permissions = Some(Permissions::empty());
    interaction
}

/// The same interaction as `member` with `permissions`, with its own id/token.
fn from_member(mut interaction: Interaction, member: u64, permissions: Permissions) -> Interaction {
    interaction.id = Id::new(member);
    interaction.token = format!("token-{member}");
    let resolved = interaction.member.as_mut().expect("guild member");
    resolved.permissions = Some(permissions);
    resolved.user = Some(user(member, false));
    interaction
}

fn interaction_event(interaction: Interaction) -> Event {
    Event::InteractionCreate(Box::new(InteractionCreate(interaction)))
}

/// A router-refused command: the first thing it does is one REST callback, so
/// a delayed mock reply holds its worker slot without any database.
/// Move an interaction to another invocation guild. Real guild slash
/// payloads carry the same guild in `data.guild_id`, so keep both aligned.
fn set_guild(
    interaction: &mut Interaction,
    guild: Option<twilight_model::id::Id<twilight_model::id::marker::GuildMarker>>,
) {
    interaction.guild_id = guild;
    if let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut() {
        if command.guild_id.is_some() {
            command.guild_id = guild;
        }
    }
}

fn open_command(member: u64) -> Event {
    interaction_event(from_member(
        slash("sticky-remove", Some(CHANNEL), Vec::new()),
        member,
        Permissions::empty(),
    ))
}

/// `/timeout` from a member who holds `MODERATE_MEMBERS`; moderation is gated
/// off in `gates`, so the router answers with one refusal callback.
fn moderator_command(member: u64) -> Event {
    interaction_event(from_member(
        slash("timeout", Some(CHANNEL), Vec::new()),
        member,
        Permissions::MODERATE_MEMBERS,
    ))
}

fn held_callbacks(count: usize) -> Vec<RestResponse> {
    (0..count)
        .map(|_| RestResponse {
            status: 200,
            body: None,
            delay: Duration::from_secs(30),
        })
        .collect()
}

fn option(name: &str, value: CommandOptionValue) -> CommandDataOption {
    CommandDataOption {
        name: name.to_owned(),
        value,
    }
}

/// The 30 s refused-pool fixture, for tests with a reply deadline that prove
/// no database read happens before the reply: a store read would outlast
/// their watchdog. Several callers do reach the store and expect it to fail.
/// Tests that count store reads use [`runtime_with_counted_store`] instead,
/// and tests with no reply deadline use [`runtime_with_failing_store`].
fn runtime_without_db(
    gates: RouterGates,
    automations: bool,
    origin: String,
) -> Arc<CommandRuntime> {
    runtime_with_refused_pool(gates, automations, origin, Duration::from_secs(30))
}

fn runtime_with_refused_pool(
    gates: RouterGates,
    automations: bool,
    origin: String,
    acquire_timeout: Duration,
) -> Arc<CommandRuntime> {
    let pool = PgPoolOptions::new()
        .acquire_timeout(acquire_timeout)
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool");
    runtime_over_pool(pool, gates, automations, origin)
}

fn runtime_over_pool(
    pool: PgPool,
    gates: RouterGates,
    automations: bool,
    origin: String,
) -> Arc<CommandRuntime> {
    let executor =
        ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).expect("mock executor");
    CommandRuntime::new(
        pool,
        executor,
        router_with_commands(gates),
        GUILD,
        automations,
    )
}

/// READY payload: application 1111 owns the published guild registry.
fn ready() -> Event {
    Event::Ready(Ready {
        application: PartialApplication {
            flags: ApplicationFlags::empty(),
            id: Id::new(1111),
        },
        guilds: vec![UnavailableGuild {
            id: Id::new(GUILD),
            unavailable: true,
        }],
        resume_gateway_url: "wss://gateway.discord.gg".to_owned(),
        session_id: "test-session".to_owned(),
        shard: None,
        user: CurrentUser {
            accent_color: None,
            avatar: None,
            banner: None,
            bot: true,
            discriminator: 0,
            email: None,
            flags: None,
            global_name: None,
            id: Id::new(1111),
            locale: None,
            mfa_enabled: false,
            name: "two-bot".to_owned(),
            premium_type: None,
            public_flags: None,
            verified: None,
        },
        version: 10,
    })
}

fn executor_at(origin: String) -> ActionExecutor {
    ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).expect("mock executor")
}

async fn wait_for<F: Fn() -> bool>(predicate: F, what: &str) {
    wait_for_timeout(predicate, what, Duration::from_secs(10)).await;
}

/// `wait_for` with an explicit deadline, for lane tests whose holders must
/// outlive slow CI schedulers. Poll-based, so a generous deadline costs
/// nothing when the lane drains fast.
async fn wait_for_timeout<F: Fn() -> bool>(predicate: F, what: &str, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if predicate() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("deadline waiting for {what}"));
}

/// Exercises the same narrowed composition as `from_env`, with no env races,
/// database connection, or external Discord calls.
fn activation_runtime(guild: u64, token: &str, origin: String) -> Arc<CommandRuntime> {
    let activation = crate::activation::BootActivation::from_token(Some(guild), Some(token));
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@agent-testdb:5432/agent_test")
        .expect("unused lazy test pool");
    let executor = ActionExecutor::with_proxy(token.to_owned(), Some(origin)).unwrap();
    let requested = RouterGates {
        configured_guild: Some(guild),
        automations: true,
        announcements: true,
        moderation: true,
        self_roles: true,
        ..gates(false, false)
    };
    CommandRuntime::from_gates(
        pool,
        executor,
        requested,
        None,
        None,
        None,
        two_bot_core::OnboardingGates {
            mode: two_bot_core::OnboardingMode::Legacy,
            dry_run: false,
        },
        &activation,
    )
}

#[tokio::test]
async fn activation_boot_publishes_only_permitted_capabilities() {
    use two_bot_core::{
        activation::LiveCapability, announcement_commands, automation_commands,
        moderation_commands, ComponentHandler, ComponentOutcome, HandlerId, SlashContext,
        SlashOutcome,
    };
    const STAGING: u64 = 1545644954272137297;
    const LIVE: u64 = 326474832151838730;
    const STAGING_TOKEN: &str = "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.mock.signature";
    const LIVE_TOKEN: &str = "MTUzOTcxMTY4Mzg5ODExODE1NA.mock.signature";
    const THIRD_TOKEN: &str = "MTU1NTU1NTU1NTU1NTU1NTU1Ng.mock.signature";
    for (guild, token, app, staging, self_roles) in [
        (STAGING, STAGING_TOKEN, 1469137636663758888, true, true),
        (LIVE, LIVE_TOKEN, 1539711683898118154, false, true),
        (LIVE, STAGING_TOKEN, 1469137636663758888, false, false),
        (STAGING, LIVE_TOKEN, 1539711683898118154, false, false),
        (
            1555555555555555555,
            STAGING_TOKEN,
            1469137636663758888,
            false,
            false,
        ),
        (STAGING, THIRD_TOKEN, 1555555555555555556, false, false),
    ]
    .into_iter()
    .flat_map(|(guild, token, app, staging, self_roles)| {
        [token.to_owned(), format!("Bot {token}")]
            .map(|token| (guild, token, app, staging, self_roles))
    }) {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = activation_runtime(guild, &token, origin);
        runtime.publish_registry(Some(app)).await;
        let requests = mock.requests();
        assert_eq!(requests.len(), 1, "one full replacement, guild={guild}");
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(
            requests[0].path,
            format!("/api/v10/applications/{app}/guilds/{guild}/commands")
        );
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let names: Vec<_> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|command| command["name"].as_str().unwrap())
            .collect();
        for definition in automation_commands()
            .into_iter()
            .chain(announcement_commands())
            .chain(moderation_commands())
        {
            assert_eq!(
                names.contains(&definition.name.as_str()),
                staging,
                "capability command {}, guild={guild}, app={app}",
                definition.name
            );
        }
        let prefixed = token.starts_with("Bot ");
        assert_eq!(names.contains(&"mod-preflight"), self_roles);
        assert_eq!(
            names.contains(&"lfg-list"),
            staging,
            "lfg-list publication, guild={guild}, app={app}, prefixed={prefixed}"
        );
        for handler in [
            HandlerId::AutomationAdmin,
            HandlerId::Giveaway,
            HandlerId::FeedAdd,
            HandlerId::FeedRemove,
            HandlerId::FeedPause,
            HandlerId::FeedResume,
            HandlerId::FeedList,
            HandlerId::FeedInspect,
        ] {
            assert_eq!(
                runtime.router().handler_for(&handler).is_some(),
                staging,
                "conditional {handler:?} registration, guild={guild}, app={app}, prefixed={prefixed}"
            );
        }
        for handler in [
            HandlerId::Lfg,
            HandlerId::LfgClose,
            HandlerId::LfgEdit,
            HandlerId::LfgList,
        ] {
            assert_eq!(
                runtime.router().handler_for(&handler).map(|h| h.id()),
                Some(handler),
                "LFG ownership {handler:?}, guild={guild}, app={app}, prefixed={prefixed}"
            );
        }
        assert_eq!(
            runtime
                .router()
                .route_component("two:self-role:fixture", Some(guild)),
            if self_roles {
                ComponentOutcome::Handled {
                    handler: ComponentHandler::SelfRole,
                }
            } else {
                ComponentOutcome::Ignore
            }
        );
        let activation = crate::activation::BootActivation::from_token(Some(guild), Some(&token));
        assert_eq!(activation.permitted(LiveCapability::Automod), staging);
        if !staging {
            let msg = message(4444, CHANNEL, false, Some(guild));
            assert_eq!(runtime.on_message(&msg).await, ActivityOutcome::None);
            assert_eq!(mock.requests().len(), 1, "no sticky side effect");
        }
        for interaction_guild in [Some(guild), Some(9999), None] {
            for permissions in [
                Some(Permissions::MANAGE_EVENTS),
                Some(Permissions::MANAGE_GUILD),
                Some(Permissions::empty()),
                None,
            ] {
                let expected = if interaction_guild != Some(guild) {
                    SlashOutcome::Ignore
                } else if !staging {
                    SlashOutcome::Refuse {
                        refusal: RouterRefusal::AnnouncementsDisabled,
                    }
                } else if permissions == Some(Permissions::MANAGE_EVENTS) {
                    SlashOutcome::Handled {
                        handler: HandlerId::LfgList,
                    }
                } else {
                    SlashOutcome::Refuse {
                        refusal: RouterRefusal::ManageEventsRequired,
                    }
                };
                let context = format!(
                    "lfg-list guild={guild}, app={app}, prefixed={prefixed}, \
                     interaction_guild={interaction_guild:?}, permissions={permissions:?}"
                );
                assert_eq!(
                    runtime.router().route_slash(&SlashContext {
                        name: "lfg-list",
                        guild_id: interaction_guild,
                        actor_permissions: permissions.map(|p| p.bits()),
                        custom_row: None,
                    }),
                    expected,
                    "{context}"
                );
                if matches!(expected, SlashOutcome::Handled { .. }) {
                    continue;
                }
                let mut interaction = slash("lfg-list", Some(CHANNEL), Vec::new());
                interaction.application_id = Id::new(app);
                interaction.guild_id = interaction_guild.map(Id::new);
                if let Some(InteractionData::ApplicationCommand(command)) =
                    interaction.data.as_mut()
                {
                    command.guild_id = None;
                }
                interaction.member.as_mut().unwrap().permissions = permissions;
                let before = mock.requests().len();
                tokio::time::timeout(Duration::from_secs(2), runtime.on_interaction(&interaction))
                    .await
                    .unwrap_or_else(|_| panic!("refusal must precede DB execution: {context}"));
                let requests = mock.requests();
                match expected {
                    SlashOutcome::Ignore => {
                        assert_eq!(requests.len(), before, "silent guild fence: {context}");
                    }
                    SlashOutcome::Refuse { refusal } => {
                        assert_eq!(
                            requests.len(),
                            before + 1,
                            "one refusal only; no lookup, defer, edit or effects: {context}"
                        );
                        let callback = &requests[before];
                        assert_eq!(callback.method, "POST", "{context}");
                        assert_eq!(
                            callback.path, "/api/v10/interactions/7/sticky-test-token/callback",
                            "{context}"
                        );
                        let reply: serde_json::Value =
                            serde_json::from_slice(&callback.body).unwrap();
                        assert_eq!(reply["type"], 4, "immediate refusal: {context}");
                        assert_eq!(reply["data"]["flags"], 64, "ephemeral: {context}");
                        assert_eq!(reply["data"]["content"], refusal.message(), "{context}");
                    }
                    other => panic!("unexpected negative control {other:?}: {context}"),
                }
            }
        }
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn activation_boot_invalid_token_and_ready_identity_cannot_publish() {
    for token in ["not-a-token", "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.mock.signature"] {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = activation_runtime(1545644954272137297, token, origin);
        runtime.publish_registry(Some(1539711683898118154)).await;
        assert!(
            mock.requests().is_empty(),
            "no PUT using an untrusted application id"
        );
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn activation_boot_resumed_uses_current_clearance_and_checks_identity() {
    for (token, app) in [
        "MTUzOTcxMTY4Mzg5ODExODE1NA.mock.signature",
        "Bot MTUzOTcxMTY4Mzg5ODExODE1NA.mock.signature",
    ]
    .into_iter()
    .flat_map(|token| [1539711683898118154u64, 1469137636663758888u64].map(|app| (token, app)))
    {
        let (mock, origin) = MockRest::start_script(vec![RestResponse {
            status: 200,
            body: Some(format!("{{\"id\":\"{app}\"}}")),
            delay: Duration::ZERO,
        }])
        .await;
        let runtime = activation_runtime(326474832151838730, token, origin);
        runtime.publish_registry(None).await;
        let requests = mock.requests();
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests.len(),
            if app == 1539711683898118154 { 2 } else { 1 }
        );
        if requests.len() == 2 {
            let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
            let names: Vec<_> = body
                .as_array()
                .unwrap()
                .iter()
                .map(|command| command["name"].as_str().unwrap())
                .collect();
            assert_eq!(
                names,
                vec![
                    "rank",
                    "leaderboard",
                    "help",
                    "privacy",
                    "reopen",
                    "welcome-preview",
                    "game-mix",
                    "next-event",
                    "mod-preflight"
                ],
                "unrelated core commands remain; uncleared surfaces are replaced"
            );
        }
        mock.shutdown().await;
    }
}

/// Use child test processes rather than mutating the parallel suite's env.
#[test]
fn activation_boot_from_env_isolates_denied_moderation_validation() {
    for (guild, token, owen, expected) in [
        (
            "326474832151838730",
            "MTUzOTcxMTY4Mzg5ODExODE1NA.mock.signature",
            "",
            "narrowed",
        ),
        (
            "326474832151838730",
            "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.mock.signature",
            "",
            "narrowed",
        ),
        (
            "1545644954272137297",
            "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.mock.signature",
            "",
            "invalid",
        ),
        (
            "1545644954272137297",
            "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.mock.signature",
            "123456789012345678",
            "enabled",
        ),
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "command_runtime_tests::activation_boot_from_env_fixture",
                "--nocapture",
            ])
            .env_clear()
            .env("ACTIVATION_ENV_TEST_EXPECTED", expected)
            .env("GUILD_ID", guild)
            .env("DISCORD_TOKEN", token)
            .env("DISCORD_API_BASE", "http://127.0.0.1:9")
            .env("TWO_MODERATION", "1")
            .env("TWO_OWEN_USER_ID", owen)
            .env(
                "TWO_MODERATION_PROTECTED_ROLE_IDS",
                if expected == "narrowed" {
                    "invalid"
                } else {
                    ""
                },
            )
            .env("TWO_AUTOMOD", "1")
            .env("TWO_AUTOMATIONS", "1")
            .env("TWO_ANNOUNCEMENTS", "1")
            .output()
            .expect("isolated boot env fixture");
        assert!(
            output.status.success(),
            "fixture {expected}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
}

#[tokio::test]
async fn activation_boot_from_env_fixture() {
    let Ok(expected) = std::env::var("ACTIVATION_ENV_TEST_EXPECTED") else {
        return;
    };
    let config = two_bot_core::Config::from_env().unwrap();
    let guild = config.guild_id.unwrap();
    let token = config.discord_token.as_ref().unwrap().expose();
    let activation = crate::activation::BootActivation::from_config(&config);
    assert_eq!(
        crate::gateway::intents_from_env(&activation)
            .contains(twilight_gateway::Intents::MESSAGE_CONTENT),
        expected != "narrowed"
    );
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@agent-testdb:5432/agent_test")
        .unwrap();
    let runtime = CommandRuntime::from_env(
        pool,
        token,
        guild,
        None,
        two_bot_core::OnboardingGates {
            mode: two_bot_core::OnboardingMode::Legacy,
            dry_run: false,
        },
        None,
        &activation,
        false,
    );
    if expected == "invalid" {
        assert!(
            runtime.is_none(),
            "permitted staging moderation still validates Owen"
        );
        return;
    }
    let runtime = runtime.expect("denied moderation must not disable unrelated commands");
    let defs = runtime.router().publish_set(&[]).unwrap();
    let mut names: Vec<_> = defs.iter().map(|def| def.name.as_str()).collect();
    if expected == "narrowed" {
        let preflight = two_bot_core::router::MOD_PREFLIGHT_COMMAND;
        let paired = token == crate::activation::fixtures::LIVE_TOKEN;
        assert_eq!(names.contains(&preflight), paired);
        names.retain(|name| *name != preflight);
        assert_eq!(
            names,
            [
                "rank",
                "leaderboard",
                "help",
                "privacy",
                "reopen",
                "welcome-preview",
                "game-mix",
                "next-event"
            ]
        );
        assert!(!runtime.router().gates().moderation);
        assert!(!runtime.router().gates().automations);
        assert!(!runtime.router().gates().announcements);
        assert!(
            !runtime.router().gates().self_roles,
            "permission never enables an unconfigured surface"
        );
    } else {
        assert!(runtime.router().gates().moderation);
        assert!(names.contains(&"ban"));
        assert!(names.contains(&"sticky"));
    }
}

#[test]
fn sticky_options_strict_decodes_valid_and_ignores_unknown_names() {
    let full = slash(
        "sticky",
        Some(CHANNEL),
        vec![
            option("body", CommandOptionValue::String("remember".to_owned())),
            option("debounce", CommandOptionValue::Integer(7)),
            option("other", CommandOptionValue::Boolean(true)),
        ],
    );
    assert_eq!(
        sticky_options_strict(&full),
        Ok(("remember".to_owned(), Some(7)))
    );
    let omitted_debounce = slash(
        "sticky",
        Some(CHANNEL),
        vec![option(
            "body",
            CommandOptionValue::String("remember".to_owned()),
        )],
    );
    assert_eq!(
        sticky_options_strict(&omitted_debounce),
        Ok(("remember".to_owned(), None))
    );
}

#[test]
fn actor_id_prefers_member_user_then_top_level_user() {
    let with_member = slash("sticky", Some(CHANNEL), Vec::new());
    assert_eq!(actor_id(&with_member), "88");
    let mut dm = slash("sticky", Some(CHANNEL), Vec::new());
    dm.member = None;
    assert_eq!(actor_id(&dm), "99");
    dm.user = None;
    assert_eq!(actor_id(&dm), "");
}

#[tokio::test]
async fn message_gate_short_circuits_before_db_and_rest() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    for (automations, bot, guild) in [
        (true, true, Some(GUILD)),
        (true, false, Some(9999)),
        (false, false, Some(GUILD)),
    ] {
        let runtime = runtime_without_db(gates(automations, false), automations, origin.clone());
        let outcome = runtime.on_message(&message(1, CHANNEL, bot, guild)).await;
        assert_eq!(outcome, ActivityOutcome::None);
    }
    assert!(mock.requests().is_empty(), "no Discord calls on gate-outs");
    mock.shutdown().await;
}

pub(crate) use preview_callback_acceptance::capture_dispatch_worker;

mod preview_callback_acceptance {
    use super::*;
    use std::cell::Cell;
    use tokio::{task::JoinHandle, time::Instant};
    use two_bot_core::{
        automod_preview_audit::{load_preview_audit, replay_preview_reply},
        automod_runtime::STAGING_GUILD_ID,
        send_admission::PgSendAdmission,
    };

    const SAMPLE: &str = "ＳyntheticCanary PreviewWord";

    tokio::task_local! {
        static DISPATCH_WORKER: Cell<Option<JoinHandle<()>>>;
    }

    pub(crate) fn capture_dispatch_worker(worker: JoinHandle<()>) {
        let _ = DISPATCH_WORKER.try_with(|slot| {
            assert!(
                slot.replace(Some(worker)).is_none(),
                "one worker per dispatch"
            );
        });
    }

    pub(super) fn dispatch_worker(dispatch: impl FnOnce()) -> JoinHandle<()> {
        DISPATCH_WORKER.sync_scope(Cell::new(None), || {
            dispatch();
            DISPATCH_WORKER.with(|slot| slot.take().expect("dispatch spawned a worker"))
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preview_dry_run_is_private_and_leaves_create_streak_unchanged(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let url = std::env::var("TWO_TEST_DATABASE_URL")?;
        let db = two_bot_testsupport::TestDatabase::create(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
        )
        .await?;
        let proof = tokio::spawn(verify_preview_create_parity(db.pool().clone())).await;
        db.close().await?;
        proof??;
        Ok(())
    }

    async fn verify_preview_create_parity(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use two_bot_core::automod::AutomodMessage;
        use two_bot_core::automod_runtime::{
            CompletionKind, FunnelDisposition, MessageDelivery, MessageDeliveryKind, StoredOutcome,
        };
        use two_bot_discord::automod_activation::ActivationOutcome;

        let guild = STAGING_GUILD_ID.parse::<u64>()?;
        let actor = 901_u64;
        let repeated = "synthetic repeat sample";
        let (mock, origin) = MockRest::start(vec![204; 3]).await;
        let token = "preview-parity-test-token";
        let executor = ActionExecutor::with_admission(
            token.to_owned(),
            Some(origin),
            Arc::new(PgSendAdmission::new(pool.clone(), token)?),
        )?;
        let deployment = [
            ("TWO_AUTOMOD".to_owned(), "1".to_owned()),
            (
                "TWO_OWEN_USER_ID".to_owned(),
                "123456789012345678".to_owned(),
            ),
            ("TWO_AUTOMOD_BAD_WORDS".to_owned(), "previewword".to_owned()),
            ("TWO_AUTOMOD_REPEAT_COUNT".to_owned(), "3".to_owned()),
            (
                "TWO_AUTOMOD_REPEAT_WINDOW_SECONDS".to_owned(),
                "30".to_owned(),
            ),
        ]
        .into();
        let build = || {
            let resolved = crate::automod_gateway::resolve(&deployment, guild)?
                .expect("enabled dry-run policy");
            Ok::<_, &'static str>(crate::automod_gateway::build(
                resolved,
                pool.clone(),
                executor.clone(),
            ))
        };
        let with_previews = build()?;
        let control = build()?;
        let runtime = CommandRuntime::new(
            pool.clone(),
            executor,
            router_with_commands(RouterGates {
                moderation: true,
                configured_guild: Some(guild),
                ..gates(true, false)
            }),
            guild,
            true,
        );
        runtime
            .preview_deployment
            .set(deployment)
            .expect("fixture deployment");
        let (_writer, live) = two_bot_core::settings::live_channel();
        runtime.set_live_settings(live);
        runtime.set_automod(with_previews.clone());
        let _guard = runtime.dispatch_guard();
        for (id, sample, received, outcome, filter) in [
            (801, repeated, "2026-08-01T01:02:00Z", "partial", "none"),
            (802, repeated, "2026-08-01T01:02:06Z", "partial", "none"),
            (803, SAMPLE, "2026-08-01T01:02:12Z", "matched", "bad_words"),
        ] {
            if id != 801 {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(6)).await;
                tokio::time::resume();
            }
            let mut request = from_member(
                slash(
                    "automod-preview",
                    Some(CHANNEL),
                    vec![option(
                        "text",
                        CommandOptionValue::String(sample.to_owned()),
                    )],
                ),
                actor,
                Permissions::MANAGE_GUILD,
            );
            request.id = Id::new(id);
            request.token = format!("preview-{id}");
            let guild_id = Id::new(guild);
            set_guild(&mut request, Some(guild_id));
            request.channel.as_mut().expect("guild channel").guild_id = Some(guild_id);
            request.authorizing_integration_owners.guild = Some(AnonymizableId::Id(guild_id));
            let worker = dispatch_worker(|| {
                assert!(runtime.dispatch_received(
                    &interaction_event(request),
                    false,
                    Instant::now(),
                    received
                ));
            });
            tokio::time::timeout(Duration::from_secs(4), worker).await??;
            let row = load_preview_audit(&pool, &format!("automod-preview:{id}"))
                .await?
                .expect("detached preview committed its audit row");
            assert_eq!(row.outcome, outcome);
            assert_eq!(
                row.reason.as_deref(),
                Some(format!("filter={filter};exemption=none;mode=dry_run;len=0_50").as_str())
            );
            let reply = replay_preview_reply(&row.outcome, row.reason.as_deref(), &row.created_at)
                .expect("committed preview renders");
            assert!(reply.contains("Mode: dry_run."));
            if outcome == "matched" {
                assert!(reply.contains("TWO_AUTOMOD_BAD_WORDS"));
            }
            assert!(!reply.contains(sample));
            let requests = mock.requests();
            assert_eq!(
                requests.len() as u64,
                id - 800,
                "one callback per invocation"
            );
            let request = requests.last().expect("preview callback");
            assert_eq!(request.method, "POST");
            assert_eq!(
                request.path,
                format!("/api/v10/interactions/{id}/preview-{id}/callback")
            );
            let body: serde_json::Value = serde_json::from_slice(&request.body)?;
            assert_eq!(
                body,
                serde_json::json!({
                    "type": 4,
                    "data": {
                        "flags": 64,
                        "allowed_mentions": {"parse": []},
                        "content": reply,
                    },
                })
            );
        }
        let claims: i64 = sqlx::query_scalar("SELECT count(*) FROM automod_delivery_claims")
            .fetch_one(&pool)
            .await?;
        assert_eq!(claims, 0, "previews never enter real delivery processing");
        let received = "2026-08-01T01:02:13Z";
        let start = crate::automod_gateway::receipt_ms(received).expect("fixture receipt");
        for (activation, base_id) in [(&control, 2000), (&with_previews, 3000)] {
            for index in 0..3 {
                let message_id = (base_id + index).to_string();
                let at_ms = start + 1000 * index;
                let snapshot = AutomodMessage {
                    guild_id: STAGING_GUILD_ID.to_owned(),
                    channel_id: CHANNEL_S.to_owned(),
                    message_id: message_id.clone(),
                    author_id: actor.to_string(),
                    author_is_bot: false,
                    role_ids: vec![],
                    content: repeated.to_owned(),
                    mentioned_user_ids: vec![],
                    attachment_names: vec![],
                    observed_timestamp_ms: at_ms,
                };
                let delivery = MessageDelivery {
                    kind: MessageDeliveryKind::Create,
                    guild_id: Some(STAGING_GUILD_ID.to_owned()),
                    channel_id: CHANNEL_S.to_owned(),
                    message_id,
                    snapshot: Some(snapshot),
                    create_pending_roles: None,
                    edited_timestamp_ms: None,
                    observed_timestamp_ms: at_ms,
                };
                let matched = index == 2;
                let processed = activation.process(delivery, received).await;
                assert_eq!(
                    processed.disposition,
                    if matched {
                        FunnelDisposition::CaptureOnly
                    } else {
                        FunnelDisposition::Accept
                    }
                );
                assert_eq!(
                    processed.outcome,
                    ActivationOutcome::Completed(StoredOutcome {
                        matched,
                        deleted: false,
                        outcome: if matched {
                            CompletionKind::DryRun
                        } else {
                            CompletionKind::Accepted
                        },
                    })
                );
            }
        }
        let violations: i64 = sqlx::query_scalar("SELECT count(*) FROM automod_violations")
            .fetch_one(&pool)
            .await?;
        assert_eq!(violations, 0);
        assert_eq!(
            mock.requests().len(),
            3,
            "no REST effects from dry-run CREATEs"
        );
        mock.shutdown().await;
        Ok(())
    }
}

#[tokio::test]
async fn boot_registry_reuses_custom_context_application_id_and_checks_pin() {
    use std::collections::HashMap;

    let (mock, origin) = MockRest::start_script(vec![
        RestResponse {
            body: Some(r#"{"id":"1111"}"#.to_owned()),
            ..RestResponse::status(200)
        },
        RestResponse {
            body: Some(r#"{"id":"2222","name":"Test guild"}"#.to_owned()),
            ..RestResponse::status(200)
        },
    ])
    .await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    runtime
        .initialize_custom_commands(
            crate::gateway_commands::GatewayCommandConfig::from_map_for_activation(
                GUILD,
                &HashMap::new(),
                true,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    runtime.set_identity(0, 0);
    assert_eq!(runtime.bootstrap_application_id().await, Ok(1111));
    runtime.set_identity(7777, 7777);
    assert_eq!(
        runtime.bootstrap_application_id().await,
        Err(RegistrySyncError::ApplicationLookup)
    );
    assert_eq!(mock.requests().len(), 2);
    mock.shutdown().await;
}

#[tokio::test]
async fn unwired_commands_preserve_disabled_and_permission_refusals() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    for (router_gates, name, permitted, expected) in [
        (
            gates(false, false),
            "schedule",
            true,
            AUTOMATIONS_DISABLED_REPLY,
        ),
        (
            gates(true, false),
            "rsvp",
            true,
            ANNOUNCEMENTS_DISABLED_REPLY,
        ),
        (gates(true, true), "command", false, MANAGE_SERVER_REQUIRED),
    ] {
        let runtime = runtime_without_db(router_gates, router_gates.automations, origin.clone());
        let mut interaction = slash(name, Some(CHANNEL), Vec::new());
        if !permitted {
            interaction.member.as_mut().unwrap().permissions = Some(Permissions::empty());
        }
        runtime.on_interaction(&interaction).await;
        let callbacks = mock.posts_to("/callback").await;
        let reply: serde_json::Value =
            serde_json::from_slice(&callbacks.last().unwrap().body).unwrap();
        assert_eq!(reply["type"], 4);
        assert_eq!(reply["data"]["flags"], 64);
        assert_eq!(reply["data"]["content"], expected);
    }
    assert_eq!(mock.requests().len(), 3, "only refusal callbacks");
    mock.shutdown().await;
}

/// Runtime with the member-moderation consumer attached over a never-used
/// lazy pool — for the routing paths that return before any DB work.
fn runtime_with_member(
    router_gates: RouterGates,
    origin: String,
    pool: PgPool,
) -> Arc<CommandRuntime> {
    let automations = router_gates.automations;
    let executor =
        ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).expect("mock executor");
    let member = MemberRuntime::for_test(pool.clone(), GUILD_S);
    CommandRuntime::new_with_member(
        pool,
        executor,
        router_with_commands(router_gates),
        GUILD,
        automations,
        member,
    )
}

fn member_gates() -> RouterGates {
    RouterGates {
        moderation: true,
        ..gates(true, true)
    }
}

fn lazy_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool")
}

/// Member verb with full actor permission and a target + reason, as the
/// router hands it to the member consumer.
fn member_slash(name: &str) -> Interaction {
    let mut interaction = slash(
        name,
        Some(CHANNEL),
        vec![
            option("target", CommandOptionValue::User(Id::new(3333))),
            option("reason", CommandOptionValue::String("wiring".to_owned())),
        ],
    );
    interaction.member.as_mut().unwrap().permissions = Some(Permissions::all());
    interaction
}

async fn member_refusal_database() -> two_bot_testsupport::TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap");
    two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("disposable member refusal fixture")
}

#[tokio::test]
async fn member_verbs_reach_executor_facts_then_fail_closed_with_audit() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    for name in ["ban", "tempban", "kick", "timeout", "warn"] {
        let (mock, origin) = MockRest::start(vec![200, 500, 200]).await;
        let runtime = runtime_with_member(member_gates(), origin, db.pool().clone());
        runtime.on_interaction(&timed_member_slash(name)).await;
        let requests = mock.requests();
        assert_eq!(requests.len(), 3, "{name}: defer, guild read, reply edit");
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].path, "/api/v10/users/@me");
        let reply = mock.deferred_reply();
        assert!(
            reply
                .to_string()
                .contains("Moderation command failed; try again."),
            "{name}: fail-closed reply, got {reply}"
        );
        mock.shutdown().await;
    }
    let denied: i64 =
        sqlx::query_scalar("SELECT count(*) FROM moderation_audit WHERE outcome = 'denied'")
            .fetch_one(db.pool())
            .await
            .expect("refusal audit");
    assert_eq!(denied, 5);
    db.close().await.expect("dispose fixture");
}

#[tokio::test]
async fn member_verbs_refuse_unknown_bot_hierarchy_before_claim_or_mutation() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    for name in ["ban", "tempban", "kick", "timeout", "warn"] {
        let json_response = |body: serde_json::Value| RestResponse {
            status: 200,
            body: Some(body.to_string()),
            delay: Duration::ZERO,
        };
        let (mock, origin) = MockRest::start_script(vec![
            RestResponse::status(200),
            json_response(serde_json::to_value(user(4444, true)).unwrap()),
            json_response(serde_json::json!({
                "id": GUILD_S, "owner_id": "5555",
                "roles": [
                    {"id": GUILD_S, "position": 0, "permissions": "0"},
                    {"id": "101", "position": 50, "permissions": Permissions::all().bits().to_string()},
                ],
            })),
            json_response(serde_json::json!({"user": {"id": "88", "bot": false}, "roles": ["101"]})),
            json_response(serde_json::json!({"user": {"id": "3333", "bot": false}, "roles": []})),
            json_response(serde_json::json!({"user": {"id": "4444", "bot": true}, "roles": ["9999"]})),
            RestResponse::status(200),
        ])
        .await;
        let runtime = runtime_with_member(member_gates(), origin, db.pool().clone());
        runtime.on_interaction(&timed_member_slash(name)).await;
        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            7,
            "{name}: facts and refusal audit only, no mutation or DB claim"
        );
        assert!(requests[1..6].iter().all(|request| request.method == "GET"));
        assert_eq!(
            requests[5].path,
            format!("/api/v10/guilds/{GUILD_S}/members/4444")
        );
        assert!(mock.deferred_reply()["content"]
            .as_str()
            .unwrap()
            .contains("Moderation command failed"));
        mock.shutdown().await;
    }
    let denied: i64 =
        sqlx::query_scalar("SELECT count(*) FROM moderation_audit WHERE outcome = 'denied'")
            .fetch_one(db.pool())
            .await
            .expect("refusal audit");
    assert_eq!(denied, 5);
    db.close().await.expect("dispose fixture");
}

fn scripted_json(body: serde_json::Value) -> RestResponse {
    RestResponse {
        status: 200,
        body: Some(body.to_string()),
        delay: Duration::ZERO,
    }
}

/// The reads one member verb makes before it can act, in issue order: the bot
/// identity (cached after the first command), the guild, then the actor. The
/// actor holds every permission at position 50; the bot sits at 100.
fn authority_reads(first_command: bool) -> Vec<RestResponse> {
    let mut reads = Vec::new();
    if first_command {
        reads.push(scripted_json(
            serde_json::to_value(user(4444, true)).unwrap(),
        ));
    }
    reads.push(scripted_json(serde_json::json!({
        "id": GUILD_S, "owner_id": "5555",
        "roles": [
            {"id": GUILD_S, "position": 0, "permissions": "0"},
            {"id": "101", "position": 50, "permissions": Permissions::all().bits().to_string()},
            {"id": "103", "position": 100, "permissions": "0"},
        ],
    })));
    reads.push(scripted_json(
        serde_json::json!({"user": {"id": "88", "bot": false}, "roles": ["101"]}),
    ));
    reads
}

fn timed_member_slash(name: &str) -> Interaction {
    let mut interaction = member_slash(name);
    if matches!(name, "tempban" | "timeout") {
        let Some(InteractionData::ApplicationCommand(data)) = &mut interaction.data else {
            panic!("command fixture")
        };
        data.options
            .push(option("duration_seconds", CommandOptionValue::Integer(60)));
    }
    interaction
}

#[tokio::test]
async fn member_verbs_that_need_a_present_target_refuse_a_departed_one_without_effects() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    for name in ["kick", "timeout", "warn"] {
        let mut script = vec![RestResponse::status(200)];
        script.extend(authority_reads(true));
        script.push(RestResponse::status(404));
        script.push(RestResponse::status(200));
        let (mock, origin) = MockRest::start_script(script).await;
        let runtime = runtime_with_member(member_gates(), origin, db.pool().clone());
        runtime.on_interaction(&timed_member_slash(name)).await;
        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            6,
            "{name}: defer, bot, guild, actor, target, reply; no bot-member read or effect"
        );
        assert!(requests[1..5].iter().all(|request| request.method == "GET"));
        assert_eq!(
            requests[4].path,
            format!("/api/v10/guilds/{GUILD_S}/members/3333")
        );
        assert!(
            !requests
                .iter()
                .any(|r| r.method != "GET" && r.path.starts_with("/api/v10/guilds/")),
            "{name}: a departed target is never dispatched against"
        );
        assert_eq!(
            mock.deferred_reply()["content"],
            "That member is not in this server."
        );
        mock.shutdown().await;
    }
    let denied: Vec<(String, String)> =
        sqlx::query_as("SELECT action, outcome FROM moderation_audit ORDER BY action")
            .fetch_all(db.pool())
            .await
            .expect("refusal audit");
    assert_eq!(
        denied,
        ["moderation.kick", "moderation.timeout", "moderation.warn"]
            .map(|action| (action.to_owned(), "denied".to_owned())),
        "exactly one denial per verb and no accepted audit"
    );
    let claims: i64 = sqlx::query_scalar("SELECT count(*) FROM moderation_idempotency")
        .fetch_one(db.pool())
        .await
        .expect("claim rows");
    let warnings: i64 = sqlx::query_scalar("SELECT count(*) FROM moderation_warnings")
        .fetch_one(db.pool())
        .await
        .expect("warning rows");
    assert_eq!(
        (claims, warnings),
        (0, 0),
        "refusal leaves no claim or warning"
    );
    db.close().await.expect("dispose fixture");
}

/// A saved warning whose completion could not be recorded must not ask for a
/// retry: the next `/warn` is a new request and would add a second warning.
#[tokio::test]
async fn a_saved_warning_with_a_failed_completion_does_not_ask_for_a_retry() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    sqlx::query(
        "ALTER TABLE moderation_idempotency ADD CONSTRAINT refuse_done CHECK (state <> 'done')",
    )
    .execute(db.pool())
    .await
    .expect("refuse completion");
    let mut script = vec![RestResponse::status(200)];
    script.extend(authority_reads(true));
    script.push(scripted_json(serde_json::json!(
        {"user": {"id": "3333", "bot": false}, "roles": []}
    )));
    script.push(scripted_json(
        serde_json::json!({"user": {"id": "4444", "bot": true}, "roles": ["103"]}),
    ));
    script.push(RestResponse::status(200));
    let (mock, origin) = MockRest::start_script(script).await;
    let runtime = runtime_with_member(member_gates(), origin, db.pool().clone());
    runtime.on_interaction(&member_slash("warn")).await;
    let warnings: i64 = sqlx::query_scalar("SELECT count(*) FROM moderation_warnings")
        .fetch_one(db.pool())
        .await
        .expect("warning rows");
    let reply = mock.deferred_reply()["content"].to_string();
    mock.shutdown().await;
    db.close().await.expect("dispose fixture");
    assert_eq!(warnings, 1, "the warning is saved");
    assert!(
        reply.contains("may already") && !reply.contains("failed; try again"),
        "{reply}"
    );
}

/// Discord answers the first ban with 500, so its outcome is unknown and the
/// store refuses every later ban. Those replies must name that cause: a retry
/// can never work, and a second moderator did not see the first reply.
#[tokio::test]
async fn a_ban_after_an_unconfirmed_ban_names_the_earlier_one() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    let mut replies = Vec::new();
    let mut bans_sent = Vec::new();
    for (id, name) in [(9001, "ban"), (9002, "ban"), (9003, "tempban")] {
        let mut script = vec![RestResponse::status(200)];
        script.extend(authority_reads(true));
        script.push(scripted_json(serde_json::json!(
            {"user": {"id": "3333", "bot": false}, "roles": []}
        )));
        script.push(scripted_json(
            serde_json::json!({"user": {"id": "4444", "bot": true}, "roles": ["103"]}),
        ));
        if id == 9001 {
            script.push(RestResponse::status(500));
        }
        script.push(RestResponse::status(200));
        let (mock, origin) = MockRest::start_script(script).await;
        // A new runtime per command keeps the actor cooldown out of the test.
        let runtime = runtime_with_member(member_gates(), origin, db.pool().clone());
        let mut interaction = timed_member_slash(name);
        interaction.id = Id::new(id);
        runtime.on_interaction(&interaction).await;
        bans_sent.push(
            mock.requests()
                .iter()
                .filter(|r| r.method == "PUT" && r.path.contains("/bans/"))
                .count(),
        );
        replies.push(mock.deferred_reply()["content"].to_string());
        mock.shutdown().await;
    }
    db.close().await.expect("dispose fixture");
    assert_eq!(bans_sent, [1, 0, 0], "only the first ban reaches Discord");
    assert!(
        replies[0].contains("Discord did not confirm the action."),
        "{replies:?}"
    );
    for reply in &replies[1..] {
        assert!(
            reply.contains("An earlier ban or unban of this member is still unconfirmed")
                && reply.contains("Wait a few seconds and try again")
                && reply.contains("ask an operator")
                && !reply.contains("failed; try again"),
            "{replies:?}"
        );
    }
}

#[tokio::test]
async fn a_completed_kick_replays_after_its_target_left_without_a_denial() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    let mut script = vec![RestResponse::status(200)];
    script.extend(authority_reads(true));
    script.push(scripted_json(serde_json::json!(
        {"user": {"id": "3333", "bot": false}, "roles": []}
    )));
    script.push(scripted_json(
        serde_json::json!({"user": {"id": "4444", "bot": true}, "roles": ["103"]}),
    ));
    script.push(RestResponse::status(204));
    script.push(RestResponse::status(200));
    script.push(RestResponse::status(200));
    script.extend(authority_reads(false));
    script.push(RestResponse::status(404));
    script.push(RestResponse::status(200));
    let (mock, origin) = MockRest::start_script(script).await;
    let runtime = runtime_with_member(member_gates(), origin, db.pool().clone());
    let interaction = member_slash("kick");
    runtime.on_interaction(&interaction).await;
    runtime.on_interaction(&interaction).await;
    let requests = mock.requests();
    let replies: Vec<String> = requests
        .iter()
        .filter(|r| r.method == "PATCH")
        .map(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["content"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        replies,
        [
            "Kicked 3333. Severity: medium.",
            "Kicked 3333. Severity: medium. Already applied."
        ]
    );
    let kicks: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "DELETE" && r.path.starts_with("/api/v10/guilds/"))
        .collect();
    assert_eq!(kicks.len(), 1, "the replay dispatches nothing");
    let audits: Vec<(String, String)> =
        sqlx::query_as("SELECT action, outcome FROM moderation_audit")
            .fetch_all(db.pool())
            .await
            .expect("audit rows");
    assert_eq!(
        audits,
        [("moderation.kick".to_owned(), "kicked".to_owned())],
        "one acceptance and no replay denial"
    );
    let state: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT state, outcome FROM moderation_idempotency WHERE guild_id = $1 AND idempotency_key = $2",
    )
    .bind(GUILD_S)
    .bind(interaction.id.get().to_string())
    .fetch_optional(db.pool())
    .await
    .expect("replay ledger");
    assert_eq!(state, Some(("done".to_owned(), Some("kicked".to_owned()))));
    mock.shutdown().await;
    db.close().await.expect("dispose fixture");
}

#[tokio::test]
async fn member_ban_refuses_without_ban_permission() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_with_member(member_gates(), origin, lazy_pool());
    let interaction = slash("ban", Some(CHANNEL), Vec::new());
    assert_eq!(
        interaction.member.as_ref().unwrap().permissions,
        Some(Permissions::MANAGE_GUILD),
        "fixture actor lacks BAN_MEMBERS"
    );
    runtime.on_interaction(&interaction).await;
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 1, "one refusal callback");
    let reply: serde_json::Value = serde_json::from_slice(&callbacks[0].body).expect("reply json");
    assert_eq!(reply["type"], 4);
    assert_eq!(
        reply["data"]["content"],
        "You need the Ban Members permission to use /ban. Ask a server moderator or admin to grant it."
    );
    assert_eq!(mock.requests().len(), 1, "no other REST effects");
    mock.shutdown().await;
}

#[tokio::test]
async fn sweep_tick_reports_a_failed_unban_as_a_rest_job_failure() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    let mut script = vec![RestResponse::status(200)];
    script.extend(authority_reads(true));
    script.push(scripted_json(serde_json::json!(
        {"user": {"id": "3333", "bot": false}, "roles": []}
    )));
    script.push(scripted_json(
        serde_json::json!({"user": {"id": "4444", "bot": true}, "roles": ["103"]}),
    ));
    script.push(RestResponse::status(204));
    script.push(RestResponse::status(200));
    let (mock, origin) = MockRest::start_script(script).await;
    let runtime = runtime_with_member(member_gates(), origin, db.pool().clone());
    let mut interaction = member_slash("tempban");
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_mut() else {
        panic!("command fixture");
    };
    data.options.push(option(
        "duration_seconds",
        CommandOptionValue::Integer(3600),
    ));
    runtime.on_interaction(&interaction).await;
    assert_eq!(
        mock.deferred_reply()["content"],
        "Temporarily banned 3333. Severity: high."
    );
    let scheduled: (String,) =
        sqlx::query_as("SELECT state FROM moderation_scheduled_unbans WHERE guild_id = $1")
            .bind(GUILD_S)
            .fetch_one(db.pool())
            .await
            .expect("tempban stages its unban");
    assert_eq!(scheduled.0, "pending");
    sqlx::query(
        "UPDATE moderation_scheduled_unbans SET execute_at = '2020-01-01T00:00:00+00:00' WHERE guild_id = $1",
    )
    .bind(GUILD_S)
    .execute(db.pool())
    .await
    .expect("backdate the staged job");
    mock.shutdown().await;

    let (sweep_mock, sweep_origin) = MockRest::start_script(vec![
        scripted_json(serde_json::to_value(user(4444, true)).unwrap()),
        RestResponse::status(403),
    ])
    .await;
    let sweep_rest = ActionExecutor::with_proxy("test-token".to_owned(), Some(sweep_origin))
        .expect("mock executor");
    let member = MemberRuntime::for_test(db.pool().clone(), GUILD_S);
    let result = (sweep_job(member, sweep_rest).action)().await;
    assert!(
        matches!(result, Err(crate::jobs::ErrorClass::Rest)),
        "a failed sweep reports Rest, got {result:?}"
    );
    let failures: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM moderation_audit WHERE guild_id = $1 AND outcome = 'unban_failed'",
    )
    .bind(GUILD_S)
    .fetch_one(db.pool())
    .await
    .expect("failure audit");
    assert_eq!(failures.0, 1);
    assert_eq!(sweep_mock.deletes().len(), 1, "one refused DELETE");
    sweep_mock.shutdown().await;

    let (idle_mock, idle_origin) = MockRest::start_script(vec![scripted_json(
        serde_json::to_value(user(4444, true)).unwrap(),
    )])
    .await;
    let idle_rest = ActionExecutor::with_proxy("test-token".to_owned(), Some(idle_origin))
        .expect("mock executor");
    let idle = MemberRuntime::for_test(db.pool().clone(), "9999");
    let idle_result = (sweep_job(idle, idle_rest).action)().await;
    assert!(
        matches!(idle_result, Ok(())),
        "an empty sweep succeeds, got {idle_result:?}"
    );
    idle_mock.shutdown().await;
    db.close().await.expect("dispose fixture");
}

async fn temporary_ban(pool: &PgPool, server: u64, user: u64, state: &str, ends: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO moderation_member_bans (request_id, guild_id, user_id, state, created_at)
         VALUES ('r{user}', '{server}', '{user}', 'accepted', now());
         INSERT INTO moderation_scheduled_unbans
           (request_id, guild_id, user_id, execute_at, reason, state, created_at)
         VALUES ('r{user}', '{server}', '{user}', '{ends}', 'Temporary ban expired: staff text',
                 '{state}', now());"
    )))
    .execute(pool)
    .await
    .expect("seed a temporary ban");
}

fn discord_error(status: u16, code: u64) -> RestResponse {
    RestResponse {
        status,
        body: Some(serde_json::json!({ "message": "synthetic", "code": code }).to_string()),
        delay: Duration::ZERO,
    }
}

fn lift_runtime(
    pool: &PgPool,
    server: u64,
    origin: String,
    member: &Arc<MemberRuntime>,
) -> Arc<CommandRuntime> {
    CommandRuntime::new_with_member(
        pool.clone(),
        ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).unwrap(),
        router_with_commands(member_gates()),
        server,
        member_gates().automations,
        Arc::clone(member),
    )
}

fn ban_remove(server: u64, id: u64) -> Event {
    Event::BanRemove(BanRemove {
        guild_id: Id::new(server),
        user: user(id, false),
    })
}

/// Discord says that a ban was lifted. The handle ends when the bot dealt with it.
fn ban_lifted(runtime: &Arc<CommandRuntime>, server: u64, id: u64) -> JoinHandle<()> {
    let event = ban_remove(server, id);
    preview_callback_acceptance::dispatch_worker(|| assert!(runtime.dispatch(&event)))
}

/// A deletion keeps the unban of a temporary ban. Staff can lift the ban in Discord
/// first, or the sweep does it when it is due. Either way the next retention run
/// deletes the rest. An event alone proves nothing: it can be old, and the member can
/// be banned again since. `STAYS` asked for no deletion, and nobody lifts their ban.
#[tokio::test(flavor = "current_thread")]
async fn a_kept_temporary_ban_is_released_by_a_manual_unban_or_the_sweep() {
    use two_bot_core::member_moderation::MemberModerationStore as _;
    use two_bot_cutover::retention::{request_user_deletion, run_retention, RetentionMode};
    const SERVER: u64 = 1_550_102_030_405_060_801;
    const LIFTED: u64 = 1_550_102_030_405_060_901;
    /// The bot stopped between Discord's answer to the ban and the next step.
    const STAGED: u64 = 1_550_102_030_405_060_902;
    /// A restore brought it back.
    const RESTORED: u64 = 1_550_102_030_405_060_903;
    const DUE: u64 = 1_550_102_030_405_060_904;
    const STAYS: u64 = 1_550_102_030_405_060_905;
    const NOT_BANNED_BY_US: u64 = 1_550_102_030_405_060_906;

    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    let server = SERVER.to_string();
    for (user, state, ends) in [
        (LIFTED, "pending", "2099-01-01"),
        (STAGED, "staged", "2020-01-01"),
        (RESTORED, "quarantined", "2099-01-01"),
        (DUE, "pending", "2020-01-01"),
        (STAYS, "pending", "2099-01-01"),
    ] {
        temporary_ban(db.pool(), SERVER, user, state, ends).await;
        if user != STAYS {
            request_user_deletion(db.pool(), &server, &user.to_string())
                .await
                .unwrap();
        }
    }
    let report = run_retention(db.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!(report.deletions_completed, 4);
    let states = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM moderation_scheduled_unbans ORDER BY user_id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap()
    };
    let kept = ["pending", "staged", "quarantined", "pending", "pending"];
    assert_eq!(states().await, kept);

    let member = MemberRuntime::for_test(db.pool().clone(), &server);
    let unknown_ban = || RestResponse {
        delay: Duration::from_millis(300),
        ..discord_error(404, 10026)
    };
    let (mock, origin) = MockRest::start_script(vec![
        scripted_json(serde_json::json!({ "user": user(LIFTED, false), "reason": null })),
        discord_error(404, 10004),
        discord_error(500, 0),
        unknown_ban(),
        unknown_ban(),
        unknown_ban(),
    ])
    .await;
    let runtime = lift_runtime(db.pool(), SERVER, origin, &member);
    let handled = |id: u64| ban_lifted(&runtime, SERVER, id);
    assert!(
        !runtime.dispatch(&ban_remove(GUILD, LIFTED)),
        "another server"
    );
    handled(NOT_BANNED_BY_US).await.unwrap();
    // A ban without its answer can still land, and then it needs its unban.
    let ban = |state: &'static str| {
        sqlx::query("UPDATE moderation_member_bans SET state = $1 WHERE user_id = $2")
            .bind(state)
            .bind(LIFTED.to_string())
            .execute(db.pool())
    };
    ban("prepared").await.unwrap();
    handled(LIFTED).await.unwrap();
    ban("accepted").await.unwrap();
    assert!(mock.requests().is_empty(), "nothing to ask Discord about");
    for why in ["banned again", "the bot left", "no answer"] {
        handled(LIFTED).await.unwrap();
        assert_eq!(states().await, kept, "{why}");
    }
    assert_eq!(mock.requests().len(), 3);

    // The next ban of this member starts only when the answer is used.
    let lifted = handled(LIFTED);
    wait_for(|| mock.requests().len() == 4, "the question").await;
    let user_id = LIFTED.to_string();
    let next_ban = member
        .store()
        .serialize_member(&server, &user_id, states)
        .await;
    assert_eq!(next_ban[0], "cancelled");
    lifted.await.unwrap();
    for id in [STAGED, RESTORED] {
        handled(id).await.unwrap();
    }
    let path = format!("/guilds/{SERVER}/bans/{RESTORED}");
    let last = mock.requests().pop().unwrap();
    assert_eq!(last.method, "GET");
    assert!(last.path.ends_with(&path), "{}", last.path);
    mock.shutdown().await;
    assert_eq!(
        states().await,
        ["cancelled", "cancelled", "cancelled", "pending", "pending"]
    );

    let (mock, origin) = MockRest::start_script(vec![
        scripted_json(serde_json::to_value(user(4444, true)).unwrap()),
        RestResponse::status(204),
    ])
    .await;
    let rest = ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).unwrap();
    assert!((sweep_job(member, rest).action)().await.is_ok());
    let deletes = mock.deletes();
    assert_eq!(deletes.len(), 1);
    assert!(deletes[0].path.ends_with(&DUE.to_string()));
    mock.shutdown().await;

    run_retention(db.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!(states().await, ["pending"], "an ordinary temporary ban");
    let named: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM moderation_member_bans WHERE user_id <> $1)
              + (SELECT count(*) FROM moderation_audit WHERE target_id <> $1)",
    )
    .bind(STAYS.to_string())
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(named, 0);
    db.close().await.expect("dispose fixture");
}

/// Staff can also lift the ban before the member's data is deleted. No second event comes
/// after the deletion, so the first one has to settle the saved unban. An event of
/// somebody who is banned again settles nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_temporary_ban_lifted_before_the_deletion_leaves_nothing() {
    use two_bot_cutover::retention::{request_user_deletion, run_retention, RetentionMode};
    const SERVER: u64 = 1_550_102_030_405_060_801;
    /// Discord still lists this ban.
    const BANNED: u64 = 1_550_102_030_405_060_920;
    /// Nobody asks for a deletion here.
    const PARDONED: u64 = 1_550_102_030_405_060_921;
    const LATER: &str = "2099-01-01";

    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let db = member_refusal_database().await;
    let pool = db.pool();
    let member = MemberRuntime::for_test(pool.clone(), &SERVER.to_string());
    let mut script = vec![scripted_json(
        serde_json::json!({ "user": user(BANNED, false), "reason": null }),
    )];
    script.extend((0..7).map(|_| discord_error(404, 10026)));
    let (mock, origin) = MockRest::start_script(script).await;
    let runtime = lift_runtime(pool, SERVER, origin, &member);
    let ask = |id: u64| async move {
        request_user_deletion(pool, &SERVER.to_string(), &id.to_string())
            .await
            .unwrap();
    };
    for id in [BANNED, PARDONED] {
        temporary_ban(pool, SERVER, id, "pending", LATER).await;
        ban_lifted(&runtime, SERVER, id).await.unwrap();
    }
    ask(BANNED).await;
    for (n, state) in (0..).zip(["pending", "staged", "quarantined"]) {
        let (lifted_first, asked_first) = (BANNED + 10 + n, BANNED + 20 + n);
        for id in [lifted_first, asked_first] {
            temporary_ban(pool, SERVER, id, state, LATER).await;
        }
        ban_lifted(&runtime, SERVER, lifted_first).await.unwrap();
        ask(lifted_first).await;
        ask(asked_first).await;
        ban_lifted(&runtime, SERVER, asked_first).await.unwrap();
    }
    assert_eq!(mock.requests().len(), 8, "one question for each event");
    mock.shutdown().await;

    let report = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(report.deletions_completed, 7);
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' ', user_id, 'unban', state, reason) FROM moderation_scheduled_unbans
         UNION ALL SELECT concat_ws(' ', user_id, 'ban', state) FROM moderation_member_bans
         ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        [
            format!("{BANNED} ban accepted"),
            format!("{BANNED} unban pending The temporary ban has ended"),
            format!("{PARDONED} ban accepted"),
            format!("{PARDONED} unban cancelled Temporary ban expired: staff text"),
        ]
    );

    // Staff can ban the pardoned member again by hand. The old unban must not lift that.
    sqlx::query("UPDATE moderation_scheduled_unbans SET execute_at = '2020-01-01'")
        .execute(pool)
        .await
        .unwrap();
    let (mock, origin) = MockRest::start_script(vec![
        scripted_json(serde_json::to_value(user(4444, true)).unwrap()),
        RestResponse::status(204),
    ])
    .await;
    let rest = ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).unwrap();
    assert!((sweep_job(member, rest).action)().await.is_ok());
    let deletes = mock.deletes();
    assert_eq!(deletes.len(), 1);
    assert!(deletes[0].path.ends_with(&BANNED.to_string()));
    mock.shutdown().await;
    db.close().await.expect("dispose fixture");
}

#[tokio::test]
async fn foreign_non_moderation_commands_remain_silent() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    for name in ["not-a-command", "rank", "rsvp", "command", "schedule"] {
        for guild in [Some(Id::new(9999)), None] {
            let mut interaction = slash(name, Some(CHANNEL), Vec::new());
            set_guild(&mut interaction, guild);
            runtime.on_interaction(&interaction).await;
        }
    }
    assert!(mock.requests().is_empty(), "router Ignore stays silent");
    mock.shutdown().await;
}

/// The inner leveling fence (legacy 7df2a95, `registerLeveling`): a foreign or
/// missing guild returns `Ok(false)` before the profile or leaderboard read.
/// The pool here is a never-used lazy connection to a closed port, so a read
/// moved ahead of the fence would fail this test instead of passing silently.
#[tokio::test]
async fn leveling_interaction_fence_precedes_any_store_read() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    let leveling = runtime.leveling();
    for (name, handler) in [
        ("rank", two_bot_core::HandlerId::Rank),
        ("leaderboard", two_bot_core::HandlerId::Leaderboard),
    ] {
        for guild in [Some(Id::new(9999)), None] {
            let mut interaction = slash(name, Some(CHANNEL), Vec::new());
            set_guild(&mut interaction, guild);
            let handled = leveling
                .handle_interaction(&interaction, handler)
                .await
                .expect("the guild fence returns before any store read");
            assert!(!handled, "{name} in guild {guild:?} is not handled");
        }
    }
    assert!(mock.requests().is_empty(), "no foreign-guild effects");
    mock.shutdown().await;
}

/// The 23 voice names that publish beside the builtins (`kick` is
/// moderation's under first-wins).
const VOICE_ONLY_NAMES: [&str; 23] = [
    "create",
    "setup",
    "ping",
    "invite",
    "textchannels",
    "access",
    "reclaim",
    "transfer",
    "logging",
    "export",
    "import",
    "position",
    "group",
    "inheritpermissions",
    "defaultlimit",
    "alwaysprivate",
    "name",
    "private",
    "public",
    "limit",
    "unlimit",
    "myroom",
    "room-access-inspect",
];

#[tokio::test]
async fn foreign_moderation_preserves_the_router_guild_refusal() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(false, false), false, origin);
    let mut interaction = slash("ban", Some(CHANNEL), Vec::new());
    set_guild(&mut interaction, Some(Id::new(9999)));
    runtime.on_interaction(&interaction).await;
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 1);
    let reply: serde_json::Value = serde_json::from_slice(&callbacks[0].body).unwrap();
    assert_eq!(reply["type"], 4);
    assert_eq!(reply["data"]["flags"], 64);
    assert_eq!(
        reply["data"]["content"],
        RouterRefusal::GuildRestricted.message()
    );
    assert_eq!(mock.requests().len(), 1, "no foreign-guild effects");
    mock.shutdown().await;
}

#[tokio::test]
async fn expired_gateway_receipt_starts_no_shared_slash_callback_or_store_work() {
    use leveling_ack_ordering_acceptance_tests::{pending_pool, runtime_with_pool, FakePg};
    use two_bot_discord::executor::RECEIPT_ADMISSION_BUDGET_MS;

    let pg = FakePg::start().await;
    let (mock, origin) = MockRest::start(vec![400]).await;
    let runtime = runtime_with_pool(pending_pool(&pg.url()), origin);
    let status = option("status", CommandOptionValue::SubCommand(Vec::new()));
    let event = interaction_event(slash("privacy", Some(CHANNEL), vec![status]));
    let expired = Instant::now() - Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
    let worker = preview_callback_acceptance::dispatch_worker(|| {
        assert!(runtime.dispatch_received(&event, true, expired, "2026-01-01T00:00:00Z"));
    });
    worker.await.expect("expired slash worker completed");

    assert_eq!(runtime.executor().requests(), 0);
    assert!(mock.requests().is_empty());
    assert_eq!(pg.connects(), 0);
    pg.shutdown().await;
    mock.shutdown().await;
}

#[tokio::test]
async fn shared_defer_slash_busy_and_router_refusals_use_gateway_receipt() {
    use crate::interaction_admission::{BUSY_REPLY, PER_USER_IN_FLIGHT};
    use two_bot_discord::executor::RECEIPT_ADMISSION_BUDGET_MS;

    let (mock, origin) = MockRest::start(vec![204, 204]).await;
    let runtime = runtime_without_db(gates(false, false), false, origin);
    let expired = Instant::now() - Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
    let dispatch = async |event: &Event, received, admitted| {
        preview_callback_acceptance::dispatch_worker(|| {
            assert_eq!(
                runtime.dispatch_received(event, true, received, "2026-01-01T00:00:00Z"),
                admitted
            );
        })
        .await
        .expect("busy or refusal worker completed");
    };
    let disabled = interaction_event(slash("sticky", Some(CHANNEL), Vec::new()));
    dispatch(&disabled, expired, true).await;
    let busy = interaction_event(slash("privacy", Some(CHANNEL), Vec::new()));
    let slots: Vec<_> = (0..PER_USER_IN_FLIGHT)
        .map(|_| runtime.acquire_user_slot_for_test(88).expect("member slot"))
        .collect();
    dispatch(&busy, expired, false).await;
    assert_eq!(runtime.executor().requests(), 0);
    assert!(mock.requests().is_empty());

    dispatch(&busy, Instant::now(), false).await;
    drop(slots);
    dispatch(&disabled, Instant::now(), true).await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let expected = [BUSY_REPLY, AUTOMATIONS_DISABLED_REPLY];
    for (request, copy) in requests.iter().zip(expected) {
        let reply = callback_json(request);
        assert_eq!(reply["type"], 4);
        assert_eq!(reply["data"]["flags"], 64);
        let content = reply["data"]["content"].as_str().expect("reply text");
        assert!(content.starts_with(copy));
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn dispatch_remaining_ready_mismatch_keeps_boot_pin_unarmed() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(false, false), false, origin);
    runtime.set_identity(0, 2222);
    runtime.dispatch_remaining(&ready());
    assert_eq!(runtime.test_interactions().test_application_id(), 2222);
    assert_eq!(runtime.test_interactions().test_bot_user_id(), 0);
    assert!(mock.requests().is_empty(), "no registry or identity HTTP");
    let mut matching = ready();
    if let Event::Ready(ref mut ready) = matching {
        ready.application.id = Id::new(2222);
        ready.user.id = Id::new(2222);
    }
    runtime.dispatch_remaining(&matching);
    assert_eq!(runtime.test_interactions().test_application_id(), 2222);
    assert_eq!(runtime.test_interactions().test_bot_user_id(), 2222);
    assert!(mock.requests().is_empty(), "no registry or identity HTTP");
    mock.shutdown().await;
}

fn callback_json(request: &RestRequest) -> serde_json::Value {
    serde_json::from_slice(&request.body).expect("callback body")
}

#[tokio::test]
async fn saturated_interaction_lane_still_answers_a_moderator_command() {
    let (mock, origin) = MockRest::start_script(held_callbacks(16)).await;
    let runtime = runtime_without_db(gates(false, false), false, origin);
    let _guard = runtime.dispatch_guard();
    for member in 1..=16 {
        assert!(runtime.dispatch(&open_command(member)));
    }
    assert!(
        !runtime.dispatch(&open_command(17)),
        "the shared lane is full for open commands"
    );

    assert!(
        runtime.dispatch(&moderator_command(900)),
        "the reserved lane admits a permitted moderator"
    );
    wait_for(
        || {
            mock.requests()
                .iter()
                .any(|r| r.path.contains("/token-900/"))
        },
        "moderator callback",
    )
    .await;
    let moderator = mock
        .requests()
        .into_iter()
        .find(|r| r.path.contains("/token-900/"))
        .expect("moderator callback");
    let reply = callback_json(&moderator);
    assert_eq!(reply["type"], 4);
    assert_eq!(
        reply["data"]["content"],
        format!(
            "{}\n-# Ref: {}",
            RouterRefusal::ModerationDisabled.message(),
            two_bot_core::reference::Reference::from_snowflake(900)
        ),
        "the router, not admission, answered the command"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn reserved_lane_is_not_reachable_without_the_permission() {
    let (mock, origin) = MockRest::start_script(held_callbacks(16)).await;
    let runtime = runtime_without_db(gates(false, false), false, origin);
    let _guard = runtime.dispatch_guard();
    for member in 1..=16 {
        assert!(runtime.dispatch(&open_command(member)));
    }
    let impostor = interaction_event(from_member(
        slash("timeout", Some(CHANNEL), Vec::new()),
        901,
        Permissions::SEND_MESSAGES,
    ));
    assert!(
        !runtime.dispatch(&impostor),
        "naming a moderation command is not enough"
    );
    wait_for(
        || {
            mock.requests()
                .iter()
                .any(|r| r.path.contains("/token-901/"))
        },
        "busy callback",
    )
    .await;
    let request = mock
        .requests()
        .into_iter()
        .find(|r| r.path.contains("/token-901/"))
        .expect("callback");
    let reply = callback_json(&request);
    crate::interaction_admission::assert_busy_reply(&request.path, &reply["data"]["content"]);
    mock.shutdown().await;
}

#[tokio::test]
async fn lfg_sticky_and_feed_routes_coexist_without_db() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    runtime.set_identity(1111, 1111);

    for (index, (name, channel, permissions, expected)) in [
        (
            "lfg",
            Some(CHANNEL),
            Permissions::MANAGE_EVENTS,
            "Missing title option.",
        ),
        (
            "lfg-close",
            Some(CHANNEL),
            Permissions::MANAGE_EVENTS,
            "Missing id option.",
        ),
        (
            "lfg-edit",
            Some(CHANNEL),
            Permissions::MANAGE_EVENTS,
            "Missing id option.",
        ),
        (
            "sticky",
            None,
            Permissions::MANAGE_GUILD,
            "This command only works in a channel.",
        ),
        (
            "sticky-remove",
            None,
            Permissions::MANAGE_GUILD,
            "This command only works in a channel.",
        ),
        (
            "feed-add",
            Some(CHANNEL),
            Permissions::MANAGE_GUILD,
            "Missing kind. Use /feed-add kind:rss source:<https-url>.",
        ),
        (
            "feed-remove",
            Some(CHANNEL),
            Permissions::MANAGE_GUILD,
            "Missing id. Use /feed-remove id:<relay-id>.",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut interaction = slash(name, channel, Vec::new());
        interaction.id = Id::new(7000 + index as u64);
        interaction.member.as_mut().unwrap().permissions = Some(permissions);
        tokio::time::timeout(Duration::from_secs(2), runtime.on_interaction(&interaction))
            .await
            .expect("validation must finish without waiting for the lazy pool");

        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            2 * (index + 1),
            "only defer and edit for {name}"
        );
        let callback = &requests[2 * index];
        assert_eq!(callback.method, "POST");
        assert_eq!(
            callback.path,
            format!(
                "/api/v10/interactions/{}/sticky-test-token/callback",
                interaction.id
            )
        );
        let acknowledgement: serde_json::Value = serde_json::from_slice(&callback.body).unwrap();
        assert_eq!(
            acknowledgement["type"], 5,
            "one deferred callback for {name}"
        );
        assert_eq!(acknowledgement["data"]["flags"], 64);
        let edit = &requests[2 * index + 1];
        assert_eq!(edit.method, "PATCH");
        assert_eq!(
            edit.path,
            "/api/v10/webhooks/1111/sticky-test-token/messages/@original"
        );
        let reply: serde_json::Value = serde_json::from_slice(&edit.body).unwrap();
        assert_eq!(reply["content"], expected, "correct feature owns {name}");
        assert_eq!(reply["allowed_mentions"]["parse"], serde_json::json!([]));
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn lfg_commands_preserve_manage_events_and_disabled_refusals() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    for (announcements, permissions, expected) in [
        (true, Some(Permissions::empty()), MANAGE_EVENTS_REQUIRED),
        (
            true,
            Some(Permissions::MANAGE_GUILD),
            MANAGE_EVENTS_REQUIRED,
        ),
        (true, None, MANAGE_EVENTS_REQUIRED),
        (
            false,
            Some(Permissions::MANAGE_EVENTS),
            ANNOUNCEMENTS_DISABLED_REPLY,
        ),
    ] {
        let runtime = runtime_without_db(gates(true, announcements), true, origin.clone());
        runtime.set_identity(1111, 1111);
        for name in ["lfg", "lfg-close", "lfg-edit"] {
            let mut interaction = slash(name, Some(CHANNEL), Vec::new());
            interaction.member.as_mut().unwrap().permissions = permissions;
            let before = mock.requests().len();
            runtime.on_interaction(&interaction).await;
            let requests = mock.requests();
            assert_eq!(requests.len(), before + 1, "one refusal, no defer/effects");
            let callback = requests.last().unwrap();
            assert_eq!(callback.method, "POST");
            assert_eq!(
                callback.path,
                "/api/v10/interactions/7/sticky-test-token/callback"
            );
            let reply: serde_json::Value = serde_json::from_slice(&callback.body).unwrap();
            assert_eq!(reply["type"], 4);
            assert_eq!(reply["data"]["flags"], 64);
            assert_eq!(
                reply["data"]["content"], expected,
                "router refusal for {name}"
            );
        }
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn ordinary_member_lfg_select_reaches_the_feature_before_db() {
    for values in [Vec::new(), vec!["tank".to_owned(), "dps".to_owned()]] {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = runtime_without_db(gates(true, true), true, origin);
        runtime.set_identity(1111, 1111);
        let interaction = lfg_select(values);
        tokio::time::timeout(Duration::from_secs(2), runtime.on_interaction(&interaction))
            .await
            .expect("invalid select must not wait for the lazy pool");
        assert_eq!(mock.deferred_reply()["content"], "Choose one LFG role.");
        assert_eq!(
            mock.requests().len(),
            2,
            "one defer, one completion; no effects"
        );
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn production_build_requires_authoritative_custom_rows_before_full_publication() {
    let expected_names: Vec<String> = router_with_commands(gates(true, true))
        .publish_set(&[])
        .expect("complete registry")
        .into_iter()
        .map(|command| command.name)
        .collect();
    for custom_commands in [None, Some(Vec::new())] {
        let has_authoritative_rows = custom_commands.is_some();
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        pool.close().await;
        let executor = executor_at(origin);
        let leveling = two_bot_discord::LevelingRuntime::new(
            pool.clone(),
            Arc::new(executor.clone()),
            GUILD,
            two_bot_core::OnboardingGates {
                mode: two_bot_core::OnboardingMode::Legacy,
                dry_run: false,
            },
        );
        let runtime = CommandRuntime::build(
            pool,
            executor,
            router_with_commands(gates(true, true)),
            None,
            leveling,
            GUILD,
            custom_commands,
            None,
            None,
        );
        runtime.set_identity(1111, 1111);
        runtime.publish_registry(Some(1111)).await;
        let requests = mock.requests();
        if has_authoritative_rows {
            assert_eq!(requests.len(), 1, "one full replacement");
            assert_eq!(requests[0].method, "PUT");
            assert_eq!(
                requests[0].path,
                "/api/v10/applications/1111/guilds/2222/commands"
            );
            let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            let names: Vec<String> = body
                .as_array()
                .expect("command array")
                .iter()
                .map(|command| command["name"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(
                names, expected_names,
                "publish every gated builtin, not LFG-only"
            );
            for name in [
                "lfg",
                "lfg-close",
                "lfg-edit",
                "sticky",
                "sticky-remove",
                "feed-add",
                "feed-remove",
                "feed-list",
            ] {
                assert!(
                    names.iter().any(|published| published == name),
                    "missing {name}"
                );
            }
        } else {
            assert!(
                requests.is_empty(),
                "unavailable custom store must not replace the registry"
            );
        }
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn foreign_application_interactions_never_reach_a_feature() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    runtime.set_identity(1111, 1111);
    for name in ["lfg", "lfg-close", "lfg-edit", "sticky", "feed-add"] {
        let mut interaction = slash(name, Some(CHANNEL), Vec::new());
        interaction.application_id = Id::new(9999);
        interaction.member.as_mut().unwrap().permissions =
            Some(Permissions::MANAGE_EVENTS | Permissions::MANAGE_GUILD);
        runtime.on_interaction(&interaction).await;
    }
    let mut interaction = lfg_select(Vec::new());
    interaction.application_id = Id::new(9999);
    runtime.on_interaction(&interaction).await;
    assert!(
        mock.requests().is_empty(),
        "application fence precedes all execution"
    );
    mock.shutdown().await;
}

#[test]
fn feed_add_options_strict_decodes_valid_and_ignores_unknown_names() {
    let interaction = slash(
        "feed-add",
        Some(CHANNEL),
        vec![
            option("kind", CommandOptionValue::String("rss".to_owned())),
            option(
                "source",
                CommandOptionValue::String("https://example.com/feed.xml".to_owned()),
            ),
            option("other", CommandOptionValue::Boolean(true)),
        ],
    );
    assert_eq!(
        feed_add_options_strict(&interaction),
        Ok(("rss".to_owned(), "https://example.com/feed.xml".to_owned()))
    );
}

#[test]
fn feed_remove_option_strict_decodes_valid_and_ignores_unknown_names() {
    let interaction = slash(
        "feed-remove",
        Some(CHANNEL),
        vec![
            option("id", CommandOptionValue::String("feed-1".to_owned())),
            option("other", CommandOptionValue::Boolean(true)),
        ],
    );
    assert_eq!(
        feed_remove_option_strict(&interaction),
        Ok("feed-1".to_owned())
    );
    let empty = slash(
        "feed-remove",
        Some(CHANNEL),
        vec![option("id", CommandOptionValue::String(String::new()))],
    );
    assert_eq!(feed_remove_option_strict(&empty), Ok(String::new()));
}

#[test]
fn schedule_options_strict_decodes_exact_distinct_values() {
    let interaction = slash(
        "schedule",
        Some(CHANNEL),
        vec![
            option("body", CommandOptionValue::String("hello".to_owned())),
            option("in-minutes", CommandOptionValue::Integer(30)),
            option("every-minutes", CommandOptionValue::Integer(90)),
        ],
    );
    assert_eq!(
        schedule_options_strict(&interaction),
        Ok((Some("hello".to_owned()), Some(30), Some(90)))
    );
    let reordered = slash(
        "schedule",
        Some(CHANNEL),
        vec![
            option("every-minutes", CommandOptionValue::Integer(90)),
            option("in-minutes", CommandOptionValue::Integer(30)),
            option("body", CommandOptionValue::String("hello".to_owned())),
        ],
    );
    assert_eq!(
        schedule_options_strict(&reordered),
        Ok((Some("hello".to_owned()), Some(30), Some(90)))
    );
}

#[tokio::test]
async fn feed_commands_refuse_ephemerally_while_announcements_off() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, false), true, origin);
    for name in [
        "feed-add",
        "feed-remove",
        "feed-pause",
        "feed-resume",
        "feed-list",
        "feed-inspect",
    ] {
        runtime
            .on_interaction(&slash(name, Some(CHANNEL), Vec::new()))
            .await;
    }
    let requests = mock.requests();
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 6, "one ephemeral refusal per command");
    assert_eq!(
        requests.len(),
        6,
        "no defer, no edit, no publish: {requests:?}"
    );
    for callback in &callbacks {
        let json: serde_json::Value =
            serde_json::from_slice(&callback.body).expect("callback json");
        assert_eq!(json["type"], 4);
        assert_eq!(json["data"]["content"], ANNOUNCEMENTS_DISABLED_REPLY);
        assert_eq!(json["data"]["flags"], 64, "ephemeral");
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn feed_add_without_manage_server_is_refused() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    let mut interaction = slash(
        "feed-add",
        Some(CHANNEL),
        vec![
            option("kind", CommandOptionValue::String("rss".to_owned())),
            option(
                "source",
                CommandOptionValue::String("https://example.com/feed.xml".to_owned()),
            ),
        ],
    );
    interaction.member.as_mut().unwrap().permissions = Some(Permissions::empty());
    runtime.on_interaction(&interaction).await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 1, "refusal only; no defer or mutation");
    let json: serde_json::Value = serde_json::from_slice(&requests[0].body).expect("callback json");
    assert_eq!(json["type"], 4);
    assert_eq!(json["data"]["content"], MANAGE_SERVER_REQUIRED);
    assert_eq!(json["data"]["flags"], 64);
    mock.shutdown().await;
}

fn announcements_row(guild: &str, value: serde_json::Value) -> SettingRow {
    SettingRow {
        guild_id: guild.to_owned(),
        key: ANNOUNCEMENTS_KEY.to_owned(),
        value,
        version: 1,
    }
}

#[tokio::test]
async fn feed_commands_fall_back_to_boot_when_live_row_absent_or_deleted() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    let (mut writer, live) = live_channel();
    let admitted = || slash("feed-add", Some(CHANNEL), Vec::new());
    writer.publish(&SettingsSnapshot {
        revision: 1,
        rows: vec![],
    });
    runtime
        .on_interaction_with_live(&admitted(), Some(&live))
        .await;
    writer.publish(&SettingsSnapshot {
        revision: 2,
        rows: vec![announcements_row(GUILD_S, serde_json::json!(0))],
    });
    writer.publish(&SettingsSnapshot {
        revision: 3,
        rows: vec![],
    });
    runtime
        .on_interaction_with_live(&admitted(), Some(&live))
        .await;
    runtime.on_interaction_with_live(&admitted(), None).await;
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 3, "one defer per invocation");
    for callback in &callbacks {
        let json: serde_json::Value =
            serde_json::from_slice(&callback.body).expect("callback json");
        assert_eq!(json["type"], 5, "deferred, not refused");
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn feed_commands_ignore_live_rows_for_other_guilds() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    let (mut writer, live) = live_channel();
    writer.publish(&SettingsSnapshot {
        revision: 1,
        rows: vec![announcements_row("other-guild", serde_json::json!(0))],
    });
    runtime
        .on_interaction_with_live(&slash("feed-add", Some(CHANNEL), Vec::new()), Some(&live))
        .await;
    writer.publish(&SettingsSnapshot {
        revision: 2,
        rows: vec![
            announcements_row(GUILD_S, serde_json::json!(0)),
            announcements_row("other-guild", serde_json::json!(1)),
        ],
    });
    runtime
        .on_interaction_with_live(&slash("feed-list", Some(CHANNEL), Vec::new()), Some(&live))
        .await;
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 2, "one answer per invocation");
    let first: serde_json::Value =
        serde_json::from_slice(&callbacks[0].body).expect("callback json");
    assert_eq!(first["type"], 5, "foreign row executes");
    let second: serde_json::Value =
        serde_json::from_slice(&callbacks[1].body).expect("callback json");
    assert_eq!(second["type"], 4, "own row refuses");
    assert_eq!(
        second["data"]["content"], ANNOUNCEMENTS_DISABLED_REPLY,
        "refusal names the host setting"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn schedule_without_manage_server_is_refused() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    let mut interaction = slash(
        "schedule",
        Some(CHANNEL),
        vec![
            option("body", CommandOptionValue::String("hello".to_owned())),
            option("in-minutes", CommandOptionValue::Integer(30)),
        ],
    );
    interaction.member.as_mut().unwrap().permissions = Some(Permissions::empty());
    runtime.on_interaction(&interaction).await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 1, "refusal only; no defer or mutation");
    let json: serde_json::Value = serde_json::from_slice(&requests[0].body).expect("callback json");
    assert_eq!(json["type"], 4);
    assert_eq!(json["data"]["content"], MANAGE_SERVER_REQUIRED);
    assert_eq!(json["data"]["flags"], 64);
    mock.shutdown().await;
}

#[tokio::test]
async fn schedule_commands_from_other_guilds_are_silent() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    for name in ["schedule", "schedule-remove", "schedule-list"] {
        let mut interaction = slash(name, Some(CHANNEL), Vec::new());
        set_guild(&mut interaction, Some(Id::new(9999)));
        runtime.on_interaction(&interaction).await;
    }
    assert!(
        mock.requests().is_empty(),
        "wrong-guild interactions get silence, not a refusal"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn feed_add_with_non_https_source_replies_ssrf_guard_error() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    runtime
        .on_interaction(&slash(
            "feed-add",
            Some(CHANNEL),
            vec![
                option("kind", CommandOptionValue::String("rss".to_owned())),
                option(
                    "source",
                    CommandOptionValue::String("http://169.254.169.254/latest".to_owned()),
                ),
            ],
        ))
        .await;
    assert_eq!(
        mock.deferred_reply()["content"],
        "Feed source must be an HTTPS URL on port 443, without credentials, and at most 2048 bytes."
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn feed_add_wrong_typed_source_names_the_option_at_dispatch() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    runtime
        .on_interaction(&slash(
            "feed-add",
            Some(CHANNEL),
            vec![
                option("kind", CommandOptionValue::String("rss".to_owned())),
                option("source", CommandOptionValue::Integer(7)),
            ],
        ))
        .await;
    assert_eq!(
        mock.deferred_reply()["content"],
        "Invalid source. Use /feed-add kind:rss source:<https-url>."
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn ready_publish_carries_the_voice_set_only_while_voice_is_live() {
    for (voice, assistant) in [(false, true), (true, false), (true, true)] {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = runtime_without_db(
            RouterGates {
                voice,
                voice_assistant: assistant,
                ..gates(true, true)
            },
            true,
            origin,
        );
        runtime.dispatch(&ready());
        wait_for(
            || mock.requests().iter().any(|r| r.method == "PUT"),
            "registry publish PUT",
        )
        .await;
        let puts: Vec<_> = mock
            .requests()
            .into_iter()
            .filter(|r| r.method == "PUT")
            .collect();
        assert_eq!(puts.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&puts[0].body).expect("publish body");
        let names: Vec<&str> = body
            .as_array()
            .expect("command array")
            .iter()
            .map(|command| command["name"].as_str().expect("name"))
            .collect();
        for name in VOICE_ONLY_NAMES {
            assert_eq!(
                names.contains(&name),
                voice,
                "/{name} publishes iff voice is live (voice={voice})"
            );
        }
        assert!(
            !names.contains(&"templateassistant"),
            "/templateassistant stays unpublished until its slice lands (voice={voice} assistant={assistant})"
        );
        if voice {
            let import = body
                .as_array()
                .unwrap()
                .iter()
                .find(|command| command["name"] == "import")
                .unwrap();
            assert_eq!(
                import["options"][0]["type"], 11,
                "upload stays an attachment"
            );
        }
        for expected in [
            "rank",
            "leaderboard",
            "game-mix",
            "sticky",
            "rsvp",
            "feed-list",
        ] {
            assert!(names.contains(&expected), "{expected} must still publish");
        }
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn staging_preview_survives_both_runtime_registry_publishers(
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use two_bot_core::automod_runtime::STAGING_GUILD_ID;
    use two_bot_core::custom_command_store::put_command;
    use two_bot_core::custom_commands::StoredCommand;

    let url = std::env::var("TWO_TEST_DATABASE_URL")?;
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await?;
    let pool = db.pool().clone();
    let proof = tokio::spawn(async move {
        let guild = STAGING_GUILD_ID.parse()?;
        put_command(
            &pool,
            &StoredCommand {
                guild_id: STAGING_GUILD_ID.to_owned(),
                name: "registry-test".to_owned(),
                description: "Saved command".to_owned(),
                template: "Saved response".to_owned(),
                text_trigger: None,
                enabled: true,
            },
            "66",
            "67",
            "2026-10-01T00:00:00Z",
            "2026-10-01T00:00:00Z",
        )
        .await?;
        let (mock, origin) = MockRest::start(Vec::new()).await;
        for persisted in [false, true] {
            let executor = executor_at(origin.clone());
            let runtime = CommandRuntime::new(
                pool.clone(),
                executor.clone(),
                router_with_commands(RouterGates {
                    configured_guild: Some(guild),
                    moderation: true,
                    ..gates(true, false)
                }),
                guild,
                true,
            );
            let vars = [
                ("TWO_AUTOMOD".into(), "1".into()),
                ("TWO_OWEN_USER_ID".into(), "123456789012345678".into()),
                ("TWO_AUTOMATIONS".into(), "1".into()),
            ]
            .into();
            if persisted {
                runtime.initialize_custom_commands_for_test(
                    crate::gateway_commands::GatewayCommandConfig::from_map_for_activation(
                        guild, &vars, true,
                    )?,
                );
            }
            runtime
                .publish_registry_checked(Some(1111))
                .await
                .expect("default-dark guild replacement succeeds");
            let activation =
                crate::automod_gateway::resolve(&vars, guild)?.expect("active staging AutoMod");
            runtime.set_automod(crate::automod_gateway::build(
                activation,
                pool.clone(),
                executor,
            ));
            runtime
                .publish_registry_checked(Some(1111))
                .await
                .expect("guild replacement succeeds");
        }
        let requests = mock.requests();
        let expected = [(false, false), (false, true), (true, false), (true, true)];
        assert_eq!(requests.len(), expected.len());
        for (request, (persisted, active)) in requests.iter().zip(expected) {
            assert_eq!(request.method, "PUT");
            assert_eq!(
                request.path,
                format!("/api/v10/applications/1111/guilds/{guild}/commands")
            );
            let body: serde_json::Value = serde_json::from_slice(&request.body)?;
            let defs = body.as_array().expect("full guild registry");
            assert_eq!(
                defs.iter()
                    .filter(|def| def["name"] == "automod-preview")
                    .count(),
                if active { 1 } else { 0 }
            );
            assert_eq!(
                defs.iter().any(|def| def["name"] == "registry-test"),
                persisted
            );
        }
        mock.shutdown().await;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await;
    db.close().await?;
    proof??;
    Ok(())
}

#[tokio::test]
async fn shared_runtime_routes_leveling_once_with_legacy_visibility_and_guild_fence() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database; no credential fallback");
    sqlx::query(two_bot_testsupport::KNOWN_HIDES)
        .bind(GUILD_S)
        .execute(db.pool())
        .await
        .expect("known website hides");
    let (mock, origin) = MockRest::start(vec![204, 200, 204, 200, 204, 200, 204, 200]).await;
    let executor = ActionExecutor::with_proxy("mock-only-token".into(), Some(origin)).unwrap();
    let runtime = CommandRuntime::new(
        db.pool().clone(),
        executor,
        router_with_commands(gates(false, false)),
        GUILD,
        false,
    );
    let pipeline = two_bot_discord::OrderedLevelingPipeline::new(
        two_bot_core::MemStore::new(),
        Some(runtime.leveling()),
    );
    let rank = slash("rank", Some(CHANNEL), Vec::new());
    let mut value = serde_json::to_value(&rank).unwrap();
    value["data"]["options"] = serde_json::json!([{"name":"member","type":6,"value":"88"}]);
    let mut target = user(88, false);
    target.global_name = Some("Target member".into());
    value["data"]["resolved"] = serde_json::json!({"users":{"88":target}});
    let optional_rank: Interaction = serde_json::from_value(value).unwrap();
    let leaderboard = slash("leaderboard", Some(CHANNEL), Vec::new());
    for interaction in [&rank, &optional_rank, &leaderboard] {
        let event = Event::InteractionCreate(Box::new(InteractionCreate(interaction.clone())));
        assert!(pipeline.handle(&event).await.unwrap().is_empty());
        runtime.on_interaction(interaction).await;
    }
    let season = two_bot_core::leveling::season_id_for_ms(now_millis_for_test());
    for member in 77..89 {
        sqlx::query("INSERT INTO member_season_xp (guild_id,season_id,member_id,seasonal_xp,updated_at) VALUES ($1,$2,$3,$4,NOW())")
            .bind(GUILD_S).bind(&season).bind(member.to_string()).bind(i64::from(member))
            .execute(db.pool()).await.unwrap();
    }
    runtime.on_interaction(&leaderboard).await;
    for name in ["rank", "leaderboard"] {
        let mut foreign = slash(name, Some(CHANNEL), Vec::new());
        set_guild(&mut foreign, Some(Id::new(9999)));
        runtime.on_interaction(&foreign).await;
    }
    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        8,
        "exactly one defer plus one completion edit per accepted command"
    );
    let callbacks: Vec<&RestRequest> = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/callback"))
        .collect();
    let edits: Vec<&RestRequest> = requests
        .iter()
        .filter(|r| r.method == "PATCH" && r.path.ends_with("/messages/@original"))
        .collect();
    assert_eq!(callbacks.len(), 4, "one acknowledgement per command");
    assert_eq!(edits.len(), 4, "one completion edit per command");
    let defers: Vec<serde_json::Value> = callbacks
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    for defer in &defers {
        assert_eq!(defer["type"], 5, "leveling acknowledges with a defer");
    }
    for defer in &defers[..2] {
        assert_eq!(defer["data"]["flags"], 64, "rank defers ephemerally");
    }
    for defer in &defers[2..] {
        assert_ne!(defer["data"]["flags"], 64, "leaderboard defers publicly");
    }
    let replies: Vec<serde_json::Value> = edits
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    for (reply, name) in replies[..2].iter().zip(["member", "Target member"]) {
        assert_eq!(
            reply["content"],
            two_bot_core::leveling::rank_text(name, 0, None, 0, 0)
        );
    }
    assert_eq!(
        replies[2]["content"],
        two_bot_core::leveling::leaderboard_reply_for_season(&[], &season).content
    );
    for reply in &replies {
        assert_eq!(
            reply["allowed_mentions"]["parse"],
            serde_json::json!([]),
            "every completion edit suppresses mentions"
        );
    }
    assert_eq!(
        replies[3]["content"].as_str().unwrap().lines().count(),
        11,
        "no invented paging on the completed board"
    );
    assert!(!replies[3]["content"].as_str().unwrap().contains("<@77>"));
    drop(pipeline);
    drop(runtime);
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}

struct TestDb {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl TestDb {
    async fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let url = std::env::var("TWO_GATEWAY_TEST_DATABASE_URL")
            .expect("set the dedicated test URL; runtime DATABASE_URL is never used");
        let ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
        let host = match url.as_str() {
            "postgres://agent_test:@agent-testdb:5432/agent_test" => "agent-testdb",
            "postgresql://agent_test@localhost:5432/agent_test" if ci => "localhost",
            _ => panic!("non-test database refused"),
        };
        assert!(std::env::var_os("PGOPTIONS").is_none());
        let options = PgConnectOptions::new_without_pgpass()
            .host(host)
            .port(5432)
            .username("agent_test")
            .password("")
            .database("agent_test")
            .ssl_mode(PgSslMode::Disable);
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .expect("agent test database");
        let schema = format!(
            "sticky_test_{}_{}_{}",
            std::process::id(),
            now_millis_for_test(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        assert!(schema
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .expect("create isolated schema");
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.options([("search_path", schema.clone())]))
            .await
            .expect("scoped test pool");
        sqlx::migrate!("../cutover/migrations")
            .run(&pool)
            .await
            .expect("migrations");
        Self {
            pool,
            admin,
            schema,
        }
    }

    async fn close(self) {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .expect("drop own test schema");
        self.admin.close().await;
    }

    /// Seed a sticky row directly so `last_message_id`/`last_posted_at` are
    /// controlled (`put_sticky` cannot express "previously posted").
    async fn seed(
        &self,
        last_message_id: Option<&str>,
        last_posted_ago_ms: i64,
        debounce_seconds: i32,
    ) {
        let now = now_millis_for_test();
        let posted_at = last_message_id.map(|_| now - last_posted_ago_ms);
        sqlx::query(
            "INSERT INTO sticky_messages
               (guild_id, channel_id, body, debounce_seconds, enabled,
                last_message_id, last_posted_at,
                created_by, created_at, updated_by, updated_at)
             VALUES ($1, $2, 'remember this', $3, TRUE, $4,
                     to_timestamp($5::DOUBLE PRECISION / 1000.0),
                     '77', to_timestamp($6::DOUBLE PRECISION / 1000.0),
                     '77', to_timestamp($6::DOUBLE PRECISION / 1000.0))",
        )
        .bind(GUILD_S)
        .bind(CHANNEL_S)
        .bind(debounce_seconds)
        .bind(last_message_id)
        .bind(posted_at)
        .bind(now)
        .execute(&self.pool)
        .await
        .expect("seed sticky");
    }

    async fn row(&self) -> Option<(String, Option<String>, Option<String>)> {
        sqlx::query_as(
            "SELECT body, last_message_id, claim_token FROM sticky_messages
              WHERE guild_id = $1 AND channel_id = $2",
        )
        .bind(GUILD_S)
        .bind(CHANNEL_S)
        .fetch_optional(&self.pool)
        .await
        .expect("sticky row")
    }

    async fn audits(&self) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT action, outcome FROM automation_audit_log
              WHERE guild_id = $1 ORDER BY created_at, id",
        )
        .bind(GUILD_S)
        .fetch_all(&self.pool)
        .await
        .expect("audit rows")
    }

    /// Seed a feed relay directly (other-guild isolation rows, missing-id
    /// targets) without going through the command path under test.
    async fn seed_feed(&self, guild_id: &str, id: &str, kind: &str) {
        sqlx::query(
            "INSERT INTO feed_relays
               (id, guild_id, channel_id, kind, source, created_by, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, '77',
                     clock_timestamp(), clock_timestamp())",
        )
        .bind(id)
        .bind(guild_id)
        .bind(CHANNEL_S)
        .bind(kind)
        .bind(format!("https://example.com/{id}.xml"))
        .execute(&self.pool)
        .await
        .expect("seed feed relay");
    }

    /// (id, guild_id, channel_id, kind, source) for this guild's relays.
    async fn feed_rows(&self) -> Vec<(String, String, String, String, String)> {
        sqlx::query_as(
            "SELECT id, guild_id, channel_id, kind, source FROM feed_relays
              WHERE guild_id = $1 ORDER BY created_at, id",
        )
        .bind(GUILD_S)
        .fetch_all(&self.pool)
        .await
        .expect("feed relay rows")
    }

    /// (action, target_key, outcome) from the shared announcements audit log.
    async fn feed_audits(&self) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT action, target_key, outcome FROM announcements_audit_log
              WHERE guild_id = $1 ORDER BY created_at, id",
        )
        .bind(GUILD_S)
        .fetch_all(&self.pool)
        .await
        .expect("announcement audit rows")
    }

    /// Seed a scheduled message directly (other-guild isolation rows,
    /// extra-id targets for ambiguous prefixes) without going through the
    /// command path under test.
    async fn seed_schedule(&self, guild_id: &str, id: &str) {
        sqlx::query(
            "INSERT INTO scheduled_messages
               (id, guild_id, channel_id, body, next_run_at, interval_seconds, enabled,
                created_by, created_at, updated_by, updated_at)
             VALUES ($1, $2, $3, 'remember this', '2030-01-01T00:00:00.000Z', NULL, TRUE,
                     '77', '2026-09-30T12:00:00.000Z', '77', '2026-09-30T12:00:00.000Z')",
        )
        .bind(id)
        .bind(guild_id)
        .bind(CHANNEL_S)
        .execute(&self.pool)
        .await
        .expect("seed scheduled message");
    }

    /// (id, channel_id) for this guild's scheduled messages, in list order.
    async fn schedule_rows(&self) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT id, channel_id FROM scheduled_messages
              WHERE guild_id = $1 ORDER BY next_run_at, id",
        )
        .bind(GUILD_S)
        .fetch_all(&self.pool)
        .await
        .expect("scheduled message rows")
    }

    /// (action, target_key, outcome) from the shared automation audit log.
    async fn schedule_audits(&self) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT action, target_key, outcome FROM automation_audit_log
              WHERE guild_id = $1 ORDER BY created_at, id",
        )
        .bind(GUILD_S)
        .fetch_all(&self.pool)
        .await
        .expect("automation audit rows")
    }
}

#[tokio::test]
async fn channel_sticky_and_feed_commands_share_one_runtime_and_complete_registry() {
    let db = TestDb::new().await;
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = CommandRuntime::new(
        db.pool.clone(),
        executor_at(origin),
        router_with_commands(RouterGates {
            moderation: true,
            ..gates(true, true)
        }),
        GUILD,
        true,
    );
    runtime.publish_registry(Some(1111)).await;
    let published: serde_json::Value = serde_json::from_slice(&mock.requests()[0].body).unwrap();
    let names: Vec<_> = published
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    for name in [
        "slowmode",
        "purge",
        "lockdown",
        "unlock",
        "sticky",
        "feed-list",
        "rank",
    ] {
        assert!(names.contains(&name), "complete registry includes {name}");
    }
    for (id, name) in [
        (101, "slowmode"),
        (102, "sticky-remove"),
        (103, "feed-list"),
    ] {
        let options = if name == "slowmode" {
            vec![
                option("seconds", CommandOptionValue::Integer(0)),
                option(
                    "reason",
                    CommandOptionValue::String("shared runtime test".to_owned()),
                ),
            ]
        } else {
            Vec::new()
        };
        let mut interaction = slash(name, Some(CHANNEL), options);
        interaction.id = Id::new(id);
        interaction.member.as_mut().unwrap().permissions = Some(Permissions::all());
        runtime.on_interaction(&interaction).await;
    }
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 3, "each slice owns exactly one defer");
    for callback in callbacks {
        let body: serde_json::Value = serde_json::from_slice(&callback.body).unwrap();
        assert_eq!(body["type"], 5);
        assert_eq!(body["data"]["flags"], 64);
    }
    let requests = mock.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "PATCH" && r.path.ends_with("/@original"))
            .count(),
        3
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "PATCH" && r.path.ends_with("/channels/3333"))
            .count(),
        1
    );
    let audits: Vec<(String, String)> =
        sqlx::query_as("SELECT action, outcome FROM moderation_audit")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, "moderation.slowmode");
    assert_eq!(db.audits().await.len(), 1, "sticky still audited");
    assert!(
        db.feed_audits().await.is_empty(),
        "feed-list stays read-only"
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn disabled_channel_commands_defer_audit_and_refuse_without_channel_effects() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;
    let request = slash(
        "slowmode",
        Some(CHANNEL),
        vec![
            option("seconds", CommandOptionValue::Integer(0)),
            option(
                "reason",
                CommandOptionValue::String("disabled test".to_owned()),
            ),
        ],
    );
    runtime.on_interaction(&request).await;
    let reply = mock.deferred_reply();
    assert_eq!(reply["content"], two_bot_core::MODERATION_DISABLED_REPLY);
    assert_eq!(mock.requests().len(), 2, "only defer and edit");
    let outcome: String = sqlx::query_scalar("SELECT outcome FROM moderation_audit")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(outcome, "refused");
    mock.shutdown().await;
    db.close().await;
}

async fn db_runtime(db: &TestDb, script: Vec<u16>) -> (Arc<CommandRuntime>, MockRest) {
    db_runtime_script(db, script.into_iter().map(RestResponse::status).collect()).await
}

async fn db_runtime_script(
    db: &TestDb,
    script: Vec<RestResponse>,
) -> (Arc<CommandRuntime>, MockRest) {
    let (mock, origin) = MockRest::start_script(script).await;
    let runtime = CommandRuntime::new(
        db.pool.clone(),
        executor_at(origin),
        router_with_commands(gates(true, true)),
        GUILD,
        true,
    );
    (runtime, mock)
}

#[tokio::test]
async fn failed_defer_leaves_set_and_remove_state_untouched() {
    let db = TestDb::new().await;
    db.seed(Some("8888"), 120_000, 5).await;
    let (runtime, mock) = db_runtime(&db, vec![404, 404]).await;
    for name in ["sticky", "sticky-remove"] {
        runtime
            .on_interaction(&slash(
                name,
                Some(CHANNEL),
                vec![option("body", CommandOptionValue::String("changed".into()))],
            ))
            .await;
    }
    assert_eq!(
        db.row().await,
        Some(("remember this".into(), Some("8888".into()), None))
    );
    assert!(db.audits().await.is_empty());
    assert_eq!(mock.requests().len(), 2);
    assert_eq!(mock.posts_to("/callback").await.len(), 2);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn unusable_success_receipt_retains_uncertainty_fence() {
    let db = TestDb::new().await;
    db.seed(Some("8888"), 120_000, 5).await;
    for (index, body) in [
        "{}",
        "not JSON",
        r#"{"id":null}"#,
        r#"{"id":0}"#,
        r#"{"id":""}"#,
        r#"{"id":"0"}"#,
        r#"{"id":"abc"}"#,
        r#"{"id":"18446744073709551616"}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let (runtime, mock) = db_runtime_script(
            &db,
            vec![RestResponse {
                status: 200,
                body: Some(body.into()),
                delay: Duration::ZERO,
            }],
        )
        .await;
        assert_eq!(
            runtime
                .on_message(&message(24, CHANNEL, false, Some(GUILD)))
                .await,
            ActivityOutcome::Held,
            "{body}"
        );
        let (remembered, last_id, claim) = db.row().await.expect("row retained");
        assert_eq!(remembered, "remember this", "{body}");
        assert_eq!(last_id.as_deref(), Some("8888"), "{body}");
        assert!(
            claim.is_some(),
            "uncertain delivery keeps the fence for {body}"
        );
        assert_eq!(
            mock.posts_to("/messages").await.len(),
            usize::from(index == 0),
            "{body}"
        );
        assert!(mock.deletes().is_empty(), "no retirement for {body}");
        mock.shutdown().await;
    }
    assert_eq!(
        db.audits().await,
        vec![("sticky.run".to_owned(), "post_failed".to_owned())],
        "only the first attempt audits; fenced holds stay silent"
    );
    assert!(
        store::claim_sticky_post(
            &db.pool,
            GUILD_S,
            CHANNEL_S,
            "lease-probe",
            now_millis_for_test() + 120_000,
        )
        .await
        .expect("lease probe")
        .is_none(),
        "uncertainty survives lease expiry"
    );
    let (runtime, mock) = db_runtime(&db, vec![]).await;
    assert_eq!(
        runtime
            .on_message(&message(25, CHANNEL, false, Some(GUILD)))
            .await,
        ActivityOutcome::Held
    );
    assert!(
        mock.posts_to("/messages").await.is_empty(),
        "fenced channel sends no duplicate"
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn burst_coalesces_to_one_repost_and_retires_previous() {
    let db = TestDb::new().await;
    db.seed(Some("8000000000000000001"), 120_000, 5).await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    let outcomes = futures_util::future::join_all((0..3).map(|i| {
        let runtime = runtime.clone();
        async move {
            runtime
                .on_message(&message(10 + i, CHANNEL, false, Some(GUILD)))
                .await
        }
    }))
    .await;
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| **o == ActivityOutcome::Reposted)
            .count(),
        1,
        "exactly one repost: {outcomes:?}"
    );

    let posts = mock.posts_to("/messages").await;
    assert_eq!(posts.len(), 1, "one re-post: {:?}", mock.requests());
    let posted: serde_json::Value = serde_json::from_slice(&posts[0].body).expect("post body");
    assert_eq!(posted["content"], "remember this");
    assert_eq!(posted["enforce_nonce"], true, "nonce dedupe rides along");

    let deletes = mock.deletes();
    assert_eq!(deletes.len(), 1);
    assert_eq!(
        deletes[0].path,
        "/api/v10/channels/3333/messages/8000000000000000001"
    );

    let (body, last_id, claim) = db.row().await.expect("row exists");
    assert_eq!(body, "remember this");
    assert_eq!(last_id.as_deref(), Some("9000000000000000000"));
    assert_eq!(claim, None, "record releases the claim");

    assert_eq!(
        db.audits().await,
        vec![("sticky.run".to_owned(), "ok".to_owned())]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn held_claim_blocks_the_second_attempt() {
    let db = TestDb::new().await;
    db.seed(Some("8000000000000000002"), 120_000, 5).await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    let grant = store::claim_sticky_post(
        &db.pool,
        GUILD_S,
        CHANNEL_S,
        "foreign-claim",
        now_millis_for_test(),
    )
    .await
    .expect("claim")
    .expect("claim granted");
    assert_eq!(grant.body, "remember this");

    let outcome = runtime
        .on_message(&message(20, CHANNEL, false, Some(GUILD)))
        .await;
    assert_eq!(outcome, ActivityOutcome::Held);
    assert!(mock.posts_to("/messages").await.is_empty());
    assert!(db.audits().await.is_empty(), "held writes no audit row");
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn debounce_window_holds_the_repost() {
    let db = TestDb::new().await;
    db.seed(Some("8000000000000000003"), 1_000, 5).await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    let outcome = runtime
        .on_message(&message(21, CHANNEL, false, Some(GUILD)))
        .await;
    assert_eq!(outcome, ActivityOutcome::Held);
    assert!(mock.requests().is_empty());
    assert!(db.audits().await.is_empty());
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn post_transport_failure_retains_uncertainty_fence() {
    let db = TestDb::new().await;
    db.seed(Some("8000000000000000004"), 120_000, 5).await;
    let (runtime, mock) = db_runtime(&db, vec![500]).await;

    let outcome = runtime
        .on_message(&message(22, CHANNEL, false, Some(GUILD)))
        .await;
    assert_eq!(outcome, ActivityOutcome::Held);
    assert_eq!(
        db.audits().await,
        vec![("sticky.run".to_owned(), "post_failed".to_owned())]
    );
    let (_, last_id, claim) = db.row().await.expect("row exists");
    assert_eq!(last_id.as_deref(), Some("8000000000000000004"), "unchanged");
    assert!(claim.is_some(), "ambiguous 500 keeps the fence");

    let outcome = runtime
        .on_message(&message(23, CHANNEL, false, Some(GUILD)))
        .await;
    assert_eq!(outcome, ActivityOutcome::Held);
    assert_eq!(
        mock.posts_to("/messages").await.len(),
        1,
        "failed attempt only; no retry while fenced"
    );
    assert_eq!(
        db.audits().await.len(),
        1,
        "fenced hold audits nothing more"
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn completion_db_failure_audits_post_failed_and_preserves_newer_claim() {
    let db = TestDb::new().await;
    db.seed(Some("8000000000000000012"), 120_000, 5).await;
    sqlx::query(
        "CREATE OR REPLACE FUNCTION sticky_test_fail_orphan() RETURNS trigger AS $$
         BEGIN
           IF NEW.last_message_id = '9000000000000000000' THEN
             RAISE EXCEPTION 'scoped completion-only failure';
           END IF;
           RETURN NEW;
         END;
         $$ LANGUAGE plpgsql",
    )
    .execute(&db.pool)
    .await
    .expect("install fault function");
    sqlx::query("DROP TRIGGER IF EXISTS sticky_test_fail_orphan_trg ON sticky_messages")
        .execute(&db.pool)
        .await
        .expect("drop stale fault trigger");
    sqlx::query(
        "CREATE TRIGGER sticky_test_fail_orphan_trg
           BEFORE UPDATE ON sticky_messages FOR EACH ROW
           EXECUTE FUNCTION sticky_test_fail_orphan()",
    )
    .execute(&db.pool)
    .await
    .expect("install fault trigger");

    let (runtime, mock) = db_runtime(&db, Vec::new()).await;
    let outcome = runtime
        .on_message(&message(32, CHANNEL, false, Some(GUILD)))
        .await;
    assert_eq!(outcome, ActivityOutcome::Held);
    assert_eq!(
        db.audits().await,
        vec![("sticky.run".to_owned(), "post_failed".to_owned())],
    );
    let deletes = mock.deletes();
    assert_eq!(deletes.len(), 1, "orphan cleaned up: {deletes:?}");
    assert_eq!(
        deletes[0].path,
        "/api/v10/channels/3333/messages/9000000000000000000",
    );
    let (body, last_id, claim) = db.row().await.expect("row exists");
    assert_eq!(body, "remember this");
    assert_eq!(
        last_id.as_deref(),
        Some("8000000000000000012"),
        "failed record leaves the live post",
    );
    assert_eq!(claim, None, "own claim released for the next activity");

    sqlx::query("DROP TRIGGER IF EXISTS sticky_test_fail_orphan_trg ON sticky_messages")
        .execute(&db.pool)
        .await
        .expect("remove fault trigger");
    sqlx::query("DROP FUNCTION IF EXISTS sticky_test_fail_orphan()")
        .execute(&db.pool)
        .await
        .expect("remove fault function");

    let grant = store::claim_sticky_post(
        &db.pool,
        GUILD_S,
        CHANNEL_S,
        "newer-claim",
        now_millis_for_test(),
    )
    .await
    .expect("newer claim")
    .expect("window free after release");
    assert_eq!(grant.body, "remember this");
    let nonce = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let refused = runtime
        .executor()
        .post_sticky("not-a-channel", "text", nonce, "stale-unrelated")
        .await
        .expect_err("the channel id is refused before sending");
    let not_posted = refused.not_posted.expect("nothing was sent");
    two_bot_discord::repost::release_sticky_post(&db.pool, GUILD_S, CHANNEL_S, not_posted)
        .await
        .expect("stale release");
    let (_, _, claim) = db.row().await.expect("row exists");
    assert_eq!(
        claim.as_deref(),
        Some("newer-claim"),
        "stale release preserves the newer claim",
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn sticky_remove_clears_state_and_deletes_the_message() {
    let db = TestDb::new().await;
    db.seed(Some("8000000000000000005"), 120_000, 5).await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash("sticky-remove", Some(CHANNEL), Vec::new()))
        .await;

    assert!(db.row().await.is_none(), "row deleted");
    let deletes = mock.deletes();
    assert_eq!(deletes.len(), 1, "previous message cleaned up");
    assert_eq!(
        deletes[0].path,
        "/api/v10/channels/3333/messages/8000000000000000005"
    );
    let json = mock.deferred_reply();
    assert_eq!(json["content"], "Sticky removed.");
    assert_eq!(
        db.audits().await,
        vec![("sticky.delete".to_owned(), "ok".to_owned())]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn sticky_remove_absent_reports_absent_without_delete() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash("sticky-remove", Some(CHANNEL), Vec::new()))
        .await;

    assert!(mock.deletes().is_empty());
    let json = mock.deferred_reply();
    assert_eq!(json["content"], "No sticky in this channel.");
    assert_eq!(
        db.audits().await,
        vec![("sticky.delete".to_owned(), "absent".to_owned())]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn sticky_set_writes_row_audits_and_confirms() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "sticky",
            Some(CHANNEL),
            vec![
                option("body", CommandOptionValue::String("pin me".to_owned())),
                option("debounce", CommandOptionValue::Integer(7)),
            ],
        ))
        .await;

    let (body, _, _) = db.row().await.expect("row written");
    assert_eq!(body, "pin me");
    let debounce: i32 = sqlx::query_scalar(
        "SELECT debounce_seconds FROM sticky_messages
          WHERE guild_id = $1 AND channel_id = $2",
    )
    .bind(GUILD_S)
    .bind(CHANNEL_S)
    .fetch_one(&db.pool)
    .await
    .expect("debounce");
    assert_eq!(debounce, 7);
    let json = mock.deferred_reply();
    assert_eq!(json["content"], "Sticky set for <#3333>, 7s debounce.");
    assert_eq!(
        db.audits().await,
        vec![("sticky.create".to_owned(), "ok".to_owned())]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn sticky_set_rejection_audits_rejected_and_still_replies() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "sticky",
            Some(CHANNEL),
            vec![option("body", CommandOptionValue::String(String::new()))],
        ))
        .await;

    assert!(db.row().await.is_none(), "no row on rejection");
    assert!(mock.deferred_reply()["content"].as_str().is_some());
    assert_eq!(
        db.audits().await,
        vec![("sticky.create".to_owned(), "rejected".to_owned())]
    );
    mock.shutdown().await;
    db.close().await;
}

const STICKY_STORE_FAILURE_REPLY: &str = "Sticky command failed; try again.";

/// Fail only writes to `sticky_messages`: reads still succeed, so the
/// refusal comes from the upsert itself while `automation_audit_log` stays
/// writable and an audit attempt on the live pool can still land.
async fn fail_sticky_writes(db: &TestDb) {
    sqlx::query(
        "CREATE OR REPLACE FUNCTION fail_sticky_write() RETURNS trigger AS $$
         BEGIN
           RAISE EXCEPTION 'induced sticky write failure';
         END;
         $$ LANGUAGE plpgsql",
    )
    .execute(&db.pool)
    .await
    .expect("install write fault function");
    sqlx::query(
        "CREATE TRIGGER fail_sticky_write_trg
           BEFORE INSERT OR UPDATE ON sticky_messages FOR EACH ROW
           EXECUTE FUNCTION fail_sticky_write()",
    )
    .execute(&db.pool)
    .await
    .expect("install write fault trigger");
}

/// The refusal shape every sticky store-failure audit row must share.
fn assert_sticky_store_failure_audit(
    action: &str,
    target_key: Option<&str>,
    outcome: &str,
    reason: Option<&str>,
    actor_id: Option<&str>,
    expected_action: &str,
) {
    assert_eq!(action, expected_action);
    assert_eq!(
        target_key,
        Some(CHANNEL_S),
        "audit names the invoking channel, like every other sticky row"
    );
    assert_eq!(outcome, "rejected");
    assert_eq!(
        actor_id,
        Some("88"),
        "audit names the invoking member, like a validation rejection"
    );
    let reason = reason.expect("store-failure refusal audits a reason");
    assert!(
        !reason.is_empty() && reason.len() <= 64 && !reason.chars().any(char::is_whitespace),
        "reason is one bounded token, not raw error text: {reason:?}"
    );
    let lowered = reason.to_ascii_lowercase();
    for leaked in ["sqlx", "postgres", "sticky_messages", "induced"] {
        assert!(
            !lowered.contains(leaked),
            "reason must not leak {leaked}: {reason:?}"
        );
    }
}

/// Every completion-edit `content`, in invocation order.
fn sticky_store_failure_replies(mock: &MockRest, invocations: usize) -> Vec<String> {
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), invocations, "one completion per invocation");
    edits
        .iter()
        .map(|edit| {
            let json: serde_json::Value =
                serde_json::from_slice(&edit.body).expect("completion json");
            json["content"]
                .as_str()
                .expect("reply content is text")
                .to_owned()
        })
        .collect()
}

fn sticky_set_interaction() -> Interaction {
    slash(
        "sticky",
        Some(CHANNEL),
        vec![option(
            "body",
            CommandOptionValue::String("pin me".to_owned()),
        )],
    )
}

#[tokio::test]
async fn sticky_set_create_store_failure_audits_one_rejected_row_per_refusal() {
    let db = TestDb::new().await;
    fail_sticky_writes(&db).await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime.on_interaction(&sticky_set_interaction()).await;
    runtime.on_interaction(&sticky_set_interaction()).await;

    assert_eq!(
        sticky_store_failure_replies(&mock, 2),
        vec![
            STICKY_STORE_FAILURE_REPLY.to_owned(),
            STICKY_STORE_FAILURE_REPLY.to_owned()
        ],
        "write failures keep the existing safe reply text"
    );
    assert!(
        db.row().await.is_none(),
        "failed writes store no sticky row"
    );
    let audits = schedule_audit_rows(&db).await;
    assert_eq!(
        audits.len(),
        2,
        "each create failure writes exactly one audit row: {audits:?}"
    );
    for (action, target_key, outcome, reason, actor_id) in &audits {
        assert_sticky_store_failure_audit(
            action,
            target_key.as_deref(),
            outcome,
            reason.as_deref(),
            actor_id.as_deref(),
            "sticky.create",
        );
    }
    mock.shutdown().await;
    db.close().await;
}

/// Dead-pool control: with a closed pool, the audit write is impossible by
/// construction, so every sticky command must still finish with the fixed
/// safe reply — no panic, no hang, no sqlx internals, pool address or
/// credentials in the user text. A closed pool fails every query
/// immediately; an unreachable pool would hold each command for the full
/// acquire timeout, so this control stays fast after the audit attempt
/// adds a second store call per refusal.
#[tokio::test]
async fn sticky_store_failures_on_dead_pool_reply_safely() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool");
    pool.close().await;
    let runtime = CommandRuntime::new(
        pool,
        executor_at(origin),
        router_with_commands(gates(true, true)),
        GUILD,
        true,
    );

    runtime.on_interaction(&sticky_set_interaction()).await;
    runtime
        .on_interaction(&slash("sticky-remove", Some(CHANNEL), Vec::new()))
        .await;

    let replies = sticky_store_failure_replies(&mock, 2);
    assert_eq!(
        replies,
        vec![STICKY_STORE_FAILURE_REPLY.to_owned(); 2],
        "dead pool degrades every sticky command to the safe reply"
    );
    for reply in &replies {
        for leaked in ["sqlx", "postgres", "127.0.0.1", "agent_test", "Pool"] {
            assert!(
                !reply.contains(leaked),
                "dead-pool reply must not leak {leaked}: {reply}"
            );
        }
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn automation_quota_refusals_reply_with_a_remedy_and_write_no_rows_or_audits() {
    use two_bot_core::automation_quota::AutomationQuota;

    let db = TestDb::new().await;
    for n in 0..25 {
        db.seed_schedule(GUILD_S, &format!("schedule-{n}")).await;
        db.seed_feed(GUILD_S, &format!("feed-{n}"), "rss").await;
    }
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;
    runtime
        .on_interaction(&slash(
            "schedule",
            Some(CHANNEL),
            vec![
                option("body", CommandOptionValue::String("hello".to_owned())),
                option("in-minutes", CommandOptionValue::Integer(30)),
            ],
        ))
        .await;
    assert_eq!(
        mock.deferred_reply()["content"],
        AutomationQuota::Schedules.to_string()
    );
    assert!(!mock
        .requests()
        .iter()
        .any(|request| request.path.starts_with("/api/v10/channels/")));
    mock.shutdown().await;

    let (runtime, mock) = db_runtime(&db, Vec::new()).await;
    runtime
        .on_interaction(&slash(
            "feed-add",
            Some(CHANNEL),
            vec![
                option("kind", CommandOptionValue::String("rss".to_owned())),
                option(
                    "source",
                    CommandOptionValue::String("https://example.com/new.xml".to_owned()),
                ),
            ],
        ))
        .await;
    assert_eq!(
        mock.deferred_reply()["content"],
        AutomationQuota::Feeds.to_string()
    );
    assert_eq!(db.schedule_rows().await.len(), 25);
    assert_eq!(db.feed_rows().await.len(), 25);
    let schedule_audits = db.schedule_audits().await;
    assert_eq!(
        schedule_audits.len(),
        1,
        "schedule capacity refusal audits one row: {schedule_audits:?}"
    );
    assert_eq!(schedule_audits[0].0, "scheduled.create");
    assert_eq!(schedule_audits[0].2, "rejected");
    assert!(db.feed_audits().await.is_empty());
    assert!(!mock
        .requests()
        .iter()
        .any(|request| request.path.starts_with("/api/v10/channels/")));
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn feed_add_persists_relay_for_the_invoking_channel_and_audits() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "feed-add",
            Some(CHANNEL),
            vec![
                option("kind", CommandOptionValue::String("rss".to_owned())),
                option(
                    "source",
                    CommandOptionValue::String("https://example.com/feed.xml".to_owned()),
                ),
            ],
        ))
        .await;

    let rows = db.feed_rows().await;
    assert_eq!(rows.len(), 1, "one relay row written");
    let (id, guild_id, channel_id, kind, source) = &rows[0];
    assert_eq!(guild_id, GUILD_S);
    assert_eq!(channel_id, CHANNEL_S, "relay binds the invoking channel");
    assert_eq!(kind, "rss");
    assert_eq!(source, "https://example.com/feed.xml");
    let created_by: String =
        sqlx::query_scalar("SELECT created_by FROM feed_relays WHERE guild_id = $1")
            .bind(GUILD_S)
            .fetch_one(&db.pool)
            .await
            .expect("created_by");
    assert_eq!(created_by, "88", "invoking member recorded");

    let json = mock.deferred_reply();
    assert_eq!(
        json["content"],
        format!("Feed relay created: `{id}`."),
        "ephemeral confirmation names the new id"
    );
    assert_eq!(
        db.feed_audits().await,
        vec![("feed.create".to_owned(), id.clone(), "rss".to_owned())]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn feed_remove_deletes_present_and_reports_missing() {
    let db = TestDb::new().await;
    db.seed_feed(GUILD_S, "feed-keep", "rss").await;
    db.seed_feed(GUILD_S, "feed-drop", "rss").await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "feed-remove",
            Some(CHANNEL),
            vec![option(
                "id",
                CommandOptionValue::String("feed-drop".to_owned()),
            )],
        ))
        .await;
    runtime
        .on_interaction(&slash(
            "feed-remove",
            Some(CHANNEL),
            vec![option(
                "id",
                CommandOptionValue::String("feed-absent".to_owned()),
            )],
        ))
        .await;

    let rows = db.feed_rows().await;
    assert_eq!(
        rows.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
        vec!["feed-keep"],
        "only the targeted relay is deleted"
    );
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), 2, "one completion per remove");
    let first: serde_json::Value = serde_json::from_slice(&edits[0].body).unwrap();
    let second: serde_json::Value = serde_json::from_slice(&edits[1].body).unwrap();
    assert_eq!(first["content"], "Feed relay removed.");
    assert_eq!(second["content"], "No feed relay with that id.");
    assert_eq!(
        db.feed_audits().await,
        vec![
            (
                "feed.remove".to_owned(),
                "feed-drop".to_owned(),
                "removed".to_owned()
            ),
            (
                "feed.remove".to_owned(),
                "feed-absent".to_owned(),
                "missing".to_owned()
            ),
        ]
    );
    mock.shutdown().await;
    db.close().await;
}

async fn seed_feed_delivery(db: &TestDb, feed_id: &str, state: &str) {
    sqlx::query(
        "INSERT INTO feed_deliveries
           (feed_id, item_key, nonce, state, message_id, first_seen_at, delivered_at)
         VALUES ($1, 'item-0', $2, $3,
                 CASE WHEN $3 = 'delivered' THEN '9001' END,
                 clock_timestamp(),
                 CASE WHEN $3 = 'delivered' THEN clock_timestamp() END)",
    )
    .bind(feed_id)
    .bind(format!("nonce-{feed_id}-item-0"))
    .bind(state)
    .execute(&db.pool)
    .await
    .expect("seed feed delivery");
}

/// (feed_id, item_key, nonce, state) across every guild in the fixture.
async fn all_feed_delivery_rows(db: &TestDb) -> Vec<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT feed_id, item_key, nonce, state FROM feed_deliveries
          ORDER BY feed_id, item_key",
    )
    .fetch_all(&db.pool)
    .await
    .expect("feed delivery rows")
}

async fn feed_remove_reply(db: &TestDb, id: &str) -> (String, MockRest) {
    let (runtime, mock) = db_runtime(db, Vec::new()).await;
    runtime
        .on_interaction(&slash(
            "feed-remove",
            Some(CHANNEL),
            vec![option("id", CommandOptionValue::String(id.to_owned()))],
        ))
        .await;
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), 1, "one completion per remove");
    let body: serde_json::Value = serde_json::from_slice(&edits[0].body).unwrap();
    (
        body["content"].as_str().expect("reply content").to_owned(),
        mock,
    )
}

#[tokio::test]
async fn feed_remove_with_pending_delivery_refuses_and_retains_evidence() {
    let db = TestDb::new().await;
    db.seed_feed(GUILD_S, "feed-pending", "rss").await;
    seed_feed_delivery(&db, "feed-pending", "pending").await;
    let before = all_feed_delivery_rows(&db).await;
    assert_eq!(before.len(), 1);

    let (reply, mock) = feed_remove_reply(&db, "feed-pending").await;

    assert_ne!(reply, "Feed relay removed.", "must not claim removal");
    assert_ne!(reply, "No feed relay with that id.", "the relay exists");
    assert_ne!(
        reply, "Feed command failed; try again.",
        "a blind retry instruction cannot resolve unconfirmed send evidence"
    );
    assert!(
        reply.to_lowercase().contains("recover"),
        "fixed recovery-required reply, got: {reply}"
    );
    assert_eq!(
        db.feed_rows()
            .await
            .iter()
            .map(|row| row.0.as_str())
            .collect::<Vec<_>>(),
        vec!["feed-pending"],
        "the relay is retained"
    );
    assert_eq!(
        all_feed_delivery_rows(&db).await,
        before,
        "the exact pending ledger row is retained, not cascaded away"
    );
    let audits = db.feed_audits().await;
    assert_eq!(audits.len(), 1, "exactly one remove audit row");
    assert_eq!(audits[0].0, "feed.remove");
    assert_eq!(audits[0].1, "feed-pending");
    assert!(
        audits[0].2.contains("recover"),
        "fixed recovery-required audit outcome, got: {}",
        audits[0].2
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn feed_remove_with_only_delivered_delivery_still_removes() {
    let db = TestDb::new().await;
    db.seed_feed(GUILD_S, "feed-settled", "rss").await;
    seed_feed_delivery(&db, "feed-settled", "delivered").await;

    let (reply, mock) = feed_remove_reply(&db, "feed-settled").await;

    assert_eq!(reply, "Feed relay removed.");
    assert!(db.feed_rows().await.is_empty(), "settled relay is deleted");
    assert!(
        all_feed_delivery_rows(&db).await.is_empty(),
        "settled ledger keeps its current cascade"
    );
    assert_eq!(
        db.feed_audits().await,
        vec![(
            "feed.remove".to_owned(),
            "feed-settled".to_owned(),
            "removed".to_owned()
        )]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn feed_remove_foreign_id_reports_missing_and_retains_foreign_pending() {
    let db = TestDb::new().await;
    db.seed_feed("9999", "feed-foreign", "rss").await;
    seed_feed_delivery(&db, "feed-foreign", "pending").await;
    let before = all_feed_delivery_rows(&db).await;

    let (reply, mock) = feed_remove_reply(&db, "feed-foreign").await;

    assert_eq!(
        reply, "No feed relay with that id.",
        "a foreign id is indistinguishable from missing in this guild"
    );
    let foreign: i64 =
        sqlx::query_scalar("SELECT count(*) FROM feed_relays WHERE guild_id = '9999'")
            .fetch_one(&db.pool)
            .await
            .expect("foreign relay count");
    assert_eq!(foreign, 1, "the foreign relay is untouched");
    assert_eq!(
        all_feed_delivery_rows(&db).await,
        before,
        "the foreign pending evidence is untouched"
    );
    assert_eq!(
        db.feed_audits().await,
        vec![(
            "feed.remove".to_owned(),
            "feed-foreign".to_owned(),
            "missing".to_owned()
        )]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn feed_list_is_scoped_to_the_configured_guild() {
    let db = TestDb::new().await;
    db.seed_feed(GUILD_S, "feed-own", "rss").await;
    db.seed_feed("9999", "feed-foreign", "twitch").await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash("feed-list", Some(CHANNEL), Vec::new()))
        .await;

    let json = mock.deferred_reply();
    let content = json["content"].as_str().expect("list content");
    assert!(content.contains("feed-own"), "own relay listed: {content}");
    assert!(
        !content.contains("feed-foreign"),
        "other guild's relay never listed: {content}"
    );
    assert!(
        db.feed_audits().await.is_empty(),
        "list writes no audit row"
    );
    mock.shutdown().await;
    db.close().await;
}

/// Completion bodies for every invocation so far, pinning mention safety
/// (`allowed_mentions` parse `[]`) on each PATCH the way `deferred_reply`
/// does for the single-completion case.
fn patch_contents(mock: &MockRest) -> Vec<String> {
    mock.requests()
        .iter()
        .filter(|r| r.method == "PATCH")
        .map(|r| {
            let json: serde_json::Value = serde_json::from_slice(&r.body).expect("completion json");
            assert_eq!(
                json["allowed_mentions"]["parse"],
                serde_json::json!([]),
                "mention-safe completion"
            );
            json["content"]
                .as_str()
                .expect("completion content")
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn feed_add_plan_errors_write_nothing() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    for (kind, source) in [
        ("atom", "https://example.com/feed.xml"),
        ("rss", "http://example.com/feed.xml"),
    ] {
        runtime
            .on_interaction(&slash(
                "feed-add",
                Some(CHANNEL),
                vec![
                    option("kind", CommandOptionValue::String(kind.to_owned())),
                    option("source", CommandOptionValue::String(source.to_owned())),
                ],
            ))
            .await;
    }

    assert!(db.feed_rows().await.is_empty(), "no rows on plan errors");
    assert!(
        db.feed_audits().await.is_empty(),
        "no audit on plan errors (legacy parity)"
    );
    assert_eq!(
        mock.requests()
            .iter()
            .filter(|r| r.method == "PATCH")
            .count(),
        2,
        "both errors still complete the defer"
    );
    mock.shutdown().await;
    db.close().await;
}

const FEED_STORE_FAILURE_REPLY: &str = "Feed command failed; try again.";

/// (action, target_key, outcome, reason, actor_id) for this guild's rows in
/// the shared announcements audit log.
async fn feed_audit_rows(
    db: &TestDb,
) -> Vec<(
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
)> {
    sqlx::query_as(
        "SELECT action, target_key, outcome, reason, actor_id
           FROM announcements_audit_log
          WHERE guild_id = $1 ORDER BY created_at, id",
    )
    .bind(GUILD_S)
    .fetch_all(&db.pool)
    .await
    .expect("announcement audit rows with reasons")
}

/// Fail only DELETEs from `feed_relays`, so the remove refusal comes from
/// the delete itself.
async fn fail_feed_deletes(db: &TestDb) {
    sqlx::query(
        "CREATE OR REPLACE FUNCTION fail_feed_delete() RETURNS trigger AS $$
         BEGIN
           RAISE EXCEPTION 'induced feed delete failure';
         END;
         $$ LANGUAGE plpgsql",
    )
    .execute(&db.pool)
    .await
    .expect("install delete fault function");
    sqlx::query(
        "CREATE TRIGGER fail_feed_delete_trg
           BEFORE DELETE ON feed_relays FOR EACH ROW
           EXECUTE FUNCTION fail_feed_delete()",
    )
    .execute(&db.pool)
    .await
    .expect("install delete fault trigger");
}

/// The refusal shape every feed store-failure audit row must share.
fn assert_feed_store_failure_audit(
    action: &str,
    outcome: &str,
    reason: Option<&str>,
    actor_id: Option<&str>,
    expected_action: &str,
) {
    assert_eq!(action, expected_action);
    assert_eq!(outcome, "rejected");
    assert_eq!(
        actor_id,
        Some("88"),
        "audit names the invoking member, like a validation rejection"
    );
    let reason = reason.expect("store-failure refusal audits a reason");
    assert!(
        !reason.is_empty() && reason.len() <= 64 && !reason.chars().any(char::is_whitespace),
        "reason is one bounded token, not raw error text: {reason:?}"
    );
    let lowered = reason.to_ascii_lowercase();
    for leaked in ["sqlx", "postgres", "feed_relays", "induced"] {
        assert!(
            !lowered.contains(leaked),
            "reason must not leak {leaked}: {reason:?}"
        );
    }
}

fn feed_remove_interaction(id: &str) -> Interaction {
    slash(
        "feed-remove",
        Some(CHANNEL),
        vec![option("id", CommandOptionValue::String(id.to_owned()))],
    )
}

fn feed_inspect_interaction(id: &str) -> Interaction {
    slash(
        "feed-inspect",
        Some(CHANNEL),
        vec![option("id", CommandOptionValue::String(id.to_owned()))],
    )
}

#[tokio::test]
async fn feed_remove_delete_store_failure_audits_one_rejected_row() {
    let db = TestDb::new().await;
    db.seed_feed(GUILD_S, "feed-drop", "rss").await;
    fail_feed_deletes(&db).await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&feed_remove_interaction("feed-drop"))
        .await;

    assert_eq!(mock.deferred_reply()["content"], FEED_STORE_FAILURE_REPLY);
    assert_eq!(
        db.feed_rows()
            .await
            .into_iter()
            .map(|(id, ..)| id)
            .collect::<Vec<_>>(),
        vec!["feed-drop".to_owned()],
        "failed delete leaves the feed row in place"
    );
    let audits = feed_audit_rows(&db).await;
    assert_eq!(
        audits.len(),
        1,
        "one delete failure writes exactly one audit row: {audits:?}"
    );
    let (action, target_key, outcome, reason, actor_id) = &audits[0];
    assert_feed_store_failure_audit(
        action,
        outcome,
        reason.as_deref(),
        actor_id.as_deref(),
        "feed.remove",
    );
    assert_eq!(
        target_key.as_deref(),
        Some("feed-drop"),
        "delete refusal names the attempted feed id"
    );
    mock.shutdown().await;
    db.close().await;
}

/// Absent and foreign-guild ids share one refusal: the guild-scoped read
/// finds nothing either way, and the copy must not oracle foreign relays.
/// Invalid ids and store failures refuse distinctly (see below).
#[tokio::test]
async fn feed_inspect_absent_and_foreign_ids_refuse_without_mutation() {
    let db = TestDb::new().await;
    db.seed_feed(GUILD_S, "feed-own", "rss").await;
    db.seed_feed("9999", "feed-foreign", "twitch").await;
    let rows_before = db.feed_rows().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    for id in ["feed-missing", "feed-foreign"] {
        runtime.on_interaction(&feed_inspect_interaction(id)).await;
    }

    let contents = patch_contents(&mock);
    assert_eq!(contents.len(), 2, "one completion per invocation");
    for content in &contents {
        assert_eq!(content, "No feed relay with that id.");
    }
    assert_eq!(
        db.feed_rows().await,
        rows_before,
        "refused inspect leaves feed configuration unchanged"
    );
    assert!(
        db.feed_audits().await.is_empty(),
        "refused inspect writes no audit row"
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn feed_failed_defer_leaves_store_untouched() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, vec![404]).await;

    runtime
        .on_interaction(&slash(
            "feed-add",
            Some(CHANNEL),
            vec![
                option("kind", CommandOptionValue::String("rss".to_owned())),
                option(
                    "source",
                    CommandOptionValue::String("https://example.com/feed.xml".to_owned()),
                ),
            ],
        ))
        .await;

    assert!(
        db.feed_rows().await.is_empty(),
        "no mutation when the defer fails"
    );
    assert!(db.feed_audits().await.is_empty());
    assert_eq!(
        mock.requests().len(),
        1,
        "the failed defer is the only call"
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn schedule_create_persists_one_shot_for_the_invoking_channel_and_audits() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "schedule",
            Some(CHANNEL),
            vec![
                option("body", CommandOptionValue::String("hello".to_owned())),
                option("in-minutes", CommandOptionValue::Integer(30)),
            ],
        ))
        .await;

    let rows = db.schedule_rows().await;
    assert_eq!(rows.len(), 1, "one scheduled row written");
    let (id, channel_id) = &rows[0];
    assert_eq!(channel_id, CHANNEL_S, "schedule binds the invoking channel");
    let interval: Option<i64> =
        sqlx::query_scalar("SELECT interval_seconds FROM scheduled_messages WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .expect("interval");
    assert_eq!(interval, None, "in-minutes is a one-shot");

    let json = mock.deferred_reply();
    assert!(
        json["content"]
            .as_str()
            .expect("confirm text")
            .starts_with(&format!("Scheduled message `{id}` at ")),
        "ephemeral confirmation names the new id: {}",
        json["content"]
    );
    assert_eq!(
        db.schedule_audits().await,
        vec![("scheduled.create".to_owned(), id.clone(), "ok".to_owned())]
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn schedule_create_rejects_invalid_input_and_audits_rejected() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "schedule",
            Some(CHANNEL),
            vec![option(
                "body",
                CommandOptionValue::String("hello".to_owned()),
            )],
        ))
        .await;
    runtime
        .on_interaction(&slash(
            "schedule",
            Some(CHANNEL),
            vec![
                option("body", CommandOptionValue::String("hello".to_owned())),
                option("in-minutes", CommandOptionValue::Integer(0)),
            ],
        ))
        .await;

    assert!(
        db.schedule_rows().await.is_empty(),
        "no rows on validation failures"
    );
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), 2, "both refusals still complete the defer");
    let first: serde_json::Value = serde_json::from_slice(&edits[0].body).unwrap();
    assert_eq!(
        first["content"],
        "Give either in-minutes (one-shot) or every-minutes (recurring)."
    );
    let second: serde_json::Value = serde_json::from_slice(&edits[1].body).unwrap();
    assert_eq!(
        second["content"],
        "in-minutes must be between 1 and 525600, got 0."
    );
    let audits = db.schedule_audits().await;
    assert_eq!(audits.len(), 2, "both failures audit");
    assert!(
        audits
            .iter()
            .all(|(action, _, outcome)| action == "scheduled.create" && outcome == "rejected"),
        "validation failures audit scheduled.create/rejected: {audits:?}"
    );
    mock.shutdown().await;
    db.close().await;
}

/// (action, target_key, outcome, reason, actor_id) for this guild's rows in
/// the shared automation audit log.
async fn schedule_audit_rows(
    db: &TestDb,
) -> Vec<(
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
)> {
    sqlx::query_as(
        "SELECT action, target_key, outcome, reason, actor_id
           FROM automation_audit_log
          WHERE guild_id = $1 ORDER BY created_at, id",
    )
    .bind(GUILD_S)
    .fetch_all(&db.pool)
    .await
    .expect("automation audit rows with reasons")
}

/// Invoke `/schedule-list` through the shared runtime, optionally with the
/// `page` option.
async fn invoke_schedule_list(runtime: &Arc<CommandRuntime>, page: Option<i64>) {
    let options = page
        .map(|page| vec![option("page", CommandOptionValue::Integer(page))])
        .unwrap_or_default();
    runtime
        .on_interaction(&slash("schedule-list", Some(CHANNEL), options))
        .await;
}

#[tokio::test]
async fn schedule_remove_deletes_by_unique_prefix_and_refuses_ambiguous() {
    let db = TestDb::new().await;
    db.seed_schedule(GUILD_S, "abc111").await;
    db.seed_schedule(GUILD_S, "abc222").await;
    db.seed_schedule(GUILD_S, "xyz999").await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "schedule-remove",
            Some(CHANNEL),
            vec![option("id", CommandOptionValue::String("xyz".to_owned()))],
        ))
        .await;
    runtime
        .on_interaction(&slash(
            "schedule-remove",
            Some(CHANNEL),
            vec![option("id", CommandOptionValue::String("abc".to_owned()))],
        ))
        .await;
    runtime
        .on_interaction(&slash(
            "schedule-remove",
            Some(CHANNEL),
            vec![option("id", CommandOptionValue::String("zzz".to_owned()))],
        ))
        .await;

    let remaining: Vec<String> = db
        .schedule_rows()
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        remaining,
        vec!["abc111".to_owned(), "abc222".to_owned()],
        "only the uniquely-resolved row is deleted"
    );
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), 3, "one completion per remove");
    let removed: serde_json::Value = serde_json::from_slice(&edits[0].body).unwrap();
    schedule_delivery_truth_acceptance_tests::assert_removed_receipt(
        removed["content"].as_str().expect("removal receipt"),
        "xyz999",
    );
    let ambiguous: serde_json::Value = serde_json::from_slice(&edits[1].body).unwrap();
    assert_eq!(
        ambiguous["content"],
        "No unique scheduled message matches `abc`. Use the full id from /schedule-list."
    );
    let missing: serde_json::Value = serde_json::from_slice(&edits[2].body).unwrap();
    assert_eq!(
        missing["content"],
        "No unique scheduled message matches `zzz`. Use the full id from /schedule-list."
    );
    assert_eq!(
        db.schedule_audits().await,
        vec![(
            "scheduled.delete".to_owned(),
            "xyz999".to_owned(),
            "ok".to_owned()
        )]
    );
    mock.shutdown().await;
    db.close().await;
}

/// `/schedule-remove` invalid ids refuse before any store access (TOG-29645,
/// IN-03 schedule-remove half): empty and over-128-UTF-16-unit ASCII and
/// multibyte ids through the real router against a never-usable lazy pool.
/// A store touch would fail the refused pool and reply with the generic store
/// failure; the documented refusal instead proves the handler guard returned
/// first. Only the permitted defer (POST /callback) + completion edit (PATCH)
/// are recorded — no Discord mutation beyond the acknowledgement.
#[tokio::test]
async fn schedule_remove_invalid_ids_refuse_before_database_access() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);

    let ascii_over = "x".repeat(129);
    let multibyte_over = "é".repeat(129);
    let surrogate_over = "😀".repeat(65);
    let hostile_over = format!("{}@everyone{}", "a".repeat(120), "b".repeat(20));
    assert_eq!(ascii_over.encode_utf16().count(), 129);
    assert_eq!(multibyte_over.encode_utf16().count(), 129);
    assert_eq!(surrogate_over.encode_utf16().count(), 65 * 2);
    assert!(hostile_over.encode_utf16().count() > 128);

    let empty_reply =
        "No unique scheduled message matches ``. Use the full id from /schedule-list.";
    let overlong_reply =
        "No unique scheduled message matches that id. Use the full id from /schedule-list.";
    let store_failure = "Schedule command failed; try again.";

    let cases: Vec<(Vec<CommandDataOption>, &str)> = vec![
        (Vec::new(), empty_reply),
        (
            vec![option("id", CommandOptionValue::String(String::new()))],
            empty_reply,
        ),
        (
            vec![option("id", CommandOptionValue::String(ascii_over))],
            overlong_reply,
        ),
        (
            vec![option("id", CommandOptionValue::String(multibyte_over))],
            overlong_reply,
        ),
        (
            vec![option("id", CommandOptionValue::String(surrogate_over))],
            overlong_reply,
        ),
        (
            vec![option("id", CommandOptionValue::String(hostile_over))],
            overlong_reply,
        ),
    ];
    let expected: Vec<String> = cases.iter().map(|(_, reply)| reply.to_string()).collect();
    for (options, _) in &cases {
        runtime
            .on_interaction(&slash("schedule-remove", Some(CHANNEL), options.clone()))
            .await;
    }

    let requests = mock.requests();
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 6, "one permitted defer per refusal");
    let edits: Vec<_> = requests.iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(edits.len(), 6, "one permitted completion edit per refusal");
    assert_eq!(
        requests.len(),
        12,
        "permitted defer+edit only, no other Discord call: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|r| r.method == "POST" || r.method == "PATCH"),
        "no DELETE/PUT/message post on refusal: {requests:?}"
    );
    for (edit, want) in edits.iter().zip(expected.iter()) {
        let reply: serde_json::Value = serde_json::from_slice(&edit.body).unwrap();
        assert_eq!(&reply["content"], want);
        assert_ne!(
            &reply["content"], store_failure,
            "guard ran before any store access"
        );
        assert_eq!(reply["allowed_mentions"]["parse"], serde_json::json!([]));
    }
    for edit in &edits[2..] {
        let reply: serde_json::Value = serde_json::from_slice(&edit.body).unwrap();
        let content = reply["content"].as_str().expect("string reply");
        assert_eq!(content, overlong_reply);
        assert!(
            !content.contains("@everyone"),
            "hostile tail must not echo: {content:?}"
        );
    }
    mock.shutdown().await;
}

/// `/schedule-remove` invalid ids mutate nothing durable (TOG-29645, IN-03
/// schedule-remove half): the same invalid matrix plus exact-128-unit boundary
/// and whitespace-only missing-ID controls through the real router against a
/// disposable database. Stored rows and audit rows are unchanged until the
/// valid-prefix control deletes exactly one row.
#[tokio::test]
async fn schedule_remove_invalid_ids_leave_store_untouched() {
    let db = TestDb::new().await;
    db.seed_schedule(GUILD_S, "keep111").await;
    db.seed_schedule(GUILD_S, "keep222").await;
    db.seed_schedule(GUILD_S, "xyz999").await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    let ascii_over = "x".repeat(129);
    let multibyte_over = "é".repeat(129);
    let surrogate_over = "😀".repeat(65);
    let hostile_over = format!("{}@everyone{}", "a".repeat(120), "b".repeat(20));
    let ascii_exact = "x".repeat(128);
    let multibyte_exact = "é".repeat(128);
    assert_eq!(ascii_over.encode_utf16().count(), 129);
    assert_eq!(multibyte_over.encode_utf16().count(), 129);
    assert_eq!(surrogate_over.encode_utf16().count(), 65 * 2);
    assert_eq!(ascii_exact.encode_utf16().count(), 128);
    assert_eq!(multibyte_exact.encode_utf16().count(), 128);

    let empty_reply =
        "No unique scheduled message matches ``. Use the full id from /schedule-list.";
    let overlong_reply =
        "No unique scheduled message matches that id. Use the full id from /schedule-list.";
    let whitespace_reply =
        "No unique scheduled message matches `   `. Use the full id from /schedule-list.";
    let ascii_exact_reply = format!(
        "No unique scheduled message matches `{ascii_exact}`. Use the full id from /schedule-list."
    );
    let multibyte_exact_reply = format!(
        "No unique scheduled message matches `{multibyte_exact}`. Use the full id from /schedule-list."
    );

    let invalid_cases: Vec<(Vec<CommandDataOption>, String)> = vec![
        (Vec::new(), empty_reply.to_owned()),
        (
            vec![option("id", CommandOptionValue::String(String::new()))],
            empty_reply.to_owned(),
        ),
        (
            vec![option("id", CommandOptionValue::String(ascii_over))],
            overlong_reply.to_owned(),
        ),
        (
            vec![option("id", CommandOptionValue::String(multibyte_over))],
            overlong_reply.to_owned(),
        ),
        (
            vec![option("id", CommandOptionValue::String(surrogate_over))],
            overlong_reply.to_owned(),
        ),
        (
            vec![option("id", CommandOptionValue::String(hostile_over))],
            overlong_reply.to_owned(),
        ),
        (
            vec![option("id", CommandOptionValue::String("   ".to_owned()))],
            whitespace_reply.to_owned(),
        ),
        (
            vec![option("id", CommandOptionValue::String(ascii_exact))],
            ascii_exact_reply,
        ),
        (
            vec![option("id", CommandOptionValue::String(multibyte_exact))],
            multibyte_exact_reply,
        ),
    ];
    for (options, _) in &invalid_cases {
        runtime
            .on_interaction(&slash("schedule-remove", Some(CHANNEL), options.clone()))
            .await;
    }

    let remaining: Vec<String> = db
        .schedule_rows()
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        remaining,
        vec![
            "keep111".to_owned(),
            "keep222".to_owned(),
            "xyz999".to_owned()
        ],
        "invalid and boundary/missing ids delete nothing"
    );
    assert!(
        db.schedule_audits().await.is_empty(),
        "refusals write no scheduled.delete audit row"
    );

    let requests = mock.requests();
    assert_eq!(
        mock.posts_to("/callback").await.len(),
        9,
        "one permitted defer per refusal"
    );
    let edits: Vec<_> = requests.iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(edits.len(), 9, "one permitted completion edit per refusal");
    assert_eq!(
        requests.len(),
        18,
        "permitted defer+edit only on refusal: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|r| r.method == "POST" || r.method == "PATCH"),
        "no DELETE/PUT/message post on refusal: {requests:?}"
    );
    assert!(mock.deletes().is_empty(), "no Discord delete on refusal");
    assert!(
        mock.posts_to("/messages").await.is_empty(),
        "no channel post on refusal"
    );
    for (edit, (_, want)) in edits.iter().zip(invalid_cases.iter()) {
        let reply: serde_json::Value = serde_json::from_slice(&edit.body).unwrap();
        assert_eq!(&reply["content"], want);
        assert_eq!(reply["allowed_mentions"]["parse"], serde_json::json!([]));
    }
    let hostile_edit: serde_json::Value =
        serde_json::from_slice(&edits[5].body).expect("hostile edit json");
    assert!(
        !hostile_edit["content"]
            .as_str()
            .expect("string reply")
            .contains("@everyone"),
        "overlong reply never echoes hostile input"
    );

    runtime
        .on_interaction(&slash(
            "schedule-remove",
            Some(CHANNEL),
            vec![option("id", CommandOptionValue::String("xyz".to_owned()))],
        ))
        .await;
    let remaining: Vec<String> = db
        .schedule_rows()
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        remaining,
        vec!["keep111".to_owned(), "keep222".to_owned()],
        "valid prefix still deletes its row after the invalid matrix"
    );
    assert_eq!(
        db.schedule_audits().await,
        vec![(
            "scheduled.delete".to_owned(),
            "xyz999".to_owned(),
            "ok".to_owned()
        )],
        "only the valid control audits"
    );
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), 10, "one completion per interaction");
    let valid: serde_json::Value = serde_json::from_slice(&edits[9].body).unwrap();
    schedule_delivery_truth_acceptance_tests::assert_removed_receipt(
        valid["content"].as_str().expect("removal receipt"),
        "xyz999",
    );
    mock.shutdown().await;
    db.close().await;
}

const SCHEDULE_STORE_FAILURE_REPLY: &str = "Schedule command failed; try again.";

/// Fail only DELETEs from `scheduled_messages`: prefix resolution still
/// succeeds, so the refusal comes from the delete itself.
async fn fail_scheduled_deletes(db: &TestDb) {
    sqlx::query(
        "CREATE OR REPLACE FUNCTION fail_scheduled_delete() RETURNS trigger AS $$
         BEGIN
           RAISE EXCEPTION 'induced scheduled delete failure';
         END;
         $$ LANGUAGE plpgsql",
    )
    .execute(&db.pool)
    .await
    .expect("install delete fault function");
    sqlx::query(
        "CREATE TRIGGER fail_scheduled_delete_trg
           BEFORE DELETE ON scheduled_messages FOR EACH ROW
           EXECUTE FUNCTION fail_scheduled_delete()",
    )
    .execute(&db.pool)
    .await
    .expect("install delete fault trigger");
}

/// The refusal shape every store-failure audit row must share.
fn assert_schedule_store_failure_audit(
    action: &str,
    outcome: &str,
    reason: Option<&str>,
    actor_id: Option<&str>,
    expected_action: &str,
) {
    assert_eq!(action, expected_action);
    assert_eq!(outcome, "rejected");
    assert_eq!(
        actor_id,
        Some("88"),
        "audit names the invoking member, like a validation rejection"
    );
    let reason = reason.expect("store-failure refusal audits a reason");
    assert!(
        !reason.is_empty() && reason.len() <= 64 && !reason.chars().any(char::is_whitespace),
        "reason is one bounded token, not raw error text: {reason:?}"
    );
    let lowered = reason.to_ascii_lowercase();
    for leaked in ["sqlx", "postgres", "scheduled_messages", "induced"] {
        assert!(
            !lowered.contains(leaked),
            "reason must not leak {leaked}: {reason:?}"
        );
    }
}

/// Every completion-edit `content`, in invocation order.
fn schedule_store_failure_replies(mock: &MockRest, invocations: usize) -> Vec<String> {
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), invocations, "one completion per invocation");
    edits
        .iter()
        .map(|edit| {
            let json: serde_json::Value =
                serde_json::from_slice(&edit.body).expect("completion json");
            json["content"]
                .as_str()
                .expect("reply content is text")
                .to_owned()
        })
        .collect()
}

fn schedule_create_interaction() -> Interaction {
    slash(
        "schedule",
        Some(CHANNEL),
        vec![
            option("body", CommandOptionValue::String("hello".to_owned())),
            option("in-minutes", CommandOptionValue::Integer(30)),
        ],
    )
}

#[tokio::test]
async fn schedule_remove_delete_store_failure_audits_one_rejected_row() {
    let db = TestDb::new().await;
    db.seed_schedule(GUILD_S, "xyz999").await;
    fail_scheduled_deletes(&db).await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    runtime
        .on_interaction(&slash(
            "schedule-remove",
            Some(CHANNEL),
            vec![option("id", CommandOptionValue::String("xyz".to_owned()))],
        ))
        .await;

    assert_eq!(
        mock.deferred_reply()["content"],
        SCHEDULE_STORE_FAILURE_REPLY
    );
    assert_eq!(
        db.schedule_rows()
            .await
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
        vec!["xyz999".to_owned()],
        "failed delete leaves the schedule row in place"
    );
    let audits = schedule_audit_rows(&db).await;
    assert_eq!(
        audits.len(),
        1,
        "one delete failure writes exactly one audit row: {audits:?}"
    );
    let (action, target_key, outcome, reason, actor_id) = &audits[0];
    assert_schedule_store_failure_audit(
        action,
        outcome,
        reason.as_deref(),
        actor_id.as_deref(),
        "scheduled.delete",
    );
    assert_eq!(
        target_key.as_deref(),
        Some("xyz999"),
        "delete refusal names the resolved schedule id"
    );
    mock.shutdown().await;
    db.close().await;
}

/// Dead-pool control: with a closed pool, the audit write is impossible by
/// construction, so every schedule command must still finish with the
/// fixed safe reply — no panic, no hang, no sqlx internals, pool address
/// or credentials in the user text. A closed pool fails every query
/// immediately; an unreachable pool would hold each command for the full
/// acquire timeout, so this control stays fast after the audit attempt
/// adds a second store call per refusal.
#[tokio::test]
async fn schedule_store_failures_on_dead_pool_reply_safely() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool");
    pool.close().await;
    let runtime = CommandRuntime::new(
        pool,
        executor_at(origin),
        router_with_commands(gates(true, true)),
        GUILD,
        true,
    );

    runtime.on_interaction(&schedule_create_interaction()).await;
    runtime
        .on_interaction(&slash(
            "schedule-remove",
            Some(CHANNEL),
            vec![option(
                "id",
                CommandOptionValue::String("sched-xyz".to_owned()),
            )],
        ))
        .await;
    runtime
        .on_interaction(&slash("schedule-list", Some(CHANNEL), Vec::new()))
        .await;

    let replies = schedule_store_failure_replies(&mock, 3);
    assert_eq!(
        replies,
        vec![SCHEDULE_STORE_FAILURE_REPLY.to_owned(); 3],
        "dead pool degrades every schedule command to the safe reply"
    );
    for reply in &replies {
        for leaked in ["sqlx", "postgres", "127.0.0.1", "agent_test", "Pool"] {
            assert!(
                !reply.contains(leaked),
                "dead-pool reply must not leak {leaked}: {reply}"
            );
        }
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn schedule_failed_defer_leaves_store_untouched() {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, vec![404]).await;

    runtime
        .on_interaction(&slash(
            "schedule",
            Some(CHANNEL),
            vec![
                option("body", CommandOptionValue::String("hello".to_owned())),
                option("in-minutes", CommandOptionValue::Integer(30)),
            ],
        ))
        .await;

    assert!(
        db.schedule_rows().await.is_empty(),
        "no mutation when the defer fails"
    );
    assert!(db.schedule_audits().await.is_empty());
    assert_eq!(
        mock.requests().len(),
        1,
        "the failed defer is the only call"
    );
    mock.shutdown().await;
    db.close().await;
}

fn kick_as(permissions: Permissions, guild: u64) -> Interaction {
    let mut interaction = slash(
        "kick",
        Some(CHANNEL),
        vec![option("member", CommandOptionValue::User(Id::new(303)))],
    );
    interaction.member.as_mut().unwrap().permissions = Some(permissions);
    set_guild(&mut interaction, Some(Id::new(guild)));
    interaction
}

fn kick_gates(moderation: bool) -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD),
        moderation,
        ..gates(false, false)
    }
}

/// Wire a voice delegate that counts its calls and answers `claims`. The
/// stub never sends a callback itself, so a `true` answer must leave the
/// router silent and a `false` answer must leave exactly one router reply.
fn wire_kick_vote(runtime: &CommandRuntime, claims: bool) -> Arc<AtomicU64> {
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    runtime.set_voice_kick_vote(Arc::new(move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move { claims })
    }));
    calls
}

async fn sole_ephemeral_reply(mock: &MockRest, case: &str) -> String {
    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 1, "{case} answers exactly once");
    let reply: serde_json::Value = serde_json::from_slice(&callbacks[0].body).unwrap();
    assert_eq!(reply["type"], 4, "{case}: immediate reply, not a defer");
    assert_eq!(reply["data"]["flags"], 64, "{case}: ephemeral reply");
    assert_eq!(mock.requests().len(), 1, "{case}: no other REST effects");
    reply["data"]["content"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn kick_moderation_outcomes_never_consult_the_voice_delegate() {
    let cases = [
        (
            "moderator",
            Permissions::all(),
            true,
            GUILD,
            "This command is not available in this build yet.".to_owned(),
        ),
        (
            "foreign guild",
            Permissions::all(),
            true,
            9999,
            RouterRefusal::GuildRestricted.message(),
        ),
    ];
    for (case, permissions, moderation, guild, expected) in cases {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = runtime_without_db(kick_gates(moderation), false, origin);
        let calls = wire_kick_vote(&runtime, true);
        runtime.on_interaction(&kick_as(permissions, guild)).await;
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{case} skips voice");
        assert_eq!(sole_ephemeral_reply(&mock, case).await, expected, "{case}");
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn refused_kick_hands_the_interaction_to_the_voice_delegate() {
    let cases = [
        ("missing permission", Permissions::empty(), true),
        ("moderation disabled", Permissions::all(), false),
    ];
    for (case, permissions, moderation) in cases {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = runtime_without_db(kick_gates(moderation), false, origin);
        let calls = wire_kick_vote(&runtime, true);
        runtime.on_interaction(&kick_as(permissions, GUILD)).await;
        assert_eq!(calls.load(Ordering::Relaxed), 1, "{case} asks voice once");
        assert!(
            mock.posts_to("/callback").await.is_empty(),
            "{case}: voice owns the callback, the router sends none"
        );
        assert!(mock.requests().is_empty(), "{case}: no other REST effects");
        mock.shutdown().await;
    }
}

/// Same-path sticky witness: real worker verdicts, the worker trigger gate,
/// detached dispatch, and the sticky store/REST hook. Both creates match the
/// runtime and seeded row; only automod's scope changes, so guild rejection
/// cannot masquerade as a successful Bypassed fence.
#[tokio::test]
async fn worker_trigger_gate_observes_sticky_http_and_state() {
    use std::collections::HashMap;

    use twilight_model::gateway::payload::incoming::MessageCreate;
    use two_bot_core::automod_runtime::{
        AutomodRuntime, AutomodScope, FunnelDisposition, MessageSubject, TargetFacts,
        STAGING_GUILD_ID,
    };
    use two_bot_core::automod_store::AutomodStore;
    use two_bot_core::sticky::PutSticky;
    use two_bot_core::AutomodConfig;
    use two_bot_discord::automod::event_to_automod;
    use two_bot_discord::automod_activation::{AutomodActivation, AutomodFacts, FetchedMessage};
    use two_bot_discord::automod_lane::LaneWait;

    use crate::automod_gateway::{process, WorkerVerdict};
    use crate::command_runtime::LANE_MESSAGES;
    use crate::gateway::worker_prefix_trigger;

    struct NoFetch;
    impl AutomodFacts for NoFetch {
        async fn fetch_message(
            &self,
            _: &LaneWait<'_>,
            _: &str,
            _: &str,
            _: &str,
            _: Option<&[String]>,
        ) -> Option<FetchedMessage> {
            panic!("complete create needs no REST enrichment");
        }
        async fn target_facts(&self, _: &LaneWait<'_>, _: &MessageSubject) -> Option<TargetFacts> {
            panic!("clean create needs no enforcement facts");
        }
    }

    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP worker_trigger_gate_observes_sticky_http_and_state: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated disposable test database");
    let guild = STAGING_GUILD_ID.parse::<u64>().expect("fixture guild");
    assert!(store::put_sticky(
        db.pool(),
        &PutSticky {
            guild_id: STAGING_GUILD_ID,
            channel_id: CHANNEL_S,
            body: "remember this",
            debounce_seconds: 5,
            enabled: true,
            actor_id: "77",
            now_ms: now_millis_for_test(),
        },
    )
    .await
    .expect("seed due sticky"));
    let sticky_row = || async {
        sqlx::query_scalar::<_, sqlx::types::Json<serde_json::Value>>(
            "SELECT to_jsonb(s) FROM sticky_messages s WHERE guild_id = $1 AND channel_id = $2",
        )
        .bind(STAGING_GUILD_ID)
        .bind(CHANNEL_S)
        .fetch_one(db.pool())
        .await
        .expect("full sticky row, including claim and timestamps")
        .0
    };
    let audits = || async {
        sqlx::query_as::<_, (String, String, Option<String>)>(
            "SELECT action, outcome, target_key FROM automation_audit_log WHERE guild_id = $1 ORDER BY created_at, id",
        )
        .bind(STAGING_GUILD_ID)
        .fetch_all(db.pool())
        .await
        .expect("sticky audit rows")
    };
    let before = sticky_row().await;
    assert!(before["last_message_id"].is_null(), "fixture is due");
    assert!(audits().await.is_empty());

    let (mock, origin) = MockRest::start(Vec::new()).await;
    let executor = executor_at(origin);
    let mut router_gates = gates(true, false);
    router_gates.configured_guild = Some(guild);
    let runtime = CommandRuntime::new(
        db.pool().clone(),
        executor.clone(),
        router_with_commands(router_gates),
        guild,
        true,
    );
    let dispatch_guard = runtime.dispatch_guard();
    let vars = HashMap::from([("TWO_AUTOMOD".to_owned(), "1".to_owned())]);
    let config = AutomodConfig::from_map(&vars).expect("enabled automod");
    let activation = |scope_guild: &str| {
        AutomodActivation::new(
            AutomodRuntime::new(
                config.clone(),
                AutomodScope {
                    guild_id: scope_guild.to_owned(),
                    live_approved: false,
                },
            ),
            AutomodStore::new(db.pool().clone()),
            NoFetch,
            executor.clone(),
        )
    };
    let create = |id| {
        let mut msg = message(id, CHANNEL, false, Some(guild));
        msg.member = Some(
            serde_json::from_value(serde_json::json!({
                "roles": [], "joined_at": null, "deaf": false, "mute": false, "flags": 0
            }))
            .expect("complete member facts"),
        );
        Event::MessageCreate(Box::new(MessageCreate {
            channel_type: None,
            message: msg,
        }))
    };
    let dispatch = |event: &Event, verdict| {
        worker_prefix_trigger(Some(verdict), event, true)
            .is_some_and(|trigger| runtime.dispatch_with_verdict(event, trigger))
    };
    let bypassed_event = create(61);
    let bypassed = process(
        &activation("42"),
        event_to_automod(&bypassed_event, 1).expect("Bypassed delivery from the same event"),
        "2026-10-02T00:00:00.000Z",
    )
    .await;
    assert_eq!(
        bypassed,
        WorkerVerdict {
            funnel: FunnelDisposition::Accept,
            trigger: FunnelDisposition::CaptureOnly,
        }
    );
    let admitted = dispatch(&bypassed_event, bypassed);
    wait_for(
        || runtime.lane_in_flight(LANE_MESSAGES) == 0,
        "Bypassed worker work settles",
    )
    .await;
    assert!(mock.requests().is_empty(), "Bypassed posts no sticky HTTP");
    assert_eq!(
        sticky_row().await,
        before,
        "Bypassed mutates no sticky state"
    );
    assert!(audits().await.is_empty(), "Bypassed writes no sticky audit");
    assert!(!admitted, "Bypassed never admits message work");

    let accepted_event = create(62);
    let accepted = process(
        &activation(STAGING_GUILD_ID),
        event_to_automod(&accepted_event, 2).expect("Accept delivery from the same event"),
        "2026-10-02T00:00:00.000Z",
    )
    .await;
    assert_eq!(
        accepted,
        WorkerVerdict {
            funnel: FunnelDisposition::Accept,
            trigger: FunnelDisposition::Accept,
        }
    );
    assert!(
        dispatch(&accepted_event, accepted),
        "Accept admits sticky work"
    );
    wait_for(
        || runtime.lane_in_flight(LANE_MESSAGES) == 0,
        "accepted sticky POST, state update and audit settle",
    )
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 1, "exactly one sticky HTTP effect");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].path,
        format!("/api/v10/channels/{CHANNEL}/messages")
    );
    let posted: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(posted["content"], "remember this");
    assert_eq!(posted["enforce_nonce"], true);
    let after = sticky_row().await;
    assert_eq!(after["last_message_id"], "9000000000000000000");
    assert!(
        after["last_posted_at"].is_string(),
        "POST updates sticky state"
    );
    assert!(after["claim_token"].is_null(), "record releases claim");
    assert!(after["claimed_at"].is_null(), "record clears claim time");
    assert_eq!(
        after["delivery_uncertain"], false,
        "record disarms the delivery fence"
    );
    assert_eq!(
        audits().await,
        vec![(
            "sticky.run".to_owned(),
            "ok".to_owned(),
            Some(CHANNEL_S.to_owned())
        )]
    );
    drop(dispatch_guard);
    drop(runtime);
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}

/// Worker call-site proof for the verdict-to-prefix-trigger plumbing: with
/// automod enabled, driving `dispatch_with_verdict` with the worker decision
/// (`gateway::worker_prefix_trigger`, exactly as `apply_dispatch` wires it)
/// posts exactly one prefix reply for an `Accept` create and none for a
/// `CaptureOnly` or unscreened (`None`) create.
///
/// Seeded `!faq` row on the isolated `TestDb`, loopback `MockRest`, the real
/// trigger handler and the real render. A dispatch path that drops the
/// verdict (`None`), forces `Accept`, or ignores the verdict for the
/// configured acceptance posts zero or two-plus replies and fails the count;
/// a worker that forwards the funnel disposition instead of the trigger
/// verdict upgrades the capture-only create to a reply and fails it too.
/// Requires the disposable agent-testdb/CI Postgres service (same as the
/// gateway suite — never the runtime DATABASE_URL).
#[tokio::test]
async fn worker_verdict_drives_prefix_trigger_from_call_site() {
    use std::collections::HashMap;

    use twilight_model::gateway::payload::incoming::MessageCreate;
    use two_bot_core::automod_runtime::FunnelDisposition;
    use two_bot_core::custom_commands::PutCommandInput;

    use crate::automod_gateway::WorkerVerdict;
    use crate::command_runtime::LANE_TEXT_COMMANDS;
    use crate::gateway::worker_prefix_trigger;
    use crate::gateway_commands::GatewayCommandConfig;

    fn verdict_message(id: u64, author: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": id.to_string(), "guild_id": "2222", "channel_id": "4444", "type": 0,
            "author": {"id": author, "username": "tester", "discriminator": "0000", "avatar": null},
            "content": "!faq please", "timestamp": "2026-09-30T12:00:00.000000+00:00",
            "edited_timestamp": null,
            "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
            "attachments": [], "embeds": [], "pinned": false
        }))
        .expect("valid Twilight message fixture")
    }

    fn verdict_event(message: Message) -> Event {
        Event::MessageCreate(Box::new(MessageCreate {
            channel_type: None,
            message,
        }))
    }

    let db = TestDb::new().await;
    two_bot_core::custom_command_service::put(
        &db.pool,
        true,
        GUILD_S,
        "3333",
        &PutCommandInput {
            name: "faq".to_owned(),
            description: "FAQ".to_owned(),
            template: "Hi {user} {username} in {server} {channel}".to_owned(),
            text_trigger: Some("!faq".to_owned()),
        },
        "seed-faq",
        &two_bot_core::now_iso(),
    )
    .await
    .expect("seed custom command");

    let (mock, origin) = MockRest::start_script(vec![
        RestResponse {
            status: 200,
            body: Some(r#"{"id":"1111"}"#.to_owned()),
            delay: Duration::ZERO,
        },
        RestResponse {
            status: 200,
            body: Some(r#"{"id":"2222","name":"Test guild"}"#.to_owned()),
            delay: Duration::ZERO,
        },
    ])
    .await;
    let runtime = CommandRuntime::new(
        db.pool.clone(),
        executor_at(origin),
        router_with_commands(gates(true, true)),
        GUILD,
        true,
    );
    let _guard = runtime.dispatch_guard();
    let vars = HashMap::from([
        ("TWO_AUTOMATIONS".to_owned(), "1".to_owned()),
        ("TWO_TEXT_COMMANDS".to_owned(), "1".to_owned()),
        ("TWO_AUTOMOD".to_owned(), "1".to_owned()),
    ]);
    runtime
        .initialize_custom_commands(
            GatewayCommandConfig::from_map_for_activation(GUILD, &vars, true)
                .expect("dispatch command config"),
        )
        .await
        .expect("custom-command bootstrap (loopback REST, isolated DB)");

    let accept_event = verdict_event(verdict_message(61, "3333"));
    let split_event = verdict_event(verdict_message(62, "3334"));
    let unscreened_event = verdict_event(verdict_message(63, "3335"));
    let accept = Some(WorkerVerdict {
        funnel: FunnelDisposition::Accept,
        trigger: FunnelDisposition::Accept,
    });
    let split = Some(WorkerVerdict {
        funnel: FunnelDisposition::Accept,
        trigger: FunnelDisposition::CaptureOnly,
    });
    let accept_trigger = worker_prefix_trigger(accept, &accept_event, true);
    assert_eq!(
        accept_trigger,
        Some(Some(FunnelDisposition::Accept)),
        "accepted create forwards its accept trigger"
    );
    let split_trigger = worker_prefix_trigger(split, &split_event, true);
    assert!(
        split_trigger.is_none(),
        "uninspected funnel-accept never dispatches prefix triggers"
    );
    let unscreened_trigger = worker_prefix_trigger(None, &unscreened_event, true);
    assert_eq!(
        unscreened_trigger,
        Some(None),
        "unscreened create dispatches without a verdict and fails closed downstream"
    );
    assert!(
        runtime.dispatch_with_verdict(&accept_event, accept_trigger.expect("accept dispatches")),
        "accept admits on the text command lane"
    );
    assert!(
        runtime.dispatch_with_verdict(
            &unscreened_event,
            unscreened_trigger.expect("unscreened dispatches")
        ),
        "unscreened create still admits; the missing verdict refuses it"
    );
    wait_for(
        || runtime.lane_in_flight(LANE_TEXT_COMMANDS) == 0,
        "verdict prefix work settles",
    )
    .await;

    let posts = mock.posts_to("/channels/4444/messages").await;
    assert_eq!(
        posts.len(),
        1,
        "only the accepted create posts a prefix reply, got {}",
        posts.len()
    );
    let body: serde_json::Value = serde_json::from_slice(&posts[0].body).unwrap();
    assert_eq!(
        body["content"], "Hi <@3333> tester in Test guild <#4444>",
        "accepted create renders and posts the seeded trigger reply"
    );
    mock.shutdown().await;
    db.close().await;
}

fn privacy_interaction(member: u64, subcommand: Option<&str>) -> Interaction {
    let options = subcommand
        .map(|name| vec![option(name, CommandOptionValue::SubCommand(Vec::new()))])
        .unwrap_or_default();
    let base = slash("privacy", Some(CHANNEL), options);
    from_member(base, member, Permissions::empty())
}

/// Guild-scoped privacy interaction for store-backed tests: the privacy
/// service validates guild and member as Discord snowflakes (17–20 digits),
/// so the small `GUILD`/`88` fixtures used elsewhere would refuse before any
/// purge. Callers pass real-shaped snowflake IDs for both.
fn privacy_interaction_in(guild: u64, member: u64, subcommand: Option<&str>) -> Interaction {
    let mut interaction = privacy_interaction(member, subcommand);
    set_guild(&mut interaction, Some(Id::new(guild)));
    interaction
}

fn privacy_request_interaction_in(
    guild: u64,
    member: u64,
    subcommand: &str,
    request_id: Option<&str>,
) -> Interaction {
    let nested = request_id
        .map(|request_id| {
            vec![option(
                "request-id",
                CommandOptionValue::String(request_id.to_owned()),
            )]
        })
        .unwrap_or_default();
    let mut interaction = from_member(
        slash(
            "privacy",
            Some(CHANNEL),
            vec![option(subcommand, CommandOptionValue::SubCommand(nested))],
        ),
        member,
        Permissions::empty(),
    );
    set_guild(&mut interaction, Some(Id::new(guild)));
    interaction
}

#[test]
fn privacy_action_decodes_known_analytics_and_deletion_subcommands() {
    assert_eq!(
        privacy_action(&privacy_interaction(88, Some("opt-out"))),
        PrivacyAction::OptOut
    );
    assert_eq!(
        privacy_action(&privacy_interaction(88, Some("opt-in"))),
        PrivacyAction::OptIn
    );
    assert_eq!(
        privacy_action(&privacy_interaction(88, Some("status"))),
        PrivacyAction::Status
    );
    assert_eq!(
        privacy_action(&privacy_interaction(88, Some("delete"))),
        PrivacyAction::DeletionRequest
    );
    assert_eq!(
        privacy_action(&privacy_request_interaction_in(
            100000000000000431,
            100000000000000432,
            "deletion-status",
            Some("del-0123456789abcdef"),
        )),
        PrivacyAction::DeletionStatus
    );
    assert_eq!(
        privacy_action(&privacy_request_interaction_in(
            100000000000000431,
            100000000000000432,
            "deletion-receipt",
            Some("del-0123456789abcdef"),
        )),
        PrivacyAction::DeletionReceipt
    );
    assert_eq!(
        privacy_action(&privacy_interaction(88, None)),
        PrivacyAction::Invalid
    );
    let mut flat = slash(
        "privacy",
        Some(CHANNEL),
        vec![option(
            "opt-out",
            CommandOptionValue::String("yes".to_owned()),
        )],
    );
    flat = from_member(flat, 88, Permissions::empty());
    assert_eq!(privacy_action(&flat), PrivacyAction::Invalid);
    assert_eq!(
        privacy_action(&privacy_interaction(88, Some("erase-everything"))),
        PrivacyAction::Invalid
    );
    let mut component = privacy_interaction(88, Some("opt-out"));
    component.data = None;
    assert_eq!(privacy_action(&component), PrivacyAction::Invalid);
}

#[test]
fn deletion_status_and_receipt_accept_only_a_nested_request_id_string() {
    let request_id = "del-0123456789abcdef";
    let nested = vec![option(
        "deletion-status",
        CommandOptionValue::SubCommand(vec![option(
            "request-id",
            CommandOptionValue::String(request_id.to_owned()),
        )]),
    )];
    let interaction = from_member(
        slash("privacy", Some(CHANNEL), nested),
        88,
        Permissions::empty(),
    );
    assert_eq!(deletion_request_id(&interaction), Some(request_id));
    let unrelated = privacy_request_interaction_in(
        100000000000000431,
        100000000000000432,
        "delete",
        Some(request_id),
    );
    assert_eq!(deletion_request_id(&unrelated), None);

    let malformed = from_member(
        slash(
            "privacy",
            Some(CHANNEL),
            vec![option(
                "deletion-receipt",
                CommandOptionValue::SubCommand(vec![option(
                    "request-id",
                    CommandOptionValue::Integer(123),
                )]),
            )],
        ),
        88,
        Permissions::empty(),
    );
    assert_eq!(deletion_request_id(&malformed), None);
}

/// `/privacy` end to end through gateway dispatch: `opt-out` purges the
/// invoker's guild rows, installs suppression and writes exactly one
/// `member:self-serve` receipt; `status` reports suppression plus the guild
/// switches; `opt-in` clears suppression; the other member's rows survive
/// throughout. Every step defers once and completes with one ephemeral edit.
#[tokio::test]
async fn privacy_command_purges_suppresses_receipts_and_reenables_through_dispatch() {
    use two_bot_cutover::db::{CutoverDb, FunnelWrite};

    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database; no credential fallback");
    let cutover = CutoverDb::from_pool(db.pool().clone());
    const PRIVACY_GUILD: u64 = 100000000000000411;
    const MEMBER_A: u64 = 100000000000000412;
    const MEMBER_B: u64 = 100000000000000413;
    let guild_s = PRIVACY_GUILD.to_string();
    let member_a_s = MEMBER_A.to_string();
    let member_b_s = MEMBER_B.to_string();
    let seed = |member: &str| FunnelWrite {
        member_id: Some(member.to_owned()),
        guild_id: guild_s.clone(),
        event_type: "first_message".to_owned(),
        occurred_at: "2026-10-12T00:00:00Z".to_owned(),
        source: "privacy-command-fixture".to_owned(),
        metadata: Some("{}".to_owned()),
    };
    for member in [&member_a_s, &member_b_s] {
        let (inserted, _) = two_bot_cutover::db::record_event(&cutover, &seed(member))
            .await
            .expect("seed persists before the opt-out");
        assert!(inserted, "seed row for member {member}");
    }

    let (mock, origin) = MockRest::start(Vec::new()).await;
    let executor = ActionExecutor::with_proxy("mock-only-token".into(), Some(origin)).unwrap();
    let mut privacy_gates = gates(false, false);
    privacy_gates.configured_guild = Some(PRIVACY_GUILD);
    let runtime = CommandRuntime::new(
        db.pool().clone(),
        executor.clone(),
        router_with_commands(privacy_gates),
        PRIVACY_GUILD,
        false,
    );

    let events_for = |member: &str| {
        let pool = db.pool().clone();
        let guild = guild_s.clone();
        let member = member.to_owned();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events WHERE guild_id = $1 AND member_id = $2",
            )
            .bind(guild)
            .bind(member)
            .fetch_one(&pool)
            .await
            .expect("events count reads")
        }
    };
    let suppressed = |member: &str| {
        let pool = db.pool().clone();
        let guild = guild_s.clone();
        let member = member.to_owned();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)",
            )
            .bind(guild)
            .bind(member)
            .fetch_one(&pool)
            .await
            .expect("suppression reads")
        }
    };

    runtime
        .on_interaction(&privacy_interaction_in(
            PRIVACY_GUILD,
            MEMBER_A,
            Some("opt-out"),
        ))
        .await;
    assert_eq!(
        events_for(&member_a_s).await,
        0,
        "opt-out purges the invoker rows"
    );
    assert_eq!(
        events_for(&member_b_s).await,
        1,
        "other member rows survive"
    );
    assert!(
        suppressed(&member_a_s).await,
        "opt-out installs suppression"
    );
    assert!(
        !suppressed(&member_b_s).await,
        "no suppression for anyone else"
    );
    let receipts: Vec<(String, String, String)> =
        sqlx::query_as("SELECT guild_id, member_id, actor FROM privacy_opt_out_audit")
            .fetch_all(db.pool())
            .await
            .expect("receipt reads");
    assert_eq!(receipts.len(), 1, "exactly one audit receipt");
    assert_eq!(
        receipts[0],
        (
            guild_s.clone(),
            member_a_s.clone(),
            "member:self-serve".to_owned()
        ),
        "receipt scopes the pair with a subject-free actor label"
    );
    let (inserted, _) = two_bot_cutover::db::record_event(&cutover, &seed(&member_a_s))
        .await
        .expect("post-purge write attempts");
    assert!(!inserted, "suppressed pair stays dropped");

    runtime
        .on_interaction(&privacy_interaction_in(
            PRIVACY_GUILD,
            MEMBER_A,
            Some("status"),
        ))
        .await;
    runtime
        .on_interaction(&privacy_interaction_in(
            PRIVACY_GUILD,
            MEMBER_A,
            Some("opt-in"),
        ))
        .await;
    assert!(!suppressed(&member_a_s).await, "opt-in clears suppression");
    assert_eq!(events_for(&member_a_s).await, 0, "opt-in restores nothing");
    runtime
        .on_interaction(&privacy_interaction_in(
            PRIVACY_GUILD,
            MEMBER_A,
            Some("status"),
        ))
        .await;
    runtime
        .on_interaction(&privacy_interaction_in(PRIVACY_GUILD, MEMBER_A, None))
        .await;
    assert_eq!(
        events_for(&member_b_s).await,
        1,
        "usage path writes nothing"
    );

    let mut dm = privacy_interaction_in(PRIVACY_GUILD, MEMBER_A, Some("status"));
    dm.guild_id = None;
    crate::privacy_command::privacy_command(db.pool(), &executor, &dm, None, None).await;

    let callbacks = mock.posts_to("/callback").await;
    assert_eq!(callbacks.len(), 5, "one defer per dispatched command");
    for callback in &callbacks {
        let body: serde_json::Value = serde_json::from_slice(&callback.body).unwrap();
        assert_eq!(body["type"], 5, "defer before any store work");
        assert_eq!(body["data"]["flags"], 64, "defer stays ephemeral");
    }
    let edits: Vec<serde_json::Value> = mock
        .requests()
        .iter()
        .filter(|r| r.method == "PATCH" && r.path.ends_with("/@original"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(
        edits.len(),
        6,
        "one completion edit per command plus the direct call"
    );
    let text = |index: usize| {
        edits[index]["content"]
            .as_str()
            .expect("edit carries text")
            .to_owned()
    };
    assert!(
        text(0).contains("opted out of analytics"),
        "opt-out confirms, got: {}",
        text(0)
    );
    assert!(
        text(1).contains("opted out") && text(1).contains("presence on"),
        "status reports suppression plus switches, got: {}",
        text(1)
    );
    assert!(
        text(2).contains("back on"),
        "opt-in confirms, got: {}",
        text(2)
    );
    assert!(
        text(3).contains("Analytics for you in this server: on"),
        "status reports restored persistence, got: {}",
        text(3)
    );
    assert!(
        text(4).contains("/privacy opt-out"),
        "unknown shape teaches usage, got: {}",
        text(4)
    );
    assert!(
        text(5).contains("only works in a server"),
        "guild-less call refuses, got: {}",
        text(5)
    );
    for edit in &edits {
        let content = edit["content"].as_str().unwrap_or_default();
        assert!(!content.contains("token-"), "no interaction token echoes");
        assert!(!content.contains("@everyone"), "no mass mentions");
    }
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}

/// `/privacy` deletion commands cross the real gateway dispatcher with the
/// interaction-derived guild/member pair; another member cannot read status or
/// the completed receipt. Completion is synthesized only inside this disposable
/// database so the test does not enable retention execution or run the scheduler.
#[tokio::test]
async fn privacy_deletion_dispatch_binds_request_status_and_receipt_to_invoker() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database; no credential fallback");
    const PRIVACY_GUILD: u64 = 100000000000000431;
    const MEMBER_A: u64 = 100000000000000432;
    const MEMBER_B: u64 = 100000000000000433;
    const DELETE_INTERACTION: u64 = 100000000000000434;
    const NEXT_DELETE_INTERACTION: u64 = 100000000000000435;
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let executor = ActionExecutor::with_proxy("mock-only-token".into(), Some(origin)).unwrap();
    let mut privacy_gates = gates(false, false);
    privacy_gates.configured_guild = Some(PRIVACY_GUILD);
    let runtime = CommandRuntime::new(
        db.pool().clone(),
        executor,
        router_with_commands(privacy_gates),
        PRIVACY_GUILD,
        false,
    );

    let dismissed = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&dismissed);
    runtime.set_voice_beacon_dismissal(Arc::new(move |guild, member| {
        observed
            .lock()
            .expect("dismissed beacons")
            .push((guild, member));
    }));

    let mut delete = privacy_request_interaction_in(PRIVACY_GUILD, MEMBER_A, "delete", None);
    delete.id = Id::new(DELETE_INTERACTION);
    runtime.on_interaction(&delete).await;
    assert_eq!(
        *dismissed.lock().expect("dismissal"),
        [(PRIVACY_GUILD, MEMBER_A)]
    );

    let request: (String, String, String, String) = sqlx::query_as(
        "SELECT request_id, guild_id, user_id, status FROM retention_deletion_requests \
         WHERE guild_id = $1 AND user_id = $2",
    )
    .bind(PRIVACY_GUILD.to_string())
    .bind(MEMBER_A.to_string())
    .fetch_one(db.pool())
    .await
    .expect("live dispatch queued a requester-bound deletion");
    assert_eq!(request.1, PRIVACY_GUILD.to_string());
    assert_eq!(request.2, MEMBER_A.to_string());
    assert_eq!(request.3, "pending");

    runtime
        .on_interaction(&privacy_request_interaction_in(
            PRIVACY_GUILD,
            MEMBER_A,
            "deletion-status",
            Some(&request.0),
        ))
        .await;
    runtime
        .on_interaction(&privacy_request_interaction_in(
            PRIVACY_GUILD,
            MEMBER_B,
            "deletion-status",
            Some(&request.0),
        ))
        .await;

    sqlx::query(
        "UPDATE retention_deletion_requests \
         SET status = 'completed', completed_at = clock_timestamp(), receipt_id = 'test-receipt' \
         WHERE request_id = $1",
    )
    .bind(&request.0)
    .execute(db.pool())
    .await
    .expect("fixture marks this disposable-ledger row completed");
    runtime.on_interaction(&delete).await;
    assert_eq!(dismissed.lock().expect("dismissal").len(), 1);

    let retried_requests: Vec<(String, String)> = sqlx::query_as(
        "SELECT request_id, status FROM retention_deletion_requests \
         WHERE guild_id = $1 AND user_id = $2",
    )
    .bind(PRIVACY_GUILD.to_string())
    .bind(MEMBER_A.to_string())
    .fetch_all(db.pool())
    .await
    .expect("read ledger after retrying the same interaction");
    assert_eq!(
        retried_requests,
        vec![(request.0.clone(), "completed".to_owned())],
        "same-interaction retry reuses the completed request without inserting a row"
    );
    runtime
        .on_interaction(&privacy_request_interaction_in(
            PRIVACY_GUILD,
            MEMBER_A,
            "deletion-receipt",
            Some(&request.0),
        ))
        .await;
    runtime
        .on_interaction(&privacy_request_interaction_in(
            PRIVACY_GUILD,
            MEMBER_B,
            "deletion-receipt",
            Some(&request.0),
        ))
        .await;

    let mut next_delete = delete.clone();
    next_delete.id = Id::new(NEXT_DELETE_INTERACTION);
    runtime.on_interaction(&next_delete).await;
    let requests: Vec<(String, String)> = sqlx::query_as(
        "SELECT request_id, status FROM retention_deletion_requests \
         WHERE guild_id = $1 AND user_id = $2",
    )
    .bind(PRIVACY_GUILD.to_string())
    .bind(MEMBER_A.to_string())
    .fetch_all(db.pool())
    .await
    .expect("read ledger after a distinct deletion interaction");
    assert_eq!(requests.len(), 2, "a distinct tap queues a second request");
    assert!(
        requests.contains(&(request.0.clone(), "completed".to_owned())),
        "the original completed request remains settled"
    );
    let (next_request_id, next_status) = requests
        .iter()
        .find(|(request_id, _)| request_id != &request.0)
        .expect("the new interaction has a different request id");
    assert_eq!(next_status, "pending");

    let edits: Vec<serde_json::Value> = mock
        .requests()
        .iter()
        .filter(|request| request.method == "PATCH" && request.path.ends_with("/@original"))
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(
        edits.len(),
        7,
        "each dispatched command completes its defer"
    );
    assert!(edits[0]["content"].as_str().unwrap().contains("pending"));
    assert!(edits[1]["content"].as_str().unwrap().contains("pending"));
    assert_eq!(
        edits[2]["content"], "Privacy command failed; try again.",
        "another member cannot read the request status"
    );
    let retry_reply = edits[3]["content"].as_str().unwrap();
    assert!(retry_reply.contains(&request.0));
    assert!(retry_reply.contains("already accepted"));
    assert!(retry_reply.contains("check its current status"));
    assert!(!retry_reply.contains("queued"));
    assert!(edits[4]["content"]
        .as_str()
        .unwrap()
        .contains("erasable rows in the member erasure plan"));
    assert_eq!(
        edits[5]["content"], "Privacy command failed; try again.",
        "another member cannot read the completion receipt"
    );
    let next_reply = edits[6]["content"].as_str().unwrap();
    assert!(next_reply.contains("queued as pending"));
    assert!(next_reply.contains(next_request_id));
    assert!(!next_reply.contains(&request.0));
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}

/// `/privacy opt-out` abuse guards through gateway dispatch: a repeat tap
/// while suppressed returns the already-opted-out reply, and a rapid re-opt
/// right after opt-in returns the cooldown reply. Both early returns skip
/// `opt_out_member` — the only `LOCK TABLE ... SHARE ROW EXCLUSIVE` on this
/// path — so neither writes a new receipt. Backdating the receipt past the
/// cooldown restores the full purge. Receipt count is the observable proxy:
/// every purge writes exactly one receipt, every skipped purge writes none.
#[tokio::test]
async fn privacy_command_repeat_opt_out_skips_purge_and_cooldown_blocks_rapid_reopt() {
    use two_bot_cutover::db::{CutoverDb, FunnelWrite};

    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database; no credential fallback");
    let cutover = CutoverDb::from_pool(db.pool().clone());
    const GUARD_GUILD: u64 = 100000000000000421;
    const GUARD_MEMBER: u64 = 100000000000000422;
    let guild_s = GUARD_GUILD.to_string();
    let member_s = GUARD_MEMBER.to_string();
    let (inserted, _) = two_bot_cutover::db::record_event(
        &cutover,
        &FunnelWrite {
            member_id: Some(member_s.clone()),
            guild_id: guild_s.clone(),
            event_type: "first_message".to_owned(),
            occurred_at: "2026-10-12T00:00:00Z".to_owned(),
            source: "privacy-guard-fixture".to_owned(),
            metadata: Some("{}".to_owned()),
        },
    )
    .await
    .expect("seed persists before the opt-out");
    assert!(inserted, "seed row for the guard member");

    let (mock, origin) = MockRest::start(Vec::new()).await;
    let executor = ActionExecutor::with_proxy("mock-only-token".into(), Some(origin)).unwrap();
    let mut privacy_gates = gates(false, false);
    privacy_gates.configured_guild = Some(GUARD_GUILD);
    let runtime = CommandRuntime::new(
        db.pool().clone(),
        executor.clone(),
        router_with_commands(privacy_gates),
        GUARD_GUILD,
        false,
    );

    async fn receipts(pool: &sqlx::Pool<sqlx::Postgres>, guild: &str, member: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM privacy_opt_out_audit WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(guild)
        .bind(member)
        .fetch_one(pool)
        .await
        .expect("receipt reads")
    }

    async fn suppressed(pool: &sqlx::Pool<sqlx::Postgres>, guild: &str, member: &str) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)",
        )
        .bind(guild)
        .bind(member)
        .fetch_one(pool)
        .await
        .expect("suppression reads")
    }

    runtime
        .on_interaction(&privacy_interaction_in(
            GUARD_GUILD,
            GUARD_MEMBER,
            Some("opt-out"),
        ))
        .await;
    assert_eq!(receipts(db.pool(), &guild_s, &member_s).await, 1);
    assert!(suppressed(db.pool(), &guild_s, &member_s).await);

    runtime
        .on_interaction(&privacy_interaction_in(
            GUARD_GUILD,
            GUARD_MEMBER,
            Some("opt-out"),
        ))
        .await;
    assert_eq!(
        receipts(db.pool(), &guild_s, &member_s).await,
        1,
        "repeat opt-out writes no new receipt, so no purge ran"
    );
    assert!(suppressed(db.pool(), &guild_s, &member_s).await);

    runtime
        .on_interaction(&privacy_interaction_in(
            GUARD_GUILD,
            GUARD_MEMBER,
            Some("opt-in"),
        ))
        .await;
    assert!(!suppressed(db.pool(), &guild_s, &member_s).await);
    assert_eq!(receipts(db.pool(), &guild_s, &member_s).await, 1);

    runtime
        .on_interaction(&privacy_interaction_in(
            GUARD_GUILD,
            GUARD_MEMBER,
            Some("opt-out"),
        ))
        .await;
    assert_eq!(
        receipts(db.pool(), &guild_s, &member_s).await,
        1,
        "cooldown re-opt writes no new receipt, so no purge ran"
    );
    assert!(
        !suppressed(db.pool(), &guild_s, &member_s).await,
        "cooldown path installs no suppression"
    );

    sqlx::query(
        "UPDATE privacy_opt_out_audit
         SET opted_out_at = clock_timestamp() - make_interval(mins => 11)
         WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(&guild_s)
    .bind(&member_s)
    .execute(db.pool())
    .await
    .expect("backdate writes");
    runtime
        .on_interaction(&privacy_interaction_in(
            GUARD_GUILD,
            GUARD_MEMBER,
            Some("opt-out"),
        ))
        .await;
    assert_eq!(
        receipts(db.pool(), &guild_s, &member_s).await,
        2,
        "post-cooldown opt-out purges again"
    );
    assert!(suppressed(db.pool(), &guild_s, &member_s).await);

    let edits: Vec<serde_json::Value> = mock
        .requests()
        .iter()
        .filter(|r| r.method == "PATCH" && r.path.ends_with("/@original"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(edits.len(), 5, "one completion edit per command");
    let text = |index: usize| {
        edits[index]["content"]
            .as_str()
            .expect("edit carries text")
            .to_owned()
    };
    assert!(
        text(0).contains("opted out of analytics"),
        "first purge confirms, got: {}",
        text(0)
    );
    assert!(
        text(1).contains("already opted out"),
        "repeat tap reports suppression, got: {}",
        text(1)
    );
    assert!(
        text(2).contains("back on"),
        "opt-in confirms, got: {}",
        text(2)
    );
    assert!(
        text(3).contains("recently"),
        "cooldown asks to retry later, got: {}",
        text(3)
    );
    assert!(
        text(4).contains("opted out of analytics"),
        "post-cooldown purge confirms, got: {}",
        text(4)
    );
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}

fn stale_unknown_component(
    custom_id: &str,
    component_type: ComponentType,
    values: Vec<String>,
) -> Interaction {
    let mut interaction = slash("unused", Some(CHANNEL), Vec::new());
    interaction.kind = InteractionType::MessageComponent;
    interaction.data = Some(InteractionData::MessageComponent(Box::new(
        MessageComponentInteractionData {
            custom_id: custom_id.to_owned(),
            component_type,
            resolved: None,
            values,
        },
    )));
    interaction
}

fn assert_one_expired_reply(requests: &[RestRequest]) {
    use two_bot_core::router::replies::EXPIRED_COMPONENT_REPLY;

    assert_eq!(requests.len(), 1, "one callback, zero other effects");
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert!(
        request.path.ends_with("/callback"),
        "callback path: {}",
        request.path
    );
    let reply: serde_json::Value = serde_json::from_slice(&request.body).expect("reply json");
    assert_eq!(reply["type"], 4, "immediate response, not a defer");
    assert_eq!(reply["data"]["flags"], 64, "ephemeral");
    assert_eq!(reply["data"]["content"], EXPIRED_COMPONENT_REPLY);
}

#[tokio::test]
async fn voice_ballot_and_beacon_buttons_stay_silent() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let mut voice_gates = gates(true, true);
    voice_gates.voice = true;
    let runtime = runtime_without_db(voice_gates, true, origin);
    for custom_id in [
        "votekick:7000000111222333444:yes",
        "votekick:7000000111222333444:no",
        "two:beacon:note:4",
    ] {
        let button = stale_unknown_component(custom_id, ComponentType::Button, Vec::new());
        runtime.on_interaction(&button).await;
    }
    assert!(
        mock.requests().is_empty(),
        "voice controls belong to the voice sink"
    );
    mock.shutdown().await;
}

/// The voice sink answers these, so a burst must not take this member's
/// command slots or draw a second, busy reply.
#[tokio::test]
async fn voice_button_bursts_never_enter_the_command_lane() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let mut voice_gates = gates(true, true);
    voice_gates.voice = true;
    let runtime = runtime_without_db(voice_gates, true, origin);
    runtime.enable_lobby_beacon();
    for custom_id in ["votekick:7000000111222333444:yes", "two:beacon:role:4"] {
        let button = stale_unknown_component(custom_id, ComponentType::Button, Vec::new());
        let event = Event::InteractionCreate(Box::new(InteractionCreate(button)));
        for press in 0..=crate::interaction_admission::PER_USER_IN_FLIGHT {
            assert!(runtime.dispatch(&event), "{custom_id} press {press}");
        }
    }
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

/// The lobby service runs its own flow for these, so a second flow here would
/// count one use twice.
#[tokio::test]
async fn only_lobby_controls_the_lobby_service_owns_skip_the_command_lane() {
    let press = || stale_unknown_component("two:beacon:role:4", ComponentType::Button, Vec::new());
    let lobby = || {
        [
            slash("quiet", Some(CHANNEL), Vec::new()),
            slash("lobby-note", Some(CHANNEL), Vec::new()),
            press(),
        ]
    };
    let foreign_app = lobby().map(|mut interaction| {
        interaction.application_id = Id::new(9999);
        interaction
    });
    let foreign_guild = lobby().map(|mut interaction| {
        interaction.guild_id = Some(Id::new(3333));
        if let Some(InteractionData::ApplicationCommand(command)) = &mut interaction.data {
            command.guild_id = Some(Id::new(3333));
        }
        interaction
    });
    for (case, enabled, interactions, expected) in [
        ("owned", true, lobby(), 0),
        ("lobby controls off", false, lobby(), 3),
        ("another application", true, foreign_app, 3),
        ("another server", true, foreign_guild, 3),
    ] {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let mut voice_gates = gates(true, true);
        voice_gates.voice = true;
        let pool_wait = Duration::from_millis(50);
        let runtime = runtime_with_refused_pool(voice_gates, true, origin, pool_wait);
        runtime.set_identity(1111, 1111);
        if enabled {
            runtime.enable_lobby_beacon();
        }
        let capture = crate::logging::Capture::default();
        let _default =
            tracing::subscriber::set_default(crate::logging::capture_subscriber(capture.clone()));
        let completed = || {
            let lines = capture.lines();
            let done = lines
                .iter()
                .filter(|line| line["msg"] == "interaction_completed");
            done.count()
        };
        // Another member's command, admitted last, so its completion ends the wait.
        let mut last = slash("no-such-command", Some(CHANNEL), Vec::new());
        last.member.as_mut().expect("guild member").user = Some(user(89, false));
        for interaction in interactions.into_iter().chain([last]) {
            let event = Event::InteractionCreate(Box::new(InteractionCreate(interaction)));
            assert!(runtime.dispatch(&event), "{case}");
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while completed() <= expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: {} completions", completed()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(completed(), expected + 1, "{case}");
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn bot_only_on_member_user_stays_silent() {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_without_db(gates(true, true), true, origin);
    let mut button = stale_unknown_component(
        "two:stale-widget:deadbeef",
        ComponentType::Button,
        Vec::new(),
    );
    button
        .member
        .as_mut()
        .expect("guild member")
        .user
        .as_mut()
        .expect("member user")
        .bot = true;
    assert!(
        !button.user.as_ref().expect("top-level user").bot,
        "top-level user stays non-bot: pins the member arm alone"
    );
    runtime.on_interaction(&button).await;
    assert!(
        mock.requests().is_empty(),
        "bot on member.user only stays silent"
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn cross_channel_replaced_self_role_gets_expired_reply() {
    use std::collections::HashSet;
    use two_bot_core::self_roles::{
        self_role_custom_id, PanelMode, SelfRoleGates, SelfRoleOption, SelfRolePanel,
    };
    use two_bot_cutover::self_role_store::SelfRoleStore;

    use crate::self_role_handlers::SelfRoleService;
    use crate::self_role_runtime::SelfRoleRuntime;

    const SR_GUILD: u64 = 100_000_000_000_000_001;
    const OLD_CHANNEL: u64 = 100_000_000_000_000_007;
    const OLD_MESSAGE: u64 = 100_000_000_000_000_008;
    const NEW_CHANNEL: &str = "100000000000000017";
    const NEW_MESSAGE: &str = "100000000000000018";
    const SR_USER: u64 = 100_000_000_000_000_002;
    const SR_BOT: &str = "100000000000000003";
    const SR_EVENT: u64 = 100_000_000_000_000_011;

    let (mock, origin) = MockRest::start(Vec::new()).await;
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool");
    let executor = ActionExecutor::with_proxy("test-token".to_owned(), Some(origin.clone()))
        .expect("mock executor");
    let service = Arc::new(
        SelfRoleService::new(
            SelfRoleRuntime {
                store: SelfRoleStore::new(pool.clone()),
                executor: executor.clone(),
                guild_id: SR_GUILD.to_string(),
                bot_id: SR_BOT.to_owned(),
            },
            SelfRoleGates {
                panels: vec![SelfRolePanel {
                    id: "games".into(),
                    channel_id: NEW_CHANNEL.into(),
                    message_id: NEW_MESSAGE.into(),
                    mode: PanelMode::Button,
                    exclusive: false,
                    color: false,
                    options: vec![SelfRoleOption {
                        key: "new".into(),
                        label: "New".into(),
                        role_id: "100000000000000004".into(),
                        permissions: "0".into(),
                        emoji: None,
                        description: None,
                    }],
                }],
                dry_run: false,
            },
            &[SR_GUILD.to_string()].into_iter().collect::<HashSet<_>>(),
        )
        .expect("self-role service"),
    );
    let runtime = CommandRuntime::new_with_self_roles(
        pool,
        executor,
        router_with_commands(RouterGates {
            configured_guild: Some(SR_GUILD),
            scorecard: false,
            automations: true,
            announcements: true,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: true,
            onboarding_picker: false,
            session_picker: false,
        }),
        SR_GUILD,
        true,
        service,
    );
    let mut press = slash("unused", Some(OLD_CHANNEL), Vec::new());
    press.guild_id = Some(Id::new(SR_GUILD));
    press.id = Id::new(SR_EVENT);
    press.kind = InteractionType::MessageComponent;
    press
        .member
        .as_mut()
        .expect("guild member")
        .user
        .as_mut()
        .expect("member user")
        .id = Id::new(SR_USER);
    let mut source = message(1, OLD_CHANNEL, false, Some(SR_GUILD));
    source.id = Id::new(OLD_MESSAGE);
    press.message = Some(source);
    press.data = Some(InteractionData::MessageComponent(Box::new(
        MessageComponentInteractionData {
            custom_id: self_role_custom_id("games", Some("new")),
            component_type: ComponentType::Button,
            resolved: None,
            values: Vec::new(),
        },
    )));
    runtime.on_interaction(&press).await;
    assert_one_expired_reply(&mock.requests());
    mock.shutdown().await;
}

/// A `/music` invocation carrying the command ID Discord confirmed.
fn music_invocation(interaction_id: u64, command_id: u64) -> Interaction {
    let mut invocation = slash("music", Some(CHANNEL), Vec::new());
    invocation.id = Id::new(interaction_id);
    let Some(InteractionData::ApplicationCommand(command)) = invocation.data.as_mut() else {
        unreachable!();
    };
    command.id = Id::new(command_id);
    invocation
}

/// A guild receipt with built-in `/music` at `music_id`, or none when retired.
fn music_receipt(
    defs: &[two_bot_core::CommandDefinition],
    music_id: Option<u64>,
) -> Vec<twilight_model::application::command::Command> {
    let mut receipt = two_bot_discord::publish_commands(defs);
    receipt.retain(|command| music_id.is_some() || command.name != "music");
    for command in &mut receipt {
        if command.name == "music" {
            command.id = music_id.map(Id::new);
        }
    }
    receipt
}

#[tokio::test]
async fn music_ingress_decision_survives_a_republication() {
    let gates = gates(true, false);
    let router = router_with_commands(gates);
    router.enable_music(false);
    let defs = router.publish_set(&[]).expect("guild registry");
    let body = |receipt| RestResponse {
        body: Some(serde_json::to_string(&receipt).expect("registry receipt")),
        ..RestResponse::status(200)
    };
    let (mock, origin) = MockRest::start_script(vec![
        body(music_receipt(&defs, Some(9002))),
        body(music_receipt(&defs, Some(9004))),
    ])
    .await;
    let runtime = runtime_without_db(gates, true, origin);
    runtime.router().enable_music(false);
    runtime
        .publish_registry_checked(Some(1111))
        .await
        .expect("first publication");

    let in_flight = music_invocation(5001, 9002);
    assert!(runtime.dispatch(&interaction_event(in_flight.clone())));
    assert!(runtime.music_yielded(&in_flight));

    runtime
        .publish_registry_checked(Some(1111))
        .await
        .expect("republication");
    assert!(!runtime.music_owns_interaction(&in_flight));
    assert!(runtime.music_yielded(&in_flight));
    let late = music_invocation(5002, 9002);
    assert!(!runtime.yield_to_music(&late));
    assert!(!runtime.music_yielded(&late));
    let fresh = music_invocation(5003, 9004);
    assert!(runtime.yield_to_music(&fresh) && runtime.music_yielded(&fresh));
    assert_eq!(mock.requests().len(), 2);
    mock.shutdown().await;
}

#[tokio::test]
async fn event_tools_host_settings_use_private_dispatch_and_respect_purge() {
    use crate::guild_event_tools::execute;
    use two_bot_core::guild_event_tools::COMMAND;
    use CommandOptionValue::{Integer, String as Text, SubCommand};

    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, joined_at) VALUES ($1, '4444', '2014-12-01')",
    )
    .bind(GUILD_S)
    .execute(&db.pool)
    .await
    .unwrap();
    let (mock, origin) =
        MockRest::start_script(vec![RestResponse::status(204), RestResponse::status(200)]).await;
    let rest = executor_at(origin);
    let command = |verb, options| {
        let options = vec![option(verb, SubCommand(options))];
        let interaction = slash(COMMAND, Some(CHANNEL), options);
        from_member(interaction, 4444, Permissions::MANAGE_EVENTS)
    };
    let slot = || option("slot", Integer(1));
    let run =
        async |verb, options| execute(GUILD, &db.pool, &rest, &command(verb, options), 0).await;
    let router = router_with_commands(gates(false, false));
    router.enable_event_tools();
    router.confirm_optional_command_publication(&router.publish_set(&[]).unwrap());
    let runtime = Arc::new(CommandRuntime::new(
        db.pool.clone(),
        rest.clone(),
        router,
        GUILD,
        false,
    ));
    let save = command(
        "save",
        vec![slot(), option("title", Text("Games @everyone".into()))],
    );
    assert!(execute(GUILD + 1, &db.pool, &rest, &save, 0).await.is_err());
    let expired = Instant::now()
        - Duration::from_millis(two_bot_discord::executor::RECEIPT_ADMISSION_BUDGET_MS);
    let event = interaction_event(save.clone());
    preview_callback_acceptance::dispatch_worker(|| {
        assert!(runtime.dispatch_received(&event, true, expired, "2026-01-01T00:00:00Z"));
    })
    .await
    .expect("expired event-tools worker completed");
    assert!(mock.requests().is_empty());
    assert!(run("show", vec![slot()]).await.is_err());

    runtime.on_interaction_with_live(&save, None).await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let defer: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(defer["type"], 5);
    assert_eq!(defer["data"]["flags"], 64);
    assert_eq!(requests[1].method, "PATCH");
    assert_eq!(
        run("show", vec![slot()]).await.unwrap(),
        "Games @\u{200b}everyone"
    );
    for (minutes, expected) in [(None, 15), (Some(45), 45), (None, 45)] {
        let options = minutes.map(|value| option("minutes", Integer(value)));
        let reply = run("reminder", options.into_iter().collect())
            .await
            .unwrap();
        assert!(reply.contains(&format!(" {expected} minutes")));
    }
    assert!(run("reminder", vec![option("minutes", Integer(121))])
        .await
        .is_err());

    run("delete", vec![slot()]).await.unwrap();
    assert!(run("show", vec![slot()]).await.is_err());
    sqlx::query("INSERT INTO retention_guild_purge_queue (guild_id) VALUES ($1)")
        .bind(GUILD_S)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(run(
        "save",
        vec![slot(), option("title", Text("New event".into()))]
    )
    .await
    .is_err());
    assert!(run("reminder", vec![option("minutes", Integer(75))])
        .await
        .is_err());
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn event_tools_schedule_checks_voice_permissions_and_replays_receipts() {
    use crate::guild_event_tools::execute;
    use two_bot_core::guild_event_tools::COMMAND;
    use CommandOptionValue::{Channel, Integer, String as Text, SubCommand};

    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, joined_at) VALUES ($1, '4444', '2014-12-01')",
    )
    .bind(GUILD_S)
    .execute(&db.pool)
    .await
    .unwrap();
    let at = "2027-01-30T20:00:00Z";
    let response = serde_json::json!({
        "id": "9001", "guild_id": GUILD_S, "channel_id": CHANNEL_S,
        "name": "Games", "scheduled_start_time": at,
        "scheduled_end_time": "2027-01-30T21:00:00Z", "status": 1,
    });
    let mut unmirrored = response.clone();
    unmirrored["id"] = serde_json::json!("9002");
    unmirrored["name"] = serde_json::json!("Unmirrored");
    let (mock, origin) = MockRest::start_script(vec![
        RestResponse {
            body: Some(r#"{"retry_after":0.001}"#.into()),
            ..RestResponse::status(429)
        },
        RestResponse::status(403),
        RestResponse {
            body: Some(response.to_string()),
            ..RestResponse::status(201)
        },
        RestResponse {
            body: Some(response.to_string()),
            ..RestResponse::status(200)
        },
        RestResponse {
            body: Some(unmirrored.to_string()),
            ..RestResponse::status(201)
        },
        RestResponse {
            body: Some(unmirrored.to_string()),
            ..RestResponse::status(200)
        },
        RestResponse::status(201),
    ])
    .await;
    let rest = executor_at(origin);
    let command = |verb, options| {
        let options = vec![option(verb, SubCommand(options))];
        let interaction = slash(COMMAND, Some(CHANNEL), options);
        from_member(interaction, 4444, Permissions::MANAGE_EVENTS)
    };
    let slot = || option("slot", Integer(1));
    let run =
        async |verb, options| execute(GUILD, &db.pool, &rest, &command(verb, options), 0).await;
    run("save", vec![slot(), option("title", Text("Games".into()))])
        .await
        .unwrap();
    let schedule = |permissions: Permissions| {
        let mut interaction = command(
            "schedule",
            vec![
                slot(),
                option("channel", Channel(Id::new(CHANNEL))),
                option("at", Text(at.into())),
            ],
        );
        if let Some(InteractionData::ApplicationCommand(data)) = &mut interaction.data {
            data.resolved = Some(
                serde_json::from_value(serde_json::json!({
                    "channels": { (CHANNEL_S): {
                        "id": CHANNEL_S, "name": "Games", "type": 2,
                        "permissions": permissions.bits().to_string(),
                    }}
                }))
                .unwrap(),
            );
        }
        interaction
    };
    let connect = Permissions::VIEW_CHANNEL | Permissions::CONNECT;
    let now = 1_798_761_600_000;
    let submit =
        async |interaction: &Interaction| execute(GUILD, &db.pool, &rest, interaction, now).await;
    assert!(submit(&schedule(connect)).await.is_err());
    assert!(mock.requests().is_empty());
    let allowed = schedule(connect | Permissions::CREATE_EVENTS);
    for _ in 0..2 {
        assert_eq!(
            submit(&allowed).await,
            Err("Event creation was refused. Try again shortly.")
        );
    }
    let receipt = submit(&allowed).await.unwrap();
    assert!(receipt.ends_with("/9001"));
    let mut retry = allowed.clone();
    retry.id = Id::new(7000);
    assert_eq!(submit(&retry).await.unwrap(), receipt);
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].method, "GET");
    let path = format!("/api/v10/guilds/{GUILD}/scheduled-events");
    assert_eq!(requests[2].path, path);
    let body: serde_json::Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "name": "Games", "entity_type": 2, "channel_id": CHANNEL_S, "privacy_level": 2,
            "scheduled_start_time": "2027-01-30T20:00:00.000Z",
            "scheduled_end_time": "2027-01-30T21:00:00.000Z",
        })
    );
    sqlx::query("ALTER TABLE scheduled_events ADD CHECK (name <> 'Unmirrored')")
        .execute(&db.pool)
        .await
        .unwrap();
    run(
        "save",
        vec![slot(), option("title", Text("Unmirrored".into()))],
    )
    .await
    .unwrap();
    for interaction in [&allowed, &retry] {
        assert!(submit(interaction).await.unwrap().ends_with("/9002"));
    }
    let save_options = || vec![slot(), option("title", Text("A new event".into()))];
    run("save", save_options()).await.unwrap();
    for interaction in [&allowed, &retry] {
        assert!(submit(interaction)
            .await
            .expect_err("unconfirmed event")
            .contains("Check Discord Events"));
    }
    assert_eq!(mock.requests().len(), 7);

    mock.shutdown().await;
    db.close().await;
}

/// Run `work` in `interaction`'s flow with the production log layer. Returns
/// the single reply edit's content and the `interaction_completed` line.
async fn flow_edit(
    mock: &MockRest,
    interaction: &Interaction,
    work: impl std::future::Future<Output = ()>,
) -> (String, serde_json::Value) {
    let capture = crate::logging::Capture::default();
    let _default =
        tracing::subscriber::set_default(crate::logging::capture_subscriber(capture.clone()));
    two_bot_discord::flow::in_interaction_flow(interaction, work).await;
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|request| request.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), 1, "one reply edit");
    let body: serde_json::Value = serde_json::from_slice(&edits[0].body).expect("edit body");
    let completed = capture
        .lines()
        .into_iter()
        .find(|line| line["msg"] == "interaction_completed")
        .expect("completion line");
    (
        body["content"].as_str().unwrap_or_default().to_owned(),
        completed,
    )
}

/// An operational moderation failure (the bot identity read fails) ends with
/// the flow's exact `Ref:`; a strict-decode refusal keeps its plain copy.
#[tokio::test]
async fn member_moderation_failure_shows_its_reference_and_a_refusal_does_not() {
    let _metrics = MODERATION_METRICS_LOCK.lock().await;
    let (mock, origin) = MockRest::start(vec![200, 500, 200]).await;
    let runtime = runtime_with_member(member_gates(), origin, lazy_pool());
    let interaction = member_slash("ban");
    let reference = two_bot_core::reference::Reference::from_snowflake(interaction.id.get());
    let (reply, completed) =
        flow_edit(&mock, &interaction, runtime.on_interaction(&interaction)).await;
    assert_eq!(
        reply,
        format!("Moderation command failed; try again.\n-# Ref: {reference}")
    );
    assert_eq!(completed["outcome"], "failed");
    assert_eq!(completed["ref"], reference.to_string());
    mock.shutdown().await;

    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = runtime_with_member(member_gates(), origin, lazy_pool());
    let mut refused = slash("ban", Some(CHANNEL), Vec::new());
    refused.member.as_mut().unwrap().permissions = Some(Permissions::all());
    let (reply, completed) = flow_edit(&mock, &refused, runtime.on_interaction(&refused)).await;
    assert!(!reply.is_empty() && !reply.contains("Ref:"), "{reply}");
    assert_eq!(completed["outcome"], "ok");
    mock.shutdown().await;
}

/// `/moderation-recent` cannot establish the actor: the unavailable reply ends
/// with the flow's exact `Ref:`. An invalid page is the member's own input and
/// stays plain.
#[tokio::test]
async fn moderation_recent_unavailable_shows_its_reference_and_a_refusal_does_not() {
    let run = |interaction: Interaction| async move {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let executor = ActionExecutor::with_proxy("test-token".to_owned(), Some(origin))
            .expect("mock executor");
        let pool = lazy_pool();
        let work =
            crate::moderation_recent_command::handle_command(&pool, GUILD, &executor, &interaction);
        let result = flow_edit(&mock, &interaction, work).await;
        mock.shutdown().await;
        result
    };
    let mut anonymous = slash("moderation-recent", Some(CHANNEL), Vec::new());
    (anonymous.member, anonymous.user) = (None, None);
    let reference = two_bot_core::reference::Reference::from_snowflake(anonymous.id.get());
    let (reply, completed) = run(anonymous).await;
    assert_eq!(
        reply,
        format!("Could not verify your permissions right now, so no moderation rows are shown. Please try again shortly.\n-# Ref: {reference}")
    );
    assert_eq!(completed["outcome"], "failed");
    assert_eq!(completed["ref"], reference.to_string());

    let page = option("page", CommandOptionValue::Integer(0));
    let (reply, completed) = run(slash("moderation-recent", Some(CHANNEL), vec![page])).await;
    assert!(!reply.is_empty() && !reply.contains("Ref:"), "{reply}");
    assert_eq!(completed["outcome"], "ok");
}

/// Verified staff whose `/moderation-recent` ledger read fails see the flow's
/// exact `Ref:` and the flow completes `failed`. A live permission refusal over
/// the same broken ledger stays plain.
#[tokio::test]
async fn moderation_recent_ledger_failure_shows_its_reference_and_a_refusal_does_not() {
    let run = |actor_roles: serde_json::Value| async move {
        let mut script = vec![RestResponse::status(200)];
        script.extend(authority_reads(false));
        script.pop();
        script.push(scripted_json(
            serde_json::json!({"user": {"id": "88", "bot": false}, "roles": actor_roles}),
        ));
        let (mock, origin) = MockRest::start_script(script).await;
        let pool = lazy_pool();
        pool.close().await;
        let runtime = runtime_with_member(member_gates(), origin, pool);
        let mut interaction = slash("moderation-recent", Some(CHANNEL), Vec::new());
        interaction.member.as_mut().unwrap().permissions = Some(Permissions::MODERATE_MEMBERS);
        let result = flow_edit(&mock, &interaction, runtime.on_interaction(&interaction)).await;
        mock.shutdown().await;
        (interaction.id.get(), result)
    };

    let (id, (reply, completed)) = run(serde_json::json!(["101"])).await;
    let reference = two_bot_core::reference::Reference::from_snowflake(id);
    assert_eq!(
        reply,
        format!("Recent moderation actions are not available right now. Please try again shortly.\n-# Ref: {reference}")
    );
    assert_eq!(completed["outcome"], "failed");
    assert_eq!(completed["ref"], reference.to_string());

    let (_, (reply, completed)) = run(serde_json::json!([])).await;
    assert_eq!(reply, RouterRefusal::ModerationRecentPermission.message());
    assert_eq!(completed["outcome"], "ok");
}

fn ticket_flow_runtime(pool: PgPool, origin: String) -> Arc<CommandRuntime> {
    use crate::ticket_runtime::{TicketConfig, TicketRuntime};
    let executor = executor_at(origin);
    let config = TicketConfig {
        guild_id: "100".into(),
        category_id: "200".into(),
        panel_channel_id: "700".into(),
        staff_role_id: "300".into(),
        cooldown_seconds: two_bot_core::tickets::COOLDOWN_SECONDS,
    };
    let tickets = Arc::new(
        TicketRuntime::new(
            pool.clone(),
            executor.clone(),
            config,
            std::collections::HashMap::new(),
        )
        .expect("ticket runtime"),
    );
    tickets.set_bot_id(400);
    CommandRuntime::with_tickets(pool, executor, tickets)
}

/// A staff ticket claim in channel 600. Without `member.user`, `execute`
/// fails with `Failure::InvalidEvidence` before touching the store while
/// staff-role authorization still passes.
fn ticket_flow_claim(id: &str, with_user: bool) -> Interaction {
    let mut member = serde_json::json!({
        "roles": ["300"],
        "permissions": "0",
        "deaf": false,
        "mute": false,
        "flags": 0
    });
    if with_user {
        member["user"] = serde_json::json!({
            "id": "501",
            "username": "Staff",
            "discriminator": "0",
            "avatar": null
        });
    }
    serde_json::from_value(serde_json::json!({
        "application_id": "400",
        "attachment_size_limit": 10485760,
        "authorizing_integration_owners": {"0": "100"},
        "id": id,
        "token": "ticket-flow-token",
        "type": 3,
        "version": 1,
        "guild_id": "100",
        "channel": {"id": "600", "type": 0, "name": "ticket-member", "permissions": "0"},
        "data": {
            "custom_id": two_bot_core::tickets::TICKET_CLAIM_ID,
            "component_type": 2
        },
        "member": member
    }))
    .expect("wire-format ticket claim")
}

/// Missing ticket evidence is an operational failure answered with the generic
/// retry copy: the reply ends with the flow's exact `Ref:` and the flow fails
/// with `ticket_action`.
#[tokio::test]
async fn ticket_evidence_failure_in_a_flow_shows_its_reference_and_fails_the_flow() {
    use crate::ticket_runtime::Failure;
    let (mock, origin) = MockRest::start(vec![204, 200]).await;
    let pool = crate::tuning_test_support::closed_pool().await;
    let runtime = ticket_flow_runtime(pool, origin);
    let interaction = ticket_flow_claim("811", false);
    let reference = two_bot_core::reference::Reference::from_snowflake(811);

    let (reply, completed) =
        flow_edit(&mock, &interaction, runtime.on_interaction(&interaction)).await;

    assert_eq!(
        reply,
        format!("{}\n-# Ref: {reference}", Failure::InvalidEvidence.reply())
    );
    assert_eq!(completed["outcome"], "failed");
    assert_eq!(completed["error_class"], "ticket_action");
    assert_eq!(completed["ref"], reference.to_string());
    mock.shutdown().await;
}

/// A ticket domain refusal (`NoTicket`) is not an outage: the reply carries no
/// `Ref:` and the flow completes `ok`.
#[tokio::test]
async fn ticket_domain_refusal_in_a_flow_carries_no_reference() {
    use crate::ticket_runtime::Failure;
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database; no credential fallback");
    let (mock, origin) = MockRest::start(vec![204, 200]).await;
    let runtime = ticket_flow_runtime(db.pool().clone(), origin);
    let interaction = ticket_flow_claim("812", true);

    let (reply, completed) =
        flow_edit(&mock, &interaction, runtime.on_interaction(&interaction)).await;

    assert_eq!(reply, Failure::NoTicket.reply());
    assert!(!reply.contains("Ref:"), "refusal must not cite a ref");
    assert_eq!(completed["outcome"], "ok");
    assert!(completed.get("error_class").is_none_or(|v| v.is_null()));
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}

const PRIVACY_FLOW_GUILD: u64 = 100000000000000441;
const PRIVACY_FLOW_MEMBER: u64 = 100000000000000442;

fn privacy_flow_runtime(pool: PgPool, origin: String) -> Arc<CommandRuntime> {
    let mut privacy_gates = gates(false, false);
    privacy_gates.configured_guild = Some(PRIVACY_FLOW_GUILD);
    CommandRuntime::new(
        pool,
        executor_at(origin),
        router_with_commands(privacy_gates),
        PRIVACY_FLOW_GUILD,
        false,
    )
}

/// A `/privacy` deletion store outage shows the flow's exact `Ref:` and
/// completes `failed` with `privacy_store` across request, status and receipt.
#[tokio::test]
async fn privacy_deletion_store_outage_in_a_flow_shows_its_reference() {
    let pool = crate::tuning_test_support::closed_pool().await;
    for (idx, (subcommand, request_id)) in [
        ("delete", None),
        ("deletion-status", Some("del-0123")),
        ("deletion-receipt", Some("del-0123")),
    ]
    .into_iter()
    .enumerate()
    {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = privacy_flow_runtime(pool.clone(), origin);
        let mut interaction = privacy_request_interaction_in(
            PRIVACY_FLOW_GUILD,
            PRIVACY_FLOW_MEMBER,
            subcommand,
            request_id,
        );
        let id = 100000000000000450 + idx as u64;
        interaction.id = Id::new(id);
        let reference = two_bot_core::reference::Reference::from_snowflake(id);

        let (reply, completed) =
            flow_edit(&mock, &interaction, runtime.on_interaction(&interaction)).await;

        assert_eq!(
            reply,
            format!(
                "{}\n-# Ref: {reference}",
                crate::privacy_command::STORE_FAILURE_REPLY
            ),
            "{subcommand}"
        );
        assert_eq!(completed["outcome"], "failed", "{subcommand}");
        assert_eq!(completed["error_class"], "privacy_store", "{subcommand}");
        assert_eq!(completed["ref"], reference.to_string(), "{subcommand}");
        mock.shutdown().await;
    }
}

/// `/privacy` deletion `InvalidArgument` refusals (pending cap on `delete`,
/// unknown request id on status and receipt) keep the plain reply with no
/// `Ref:` and complete `ok`.
#[tokio::test]
async fn privacy_deletion_refusals_in_a_flow_carry_no_reference() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database; no credential fallback");
    let guild_s = PRIVACY_FLOW_GUILD.to_string();
    let member_s = PRIVACY_FLOW_MEMBER.to_string();
    for i in 0..5 {
        two_bot_cutover::deletion_intake::request_member_deletion(
            db.pool(),
            &guild_s,
            &member_s,
            &format!("seed-pending-{i}"),
        )
        .await
        .expect("seed pending deletion request");
    }
    for (idx, (subcommand, request_id)) in [
        ("delete", None),
        ("deletion-status", Some("del-unknown")),
        ("deletion-receipt", Some("del-unknown")),
    ]
    .into_iter()
    .enumerate()
    {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = privacy_flow_runtime(db.pool().clone(), origin);
        let mut interaction = privacy_request_interaction_in(
            PRIVACY_FLOW_GUILD,
            PRIVACY_FLOW_MEMBER,
            subcommand,
            request_id,
        );
        interaction.id = Id::new(100000000000000460 + idx as u64);

        let (reply, completed) =
            flow_edit(&mock, &interaction, runtime.on_interaction(&interaction)).await;

        assert_eq!(
            reply,
            crate::privacy_command::STORE_FAILURE_REPLY,
            "{subcommand}"
        );
        assert!(!reply.contains("Ref:"), "{subcommand}: {reply}");
        assert_eq!(completed["outcome"], "ok", "{subcommand}");
        assert!(
            completed.get("error_class").is_none_or(|v| v.is_null()),
            "{subcommand}: {completed}"
        );
        mock.shutdown().await;
    }
    db.close().await.expect("drop own disposable database");
}

/// `/game-price` over the shared TWO examples (test/fixtures/two, consumed unchanged).
mod game_price_two_examples {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use two_bot::game_price::PriceLookup;

    const EXAMPLES: &str = include_str!("../tests/fixtures/two/examples.json");
    const RECORDED: &str = include_str!("../tests/fixtures/two/bot_price_replies.json");

    fn parse(text: &str) -> Value {
        serde_json::from_str(text).expect("fixture")
    }

    fn text(value: &Value) -> &str {
        value.as_str().expect("string field")
    }

    fn offer_key(case: &Value) -> String {
        format!("{}:{}", text(&case["store"]), text(&case["productId"]))
    }

    fn game<'a>(examples: &'a Value, id: &Value) -> &'a Value {
        let games = examples["games"].as_array().expect("games");
        games.iter().find(|game| game["id"] == *id).expect("game")
    }

    /// The Game Data API's search and US prices routes. Each game's lowest summary spans
    /// all of its offers, as the API's does. `update` picks the Steam alert observation;
    /// `labelled` sends each offer's `edition` and `platform`, as a legacy response does not.
    fn api(examples: &Value, labelled: bool, update: usize, uri: &str) -> Option<String> {
        if uri.contains("/v1/games?q=") {
            let games: Vec<Value> = examples["games"]
                .as_array()?
                .iter()
                .map(|game| json!({"id": game["id"], "display": {"name": game["name"]}}))
                .collect();
            return Some(json!({ "data": games }).to_string());
        }
        let id = uri
            .split("/v1/games/")
            .nth(1)?
            .strip_suffix("/prices?region=us")?;
        let alert = &examples["alert"];
        let rows = examples["match"]
            .as_array()?
            .iter()
            .map(|case| (case, &case["expected"]))
            .chain([(alert, &alert["updates"][update]["expected"])])
            .filter(|(case, _)| case["gameId"] == id);
        let offers: Vec<Value> = rows
            .map(|(case, expected)| {
                let product = case["productId"].as_str().unwrap_or_default();
                let (name, url) = if case["store"] == "steam" {
                    (
                        "Steam",
                        format!("https://store.steampowered.com/app/{product}/"),
                    )
                } else {
                    let url = format!("https://www.microsoft.com/store/productId/{product}");
                    ("Microsoft Store", url)
                };
                let price = (!expected["finalMinor"].is_null()).then(
                    || json!({"currency": case["currency"], "finalMinor": expected["finalMinor"]}),
                );
                let mut offer = json!({"region": case["region"], "store": case["store"],
                    "productId": product, "storeName": name, "storeUrl": url,
                    "status": expected["status"], "price": price,
                    "checkedAt": expected["checkedAt"]});
                if labelled {
                    offer["edition"] = case["edition"].clone();
                    offer["platform"] = case["platform"].clone();
                }
                offer
            })
            .collect();
        let lowest = offers
            .iter()
            .filter(|offer| !offer["price"].is_null())
            .min_by_key(|offer| offer["price"]["finalMinor"].as_u64())
            .map(|offer| {
                json!({"store": offer["store"], "productId": offer["productId"],
                    "finalMinor": offer["price"]["finalMinor"]})
            });
        let slug = text(&game(examples, &json!(id))["slug"]);
        Some(
            json!({"data": {"id": id, "igdb_url": format!("https://www.igdb.com/games/{slug}"),
                "offers": offers, "summary": [{"region": "us", "currency": "USD",
                    "exponent": 2, "lowest": lowest, "historicalLow": null}]}})
            .to_string(),
        )
    }

    /// One member's `/game-price`, from the interaction to the edited reply.
    async fn ask(title: &str, offer: Option<&str>, update: usize) -> String {
        ask_with(true, title, offer, update).await
    }

    /// `labelled: false` is a legacy response, without edition or platform.
    async fn ask_with(labelled: bool, title: &str, offer: Option<&str>, update: usize) -> String {
        let examples = parse(EXAMPLES);
        let answer = move |uri: &str| api(&examples, labelled, update, uri);
        ask_api(title, offer, answer).await
    }

    async fn ask_api(
        title: &str,
        offer: Option<&str>,
        answer: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> String {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = runtime_without_db(gates(false, false), false, origin);
        runtime.enable_game_price(PriceLookup::offline(answer));
        // Discord accepting the registry is what hands `/game-price` to the runtime.
        runtime.publish_registry(Some(1111)).await;
        let string = |value: &str| CommandOptionValue::String(value.to_owned());
        let mut options = vec![option("title", string(title))];
        options.extend(offer.map(|offer| option("offer", string(offer))));
        runtime
            .on_interaction(&slash("game-price", Some(5), options))
            .await;
        let requests = mock.requests();
        let edit = requests
            .iter()
            .find(|r| r.method == "PATCH")
            .expect("reply");
        let reply: Value = serde_json::from_slice(&edit.body).expect("reply body");
        mock.shutdown().await;
        reply["content"].as_str().expect("content").to_owned()
    }

    #[tokio::test]
    async fn each_selected_offer_replies_with_its_own_game_labels_and_quote() {
        assert_eq!(
            hex::encode(Sha256::digest(EXAMPLES)),
            "59bb2644f7a861d9b9148bcdb1e227284059ead0cde04d91d82841a0b299fede",
            "A1 examples are consumed unchanged"
        );
        let examples = parse(EXAMPLES);
        let recorded = parse(RECORDED);
        let cases = examples["match"].as_array().expect("cases");
        assert_eq!(recorded.as_array().expect("recorded").len(), cases.len());
        for (case, recorded) in cases.iter().zip(recorded.as_array().expect("recorded")) {
            assert_eq!(recorded["case"], case["case"]);
            // Cases A-D and E share a title; only the offer says which game is meant.
            let game = game(&examples, &case["gameId"]);
            let reply = ask(text(&game["name"]), Some(&offer_key(case)), 0).await;
            let want = format!(
                "{}\n[View on IGDB.com](https://www.igdb.com/games/{})\n",
                text(&recorded["reply"]),
                text(&game["slug"])
            );
            assert!(reply.starts_with(&want), "case {}: {reply}", case["case"]);
        }
    }

    #[tokio::test]
    async fn unlabelled_steam_offer_reads_pc_and_other_stores_stay_unspecified() {
        let steam = ask_with(false, "Kestrel Run", Some("steam:9900001"), 0).await;
        assert!(
            steam.starts_with("**US price (USD): edition not specified, PC**\n$24.00 at [Steam]("),
            "{steam}"
        );
        let xbox = ask_with(false, "Drift Vale", Some("xbox:9NDRIFTVALEB"), 0).await;
        assert!(
            xbox.starts_with(
                "**US price (USD): edition not specified, platform not specified**\n\
                 $24.00 at [Microsoft Store]("
            ),
            "{xbox}"
        );
    }

    #[tokio::test]
    async fn steam_alert_missing_app_and_lowest_price_lookups() {
        const HEADING: &str = "**US price (USD): edition not specified, PC**\n";
        const UNLISTED: &str = "**US price (USD)**\nPrice unavailable for this offer.";
        for (update, price) in [(0, "$24.00"), (1, "$20.00")] {
            let reply = ask("Kestrel Run", Some("steam:9900001"), update).await;
            assert!(
                reply.starts_with(&format!("{HEADING}{price} at [Steam](")),
                "{reply}"
            );
        }
        // An unknown app ID, and another game's offer, never borrow a price.
        for (title, offer) in [
            ("Kestrel Run", "steam:9900002"),
            ("Kestrel Run", "xbox:9NDRIFTVALEB"),
        ] {
            let reply = ask(title, Some(offer), 0).await;
            assert!(reply.starts_with(UNLISTED), "{reply}");
            assert!(!reply.contains('$'), "{reply}");
        }

        let lowest = ask("Kestrel Run", None, 0).await;
        assert!(
            lowest.starts_with("**US prices (USD)**\nCurrent lowest price: $24.00 at [Steam]("),
            "{lowest}"
        );
        assert!(ask("Drift Vale", None, 0)
            .await
            .starts_with("No unique game matched."));
        assert_eq!(
            ask("Drift Vale", Some("9NDRIFTVALEB"), 0).await,
            "Enter the offer as store:product-id, for example steam:620."
        );
    }

    #[tokio::test]
    async fn labels_come_only_from_the_exact_offer_and_are_never_guessed() {
        // Case B's offer with the given label fields, behind two decoys that share its
        // product ID in another region and another store.
        async fn heading(fields: Value) -> String {
            let examples = parse(EXAMPLES);
            let reply = ask_api("Drift Vale", Some("xbox:9NDRIFTVALEB"), move |uri| {
                let mut body = parse(&api(&examples, false, 0, uri)?);
                let Some(offers) = body["data"].get_mut("offers").and_then(Value::as_array_mut)
                else {
                    return Some(body.to_string());
                };
                if let Some(at) = offers.iter().position(|o| o["productId"] == "9NDRIFTVALEB") {
                    for (key, value) in fields.as_object()? {
                        offers[at][key] = value.clone();
                    }
                    let target = offers[at].clone();
                    for (key, value) in [("region", "gb"), ("store", "steam")] {
                        let mut decoy = target.clone();
                        decoy[key] = json!(value);
                        decoy["edition"] = json!("decoy");
                        decoy["platform"] = json!("decoy");
                        offers.insert(0, decoy);
                    }
                }
                Some(body.to_string())
            })
            .await;
            let (heading, rest) = reply.split_once('\n').expect("heading");
            assert!(rest.starts_with("$24.00 at [Microsoft Store]("), "{reply}");
            heading.to_owned()
        }
        for (fields, want) in [
            (json!({}), "edition not specified, platform not specified"),
            (
                json!({"edition": null, "platform": null}),
                "edition not specified, platform not specified",
            ),
            (
                json!({"edition": "deluxe"}),
                "deluxe edition, platform not specified",
            ),
            (
                json!({"platform": "console"}),
                "edition not specified, console",
            ),
            (
                json!({"edition": "", "platform": "**@everyone**"}),
                "edition not specified, platform not specified",
            ),
        ] {
            assert_eq!(
                heading(fields.clone()).await,
                format!("**US price (USD): {want}**"),
                "{fields}"
            );
        }
    }
}

/// A `Ref:` would set a failed check-in apart from an opted-out one.
#[tokio::test]
async fn checkin_write_failure_adds_no_reference_to_the_shared_no_write_reply() {
    const EVENT: u64 = 555_555_555_555_555_555;
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    let json = |body: serde_json::Value| RestResponse {
        body: Some(body.to_string()),
        ..RestResponse::status(200)
    };
    let (mock, origin) = MockRest::start_script(vec![
        RestResponse::status(204),
        json(serde_json::json!({"id": EVENT.to_string(), "guild_id": GUILD_S, "status": 1})),
        json(serde_json::json!({"user": {"id": "88"}, "roles": []})),
    ])
    .await;
    let mut interaction = slash(
        "attendance",
        Some(CHANNEL),
        vec![
            option(
                "event-occurrence",
                CommandOptionValue::String(EVENT.to_string()),
            ),
            option("member", CommandOptionValue::User(Id::new(88))),
        ],
    );
    interaction.member.as_mut().unwrap().permissions = Some(Permissions::MANAGE_EVENTS);
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_mut() else {
        unreachable!("slash fixture");
    };
    data.resolved = Some(
        serde_json::from_value(serde_json::json!({
            "users": {"88": {"id": "88", "username": "host", "discriminator": "0"}}
        }))
        .expect("resolved fixture"),
    );
    let router = two_bot_core::InteractionRouter::new(RouterGates {
        configured_guild: Some(GUILD),
        scorecard: true,
        ..gates(false, false)
    });
    let executor = ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).unwrap();
    let pool = crate::tuning_test_support::closed_pool().await;
    let classifier = two_bot_core::ClassifierConfig::default();
    let work = async {
        two_bot_discord::rsvp::handle_rsvp_interaction(
            &router,
            &pool,
            &executor,
            &classifier,
            &interaction,
        )
        .await
        .expect("check-in reply");
    };
    let (content, completed) = flow_edit(&mock, &interaction, work).await;
    let edit: serde_json::Value =
        serde_json::from_slice(&mock.requests().last().unwrap().body).unwrap();
    assert_eq!(content, "", "no `Ref:` beside the embed");
    assert_eq!(
        edit["embeds"][0]["description"],
        two_bot_core::checkin_not_recorded_text("88", &EVENT.to_string())
    );
    assert_eq!(completed["outcome"], "ok");
    mock.shutdown().await;
}

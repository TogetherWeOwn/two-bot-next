use super::*;
use futures_util::FutureExt;
use two_bot_core::{
    lobby_beacon::Quiet,
    self_roles::{PanelMode, SelfRoleOption, SelfRolePanel},
};
use two_bot_discord::{
    executor::self_roles::SelfRoleRestError,
    lobby_beacon::{decode, modal, Action},
};

const UNAVAILABLE: &str = "That lobby control is no longer available.";
/// How long an acknowledged role press waits for a busy send lane.
const ROLE_LANE_WAIT: Duration = Duration::from_secs(5);
const ROLE_BUSY: &str = "A role change is in progress. Try again shortly.";

/// A member's one role press at a time. A repeat press that ran after the
/// first would undo it.
struct RolePress {
    service: Arc<LobbyBeacons>,
    member: u64,
}

impl RolePress {
    fn begin(service: &Arc<LobbyBeacons>, member: u64) -> Option<Self> {
        let started = service.state().role_presses.insert(member);
        started.then(|| Self {
            service: Arc::clone(service),
            member,
        })
    }
}

impl Drop for RolePress {
    fn drop(&mut self) {
        self.service.state().role_presses.remove(&self.member);
    }
}

impl LobbyBeacons {
    pub(in crate::voice_rooms) fn dispatch(
        self: &Arc<Self>,
        interaction: &Interaction,
        identities: &two_bot_discord::command_identity::CommandIdentities,
        admission: &ResponderAdmission,
        received: tokio::time::Instant,
    ) -> bool {
        if interaction.guild_id.map(Id::get) != Some(self.guild) {
            return false;
        }
        let Some((id, action)) = decode(interaction, identities) else {
            return false;
        };
        let Some(member) = interaction
            .member
            .as_ref()
            .and_then(|member| member.user.as_ref())
            .filter(|user| !user.bot)
        else {
            return true;
        };
        let bot = self.bot_id();
        if bot.is_some_and(|bot| bot != interaction.application_id.get()) {
            return true;
        }
        let flow = two_bot_discord::flow::interaction_meta(interaction);
        let Ok(permit) = Arc::clone(&admission.permits).try_acquire_owned() else {
            admission.record_drop(interaction.id.get());
            // Ready on its first poll, so the record needs no task.
            let dropped = async { record_failure("lobby_dropped") };
            let _ = two_bot_discord::flow::in_flow(flow, dropped).now_or_never();
            return true;
        };
        let member = member.id.get();
        // Claimed here, in arrival order, so a burst never runs twice.
        let is_role = matches!(action, Action::Role);
        let role_press = is_role.then(|| RolePress::begin(self, member)).flatten();
        let repeated = is_role && role_press.is_none();
        let interaction = interaction.clone();
        let service = Arc::clone(self);
        tokio::spawn(two_bot_discord::flow::in_flow(flow, async move {
            let _permit = permit;
            let _role_press = role_press;
            let Some(bot) = bot else {
                record_failure("lobby_state");
                return;
            };
            let source = |starter| {
                id.is_none_or(|id| service.authorized(&interaction, id, member, bot, starter))
            };
            let authorized = source(!is_role);
            let immediate = match (id, &action) {
                (Some(id), Action::Modal { quiet }) => Some(
                    authorized
                        .then(|| modal(id, *quiet))
                        .flatten()
                        .unwrap_or_else(|| ephemeral_no_mentions_response(UNAVAILABLE)),
                ),
                _ if repeated => Some(ephemeral_no_mentions_response(ROLE_BUSY)),
                _ => None,
            };
            let answered = immediate.is_some();
            let response = immediate.unwrap_or_else(|| InteractionResponse {
                kind: InteractionResponseType::DeferredChannelMessageWithSource,
                data: Some(InteractionResponseData {
                    flags: Some(MessageFlags::EPHEMERAL),
                    ..InteractionResponseData::default()
                }),
            });
            let sent = service
                .executor
                .answer_interaction_since_receipt(
                    interaction.id.get(),
                    &interaction.token,
                    &response,
                    received,
                )
                .await;
            if sent.is_err() {
                record_failure("lobby_delivery");
                return;
            }
            if answered {
                return;
            }
            let reply = if authorized && source(!is_role) {
                match action {
                    Action::Quiet(mode) => service.quiet(member, mode).await,
                    Action::Note(note) => service.note(member, id, note),
                    Action::Role => service.toggle(&interaction, id, member, bot).await,
                    _ => "Choose session, always or off. Lobby notes can be up to 140 characters.",
                }
            } else {
                UNAVAILABLE
            };
            let sent = service
                .executor
                .finish_interaction(interaction.application_id.get(), &interaction.token, reply)
                .await;
            if sent.is_err() {
                record_failure("lobby_delivery");
            }
        }));
        true
    }

    fn note(&self, member: u64, id: Option<u64>, mut note: Option<String>) -> &'static str {
        if let Some(text) = &mut note {
            let context = NameFilterContext {
                guild_id: self.guild.to_string(),
                channel_id: self.settings.channel.to_string(),
                user_id: member.to_string(),
            };
            let Ok(filtered) = two_bot_core::voice_name_filter::filter_voice_status(
                text,
                &self.name_policy,
                &context,
            ) else {
                return "That note doesn’t meet this server’s content rules.";
            };
            *text = filtered;
        }
        if self.state().cards.values_mut().any(|open| {
            id.is_none_or(|id| id == open.id) && open.card.set_note(member, note.clone())
        }) {
            "Lobby note updated."
        } else {
            UNAVAILABLE
        }
    }

    fn authorized(
        &self,
        interaction: &Interaction,
        id: u64,
        member: u64,
        bot: u64,
        starter_only: bool,
    ) -> bool {
        let Some(message) = interaction.message.as_ref() else {
            return false;
        };
        if message.author.id.get() != bot || message.channel_id.get() != self.settings.channel {
            return false;
        }
        self.state().cards.values().any(|open| {
            open.id == id
                && open.message.message_id == message.id.get()
                && open.card.closed.is_none()
                && (!starter_only || open.card.starter == member)
        })
    }

    async fn quiet(&self, member: u64, mode: Quiet) -> &'static str {
        if mode != Quiet::Off {
            let mut evidence = self.state();
            let current = evidence.locations.get(&member).copied();
            if let Some(channel) = current {
                evidence.quiet.insert(member, channel);
            }
            let mut dismissed = false;
            for open in evidence
                .cards
                .values_mut()
                .filter(|open| open.card.starter == member && open.card.closed.is_none())
            {
                open.card.close(self.now());
                dismissed = true;
            }
            evidence.refresh(&self.aliases, self.now());
            if mode == Quiet::Session && current.is_none() {
                return if dismissed {
                    "I closed your lobby card."
                } else {
                    "Join a voice channel to go quiet for this stay."
                };
            }
        }
        if mode != Quiet::Session
            && store::set_permanent_quiet(&self.pool, self.guild, member, mode == Quiet::Always)
                .await
                .is_err()
        {
            record_failure("lobby_store");
            return "I couldn’t save that preference. Try again.";
        }
        match mode {
            Quiet::Session => "Quiet for this voice stay.",
            Quiet::Always => "Automatic lobby cards are off for you.",
            Quiet::Off => {
                self.state().quiet.remove(&member);
                "Automatic lobby cards are allowed again."
            }
        }
    }

    async fn toggle(
        &self,
        interaction: &Interaction,
        id: Option<u64>,
        member: u64,
        bot: u64,
    ) -> &'static str {
        let (Some(id), Some(message)) = (id, interaction.message.as_ref()) else {
            return UNAVAILABLE;
        };
        let Ok(_slot) = self.role_writes.try_lock() else {
            record_failure("lobby_busy");
            return ROLE_BUSY;
        };
        let guild = self.guild.to_string();
        let user = member.to_string();
        let role = self.settings.role.to_string();
        let end = tokio::time::Instant::now() + ROLE_LANE_WAIT;
        let executor = self.executor.self_roles_waiting_until(end);
        let panel = SelfRolePanel {
            id: "lobby-beacon".to_owned(),
            channel_id: self.settings.channel.to_string(),
            message_id: message.id.to_string(),
            mode: PanelMode::Button,
            exclusive: false,
            color: false,
            options: vec![SelfRoleOption {
                key: "voice-open".to_owned(),
                label: "Voice Open".to_owned(),
                role_id: role.clone(),
                permissions: "0".to_owned(),
                emoji: None,
                description: None,
            }],
        };
        // What the first press asked for. A second attempt must not turn it around.
        let mut wanted = None;
        // Role policy may change while a refused change waits, so each attempt reads it again.
        loop {
            let Ok(snapshot) = executor
                .fetch_self_role_snapshot(&guild, &user, &bot.to_string())
                .await
            else {
                record_failure("lobby_role");
                return UNAVAILABLE;
            };
            if snapshot.member_is_bot
                || snapshot.channels.iter().any(|channel| {
                    channel.overwrites.iter().any(|overwrite| {
                        overwrite.kind == 0 && overwrite.id == role && overwrite.allow != 0
                    })
                })
                || snapshot
                    .validate(&guild, &panel, std::slice::from_ref(&role))
                    .is_some()
            {
                return UNAVAILABLE;
            }
            let again = wanted.is_some();
            let add = *wanted.get_or_insert(!snapshot.member_role_ids.contains(&role));
            let may_send = || async {
                if again && tokio::time::Instant::now() >= end {
                    return Err(SelfRoleRestError::Ambiguous);
                }
                Ok(self.authorized(interaction, id, member, bot, false))
            };
            match executor
                .self_role_step(&guild, &user, &role, add, may_send)
                .await
            {
                Err(SelfRoleRestError::LaneBusy) => {}
                Ok(exchange) if exchange.result.is_ok() && add => {
                    return "You’ll receive Voice Open pings.";
                }
                Ok(exchange) if exchange.result.is_ok() => {
                    return "You’ve dropped Voice Open pings.";
                }
                // The card closed while the request waited, so no role was sent.
                Err(SelfRoleRestError::StaleClaim) => return UNAVAILABLE,
                _ => {
                    record_failure("lobby_role");
                    return "I couldn’t confirm the role change.";
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path, Request},
        http::{Method, StatusCode},
        response::IntoResponse,
        routing::get,
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};
    use two_bot_core::send_admission::{
        AdmissionError, AdmissionFuture, AdmissionPermit, ClaimFuture, SendAdmission,
        SendCompletion, SendCooldown, TokenKey,
    };

    const GUILD: u64 = 100_000_000_000_000_100;
    const CHANNEL: u64 = 100_000_000_000_000_002;
    const ROLE: u64 = 100_000_000_000_000_003;
    const MANAGER_ROLE: u64 = 100_000_000_000_000_008;
    const STARTER: u64 = 100_000_000_000_000_020;
    const MEMBER: u64 = 100_000_000_000_000_030;
    const BOT: u64 = 100_000_000_000_000_999;

    /// Waits until every dispatched control has finished.
    async fn settled(admission: &ResponderAdmission) {
        let every_permit = VOICE_RESPONDER_MAX_IN_FLIGHT as u32;
        let _permits = tokio::time::timeout(
            Duration::from_secs(5),
            admission.permits.acquire_many(every_permit),
        )
        .await
        .expect("every control finished");
    }

    fn control(action: &str, kind: u8, member: u64, source: u64, data: Value) -> Interaction {
        let message = json!({
            "id": source.to_string(), "channel_id": CHANNEL.to_string(), "type": 0,
            "author": {"id": BOT.to_string(), "username": "Owen", "discriminator": "0", "bot": true},
            "content": "Lobby", "attachments": [], "embeds": [], "mention_everyone": false,
            "mention_roles": [], "mentions": [], "pinned": false, "tts": false,
            "timestamp": "2026-11-29T00:00:00.000000+00:00",
        });
        let data = if kind == 3 {
            json!({"custom_id": action, "component_type": 2})
        } else {
            json!({"id": "12", "type": 1, "name": action, "options": data})
        };
        serde_json::from_value(json!({
            "id": "10", "application_id": BOT.to_string(), "guild_id": GUILD.to_string(), "type": kind,
            "token": "fixture", "attachment_size_limit": 10485760, "entitlements": [],
            "authorizing_integration_owners": {}, "message": message, "data": data,
            "member": {"user": {"id": member.to_string(), "username": "Member", "discriminator": "0"},
                       "roles": [], "deaf": false, "mute": false, "flags": 0,
                       "joined_at": "2026-11-29T00:00:00.000000+00:00"},
        }))
        .expect("wire control")
    }

    type Recorded = (Method, String, Option<Value>);

    type Discord = (
        String,
        tokio::sync::mpsc::Receiver<Recorded>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    );

    /// Confirms every write the way Discord does, and records it.
    async fn discord() -> Discord {
        discord_with(|| {}, |_, _| false).await
    }

    /// [`discord`], taking `delay` to answer each interaction callback.
    async fn discord_slow(delay: Duration) -> Discord {
        discord_delayed(|| {}, |_, _| false, delay, Arc::default()).await
    }

    /// [`discord`], running `on_read` during each member lookup and answering
    /// 403 to every write `refuses` picks.
    async fn discord_with(
        on_read: impl Fn() + Clone + Send + Sync + 'static,
        refuses: fn(&Method, &str) -> bool,
    ) -> Discord {
        discord_delayed(on_read, refuses, Duration::ZERO, Arc::default()).await
    }

    async fn discord_delayed(
        on_read: impl Fn() + Clone + Send + Sync + 'static,
        refuses: fn(&Method, &str) -> bool,
        delay: Duration,
        role_is_admin: Arc<AtomicBool>,
    ) -> Discord {
        let (request_tx, requests) = tokio::sync::mpsc::channel(64);
        let member_has_role = Arc::new(AtomicBool::new(false));
        let read_roles = Arc::clone(&member_has_role);
        let app = Router::new()
            .route(&format!("/api/v10/guilds/{GUILD}/members/{{id}}"), get(move |Path(id): Path<u64>| {
                let read_roles = Arc::clone(&read_roles);
                on_read();
                async move {
                    let roles = if id == BOT {
                        vec![MANAGER_ROLE.to_string()]
                    } else if read_roles.load(Ordering::Relaxed) {
                        vec![ROLE.to_string()]
                    } else {
                        Vec::new()
                    };
                    Json(json!({"user": {"id": id.to_string(), "bot": id == BOT}, "roles": roles}))
                }
            }))
            .route(&format!("/api/v10/guilds/{GUILD}/roles"), get(move || async move {
                let permissions = if role_is_admin.load(Ordering::Relaxed) { "8" } else { "0" };
                Json(json!([
                    {"id":GUILD.to_string(),"permissions":"1024","position":0,"managed":false,"color":0},
                    {"id":ROLE.to_string(),"permissions":permissions,"position":2,"managed":false,"color":0},
                    {"id":MANAGER_ROLE.to_string(),"permissions":"268435456","position":10,"managed":true,"color":0}
                ]))
            }))
            .route(&format!("/api/v10/guilds/{GUILD}/channels"), get(|| async {
                Json(json!([{"id":CHANNEL.to_string(),"guild_id":GUILD.to_string(),"name":"voice-lobby","permission_overwrites":[]}]))
            }))
            .fallback(move |request: Request| {
                let request_tx = request_tx.clone();
                let member_has_role = Arc::clone(&member_has_role);
                async move {
                    let (parts, body) = request.into_parts();
                    let refused = refuses(&parts.method, parts.uri.path());
                    if !refused && (parts.method == Method::PUT || parts.method == Method::DELETE) {
                        member_has_role.store(parts.method == Method::PUT, Ordering::Relaxed);
                    }
                    let path = parts.uri.path().to_owned();
                    let bytes = axum::body::to_bytes(body, 4096).await.expect("fixture body");
                    let value = serde_json::from_slice::<Value>(&bytes).ok();
                    let answers_message = parts.method == Method::PATCH || path.ends_with("/messages");
                    let callback = path.ends_with("/callback");
                    request_tx.try_send((parts.method, path, value)).expect("record request");
                    if callback {
                        tokio::time::sleep(delay).await;
                    }
                    if refused {
                        let body = json!({"code": 50013, "message": "synthetic"});
                        (StatusCode::FORBIDDEN, Json(body)).into_response()
                    } else if answers_message {
                        Json(json!({"id": "80"})).into_response()
                    } else {
                        StatusCode::NO_CONTENT.into_response()
                    }
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let port = listener.local_addr().expect("loopback").port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        (format!("http://127.0.0.1:{port}"), requests, server)
    }

    /// The lobby with one active card, 4, shown as message 70.
    fn lobby(pool: PgPool, executor: two_bot_discord::ActionExecutor) -> Arc<LobbyBeacons> {
        let live = LiveGuild::new(GUILD);
        live.write_state().bot = Some(BotAccess {
            member_id: BOT,
            guild_owner_id: 900,
            system_channel_id: None,
            member_roles: vec![],
            roles: vec![],
        });
        let service = Arc::new(LobbyBeacons {
            guild: GUILD,
            settings: BeaconSettings {
                channel: CHANNEL,
                role: ROLE,
                timing: two_bot_core::lobby_beacon::Timing::default(),
                excluded: HashSet::new(),
            },
            pool,
            clock: tokio::time::Instant::now(),
            state: Mutex::new(BeaconState {
                live: Some(live),
                locations: HashMap::from([(STARTER, 200)]),
                ..BeaconState::default()
            }),
            executor,
            aliases: AliasTable::from_entries([] as [(&str, &str); 0]).expect("empty aliases"),
            role_writes: tokio::sync::Mutex::new(()),
            wake: Arc::default(),
            name_policy: Arc::new(AutomodPolicy::default()),
        });
        service.state().cards.insert(
            200,
            OpenCard {
                id: 4,
                message: MessageRef {
                    channel_id: CHANNEL,
                    message_id: 70,
                },
                card: Beacon::new(200, STARTER, "Starter".into(), service.now(), 1),
                reconcile_after: service.now(),
            },
        );
        service
    }

    /// JSON log lines. Unlike the shared capture, they name the interaction.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Everything Discord received for one press, and how the press finished.
    #[derive(Debug, Default)]
    struct PressRecord {
        callbacks: Vec<Value>,
        edits: Vec<Value>,
        finished: Vec<(String, String)>,
    }

    /// One send at a time, released only on completion. Keeping this lane in
    /// memory lets Tokio advance the callback delays and deadlines together.
    #[derive(Debug)]
    struct PressLane {
        key: TokenKey,
        busy: Arc<AtomicBool>,
    }

    impl PressLane {
        fn new() -> Self {
            Self {
                key: TokenKey::for_bot_token("fixture").unwrap(),
                busy: Arc::default(),
            }
        }
    }

    impl SendAdmission for PressLane {
        fn token_key(&self) -> &TokenKey {
            &self.key
        }

        fn admit(&self) -> ClaimFuture<'_> {
            Box::pin(async {
                if self.busy.swap(true, Ordering::Relaxed) {
                    return Err(AdmissionError::Blocked);
                }
                let release = Release(Arc::clone(&self.busy));
                Ok(AdmissionPermit::new(Box::new(release)))
            })
        }
    }

    struct Release(Arc<AtomicBool>);

    impl SendCompletion for Release {
        fn complete(
            self: Box<Self>,
            cooldown: Option<SendCooldown>,
        ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
            Box::pin(async move {
                assert_eq!(cooldown, None);
                self.0.store(false, Ordering::Relaxed);
                Ok(())
            })
        }
    }

    fn press_lobby(origin: String, lane: impl SendAdmission + 'static) -> Arc<LobbyBeacons> {
        // Modal, session quiet and role presses never access the store.
        let pool = PgPool::connect_lazy("postgres://fixture@127.0.0.1:1/fixture").unwrap();
        let executor = two_bot_discord::ActionExecutor::with_admission(
            "fixture".to_owned(),
            Some(origin),
            Arc::new(lane),
        )
        .expect("loopback executor");
        lobby(pool, executor)
    }

    /// Presses `controls` at once through the shared send lane, each
    /// with its own ID, counted from 1. Discord takes `delay` per callback.
    /// Returns what happened to each press and the role writes.
    async fn press_at_once(
        controls: Vec<Interaction>,
        delay: Duration,
    ) -> (std::collections::BTreeMap<u64, PressRecord>, Vec<Method>) {
        press_on_lane(controls, delay, PressLane::new()).await
    }

    async fn press_on_lane(
        controls: Vec<Interaction>,
        delay: Duration,
        lane: impl SendAdmission + 'static,
    ) -> (std::collections::BTreeMap<u64, PressRecord>, Vec<Method>) {
        let (origin, mut requests, server) = discord_slow(delay).await;
        let service = press_lobby(origin, lane);
        crate::voice_rooms::tests::tracing_capture::global();
        let lines = Lines::default();
        let writer = lines.clone();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_writer(move || writer.clone())
                .finish(),
        );
        let admission = ResponderAdmission::new();
        let identities = two_bot_discord::command_identity::CommandIdentities::default();
        let received = tokio::time::Instant::now();
        let count = controls.len() as u64;
        for (id, mut control) in (1..).zip(controls) {
            control.id = Id::new(id);
            control.token = format!("press-{id}");
            assert!(service.dispatch(&control, &identities, &admission, received));
        }
        settled(&admission).await;
        drop(guard);

        let mut presses: std::collections::BTreeMap<u64, PressRecord> =
            (1..=count).map(|id| (id, PressRecord::default())).collect();
        let mut role_writes = Vec::new();
        while let Ok((method, path, body)) = requests.try_recv() {
            let Some(id) = path
                .split('/')
                .find_map(|part| part.strip_prefix("press-")?.parse().ok())
            else {
                role_writes.push(method);
                continue;
            };
            let press = presses.get_mut(&id).expect("a sent press");
            let body = body.expect("JSON body");
            if method == Method::POST {
                press.callbacks.push(body);
            } else {
                press.edits.push(body);
            }
        }
        for line in String::from_utf8(lines.0.lock().unwrap().clone())
            .expect("UTF-8 log")
            .lines()
        {
            let line: Value = serde_json::from_str(line).expect("JSON log line");
            if line["fields"]["msg"] == "interaction_completed" {
                let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
                let id = text(&line["span"]["interaction_id"]);
                let press = presses.get_mut(&id.parse().expect("press ID"));
                press.expect("a sent press").finished.push((
                    text(&line["fields"]["outcome"]),
                    text(&line["fields"]["error_class"]),
                ));
            }
        }
        server.abort();
        (presses, role_writes)
    }

    fn ok() -> Vec<(String, String)> {
        vec![("ok".to_owned(), String::new())]
    }

    #[tokio::test(start_paused = true)]
    async fn every_press_in_a_burst_is_answered_once_and_logged_once() {
        let note = control("two:beacon:note:4", 3, STARTER, 70, Value::Null);
        let quiet = control(
            "quiet",
            2,
            MEMBER,
            70,
            json!([{"name": "mode", "type": 3, "value": "session"}]),
        );
        let (modals, _) = press_at_once(vec![note; 8], Duration::from_millis(100)).await;
        for (id, press) in &modals {
            let [callback] = press.callbacks.as_slice() else {
                panic!("press {id}: {press:?}");
            };
            assert_eq!(callback["type"], 9, "press {id}");
            assert_eq!(press.finished, ok(), "press {id}");
        }
        let (replies, _) = press_at_once(vec![quiet; 8], Duration::from_millis(100)).await;
        for (id, press) in &replies {
            assert_eq!(press.callbacks.len(), 1, "press {id}: {press:?}");
            assert_eq!(press.edits.len(), 1, "press {id}: {press:?}");
            assert_eq!(press.finished, ok(), "press {id}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_role_presses_by_one_member_changes_the_role_once() {
        let role = control("two:beacon:role:4", 3, MEMBER, 70, Value::Null);
        let (presses, role_writes) = press_at_once(vec![role; 8], Duration::from_millis(100)).await;
        assert_eq!(role_writes, [Method::PUT]);
        for (id, press) in &presses {
            let [callback] = press.callbacks.as_slice() else {
                panic!("press {id}: {press:?}");
            };
            assert_eq!(press.finished, ok(), "press {id}: {press:?}");
            if *id == 1 {
                let [edit] = press.edits.as_slice() else {
                    panic!("the press that runs: {press:?}");
                };
                assert_eq!(edit["content"], "You’ll receive Voice Open pings.");
            } else {
                assert_eq!(callback["type"], 4, "press {id}");
                assert_eq!(callback["data"]["content"], ROLE_BUSY, "press {id}");
                assert!(press.edits.is_empty(), "press {id}: {press:?}");
            }
        }
    }

    /// The shared lane, taken once: when the first role change asks for it. At
    /// that moment staff may also give the role more permissions.
    #[derive(Debug)]
    struct TakenForRoleChange {
        lane: PressLane,
        asked: std::sync::atomic::AtomicUsize,
        staff_edit: bool,
        role_is_admin: Arc<AtomicBool>,
    }

    impl SendAdmission for TakenForRoleChange {
        fn token_key(&self) -> &TokenKey {
            self.lane.token_key()
        }

        fn admit(&self) -> ClaimFuture<'_> {
            // The acknowledgement and four reads come first.
            if self.asked.fetch_add(1, Ordering::Relaxed) == 5 {
                self.role_is_admin.store(self.staff_edit, Ordering::Relaxed);
                return Box::pin(async { Err(AdmissionError::Blocked) });
            }
            self.lane.admit()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_role_change_reads_the_role_policy_again() {
        for (staff_edit, writes, reply) in [
            (false, 1, "You’ll receive Voice Open pings."),
            (true, 0, UNAVAILABLE),
        ] {
            let role_is_admin = Arc::new(AtomicBool::new(false));
            let (origin, mut requests, server) = discord_delayed(
                || {},
                |_, _| false,
                Duration::ZERO,
                Arc::clone(&role_is_admin),
            )
            .await;
            let lane = TakenForRoleChange {
                lane: PressLane::new(),
                asked: Default::default(),
                staff_edit,
                role_is_admin,
            };
            let service = press_lobby(origin, lane);
            let admission = ResponderAdmission::new();
            assert!(service.dispatch(
                &control("two:beacon:role:4", 3, MEMBER, 70, Value::Null),
                &two_bot_discord::command_identity::CommandIdentities::default(),
                &admission,
                tokio::time::Instant::now(),
            ));
            settled(&admission).await;
            let (mut role_writes, mut replies) = (0, Vec::new());
            while let Ok((method, _, body)) = requests.try_recv() {
                if method == Method::PUT || method == Method::DELETE {
                    role_writes += 1;
                } else if method == Method::PATCH {
                    replies.push(body.expect("reply body")["content"].clone());
                }
            }
            assert_eq!(role_writes, writes, "staff edit: {staff_edit}");
            assert_eq!(replies, [reply], "staff edit: {staff_edit}");
            server.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_press_above_the_limit_never_runs_and_is_logged_as_failed() {
        let note = control("two:beacon:note:4", 3, STARTER, 70, Value::Null);
        let limit = VOICE_RESPONDER_MAX_IN_FLIGHT;
        let (presses, _) = press_at_once(vec![note; limit + 2], Duration::ZERO).await;
        for (id, press) in &presses {
            let (callbacks, finished) = if *id <= limit as u64 {
                (1, ok())
            } else {
                (0, vec![("failed".to_owned(), "lobby_dropped".to_owned())])
            };
            assert_eq!(press.callbacks.len(), callbacks, "press {id}");
            assert_eq!(press.finished, finished, "press {id}");
        }
    }

    #[tokio::test]
    async fn both_presses_are_answered_when_the_postgres_pool_is_full() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        // Two concurrent claims must share the only connection.
        let db = two_bot_testsupport::TestDatabase::create_with_max_connections(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
            1,
        )
        .await
        .expect("disposable test database");
        let lane = two_bot_core::send_admission::PgSendAdmission::new(db.pool().clone(), "fixture")
            .expect("shared send lane");
        let note = control("two:beacon:note:4", 3, STARTER, 70, Value::Null);
        let (presses, _) = press_on_lane(vec![note; 2], Duration::ZERO, lane).await;
        db.close().await.expect("clean up fixture");

        for (id, press) in &presses {
            assert_eq!(press.callbacks.len(), 1, "press {id}: {press:?}");
            assert_eq!(press.callbacks[0]["type"], 9, "press {id}");
            assert_eq!(press.finished, ok(), "press {id}");
        }
    }

    #[tokio::test]
    async fn an_answered_button_lets_another_process_call_discord() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let db = two_bot_testsupport::TestDatabase::create(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
        )
        .await
        .expect("disposable test database");
        let (origin, mut requests, server) = discord().await;
        let process = || {
            let lane =
                two_bot_core::send_admission::PgSendAdmission::new(db.pool().clone(), "fixture")
                    .expect("shared send lane");
            two_bot_discord::ActionExecutor::with_admission(
                "fixture".to_owned(),
                Some(origin.clone()),
                Arc::new(lane),
            )
            .expect("loopback executor")
        };
        let service = lobby(db.pool().clone(), process());
        let admission = ResponderAdmission::new();
        let button = control("two:beacon:role:4", 3, MEMBER, 70, Value::Null);
        assert!(service.dispatch(
            &button,
            &two_bot_discord::command_identity::CommandIdentities::default(),
            &admission,
            tokio::time::Instant::now(),
        ));
        let every_permit = VOICE_RESPONDER_MAX_IN_FLIGHT as u32;
        let _answered = tokio::time::timeout(
            Duration::from_secs(5),
            admission.permits.acquire_many(every_permit),
        )
        .await
        .expect("the button was answered");

        let next = process().post_message("900", "next", None).await;
        assert_eq!(next.expect("next call from another process"), "80");
        let mut methods = Vec::new();
        while let Ok((method, _, _)) = requests.try_recv() {
            methods.push(method);
        }
        assert_eq!(
            methods,
            [Method::POST, Method::PUT, Method::PATCH, Method::POST]
        );
        server.abort();
        drop(service);
        db.close().await.expect("clean up fixture");
    }

    #[tokio::test]
    async fn controls_scope_notes_quiet_and_role_changes_to_the_active_card() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let db = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
            .await
            .expect("disposable test database");
        sqlx::raw_sql(include_str!(
            "../../../../core/tests/fixtures/lobby_beacon_reservation.sql"
        ))
        .execute(db.pool())
        .await
        .expect("fixture schema");

        let (origin, mut requests, server) = discord().await;
        let service = lobby(
            db.pool().clone(),
            two_bot_discord::ActionExecutor::with_proxy("fixture".to_owned(), Some(origin))
                .expect("loopback control executor"),
        );
        let role = control("two:beacon:role:4", 3, MEMBER, 70, Value::Null);
        let wrong_source = control("two:beacon:role:4", 3, MEMBER, 71, Value::Null);
        assert!(service.authorized(&role, 4, MEMBER, BOT, false));
        assert!(!service.authorized(&role, 4, MEMBER, BOT, true));
        assert!(!service.authorized(&wrong_source, 4, MEMBER, BOT, false));
        let admission = ResponderAdmission::new();
        let identities = two_bot_discord::command_identity::CommandIdentities::default();
        for (expected, reply) in [
            (Method::PUT, "You’ll receive Voice Open pings."),
            (Method::DELETE, "You’ve dropped Voice Open pings."),
        ] {
            assert!(service.dispatch(&role, &identities, &admission, tokio::time::Instant::now()));
            tokio::time::timeout(Duration::from_secs(3), async {
                let (method, _, _) = requests.recv().await.expect("acknowledgment");
                assert_eq!(method, Method::POST);
                let (method, path, _) = requests.recv().await.expect("role write");
                assert_eq!(method, expected);
                assert_eq!(
                    path,
                    format!("/api/v10/guilds/{GUILD}/members/{MEMBER}/roles/{ROLE}")
                );
                let (method, _, response) = requests.recv().await.expect("role reply");
                assert_eq!(method, Method::PATCH);
                assert_eq!(response.expect("ephemeral reply")["content"], reply);
            })
            .await
            .expect("role response deadline");
            settled(&admission).await;
        }

        assert_eq!(
            service.note(MEMBER, Some(4), Some("spoofed".into())),
            UNAVAILABLE
        );
        let note_button = control("two:beacon:note:4", 3, STARTER, 70, Value::Null);
        assert!(service.dispatch(
            &note_button,
            &identities,
            &admission,
            tokio::time::Instant::now()
        ));
        let (method, _, modal) = tokio::time::timeout(Duration::from_secs(3), requests.recv())
            .await
            .expect("modal deadline")
            .expect("modal callback");
        assert_eq!(method, Method::POST);
        assert_eq!(
            modal.expect("modal payload")["data"]["custom_id"],
            "two:beacon:note-submit:4"
        );
        let note = control(
            "lobby-note",
            2,
            STARTER,
            70,
            json!([{"name": "text", "type": 3, "value": "Looking for company"}]),
        );
        assert!(service.dispatch(&note, &identities, &admission, tokio::time::Instant::now()));
        let reply = async {
            let (method, path, _) = requests.recv().await.expect("acknowledgment");
            assert_eq!(method, Method::POST);
            assert!(path.ends_with("/interactions/10/fixture/callback"));
            let (method, _, mut response) = requests.recv().await.expect("reply");
            assert_eq!(method, Method::PATCH);
            let response = response.take().expect("ephemeral note receipt");
            assert_eq!(response["content"], "Lobby note updated.");
        };
        tokio::time::timeout(Duration::from_secs(3), reply)
            .await
            .expect("note response deadline");
        assert!(service.state().cards[&200]
            .card
            .render()
            .contains("Looking for company"));
        assert_eq!(
            service.quiet(STARTER, Quiet::Session).await,
            "Quiet for this voice stay."
        );
        assert_eq!(service.state().quiet.get(&STARTER), Some(&200));
        assert!(service.state().cards[&200].card.closed.is_some());
        assert!(!service.authorized(&role, 4, MEMBER, BOT, false));
        assert_eq!(
            service.quiet(STARTER, Quiet::Always).await,
            "Automatic lobby cards are off for you."
        );
        assert_eq!(
            service.quiet(STARTER, Quiet::Off).await,
            "Automatic lobby cards are allowed again."
        );
        assert!(!service.state().quiet.contains_key(&STARTER));
        assert_eq!(
            service.quiet(MEMBER, Quiet::Session).await,
            "Join a voice channel to go quiet for this stay."
        );

        server.abort();
        drop(service);
        db.close().await.expect("clean up fixture");
    }

    /// Presses lobby controls while Discord and the database are down, and
    /// returns the one text the member sees for each.
    async fn replies_while_down(controls: &[Interaction]) -> Vec<String> {
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().fallback(move |request: Request| {
            let seen_tx = seen_tx.clone();
            async move {
                let (parts, body) = request.into_parts();
                if parts.uri.path().contains("/guilds/") {
                    return StatusCode::FORBIDDEN.into_response();
                }
                let bytes = axum::body::to_bytes(body, 4096)
                    .await
                    .expect("fixture body");
                let body: Value = serde_json::from_slice(&bytes).expect("JSON body");
                seen_tx.send(body).expect("record reply");
                Json(json!({"id": "80"})).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let origin = format!("http://{}", listener.local_addr().expect("loopback"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("postgres://fixture@127.0.0.1:1/fixture")
            .expect("unreachable pool");
        let service = lobby(
            pool,
            two_bot_discord::ActionExecutor::with_proxy("fixture".to_owned(), Some(origin))
                .expect("loopback executor"),
        );
        let mut texts = Vec::new();
        for control in controls {
            let admission = ResponderAdmission::new();
            assert!(service.dispatch(
                control,
                &two_bot_discord::command_identity::CommandIdentities::default(),
                &admission,
                tokio::time::Instant::now(),
            ));
            let every_permit = VOICE_RESPONDER_MAX_IN_FLIGHT as u32;
            let _answered = tokio::time::timeout(
                Duration::from_secs(5),
                admission.permits.acquire_many(every_permit),
            )
            .await
            .expect("the control was answered");
            let mut shown = Vec::new();
            while let Ok(body) = seen.try_recv() {
                let content = body["content"]
                    .as_str()
                    .or(body["data"]["content"].as_str());
                shown.extend(content.map(str::to_owned));
            }
            let [text] = shown.as_slice() else {
                panic!("one member-visible text, got {shown:?}");
            };
            texts.push(text.clone());
        }
        server.abort();
        texts
    }

    #[tokio::test]
    async fn only_a_failed_lobby_control_shows_a_reference() {
        let quiet = |mode: &str| {
            let options = json!([{"name": "mode", "type": 3, "value": mode}]);
            control("quiet", 2, MEMBER, 70, options)
        };
        let role = |source| control("two:beacon:role:4", 3, MEMBER, source, Value::Null);
        let shown =
            replies_while_down(&[role(70), role(71), quiet("always"), quiet("session")]).await;
        let reference = two_bot_core::reference::Reference::from_snowflake(10);
        assert_eq!(
            shown,
            [
                format!("{UNAVAILABLE}\n-# Ref: {reference}"),
                UNAVAILABLE.to_owned(),
                format!("I couldn’t save that preference. Try again.\n-# Ref: {reference}"),
                "Join a voice channel to go quiet for this stay.".to_owned(),
            ]
        );
    }

    /// One press: the writes Discord got, the final text, and how it finished.
    struct Pressed {
        writes: Vec<Method>,
        text: Option<String>,
        flows: Vec<(String, String)>,
    }

    async fn press(
        control: &Interaction,
        card_closes_during_read: bool,
        refuses: fn(&Method, &str) -> bool,
    ) -> Pressed {
        use crate::voice_rooms::tests::failure_reference::{capture_flows, completions};

        let shared = Arc::new(std::sync::OnceLock::<Arc<LobbyBeacons>>::new());
        let reader = Arc::clone(&shared);
        let on_read = move || {
            if let Some(service) = reader.get().filter(|_| card_closes_during_read) {
                let now = service.now();
                let mut state = service.state();
                state.cards.get_mut(&200).expect("card").card.close(now);
            }
        };
        let (origin, mut requests, server) = discord_with(on_read, refuses).await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("postgres://fixture@127.0.0.1:1/fixture")
            .expect("unreachable pool");
        let executor =
            two_bot_discord::ActionExecutor::with_proxy("fixture".to_owned(), Some(origin))
                .expect("loopback executor");
        let service = lobby(pool, executor);
        assert!(shared.set(Arc::clone(&service)).is_ok());

        let (capture, _guard) = capture_flows();
        let admission = ResponderAdmission::new();
        let identities = two_bot_discord::command_identity::CommandIdentities::default();
        assert!(service.dispatch(
            control,
            &identities,
            &admission,
            tokio::time::Instant::now()
        ));
        let every_permit = VOICE_RESPONDER_MAX_IN_FLIGHT as u32;
        let _finished = tokio::time::timeout(
            Duration::from_secs(5),
            admission.permits.acquire_many(every_permit),
        )
        .await
        .expect("the control finished");
        let mut writes = Vec::new();
        let mut text = None;
        while let Ok((method, _, body)) = requests.try_recv() {
            let content = body.and_then(|body| body["content"].as_str().map(str::to_owned));
            text = content.or(text);
            writes.push(method);
        }
        server.abort();
        Pressed {
            writes,
            text,
            flows: completions(&capture),
        }
    }

    fn none(_: &Method, _: &str) -> bool {
        false
    }

    #[tokio::test]
    async fn a_card_that_closes_during_a_role_press_is_a_plain_refusal() {
        let role = control("two:beacon:role:4", 3, MEMBER, 70, Value::Null);
        let reference = two_bot_core::reference::Reference::from_snowflake(10);

        let closed = press(&role, true, none).await;
        assert_eq!(closed.writes, [Method::POST, Method::PATCH], "no role sent");
        assert_eq!(closed.text.as_deref(), Some(UNAVAILABLE));
        assert_eq!(closed.flows, [("ok".to_owned(), String::new())]);

        let open = press(&role, false, none).await;
        assert_eq!(open.writes, [Method::POST, Method::PUT, Method::PATCH]);
        assert_eq!(
            open.text.as_deref(),
            Some("You’ll receive Voice Open pings.")
        );
        assert_eq!(open.flows, [("ok".to_owned(), String::new())]);

        let refused = press(&role, false, |method, _| *method == Method::PUT).await;
        assert_eq!(refused.writes, [Method::POST, Method::PUT, Method::PATCH]);
        let text = format!("I couldn’t confirm the role change.\n-# Ref: {reference}");
        assert_eq!(refused.text, Some(text));
        assert_eq!(
            refused.flows,
            [("failed".to_owned(), "lobby_role".to_owned())]
        );
    }

    #[tokio::test]
    async fn every_lobby_control_finishes_once_with_its_real_outcome() {
        let quiet = |mode: &str| {
            let options = json!([{"name": "mode", "type": 3, "value": mode}]);
            control("quiet", 2, STARTER, 70, options)
        };
        let note = || {
            let options = json!([{"name": "text", "type": 3, "value": "hi"}]);
            control("lobby-note", 2, STARTER, 70, options)
        };
        let role = || control("two:beacon:role:4", 3, MEMBER, 70, Value::Null);
        let modal = || control("two:beacon:note:4", 3, STARTER, 70, Value::Null);
        let callback: fn(&Method, &str) -> bool = |method, _| *method == Method::POST;
        let edit: fn(&Method, &str) -> bool = |method, _| *method == Method::PATCH;
        let all: fn(&Method, &str) -> bool = |method, _| *method != Method::POST;
        let (post, put, patch) = (Method::POST, Method::PUT, Method::PATCH);
        for (case, control, refuses, writes, outcome, class) in [
            (
                "quiet",
                quiet("session"),
                none as fn(&Method, &str) -> bool,
                vec![&post, &patch],
                "ok",
                "",
            ),
            (
                "quiet, save fails",
                quiet("always"),
                none,
                vec![&post, &patch],
                "failed",
                "lobby_store",
            ),
            ("note", note(), none, vec![&post, &patch], "ok", ""),
            (
                "note, reply lost",
                note(),
                edit,
                vec![&post, &patch],
                "failed",
                "lobby_delivery",
            ),
            (
                "role, defer lost",
                role(),
                callback,
                vec![&post],
                "failed",
                "lobby_delivery",
            ),
            (
                "role, reply lost",
                role(),
                edit,
                vec![&post, &put, &patch],
                "failed",
                "lobby_delivery",
            ),
            (
                "role and reply lost",
                role(),
                all,
                vec![&post, &put, &patch],
                "failed",
                "lobby_role",
            ),
            ("modal", modal(), none, vec![&post], "ok", ""),
            (
                "modal lost",
                modal(),
                callback,
                vec![&post],
                "failed",
                "lobby_delivery",
            ),
        ] {
            let pressed = press(&control, false, refuses).await;
            assert_eq!(pressed.writes.iter().collect::<Vec<_>>(), writes, "{case}");
            assert_eq!(
                pressed.flows,
                [(outcome.to_owned(), class.to_owned())],
                "{case}"
            );
        }

        let mut foreign = quiet("session");
        foreign.application_id = Id::new(BOT + 1);
        let pressed = press(&foreign, false, none).await;
        assert!(pressed.writes.is_empty() && pressed.flows.is_empty());
    }
}

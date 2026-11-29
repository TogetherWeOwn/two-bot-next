use super::*;
use two_bot_core::{
    lobby_beacon::Quiet,
    self_roles::{PanelMode, SelfRoleOption, SelfRolePanel},
};
use two_bot_discord::lobby_beacon::{decode, modal, Action};

const UNAVAILABLE: &str = "That lobby control is no longer available.";

impl LobbyBeacons {
    pub(in crate::voice_rooms) fn dispatch(
        self: &Arc<Self>,
        interaction: &Interaction,
        identities: &two_bot_discord::command_identity::CommandIdentities,
        admission: &ResponderAdmission,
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
        let Ok(permit) = Arc::clone(&admission.permits).try_acquire_owned() else {
            admission.record_drop(interaction.id.get());
            return true;
        };
        let member = member.id.get();
        let interaction = interaction.clone();
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let _permit = permit;
            let Some(bot) = service
                .bot_id()
                .filter(|bot| *bot == interaction.application_id.get())
            else {
                return;
            };
            let source = |starter| {
                id.is_none_or(|id| service.authorized(&interaction, id, member, bot, starter))
            };
            let authorized = source(!matches!(action, Action::Role));
            if let (Some(id), Action::Modal { quiet }) = (id, &action) {
                let response = authorized
                    .then(|| modal(id, *quiet))
                    .flatten()
                    .unwrap_or_else(|| ephemeral_no_mentions_response(UNAVAILABLE));
                let _ = service
                    .executor
                    .answer_interaction(interaction.id.get(), &interaction.token, &response)
                    .await;
                return;
            }
            let response = InteractionResponse {
                kind: InteractionResponseType::DeferredChannelMessageWithSource,
                data: Some(InteractionResponseData {
                    flags: Some(MessageFlags::EPHEMERAL),
                    ..InteractionResponseData::default()
                }),
            };
            if service
                .executor
                .answer_interaction(interaction.id.get(), &interaction.token, &response)
                .await
                .is_err()
            {
                return;
            }
            let reply = if authorized && source(!matches!(action, Action::Role)) {
                match action {
                    Action::Quiet(mode) => service.quiet(member, mode).await,
                    Action::Note(note) => service.note(member, id, note),
                    Action::Role => service.toggle(&interaction, id, member, bot).await,
                    _ => "Choose session, always or off. Lobby notes can be up to 140 characters.",
                }
            } else {
                UNAVAILABLE
            };
            let _ = service
                .executor
                .finish_interaction(interaction.application_id.get(), &interaction.token, reply)
                .await;
        });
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
            return "A role change is in progress. Try again shortly.";
        };
        let guild = self.guild.to_string();
        let user = member.to_string();
        let role = self.settings.role.to_string();
        let Ok(snapshot) = self
            .executor
            .fetch_self_role_snapshot(&guild, &user, &bot.to_string())
            .await
        else {
            return UNAVAILABLE;
        };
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
        let add = !snapshot.member_role_ids.contains(&role);
        let still_open = || async { Ok(self.authorized(interaction, id, member, bot, false)) };
        match self
            .executor
            .self_role_step(&guild, &user, &role, add, still_open)
            .await
        {
            Ok(exchange) if exchange.result.is_ok() && add => "You’ll receive Voice Open pings.",
            Ok(exchange) if exchange.result.is_ok() => "You’ve dropped Voice Open pings.",
            _ => "I couldn’t confirm the role change.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path, Request},
        http::{Method, StatusCode},
        routing::get,
        Json, Router,
    };
    use serde_json::{json, Value};

    fn control(action: &str, kind: u8, member: u64, source: u64, data: Value) -> Interaction {
        let message = json!({
            "id": source.to_string(), "channel_id": "2", "type": 0,
            "author": {"id": "999", "username": "Owen", "discriminator": "0", "bot": true},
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
            "id": "10", "application_id": "999", "guild_id": "100", "type": kind,
            "token": "fixture", "attachment_size_limit": 10485760, "entitlements": [],
            "authorizing_integration_owners": {}, "message": message, "data": data,
            "member": {"user": {"id": member.to_string(), "username": "Member", "discriminator": "0"},
                       "roles": [], "deaf": false, "mute": false, "flags": 0,
                       "joined_at": "2026-11-29T00:00:00.000000+00:00"},
        }))
        .expect("wire control")
    }

    #[tokio::test]
    #[ignore = "requires a disposable test database"]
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

        let (request_tx, mut requests) = tokio::sync::mpsc::channel(8);
        let app = Router::new()
            .route("/api/v10/guilds/100/members/{id}", get(|Path(id): Path<String>| async move {
                if id == "999" {
                    Json(json!({"user": {"id": id, "bot": true}, "roles": ["8"]}))
                } else {
                    Json(json!({"user": {"id": id}, "roles": []}))
                }
            }))
            .route("/api/v10/guilds/100/roles", get(|| async {
                Json(json!([
                    {"id":"100","permissions":"1024","position":0,"managed":false,"color":0},
                    {"id":"3","permissions":"0","position":2,"managed":false,"color":0},
                    {"id":"8","permissions":"268435456","position":10,"managed":true,"color":0}
                ]))
            }))
            .route("/api/v10/guilds/100/channels", get(|| async {
                Json(json!([{"id":"2","guild_id":"100","name":"voice-lobby","permission_overwrites":[]}]))
            }))
            .fallback(move |request: Request| {
                let request_tx = request_tx.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let path = parts.uri.path().to_owned();
                    let bytes = axum::body::to_bytes(body, 4096).await.expect("fixture body");
                    let value = serde_json::from_slice::<Value>(&bytes).ok();
                    request_tx.try_send((parts.method, path, value)).expect("record request");
                    StatusCode::NO_CONTENT
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let port = listener.local_addr().expect("loopback").port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let live = LiveGuild::new(100);
        live.write_state().bot = Some(BotAccess {
            member_id: 999,
            guild_owner_id: 900,
            system_channel_id: None,
            member_roles: vec![],
            roles: vec![],
        });
        let service = Arc::new(LobbyBeacons {
            guild: 100,
            settings: BeaconSettings {
                channel: 2,
                role: 3,
                timing: two_bot_core::lobby_beacon::Timing::default(),
                excluded: HashSet::new(),
            },
            pool: db.pool().clone(),
            clock: tokio::time::Instant::now(),
            state: Mutex::new(BeaconState {
                live: Some(live),
                locations: HashMap::from([(20, 200)]),
                ..BeaconState::default()
            }),
            executor: two_bot_discord::ActionExecutor::with_proxy(
                "fixture".to_owned(),
                Some(format!("http://127.0.0.1:{port}")),
            )
            .expect("loopback control executor"),
            aliases: AliasTable::from_entries([] as [(&str, &str); 0]).expect("empty aliases"),
            role_writes: tokio::sync::Mutex::new(()),
            name_policy: Arc::new(AutomodPolicy::default()),
        });
        service.state().cards.insert(
            200,
            OpenCard {
                id: 4,
                message: MessageRef {
                    channel_id: 2,
                    message_id: 70,
                },
                card: Beacon::new(200, 20, "Starter".into(), service.now(), 1),
                reconcile_after: service.now(),
            },
        );
        let role = control("two:beacon:role:4", 3, 30, 70, Value::Null);
        let wrong_source = control("two:beacon:role:4", 3, 30, 71, Value::Null);
        assert!(service.authorized(&role, 4, 30, 999, false));
        assert!(!service.authorized(&role, 4, 30, 999, true));
        assert!(!service.authorized(&wrong_source, 4, 30, 999, false));
        assert_eq!(
            service.toggle(&role, Some(4), 30, 999).await,
            "You’ll receive Voice Open pings."
        );
        let (method, path, _) = requests.try_recv().expect("role write");
        assert_eq!(method, Method::PUT);
        assert_eq!(path, "/api/v10/guilds/100/members/30/roles/3");

        assert_eq!(
            service.note(30, Some(4), Some("spoofed".into())),
            UNAVAILABLE
        );
        let admission = ResponderAdmission::new();
        let identities = two_bot_discord::command_identity::CommandIdentities::default();
        let note_button = control("two:beacon:note:4", 3, 20, 70, Value::Null);
        assert!(service.dispatch(&note_button, &identities, &admission));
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
            20,
            70,
            json!([{"name": "text", "type": 3, "value": "Looking for company"}]),
        );
        assert!(service.dispatch(&note, &identities, &admission));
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
            service.quiet(20, Quiet::Session).await,
            "Quiet for this voice stay."
        );
        assert_eq!(service.state().quiet.get(&20), Some(&200));
        assert!(service.state().cards[&200].card.closed.is_some());
        assert!(!service.authorized(&role, 4, 30, 999, false));
        assert_eq!(
            service.quiet(20, Quiet::Always).await,
            "Automatic lobby cards are off for you."
        );
        assert_eq!(
            service.quiet(20, Quiet::Off).await,
            "Automatic lobby cards are allowed again."
        );
        assert!(!service.state().quiet.contains_key(&20));
        assert_eq!(
            service.quiet(30, Quiet::Session).await,
            "Join a voice channel to go quiet for this stay."
        );

        server.abort();
        drop(service);
        db.close().await.expect("clean up fixture");
    }
}

use super::*;
use two_bot_core::lobby_beacon::Quiet;
use two_bot_discord::lobby_beacon::{decode, modal, Action};

const UNAVAILABLE: &str = "That lobby control is no longer available.";

impl LobbyBeacons {
    pub(in crate::voice_rooms) fn dispatch(
        self: &Arc<Self>,
        interaction: &Interaction,
        identities: &two_bot_discord::command_identity::CommandIdentities,
        admission: &ResponderAdmission,
    ) -> bool {
        if interaction.kind == InteractionType::ApplicationCommand
            || interaction.guild_id.map(Id::get) != Some(self.guild)
        {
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
            let source = || id.is_none_or(|id| service.authorized(&interaction, id, member, bot));
            let authorized = source();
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
            let reply = if authorized && source() {
                match action {
                    Action::Quiet(mode) => service.quiet(member, mode).await,
                    Action::Note(note) => service.note(member, id, note),
                    Action::Role => UNAVAILABLE,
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

    fn authorized(&self, interaction: &Interaction, id: u64, member: u64, bot: u64) -> bool {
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
                && open.card.starter == member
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::post, Json, Router};
    use serde_json::{json, Value};

    fn note_button(source: u64) -> Interaction {
        let message = json!({
            "id": source.to_string(), "channel_id": "2", "type": 0,
            "author": {"id": "999", "username": "Owen", "discriminator": "0", "bot": true},
            "content": "Lobby", "attachments": [], "embeds": [], "mention_everyone": false,
            "mention_roles": [], "mentions": [], "pinned": false, "tts": false,
            "timestamp": "2026-11-29T00:00:00.000000+00:00",
        });
        serde_json::from_value(json!({
            "id": "10", "application_id": "999", "guild_id": "100", "type": 3,
            "token": "fixture", "attachment_size_limit": 10485760, "entitlements": [],
            "authorizing_integration_owners": {}, "message": message,
            "data": {"custom_id": "two:beacon:note:4", "component_type": 2},
            "member": {"user": {"id": "20", "username": "Member", "discriminator": "0"},
                       "roles": [], "deaf": false, "mute": false, "flags": 0,
                       "joined_at": "2026-11-29T00:00:00.000000+00:00"},
        }))
        .expect("wire control")
    }

    #[tokio::test]
    #[ignore = "requires a disposable test database"]
    async fn controls_scope_notes_and_quiet_to_the_active_card() {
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
        let app = Router::new().route(
            "/api/v10/interactions/10/fixture/callback",
            post(move |Json(body): Json<Value>| {
                let request_tx = request_tx.clone();
                async move {
                    request_tx.try_send(body).expect("record modal callback");
                    StatusCode::NO_CONTENT
                }
            }),
        );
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
        let button = note_button(70);
        assert!(!service.authorized(&button, 4, 30, 999));
        assert!(!service.authorized(&note_button(71), 4, 20, 999));
        assert_eq!(
            service.note(30, Some(4), Some("spoofed".into())),
            UNAVAILABLE
        );
        let admission = ResponderAdmission::new();
        let identities = two_bot_discord::command_identity::CommandIdentities::default();
        assert!(service.dispatch(&button, &identities, &admission));
        let response = tokio::time::timeout(Duration::from_secs(3), requests.recv())
            .await
            .expect("modal callback deadline")
            .expect("modal callback");
        assert_eq!(response["data"]["custom_id"], "two:beacon:note-submit:4");
        assert_eq!(
            service.note(20, Some(4), Some("Looking for company".into())),
            "Lobby note updated."
        );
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
        assert!(!service.authorized(&button, 4, 20, 999));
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

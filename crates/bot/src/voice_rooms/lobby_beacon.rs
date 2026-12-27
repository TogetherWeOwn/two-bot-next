//! Gateway evidence and single-writer delivery for the configured guild.
mod controls;
#[cfg(test)]
mod quiet_tests;

use super::*;
use super::{
    lobby_beacon_delivery::{BeaconDelivery, CardEdit, Publication, Settlement},
    lobby_beacon_evidence::{self as evidence, BeaconState, OpenCard},
};
use sqlx::PgPool;
use two_bot_core::{
    lobby_beacon::{Beacon, Dwell, BEACON_TTL},
    lobby_beacon_store::{self as store, BeaconSettings, Scope},
    temporal::Moment,
    voice_alias::AliasTable,
    voice_seeding::{activation_enabled, P0_KEY},
};
use two_bot_discord::lobby_beacon::buttons;

const NONCE_GRACE: Duration = Duration::from_secs(30);
pub struct LobbyBeacons {
    guild: u64,
    settings: BeaconSettings,
    pool: PgPool,
    clock: tokio::time::Instant,
    state: Mutex<BeaconState>,
    role_writes: tokio::sync::Mutex<()>,
    name_policy: Arc<AutomodPolicy>,
    executor: two_bot_discord::ActionExecutor,
    aliases: AliasTable,
    wake: Arc<tokio::sync::Notify>,
}

impl LobbyBeacons {
    pub(super) async fn boot(
        pool: PgPool,
        guild: u64,
        token: &str,
        http: Arc<RoomHttp>,
        name_policy: Arc<AutomodPolicy>,
        get: impl Fn(&str) -> Option<String>,
    ) -> Option<Arc<Self>> {
        let p0 = get(P0_KEY);
        let retention = get("TWO_RETENTION_MODE");
        if !activation_enabled(p0.as_deref(), retention.as_deref()) {
            return None;
        }
        let settings = BeaconSettings::load(&pool, guild).await.ok()??;
        let config = PgRoomStore::new(pool.clone())
            .config_snapshot(guild)
            .await
            .ok()?;
        let aliases =
            AliasTable::from_entries(config.aliases.into_iter().map(|a| (a.game, a.alias))).ok()?;
        let admission =
            two_bot_core::send_admission::PgSendAdmission::new(pool.clone(), token).ok()?;
        let executor = two_bot_discord::ActionExecutor::with_admission(
            token.to_owned(),
            None,
            Arc::new(admission),
        )
        .ok()?;
        let mut service = Self::new(guild, settings, pool, executor, aliases);
        service.name_policy = name_policy;
        let service = Arc::new(service);
        service
            .restore(OffsetDateTime::now_utc().into())
            .await
            .ok()?;
        let weak = Arc::downgrade(&service);
        let wake = Arc::clone(&service.wake);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = wake.notified() => {}
                }
                let Some(service) = weak.upgrade() else { break };
                service.tick(&http).await;
            }
        });
        Some(service)
    }

    pub fn new(
        guild: u64,
        settings: BeaconSettings,
        pool: PgPool,
        executor: two_bot_discord::ActionExecutor,
        aliases: AliasTable,
    ) -> Self {
        Self {
            guild,
            settings,
            pool,
            clock: tokio::time::Instant::now(),
            state: Mutex::default(),
            role_writes: tokio::sync::Mutex::new(()),
            name_policy: Arc::default(),
            executor,
            aliases,
            wake: Arc::default(),
        }
    }

    /// `wall` is the time of the restart, so a card keeps the age that it really has.
    pub async fn restore(&self, wall: Moment) -> Result<(), sqlx::Error> {
        let rows = store::load_open(&self.pool, self.guild).await?;
        let now = self.now();
        let mut state = self.state();
        for row in rows {
            let age = wall.elapsed_since(row.created_at).duration();
            let mut card = Beacon::new(
                row.channel,
                row.starter,
                String::new(),
                now.saturating_sub(age),
                row.created_at.floor_discord_seconds(),
            );
            card.peak = row.peak;
            card.sparked = row.sparked;
            card.close(now);
            let message = MessageRef {
                channel_id: row.text_channel,
                message_id: row.message.unwrap_or(0),
            };
            state.cards.insert(
                row.channel,
                OpenCard {
                    id: row.id,
                    message,
                    card,
                    reconcile_after: now + NONCE_GRACE,
                },
            );
        }
        Ok(())
    }

    pub fn guild(&self) -> u64 {
        self.guild
    }

    fn now(&self) -> Duration {
        BEACON_TTL + self.clock.elapsed()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, BeaconState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn bot_id(&self) -> Option<u64> {
        let state = self.state();
        let facts = state.live.as_ref()?.read_state();
        Some(facts.bot.as_ref()?.member_id)
    }

    pub fn disconnect(&self) {
        let mut state = self.state();
        state.live = None;
        state.may_send = false;
        state.dwell.clear();
    }

    pub(super) fn dismiss_member(&self, member: u64) {
        let now = self.now();
        let mut state = self.state();
        if let Some(channel) = state.locations.get(&member).copied() {
            state.quiet.insert(member, channel);
        }
        for open in state
            .cards
            .values_mut()
            .filter(|open| open.card.starter == member)
        {
            open.card.close_for_privacy(now);
        }
        state.refresh(&self.aliases, now);
        self.wake.notify_one();
    }

    pub fn observe(
        &self,
        event: &Event,
        cache: &DefaultInMemoryCache,
        live: impl FnOnce() -> Option<LiveGuild>,
    ) {
        let guild = self.guild;
        match event {
            Event::GuildDelete(deleted) if deleted.id.get() == guild => {
                self.disconnect();
                if deleted.unavailable != Some(true) {
                    for card in self.state().cards.values_mut() {
                        card.card.close(self.now());
                    }
                }
                return;
            }
            Event::Ready(_) => {
                self.disconnect();
                return;
            }
            Event::VoiceStateUpdate(update) if update.guild_id.map(Id::get) == Some(guild) => {}
            Event::GuildCreate(create) if create.id().get() == guild => {}
            Event::GuildUpdate(update) if update.id.get() == guild => {}
            Event::ChannelUpdate(update) if update.guild_id.map(Id::get) == Some(guild) => {}
            Event::ChannelDelete(delete) if delete.guild_id.map(Id::get) == Some(guild) => {}
            Event::RoleUpdate(update) if update.guild_id.get() == guild => {}
            Event::RoleDelete(delete) if delete.guild_id.get() == guild => {}
            Event::MemberUpdate(update) if update.guild_id.get() == guild => {}
            Event::MemberRemove(remove) if remove.guild_id.get() == guild => {}
            Event::Resumed => {}
            _ => return,
        }
        let Some(live) = live() else {
            self.disconnect();
            return;
        };
        let Some(sample) = evidence::observe(guild, &self.settings, cache, &live) else {
            self.disconnect();
            return;
        };
        let mut state = self.state();
        state
            .quiet
            .retain(|member, channel| sample.locations.get(member) == Some(channel));
        state.locations = sample.locations;
        state.rooms = sample.rooms;
        state.names = sample.names;
        state.live = Some(live);
        state.may_send = sample.may_send;
        if let Event::VoiceStateUpdate(update) = event {
            let afk = cache
                .guild(Id::new(guild))
                .and_then(|guild| guild.afk_channel_id());
            if afk.is_some() && update.channel_id == afk {
                for open in state
                    .cards
                    .values_mut()
                    .filter(|open| open.card.starter == update.user_id.get())
                {
                    open.card.close(self.now());
                }
            }
        }
        state.refresh(&self.aliases, self.now());
    }

    /// Close the open cards of members who opted out of analytics.
    async fn close_opted_out(&self) {
        let open = |open: &OpenCard| open.card.closed.is_none();
        if !self.state().cards.values().any(open) {
            return;
        }
        match store::opted_out_starters(&self.pool, self.guild).await {
            Ok(starters) => {
                let now = self.now();
                for card in self.state().cards.values_mut() {
                    if open(card) && starters.contains(&card.card.starter) {
                        card.card.close_for_privacy(now);
                    }
                }
            }
            Err(_) => warn!("lobby beacon opt-out check failed"),
        }
    }

    /// Go quiet for members with a saved `/quiet always` who are left alone
    /// under someone else's card, so that it stops inviting people to join them.
    async fn quiet_lone_guests(&self) {
        let guests = self.state().lone_guests();
        if guests.is_empty() {
            return;
        }
        match store::permanently_quiet(&self.pool, self.guild, &guests).await {
            Ok(members) => {
                let mut state = self.state();
                for member in members {
                    if let Some(channel) = state.locations.get(&member).copied() {
                        state.quiet.insert(member, channel);
                    }
                }
            }
            Err(_) => warn!("lobby beacon quiet check failed"),
        }
    }

    pub async fn tick(&self, http: &RoomHttp) {
        self.close_opted_out().await;
        self.quiet_lone_guests().await;
        let now = self.now();
        let (channels, candidate) = {
            let mut state = self.state();
            state.refresh(&self.aliases, now);
            let channels: Vec<_> = state.cards.keys().copied().collect();
            let candidate = state.candidate(now, self.settings.timing);
            (channels, candidate)
        };
        let delivery = BeaconDelivery {
            guild: self.guild,
            pool: &self.pool,
            http,
            executor: &self.executor,
        };
        for channel in channels {
            let Some((mut message, id, text, peak, sparked, closed, reconcile_after)) =
                self.state().cards.get_mut(&channel).and_then(|open| {
                    open.card.edit(now).map(|text| {
                        (
                            open.message,
                            open.id,
                            text,
                            open.card.peak,
                            open.card.sparked,
                            open.card.closed.is_some(),
                            open.reconcile_after,
                        )
                    })
                })
            else {
                continue;
            };
            let components = if closed { vec![] } else { buttons(id, true) };
            let edit = CardEdit {
                id,
                text: &text,
                components: &components,
                peak,
                sparked,
                closed,
                bot: if message.message_id == 0 {
                    self.bot_id()
                } else {
                    None
                },
                nonce_grace_elapsed: now >= reconcile_after,
            };
            let settled = delivery.edit(&mut message, edit).await;
            let mut state = self.state();
            if settled == Settlement::Closed {
                state.cards.remove(&channel);
            } else if let Some(open) = state.cards.get_mut(&channel) {
                open.message = message;
                if settled == Settlement::Updated {
                    open.card.published(text);
                }
            }
        }
        if let Some((channel, starter, dwell)) = candidate {
            self.open(&delivery, channel, starter, dwell).await;
        }
    }

    async fn open(
        &self,
        delivery: &BeaconDelivery<'_>,
        channel: u64,
        starter: u64,
        expected: Dwell,
    ) {
        let id = rand::random::<std::num::NonZeroU64>().get();
        let (dwell, mut card) = {
            let mut state = self.state();
            let Some(dwell) = state.dwell.get_mut(&channel).and_then(Option::as_mut) else {
                return;
            };
            if *dwell != expected {
                return;
            }
            dwell.mark_attempted();
            let dwell = *dwell;
            let name = state
                .names
                .get(&starter)
                .cloned()
                .unwrap_or_else(|| "member".to_owned());
            let mut card = Beacon::new(
                channel,
                starter,
                name,
                self.now(),
                Moment::from(OffsetDateTime::now_utc()).floor_discord_seconds(),
            );
            card.observe(&[starter], state.game(starter, &self.aliases), self.now());
            (dwell, card)
        };
        let scope = Scope {
            guild: self.guild,
            text_channel: self.settings.channel,
            role: self.settings.role,
            timing: self.settings.timing,
        };
        let valid = || {
            let state = self.state();
            state.dwell.get(&channel) == Some(&Some(dwell))
                && state.live.as_ref().is_some_and(|live| {
                    let facts = live.read_state();
                    facts.ready && !facts.creator_channels.contains(&channel)
                })
        };
        let components = buttons(id, true);
        let message = match delivery
            .publish(&scope, id, &card, &components, valid)
            .await
        {
            Publication::Confirmed(message) => {
                card.published(card.render());
                message
            }
            Publication::Uncertain => {
                warn!("lobby beacon delivery outcome unknown");
                card.close(self.now());
                MessageRef {
                    channel_id: self.settings.channel,
                    message_id: 0,
                }
            }
            Publication::Declined => return,
        };
        let mut state = self.state();
        if state.dwell.get(&channel) != Some(&Some(dwell)) {
            card.close_for_privacy(self.now());
        }
        state.cards.insert(
            channel,
            OpenCard {
                id,
                message,
                card,
                reconcile_after: self.now() + NONCE_GRACE,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::sink::{guild_event, ready_event, voice_event};
    use super::*;
    use axum::{
        http::StatusCode,
        routing::{patch, post},
        Json, Router,
    };
    use twilight_model::gateway::payload::incoming::GuildCreate;

    #[tokio::test]
    async fn worker_posts_updates_and_reconciles_a_restored_card() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let db = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
            .await
            .expect("database");
        sqlx::raw_sql(include_str!(
            "../../../core/tests/fixtures/lobby_beacon_reservation.sql"
        ))
        .execute(db.pool())
        .await
        .expect("schema");
        sqlx::query("UPDATE lobby_beacon_settings SET guild_id='100' WHERE guild_id='1'")
            .execute(db.pool())
            .await
            .expect("test guild");
        let settings = BeaconSettings::load(db.pool(), 100)
            .await
            .expect("settings")
            .expect("enabled");
        let (patches, mut edits) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/api/v10/channels/2/messages",
                post(|| async { Json(serde_json::json!({"id": "70"})) }),
            )
            .route(
                "/api/v10/channels/2/messages/70",
                patch(move |Json(body): Json<serde_json::Value>| async move {
                    patches.send(body).expect("mock Discord edit");
                    StatusCode::NO_CONTENT
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let port = listener.local_addr().expect("fixture address").port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let http = RoomHttp::for_loopback_test(port).expect("loopback writer");
        let executor = two_bot_discord::ActionExecutor::with_proxy(
            "fixture".into(),
            Some(format!("http://127.0.0.1:{port}")),
        )
        .expect("loopback executor");
        let mut service = LobbyBeacons::new(
            100,
            settings,
            db.pool().clone(),
            executor,
            AliasTable::default(),
        );
        let cache = DefaultInMemoryCache::new();
        let live = LiveGuild::new(service.guild());
        let ready = ready_event();
        cache.update(&ready);
        let Event::GuildCreate(mut event) = guild_event(&[201], Permissions::all()) else {
            unreachable!("guild fixture");
        };
        let GuildCreate::Available(guild) = event.as_mut() else {
            unreachable!("available guild");
        };
        guild.afk_channel_id = Some(Id::new(201));
        let mut role = guild.roles[0].clone();
        role.id = Id::new(3);
        role.permissions = Permissions::empty();
        guild.roles.push(role);
        let mut text = guild.channels[0].clone();
        text.id = Id::new(2);
        text.kind = ChannelType::GuildText;
        guild.channels.push(text);
        let observe = |service: &LobbyBeacons, event| {
            cache.update(&event);
            service.observe(&event, &cache, || Some(live.clone()));
        };
        observe(&service, Event::GuildCreate(event));
        assert!(live.publish(snapshot_from_cache(&cache, 100).expect("snapshot")));
        observe(&service, voice_event(20, Some(200)));
        service.tick(&http).await;
        assert!(service.state().cards.is_empty());
        service.clock -= Duration::from_secs(75);
        service.tick(&http).await;
        assert_eq!(service.state().cards[&200].message.message_id, 70);
        let _ = live.set_presence(
            20,
            MemberPresence {
                game: Some("Fixture Game".to_owned()),
                ..MemberPresence::default()
            },
        );
        observe(&service, voice_event(21, Some(200)));
        service.clock -= Duration::from_secs(10);
        service.tick(&http).await;
        let rows = store::load_open(db.pool(), 100)
            .await
            .expect("open receipt");
        assert_eq!((rows[0].message, rows[0].peak), (Some(70), 2));
        let occupancy = edits.try_recv().expect("occupancy edit");
        assert!(occupancy["content"]
            .as_str()
            .expect("occupancy text")
            .contains("Game: Fixture Game"));
        observe(&service, voice_event(20, Some(201)));
        assert!(service.state().cards[&200].card.closed.is_some());
        service.dismiss_member(20);
        service.tick(&http).await;
        let dismissed = edits.try_recv().expect("immediate privacy edit");
        let content = dismissed["content"].as_str().expect("closed text");
        assert!(content.starts_with("**Closed"));
        assert!(!content.contains("Starter") && !content.contains("Fixture Game"));
        sqlx::query("UPDATE lobby_beacons SET status='open', closed_at=NULL")
            .execute(db.pool())
            .await
            .expect("restore an unclosed receipt");
        service.state().cards.clear();
        service
            .restore(OffsetDateTime::now_utc().into())
            .await
            .expect("restore receipt");
        assert!(service.state().cards[&200].card.closed.is_some());
        service.observe(&ready, &cache, || None);
        assert!(!service.state().may_send);
        service.clock -= Duration::from_secs(10);
        service.tick(&http).await;
        assert!(service.state().cards.is_empty());
        assert!(store::load_open(db.pool(), 100)
            .await
            .expect("closed receipt")
            .is_empty());

        // An opt-out made in another process closes the card and deletes its row.
        sqlx::query("UPDATE lobby_beacons SET status='open', closed_at=NULL")
            .execute(db.pool())
            .await
            .expect("open receipt");
        service
            .restore(OffsetDateTime::now_utc().into())
            .await
            .expect("restore receipt");
        let mut card = Beacon::new(200, 20, "Starter".to_owned(), service.now(), 0);
        card.published(card.render());
        service.state().cards.get_mut(&200).expect("card").card = card;
        while edits.try_recv().is_ok() {}
        sqlx::query("INSERT INTO privacy_opt_out_audit VALUES ('100', '21', now())")
            .execute(db.pool())
            .await
            .expect("another member's opt-out");
        service.tick(&http).await;
        assert!(edits.try_recv().is_err());
        assert!(service.state().cards[&200].card.closed.is_none());
        sqlx::query("INSERT INTO privacy_opt_out_audit VALUES ('100', '20', now())")
            .execute(db.pool())
            .await
            .expect("the starter's opt-out");
        service.tick(&http).await;
        let closed = edits.try_recv().expect("card closed on Discord");
        let content = closed["content"].as_str().expect("closed text");
        assert!(content.starts_with("**Closed") && !content.contains("Starter"));
        assert!(service.state().cards.is_empty());
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM lobby_beacons")
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(kept, 0);
        server.abort();
        drop(service);
        db.close().await.expect("clean up fixture");
    }
    #[test]
    fn activation_requires_explicit_p0_and_retention_execute() {
        for (p0, retention) in [
            (None, Some("execute")),
            (Some("0"), Some("execute")),
            (Some("true"), Some("execute")),
            (Some("1"), None),
            (Some("1"), Some("off")),
            (Some("1"), Some("dry-run")),
        ] {
            assert!(!activation_enabled(p0, retention));
        }
        assert!(activation_enabled(Some("1"), Some("execute")));
    }
}

#[cfg(test)]
mod bug_1a8a0a11;

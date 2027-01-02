//! Gateway observations and ordered persistence for voice-seeding credits.

use std::sync::OnceLock;

use super::*;
use tokio::sync::mpsc;
use two_bot_core::{voice_seeding::ChannelState, voice_seeding_store::Credit};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_discord::pipeline::changes_voice_room_evidence;

pub(super) struct Seeding {
    guild: u64,
    origin: (tokio::time::Instant, u64),
    observer: Mutex<Observer>,
    credits: mpsc::Sender<Vec<Credit>>,
    gateway: Arc<OnceLock<GatewaySessionStore>>,
}

#[derive(Default)]
struct Observer {
    connected: bool,
    channels: HashMap<u64, ChannelState>,
}

impl Seeding {
    pub(super) fn start(guild: u64, pool: sqlx::PgPool) -> Self {
        let (credits, claims) = mpsc::channel(16);
        let gateway = Arc::new(OnceLock::new());
        tokio::spawn(Self::persist(guild, pool, Arc::clone(&gateway), claims));
        Self {
            guild,
            origin: (tokio::time::Instant::now(), wall_ms()),
            observer: Mutex::default(),
            credits,
            gateway,
        }
    }

    /// From now on, credits are written only while the record is as `store` left it (#3880).
    pub(super) fn follow(&self, store: GatewaySessionStore) {
        let _ = self.gateway.set(store);
    }

    async fn persist(
        guild: u64,
        pool: sqlx::PgPool,
        gateway: Arc<OnceLock<GatewaySessionStore>>,
        mut claims: mpsc::Receiver<Vec<Credit>>,
    ) {
        while let Some(batch) = claims.recv().await {
            for claim in batch {
                let write = || async {
                    if let Some(store) = gateway.get() {
                        let tx = store.hold_record().await?;
                        claim.persist_in(tx, guild).await
                    } else {
                        claim.persist(&pool, guild).await
                    }
                };
                let deadline = Duration::from_secs(5);
                if !matches!(tokio::time::timeout(deadline, write()).await, Ok(Ok(())))
                    && !matches!(tokio::time::timeout(deadline, write()).await, Ok(Ok(())))
                {
                    warn!("voice seeding credit could not be persisted");
                }
            }
        }
    }

    pub(super) fn observe(
        &self,
        event: Option<&Event>,
        cache: &DefaultInMemoryCache,
        live: impl FnOnce(u64) -> Option<LiveGuild>,
        at: tokio::time::Instant,
    ) {
        if event.is_some_and(|event| !changes_voice_room_evidence(event, self.guild)) {
            return;
        }
        let elapsed = at.saturating_duration_since(self.origin.0).as_millis();
        let now = self
            .origin
            .1
            .saturating_add(u64::try_from(elapsed).unwrap_or(u64::MAX));
        let mut observer = self
            .observer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let claims = observer.observe(self.guild, event, cache, live, now);
        if !claims.is_empty() && self.credits.try_send(claims).is_err() {
            observer.clear();
            warn!("voice seeding credit queue unavailable; discarded unflushed intervals");
        }
    }

    pub(super) fn disconnect(&self) {
        let mut observer = self
            .observer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        observer.connected = false;
        observer.clear();
    }
}

impl Observer {
    fn clear(&mut self) {
        self.channels
            .values_mut()
            .for_each(ChannelState::discard_unflushed);
    }

    fn observe(
        &mut self,
        guild: u64,
        event: Option<&Event>,
        cache: &DefaultInMemoryCache,
        live: impl FnOnce(u64) -> Option<LiveGuild>,
        now: u64,
    ) -> Vec<Credit> {
        match event {
            Some(Event::Ready(_)) => {
                self.clear();
                self.connected = true;
                return Vec::new();
            }
            Some(Event::Resumed) => {
                self.clear();
                self.connected = true;
            }
            Some(Event::GuildDelete(_) | Event::UnavailableGuild(_)) => {
                self.channels.clear();
                return Vec::new();
            }
            Some(Event::ChannelDelete(channel)) => {
                self.channels.remove(&channel.id.get());
            }
            _ => {}
        }
        if !self.connected {
            return Vec::new();
        }
        let Some(mut rooms) = live(guild)
            .and_then(|live| lobby_beacon_evidence::voice_rooms(guild, cache, &live.read_state()))
        else {
            self.clear();
            return Vec::new();
        };
        let entrant = match event {
            Some(Event::VoiceStateUpdate(frame)) => frame
                .channel_id
                .map(|channel| (channel.get(), frame.user_id.get())),
            _ => None,
        };
        for &channel in self.channels.keys() {
            rooms.entry(channel).or_default();
        }
        let mut claims = Vec::new();
        for (channel, sample) in rooms {
            let state = self.channels.entry(channel).or_default();
            if sample.incomplete {
                state.discard_unflushed();
                continue;
            }
            let entrant = entrant
                .filter(|(joined, _)| *joined == channel)
                .map(|(_, member)| member);
            let (solo, spark) = state.observe(now, sample.room, &sample.members, entrant);
            claims.extend(solo.map(|flush| Credit::Solo(channel, flush)));
            claims.extend(spark.map(|candidate| Credit::Spark(channel, candidate)));
            if sample.members.is_empty() {
                self.channels.remove(&channel);
            }
        }
        claims
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::sink::{guild_event, ready_event, voice_event};
    use super::*;
    use serde_json::{json, Value};
    use twilight_model::gateway::payload::incoming::{GuildUpdate, PresenceUpdate};

    #[test]
    fn replay_drops_partial_evidence_and_checkpoints_eligible_sessions() {
        const GUILD: u64 = 100;
        const ROOM: u64 = 200;
        const AFK: u64 = 201;
        const MEMBER: u64 = 20;
        let live = LiveGuild::new(GUILD);
        let cache = DefaultInMemoryCache::new();
        let (credits, mut received) = mpsc::channel(4);
        let origin = tokio::time::Instant::now();
        let seeding = Seeding {
            guild: GUILD,
            origin: (origin, 0),
            observer: Mutex::default(),
            credits,
            gateway: Arc::new(OnceLock::new()),
        };
        let frame = |event: Option<Event>, seconds| {
            if let Some(event) = &event {
                cache.update(event);
                if matches!(event, Event::GuildCreate(_)) {
                    assert!(live.publish(snapshot_from_cache(&cache, GUILD).expect("guild")));
                }
            }
            seeding.observe(
                event.as_ref(),
                &cache,
                |_| Some(live.clone()),
                origin + Duration::from_secs(seconds),
            );
        };
        let joined = || Some(voice_event(MEMBER, Some(ROOM)));
        frame(Some(ready_event()), 0);
        let guild = guild_event(&[AFK], Permissions::VIEW_CHANNEL | Permissions::CONNECT);
        let mut partial: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/voice_guild.json"))
                .expect("guild fixture");
        partial["afk_channel_id"] = json!(AFK.to_string());
        partial["premium_tier"] = json!(0);
        let afk_update: GuildUpdate = serde_json::from_value(partial).expect("guild update");
        frame(Some(guild), 0);
        frame(joined(), 1);
        let Some(Event::VoiceStateUpdate(mut deafened)) = joined() else {
            unreachable!("voice fixture")
        };
        deafened.0.self_deaf = true;
        frame(Some(Event::VoiceStateUpdate(deafened)), 200);
        frame(None, 302);
        assert!(received.try_recv().is_err());
        frame(joined(), 303);
        for (seconds, status) in [(310, "idle"), (400, "dnd"), (500, "invisible")] {
            let presence: PresenceUpdate = serde_json::from_value(json!({
                "guild_id": "100", "user": {"id": "20"}, "status": status,
                "client_status": {}, "activities": []
            }))
            .expect("presence frame");
            frame(Some(Event::PresenceUpdate(Box::new(presence))), seconds);
        }
        frame(None, 602);
        assert!(received.try_recv().is_err());
        frame(None, 603);
        assert_eq!(
            received.try_recv().expect("five-minute flush"),
            [Credit::Solo(ROOM, (MEMBER, 303_000..603_000))]
        );
        frame(Some(Event::GuildUpdate(Box::new(afk_update))), 610);
        frame(Some(voice_event(MEMBER, Some(AFK))), 620);
        frame(None, 950);
        assert!(received.try_recv().is_err());

        frame(joined(), 960);
        frame(Some(Event::Resumed), 1100);
        frame(None, 1260);
        assert!(received.try_recv().is_err());
        frame(Some(ready_event()), 1270);
        frame(None, 1400);
        assert!(received.try_recv().is_err());
        seeding.disconnect();
        frame(joined(), 1600);
        frame(None, 1900);
        assert!(received.try_recv().is_err());
    }
}

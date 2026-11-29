//! Guild-scoped gateway facts used to decide whether a lobby can be advertised.

use super::*;
use two_bot_core::{
    lobby_beacon::{Beacon, Dwell, Timing, BEACON_TTL},
    lobby_beacon_store::BeaconSettings,
    voice_alias::{resolve_game, AliasTable},
};

#[derive(Default)]
pub struct ObservedRoom {
    pub occupants: Vec<u64>,
    pub starter: Option<u64>,
    pub public: bool,
    pub unknown: bool,
}

/// A complete sample of the configured guild's current eligibility.
pub struct BeaconObservation {
    pub rooms: HashMap<u64, ObservedRoom>,
    pub names: HashMap<u64, String>,
    pub locations: HashMap<u64, u64>,
    pub may_send: bool,
}

pub fn observe(
    guild: u64,
    settings: &BeaconSettings,
    cache: &DefaultInMemoryCache,
    live: &LiveGuild,
) -> Option<BeaconObservation> {
    if live.guild_id != guild {
        return None;
    }
    let guild_key = Id::new_checked(guild)?;
    let cached_guild = cache.guild(guild_key)?;
    let users = guild_voice_users(cache, guild_key)?;
    let facts = live.read_state();
    if !facts.ready {
        return None;
    }
    let role = facts
        .bot
        .as_ref()
        .and_then(|bot| bot.roles.iter().find(|r| r.id.get() == settings.role));
    let may_send = role.is_some_and(|role| !role.managed && role.permissions.is_empty())
        && facts
            .channels
            .get(&settings.channel)
            .is_some_and(|channel| channel.kind == ChannelType::GuildText)
        && facts.permissions(guild, settings.channel).is_some_and(|p| {
            p.contains(Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES)
                && (role.is_some_and(|role| role.mentionable)
                    || p.contains(Permissions::MENTION_EVERYONE))
        });
    let mut rooms = HashMap::<u64, ObservedRoom>::new();
    let mut names = HashMap::new();
    let mut locations = HashMap::new();
    for user in users {
        let voice = cache.voice_state(user, guild_key)?;
        let channel = voice.channel_id().get();
        locations.insert(user.get(), channel);
        let room = rooms.entry(channel).or_default();
        match cache.user(user) {
            Some(user) if user.bot => continue,
            None => {
                room.unknown = true;
                continue;
            }
            _ => {}
        }
        room.occupants.push(user.get());
        if !voice.deaf()
            && !voice.self_deaf()
            && cache
                .member(guild_key, user)
                .is_some_and(|member| !member.pending())
        {
            room.starter = Some(user.get());
            names.insert(user.get(), display_name(cache, guild, user.get()));
        }
    }
    for (&channel, room) in &mut rooms {
        room.public = Some(channel) != cached_guild.afk_channel_id().map(Id::get)
            && !facts.creator_channels.contains(&channel)
            && !settings.excluded.contains(&channel)
            && facts
                .channels
                .get(&channel)
                .is_some_and(|ch| public_voice(guild, facts.bot.as_ref(), ch));
    }
    Some(BeaconObservation {
        rooms,
        names,
        locations,
        may_send,
    })
}

pub fn visible_game(live: &LiveGuild, member: u64, aliases: &AliasTable) -> Option<String> {
    let facts = live.read_state();
    let game = facts.presences.get(&member)?.game.as_deref()?;
    Some(resolve_game(game, aliases).to_owned())
}

fn public_voice(guild: u64, bot: Option<&BotAccess>, channel: &Channel) -> bool {
    let Some(bot) = bot else { return false };
    let Some(overwrites) = channel.permission_overwrites.as_deref() else {
        return false;
    };
    let access = Permissions::VIEW_CHANNEL | Permissions::CONNECT;
    channel.kind == ChannelType::GuildVoice
        && !overwrites
            .iter()
            .any(|overwrite| overwrite.deny.intersects(access))
        && effective_permissions(
            guild,
            bot.guild_owner_id,
            guild,
            &[],
            &bot.roles,
            overwrites,
        )
        .is_some_and(|p| p.contains(access))
}

#[derive(Default)]
pub struct BeaconState {
    pub locations: HashMap<u64, u64>,
    pub quiet: HashMap<u64, u64>,
    pub rooms: HashMap<u64, ObservedRoom>,
    pub names: HashMap<u64, String>,
    pub dwell: HashMap<u64, Option<Dwell>>,
    pub cards: HashMap<u64, OpenCard>,
    pub live: Option<LiveGuild>,
    pub may_send: bool,
}

pub struct OpenCard {
    pub id: u64,
    pub message: MessageRef,
    pub card: Beacon,
    pub reconcile_after: Duration,
}

impl BeaconState {
    pub fn game(&self, member: u64, aliases: &AliasTable) -> Option<String> {
        visible_game(self.live.as_ref()?, member, aliases)
    }

    pub fn refresh(&mut self, aliases: &AliasTable, now: Duration) {
        let connected = self.live.is_some();
        self.dwell
            .retain(|channel, _| self.rooms.contains_key(channel));
        for (&channel, room) in &self.rooms {
            let starter = room.starter.filter(|member| {
                self.may_send
                    && room.public
                    && !room.unknown
                    && room.occupants.len() == 1
                    && !self.quiet.contains_key(member)
            });
            Dwell::observe(self.dwell.entry(channel).or_default(), starter, now);
        }
        for (&channel, open) in &mut self.cards {
            if now.saturating_sub(open.card.started) >= BEACON_TTL {
                open.card.close(now);
            }
            if !connected {
                continue;
            }
            let Some(room) = self.rooms.get(&channel).filter(|room| room.public) else {
                open.card.close(now);
                continue;
            };
            let game = self
                .live
                .as_ref()
                .filter(|_| room.occupants.contains(&open.card.starter))
                .and_then(|live| visible_game(live, open.card.starter, aliases));
            if !room.unknown || !room.occupants.is_empty() {
                open.card.observe(&room.occupants, game, now);
            }
        }
    }

    pub fn candidate(&self, now: Duration, timing: Timing) -> Option<(u64, u64, Dwell)> {
        self.dwell.iter().find_map(|(&channel, dwell)| {
            let dwell = (*dwell)?;
            let starter = dwell.due(now, timing)?;
            (!self.cards.contains_key(&channel)
                && !self
                    .cards
                    .values()
                    .any(|entry| entry.card.starter == starter))
            .then_some((channel, starter, dwell))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::sink::{guild_event, ready_event, voice_event};
    use super::*;
    use twilight_model::gateway::payload::incoming::GuildCreate;

    #[test]
    fn sample_requires_ready_public_voice_and_safe_mention_destination() {
        let guild = 100;
        let room = 200;
        let starter = 20;
        let mut settings = BeaconSettings {
            channel: 2,
            role: 3,
            timing: Timing::default(),
            excluded: HashSet::new(),
        };
        let cache = DefaultInMemoryCache::new();
        let live = LiveGuild::new(guild);
        assert!(observe(guild, &settings, &cache, &live).is_none());
        assert!(observe(101, &settings, &cache, &live).is_none());
        cache.update(&ready_event());
        let Event::GuildCreate(mut event) = guild_event(
            &[201],
            Permissions::VIEW_CHANNEL | Permissions::CONNECT | Permissions::SEND_MESSAGES,
        ) else {
            unreachable!("guild fixture");
        };
        let GuildCreate::Available(snapshot) = event.as_mut() else {
            unreachable!("available guild fixture");
        };
        let mut role = snapshot.roles[0].clone();
        role.id = Id::new(3);
        role.mentionable = true;
        role.permissions = Permissions::empty();
        snapshot.roles.push(role);
        let mut text = snapshot.channels[0].clone();
        text.id = Id::new(2);
        text.kind = ChannelType::GuildText;
        snapshot.channels.push(text);
        cache.update(&Event::GuildCreate(event));
        cache.update(&voice_event(starter, Some(room)));
        assert!(observe(guild, &settings, &cache, &live).is_none());
        assert!(live.publish(snapshot_from_cache(&cache, guild).expect("snapshot")));

        let observed = observe(guild, &settings, &cache, &live).expect("ready cache");
        assert!(observed.may_send);
        assert!(observed.rooms[&room].public);
        assert!(!observed.rooms[&room].unknown);
        assert_eq!(observed.rooms[&room].occupants, [starter]);
        assert_eq!(observed.rooms[&room].starter, Some(starter));
        assert_eq!(observed.locations[&starter], room);
        assert!(!observed.names[&starter].is_empty());
        let Event::VoiceStateUpdate(mut bot_join) = voice_event(999, Some(room)) else {
            unreachable!("bot voice fixture");
        };
        bot_join.0.member.as_mut().expect("bot member").user.bot = true;
        cache.update(&Event::VoiceStateUpdate(bot_join));
        let observed = observe(guild, &settings, &cache, &live).expect("ready cache");
        assert_eq!(observed.rooms[&room].occupants, [starter]);

        settings.excluded.insert(room);
        assert!(
            !observe(guild, &settings, &cache, &live)
                .expect("sample")
                .rooms[&room]
                .public
        );
        settings.excluded.clear();
        live.protect_creators([room]);
        assert!(
            !observe(guild, &settings, &cache, &live)
                .expect("sample")
                .rooms[&room]
                .public
        );
        live.write_state()
            .bot
            .as_mut()
            .expect("bot")
            .roles
            .iter_mut()
            .find(|role| role.id.get() == 3)
            .expect("opt-in role")
            .mentionable = false;
        assert!(
            !observe(guild, &settings, &cache, &live)
                .expect("sample")
                .may_send
        );
        live.disconnect();
        assert!(observe(guild, &settings, &cache, &live).is_none());
    }

    #[test]
    fn display_only_current_game_with_guild_alias() {
        let aliases = AliasTable::from_entries([("Minecraft Java", "Minecraft")]).expect("alias");
        let live = LiveGuild::new(100);
        assert_eq!(visible_game(&live, 20, &aliases), None);
        live.set_presence(
            20,
            MemberPresence {
                game: Some("Minecraft Java".to_owned()),
                ..MemberPresence::default()
            },
        );
        assert_eq!(
            visible_game(&live, 20, &aliases).as_deref(),
            Some("Minecraft")
        );
        live.set_presence(20, MemberPresence::default());
        assert_eq!(visible_game(&live, 20, &aliases), None);
    }

    #[test]
    fn dwell_tracks_gateway_eligibility_and_game_uses_visible_presence() {
        let time = Duration::from_secs;
        let aliases = AliasTable::from_entries([("Minecraft Java", "Minecraft")]).expect("alias");
        let live = LiveGuild::new(1);
        let mut state = BeaconState {
            may_send: true,
            live: Some(live.clone()),
            ..BeaconState::default()
        };
        let room = |occupants, starter, public| ObservedRoom {
            occupants,
            starter,
            public,
            ..ObservedRoom::default()
        };
        let due =
            |state: &BeaconState, now| state.candidate(time(now), Timing::default()).is_some();
        for (index, interrupted) in [
            room(vec![3, 4], Some(3), true),
            room(vec![3], None, true),
            room(vec![3], Some(3), false),
        ]
        .into_iter()
        .enumerate()
        {
            let start = index as u64 * 200;
            state.rooms.insert(2, room(vec![3], Some(3), true));
            state.refresh(&aliases, time(start));
            assert!(!due(&state, start + 74));
            assert!(due(&state, start + 75));
            state.rooms.insert(2, interrupted);
            state.refresh(&aliases, time(start + 76));
            assert!(!due(&state, start + 199));
        }
        state.rooms.insert(2, room(vec![3], Some(3), true));
        state.refresh(&aliases, time(600));
        state.cards.insert(
            2,
            OpenCard {
                id: 4,
                message: MessageRef {
                    channel_id: 5,
                    message_id: 6,
                },
                card: Beacon::new(2, 3, "Starter".into(), time(675), 1),
                reconcile_after: time(705),
            },
        );
        assert!(!due(&state, 675));
        state.refresh(&aliases, time(675));
        assert!(state.cards[&2].card.closed.is_none());
        state.rooms.clear();
        state.refresh(&aliases, time(676));
        assert!(!state.dwell.contains_key(&2));
        assert!(state.cards[&2].card.closed.is_some());
        live.set_presence(
            3,
            MemberPresence {
                game: Some("Minecraft Java".into()),
                ..MemberPresence::default()
            },
        );
        assert_eq!(state.game(3, &aliases).as_deref(), Some("Minecraft"));
        live.set_presence(3, MemberPresence::default());
        assert_eq!(state.game(3, &aliases), None);
    }
}

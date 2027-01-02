//! Guild-scoped gateway facts used to decide whether a lobby can be advertised.

use super::*;
use two_bot_core::{
    lobby_beacon::{Beacon, Dwell, Timing, BEACON_TTL},
    lobby_beacon_store::BeaconSettings,
    voice_alias::{resolve_game, AliasTable},
    voice_config::ChannelKind,
    voice_seeding::{Member, Room},
};

#[derive(Default)]
pub struct ObservedRoom {
    pub occupants: Vec<u64>,
    pub starter: Option<u64>,
    pub public: bool,
    pub unknown: bool,
    pub user_limit: Option<usize>,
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
    let facts = live.read_state();
    let samples = voice_rooms(guild, cache, &facts)?;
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
    for (channel, sample) in samples {
        let public = sample.room.kind == Some(ChannelKind::Voice)
            && sample.room.is_open()
            && !settings.excluded.contains(&channel);
        let mut room = ObservedRoom {
            public,
            unknown: sample.incomplete,
            user_limit: sample
                .room
                .user_limit
                .filter(|&limit| limit > 0)
                .and_then(|limit| usize::try_from(limit).ok()),
            ..ObservedRoom::default()
        };
        for member in sample.members {
            locations.insert(member.id, channel);
            if !member.is_bot {
                room.occupants.push(member.id);
            }
            if public && sample.room.eligible(member) {
                room.starter = Some(member.id);
                names.insert(member.id, display_name(cache, guild, member.id));
            }
        }
        rooms.insert(channel, room);
    }
    Some(BeaconObservation {
        rooms,
        names,
        locations,
        may_send,
    })
}

#[derive(Default)]
pub(super) struct VoiceRoomSample {
    pub(super) room: Room,
    pub(super) members: Vec<Member>,
    pub(super) incomplete: bool,
}

pub(super) fn voice_rooms(
    guild: u64,
    cache: &DefaultInMemoryCache,
    facts: &LiveState,
) -> Option<HashMap<u64, VoiceRoomSample>> {
    let key = Id::new_checked(guild)?;
    let afk = cache.guild(key)?.afk_channel_id().map(Id::get);
    if !facts.ready {
        return None;
    }
    let mut rooms = HashMap::<u64, VoiceRoomSample>::new();
    for user in guild_voice_users(cache, key)? {
        let voice = cache.voice_state(user, key)?;
        let channel = voice.channel_id().get();
        let Some(channel_data) = facts.channels.get(&channel) else {
            continue;
        };
        let sample = rooms.entry(channel).or_insert_with(|| VoiceRoomSample {
            room: Room {
                kind: match channel_data.kind {
                    ChannelType::GuildVoice => Some(ChannelKind::Voice),
                    ChannelType::GuildStageVoice => Some(ChannelKind::Stage),
                    _ => None,
                },
                is_afk: afk == Some(channel),
                is_creator: facts.creator_channels.contains(&channel),
                user_limit: channel_data.user_limit.map(u64::from),
                entry_denied: !open_to_members(guild, facts.bot.as_ref(), channel_data),
                ..Room::default()
            },
            ..VoiceRoomSample::default()
        });
        if let Some(user_data) = cache.user(user) {
            sample.members.push(Member {
                id: user.get(),
                is_bot: user_data.bot,
                pending: cache
                    .member(key, user)
                    .is_none_or(|member| member.pending()),
                suppress: voice.suppress(),
                self_deaf: voice.self_deaf(),
                deaf: voice.deaf(),
            });
        } else {
            sample.incomplete = true;
        }
    }
    Some(rooms)
}

pub fn visible_game(live: &LiveGuild, member: u64, aliases: &AliasTable) -> Option<String> {
    let facts = live.read_state();
    let game = facts.presences.get(&member)?.game.as_deref()?;
    Some(resolve_game(game, aliases).to_owned())
}

fn open_to_members(guild: u64, bot: Option<&BotAccess>, channel: &Channel) -> bool {
    let Some(bot) = bot else { return false };
    let Some(overwrites) = channel.permission_overwrites.as_deref() else {
        return false;
    };
    let access = Permissions::VIEW_CHANNEL | Permissions::CONNECT;
    matches!(
        channel.kind,
        ChannelType::GuildVoice | ChannelType::GuildStageVoice
    ) && !overwrites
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

fn guests_without_starter<'a>(room: &'a ObservedRoom, card: &Beacon) -> Option<&'a [u64]> {
    (!room.unknown && !room.occupants.is_empty() && !room.occupants.contains(&card.starter))
        .then_some(room.occupants.as_slice())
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
    /// Members whose role press is still being handled.
    pub role_presses: HashSet<u64>,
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
            open.card.capacity = room.user_limit;
            if !room.unknown || !room.occupants.is_empty() {
                open.card.observe(&room.occupants, game, now);
            }
            if guests_without_starter(room, &open.card)
                .is_some_and(|guests| guests.iter().all(|guest| self.quiet.contains_key(guest)))
            {
                open.card.close(now);
            }
        }
    }

    /// Members left under an open card after its starter has left.
    pub fn lone_guests(&self) -> Vec<u64> {
        let open = self
            .cards
            .iter()
            .filter(|(_, open)| open.card.closed.is_none());
        open.filter_map(|(channel, open)| {
            guests_without_starter(self.rooms.get(channel)?, &open.card)
        })
        .flatten()
        .copied()
        .filter(|guest| !self.quiet.contains_key(guest))
        .collect()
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
    fn card_stops_offering_the_seat_while_the_room_is_full_or_withdrawn() {
        let time = Duration::from_secs;
        let aliases = AliasTable::default();
        let mut state = BeaconState {
            may_send: true,
            live: Some(LiveGuild::new(1)),
            ..BeaconState::default()
        };
        state.cards.insert(
            2,
            OpenCard {
                id: 4,
                message: MessageRef {
                    channel_id: 5,
                    message_id: 6,
                },
                card: Beacon::new(2, 3, "Starter".into(), time(0), 1),
                reconcile_after: time(30),
            },
        );
        let mut status = |occupants: Vec<u64>, at| {
            state.rooms.insert(
                2,
                ObservedRoom {
                    occupants,
                    starter: None,
                    public: true,
                    unknown: false,
                    user_limit: Some(3),
                },
            );
            state.refresh(&aliases, time(at));
            let card = state.cards[&2].card.render();
            card.lines().next().unwrap_or_default().to_owned()
        };
        assert_eq!(
            status(vec![3], 1),
            "**Open Lobby · Waiting for +1 · 1 in voice**"
        );
        assert_eq!(status(vec![3, 4], 2), "**Open Lobby · 2 in voice**");
        assert_eq!(status(vec![3, 4, 5], 3), "**Full · 3 in voice**");
        assert_eq!(status(vec![3, 4], 4), "**Open Lobby · 2 in voice**");
        let open = state.cards.get_mut(&2).expect("open card");
        open.card.close_for_privacy(time(5));
        let withdrawn = state.cards[&2].card.render();
        assert!(withdrawn.starts_with("**Closed** · <#2>"));
        assert!(!withdrawn.contains("Open") && !withdrawn.contains("Starter"));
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

    #[test]
    fn guests_without_starter_closes_only_when_every_remaining_guest_is_quiet() {
        let time = Duration::from_secs;
        let aliases = AliasTable::default();
        let make_state = |occupants: Vec<u64>, unknown: bool, quiet: &[u64]| {
            let mut state = BeaconState {
                may_send: true,
                live: Some(LiveGuild::new(1)),
                ..BeaconState::default()
            };
            state.cards.insert(
                2,
                OpenCard {
                    id: 4,
                    message: MessageRef {
                        channel_id: 5,
                        message_id: 6,
                    },
                    card: Beacon::new(2, 3, "Starter".into(), time(0), 1),
                    reconcile_after: time(30),
                },
            );
            state.rooms.insert(
                2,
                ObservedRoom {
                    occupants,
                    starter: None,
                    public: true,
                    unknown,
                    user_limit: None,
                },
            );
            for &member in quiet {
                state.quiet.insert(member, 2);
            }
            state
        };

        // Starter alone or with a quiet guest is ignored even if marked quiet directly.
        let mut starter_only = make_state(vec![3], false, &[3]);
        assert!(starter_only.lone_guests().is_empty());
        starter_only.refresh(&aliases, time(1));
        assert!(starter_only.cards[&2].card.closed.is_none());

        let mut starter_and_quiet_guest = make_state(vec![3, 4], false, &[3, 4]);
        assert!(starter_and_quiet_guest.lone_guests().is_empty());
        starter_and_quiet_guest.refresh(&aliases, time(1));
        assert!(starter_and_quiet_guest.cards[&2].card.closed.is_none());

        // Incomplete room observation leaves the card open and skips lookup.
        let mut unknown_one = make_state(vec![4], true, &[4]);
        assert!(unknown_one.lone_guests().is_empty());
        unknown_one.refresh(&aliases, time(1));
        assert!(unknown_one.cards[&2].card.closed.is_none());

        let mut unknown_two = make_state(vec![4, 5], true, &[4, 5]);
        assert!(unknown_two.lone_guests().is_empty());
        unknown_two.refresh(&aliases, time(1));
        assert!(unknown_two.cards[&2].card.closed.is_none());

        // Multiple remaining guests without the starter close only when all are quiet.
        let mut mixed = make_state(vec![4, 5], false, &[4]);
        assert_eq!(mixed.lone_guests(), [5]);
        mixed.refresh(&aliases, time(1));
        assert!(mixed.cards[&2].card.closed.is_none());

        let mut none_quiet = make_state(vec![4, 5], false, &[]);
        assert_eq!(none_quiet.lone_guests(), [4, 5]);
        none_quiet.refresh(&aliases, time(1));
        assert!(none_quiet.cards[&2].card.closed.is_none());

        let mut all_quiet = make_state(vec![4, 5], false, &[4, 5]);
        assert!(all_quiet.lone_guests().is_empty());
        all_quiet.refresh(&aliases, time(1));
        assert!(all_quiet.cards[&2].card.closed.is_some());
    }
}

//! V3 `/name` runtime: the panel, the custom-name modal and the restore
//! button, written from `docs/voice-rooms.md` §V3.
//!
//! `/name` replies (ephemeral) with a panel carrying two buttons. **Custom
//! name** opens a modal; submitting it sets a per-room override, with template
//! tokens allowed. **Restore template** clears the override and returns the
//! room to its template name. Every id is the request-bound `two:voice:`
//! component id from [`two_bot_core::voice_custom_id`], parsed back as
//! untrusted input.
//!
//! The decisions are pure and live in [`two_bot_core::voice_room_name`]; this
//! module gathers the facts (the room's naming context from the live guild
//! snapshot, the guild's "unique names" setting and named lists from the saved
//! configuration), asks the guild worker to apply the decision, and builds the
//! Discord responses. The worker owns every state change, so authorization is
//! checked against the room's current owner on every click, and a stale
//! button from a previous owner or for a deleted room is answered, never
//! applied.
//!
//! Presence data (games, streams) and privacy are not tracked by this runtime
//! yet, so tokens built from them render in their "nothing to show" state.
//! `##` numbers a room by its position among its creator's tracked rooms until
//! room numbers are persisted.

use super::*;
use twilight_model::{
    application::interaction::modal::ModalInteractionComponent,
    channel::message::component::{Label, TextInput, TextInputStyle},
};
use two_bot_core::{
    voice_alias::{resolve_game, AliasTable},
    voice_conditions::ConditionFacts,
    voice_custom_id::{name_custom_custom_id, name_modal_custom_id, name_restore_custom_id},
    voice_name_filter::{
        filter_channel_name, filter_voice_status, NameFilterContext, MAX_VOICE_STATUS_CHARS,
    },
    voice_naming::{local_hour, minutes_tier, GameOptions, RoomContext},
    voice_presence::{apply_room_presence, OccupantPresence},
    voice_room_name::{
        decide_custom_name, decide_template_name, is_literal_name, NameChecks, RenderFacts,
        MAX_CUSTOM_NAME_CHARS, NAME_INPUT_ID,
    },
};

/// One `/name` step. The same value is the parsed interaction and the
/// worker request, so a click is never reinterpreted between the two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NameInteraction {
    /// `/name`: show the panel for the room the invoker is in.
    Panel,
    /// The panel's Custom name button: open the modal for this room.
    OpenModal { room_id: Snowflake },
    /// The panel's Restore template button.
    Restore { room_id: Snowflake },
    /// The modal submit. `text` is empty when the input is missing.
    Submit { room_id: Snowflake, text: String },
}

/// Parse a `/name` panel click or modal submit. `None` for anything else, so
/// other components stay with their owners.
pub(super) fn name_component_action(interaction: &Interaction) -> Option<NameInteraction> {
    interaction_guild(interaction)?;
    match interaction.data.as_ref()? {
        InteractionData::MessageComponent(data)
            if interaction.kind == InteractionType::MessageComponent =>
        {
            match parse_voice_custom_id(&data.custom_id)? {
                VoiceAction::NameCustom { room_id } => Some(NameInteraction::OpenModal { room_id }),
                VoiceAction::NameRestore { room_id } => Some(NameInteraction::Restore { room_id }),
                _ => None,
            }
        }
        InteractionData::ModalSubmit(data) if interaction.kind == InteractionType::ModalSubmit => {
            match parse_voice_custom_id(&data.custom_id)? {
                VoiceAction::NameModal { room_id } => Some(NameInteraction::Submit {
                    room_id,
                    text: find_text_input(&data.components).unwrap_or_default(),
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The submitted value of the name input, wherever the modal nests it.
fn find_text_input(components: &[ModalInteractionComponent]) -> Option<String> {
    components.iter().find_map(|component| match component {
        ModalInteractionComponent::TextInput(input) if input.custom_id == NAME_INPUT_ID => {
            Some(input.value.clone())
        }
        ModalInteractionComponent::Label(label) => {
            find_text_input(std::slice::from_ref(&*label.component))
        }
        ModalInteractionComponent::ActionRow(row) => find_text_input(&row.components),
        _ => None,
    })
}

/// Display names the worker renders `@@owner@@` from. The gateway sink fills
/// it from the cache (the invoker plus everyone in voice); a member missing
/// here renders as "member", never as an ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameDirectory {
    names: HashMap<Snowflake, String>,
}

impl NameDirectory {
    pub fn insert(&mut self, member: Snowflake, display: String) {
        self.names.insert(member, display);
    }

    fn get(&self, member: Snowflake) -> &str {
        self.names.get(&member).map_or("member", String::as_str)
    }

    pub(super) fn knows(&self, member: Snowflake) -> bool {
        self.names.contains_key(&member)
    }

    fn display_for(&self, member: Snowflake) -> Option<String> {
        self.names.get(&member).cloned()
    }

    fn retain(&mut self, mut keep: impl FnMut(Snowflake) -> bool) {
        self.names.retain(|member, _| keep(*member));
    }

    fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut entries: Vec<_> = self.names.iter().collect();
        entries.sort_unstable();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        entries.hash(&mut hasher);
        hasher.finish()
    }
}

/// Display names for one `/name` interaction, from the gateway cache. Any
/// other interaction gets an empty directory, so the walk over everyone in
/// voice runs only for `/name`.
pub(super) fn name_directory_from_cache(
    cache: &DefaultInMemoryCache,
    interaction: &Interaction,
) -> NameDirectory {
    let mut directory = NameDirectory::default();
    let is_name = name_component_action(interaction).is_some()
        || matches!(parse_voice_command(interaction), Some(VoiceCommand::Name));
    let Some(guild_id) = interaction_guild(interaction).filter(|_| is_name) else {
        return directory;
    };
    if let Some(users) = cache.guild_voice_states(Id::new(guild_id)) {
        for user in users.iter() {
            directory.insert(user.get(), display_name(cache, guild_id, user.get()));
        }
    }
    if let Some(member) = invoker_member_id(interaction) {
        directory.insert(member, display_name(cache, guild_id, member));
    }
    directory
}

/// The invoker's display name from the interaction itself: nickname, then
/// global name, then username. Covers a runtime without a cache.
fn invoker_display(interaction: &Interaction) -> Option<(Snowflake, String)> {
    let member = interaction.member.as_ref();
    let user = member
        .and_then(|member| member.user.as_ref())
        .or(interaction.user.as_ref())?;
    let display = member
        .and_then(|member| member.nick.clone())
        .filter(|nick| !nick.is_empty())
        .or_else(|| user.global_name.clone().filter(|name| !name.is_empty()))
        .unwrap_or_else(|| user.name.clone());
    Some((user.id.get(), display))
}

/// The guild settings `/name` reads: the "unique names" toggle, the named
/// random lists and the "no game" label.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct NameSettings {
    pub unique_names: bool,
    pub no_game_label: String,
    pub lists: HashMap<String, Vec<String>>,
    /// `/alias` pairs (activity key → shown title) for `@@game_name@@`.
    pub aliases: Vec<(String, String)>,
    pub force_single_game: bool,
    pub count_members_without_activity: bool,
    /// The guild's `settings.time_zone` for the time tokens.
    pub time_zone: String,
    /// Voice status templates by creator channel (V5 voice status).
    pub status_templates: HashMap<Snowflake, String>,
}

impl NameSettings {
    pub(super) fn from_config(config: &VoiceConfiguration) -> Self {
        Self {
            unique_names: config.settings.unique_names,
            no_game_label: config.settings.no_game_label.clone(),
            lists: config
                .lists
                .iter()
                .map(|list| (list.name.clone(), list.choices.clone()))
                .collect(),
            aliases: config
                .aliases
                .iter()
                .map(|alias| (alias.game.clone(), alias.alias.clone()))
                .collect(),
            force_single_game: config.settings.force_single_game,
            count_members_without_activity: config.settings.count_members_without_activity,
            time_zone: config.settings.time_zone.clone(),
            status_templates: config
                .creators
                .iter()
                .filter_map(|creator| {
                    let template = creator.status_template.as_deref()?.trim();
                    let channel = creator.channel_id.parse::<Snowflake>().ok()?;
                    (!template.is_empty()).then(|| (channel, template.to_owned()))
                })
                .collect(),
        }
    }
}

/// One `/name` step handed to the guild worker.
pub(super) struct NameCommand {
    pub actor_id: Snowflake,
    pub is_admin: bool,
    pub request: NameInteraction,
    pub settings: NameSettings,
    pub directory: NameDirectory,
    pub policy: Arc<AutomodPolicy>,
}

/// What the worker decided; the handler turns it into the Discord response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NameReply {
    /// An ephemeral refusal. Nothing changed.
    Refused(String),
    /// Show the panel for this room.
    Panel { room_id: Snowflake, text: String },
    /// Open the modal for this room, pre-filled with the current override.
    Modal {
        room_id: Snowflake,
        prefill: Option<String>,
    },
    /// The change is applied; the text says what happens next.
    Applied(String),
}

const PAUSED: &str = "Voice rooms are paused: Discord refused the bot credential. \
                      Fix the token, then restart the bot.";
const NOT_WARM: &str = "The voice worker isn't warmed up yet — try again in a moment.";
const NOT_IN_ROOM: &str = "You need to be in a temporary voice room to use /name.";
const NOT_A_ROOM: &str = "That voice channel isn't a temporary room I manage.";
const ROOM_GONE: &str = "That room no longer exists. Run /name again in a current room.";
const NOT_OWNER: &str = "Only the room's owner (or a server admin) can rename it.";
const CHANNEL_UNSEEN: &str = "I can't see that channel right now. Try again in a moment.";
const RENAME_NOTE: &str =
    "Discord limits renames to about two every ten minutes, so it may take a moment to show.";

const NAME_SETTINGS_RELOAD_MS: u64 = 300_000;
/// Longest wait for an unknown owner or original creator name before the
/// template renders with the "member" fallback.
pub(super) const NAME_WAIT_MS: u64 = 60_000;
const NAME_SETTINGS_RETRY_MS: u64 = 60_000;
/// How many of the guild's latest first names a new room avoids.
pub(super) const RECENT_NAME_MEMORY: usize = 3;
/// Seeds tried for a fresh first name before keeping the drawn one.
const FRESH_SEED_TRIES: u64 = 8;

/// Least time between two voice status writes for one room.
pub(super) const STATUS_MIN_INTERVAL_MS: u64 = 10_000;

/// Render a creator's voice status template against the room's facts. Unlike a
/// name, an empty render clears the status; text the name filter blocks (links,
/// configured words) clears it too, and Discord's 500-character cap applies.
fn render_voice_status(template: &str, facts: &NameFacts, policy: &AutomodPolicy) -> String {
    let rendered = two_bot_core::voice_template::resolve_text(
        template,
        &facts.context,
        &facts.conditions,
        MAX_VOICE_STATUS_CHARS,
    );
    if rendered.is_empty() {
        return rendered;
    }
    filter_voice_status(&rendered, policy, &facts.filter).unwrap_or_default()
}

/// The facts an automatic template name was rendered from: the room is
/// re-rendered only when one of them changes, so an idle room costs nothing
/// and Discord's rename budget is spent on real changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NameSignature {
    owner_name: String,
    original_creator_name: String,
    member_count: u32,
    owner_present: bool,
    user_limit: u32,
    room_number: u32,
    members: Vec<String>,
    /// Presence-derived inputs: a game or stream change re-renders.
    game_name: String,
    members_playing: u32,
    live_count: u32,
    stream_title: String,
    parties: usize,
    presence_conditions: (bool, bool, bool, u32, u32),
    /// Time-aware inputs: room and game tiers plus the local hour, so a
    /// name re-renders on a tier or hour change and not every minute.
    time: (u32, u32, u32),
}

impl NameSignature {
    fn of(facts: &NameFacts) -> Self {
        Self {
            owner_name: facts.context.owner_name.clone(),
            original_creator_name: facts.context.original_creator_name.clone(),
            member_count: facts.context.member_count,
            owner_present: facts.context.owner_present,
            user_limit: facts.context.user_limit,
            room_number: facts.context.room_number,
            members: facts.conditions.member_ids.clone(),
            game_name: facts.context.game_name.clone(),
            members_playing: facts.context.members_playing,
            live_count: facts.context.live_count,
            stream_title: facts.context.stream_title.clone(),
            parties: facts.context.parties.len(),
            presence_conditions: (
                facts.conditions.owner_playing,
                facts.conditions.owner_live_discord,
                facts.conditions.owner_live_external,
                facts.conditions.live_discord_count,
                facts.conditions.live_external_count,
            ),
            time: (
                minutes_tier(facts.context.room_minutes),
                minutes_tier(facts.context.game_minutes),
                local_hour(&facts.context),
            ),
        }
    }
}

/// Everything one name decision needs from the live guild.
struct NameFacts {
    context: RoomContext,
    conditions: ConditionFacts,
    fallback: String,
    filter: NameFilterContext,
    other_names: Vec<String>,
    /// Occupants playing one of the selected (alias-resolved) games.
    game_players: u32,
}

impl<S: RoomPersistence, H: RoomWrites> GuildRoomWorker<S, H> {
    /// Apply one `/name` step. Authorization is the room's current owner or
    /// an admin, checked here on every step: the panel and its buttons carry
    /// only the room id, so a stale click from a previous owner is refused.
    pub(super) fn apply_name(&mut self, command: NameCommand, now_ms: u64) -> NameReply {
        if self.halted {
            return NameReply::Refused(PAUSED.to_owned());
        }
        let room_id = {
            let live = self.live.read_state();
            if !live.ready {
                return NameReply::Refused(NOT_WARM.to_owned());
            }
            match &command.request {
                NameInteraction::Panel => {
                    match live
                        .members
                        .get(&command.actor_id)
                        .and_then(|member| member.channel_id)
                    {
                        Some(channel) => channel,
                        None => return NameReply::Refused(NOT_IN_ROOM.to_owned()),
                    }
                }
                NameInteraction::OpenModal { room_id }
                | NameInteraction::Restore { room_id }
                | NameInteraction::Submit { room_id, .. } => *room_id,
            }
        };
        let Some(room) = self.rooms.get(&room_id).cloned() else {
            let text = match command.request {
                NameInteraction::Panel => NOT_A_ROOM,
                _ => ROOM_GONE,
            };
            return NameReply::Refused(text.to_owned());
        };
        if room.owner_id != command.actor_id && !command.is_admin {
            return NameReply::Refused(NOT_OWNER.to_owned());
        }
        match &command.request {
            NameInteraction::Panel => NameReply::Panel {
                room_id,
                text: self.panel_text(room_id),
            },
            NameInteraction::OpenModal { .. } => NameReply::Modal {
                room_id,
                prefill: self.custom_names.get(&room_id).cloned(),
            },
            NameInteraction::Submit { text, .. } => {
                // The submit renders from the interaction's fresh directory
                // while the background re-render reads the worker's copy: copy
                // the fresh owner and original-creator names over so the next
                // fact change keeps the name just promised, instead of
                // re-rendering with a stale nickname.
                for member in [room.owner_id, room.original_creator_id] {
                    if let Some(display) = command.directory.display_for(member) {
                        self.name_directory.insert(member, display);
                    }
                }
                let facts = self.name_facts(&room, &command);
                let checks = NameChecks {
                    policy: &command.policy,
                    filter: &facts.filter,
                    unique_names: command.settings.unique_names,
                    other_voice_names: &facts.other_names,
                };
                let render = RenderFacts {
                    context: &facts.context,
                    conditions: &facts.conditions,
                    fallback_name: &facts.fallback,
                };
                match decide_custom_name(text, &render, &checks) {
                    Ok(custom) => {
                        self.commit_name(room_id, Some(custom.stored), &custom.channel_name, now_ms)
                    }
                    Err(refusal) => NameReply::Refused(refusal.to_string()),
                }
            }
            NameInteraction::Restore { .. } => {
                // Same fresh-directory sync as a submit: the restore reply
                // promises a render from the interaction's facts.
                for member in [room.owner_id, room.original_creator_id] {
                    if let Some(display) = command.directory.display_for(member) {
                        self.name_directory.insert(member, display);
                    }
                }
                let facts = self.name_facts(&room, &command);
                let checks = NameChecks {
                    policy: &command.policy,
                    filter: &facts.filter,
                    unique_names: false,
                    other_voice_names: &facts.other_names,
                };
                let render = RenderFacts {
                    context: &facts.context,
                    conditions: &facts.conditions,
                    fallback_name: &facts.fallback,
                };
                let template = self
                    .creators
                    .get(&room.creator_channel_id)
                    .map_or("", |creator| creator.name_template.as_str());
                match decide_template_name(template, &render, &checks) {
                    Ok(name) => self.commit_name(room_id, None, &name, now_ms),
                    Err(refusal) => NameReply::Refused(refusal.to_string()),
                }
            }
        }
    }

    /// The new room's seed and first template name, so the room is created
    /// with its template name and needs no rename. The seed is picked so the
    /// name repeats neither a live voice channel nor the guild's last
    /// [`RECENT_NAME_MEMORY`] first names. The name is rendered as the room
    /// will first see it: the joiner with their presence, still in the
    /// creator channel. When no tried seed is fresh (a tiny pool), the drawn
    /// seed and its name are kept. `None` for a blank template or a render
    /// the name filter blocks: the room is created with its V1 name.
    pub(super) fn first_room_name(
        &mut self,
        creator_id: Snowflake,
        owner_id: Snowflake,
        seed: u64,
    ) -> (u64, Option<String>) {
        let Some(template) = self
            .creators
            .get(&creator_id)
            .map(|creator| creator.name_template.clone())
            .filter(|template| !template.trim().is_empty())
        else {
            return (seed, None);
        };
        let command = NameCommand {
            actor_id: owner_id,
            is_admin: true,
            request: NameInteraction::Panel,
            settings: self.name_settings.clone(),
            directory: self.name_directory.clone(),
            policy: Arc::clone(&self.name_policy),
        };
        let mut probe = VoiceRoom {
            guild_id: self.live.guild_id,
            channel_id: creator_id,
            creator_channel_id: creator_id,
            owner_id,
            original_creator_id: owner_id,
            name_seed: seed,
            created_at: String::new(),
        };
        let mut first = None;
        for attempt in 0..FRESH_SEED_TRIES {
            probe.name_seed = if attempt == 0 {
                seed
            } else {
                reseed(seed, attempt)
            };
            let facts = self.name_facts(&probe, &command);
            let checks = NameChecks {
                policy: &command.policy,
                filter: &facts.filter,
                unique_names: false,
                other_voice_names: &facts.other_names,
            };
            let render = RenderFacts {
                context: &facts.context,
                conditions: &facts.conditions,
                fallback_name: &facts.fallback,
            };
            let Ok(name) = decide_template_name(&template, &render, &checks) else {
                return (seed, None);
            };
            let key = name.to_lowercase();
            let taken = self.recent_names.iter().any(|recent| *recent == key)
                || facts
                    .other_names
                    .iter()
                    .any(|other| other.to_lowercase() == key);
            if !taken {
                self.remember_name(key);
                return (probe.name_seed, Some(name));
            }
            first.get_or_insert(name);
        }
        if let Some(name) = &first {
            self.remember_name(name.to_lowercase());
        }
        (seed, first)
    }

    fn remember_name(&mut self, key: String) {
        self.recent_names.push_back(key);
        while self.recent_names.len() > RECENT_NAME_MEMORY {
            self.recent_names.pop_front();
        }
    }

    /// V5 automatic naming: render each tracked room's creator template
    /// whenever the facts it depends on change (creation, joins and leaves,
    /// owner handoff, limit) and propose the result on the rename lane, which
    /// coalesces to one pending name per channel within Discord's rename
    /// budget. Rooms with a `/name` override under a creator with a name
    /// template re-render the stored override through the same sanitizer and
    /// filter instead of the creator template (see `refresh_custom_name`);
    /// a literal override (no template syntax) never re-renders, so it stays
    /// manually managed like the submit left it. Under a blank template the
    /// room stays manually managed, override or not. A blank template keeps
    /// the room's current name; a render the name filter blocks is skipped.
    pub(super) fn refresh_template_names(&mut self, now_ms: u64) {
        let (ready, generation) = {
            let live = self.live.read_state();
            (live.ready, live.generation)
        };
        if self.halted || !ready || self.playtime_generation != Some(generation) {
            // Presence is not authoritative across a pause or gateway gap,
            // even if the reconnect completed between naming passes.
            for playtime in self.playtime.values_mut() {
                playtime.suspend();
            }
            self.playtime_generation = Some(generation);
            self.name_inputs = None;
            if self.halted || !ready {
                return;
            }
        }
        // Skip the whole pass while nothing automatic names read has moved:
        // voice transitions, room owners and limits, display names, settings,
        // templates, and forgotten signatures (a forced re-render).
        let inputs = self.name_inputs_fingerprint();
        if self.name_inputs == Some(inputs) {
            return;
        }
        self.name_inputs = Some(inputs);
        // Keep display names only for members who can still appear in a
        // name: everyone in voice plus every room's owner and original
        // creator.
        {
            let live = self.live.read_state();
            let rooms = &self.rooms;
            self.name_directory.retain(|member| {
                live.members
                    .get(&member)
                    .is_some_and(|state| state.channel_id.is_some())
                    || rooms
                        .values()
                        .any(|room| room.owner_id == member || room.original_creator_id == member)
            });
        }
        let mut command = NameCommand {
            actor_id: 0,
            is_admin: true,
            request: NameInteraction::Panel,
            settings: self.name_settings.clone(),
            directory: self.name_directory.clone(),
            policy: Arc::clone(&self.name_policy),
        };
        let rooms: Vec<VoiceRoom> = self.rooms.values().cloned().collect();
        for room in rooms {
            let room_id = room.channel_id;
            let move_pending = {
                let live = self.live.read_state();
                self.moves.contains_key(&room_id)
                    || self
                        .uncertain_moves
                        .get(&room_id)
                        .is_some_and(|ticket| live.ticket_valid(*ticket))
            };
            command.actor_id = room.owner_id;
            command.request = NameInteraction::Restore { room_id };
            // Playtime follows live presence, not automatic-name eligibility.
            let facts = self.name_facts(&room, &command);
            self.playtime.entry(room_id).or_default().observe(
                shown_game(&facts),
                facts.game_players,
                (self.wall_clock)(),
            );
            if move_pending {
                // Known occupants still contribute playtime, but cached
                // occupancy is not authoritative for naming until the move's
                // gateway echo or a refresh. Do not publish an empty render
                // or cache its signature.
                self.name_inputs = None;
                continue;
            }
            // The status line follows the room whatever its name does: a
            // `/name` override, a blank name template or a name wait.
            self.refresh_voice_status(&room, &command);
            let template = self
                .creators
                .get(&room.creator_channel_id)
                .map(|creator| creator.name_template.clone())
                .filter(|template| !template.trim().is_empty());
            if let Some(stored) = self.custom_names.get(&room_id).cloned() {
                // Automatic re-renders run only where automatic naming runs:
                // under a blank creator template the room stays manually
                // managed (override or not), so a status-only room never
                // spends a rename and a `/name` submit keeps its own render.
                // A literal override carries no template syntax, so no fact
                // change can alter its render: leave it as the submit left it
                // instead of spending a rename on today's channel name.
                if template.is_some() && !is_literal_name(&stored) {
                    self.refresh_custom_name(&room, &command, &facts, &stored, now_ms);
                }
                continue;
            }
            let Some(template) = template else {
                continue;
            };
            // A person whose display name is unknown would render as
            // "member": wait briefly for the name (the GuildCreate seed and
            // voice events supply it) instead of spending a rename, but never
            // longer than NAME_WAIT_MS, so a room whose owner or original
            // creator left voice before a restart still follows its template.
            let uses_original_creator = template
                .to_ascii_lowercase()
                .contains("@@original_creator@@");
            let unknown = !self.name_directory.knows(room.owner_id)
                || (uses_original_creator && !self.name_directory.knows(room.original_creator_id));
            if unknown {
                if !self.name_waits.contains_key(&room_id) {
                    metrics::global().voice_name("waiting_for_name");
                }
                let since = *self.name_waits.entry(room_id).or_insert(now_ms);
                if now_ms.saturating_sub(since) < NAME_WAIT_MS {
                    self.name_inputs = None;
                    continue;
                }
            } else {
                self.name_waits.remove(&room_id);
            }
            let signature = NameSignature::of(&facts);
            if self.name_signatures.get(&room_id) == Some(&signature) {
                continue;
            }
            let checks = NameChecks {
                policy: &command.policy,
                filter: &facts.filter,
                unique_names: false,
                other_voice_names: &facts.other_names,
            };
            let render = RenderFacts {
                context: &facts.context,
                conditions: &facts.conditions,
                fallback_name: &facts.fallback,
            };
            match decide_template_name(&template, &render, &checks) {
                Ok(name) => {
                    // A channel the live snapshot cannot see yet is retried
                    // on a later pass.
                    match self.propose_name(room_id, &name, now_ms) {
                        Some(outcome) => {
                            let decision = match outcome {
                                ProposeOutcome::Unchanged => "unchanged",
                                ProposeOutcome::Queued { .. } => "queued",
                            };
                            log_template_name_decision(
                                self.live.guild_id,
                                room_id,
                                facts.context.members_playing,
                                decision,
                            );
                            metrics::global().voice_name(match outcome {
                                ProposeOutcome::Unchanged => "unchanged",
                                ProposeOutcome::Queued { .. } => "proposed",
                            });
                            self.name_signatures.insert(room_id, signature);
                        }
                        None => {
                            log_template_name_decision(
                                self.live.guild_id,
                                room_id,
                                facts.context.members_playing,
                                "channel_unseen",
                            );
                            metrics::global().voice_name("channel_unseen");
                            self.name_inputs = None;
                        }
                    }
                }
                Err(_) => {
                    log_template_name_decision(
                        self.live.guild_id,
                        room_id,
                        facts.context.members_playing,
                        "template_blocked",
                    );
                    metrics::global().voice_name("blocked");
                    self.name_signatures.insert(room_id, signature);
                }
            }
        }
        let rooms = &self.rooms;
        self.name_signatures
            .retain(|room_id, _| rooms.contains_key(room_id));
        self.name_waits
            .retain(|room_id, _| rooms.contains_key(room_id));
        self.playtime
            .retain(|room_id, _| rooms.contains_key(room_id));
        self.room_status
            .retain(|room_id, _| rooms.contains_key(room_id));
        self.pending_status
            .retain(|room_id, _| rooms.contains_key(room_id));
        self.status_not_before_ms
            .retain(|room_id, _| rooms.contains_key(room_id));
        self.status_unknown
            .retain(|room_id| rooms.contains_key(room_id));
    }

    /// V5 recalculation for a room holding a `/name` override: render the
    /// stored override against the room's live facts and propose the result on
    /// the rename lane, which keeps one pending name per channel within
    /// Discord's rename budget. Runs only under a creator with a name
    /// template; template-named rooms are untouched by this path. A render
    /// the name filter blocks keeps the last proposed name and
    /// the stored override. The stored text is never written back, so
    /// `name_touched_at` keeps measuring set/restore, not recalculation.
    fn refresh_custom_name(
        &mut self,
        room: &VoiceRoom,
        command: &NameCommand,
        facts: &NameFacts,
        stored: &str,
        now_ms: u64,
    ) {
        let room_id = room.channel_id;
        // A person whose display name is unknown would render as "member":
        // wait briefly for the name instead of spending a rename, but never
        // longer than NAME_WAIT_MS. Only wait for names the override actually
        // reads: occupancy- and limit-only overrides must not wait.
        let stored_lower = stored.to_ascii_lowercase();
        let uses_owner = stored_lower.contains("@@owner@@") || stored_lower.contains("@@creator@@");
        let uses_original_creator = stored_lower.contains("@@original_creator@@");
        let unknown = (uses_owner && !self.name_directory.knows(room.owner_id))
            || (uses_original_creator && !self.name_directory.knows(room.original_creator_id));
        if unknown {
            if !self.name_waits.contains_key(&room_id) {
                metrics::global().voice_name("waiting_for_name");
            }
            let since = *self.name_waits.entry(room_id).or_insert(now_ms);
            if now_ms.saturating_sub(since) < NAME_WAIT_MS {
                self.name_inputs = None;
                return;
            }
        } else {
            self.name_waits.remove(&room_id);
        }
        let signature = NameSignature::of(facts);
        if self.name_signatures.get(&room_id) == Some(&signature) {
            return;
        }
        let checks = NameChecks {
            policy: &command.policy,
            filter: &facts.filter,
            unique_names: false,
            other_voice_names: &facts.other_names,
        };
        let render = RenderFacts {
            context: &facts.context,
            conditions: &facts.conditions,
            fallback_name: &facts.fallback,
        };
        match decide_template_name(stored, &render, &checks) {
            Ok(name) => {
                // A channel the live snapshot cannot see yet is retried
                // on a later pass.
                match self.propose_name(room_id, &name, now_ms) {
                    Some(outcome) => {
                        let decision = match outcome {
                            ProposeOutcome::Unchanged => "unchanged",
                            ProposeOutcome::Queued { .. } => "queued",
                        };
                        log_template_name_decision(
                            self.live.guild_id,
                            room_id,
                            facts.context.members_playing,
                            decision,
                        );
                        metrics::global().voice_name(match outcome {
                            ProposeOutcome::Unchanged => "unchanged",
                            ProposeOutcome::Queued { .. } => "proposed",
                        });
                        self.name_signatures.insert(room_id, signature);
                    }
                    None => {
                        log_template_name_decision(
                            self.live.guild_id,
                            room_id,
                            facts.context.members_playing,
                            "channel_unseen",
                        );
                        metrics::global().voice_name("channel_unseen");
                        self.name_inputs = None;
                    }
                }
            }
            Err(_) => {
                log_template_name_decision(
                    self.live.guild_id,
                    room_id,
                    facts.context.members_playing,
                    "template_blocked",
                );
                metrics::global().voice_name("blocked");
                self.name_signatures.insert(room_id, signature);
            }
        }
    }

    /// Render the room's voice status line and leave it pending when it
    /// differs from the line last written (no line counts as empty).
    fn refresh_voice_status(&mut self, room: &VoiceRoom, command: &NameCommand) {
        // A removed or blank template renders empty, which clears a line
        // written earlier.
        let template = self
            .name_settings
            .status_templates
            .get(&room.creator_channel_id)
            .cloned()
            .unwrap_or_default();
        // After a failed write the channel's line is unknown: write
        // whatever renders, an empty clear included.
        let unknown = self.status_unknown.contains(&room.channel_id);
        let current = self
            .room_status
            .get(&room.channel_id)
            .map_or("", String::as_str);
        if template.is_empty() && current.is_empty() && !unknown {
            self.pending_status.remove(&room.channel_id);
            return;
        }
        let status = if template.is_empty() {
            String::new()
        } else {
            let facts = self.name_facts(room, command);
            render_voice_status(&template, &facts, &command.policy)
        };
        if current == status && !unknown {
            self.pending_status.remove(&room.channel_id);
        } else {
            self.pending_status.insert(room.channel_id, status);
        }
    }

    /// Write one due voice status line (the latest render per room), at most
    /// once per [`STATUS_MIN_INTERVAL_MS`] per room. The caller runs it only
    /// when no lifecycle write is due and the guild is not rate limited. The
    /// production request detaches immediately and reports its outcome on
    /// a later dispatch, never blocking creator joins.
    /// Returns true when a write was attempted.
    pub(super) async fn dispatch_voice_status(&mut self, now_ms: u64) -> bool {
        self.collect_status_outcomes(now_ms);
        let rooms = &self.rooms;
        self.pending_status
            .retain(|room_id, _| rooms.contains_key(room_id));
        let due = self
            .pending_status
            .keys()
            .copied()
            .filter(|room_id| {
                !self.status_in_flight.contains(room_id)
                    && self
                        .status_not_before_ms
                        .get(room_id)
                        .is_none_or(|not_before| now_ms >= *not_before)
            })
            .min();
        let Some(room_id) = due else {
            return false;
        };
        let Some(status) = self.pending_status.remove(&room_id) else {
            return false;
        };
        self.status_not_before_ms
            .insert(room_id, now_ms + STATUS_MIN_INTERVAL_MS);
        let result = match self.http.detached_voice_status(room_id, &status) {
            Some(request) => {
                let task = tokio::spawn(request);
                let outcomes = self.status_outcomes.0.clone();
                let detached = status.clone();
                tokio::spawn(async move {
                    let result = task.await.unwrap_or(Err(RoomHttpError::UnknownOutcome));
                    let _ = outcomes.send((room_id, detached, result));
                });
                self.status_in_flight.insert(room_id);
                self.room_status.insert(room_id, status);
                return true;
            }
            None => self.http.set_voice_status(room_id, &status).await,
        };
        self.settle_status(room_id, status, result, now_ms);
        true
    }

    /// Collect immediately detached status writes before coalescing the next value.
    fn collect_status_outcomes(&mut self, now_ms: u64) {
        while let Ok((room_id, status, result)) = self.status_outcomes.1.try_recv() {
            self.status_in_flight.remove(&room_id);
            self.settle_status(room_id, status, result, now_ms);
        }
    }

    fn settle_status(
        &mut self,
        room_id: Snowflake,
        status: String,
        result: Result<(), RoomHttpError>,
        now_ms: u64,
    ) {
        match result {
            Ok(()) => {
                self.status_unknown.remove(&room_id);
                self.room_status.insert(room_id, status);
            }
            Err(RoomHttpError::RateLimited { retry_after_ms, .. }) => {
                self.status_unknown.insert(room_id);
                self.status_not_before_ms
                    .insert(room_id, now_ms + retry_after_ms.max(STATUS_MIN_INTERVAL_MS));
                self.pending_status.entry(room_id).or_insert(status);
            }
            Err(RoomHttpError::RenameDeferred | RoomHttpError::UnknownOutcome) => {
                self.status_unknown.insert(room_id);
                self.pending_status.entry(room_id).or_insert(status);
            }
            // Missing permission or a gone channel: drop this line; the next
            // change renders again.
            Err(error) => {
                if error == RoomHttpError::AccessDenied && !self.status_refusal_logged {
                    self.status_refusal_logged = true;
                    tracing::warn!(
                        guild_id = self.live.guild_id.to_string(),
                        "voice status write refused; the bot needs Set Voice Channel Status"
                    );
                }
                self.status_unknown.remove(&room_id);
                self.room_status.remove(&room_id);
            }
        }
    }

    /// Cheap hash over every input of [`Self::refresh_template_names`]; no
    /// rendering, filtering or channel walk.
    fn name_inputs_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let live = self.live.read_state();
        live.next_transition.hash(&mut hasher);
        live.generation.hash(&mut hasher);
        live.presence_revision.hash(&mut hasher);
        let mut rooms: Vec<_> = self
            .rooms
            .values()
            .map(|room| {
                (
                    room.channel_id,
                    room.owner_id,
                    room.creator_channel_id,
                    live.channels
                        .get(&room.channel_id)
                        .and_then(|channel| channel.user_limit),
                    self.custom_names.contains_key(&room.channel_id),
                )
            })
            .collect();
        rooms.sort_unstable();
        rooms.hash(&mut hasher);
        let mut creators: Vec<_> = self
            .creators
            .values()
            .map(|creator| (creator.channel_id, creator.name_template.as_str()))
            .collect();
        creators.sort_unstable();
        creators.hash(&mut hasher);
        self.name_directory.fingerprint().hash(&mut hasher);
        format!("{:?}", self.name_settings).hash(&mut hasher);
        self.name_signatures.len().hash(&mut hasher);
        // Time-aware names: look again every wall-clock minute.
        ((self.wall_clock)() / 60_000).hash(&mut hasher);
        hasher.finish()
    }

    /// Re-read the guild's naming settings every five minutes, or a minute
    /// after a failed read, so writers other than `/import` (the operator
    /// CLI) reach automatic names and a transient error does not stick. The
    /// same snapshot refreshes the cached access controls: an out-of-process
    /// writer cannot push `AccessChanged`, so its creation switch lands
    /// here within the reload interval instead of waiting for a restart.
    pub(super) async fn reload_name_settings(&mut self, now_ms: u64) {
        let interval = if self.name_settings_loaded {
            NAME_SETTINGS_RELOAD_MS
        } else {
            NAME_SETTINGS_RETRY_MS
        };
        if self
            .name_settings_read_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < interval)
        {
            return;
        }
        self.name_settings_read_ms = Some(now_ms);
        let snapshot = self.store.config_snapshot(self.live.guild_id).await;
        if let Err(error) = &snapshot {
            // A persistently failing snapshot is how a creator view stays
            // stale for longer than the reload interval: surface it instead
            // of swallowing it. The direct creator merge still converges the
            // view while this fails.
            tracing::warn!(
                guild = self.live.guild_id.to_string(),
                ?error,
                "voice naming settings refresh failed; keeping the cached view"
            );
        }
        if let Ok(config) = snapshot {
            // Use the same snapshot for creator templates and naming settings.
            // The export codec omits per-creator companion overrides and folds
            // an inherited limit into zero; preserve those just as config_apply
            // does, rather than resetting them on every naming reload.
            let creators: Option<HashMap<_, _>> = config
                .creators
                .iter()
                .map(|config| {
                    let channel_id = config.channel_id.parse::<Snowflake>().ok()?;
                    let mut creator =
                        self.creators.get(&channel_id).cloned().unwrap_or_else(|| {
                            let mut creator = CreatorChannel::new(self.live.guild_id, channel_id);
                            creator.default_limit = Some(0);
                            creator
                        });
                    creator.name_template = config.name_template.clone();
                    creator.permission_source = match &config.permission_source {
                        two_bot_core::voice_config::PermissionSource::Creator {} => {
                            PermissionSource::Creator
                        }
                        two_bot_core::voice_config::PermissionSource::Category {} => {
                            PermissionSource::Category
                        }
                        two_bot_core::voice_config::PermissionSource::Channel { channel_id } => {
                            PermissionSource::Channel(channel_id.parse().ok()?)
                        }
                    };
                    creator.permission_channel_id = match creator.permission_source {
                        PermissionSource::Channel(id) => Some(id),
                        _ => None,
                    };
                    if config.default_limit != 0 || creator.default_limit.is_some() {
                        creator.default_limit = Some(i64::from(config.default_limit));
                    }
                    creator.private_default = config.always_private;
                    creator.text_channels = config.text_channels;
                    creator.position = match config.position {
                        two_bot_core::voice_config::RoomPosition::Above => RoomPosition::Above,
                        two_bot_core::voice_config::RoomPosition::Below => RoomPosition::Below,
                    };
                    creator.first_room_number = i64::from(config.first_number);
                    creator.group_by_category = config.group_by_category;
                    Some((channel_id, creator))
                })
                .collect();
            let Some(creators) = creators else {
                self.name_settings_loaded = false;
                return;
            };
            if self.creators != creators {
                self.live.protect_creators(creators.keys().copied());
                self.creators = creators;
                self.name_signatures.clear();
                self.name_inputs = None;
            }
            self.update_name_settings(NameSettings::from_config(&config));
            // An unparseable value keeps the cached controls rather than a
            // half-built set; the snapshot came from the gate's own store,
            // so this only fails on a hand-edited row.
            if let Some(controls) = super::import_access_controls(&config) {
                self.access = controls;
            }
            self.name_settings_loaded = true;
        }
    }

    /// Facts-only signatures cannot detect list or template/settings edits.
    /// Invalidate both caches, but leave proposals on the paced rename lane.
    pub(super) fn update_name_settings(&mut self, settings: NameSettings) {
        if self.name_settings != settings {
            self.name_settings = settings;
            self.name_signatures.clear();
            self.name_inputs = None;
        }
    }

    /// Propose the new channel name first: a channel the live snapshot cannot
    /// see changes nothing. Then record the override and queue its
    /// persistence; the rename itself rides the deferred rename lane.
    fn commit_name(
        &mut self,
        room_id: Snowflake,
        custom_name: Option<String>,
        channel_name: &str,
        now_ms: u64,
    ) -> NameReply {
        let Some(outcome) = self.propose_name(room_id, channel_name, now_ms) else {
            return NameReply::Refused(CHANNEL_UNSEEN.to_owned());
        };
        let restored = custom_name.is_none();
        match &custom_name {
            Some(text) => {
                self.custom_names.insert(room_id, text.clone());
            }
            None => {
                self.custom_names.remove(&room_id);
            }
        }
        self.queue.enqueue(
            self.live.guild_id,
            RoomAction::SetCustomName {
                channel_id: room_id,
                custom_name,
            },
        );
        NameReply::Applied(match (restored, outcome) {
            (false, ProposeOutcome::Queued { .. }) => {
                format!("Renaming this room to **{channel_name}**. {RENAME_NOTE}")
            }
            (false, ProposeOutcome::Unchanged) => {
                format!(
                    "This room is already named **{channel_name}**. Saved it as the custom name."
                )
            }
            (true, ProposeOutcome::Queued { .. }) => {
                format!("Restored the template name: **{channel_name}**. {RENAME_NOTE}")
            }
            (true, ProposeOutcome::Unchanged) => {
                format!("This room already uses its template name, **{channel_name}**.")
            }
        })
    }

    fn panel_text(&self, room_id: Snowflake) -> String {
        let live = self.live.read_state();
        let current = live
            .channels
            .get(&room_id)
            .and_then(|channel| channel.name.as_deref())
            .unwrap_or("(unknown)");
        let mode = match self.custom_names.get(&room_id) {
            Some(text) => format!("custom name `{}`", text.replace('`', "'")),
            None => "the template name".to_owned(),
        };
        format!(
            "**Room name**\nCurrent name: **{current}**\nThis room uses {mode}.\n\
             **Custom name** sets your own; template tokens such as @@owner@@ work. \
             **Restore template** goes back to the template name."
        )
    }

    /// The room's naming context from the live snapshot. Display names come
    /// from the directory; a member missing there renders as "member".
    fn name_facts(&self, room: &VoiceRoom, command: &NameCommand) -> NameFacts {
        let live = self.live.read_state();
        let occupants = live.occupants(room.channel_id);
        let user_limit = live
            .channels
            .get(&room.channel_id)
            .and_then(|channel| channel.user_limit)
            .unwrap_or(0);
        let first = self
            .creators
            .get(&room.creator_channel_id)
            .map_or(1, |creator| creator.first_room_number.max(1)) as u64;
        let rank = self
            .rooms
            .values()
            .filter(|other| {
                other.creator_channel_id == room.creator_channel_id
                    && other.channel_id < room.channel_id
            })
            .count() as u64;
        let label = command.settings.no_game_label.trim();
        let wall_ms = (self.wall_clock)();
        let filter = NameFilterContext {
            guild_id: self.live.guild_id.to_string(),
            channel_id: room.channel_id.to_string(),
            user_id: command.actor_id.to_string(),
        };
        let owner_name = command.directory.get(room.owner_id);
        // The V1 name is the fallback for a blank template or an empty
        // render. A display name the filter blocks never becomes one.
        let mut fallback = room_name(owner_name);
        if filter_channel_name(&fallback, &command.policy, &filter).is_err() {
            fallback = room_name("member");
        }
        let mut facts = NameFacts {
            context: RoomContext {
                room_number: u32::try_from(first + rank).unwrap_or(u32::MAX),
                owner_name: owner_name.to_owned(),
                original_creator_name: command.directory.get(room.original_creator_id).to_owned(),
                member_count: u32::try_from(occupants.len()).unwrap_or(u32::MAX),
                owner_present: occupants.contains(&room.owner_id),
                user_limit,
                game_name: if label.is_empty() { "General" } else { label }.to_owned(),
                seed: room.name_seed,
                timestamp: i64::try_from(wall_ms / 1000).unwrap_or(0),
                // A zone stored before imports checked it, and unsupported, is UTC.
                tz_offset_minutes: two_bot_core::voice_time_zone::offset_minutes(
                    &command.settings.time_zone,
                    i64::try_from(wall_ms / 1000).unwrap_or(0),
                )
                .unwrap_or(0),
                room_minutes: minutes_since(&room.created_at, wall_ms),
                named_lists: command.settings.lists.clone(),
                ..RoomContext::default()
            },
            conditions: ConditionFacts {
                owner_id: Some(room.owner_id.to_string()),
                member_ids: occupants.iter().map(ToString::to_string).collect(),
                ..ConditionFacts::default()
            },
            fallback,
            filter,
            game_players: 0,
            // Queued-but-unlanded renames from other tracked rooms count as
            // held names (legacy 38041a1 siblingNames applies
            // throttle.pending): a folded duplicate of a pending rename is
            // refused at submit instead of landing a second channel. Shares
            // the flush-time helper so only really-pending renames count.
            // Pass the already-held live state: re-locking here would
            // deadlock behind a waiting writer (see `read_state`).
            other_names: self.held_rename_names_in(&live, room.channel_id),
        };
        // Game and stream tokens/conditions from gateway presences (empty
        // without TWO_VOICE_PRESENCE, which leaves the no-game label).
        let occupants: Vec<OccupantPresence<'_>> = live
            .occupant_presences(room.channel_id, room.owner_id)
            .into_iter()
            .map(|(presence, live_discord, is_owner)| OccupantPresence {
                presence,
                live_discord,
                is_owner,
            })
            .collect();
        // Stored aliases were validated on save/import; a table that no
        // longer loads shows raw titles rather than failing the render.
        let aliases = AliasTable::from_entries(
            command
                .settings
                .aliases
                .iter()
                .map(|(game, alias)| (game.as_str(), alias.as_str())),
        )
        .unwrap_or_default();
        let options = GameOptions {
            force_single: command.settings.force_single_game,
            count_idle_toward_majority: command.settings.count_members_without_activity,
            no_game_label: facts.context.game_name.clone(),
            ..GameOptions::default()
        };
        apply_room_presence(
            &mut facts.context,
            &mut facts.conditions,
            &occupants,
            &aliases,
            &options,
        );
        facts.game_players = u32::try_from(
            occupants
                .iter()
                .filter_map(|occupant| occupant.presence?.game.as_deref())
                .filter(|game| {
                    let resolved = resolve_game(game, &aliases);
                    facts
                        .conditions
                        .games
                        .iter()
                        .any(|selected| selected == resolved)
                })
                .count(),
        )
        .unwrap_or(u32::MAX);
        facts.context.game_minutes = shown_game(&facts).map_or(0, |game| {
            self.playtime
                .get(&room.channel_id)
                .map_or(0, |playtime| playtime.minutes(game, wall_ms))
        });
        facts
    }

    /// Persist the override through the urgent lane: the in-memory entry is
    /// the truth, and a stale action (the override moved on, or the room was
    /// forgotten) persists nothing.
    pub(super) async fn dispatch_custom_name(
        &mut self,
        action: QueuedAction,
        channel_id: Snowflake,
        custom_name: Option<String>,
        now_ms: u64,
        started: tokio::time::Instant,
    ) {
        if !self.rooms.contains_key(&channel_id)
            || self.custom_names.get(&channel_id) != custom_name.as_ref()
        {
            self.queue.mark_succeeded(&action);
            return;
        }
        // Member-requested overrides pass the same automod name filter as
        // every other naming path: a blocked override is refused here,
        // before any store write or Discord call, with the stable
        // `name_blocked` outcome. A restore (`None`) carries no name.
        if let Some(text) = custom_name.as_deref() {
            let owner_id = self
                .rooms
                .get(&channel_id)
                .map(|room| room.owner_id)
                .unwrap_or(channel_id);
            let context = NameFilterContext {
                guild_id: self.live.guild_id.to_string(),
                channel_id: channel_id.to_string(),
                user_id: owner_id.to_string(),
            };
            if filter_channel_name(text, &self.name_policy, &context).is_err() {
                log_rename_decision(
                    self.live.guild_id,
                    channel_id,
                    "name_blocked",
                    "name_blocked",
                    0,
                    false,
                );
                metrics::global().voice_name("name_blocked");
                // Drop the hostile override so it never renders or renames;
                // the store keeps its previous value (or none).
                self.custom_names.remove(&channel_id);
                self.desired_names.remove(&channel_id);
                self.queue.mark_succeeded(&action);
                return;
            }
        }
        match self
            .store
            .save_custom_name(self.live.guild_id, channel_id, custom_name.as_deref())
            .await
        {
            Ok(true) => {
                self.queue.mark_succeeded(&action);
            }
            Ok(false) => {
                // Tracked but no database row (deleted out-of-band): a write
                // that cannot land is never retried. The override stays in
                // the worker and surfaces as a persistence failure.
                self.record(LifecycleFailure::Persistence {
                    channel_id: Some(channel_id),
                    error: StoreError::Conflict,
                });
                self.queue.mark_succeeded(&action);
            }
            Err(StoreError::CredentialRefused) => {
                self.record(LifecycleFailure::Persistence {
                    channel_id: Some(channel_id),
                    error: StoreError::CredentialRefused,
                });
                self.halted = true;
                self.queue.mark_succeeded(&action);
            }
            Err(error) => {
                self.record(LifecycleFailure::Persistence {
                    channel_id: Some(channel_id),
                    error,
                });
                self.mark_failed_observed(
                    action,
                    "voice-room persistence unavailable".to_owned(),
                    elapsed_ms(now_ms, started),
                );
            }
        }
    }
}

impl<S, H> VoiceRuntime<S, H>
where
    S: RoomPersistence + Send + 'static,
    H: RoomWrites + Send + 'static,
{
    /// Run one `/name` step through the guild actor. `None` when the guild
    /// has no live actor yet, when its inbox already drained, or when no
    /// answer arrived within `WORKER_ACK_WAIT`.
    pub(super) async fn run_name(
        &self,
        guild: Snowflake,
        command: NameCommand,
    ) -> Option<NameReply> {
        let actor = self.live_actor(guild)?;
        let (reply, inbox) = oneshot::channel();
        actor.tx.send(ActorCommand::Name { command, reply }).ok()?;
        tokio::time::timeout(WORKER_ACK_WAIT, inbox)
            .await
            .ok()?
            .ok()
    }
}

/// Handle one `/name` step: the slash command, a panel click or a modal
/// submit. `gated` is false only for the slash command, whose guild role gate
/// already ran in the shared handler. Always replies exactly once and
/// returns true.
pub(super) async fn handle_name_interaction<S, H, F>(
    runtime: &VoiceRuntime<S, H>,
    interaction: &Interaction,
    guild_id: Snowflake,
    names: &NameDirectory,
    request: NameInteraction,
    gated: bool,
    reply: impl FnOnce(InteractionResponse) -> F + Send,
) -> bool
where
    S: RoomPersistence + Send + 'static,
    H: RoomWrites + Send + 'static,
    F: Future<Output = ()> + Send,
{
    // The admin override comes from guild-level role facts, never from the
    // channel-scoped interaction permissions a room owner's own grant inflates.
    let guild_permissions = runtime.guild_permissions(interaction);
    let is_admin = is_voice_admin(guild_permissions);
    let Some(actor_id) = invoker_member_id(interaction) else {
        reply(ephemeral_response(
            "I couldn't tell who invoked /name — try again.",
        ))
        .await;
        return true;
    };
    let (store, _) = runtime.make_pair();
    if gated {
        let member = access_member(interaction, guild_permissions);
        if let Some(denial) = command_gate(&store, guild_id, &member, "name").await {
            reply(denial).await;
            return true;
        }
    }
    // The settings decide a name (uniqueness, named lists), so they are read
    // only for the steps that decide one, and an unreadable store refuses
    // rather than guessing: a missed "unique names" check would mint a
    // duplicate.
    let settings = if matches!(
        request,
        NameInteraction::Submit { .. } | NameInteraction::Restore { .. }
    ) {
        match store.config_snapshot(guild_id).await {
            Ok(config) => NameSettings::from_config(&config),
            Err(_) => {
                reply(ephemeral_response(
                    "Voice settings are unavailable right now. Nothing was changed; try again.",
                ))
                .await;
                return true;
            }
        }
    } else {
        NameSettings::default()
    };
    let mut directory = names.clone();
    if let Some((member, display)) = invoker_display(interaction) {
        if !directory.names.contains_key(&member) {
            directory.insert(member, display);
        }
    }
    let command = NameCommand {
        actor_id,
        is_admin,
        request,
        settings,
        directory,
        policy: Arc::clone(&runtime.name_policy),
    };
    let response = match runtime.run_name(guild_id, command).await {
        None if runtime.has_actor(guild_id) => ephemeral_response(WORKER_LOST_REPLY),
        None => ephemeral_response(NOT_WARM),
        Some(NameReply::Refused(text) | NameReply::Applied(text)) => ephemeral_response(&text),
        Some(NameReply::Panel { room_id, text }) => panel_response(room_id, &text),
        Some(NameReply::Modal { room_id, prefill }) => modal_response(room_id, prefill.as_deref()),
    };
    reply(response).await;
    true
}

/// The ephemeral panel: current state plus the Custom name and Restore
/// template buttons, bound to the room.
pub(super) fn panel_response(room_id: Snowflake, text: &str) -> InteractionResponse {
    let button = |label: &str, style: ButtonStyle, custom_id: String| {
        Component::Button(Button {
            id: None,
            custom_id: Some(custom_id),
            disabled: false,
            emoji: None,
            label: Some(label.to_owned()),
            style,
            url: None,
            sku_id: None,
        })
    };
    InteractionResponse {
        kind: InteractionResponseType::ChannelMessageWithSource,
        data: Some(InteractionResponseData {
            content: Some(text.to_owned()),
            components: Some(vec![Component::ActionRow(ActionRow {
                id: None,
                components: vec![
                    button(
                        "Custom name",
                        ButtonStyle::Primary,
                        name_custom_custom_id(room_id),
                    ),
                    button(
                        "Restore template",
                        ButtonStyle::Secondary,
                        name_restore_custom_id(room_id),
                    ),
                ],
            })]),
            flags: Some(MessageFlags::EPHEMERAL),
            ..Default::default()
        }),
    }
}

/// The custom-name modal, pre-filled with the room's current override. It is
/// an initial callback, so a deferred acknowledgement cannot carry it.
#[allow(deprecated)] // `TextInput::label` is deprecated for `Label`; leave it unset.
pub(super) fn modal_response(room_id: Snowflake, prefill: Option<&str>) -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::Modal,
        data: Some(InteractionResponseData {
            custom_id: Some(name_modal_custom_id(room_id)),
            title: Some("Name your room".to_owned()),
            components: Some(vec![Component::Label(Label {
                id: None,
                label: "Room name".to_owned(),
                description: Some(format!(
                    "Template tokens like @@owner@@ work. Up to {MAX_CUSTOM_NAME_CHARS} characters."
                )),
                component: Box::new(Component::TextInput(TextInput {
                    id: None,
                    custom_id: NAME_INPUT_ID.to_owned(),
                    label: None,
                    max_length: Some(MAX_CUSTOM_NAME_CHARS as u16),
                    min_length: Some(1),
                    placeholder: Some("@@owner@@'s room".to_owned()),
                    required: Some(true),
                    style: TextInputStyle::Short,
                    value: prefill.map(str::to_owned),
                })),
            })]),
            ..Default::default()
        }),
    }
}

/// Combined playtime of one live room: member-milliseconds per shown game
/// title, plus the game and player count observed last. Kept in memory for
/// the room's life only.
#[derive(Debug, Default)]
pub(super) struct RoomPlaytime {
    since_ms: u64,
    game: Option<String>,
    players: u32,
    played_ms: HashMap<String, u64>,
}

impl RoomPlaytime {
    /// Whole member-minutes the room has spent on `game`, including the
    /// running stretch when it is the game observed last.
    pub(super) fn minutes(&self, game: &str, wall_ms: u64) -> u32 {
        let mut played = self.played_ms.get(game).copied().unwrap_or(0);
        if self.game.as_deref() == Some(game) {
            played = played.saturating_add(self.running_ms(wall_ms));
        }
        u32::try_from(played / 60_000).unwrap_or(u32::MAX)
    }

    /// Credit the stretch since the last observation to the game seen then,
    /// and start a new stretch.
    pub(super) fn observe(&mut self, game: Option<&str>, players: u32, wall_ms: u64) {
        if let Some(previous) = self.game.take() {
            let running = self.running_ms(wall_ms);
            let total = self.played_ms.entry(previous).or_insert(0);
            *total = total.saturating_add(running);
        }
        self.since_ms = wall_ms;
        self.game = game.map(str::to_owned);
        self.players = players;
    }

    /// Stop the running stretch without crediting unobserved time.
    fn suspend(&mut self) {
        self.game = None;
        self.players = 0;
    }

    fn running_ms(&self, wall_ms: u64) -> u64 {
        wall_ms
            .saturating_sub(self.since_ms)
            .saturating_mul(u64::from(self.players))
    }
}

/// The game title the room name shows, when someone is playing.
fn shown_game(facts: &NameFacts) -> Option<&str> {
    (!facts.conditions.games.is_empty()).then_some(facts.context.game_name.as_str())
}

/// Whole minutes between an ISO creation stamp and `wall_ms`; 0 when the
/// stamp does not parse.
fn minutes_since(created_at: &str, wall_ms: u64) -> u32 {
    two_bot_core::funnel::parse_iso_millis(created_at)
        .and_then(|created| u64::try_from(created).ok())
        .map_or(0, |created| {
            u32::try_from(wall_ms.saturating_sub(created) / 60_000).unwrap_or(u32::MAX)
        })
}

/// A further seed derived from the drawn one (SplitMix64 finalizer), so
/// re-rolls stay spread over the whole range.
fn reseed(seed: u64, attempt: u64) -> u64 {
    let mut z = seed.wrapping_add(attempt.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

//! V3 join requests: an outsider enters a private room's Join channel, the
//! room's owner gets Approve / Deny / Block buttons, and the answer is applied.
//!
//! The decisions are pure and live in `two_bot_core::voice_private`
//! (`enter_join_channel`, `decide`, `set_owner`); this module is the worker's
//! side of them. It is a child of `voice_rooms`, hooked at a few points: the
//! worker field, `reconcile`, `dispatch_one`, the actor command, the owner
//! handoff, `/public` and the room delete cleanup.
//!
//! **Entry.** `reconcile` sees who sits in each private room's Join channel.
//! A member counts as having *entered* when the gateway recorded a new
//! transition for them (or they are new to the Join channel), so an owner's
//! Deny does not raise the same member again every tick: they leave and come
//! back to ask again, and the core hands that request a fresh id.
//!
//! **Prompt.** The owner is asked in the room's own chat. The message carries
//! three `two:voice:join-*` buttons bound to the room and the request id. Only
//! the owner is pinged. There is no DM fallback: a press on a DM message
//! carries no guild, so it could not be routed or role-gated.
//!
//! **Answer.** A click is authorized against the room's *current* owner, never
//! the message it sits on, and against the request's current state. Approve
//! first checks the member is still waiting in the Join channel: a gone member
//! is withdrawn with a correction instead of a movement claim. Approve queues
//! one write that gives the member a Connect allow on the room only and moves
//! them in from the Join channel; Block persists through the privacy record;
//! Deny writes nothing. When the move later finds nobody left, or Discord
//! refuses it, the owner gets a follow-up naming what happened plus the
//! rejoin recovery, on top of the `/setup` failure line.
//!
//! A stale button (answered, withdrawn, from before a restart) is answered
//! with a refusal and changes nothing. The refusal is per side: the owner
//! learns the request is gone and why, the requester learns to leave and
//! rejoin to ask again, and anyone else keeps the owner-only refusal.
//!
//! **Leaving.** A member who leaves the Join channel undecided takes their
//! request with them: the scan withdraws it and retires its prompt, and
//! coming back raises a fresh request with a fresh id.
//!
//! **Restarts.** Pending requests and the posted prompts are runtime only.
//! Each button binds the numeric core request id to a fresh 128-bit CSPRNG
//! worker epoch. The worker checks that epoch before deciding, so resetting
//! the counter or rolling the wall clock back does not revive an earlier
//! worker's buttons. Legacy buttons without an epoch are refused.
//!
//! Approved grants are durable (`voice_join_grants`): the intent is recorded
//! before the Connect PUT. Only a fresh intent's definitive PUT refusal retires
//! its row so the member can ask again. An existing witness or an unknown grant
//! or revoke outcome keeps its row, even through later retry refusals, so a
//! retry or a restart can still revoke. Worker load hydrates private rooms' grants
//! and re-queues revocations for grants whose room is public or gone. The
//! block list is durable and unaffected.

use two_bot_core::{
    voice_custom_id::join_custom_id,
    voice_private::{
        ChannelId, EntryOutcome, JoinChannel, JoinDecision, MemberId, PrivacyEffect, PrivacyError,
        RequestId,
    },
};

use super::{private_runtime::can_edit_overwrites, *};

/// A public correlation nonce, not an authorization token. Ownership and the
/// command gate are still checked on every click.
pub(super) type WorkerEpoch = [u8; 16];

const PAUSED: &str = "Voice rooms are paused: Discord refused the bot credential. \
                      Fix the token, then restart the bot.";
const WARMING: &str = "The voice worker isn't warmed up yet — try again in a moment.";
const ROOM_GONE: &str = "That room no longer exists.";
const NOT_OWNER: &str = "Only the room's current owner can answer join requests.";
const NOT_PENDING: &str = "This join request is no longer pending.";
/// A stale press by the requester: they can only ask again from the Join
/// channel, so the copy says how.
const REJOIN_COPY: &str =
    "That join request is no longer pending \u{2014} leave the Join channel and rejoin to ask again.";
/// A stale press for a request withdrawn without a leave (owner transfer,
/// `/public`): no leave happened and no rejoin recovery applies, so the copy
/// stays neutral on both sides.
const WITHDRAWN_COPY: &str = "That join request is no longer pending \u{2014} it was withdrawn.";
const CORRUPT: &str = "This room's privacy settings look corrupt. Ask an admin to check /setup.";
const NEEDS_MANAGE_ROLES: &str = "I can't let anyone in: I need the Manage Roles permission on \
                                  this room. Ask an admin to check my permissions.";

/// The worker's join-request bookkeeping. All of it is runtime-only.
#[derive(Debug)]
pub(super) struct JoinRequests {
    /// Fresh on every worker load, including a process restart.
    pub(super) epoch: WorkerEpoch,
    /// `(Join channel, member)` entries already handled, with the gateway
    /// transition they were handled at.
    pub(super) entries: HashMap<(Snowflake, Snowflake), u64>,
    /// The posted prompt for each request still waiting for an answer.
    pub(super) prompts: HashMap<(Snowflake, u64), MessageRef>,
    /// How each recently answered or withdrawn request ended, so a stale
    /// press can say why. Bounded per room; older reasons fall back to the
    /// bare "no longer pending".
    pub(super) resolved: HashMap<(Snowflake, u64), JoinResolution>,
}

impl JoinRequests {
    pub(super) fn new() -> Self {
        Self {
            epoch: rand::random(),
            entries: HashMap::new(),
            prompts: HashMap::new(),
            resolved: HashMap::new(),
        }
    }
}

/// How a request that is no longer pending ended, with the member it was
/// for. Recorded on every answer and withdrawal; read only to word a stale
/// press. `left` distinguishes a member who left the Join channel (scan and
/// press-time paths) from a worker-retired request (owner transfer, `/public`),
/// whose stale copy must not claim a leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JoinResolution {
    Answered {
        decision: JoinDecision,
        member: Snowflake,
    },
    Withdrawn {
        member: Snowflake,
        left: bool,
    },
}

/// Why a press found no live request to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleBecause {
    Answered(JoinDecision),
    Withdrawn { member: Snowflake, left: bool },
    Restarted { legacy: bool },
    Unknown,
}

/// Which half of an approval dispatch failed: the grant PUT or the move in.
/// Only a refused move is reported to the owner; a refused PUT unwinds the
/// unlanded grant and the member simply asks again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalWrite {
    Grant,
    Move,
}

/// What the post-grant move did: it ran, or nobody was left to move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinMoveOutcome {
    Moved,
    NobodyLeft,
}

/// One Approve / Deny / Block press, parsed from its component id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JoinClick {
    pub decision: JoinDecision,
    pub room_id: Snowflake,
    pub request_id: u64,
    /// `None` on a legacy button: claimed, but never executable.
    pub epoch: Option<WorkerEpoch>,
}

/// Keep the pure codec's request binding and add the worker's restart epoch.
/// Even maximum-width room/request ids fit Discord's 100-character limit.
pub(super) fn runtime_join_custom_id(
    decision: JoinDecision,
    room: Snowflake,
    request_id: u64,
    epoch: WorkerEpoch,
) -> String {
    format!(
        "{}:{}",
        join_custom_id(decision, room, request_id),
        hex::encode(epoch)
    )
}

/// A press handed to the guild worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JoinDecisionCommand {
    pub actor_id: Snowflake,
    pub click: JoinClick,
}

/// What the worker decided; the handler turns it into the Discord response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum JoinReply {
    /// An ephemeral refusal. Nothing changed.
    Refused(String),
    /// The request is answered; the text replaces the prompt and its buttons.
    Decided(String),
}

/// Split a join button id into its codec core and worker epoch: `Some((core,
/// epoch))` for a bare codec id (`epoch` is `None`) and for a runtime id with
/// a valid 32-hex epoch suffix, `None` when the id has the epoch shape but the
/// suffix is not valid lowercase hex. Shared by the sink's
/// [`join_component_action`] and the stale-control ownership check, so the two
/// can never disagree on what the sink claims.
pub(super) fn split_runtime_join_id(custom_id: &str) -> Option<(&str, Option<WorkerEpoch>)> {
    if custom_id.len() > two_bot_core::voice_custom_id::MAX_VOICE_CUSTOM_ID_CHARS {
        return None;
    }
    if custom_id.matches(':').count() == 5 {
        let (core_id, encoded) = custom_id.rsplit_once(':')?;
        if encoded.len() != 32
            || !encoded
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }
        let mut epoch = [0; 16];
        hex::decode_to_slice(encoded, &mut epoch).ok()?;
        Some((core_id, Some(epoch)))
    } else {
        Some((custom_id, None))
    }
}

/// Parse a join-request button press. `None` for anything else, so other
/// components (including other `two:voice:` ids) stay with their owners.
pub(super) fn join_component_action(interaction: &Interaction) -> Option<JoinClick> {
    if interaction.kind != InteractionType::MessageComponent {
        return None;
    }
    interaction_guild(interaction)?;
    let InteractionData::MessageComponent(data) = interaction.data.as_ref()? else {
        return None;
    };
    let (core_id, epoch) = split_runtime_join_id(&data.custom_id)?;
    let (decision, room_id, request_id) = match parse_voice_custom_id(core_id)? {
        VoiceAction::JoinApprove {
            room_id,
            request_id,
        } => (JoinDecision::Approve, room_id, request_id),
        VoiceAction::JoinDeny {
            room_id,
            request_id,
        } => (JoinDecision::Deny, room_id, request_id),
        VoiceAction::JoinBlock {
            room_id,
            request_id,
        } => (JoinDecision::Block, room_id, request_id),
        _ => return None,
    };
    Some(JoinClick {
        decision,
        room_id,
        request_id,
        epoch,
    })
}

/// The owner prompt: who is waiting, plus Approve / Deny / Block bound to the
/// room and the request. The only text is ids, never a member's name.
fn prompt_message(
    owner: Snowflake,
    member: Snowflake,
    room: Snowflake,
    request_id: u64,
    epoch: WorkerEpoch,
) -> (String, Vec<Component>) {
    let button = |label: &str, style: ButtonStyle, decision: JoinDecision| {
        Component::Button(Button {
            id: None,
            custom_id: Some(runtime_join_custom_id(decision, room, request_id, epoch)),
            disabled: false,
            emoji: None,
            label: Some(label.to_owned()),
            style,
            url: None,
            sku_id: None,
        })
    };
    (
        format!(
            "<@{owner}>, <@{member}> is waiting in the Join channel and wants to join this room."
        ),
        vec![Component::ActionRow(ActionRow {
            id: None,
            components: vec![
                button("Approve", ButtonStyle::Success, JoinDecision::Approve),
                button("Deny", ButtonStyle::Secondary, JoinDecision::Deny),
                button("Block", ButtonStyle::Danger, JoinDecision::Block),
            ],
        })],
    )
}

/// The answer that replaces the prompt: its buttons are gone and nobody is
/// pinged by the text.
pub(super) fn decided_response(text: &str) -> InteractionResponse {
    InteractionResponse {
        kind: InteractionResponseType::UpdateMessage,
        data: Some(InteractionResponseData {
            content: Some(text.to_owned()),
            components: Some(Vec::new()),
            allowed_mentions: Some(AllowedMentions::default()),
            ..Default::default()
        }),
    }
}

/// Handle one join-request button press. The guild role gate of `/private`
/// applies first; the worker then decides. Always replies exactly once and
/// returns true.
pub(super) async fn handle_join_interaction<S, H, F>(
    runtime: &VoiceRuntime<S, H>,
    interaction: &Interaction,
    guild_id: Snowflake,
    click: JoinClick,
    reply: impl FnOnce(InteractionResponse) -> F + Send,
) -> bool
where
    S: RoomPersistence + Send + 'static,
    H: RoomWrites + Send + 'static,
    F: Future<Output = ()> + Send,
{
    let Some(actor_id) = invoker_member_id(interaction) else {
        reply(ephemeral_response(
            "I couldn't tell who pressed that button — try again.",
        ))
        .await;
        return true;
    };
    let member = access_member(interaction, runtime.guild_permissions(interaction));
    let (store, _) = runtime.make_pair();
    if let Some(denial) = command_gate(&store, guild_id, &member, "private").await {
        reply(denial).await;
        return true;
    }
    let response = match runtime
        .run_join_decision(guild_id, JoinDecisionCommand { actor_id, click })
        .await
    {
        None if runtime.has_actor(guild_id) => ephemeral_response(WORKER_LOST_REPLY),
        None => ephemeral_response(WARMING),
        Some(JoinReply::Refused(text)) => ephemeral_response(&text),
        Some(JoinReply::Decided(text)) => decided_response(&text),
    };
    reply(response).await;
    true
}

impl<S, H> VoiceRuntime<S, H>
where
    S: RoomPersistence + Send + 'static,
    H: RoomWrites + Send + 'static,
{
    /// Run one press through the guild actor. `None` when the guild has no
    /// live actor yet, when its inbox already drained, or when no answer
    /// arrived within `WORKER_ACK_WAIT`.
    pub(super) async fn run_join_decision(
        &self,
        guild: Snowflake,
        decision: JoinDecisionCommand,
    ) -> Option<JoinReply> {
        let actor = self.live_actor(guild)?;
        let (reply, inbox) = oneshot::channel();
        actor
            .tx
            .send(ActorCommand::JoinDecision { decision, reply })
            .ok()?;
        tokio::time::timeout(WORKER_ACK_WAIT, inbox)
            .await
            .ok()?
            .ok()
    }
}

impl<S: RoomPersistence, H: RoomWrites> GuildRoomWorker<S, H> {
    /// Raise a request for every member who has newly entered a private
    /// room's Join channel. Runs on every reconcile; cheap when no room is
    /// private.
    pub(super) fn scan_join_entries(&mut self) {
        if self.halted {
            return;
        }
        let joins: HashMap<Snowflake, Snowflake> = self
            .privacy
            .iter()
            .filter(|(_, state)| state.private)
            .filter_map(|(room, _)| self.join_channel_of(*room).map(|join| (join, *room)))
            .collect();
        if joins.is_empty() {
            self.join.entries.clear();
            return;
        }
        let mut entrants = Vec::new();
        {
            let live = self.live.read_state();
            if !live.ready {
                return;
            }
            let mut present = HashSet::new();
            for (member, state) in &live.members {
                let Some(join) = state
                    .channel_id
                    .filter(|channel| joins.contains_key(channel))
                else {
                    continue;
                };
                // Unknown identity counts as human; only a known bot is skipped.
                if state.bot == Some(true) {
                    continue;
                }
                present.insert((join, *member));
                let fresh = match self.join.entries.get(&(join, *member)) {
                    None => true,
                    // A snapshot rebuild resets every transition to 0: that is
                    // the same stay, not a new entry.
                    Some(seen) => *seen != state.transition && state.transition != 0,
                };
                if fresh {
                    entrants.push((joins[&join], join, *member, state.transition));
                }
            }
            // Members who left forget their entry, so coming back counts.
            self.join.entries.retain(|key, _| present.contains(key));
        }
        // Anyone who left without an answer takes their request with them.
        // This runs before new raises, so a member who left and came back
        // between ticks asks again fresh instead of re-finding a dead request.
        self.withdraw_left_join_requests(&joins);
        entrants.sort_unstable();
        for (room, join, member, transition) in entrants {
            self.join.entries.insert((join, member), transition);
            self.raise_join_request(room, join, member);
        }
    }

    /// Withdraw every still-pending request whose member is no longer in the
    /// room's Join channel, retiring its prompt. Coming back raises a fresh
    /// request through the normal entry path.
    fn withdraw_left_join_requests(&mut self, joins: &HashMap<Snowflake, Snowflake>) {
        let mut left = Vec::new();
        {
            let live = self.live.read_state();
            if !live.ready {
                return;
            }
            for (join, room) in joins {
                let Some(state) = self.privacy.get(room) else {
                    continue;
                };
                if !state.private {
                    continue;
                }
                for request in state.pending.values() {
                    let member = request.member_id.0;
                    let still_waiting = live
                        .members
                        .get(&member)
                        .is_some_and(|presence| presence.channel_id == Some(*join));
                    if !still_waiting {
                        left.push((*room, member, request.id.0));
                    }
                }
            }
        }
        left.sort_unstable();
        for (room, member, request_id) in left {
            let Some(state) = self.privacy.get(&room).cloned() else {
                continue;
            };
            // Deny-as-owner is the core's only request removal and carries no
            // effects; the worker records it as the withdrawal it was.
            if let Ok(plan) =
                state.decide(state.owner_id, RequestId(request_id), JoinDecision::Deny)
            {
                self.privacy.insert(room, plan.room);
                self.record_join_resolution(
                    room,
                    request_id,
                    JoinResolution::Withdrawn { member, left: true },
                );
                self.retire_join_prompt(room, request_id);
            }
        }
    }

    /// Run the core's entry decision for one member and queue the owner's
    /// prompt when it raised a request.
    fn raise_join_request(&mut self, room: Snowflake, join: Snowflake, member: Snowflake) {
        self.join_owner_changed(room);
        let Some(state) = self.privacy.get(&room).cloned() else {
            return;
        };
        let occupants: Vec<MemberId> = self
            .live
            .read_state()
            .occupants(room)
            .into_iter()
            .map(MemberId)
            .collect();
        match state.enter_join_channel(ChannelId(join), MemberId(member), &occupants) {
            Ok(entry) => {
                self.privacy.insert(room, entry.plan.room);
                if let EntryOutcome::Raised(request) = entry.outcome {
                    self.queue.enqueue(
                        self.live.guild_id,
                        RoomAction::AskJoinOwner {
                            room_channel_id: room,
                            member_id: request.member_id.0,
                            request_id: request.id.0,
                        },
                    );
                }
            }
            Err(error) => warn!(channel_id = room, %error, "voice join entry refused"),
        }
    }

    /// Apply one Approve / Deny / Block press. Authorization is the room's
    /// current owner, checked here on every press: a button carries only the
    /// room and request ids, so a stale press from a previous owner, or for a
    /// request that was answered or withdrawn, is refused and changes nothing.
    pub(super) fn apply_join_decision(&mut self, command: JoinDecisionCommand) -> JoinReply {
        let JoinDecisionCommand { actor_id, click } = command;
        if self.halted {
            return JoinReply::Refused(PAUSED.to_owned());
        }
        let bot_permissions = {
            let live = self.live.read_state();
            if !live.ready {
                return JoinReply::Refused(WARMING.to_owned());
            }
            live.permissions(self.live.guild_id, click.room_id)
        };
        if !self.rooms.contains_key(&click.room_id) {
            return JoinReply::Refused(ROOM_GONE.to_owned());
        }
        if click.epoch != Some(self.join.epoch) {
            // Before any state change: an earlier worker's buttons stay dead,
            // and each side learns why instead of the bare "no longer pending".
            return self.refuse_stale_join(
                click.room_id,
                click.request_id,
                actor_id,
                StaleBecause::Restarted {
                    legacy: click.epoch.is_none(),
                },
            );
        }
        self.join_owner_changed(click.room_id);
        let Some(state) = self.privacy.get(&click.room_id).cloned() else {
            return self.refuse_stale_join(
                click.room_id,
                click.request_id,
                actor_id,
                StaleBecause::Unknown,
            );
        };
        let request = state
            .pending
            .values()
            .find(|request| request.id.0 == click.request_id)
            .copied();
        let Some(request) = request else {
            let because = match self.join.resolved.get(&(click.room_id, click.request_id)) {
                Some(JoinResolution::Answered { decision, .. }) => {
                    StaleBecause::Answered(*decision)
                }
                Some(JoinResolution::Withdrawn { member, left }) => StaleBecause::Withdrawn {
                    member: *member,
                    left: *left,
                },
                None => StaleBecause::Unknown,
            };
            return self.refuse_stale_join(click.room_id, click.request_id, actor_id, because);
        };
        let member = request.member_id.0;
        if actor_id == state.owner_id.0
            && click.decision == JoinDecision::Approve
            && !self.member_in_join(click.room_id, member)
        {
            // They left before the owner answered: withdraw the request
            // instead of claiming a move that cannot land.
            match state.decide(
                state.owner_id,
                RequestId(click.request_id),
                JoinDecision::Deny,
            ) {
                Ok(plan) => {
                    self.privacy.insert(click.room_id, plan.room);
                    self.record_join_resolution(
                        click.room_id,
                        click.request_id,
                        JoinResolution::Withdrawn { member, left: true },
                    );
                    self.join.prompts.remove(&(click.room_id, click.request_id));
                    return JoinReply::Decided(format!(
                        "Not approved: <@{member}> already left the Join channel, so there is \
                         no one to move. Ask them to rejoin to ask again."
                    ));
                }
                Err(_) => return JoinReply::Refused(NOT_PENDING.to_owned()),
            }
        }
        let plan = match state.decide(
            MemberId(actor_id),
            RequestId(click.request_id),
            click.decision,
        ) {
            Ok(plan) => plan,
            Err(PrivacyError::NotOwner) => return JoinReply::Refused(NOT_OWNER.to_owned()),
            Err(PrivacyError::NotPrivate | PrivacyError::RequestNotPending) => {
                return JoinReply::Refused(NOT_PENDING.to_owned());
            }
            Err(_) => return JoinReply::Refused(CORRUPT.to_owned()),
        };
        if click.decision == JoinDecision::Approve {
            if !can_edit_overwrites(bot_permissions) {
                return JoinReply::Refused(NEEDS_MANAGE_ROLES.to_owned());
            }
            // A vote-kick leaves a member-scoped Connect deny on the room.
            // Approving would overwrite it, so the owner cannot undo a vote.
            if self.member_denied_connect(click.room_id, member) {
                return JoinReply::Refused(format!(
                    "<@{member}> was removed from this room by a vote, so I can't let them back \
                     in. You can still deny or block them."
                ));
            }
        }
        self.privacy.insert(click.room_id, plan.room);
        self.record_join_resolution(
            click.room_id,
            click.request_id,
            JoinResolution::Answered {
                decision: click.decision,
                member,
            },
        );
        self.join.prompts.remove(&(click.room_id, click.request_id));
        match click.decision {
            JoinDecision::Approve => {
                self.queue.enqueue(
                    self.live.guild_id,
                    RoomAction::ApproveJoin {
                        room_channel_id: click.room_id,
                        member_id: member,
                    },
                );
                JoinReply::Decided(format!(
                    "Approved: <@{member}> is being let in and moved to this room."
                ))
            }
            JoinDecision::Deny => {
                JoinReply::Decided(format!("Denied: <@{member}> was turned away."))
            }
            JoinDecision::Block => {
                self.privacy_dirty.insert(click.room_id);
                self.queue.enqueue(
                    self.live.guild_id,
                    RoomAction::SavePrivacy {
                        channel_id: click.room_id,
                    },
                );
                JoinReply::Decided(format!(
                    "Blocked: <@{member}> can no longer ask to join this room."
                ))
            }
        }
    }

    /// Whether the room carries a member-scoped Connect deny for `member`.
    fn member_denied_connect(&self, room: Snowflake, member: Snowflake) -> bool {
        self.live_overwrites(room).is_some_and(|overwrites| {
            overwrites.iter().any(|overwrite| {
                overwrite.kind == PermissionOverwriteType::Member
                    && overwrite.id.get() == member
                    && overwrite.deny.contains(Permissions::CONNECT)
            })
        })
    }

    /// Whether `member` currently sits in `room`'s Join channel.
    fn member_in_join(&self, room: Snowflake, member: Snowflake) -> bool {
        let Some(join) = self.join_channel_of(room) else {
            return false;
        };
        self.live
            .read_state()
            .members
            .get(&member)
            .is_some_and(|state| state.channel_id == Some(join))
    }

    /// Remember how a request ended for later stale presses, keeping only
    /// the 32 newest reasons per room.
    fn record_join_resolution(
        &mut self,
        room: Snowflake,
        request_id: u64,
        resolution: JoinResolution,
    ) {
        self.join.resolved.insert((room, request_id), resolution);
        let mut ids: Vec<u64> = self
            .join
            .resolved
            .keys()
            .filter_map(|(known, id)| (*known == room).then_some(*id))
            .collect();
        if ids.len() > 64 {
            ids.sort_unstable();
            for id in ids.iter().take(ids.len() - 32) {
                self.join.resolved.remove(&(room, *id));
            }
        }
    }

    /// Refuse a press that found no live request, with copy per side: the
    /// owner learns the request is gone and why, the requester learns to
    /// leave and rejoin to ask again, and anyone else gets the standing
    /// owner-only refusal. Changes nothing.
    fn refuse_stale_join(
        &self,
        room: Snowflake,
        request_id: u64,
        actor_id: Snowflake,
        because: StaleBecause,
    ) -> JoinReply {
        let owner = self.rooms.get(&room).map(|room| room.owner_id);
        // After a restart the numeric counter starts over, so the stale id
        // cannot name the requester: anyone still waiting for this room, or
        // still sitting in its Join channel, is on the requester side.
        let requester = if matches!(because, StaleBecause::Restarted { .. }) {
            let waiting = self.privacy.get(&room).is_some_and(|state| {
                state
                    .pending
                    .values()
                    .any(|request| request.member_id.0 == actor_id)
            }) || self.member_in_join(room, actor_id);
            waiting.then_some(actor_id)
        } else {
            self.privacy
                .get(&room)
                .and_then(|state| {
                    state
                        .pending
                        .values()
                        .find(|request| request.id.0 == request_id)
                        .map(|request| request.member_id.0)
                })
                .or_else(|| {
                    self.join
                        .resolved
                        .get(&(room, request_id))
                        .map(|resolution| match resolution {
                            JoinResolution::Answered { member, .. }
                            | JoinResolution::Withdrawn { member, .. } => *member,
                        })
                })
        };
        if Some(actor_id) == owner {
            let text = match because {
                StaleBecause::Answered(decision) => format!(
                    "That join request is no longer pending \u{2014} it was already {}.",
                    match decision {
                        JoinDecision::Approve => "approved",
                        JoinDecision::Deny => "denied",
                        JoinDecision::Block => "blocked",
                    }
                ),
                StaleBecause::Withdrawn { member, left } => {
                    if left {
                        format!(
                            "That join request is no longer pending \u{2014} <@{member}> left the Join \
                             channel, so it was withdrawn. Ask them to rejoin to ask again."
                        )
                    } else {
                        WITHDRAWN_COPY.to_owned()
                    }
                }
                StaleBecause::Restarted { legacy: true } => {
                    "Those join buttons expired, so that request is no longer pending. If they \
                     are still waiting, a fresh prompt with new buttons is on its way \u{2014} \
                     answer that one."
                        .to_owned()
                }
                StaleBecause::Restarted { legacy: false } => {
                    "Those join buttons restarted with the bot, so that request is no longer \
                     pending. If they are still waiting, a fresh prompt with new buttons is on \
                     its way \u{2014} answer that one."
                        .to_owned()
                }
                StaleBecause::Unknown => NOT_PENDING.to_owned(),
            };
            return JoinReply::Refused(text);
        }
        if Some(actor_id) == requester {
            // A retired request (transfer, `/public`) leaves nothing to
            // rejoin for: the member is either still waiting or the room is
            // public now.
            if matches!(because, StaleBecause::Withdrawn { left: false, .. }) {
                return JoinReply::Refused(WITHDRAWN_COPY.to_owned());
            }
            return JoinReply::Refused(REJOIN_COPY.to_owned());
        }
        JoinReply::Refused(NOT_OWNER.to_owned())
    }

    /// The room has a new owner: requests raised to the previous owner are
    /// withdrawn (their buttons retire) and everyone now waiting in the Join
    /// channel is asked again, of the new owner. Privacy, grants and the block
    /// list are kept. The Join channel keeps the name Discord holds.
    pub(super) fn join_owner_changed(&mut self, room: Snowflake) {
        let Some(owner) = self.rooms.get(&room).map(|room| room.owner_id) else {
            return;
        };
        let Some(state) = self.privacy.get(&room).cloned() else {
            return;
        };
        if state.owner_id == MemberId(owner) {
            return;
        }
        let plan = match state.set_owner(MemberId(owner), &state.owner_display) {
            Ok(plan) => plan,
            Err(error) => {
                warn!(channel_id = room, %error, "voice join owner change refused");
                return;
            }
        };
        let mut next = plan.room;
        // Renaming the Join channel for the new owner is not this slice's
        // write: keep recording the name Discord holds.
        next.join_channel = state.join_channel.clone();
        self.privacy.insert(room, next);
        self.enqueue_join_effects(room, &plan.effects);
        if let Some(JoinChannel::Created { id, .. }) = &state.join_channel {
            let join = id.0;
            self.join.entries.retain(|(channel, _), _| *channel != join);
        }
    }

    /// Queue the Discord work of a privacy plan that touches join requests:
    /// take approved members' Connect allow back and retire withdrawn
    /// requests' buttons. Other effects belong to their own paths.
    pub(super) fn enqueue_join_effects(&mut self, room: Snowflake, effects: &[PrivacyEffect]) {
        for effect in effects {
            match effect {
                PrivacyEffect::RevokeConnect { member_id, .. } => {
                    self.queue.enqueue(
                        self.live.guild_id,
                        RoomAction::RevokeJoinAccess {
                            room_channel_id: room,
                            member_id: member_id.0,
                        },
                    );
                }
                PrivacyEffect::WithdrawRequest { request } => {
                    // Retired by the worker (owner transfer, `/public`), not
                    // by a leave: the stale copy must stay neutral.
                    self.record_join_resolution(
                        room,
                        request.id.0,
                        JoinResolution::Withdrawn {
                            member: request.member_id.0,
                            left: false,
                        },
                    );
                    self.retire_join_prompt(room, request.id.0);
                }
                _ => {}
            }
        }
    }

    fn retire_join_prompt(&mut self, room: Snowflake, request_id: u64) {
        if let Some(message) = self.join.prompts.remove(&(room, request_id)) {
            self.queue.enqueue(
                self.live.guild_id,
                RoomAction::RetireJoinPrompt {
                    room_channel_id: room,
                    message_id: message.message_id,
                },
            );
        }
    }

    /// The room is being forgotten: its prompts live in the room's chat and go
    /// with the channel, so only the bookkeeping is dropped, along with what
    /// the scan remembered about its Join channel.
    pub(super) fn forget_join_requests(&mut self, room: Snowflake) {
        self.join.prompts.retain(|(channel, _), _| *channel != room);
        self.join
            .resolved
            .retain(|(channel, _), _| *channel != room);
        if let Some(join) = self.join_channel_of(room) {
            self.join.entries.retain(|(channel, _), _| *channel != join);
        }
    }

    /// Route one join-request write from `dispatch_one`.
    pub(super) async fn dispatch_join(
        &mut self,
        action: QueuedAction,
        now_ms: u64,
        started: tokio::time::Instant,
    ) {
        match action.action.clone() {
            RoomAction::AskJoinOwner {
                room_channel_id,
                member_id,
                request_id,
            } => {
                self.dispatch_ask_owner(
                    action,
                    room_channel_id,
                    member_id,
                    request_id,
                    now_ms,
                    started,
                )
                .await;
            }
            RoomAction::ApproveJoin {
                room_channel_id,
                member_id,
            } => {
                self.dispatch_approve(action, room_channel_id, member_id, now_ms, started)
                    .await;
            }
            RoomAction::RevokeJoinAccess {
                room_channel_id,
                member_id,
            } => {
                self.dispatch_revoke(action, room_channel_id, member_id, now_ms, started)
                    .await;
            }
            RoomAction::RetireJoinPrompt {
                room_channel_id,
                message_id,
            } => {
                self.dispatch_retire(
                    action,
                    MessageRef {
                        channel_id: room_channel_id,
                        message_id,
                    },
                    now_ms,
                    started,
                )
                .await;
            }
            _ => {
                self.queue.mark_succeeded(&action);
            }
        }
    }

    /// Post the owner's prompt in the room's own chat.
    async fn dispatch_ask_owner(
        &mut self,
        action: QueuedAction,
        room: Snowflake,
        member: Snowflake,
        request_id: u64,
        now_ms: u64,
        started: tokio::time::Instant,
    ) {
        // Answered, withdrawn or forgotten while this waited: post nothing.
        let still_pending = self.privacy.get(&room).is_some_and(|state| {
            state
                .pending
                .get(&MemberId(member))
                .is_some_and(|request| request.id.0 == request_id)
        });
        let Some(owner) = self.rooms.get(&room).map(|room| room.owner_id) else {
            self.queue.mark_succeeded(&action);
            return;
        };
        if !still_pending {
            self.queue.mark_succeeded(&action);
            return;
        }
        let (content, components) =
            prompt_message(owner, member, room, request_id, self.join.epoch);
        let result = self
            .http
            .send_component_message(room, &content, Some(owner), &components)
            .await;
        match result {
            Ok(message) => {
                self.join.prompts.insert((room, request_id), message);
                self.queue.mark_succeeded(&action);
            }
            Err(RoomHttpError::RateLimited { retry_after_ms, .. }) => {
                self.queue.mark_rate_limited(
                    self.live.guild_id,
                    retry_after_ms,
                    elapsed_ms(now_ms, started),
                    action,
                );
            }
            Err(RoomHttpError::UnknownOutcome) => {
                // The post may have landed. A retry can only add a second set
                // of buttons for the same request, which answers once.
                self.mark_failed_observed(
                    action,
                    "Discord join prompt outcome unknown".to_owned(),
                    elapsed_ms(now_ms, started),
                );
            }
            Err(error) => {
                // The owner cannot be asked (the bot cannot post in the room's
                // chat): do not leave the request pending behind buttons nobody
                // got. The failure shows in `/setup`; the member can ask again
                // by coming back.
                self.drop_unreachable_request(room, request_id);
                self.complete_error(action, room, error);
            }
        }
    }

    /// Forget a request whose owner could not be reached, so it does not sit
    /// pending behind buttons that were never delivered.
    fn drop_unreachable_request(&mut self, room: Snowflake, request_id: u64) {
        let Some(state) = self.privacy.get(&room).cloned() else {
            return;
        };
        let member = state
            .pending
            .values()
            .find(|request| request.id.0 == request_id)
            .map(|request| request.member_id.0);
        if let Ok(plan) = state.decide(state.owner_id, RequestId(request_id), JoinDecision::Deny) {
            self.privacy.insert(room, plan.room);
            if let Some(member) = member {
                self.record_join_resolution(
                    room,
                    request_id,
                    JoinResolution::Answered {
                        decision: JoinDecision::Deny,
                        member,
                    },
                );
            }
        }
    }

    /// Give an approved member Connect on the room only, then move them in
    /// from the Join channel when they are still there.
    async fn dispatch_approve(
        &mut self,
        action: QueuedAction,
        room: Snowflake,
        member: Snowflake,
        now_ms: u64,
        started: tokio::time::Instant,
    ) {
        let granted = self
            .privacy
            .get(&room)
            .is_some_and(|state| state.private && state.granted.contains(&MemberId(member)));
        if !self.rooms.contains_key(&room) || !granted {
            // Gone, made public meanwhile or never granted: nothing to write.
            self.queue.mark_succeeded(&action);
            return;
        }
        let Some(snapshot) = self.live.overwrite_snapshot(room) else {
            // Rate limits do not consume attempts, so attempts == 0 does not
            // prove the grant was unsent. Only the store can rule out a witness.
            let grants = match self.store.join_grants(self.live.guild_id).await {
                Ok(grants) => grants,
                Err(error) => {
                    self.join_grant_store_failed(action, room, error, now_ms, started);
                    return;
                }
            };
            if grants
                .get(&room)
                .is_some_and(|members| members.contains(&member))
            {
                // A witnessed PUT may already have landed: keep the claim and
                // witness, and retry from fresh overwrite evidence.
                self.mark_failed_observed(
                    action,
                    "join approval overwrite evidence unavailable".to_owned(),
                    elapsed_ms(now_ms, started),
                );
            } else {
                // No witness exists, so forget this unpersisted approval and
                // let the member request access again once evidence returns.
                self.unwind_grant(room, member);
                self.queue.mark_succeeded(&action);
            }
            return;
        };
        let existing = snapshot.overwrites.iter().copied().find(|overwrite| {
            overwrite.kind == PermissionOverwriteType::Member && overwrite.id.get() == member
        });
        let (allow, deny) = existing
            .map_or((Permissions::empty(), Permissions::empty()), |entry| {
                (entry.allow, entry.deny)
            });
        if deny.contains(Permissions::CONNECT) {
            // A vote removed this member after the click: leave the deny alone.
            self.unwind_grant(room, member);
            self.queue.mark_succeeded(&action);
            return;
        }
        // A pre-existing witness may cover an earlier ambiguous PUT. Only
        // this call's fresh insert can be unwound by a definitive PUT refusal.
        let mut retain_grant = match self.persist_join_grant(room, member).await {
            Ok(JoinGrantIntent::Fresh) => false,
            Ok(JoinGrantIntent::Retained) => true,
            Ok(JoinGrantIntent::RoomMissing) => {
                // The room row is gone: nothing can hold the grant.
                self.unwind_grant(room, member);
                self.queue.mark_succeeded(&action);
                return;
            }
            Err(error) => {
                self.join_grant_store_failed(action, room, error, now_ms, started);
                return;
            }
        };
        let grant = PermissionOverwrite {
            allow: (allow | Permissions::CONNECT) & !Permissions::MANAGE_ROLES,
            deny,
            id: Id::new(member),
            kind: PermissionOverwriteType::Member,
        };
        let next = private_runtime::with_overwrite(&snapshot.overwrites, &grant);
        let guard =
            self.live
                .overwrite_guard(room, snapshot.generation, snapshot.overwrites.clone());
        let result = match self.http.put_overwrite(room, grant, guard).await {
            Ok(()) => {
                // Even if newer evidence prevents projection, the PUT landed:
                // retain its durable witness, but do not move on stale evidence.
                retain_grant = true;
                if self.live.advance_overwrites(
                    room,
                    snapshot.generation,
                    &snapshot.overwrites,
                    &next,
                ) {
                    match self.move_in_from_join(room, member).await {
                        Ok(JoinMoveOutcome::Moved) => Ok(()),
                        Ok(JoinMoveOutcome::NobodyLeft) => {
                            // The grant landed but they left before the move:
                            // the press claimed movement, so say what happened.
                            self.follow_up_join_left(room, member).await;
                            Ok(())
                        }
                        Err(error) => Err((ApprovalWrite::Move, error)),
                    }
                } else {
                    Err((ApprovalWrite::Grant, RoomHttpError::Cancelled))
                }
            }
            Err(error) => Err((ApprovalWrite::Grant, error)),
        };
        match result {
            Ok(()) => {
                self.queue.mark_succeeded(&action);
            }
            Err((_, RoomHttpError::RateLimited { retry_after_ms, .. })) => {
                self.queue.mark_rate_limited(
                    self.live.guild_id,
                    retry_after_ms,
                    elapsed_ms(now_ms, started),
                    action,
                );
            }
            Err((_, RoomHttpError::UnknownOutcome)) => {
                // The grant is a whole-entry PUT and the move is idempotent.
                self.mark_failed_observed(
                    action,
                    "Discord join approval outcome unknown".to_owned(),
                    elapsed_ms(now_ms, started),
                );
            }
            Err((write, error)) => {
                // A fresh intent whose PUT was refused can be forgotten. A
                // retained witness cannot: this refusal says nothing about an
                // earlier attempt. A successful PUT also stays recorded when
                // only the move failed, so `/public` can take the access back.
                if !retain_grant {
                    match self.retire_join_grant(room, member).await {
                        Ok(()) => self.unwind_grant(room, member),
                        Err(store_error) => {
                            self.join_grant_store_failed(
                                action,
                                room,
                                store_error,
                                now_ms,
                                started,
                            );
                            return;
                        }
                    }
                }
                if write == ApprovalWrite::Move {
                    // The press claimed movement and the grant stands: the
                    // owner gets the refusal plus the recovery, on top of the
                    // `/setup` failure line below.
                    self.follow_up_join_move_refused(room, member).await;
                }
                self.complete_error(action, room, error);
            }
        }
    }

    /// Tell the owner an approved member kept their access but left before
    /// the move. Best-effort: the approval itself already succeeded.
    async fn follow_up_join_left(&self, room: Snowflake, member: Snowflake) {
        let Some(owner) = self.rooms.get(&room).map(|room| room.owner_id) else {
            return;
        };
        let _ = self
            .http
            .send_component_message(
                room,
                &format!(
                    "Approved <@{member}> keeps their access, but they already left the Join \
                     channel, so I could not move them in. Ask them to rejoin if they still \
                     want in."
                ),
                Some(owner),
                &[],
            )
            .await;
    }

    /// Tell the owner Discord refused the move. Best-effort: the grant and
    /// the `/setup` failure line already record the rest.
    async fn follow_up_join_move_refused(&self, room: Snowflake, member: Snowflake) {
        let Some(owner) = self.rooms.get(&room).map(|room| room.owner_id) else {
            return;
        };
        let _ = self
            .http
            .send_component_message(
                room,
                &format!(
                    "I couldn't move <@{member}> into this room \u{2014} Discord refused the \
                     move. They keep their access; ask them to rejoin to try again."
                ),
                Some(owner),
                &[],
            )
            .await;
    }

    /// Move the member into the room, but only out of this room's Join
    /// channel: a member who went elsewhere is never pulled away from it.
    async fn move_in_from_join(
        &mut self,
        room: Snowflake,
        member: Snowflake,
    ) -> Result<JoinMoveOutcome, RoomHttpError> {
        let Some(join) = self.join_channel_of(room) else {
            return Ok(JoinMoveOutcome::NobodyLeft);
        };
        let in_join = self
            .live
            .read_state()
            .members
            .get(&member)
            .is_some_and(|state| state.channel_id == Some(join));
        if !in_join {
            return Ok(JoinMoveOutcome::NobodyLeft);
        }
        match self
            .http
            .move_member(
                self.live.guild_id,
                member,
                room,
                self.live.member_in_room_guard(join, member),
            )
            .await
        {
            Ok(()) => Ok(JoinMoveOutcome::Moved),
            // Left the Join channel since the grant landed, or is not in voice
            // at all: they hold the access and can connect themselves.
            Err(RoomHttpError::Cancelled | RoomHttpError::NotFound)
            | Err(RoomHttpError::Rejected { code: 40032, .. }) => Ok(JoinMoveOutcome::NobodyLeft),
            Err(error) => Err(error),
        }
    }

    /// Stop recording an approval that Discord does not hold.
    fn unwind_grant(&mut self, room: Snowflake, member: Snowflake) {
        if let Some(state) = self.privacy.get_mut(&room) {
            state.granted.remove(&MemberId(member));
        }
    }

    /// Record the approval's intent before the grant PUT, retaining the
    /// distinction between a fresh intent and an earlier access obligation.
    async fn persist_join_grant(
        &mut self,
        room: Snowflake,
        member: Snowflake,
    ) -> Result<JoinGrantIntent, StoreError> {
        self.store
            .save_join_grant(self.live.guild_id, room, member)
            .await
    }

    /// Retire the witness after a safe revoke (or a fresh intent's refused PUT).
    /// Idempotent: retiring an absent grant is success.
    async fn retire_join_grant(
        &mut self,
        room: Snowflake,
        member: Snowflake,
    ) -> Result<(), StoreError> {
        self.store
            .remove_join_grant(self.live.guild_id, room, member)
            .await
    }

    /// Release `action` after a failed grant-store write: retry through the
    /// queue budget, or halt when the credential was refused.
    fn join_grant_store_failed(
        &mut self,
        action: QueuedAction,
        room: Snowflake,
        error: StoreError,
        now_ms: u64,
        started: tokio::time::Instant,
    ) {
        self.record(LifecycleFailure::Persistence {
            channel_id: Some(room),
            error,
        });
        if error == StoreError::CredentialRefused {
            self.halted = true;
            self.queue.mark_succeeded(&action);
        } else {
            self.mark_failed_observed(
                action,
                "voice-room persistence unavailable".to_owned(),
                elapsed_ms(now_ms, started),
            );
        }
    }

    /// Take an approved member's Connect allow back after `/public`. Only the
    /// approval's Connect bit moves: every other allow/deny bit the member
    /// already holds on the room is carried over, because the write replaces
    /// the whole entry. A vote-kick deny is never lifted here (approvals can
    /// no longer be granted over one). The witness is retired only after the
    /// revoke lands; a refused or unknown revoke keeps it so revocation can
    /// continue after a restart.
    async fn dispatch_revoke(
        &mut self,
        action: QueuedAction,
        room: Snowflake,
        member: Snowflake,
        now_ms: u64,
        started: tokio::time::Instant,
    ) {
        // Approved again since (the room went private again): keep the access.
        let regranted = self
            .privacy
            .get(&room)
            .is_some_and(|state| state.granted.contains(&MemberId(member)));
        if !self.rooms.contains_key(&room) || regranted {
            self.queue.mark_succeeded(&action);
            return;
        }
        let Some(snapshot) = self.live.overwrite_snapshot(room) else {
            // Keep the witness and retry from fresh authoritative evidence.
            self.mark_failed_observed(
                action,
                "join revoke overwrite evidence unavailable".to_owned(),
                elapsed_ms(now_ms, started),
            );
            return;
        };
        let existing = snapshot.overwrites.iter().copied().find(|overwrite| {
            overwrite.kind == PermissionOverwriteType::Member && overwrite.id.get() == member
        });
        let Some(existing) = existing else {
            // Nothing to take back: Discord holds no overwrite, so the
            // witness can retire.
            match self.retire_join_grant(room, member).await {
                Ok(()) => {
                    self.queue.mark_succeeded(&action);
                }
                Err(error) => {
                    self.join_grant_store_failed(action, room, error, now_ms, started);
                }
            }
            return;
        };
        let remaining = existing.allow & !Permissions::CONNECT;
        let guard =
            self.live
                .overwrite_guard(room, snapshot.generation, snapshot.overwrites.clone());
        let (written, next) = if remaining.is_empty() && existing.deny.is_empty() {
            let next = snapshot
                .overwrites
                .iter()
                .copied()
                .filter(|entry| {
                    !(entry.kind == PermissionOverwriteType::Member && entry.id.get() == member)
                })
                .collect::<Vec<_>>();
            (self.http.delete_overwrite(room, member, guard).await, next)
        } else {
            let kept = PermissionOverwrite {
                allow: remaining,
                ..existing
            };
            let next = private_runtime::with_overwrite(&snapshot.overwrites, &kept);
            (self.http.put_overwrite(room, kept, guard).await, next)
        };
        let result = written.and_then(|()| {
            if self
                .live
                .advance_overwrites(room, snapshot.generation, &snapshot.overwrites, &next)
            {
                Ok(())
            } else {
                Err(RoomHttpError::Cancelled)
            }
        });
        match result {
            Ok(()) => match self.retire_join_grant(room, member).await {
                Ok(()) => {
                    self.queue.mark_succeeded(&action);
                }
                Err(error) => {
                    self.join_grant_store_failed(action, room, error, now_ms, started);
                }
            },
            Err(RoomHttpError::RateLimited { retry_after_ms, .. }) => {
                self.queue.mark_rate_limited(
                    self.live.guild_id,
                    retry_after_ms,
                    elapsed_ms(now_ms, started),
                    action,
                );
            }
            Err(RoomHttpError::UnknownOutcome) => {
                self.mark_failed_observed(
                    action,
                    "Discord join revoke outcome unknown".to_owned(),
                    elapsed_ms(now_ms, started),
                );
            }
            Err(RoomHttpError::Cancelled) => {
                // The snapshot went stale; replan the revoke on the next attempt.
                self.mark_failed_observed(
                    action,
                    "join revoke planned from stale overwrites".to_owned(),
                    elapsed_ms(now_ms, started),
                );
            }
            Err(error) => self.complete_error(action, room, error),
        }
    }

    /// Take the buttons off a prompt whose request can no longer be answered.
    /// Cosmetic: a stale press is refused either way, so only a refused
    /// credential is worth recording.
    async fn dispatch_retire(
        &mut self,
        action: QueuedAction,
        message: MessageRef,
        now_ms: u64,
        started: tokio::time::Instant,
    ) {
        match self
            .http
            .edit_component_message(message, NOT_PENDING, &[])
            .await
        {
            Err(RoomHttpError::RateLimited { retry_after_ms, .. }) => {
                self.queue.mark_rate_limited(
                    self.live.guild_id,
                    retry_after_ms,
                    elapsed_ms(now_ms, started),
                    action,
                );
            }
            Err(RoomHttpError::UnknownOutcome) => {
                self.mark_failed_observed(
                    action,
                    "Discord join prompt edit outcome unknown".to_owned(),
                    elapsed_ms(now_ms, started),
                );
            }
            Err(RoomHttpError::Unauthorized) => {
                self.complete_error(action, message.channel_id, RoomHttpError::Unauthorized);
            }
            Ok(()) | Err(_) => {
                self.queue.mark_succeeded(&action);
            }
        }
    }
}

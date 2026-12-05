use std::{cell::Cell, time::Duration};

use tokio::{sync::watch, time::timeout};
use twilight_gateway::{
    Config, ConfigBuilder, Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt,
};
use twilight_model::gateway::payload::outgoing::UpdateVoiceState;
use twilight_model::id::{
    marker::{ChannelMarker, GuildMarker, UserMarker},
    Id,
};
use two_bot_core::Secret;

use crate::{
    voice,
    voice::{Frame, Join, Role},
    voice_state, Failure, Stats,
};

/// Ready, and the credentials for each join, must arrive within this time.
const JOIN_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How long Discord may take to confirm a leave.
const LEAVE_DEADLINE: Duration = Duration::from_secs(2);

const EVENTS: EventTypeFlags = EventTypeFlags::RESUMED
    .union(EventTypeFlags::READY)
    .union(EventTypeFlags::VOICE_STATE_UPDATE)
    .union(EventTypeFlags::VOICE_SERVER_UPDATE);

/// Install aws-lc-rs as the process-wide rustls provider, once.
///
/// `ConfigBuilder::new` builds Twilight's TLS connector, so the provider must
/// exist before it runs: with an ambiguous provider choice, construction would
/// panic ahead of any later install. A provider installed earlier is kept.
pub fn install_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

/// The shard settings: voice-state events only, on Discord's gateway.
/// Only unit tests route a shard elsewhere, through `play_with`.
pub fn config(token: &Secret<String>) -> ConfigBuilder {
    install_provider();
    ConfigBuilder::new(token.expose().clone(), Intents::GUILD_VOICE_STATES)
}

/// Play a finite sequence of already encoded 20 ms frames in one voice channel.
///
/// Every step is time-bounded; let the future finish. Dropping it after the
/// join skips the leave.
pub async fn play(
    token: &Secret<String>,
    guild: u64,
    channel: u64,
    opus: &[Vec<u8>],
    stats: &mut Stats,
) -> Result<usize, Failure> {
    play_with(config(token).build(), guild, channel, opus, stats).await
}

/// Join as the qualification listener (`Role::Listen`) for `player`'s audio until `stop` turns true.
pub async fn listen(
    token: &Secret<String>,
    guild: u64,
    channel: u64,
    stop: watch::Receiver<bool>,
    player: u64,
    stats: &mut Stats,
) -> Result<usize, Failure> {
    listen_with(config(token).build(), guild, channel, stop, player, stats).await
}

pub(crate) async fn listen_with(
    config: Config,
    guild: u64,
    channel: u64,
    stop: watch::Receiver<bool>,
    player: u64,
    stats: &mut Stats,
) -> Result<usize, Failure> {
    run_with(
        config,
        guild,
        channel,
        |_| Frame::End,
        stats,
        true,
        Role::Listen(stop, player),
    )
    .await
}

/// The shard, which must not be polled again once it has ended.
struct Link {
    shard: Shard,
    ended: bool,
}

impl Link {
    /// The next event. Any error fails the caller; `ended` marks the shard as closed for good.
    async fn next(&mut self) -> Result<Event, Failure> {
        if self.ended {
            return Err(Failure::Gateway);
        }
        match self.shard.next_event(EVENTS).await {
            Some(Ok(event)) => Ok(event),
            Some(Err(_)) => Err(Failure::Gateway),
            None => {
                self.ended = true;
                Err(Failure::Gateway)
            }
        }
    }
}

struct Target {
    guild: Id<GuildMarker>,
    channel: Id<ChannelMarker>,
    user: Id<UserMarker>,
    /// The listener joins undeafened (and muted) so Discord forwards it the player's audio.
    listening: bool,
}

impl Target {
    fn state(&self, channel: Option<Id<ChannelMarker>>) -> UpdateVoiceState {
        if self.listening {
            UpdateVoiceState::new(self.guild, channel, false, true)
        } else {
            voice_state(self.guild, channel)
        }
    }

    fn flags(&self, self_deaf: bool) -> bool {
        self_deaf != self.listening
    }

    fn own(&self, user: Id<UserMarker>, guild: Option<Id<GuildMarker>>) -> bool {
        user == self.user && guild == Some(self.guild)
    }
}

pub(crate) async fn play_with(
    config: Config,
    guild: u64,
    channel: u64,
    opus: &[Vec<u8>],
    stats: &mut Stats,
) -> Result<usize, Failure> {
    if opus.is_empty() {
        return Err(Failure::Config);
    }
    let next = |sent: usize| opus.get(sent).cloned().map_or(Frame::End, Frame::Audio);
    run(config, guild, channel, next, stats, true).await
}

pub async fn run(
    config: Config,
    guild: u64,
    channel: u64,
    next: impl FnMut(usize) -> Frame,
    stats: &mut Stats,
    replayable: bool,
) -> Result<usize, Failure> {
    run_with(config, guild, channel, next, stats, replayable, Role::Play).await
}

async fn run_with(
    config: Config,
    guild: u64,
    channel: u64,
    mut next: impl FnMut(usize) -> Frame,
    stats: &mut Stats,
    replayable: bool,
    role: Role,
) -> Result<usize, Failure> {
    let guild = Id::new_checked(guild).ok_or(Failure::Config)?;
    let channel = Id::new_checked(channel).ok_or(Failure::Config)?;
    let mut link = Link {
        shard: Shard::with_config(ShardId::ONE, config),
        ended: false,
    };
    let ready = async {
        loop {
            if let Event::Ready(ready) = link.next().await? {
                break Ok::<_, Failure>(ready.user.id);
            }
        }
    };
    let user = timeout(JOIN_DEADLINE, ready)
        .await
        .map_err(|_| Failure::Timeout)??;
    let target = Target {
        guild,
        channel,
        user,
        listening: matches!(role, Role::Listen(..)),
    };
    let mut retried = false;
    loop {
        if matches!(&role, Role::Listen(stop, _) if *stop.borrow()) {
            return Ok(0);
        }
        // Every attempt starts with one join and fresh credentials.
        link.shard.command(&target.state(Some(channel)));
        // Only an attempt whose credentials both arrived may be retried: after a
        // partial exchange, a late server update could pair with the next join.
        let (result, confirmed, paired) =
            match timeout(JOIN_DEADLINE, credentials(&mut link, &target)).await {
                Ok(Ok(join)) => {
                    let (result, confirmed) =
                        session(&mut link, &target, &join, &mut next, role.clone(), stats).await;
                    (result, confirmed, true)
                }
                Ok(Err(failure)) => (Err(failure), false, false),
                Err(_) => (Err(Failure::Timeout), false, false),
            };
        // Every exit after a join leaves; only a confirmed leave is evidence.
        let confirmed = confirmed || leave(&mut link, &target).await;
        // A failed attempt stays unobserved after a retry.
        stats.unobserved |= result.is_err() || !confirmed;
        let retryable = matches!(
            result,
            Err(Failure::Socket | Failure::Dave | Failure::Timeout)
        );
        if retryable && paired && confirmed && !retried && replayable {
            retried = true;
            continue;
        }
        return result;
    }
}

/// Wait for the bot's own self-deafened voice state in the channel and the guild's voice server.
async fn credentials(link: &mut Link, target: &Target) -> Result<Join, Failure> {
    let mut state = None;
    let mut server = None;
    loop {
        match link.next().await? {
            Event::VoiceStateUpdate(update) if target.own(update.user_id, update.guild_id) => {
                if update.channel_id != Some(target.channel) || !target.flags(update.self_deaf) {
                    return Err(Failure::Gateway);
                }
                state = Some(Secret::new(update.0.session_id));
            }
            // A null endpoint means the server went away; wait for the next one.
            Event::VoiceServerUpdate(update) if update.guild_id == target.guild => {
                server = update
                    .endpoint
                    .map(|endpoint| (endpoint, Secret::new(update.token)));
            }
            // A fresh gateway session must not pair with half the old credentials.
            Event::Ready(_) => return Err(Failure::Gateway),
            _ => {}
        }
        if let (Some(session), Some((endpoint, token))) = (&state, &server) {
            return Ok(Join {
                server: target.guild.get(),
                user: target.user.get(),
                channel: target.channel.get(),
                endpoint: endpoint.clone(),
                session: session.clone(),
                token: token.clone(),
            });
        }
    }
}

/// Run the voice session; also report whether Discord confirmed the leave.
async fn session(
    link: &mut Link,
    target: &Target,
    join: &Join,
    next: &mut impl FnMut(usize) -> Frame,
    role: Role,
    stats: &mut Stats,
) -> (Result<usize, Failure>, bool) {
    let sender = link.shard.sender();
    let leaving = Cell::new(false);
    let (left, departure) = tokio::sync::watch::channel(false);
    let mut play = Box::pin(voice::run(join, next, role, stats, departure, |rejoin| {
        leaving.set(!rejoin);
        let channel = rejoin.then_some(target.channel);
        sender
            .command(&target.state(channel))
            .map_err(|_| Failure::Gateway)
    }));
    let result = loop {
        tokio::select! {
            event = link.next() => match event {
                Ok(Event::VoiceStateUpdate(update)) if target.own(update.user_id, update.guild_id) => {
                    if leaving.get() && update.channel_id.is_none() {
                        let _ = left.send(true);
                    } else if update.channel_id != Some(target.channel) || !target.flags(update.self_deaf) {
                        break Err(Failure::Gateway);
                    }
                }
                Ok(Event::VoiceServerUpdate(update)) if update.guild_id == target.guild && !leaving.get() => {
                    break Err(Failure::Gateway);
                }
                // A resumed session keeps its voice state; only a pending leave is repeated.
                Ok(Event::Resumed) if leaving.get() => link.shard.command(&target.state(None)),
                // Without the gateway a move or undeafen would go unseen, so stop sending.
                // While leaving, no audio is sent and a resume repeats the leave.
                Ok(Event::GatewayClose(_)) if !leaving.get() => break Err(Failure::Gateway),
                Ok(Event::Ready(_)) | Err(_) => break Err(Failure::Gateway),
                Ok(_) => {}
            },
            result = play.as_mut() => break result,
        }
    };
    drop(play);
    let confirmed = *left.borrow();
    (result, confirmed)
}

/// Leave the channel and wait for Discord to confirm it. Polling the shard
/// also writes the queued leave before the gateway is released.
async fn leave(link: &mut Link, target: &Target) -> bool {
    link.shard.command(&target.state(None));
    let confirmed = async {
        loop {
            match link.next().await {
                Ok(Event::VoiceStateUpdate(update))
                    if target.own(update.user_id, update.guild_id)
                        && update.channel_id.is_none() =>
                {
                    return true;
                }
                // A new or resumed session may have lost the leave.
                Ok(Event::Ready(_) | Event::Resumed) => {
                    link.shard.command(&target.state(None));
                }
                Ok(_) => {}
                // Twilight reconnects after a recoverable error; an ended shard must not be polled.
                Err(_) if link.ended => return false,
                Err(_) => {}
            }
        }
    };
    timeout(LEAVE_DEADLINE, confirmed).await.unwrap_or(false)
}

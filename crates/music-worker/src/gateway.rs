use std::{cell::Cell, future::Future, time::Duration};

use futures_util::FutureExt;
use tokio::{
    sync::{oneshot, watch},
    time::{sleep, timeout},
};
use twilight_gateway::{
    Config, ConfigBuilder, Event, EventTypeFlags, Intents, Shard, ShardId, ShardState, StreamExt,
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
/// How long a lost connection may take to resume.
const RESUME_DEADLINE: Duration = Duration::from_secs(2);
/// How long Discord may take to confirm a leave.
const LEAVE_DEADLINE: Duration = Duration::from_secs(2);
/// Join commands one `play` call may send. The first join, one voice resume and
/// one retry draw on this one budget, so a flapping link cannot multiply joins.
const JOIN_BUDGET: u8 = 3;

const EVENTS: EventTypeFlags = EventTypeFlags::RESUMED
    .union(EventTypeFlags::GATEWAY_INVALIDATE_SESSION)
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
/// Every step is time-bounded and the call sends at most `JOIN_BUDGET` joins.
/// If the future is dropped after the join, its shard moves to a task on the
/// current runtime that still leaves. A runtime that ends with the call, like
/// the worker's `block_on`, cancels that task, so let the future finish. After
/// an unconfirmed leave, wait about two seconds before the next call for the
/// same bot and guild: the owner's late leave could pull the new session out.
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
        connect(config),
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

pub struct SignedIn {
    link: Link,
    user: Id<UserMarker>,
}

pub async fn connect(config: Config) -> Result<SignedIn, Failure> {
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
    Ok(SignedIn { link, user })
}

/// Sign in ahead of the first accepted command, so that command only has to join.
///
/// The bot shows as online meanwhile, so an unused head start ends after `JOIN_DEADLINE`.
/// Discord allows one sign-in every five seconds, and a resume is not a sign-in. So a connection
/// that is lost meanwhile resumes once, and the command signs in again only if that fails.
pub async fn standby(config: Config, accepted: oneshot::Receiver<()>) -> Result<SignedIn, Failure> {
    let accepted = accepted.shared();
    let early = async {
        let mut ready = connect(config.clone()).await.ok()?;
        let unused = sleep(JOIN_DEADLINE);
        tokio::pin!(unused);
        let mut resumed = false;
        loop {
            tokio::select! {
                biased;
                _ = ready.link.next() => {
                    if ready.link.shard.state() == ShardState::Active {
                        continue;
                    }
                    if resumed || !resume(&mut ready.link).await {
                        return None;
                    }
                    resumed = true;
                }
                _ = accepted.clone() => return Some(ready),
                () = &mut unused => return None,
            }
        }
    };
    let early = tokio::select! {
        biased;
        Err(_) = accepted.clone() => None,
        early = early => early,
    };
    accepted.await.map_err(|_| Failure::Gateway)?;
    match early {
        Some(ready) => Ok(ready),
        None => connect(config).await,
    }
}

/// Wait while Twilight reconnects and resumes. It drops a session that Discord calls invalid.
async fn resume(link: &mut Link) -> bool {
    let resumed = async {
        while !link.ended && link.shard.session().is_some() {
            if matches!(link.next().await, Ok(Event::Resumed)) {
                return true;
            }
        }
        false
    };
    timeout(RESUME_DEADLINE, resumed).await.unwrap_or(false)
}

#[derive(Clone, Copy)]
struct Target {
    guild: Id<GuildMarker>,
    channel: Id<ChannelMarker>,
    user: Id<UserMarker>,
    /// The listener joins undeafened (and muted) so Discord forwards it the player's audio.
    listening: bool,
}

/// The join commands a `play` call has left.
struct Joins(Cell<u8>);

impl Joins {
    fn left(&self) -> bool {
        self.0.get() > 0
    }

    fn spend(&self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// Owns the shard. Dropping it while the bot may be in the channel hands the
/// shard to a task that finishes the leave, so a cancelled `play` is not stranded in voice.
struct Owner {
    link: Option<Link>,
    /// Set from the first join until a leave is confirmed.
    joined: Option<Target>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        let (Some(mut link), Some(target)) = (self.link.take(), self.joined.take()) else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                leave(&mut link, &target).await;
            });
        }
    }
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
    run(connect(config), guild, channel, next, stats, true).await
}

pub async fn run(
    ready: impl Future<Output = Result<SignedIn, Failure>>,
    guild: u64,
    channel: u64,
    next: impl FnMut(usize) -> Frame,
    stats: &mut Stats,
    replayable: bool,
) -> Result<usize, Failure> {
    run_with(ready, guild, channel, next, stats, replayable, Role::Play).await
}

async fn run_with(
    ready: impl Future<Output = Result<SignedIn, Failure>>,
    guild: u64,
    channel: u64,
    mut next: impl FnMut(usize) -> Frame,
    stats: &mut Stats,
    replayable: bool,
    role: Role,
) -> Result<usize, Failure> {
    let guild = Id::new_checked(guild).ok_or(Failure::Config)?;
    let channel = Id::new_checked(channel).ok_or(Failure::Config)?;
    let ready = ready.await?;
    let mut owner = Owner {
        link: Some(ready.link),
        joined: None,
    };
    let Owner {
        link: Some(link),
        joined,
    } = &mut owner
    else {
        return Err(Failure::Gateway);
    };
    let target = Target {
        guild,
        channel,
        user: ready.user,
        listening: matches!(role, Role::Listen(..)),
    };
    let joins = Joins(Cell::new(JOIN_BUDGET));
    let mut retried = false;
    loop {
        if matches!(&role, Role::Listen(stop, _) if *stop.borrow()) {
            return Ok(0);
        }
        joins.spend();
        *joined = Some(target);
        link.shard.command(&target.state(Some(channel)));
        // Only an attempt whose credentials both arrived may be retried: after a
        // partial exchange, a late server update could pair with the next join.
        let (result, confirmed, paired) =
            match timeout(JOIN_DEADLINE, credentials(link, &target)).await {
                Ok(Ok(join)) => {
                    let (result, confirmed) =
                        session(link, &target, &join, &joins, &mut next, role.clone(), stats).await;
                    (result, confirmed, true)
                }
                Ok(Err(failure)) => (Err(failure), false, false),
                Err(_) => (Err(Failure::Timeout), false, false),
            };
        // Every exit after a join leaves; only a confirmed leave is evidence.
        // An unconfirmed leave gets one more try here: the drop task cannot be relied on, because
        // a caller's runtime that ends with this call cancels it.
        let confirmed = confirmed || leave(link, &target).await || leave(link, &target).await;
        if confirmed {
            *joined = None;
        }
        stats.unobserved |= result.is_err() || !confirmed;
        let retryable = matches!(
            result,
            Err(Failure::Socket | Failure::Dave | Failure::Timeout)
        );
        if retryable && paired && confirmed && !retried && replayable && joins.left() {
            retried = true;
            continue;
        }
        if !confirmed {
            tracing::warn!(outcome = ?result, "music leave unconfirmed");
        }
        return if confirmed {
            result
        } else {
            Err(Failure::Leave)
        };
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
    joins: &Joins,
    next: &mut impl FnMut(usize) -> Frame,
    role: Role,
    stats: &mut Stats,
) -> (Result<usize, Failure>, bool) {
    let sender = link.shard.sender();
    let leaving = Cell::new(false);
    let (left, departure) = tokio::sync::watch::channel(false);
    let mut play = Box::pin(voice::run(join, next, role, stats, departure, |rejoin| {
        if rejoin {
            if !joins.left() {
                return Err(Failure::Socket);
            }
            joins.spend();
        }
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

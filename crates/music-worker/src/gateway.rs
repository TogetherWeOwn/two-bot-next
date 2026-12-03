use std::time::Duration;

use tokio::time::timeout;
use twilight_gateway::{Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt};
use twilight_model::id::Id;
use two_bot_core::Secret;

use crate::{voice, voice::Join, voice_state, Failure, Stats};

/// Play a finite sequence of already encoded 20 ms frames in one voice channel.
pub async fn play(
    guild: u64,
    channel: u64,
    token: &Secret<String>,
    opus: &[Vec<u8>],
    stats: &mut Stats,
) -> Result<usize, Failure> {
    let guild_id = Id::new_checked(guild).ok_or(Failure::Config)?;
    let channel_id = Id::new_checked(channel).ok_or(Failure::Config)?;
    if opus.is_empty() {
        return Err(Failure::Config);
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut shard = Shard::new(
        ShardId::ONE,
        token.expose().clone(),
        Intents::GUILD_VOICE_STATES,
    );
    let events = EventTypeFlags::RESUMED
        | EventTypeFlags::READY
        | EventTypeFlags::VOICE_STATE_UPDATE
        | EventTypeFlags::VOICE_SERVER_UPDATE;
    let mut user = None;
    let mut state = None;
    let mut server = None;
    let mut retries = 0;
    loop {
        let event = shard
            .next_event(events)
            .await
            .ok_or(Failure::Gateway)?
            .map_err(|_| Failure::Gateway)?;
        match event {
            Event::Ready(ready) => {
                user = Some(ready.user.id);
                state = None;
                server = None;
                shard.command(&voice_state(guild_id, Some(channel_id)));
            }
            Event::Resumed => shard.command(&voice_state(guild_id, Some(channel_id))),
            Event::VoiceStateUpdate(update)
                if Some(update.user_id) == user && update.guild_id == Some(guild_id) =>
            {
                if update.channel_id == Some(channel_id) && update.self_deaf {
                    state = Some(Secret::new(update.0.session_id));
                } else if update.channel_id.is_none() && retries == 1 {
                    shard.command(&voice_state(guild_id, Some(channel_id)));
                } else {
                    return Err(Failure::Gateway);
                }
            }
            Event::VoiceServerUpdate(update) if update.guild_id == guild_id => {
                server = update
                    .endpoint
                    .map(|endpoint| (endpoint, Secret::new(update.token)));
            }
            Event::GatewayClose(_) => return Err(Failure::Gateway),
            _ => {}
        }
        if let (Some(user), Some(_), Some(_)) = (user, &state, &server) {
            let session = state.take().ok_or(Failure::Gateway)?;
            let (endpoint, token) = server.take().ok_or(Failure::Gateway)?;
            let join = Join {
                server: guild,
                user: user.get(),
                channel,
                endpoint,
                session,
                token,
            };
            let sender = shard.sender();
            let leaving = std::cell::Cell::new(false);
            let (left, departure) = tokio::sync::watch::channel(false);
            let mut play = Box::pin(voice::play(&join, opus, stats, departure, |join| {
                leaving.set(!join);
                sender
                    .command(&voice_state(guild_id, join.then_some(channel_id)))
                    .map_err(|_| Failure::Gateway)
            }));
            let result = loop {
                tokio::select! {
                    biased;
                    event = shard.next_event(events) => match event {
                        Some(Ok(Event::VoiceStateUpdate(update))) if leaving.get() && update.user_id == user
                            && update.guild_id == Some(guild_id) && update.channel_id.is_none() => {
                            let _ = left.send(true);
                        }
                        Some(Ok(Event::VoiceStateUpdate(update))) if update.user_id == user
                            && update.guild_id == Some(guild_id)
                            && (update.channel_id != Some(channel_id) || !update.self_deaf) => break Err(Failure::Gateway),
                        Some(Ok(Event::VoiceServerUpdate(update))) if update.guild_id == guild_id => break Err(Failure::Gateway),
                        Some(Ok(Event::Resumed)) => shard.command(&voice_state(guild_id, Some(channel_id))),
                        Some(Ok(Event::GatewayClose(_)) | Err(_)) | None => break Err(Failure::Gateway),
                        _ => {}
                    },
                    result = play.as_mut() => break result,
                }
            };
            drop(play);
            // Only a drained, confirmed exit is evidence; a failed attempt stays unobserved after a retry.
            stats.unobserved |= result.is_err();
            shard.command(&voice_state(guild_id, None));
            if matches!(
                result,
                Err(Failure::Socket | Failure::Dave | Failure::Timeout)
            ) && retries == 0
            {
                retries += 1;
                continue;
            }
            // Poll the shard so the leave command is written before releasing the gateway.
            if !*left.borrow() {
                let _ = timeout(Duration::from_secs(2), async {
                    while let Some(Ok(event)) =
                        shard.next_event(EventTypeFlags::VOICE_STATE_UPDATE).await
                    {
                        if matches!(event, Event::VoiceStateUpdate(update) if update.user_id == user
                        && update.guild_id == Some(guild_id) && update.channel_id.is_none())
                        {
                            break;
                        }
                    }
                })
                .await;
            }
            return result;
        }
    }
}

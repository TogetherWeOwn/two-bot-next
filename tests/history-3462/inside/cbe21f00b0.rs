//! Fix be21f00b0 (#3409): suggestions still arrive when NNTune's live search takes 0.7 to 1.4 s.
//! The old one second budget answered every such search with an empty list.

use std::sync::mpsc;

use serde_json::json;
use twilight_model::gateway::payload::incoming::InteractionCreate;

use super::*;

/// A catalogue that finds one song after the given time.
struct Slow(Duration);

impl MusicControl for Slow {
    fn search<'a>(&'a self, _: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        let song = json!({ "mbid": "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0", "title": "Rain", "artist": "Example" });
        Box::pin(async move {
            tokio::time::sleep(self.0).await;
            Ok(vec![serde_json::from_value(song).expect("a song")])
        })
    }
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
}

/// Sends the number of choices in each autocomplete reply.
struct Choices(mpsc::Sender<usize>);

impl InteractionReplies for Choices {
    async fn defer(&self, _: &Interaction) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn complete(&self, _: &Interaction, _: InteractionResponse) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn respond(
        &self,
        _: &Interaction,
        sent: InteractionResponse,
    ) -> Result<(), RoomHttpError> {
        let choices = sent.data.and_then(|data| data.choices).unwrap_or_default();
        self.0.send(choices.len()).expect("a waiting test");
        Ok(())
    }
}

impl MusicReplies for Choices {
    async fn complete_embed(
        &self,
        _: &Interaction,
        _: Embed,
        _: Vec<Component>,
    ) -> Result<(), RoomHttpError> {
        Ok(())
    }
    async fn complete_lyrics(&self, _: &Interaction, _: Embed) -> Result<(), RoomHttpError> {
        Ok(())
    }
}

fn typing() -> Event {
    let age = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after 1970");
    let id = (u64::try_from(age.as_millis()).expect("a short age") - DISCORD_EPOCH_MS) << 22;
    let interaction: Interaction = serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "2", "attachment_size_limit": 10_485_760,
        "authorizing_integration_owners": {}, "entitlements": [], "type": 4,
        "token": "example", "guild_id": "10", "channel_id": "30",
        "member": { "user": { "id": "7", "username": "member", "discriminator": "0" },
            "roles": [], "deaf": false, "mute": false, "flags": 0,
            "joined_at": "2026-01-01T00:00:00.000000+00:00" },
        "data": { "id": "3", "name": "music", "type": 1, "options": [{ "name": "play", "type": 1,
            "options": [{ "name": "song", "type": 3, "value": "rain", "focused": true }] }] },
    }))
    .expect("an autocomplete interaction");
    Event::InteractionCreate(Box::new(InteractionCreate(interaction)))
}

/// The member is in a voice channel, which suggestions require.
fn in_voice() -> DefaultInMemoryCache {
    let cache = DefaultInMemoryCache::new();
    let voice = serde_json::from_value(json!({
        "guild_id": "10", "user_id": "7", "channel_id": "20", "session_id": "voice", "deaf": false, "mute": false,
        "self_deaf": false, "self_mute": false, "self_video": false, "suppress": false,
    }));
    cache.update(&Event::VoiceStateUpdate(Box::new(
        voice.expect("a voice state"),
    )));
    cache
}

/// The choices a member sees when the catalogue takes `latency`, and how long the reply took.
async fn suggested(latency: Duration) -> (usize, Duration) {
    let (replies, choices) = mpsc::channel();
    let commands = MusicCommands {
        guild_id: 10,
        music: Arc::new(Slow(latency)),
        replies: Arc::new(Choices(replies)),
        jobs: Arc::new(tokio::sync::Semaphore::new(JOBS)),
        owns: Arc::new(|_| true),
        busy: Arc::default(),
        lyrics: true,
    };
    let start = tokio::time::Instant::now();
    commands.observe(&typing(), &in_voice());
    loop {
        if let Ok(count) = choices.try_recv() {
            return (count, start.elapsed());
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no reply");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_live_catalogue_search_reaches_the_member() {
    for ms in (700..=1_400).step_by(50) {
        let (count, _) = suggested(Duration::from_millis(ms)).await;
        assert_eq!(count, 1, "no suggestion after a {ms} ms search");
    }
    let (count, took) = suggested(Duration::from_secs(60)).await;
    assert_eq!(count, 0);
    assert!(
        took < Duration::from_secs(3),
        "Discord stopped waiting before {took:?}"
    );
}

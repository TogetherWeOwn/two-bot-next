use serde_json::{json, Value as Json};
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::Notify;
use twilight_model::gateway::payload::incoming::InteractionCreate;
use twilight_model::http::interaction::InteractionResponseType::ApplicationCommandAutocompleteResult;
use two_bot_discord::voice_rooms::RoomHttpError;

use super::*;

const MBID: &str = "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0";
type Calls = Vec<(Invocation, Control)>;
type Sent = InteractionResponse;
type Done = Result<(), RoomHttpError>;
/// The member's voice channel and the interaction type.
type Turn = (Option<u64>, u8);

#[derive(Default)]
struct Fake(Vec<Song>, Option<Reply>, Mutex<Calls>);

impl MusicControl for Fake {
    /// Logs each search as a `Play` from a default invocation.
    fn search<'a>(&'a self, query: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        let search = (Invocation::default(), Control::Play(query.to_owned()));
        self.2.lock().unwrap().push(search);
        Box::pin(async { Ok(self.0.clone()) })
    }
    fn control(&self, at: Invocation, control: Control) -> Pending<'_, Reply> {
        self.2.lock().unwrap().push((at, control));
        let reply = self.1.clone().unwrap_or(Reply::Done);
        Box::pin(async { Ok(reply) })
    }
    fn known(&self, mbid: &str) -> Option<Song> {
        self.0.iter().find(|song| song.mbid == mbid).cloned()
    }
}

/// Sent replies, the ordered calls, whether `defer` fails, and a gate `complete` waits on.
#[derive(Default)]
struct Replies(
    Mutex<Vec<Sent>>,
    Mutex<Vec<&'static str>>,
    bool,
    Option<Notify>,
);

impl InteractionReplies for Replies {
    async fn defer(&self, _: &Interaction) -> Done {
        self.1.lock().unwrap().push("defer");
        (!self.2).then_some(()).ok_or(RoomHttpError::NotFound)
    }
    async fn complete(&self, _: &Interaction, sent: Sent) -> Done {
        self.send("complete", sent).await
    }
    async fn respond(&self, _: &Interaction, sent: Sent) -> Done {
        self.send("respond", sent).await
    }
}

impl MusicReplies for Replies {
    async fn complete_embed(
        &self,
        interaction: &Interaction,
        embed: Embed,
        components: Vec<Component>,
    ) -> Done {
        self.complete(
            interaction,
            Sent {
                kind: InteractionResponseType::UpdateMessage,
                data: Some(InteractionResponseData {
                    embeds: Some(vec![embed]),
                    components: Some(components),
                    ..Default::default()
                }),
            },
        )
        .await
    }

    async fn complete_lyrics(&self, interaction: &Interaction, embed: Embed) -> Done {
        self.complete(
            interaction,
            Sent {
                kind: InteractionResponseType::UpdateMessage,
                data: Some(InteractionResponseData {
                    embeds: Some(vec![embed]),
                    ..Default::default()
                }),
            },
        )
        .await
    }
}

impl Replies {
    async fn send(&self, call: &'static str, sent: Sent) -> Done {
        self.1.lock().unwrap().push(call);
        if let Some(gate) = &self.3 {
            gate.notified().await;
        }
        self.0.lock().unwrap().push(sent);
        Ok(())
    }
}

fn gate() -> Replies {
    Replies {
        3: Some(Default::default()),
        ..Default::default()
    }
}

/// Never finds a song in time and cannot reach the session.
struct Stalled;

impl MusicControl for Stalled {
    fn search<'a>(&'a self, _: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        Box::pin(std::future::pending())
    }
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
}

/// A command search's deadline.
fn soon() -> Instant {
    Instant::now() + TIMEOUT
}

fn song(mbid: &str, title: &str) -> Song {
    serde_json::from_value(json!({"mbid": mbid, "title": title, "artist": "Artist"})).unwrap()
}

/// A snowflake minted now, so autocomplete still has Discord's window left.
fn fresh_id() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let ms = u64::try_from(now.as_millis()).unwrap() - DISCORD_EPOCH_MS;
    (ms << 22).to_string()
}

fn interaction(kind: u8, guild: &str, name: &str, sub: Json) -> Interaction {
    serde_json::from_value(json!({
        "id": fresh_id(), "application_id": "2", "attachment_size_limit": 10485760,
        "authorizing_integration_owners": {}, "entitlements": [], "type": kind,
        "token": "token", "guild_id": guild, "channel_id": "30",
        "member": {"user": {"id": "7", "username": "member", "discriminator": "0"},
            "roles": ["5"], "deaf": false, "mute": false, "flags": 0,
            "joined_at": "2026-01-01T00:00:00.000000+00:00"},
        "data": {"id": "3", "name": name, "type": 1, "options": [sub]},
    }))
    .unwrap()
}

fn cache(channel: Option<u64>) -> DefaultInMemoryCache {
    let cache = DefaultInMemoryCache::new();
    let event = serde_json::from_value(json!({
        "guild_id": "10", "user_id": "7", "channel_id": channel.map(|id| id.to_string()),
        "session_id": "voice", "deaf": false, "mute": false, "self_deaf": false,
        "self_mute": false, "self_video": false, "suppress": false,
    }));
    cache.update(&Event::VoiceStateUpdate(Box::new(event.unwrap())));
    cache
}

async fn answer(music: Arc<dyn MusicControl>, sink: Replies, at: Turn, sub: Json) -> Replies {
    let commands = MusicCommands {
        replies: Arc::new(sink),
        ..commands(music)
    };
    let interaction = interaction(at.1, "10", "music", sub);
    let job = commands.accept(&interaction, &cache(at.0)).expect("owned");
    let MusicCommands { music, replies, .. } = commands;
    MusicCommands::run(music, Arc::clone(&replies), interaction, job).await;
    Arc::into_inner(replies).expect("sole owner")
}

/// Answers an autocomplete created `ago` milliseconds back.
async fn aged(music: Arc<dyn MusicControl>, ago: u64, sub: Json) -> Arc<Replies> {
    let commands = commands(music);
    let mut at = interaction(4, "10", "music", sub);
    at.id = twilight_model::id::Id::new(at.id.get() - (ago << 22));
    let job = commands.accept(&at, &cache(Some(20))).expect("owned");
    MusicCommands::run(commands.music, Arc::clone(&commands.replies), at, job).await;
    commands.replies
}

async fn reply(fake: Fake, voice: Option<u64>, kind: u8, sub: Json) -> (Sent, Calls) {
    let fake = Arc::new(fake);
    let at = (voice, kind);
    let replies = answer(Arc::clone(&fake) as _, Replies::default(), at, sub).await;
    let order = ["respond", "defer,complete"][usize::from(kind != 4)];
    assert_eq!(replies.1.lock().unwrap().join(","), order);
    let sent = replies.0.lock().unwrap().pop().expect("one reply");
    let calls = fake.2.lock().unwrap().drain(..).collect();
    (sent, calls)
}

fn commands(music: Arc<dyn MusicControl>) -> MusicCommands<Replies> {
    let replies = Arc::new(Replies::default());
    MusicCommands {
        guild_id: 10,
        music,
        replies,
        jobs: Arc::new(tokio::sync::Semaphore::new(JOBS)),
        busy: Arc::default(),
        owns: music_only(),
        lyrics: true,
    }
}

fn music_only() -> Owns {
    Arc::new(
        |interaction| matches!(&interaction.data, Some(InteractionData::ApplicationCommand(data)) if data.name == "music"),
    )
}

/// The reply's text, or the title of its embed.
fn text(sent: &Sent) -> &str {
    let data = sent.data.as_ref();
    let embed = data.and_then(|data| data.embeds.as_ref()?.first()?.title.as_deref());
    data.and_then(|data| data.content.as_deref())
        .or(embed)
        .unwrap_or("")
}

fn playlist_sub(group: &str, action: &str, options: Json) -> Json {
    json!({"name": group, "type": 2, "options": [
        {"name": action, "type": 1, "options": options}
    ]})
}

#[test]
fn playlist_commands_require_exact_shapes_and_redact_names() {
    let commands = commands(Arc::new(Stalled));
    let name = json!({"name": "name", "type": 3, "value": "private name sentinel"});
    let add = playlist_sub("add", "song", json!([name]));
    let accept = |kind, guild, sub| {
        commands.accept(&interaction(kind, guild, "music", sub), &cache(Some(20)))
    };
    let Some(Job::Playlist(10, 7, Ok(command @ PlaylistCommand::AddSong(..)))) =
        accept(2, "10", add.clone())
    else {
        panic!("expected an authorized add");
    };
    assert!(!format!("{command:?} {command:#?}").contains("private name sentinel"));
    let blank = json!([{"name":"name","type":3,"value":"   "}]);
    let invalid = accept(2, "10", playlist_sub("add", "song", blank));
    assert!(matches!(invalid, Some(Job::Playlist(10, 7, Err(_)))));
    assert!(accept(2, "11", add.clone()).is_none());
    assert!(accept(4, "10", add).is_none());
    let forged = json!([{"name":"owner","type":3,"value":"8"}]);
    assert!(accept(2, "10", playlist_sub("playlist", "list", forged)).is_none());
    assert!(accept(2, "10", playlist_sub("add", "song", json!([name, name]))).is_none());
    let rows: Vec<_> = (1..=100)
        .map(|id| music_member::Playlist {
            id,
            name: Secret::new("🎶*".repeat(50)),
        })
        .collect();
    let first = playlist_page(&rows, 1);
    assert!(first.encode_utf16().count() < 2000);
    assert!(first.contains(&"🎶\\*".repeat(50)));
    assert!(!first.contains("`9`"));
    assert!(playlist_page(&rows, 13).contains("`100`"));
}

/// Answers each control from a script, in order, then fails.
struct Script(Mutex<std::collections::VecDeque<Reply>>);

impl MusicControl for Script {
    fn search<'a>(&'a self, _: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        let next = self.0.lock().unwrap().pop_front();
        Box::pin(async { next.ok_or(ControlError::Unavailable) })
    }
}

#[tokio::test]
async fn playlist_play_and_saves_send_only_recording_ids() {
    let commands = commands(Arc::new(Stalled));
    let id = json!([{"name":"id","type":3,"value":"103"}]);
    let name = json!([{"name":"name","type":3,"value":"private name sentinel"}]);
    let accept = |voice, sub| commands.accept(&interaction(2, "10", "music", sub), &cache(voice));
    let away = "Please join a voice channel first.";
    let play = playlist_sub("playlist", "play", id);
    assert!(matches!(accept(None, play.clone()), Some(Job::Playlist(10, 7, Err(m))) if m == away));
    let queue = playlist_sub("add", "queue", name.clone());
    assert!(matches!(accept(None, queue), Some(Job::Playlist(10, 7, Err(m))) if m == away));
    let played = accept(Some(20), play);
    assert!(matches!(
        played,
        Some(Job::Playlist(10, 7, Ok(PlaylistCommand::Play(_, 103))))
    ));
    let history = playlist_sub("add", "history", name);
    assert!(
        matches!(accept(None, history.clone()), Some(Job::Playlist(10, 7, Err(m))) if m == away)
    );
    let Some(Job::Playlist(10, 7, Ok(history @ PlaylistCommand::AddHistory(_)))) =
        accept(Some(20), history)
    else {
        panic!("expected a history save from a listener");
    };
    assert!(!format!("{history:?}").contains("sentinel"));

    let fake = Fake::default();
    let at = Invocation {
        guild_id: 10,
        channel_id: 20,
        member_id: 7,
        ..Invocation::default()
    };
    let mut tracks = vec![MBID.to_owned(); 12];
    tracks[0] = "not a recording".into();
    let queued = queue_playlist(&fake, &at, tracks).await;
    assert_eq!(queued, "Queued 10 of 12 songs from your playlist.");
    let calls = std::mem::take(&mut *fake.2.lock().unwrap());
    assert_eq!(calls.len(), PLAYLIST_PLAY_MAX);
    assert!(calls
        .iter()
        .all(|call| *call == (at.clone(), Control::Play(MBID.into()))));
    assert_eq!(
        queue_playlist(&fake, &at, Vec::new()).await,
        "That playlist is empty."
    );
    let busy = Fake(Vec::new(), Some(Reply::PoolBusy), Mutex::default());
    let busy = queue_playlist(&busy, &at, vec![MBID.into()]).await;
    assert!(busy.starts_with("All music slots are busy"));
    let full = Fake(Vec::new(), Some(Reply::QueueFull), Mutex::default());
    let full = queue_playlist(&full, &at, vec![MBID.into()]).await;
    assert_eq!(full, QUEUE_FULL);
    let partial = Script(Mutex::new(vec![Reply::Done; 3].into()));
    let five = vec![MBID.to_owned(); 5];
    let partial = queue_playlist(&partial, &at, five.clone()).await;
    assert_eq!(partial, "Queued 3 of 5 songs from your playlist.");
    let filled = Script(Mutex::new(vec![Reply::Done, Reply::PoolBusy].into()));
    let filled = queue_playlist(&filled, &at, five).await;
    assert_eq!(filled, "Queued 1 of 5 songs from your playlist.");

    let other = "1b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0";
    let page = |page, pages, ids: &[&str]| Reply::Queue {
        page,
        pages,
        songs: ids.iter().map(|id| song(id, "title")).collect(),
    };
    let now = || Reply::NowPlaying(Some(song(MBID, "now")));
    let script = |replies: Vec<Reply>| Script(Mutex::new(replies.into()));
    let full = script(vec![
        now(),
        page(1, 2, &[other]),
        page(2, 2, &[MBID, "bad"]),
    ]);
    assert_eq!(
        queued_recordings(&full, &at).await.unwrap(),
        [MBID, other, MBID]
    );
    let idle = script(vec![Reply::NowPlaying(None)]);
    assert!(queued_recordings(&idle, &at).await.unwrap().is_empty());
    let cut = script(vec![now(), page(1, 2, &[other])]);
    assert!(queued_recordings(&cut, &at).await.is_err());

    let entry = |id: &str, played_at_us| music_history::HistoryEntry {
        recording_mbid: id.into(),
        requester_user_id: Some("8".into()),
        played_at_us,
        source: "queue".into(),
    };
    let newest_first = vec![entry(MBID, 3), entry(other, 2), entry(MBID, 1)];
    assert_eq!(history_recordings(newest_first), [MBID, other]);
}

#[tokio::test]
async fn playlist_commands_scope_reads_and_writes_and_save_only_the_current_recording() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        return;
    };
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .unwrap();
    let pool = db.pool();
    sqlx::raw_sql(
        "INSERT INTO members (guild_id, member_id, joined_at) VALUES ('10', '7', now() - interval '1 minute');
         INSERT INTO music_playlists (id, guild_id, owner_user_id, name) OVERRIDING SYSTEM VALUE VALUES
         (101, '10', '8', 'other owner'), (102, '11', '7', 'other guild'),
         (103, '10', '7', 'private *mix*')",
    )
    .execute(pool).await.unwrap();
    let request = json!({"kind":"now_playing", "song":{
        "mbid": MBID, "title":"catalogue title", "artist":"catalogue artist"
    }});
    let (mut music, served) = serve("200 OK", request.to_string()).await;
    music.member_store = Some(pool.clone());
    let music = Arc::new(music);
    let run = |sub, channel| {
        let music = Arc::clone(&music);
        async move {
            let replies = answer(music, Replies::default(), (channel, 2), sub).await;
            assert_eq!(replies.1.lock().unwrap().join(","), "defer,complete");
            text(&replies.0.into_inner().unwrap()[0]).to_owned()
        }
    };
    let id = |id: i64| json!({"name":"id","type":3,"value":id.to_string()});
    let name = |value| json!({"name":"name","type":3,"value":value});
    let add = playlist_sub("add", "song", json!([name("private *mix*")]));
    let list = playlist_sub("playlist", "list", json!([]));
    assert_eq!(
        run(add.clone(), None).await,
        "Please join a voice channel first."
    );
    assert_eq!(
        run(add.clone(), Some(20)).await,
        "Song saved to your playlist."
    );
    let wire = served.await.unwrap();
    assert!(wire.starts_with("POST /internal/session/control HTTP/1.1"));
    let sent: Json = serde_json::from_str(wire.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        sent,
        json!({"action":"np", "guild_id":"10", "member_id":"7",
        "channel_id":"20", "expires_at_ms":sent["expires_at_ms"]})
    );
    let at = fresh_id().parse().unwrap();
    let tracks = music_member::playlist_tracks(pool, "10", "7", at, 103);
    assert_eq!(tracks.await.unwrap(), Ok(Some(vec![MBID.to_owned()])));
    let play = |value| playlist_sub("playlist", "play", json!([id(value)]));
    for foreign in [101, 102, i64::MAX] {
        assert_eq!(run(play(foreign), Some(20)).await, "Playlist unavailable.");
    }
    let listed = run(list.clone(), None).await;
    assert!(listed.contains("`103` · private \\*mix\\*"));
    assert!(!listed.contains("other"));
    let rename = |value| playlist_sub("playlist", "rename", json!([id(value), name("renamed")]));
    let delete = |value| playlist_sub("playlist", "delete", json!([id(value)]));
    for foreign in [101, 102, i64::MAX] {
        assert_eq!(
            run(rename(foreign), None).await,
            "Playlist unavailable or the new name is already in use."
        );
        assert_eq!(run(delete(foreign), None).await, "Playlist unavailable.");
    }
    assert_eq!(run(rename(103), None).await, "Playlist renamed.");
    assert!(run(list.clone(), None).await.contains("`103` · renamed"));
    assert_eq!(run(delete(103), None).await, "Playlist deleted.");
    let (mut denied, received) = serve("403 Forbidden", String::new()).await;
    denied.member_store = Some(pool.clone());
    let reply = answer(Arc::new(denied), Replies::default(), (Some(20), 2), add).await;
    assert!(text(&reply.0.lock().unwrap()[0]).starts_with("Couldn't confirm the playlist request."));
    received.await.unwrap();
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM music_playlists ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(names, ["other owner", "other guild"]);
    let empty = playlist_sub("add", "history", json!([name("from history")]));
    assert_eq!(
        run(empty, Some(20)).await,
        "This server has no recent plays."
    );
    sqlx::query(
        "INSERT INTO music_play_history (guild_id, recording_mbid, requester_user_id, played_at, source)
         VALUES ('10', $1::uuid, '8', now(), 'queue'),
                ('11', '1b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0', NULL, now(), 'radio')",
    )
    .bind(MBID)
    .execute(pool).await.unwrap();
    let history = playlist_sub("add", "history", json!([name("from history")]));
    assert_eq!(
        run(history.clone(), None).await,
        "Please join a voice channel first."
    );
    assert_eq!(
        run(history, Some(20)).await,
        "Recent plays saved to your playlist."
    );
    let saved: Vec<String> = sqlx::query_scalar(
        "SELECT i.recording_mbid::text FROM music_playlist_items i
         JOIN music_playlists p ON p.id = i.playlist_id
         WHERE p.guild_id = '10' AND p.owner_user_id = '7' AND p.name = 'from history'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(saved, [MBID]);
    sqlx::query(
        "INSERT INTO music_playlists (id, guild_id, owner_user_id, name) OVERRIDING SYSTEM VALUE
         SELECT 1000 + n, '10', '7', 'filler ' || n FROM generate_series(1, 99) AS n",
    )
    .execute(pool)
    .await
    .unwrap();
    let overflow = playlist_sub("add", "history", json!([name("overflow")]));
    assert_eq!(
        run(overflow, Some(20)).await,
        "Your playlist or collection is full."
    );
    sqlx::raw_sql("INSERT INTO music_playlists (guild_id, owner_user_id, name) VALUES ('10', '7', 'pending erasure');
        INSERT INTO retention_deletion_requests (request_id, guild_id, user_id) VALUES ('playlist-test', '10', '7');")
        .execute(pool).await.unwrap();
    assert!(run(list, None)
        .await
        .starts_with("Couldn't confirm the playlist request."));
    db.close().await.unwrap();
}

#[tokio::test]
async fn favorite_removal_changes_only_the_invokers_saved_tracks() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        return;
    };
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .unwrap();
    let pool = db.pool();
    let other_song = "a83810ff-10a9-4c62-9c2c-c89c4c0e0aba";
    sqlx::raw_sql(
        "INSERT INTO members (guild_id, member_id, joined_at) VALUES ('10', '7', now() - interval '1 minute');
         INSERT INTO music_member_settings VALUES ('10', '7', true)",
    )
    .execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO music_favorites (guild_id, member_user_id, recording_mbid)
         VALUES ('10', '7', $1::uuid), ('10', '7', $2::uuid), ('10', '8', $1::uuid), ('11', '7', $1::uuid)",
    )
    .bind(MBID).bind(other_song).execute(pool).await.unwrap();
    let favorites = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT concat_ws(':', guild_id, member_user_id, recording_mbid)
             FROM music_favorites ORDER BY guild_id, member_user_id, recording_mbid",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let mut music = SignedMusic::new(&"12".repeat(32)).unwrap();
    music.member_store = Some(pool.clone());
    let music = Arc::new(music);
    let sub = json!({"name": "remove-favorite", "type": 1,
        "options": [{"name": "song", "type": 3, "value": MBID}]});
    let reply = answer(Arc::clone(&music) as _, Replies::default(), (None, 2), sub).await;
    assert_eq!(
        text(&reply.0.lock().unwrap()[0]),
        "That song is no longer in your favorites."
    );
    let others = [format!("10:8:{MBID}"), format!("11:7:{MBID}")];
    assert_eq!(
        favorites().await,
        [vec![format!("10:7:{other_song}")], others.to_vec()].concat()
    );

    sqlx::raw_sql(
        "DELETE FROM members WHERE guild_id = '10' AND member_id = '7';
         INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ('10', '7')",
    )
    .execute(pool)
    .await
    .unwrap();
    let sub = json!({"name": "clear-favorites", "type": 1});
    let reply = answer(music, Replies::default(), (None, 2), sub).await;
    assert_eq!(
        text(&reply.0.lock().unwrap()[0]),
        "Your favorites list is empty."
    );
    assert_eq!(favorites().await, others);
    let show_name: bool = sqlx::query_scalar("SELECT show_name FROM music_member_settings WHERE guild_id = '10' AND member_user_id = '7'")
        .fetch_one(pool).await.unwrap();
    assert!(show_name);
    db.close().await.unwrap();
}

#[tokio::test]
async fn only_this_guild_music_is_owned_and_voice_is_required_first() {
    let (sent, calls) = reply(Fake::default(), None, 2, json!({"name": "skip", "type": 1})).await;
    assert_eq!(text(&sent), "Please join a voice channel first.");
    assert!(calls.is_empty());
    let commands = commands(Arc::new(Fake::default()));
    for (guild, name) in [("11", "music"), ("10", "kick")] {
        let interaction = interaction(2, guild, name, json!({"name": "skip", "type": 1}));
        assert!(commands.accept(&interaction, &cache(Some(20))).is_none());
    }
    let skip = interaction(2, "10", "music", json!({"name": "skip", "type": 1}));
    let refused = MusicCommands {
        owns: Arc::new(|_| false),
        ..self::commands(Arc::new(Fake::default()))
    };
    assert!(
        refused.accept(&skip, &cache(Some(20))).is_none(),
        "the dispatcher kept it"
    );
    let commands = MusicCommands {
        replies: Arc::new(gate()),
        ..commands
    };
    let event = |interaction| Event::InteractionCreate(Box::new(InteractionCreate(interaction)));
    let np = interaction(2, "10", "music", json!({"name": "np", "type": 1}));
    let option = json!({"name": "song", "type": 3, "value": "x", "focused": true});
    let play = json!({"name": "play", "type": 1, "options": [option]});
    let suggest = interaction(4, "10", "music", play);
    assert!(commands.accept(&suggest, &cache(None)).is_some());
    let (jobs, replies) = (Arc::clone(&commands.jobs), Arc::clone(&commands.replies));
    let busy = Arc::clone(&jobs).try_acquire_many_owned(7).unwrap();
    commands.observe(&event(suggest), &cache(None));
    assert_eq!(jobs.available_permits(), 1);
    commands.observe(&event(np), &cache(None));
    assert_eq!(jobs.available_permits(), 0);
    while replies.1.lock().unwrap().len() < 2 {
        tokio::task::yield_now().await;
    }
    assert_eq!(jobs.available_permits(), 0);
    drop(busy);
    replies.3.as_ref().unwrap().notify_one();
    while jobs.available_permits() < JOBS || replies.0.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn play_text_resolves_the_top_local_match_for_the_member_channel() {
    let songs = vec![song("bad", "Bad"), song(MBID, "Good")];
    let fake = Fake(songs, None, Mutex::default());
    let option = json!({"name": "song", "type": 3, "value": "good song"});
    let sub = json!({"name": "play", "type": 1, "options": [option]});
    let (sent, calls) = reply(fake, Some(20), 2, sub).await;
    let data = sent.data.as_ref().unwrap();
    let embed = &data.embeds.as_ref().unwrap()[0];
    assert_eq!(
        embed.title.as_deref(),
        Some("Added to queue:\n`Good by Artist`")
    );
    assert_eq!(embed.color, Some(65280));
    assert!(embed.description.is_none() && embed.footer.is_none());
    assert!(data.content.is_none());
    let (at, control) = &calls[1];
    assert_eq!((at.guild_id, at.channel_id, at.member_id), (10, 20, 7));
    assert_eq!(at.roles, [5]);
    assert_eq!(control, &Control::Play(MBID.into()));
}

#[tokio::test]
async fn autocomplete_offers_only_valid_local_ids_with_bounded_names() {
    let songs = vec![song("nope", "Bad"), song(MBID, &"x".repeat(150))];
    let option = json!({"name": "song", "type": 3, "value": "xx", "focused": true});
    let sub = json!({"name": "play", "type": 1, "options": [option]});
    let fake = || Fake(songs.clone(), None, Mutex::default());
    let (away, searches) = reply(fake(), None, 4, sub.clone()).await;
    assert!(searches.is_empty(), "no catalogue search outside voice");
    assert_eq!(away.data.unwrap().choices.unwrap().len(), 0);
    let mut removal = sub.clone();
    removal["name"] = json!("remove-favorite");
    let (removal, _) = reply(fake(), None, 4, removal).await;
    let (sent, _) = reply(fake(), Some(20), 4, sub).await;
    let choices = sent.data.unwrap().choices.unwrap();
    assert_eq!(removal.data.unwrap().choices.unwrap(), choices);
    let id = CommandOptionChoiceValue::String(MBID.to_owned());
    assert_eq!((choices.len(), choices[0].name.chars().count()), (1, 90));
    assert!(choices[0].value == id && sent.kind == ApplicationCommandAutocompleteResult);
}

/// Finds `songs`, answers each request as scripted and logs the IDs asked for; it can't play.
struct Asks(
    Vec<Song>,
    Result<Requested, ControlError>,
    Mutex<Vec<String>>,
);

impl MusicControl for Asks {
    fn search<'a>(&'a self, _: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
    fn control(&self, _: Invocation, control: Control) -> Pending<'_, Reply> {
        let live = matches!(control, Control::LivePlay(..));
        Box::pin(async move {
            Ok(if live {
                Reply::NotAvailable
            } else {
                Reply::Done
            })
        })
    }
    fn request<'a>(&'a self, mbid: &'a str) -> Pending<'a, Requested> {
        self.2.lock().unwrap().push(mbid.to_owned());
        Box::pin(async { self.1.clone() })
    }
}

fn missing(mbid: &str, title: &str) -> Song {
    Song {
        available: false,
        ..song(mbid, title)
    }
}

const OTHER: &str = "11111111-2222-4333-8444-555555555555";

async fn said_to(music: Arc<dyn MusicControl>, kind: u8, name: &str, song: &str) -> Sent {
    let option = json!({"name": "song", "type": 3, "value": song, "focused": kind == 4});
    let sub = json!({"name": name, "type": 1, "options": [option]});
    let replies = answer(music, Replies::default(), (Some(20), kind), sub).await;
    let sent = replies.0.lock().unwrap().pop().expect("one reply");
    sent
}

#[tokio::test]
async fn autocomplete_offers_songs_nntune_lacks_only_where_asked() {
    let have_song = Song {
        duration_ms: Some(235_000),
        explicit: true,
        ..song(MBID, "Have")
    };
    let songs = vec![have_song, missing(OTHER, "Lack")];
    let asks = || {
        Arc::new(Asks(
            songs.clone(),
            Err(ControlError::Unavailable),
            Mutex::default(),
        ))
    };
    let names = |sent: Sent| -> Vec<(String, CommandOptionChoiceValue)> {
        let choices = sent.data.unwrap().choices.unwrap();
        choices.into_iter().map(|c| (c.name, c.value)).collect()
    };
    let value = |text: &str| CommandOptionChoiceValue::String(text.to_owned());
    let have = (
        "Have \u{a0}\u{1F174}\u{a0} \u{2013} Artist\u{a0} [3:55]".to_owned(),
        value(MBID),
    );
    let lack = (
        "Lack  \u{2013} Artist".to_owned(),
        value(&format!("request:{OTHER}")),
    );
    for name in ["play", "play-next"] {
        assert_eq!(
            names(said_to(asks(), 4, name, "x").await),
            [have.clone(), lack.clone()]
        );
    }
    assert_eq!(
        names(said_to(asks(), 4, "remove-favorite", "x").await),
        [have]
    );
}

#[tokio::test]
async fn play_text_prefers_songs_nntune_has_and_leaves_an_unclear_miss_to_the_suggestions() {
    let asks = |songs| {
        Arc::new(Asks(
            songs,
            Err(ControlError::Unavailable),
            Mutex::default(),
        ))
    };
    let said = |music: Arc<Asks>| async move {
        text(&said_to(music, 2, "play", "good song").await).to_owned()
    };
    let music = asks(vec![missing(OTHER, "Lack"), song(MBID, "Have")]);
    assert_eq!(said(Arc::clone(&music)).await, "Added to the queue.");
    assert!(music.2.lock().unwrap().is_empty(), "playing never requests");
    let music = asks(vec![missing(OTHER, "Lack")]);
    assert_eq!(
        said(Arc::clone(&music)).await,
        "That song isn't in the library yet. Choose the one you meant to play it."
    );
    assert!(
        music.2.lock().unwrap().is_empty(),
        "free text that is not a clear match never requests"
    );
}

#[tokio::test]
async fn a_song_nntune_cannot_source_is_unavailable_and_never_requested() {
    for name in ["play", "play-next"] {
        let music = Arc::new(Asks(
            Vec::new(),
            Err(ControlError::Unavailable),
            Mutex::default(),
        ));
        let sent = said_to(
            Arc::clone(&music) as _,
            2,
            name,
            &format!("request:{OTHER}"),
        )
        .await;
        assert_eq!(text(&sent), "That song isn't available.");
        assert!(music.2.lock().unwrap().is_empty(), "no allowance is spent");
    }
    let music = Arc::new(Asks(
        Vec::new(),
        Err(ControlError::Unavailable),
        Mutex::default(),
    ));
    let sent = said_to(music, 2, "play", "request:not-an-id").await;
    assert_eq!(text(&sent), "Couldn't find anything for that search");
    let data = sent.data.as_ref().unwrap();
    let embed = &data.embeds.as_ref().unwrap()[0];
    assert_eq!(embed.color, Some(16758079));
    let [Component::ActionRow(row)] = data.components.as_deref().unwrap() else {
        panic!("one row of buttons");
    };
    let [Component::Button(button)] = row.components.as_slice() else {
        panic!("one Support button");
    };
    assert_eq!(button.label.as_deref(), Some("Support"));
    assert_eq!(button.style, ButtonStyle::Link);
    assert_eq!(button.url.as_deref(), Some(SUPPORT_URL));
    let music = Arc::new(Asks(
        Vec::new(),
        Err(ControlError::Unavailable),
        Mutex::default(),
    ));
    let sent = said_to(music, 2, "play", "https://example.com/a").await;
    assert_eq!(text(&sent), "Couldn't find anything for that link");
    let embed = &sent.data.as_ref().unwrap().embeds.as_ref().unwrap()[0];
    assert!(embed
        .description
        .as_deref()
        .unwrap()
        .starts_with("It may be private"));
}

#[tokio::test]
async fn request_calls_sign_the_recording_and_map_each_status() {
    let accepted = r#"{"outcome":"joined","title":"Lack","artist":"Artist"}"#;
    let (music, served) = serve("200 OK", accepted.to_owned()).await;
    let answer = RequestAnswer {
        outcome: RequestOutcome::Joined,
        title: "Lack".into(),
        artist: "Artist".into(),
    };
    assert_eq!(
        music.request(&OTHER.to_uppercase()).await,
        Ok(Requested::Accepted(answer))
    );
    let request = served.await.unwrap();
    assert!(request.starts_with("POST /internal/request HTTP/1.1\r\n"));
    assert!(request.contains("x-music-signature: "));
    let body: Json = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["mbid"], OTHER);
    assert_eq!(
        body.as_object().unwrap().len(),
        2,
        "mbid and expires_at_ms only"
    );
    assert!(body["expires_at_ms"].is_u64());
    for (status, expected) in [
        ("402 Payment Required", Ok(Requested::LimitReached)),
        ("403 Forbidden", Ok(Requested::NotAllowed)),
        ("409 Conflict", Ok(Requested::Conflict)),
        ("503 Service Unavailable", Err(ControlError::Unavailable)),
        ("401 Unauthorized", Err(ControlError::Unavailable)),
    ] {
        let (music, _served) = serve(status, String::new()).await;
        assert_eq!(music.request(OTHER).await, expected, "{status}");
    }
    for body in [
        "{",
        r#"{"outcome":"queued","title":"T","artist":"A"}"#,
        r#"{"outcome":"created","title":"T","artist":"A","x":1}"#,
    ] {
        let (music, _served) = serve("200 OK", body.to_owned()).await;
        assert_eq!(
            music.request(OTHER).await,
            Err(ControlError::Unavailable),
            "{body}"
        );
    }
}

#[tokio::test]
async fn search_rows_say_whether_nntune_can_play_them() {
    let rows = r#"[{"mbid":"a","title":"T","artist":"A","release":"R","available":false},
        {"mbid":"b","title":"T","artist":"A","release":"R","available":true},
        {"mbid":"c","title":"T","artist":"A","release":"R","duration_ms":235000,"explicit":true}]"#;
    let (music, _served) = serve("200 OK", rows.to_owned()).await;
    let songs = music.search("x", soon()).await.unwrap();
    assert_eq!(
        songs.iter().map(|song| song.available).collect::<Vec<_>>(),
        [false, true, true]
    );
    assert_eq!(songs[2].duration_ms, Some(235_000));
    assert!(songs[2].explicit && !songs[1].explicit && songs[1].duration_ms.is_none());
    let known = music.known("b").unwrap();
    assert_eq!(
        added(&known).title.as_deref(),
        Some("Added to queue:\n`T by A`")
    );
    assert!(music.known("zzz").is_none());
}

#[test]
fn a_long_song_name_keeps_the_closing_backtick_within_the_title_limit() {
    let long = song(MBID, &"🎵".repeat(300));
    let title = added(&long).title.unwrap();
    assert!(text_len(&title) <= EMBED_TITLE_LIMIT);
    assert!(title.ends_with("…`"));
}

/// Records how long each search may wait, and finds nothing.
#[derive(Default)]
struct Waits(Mutex<Vec<Duration>>);

impl MusicControl for Waits {
    fn search<'a>(&'a self, _: &'a str, deadline: Instant) -> Pending<'a, Vec<Song>> {
        let wait = deadline.saturating_duration_since(Instant::now());
        self.0.lock().unwrap().push(wait);
        Box::pin(async { Ok(Vec::new()) })
    }
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
}

/// The deadline a search carries, and so its signed expiry, is the one the
/// caller actually waits for: autocomplete's share of Discord's window, or the
/// command's search timeout. Ages keep half a second clear of each boundary.
#[tokio::test(start_paused = true)]
async fn each_search_waits_only_as_long_as_its_caller() {
    let focused = json!({"name": "song", "type": 3, "value": "xx", "focused": true});
    let suggest = json!({"name": "play", "type": 1, "options": [focused]});
    let waits = Arc::new(Waits::default());
    aged(Arc::clone(&waits) as _, 0, suggest.clone()).await;
    aged(Arc::clone(&waits) as _, 1_500, suggest.clone()).await;
    aged(Arc::clone(&waits) as _, 2_500, suggest).await;
    let typed = json!({"name": "song", "type": 3, "value": "good song"});
    let play = json!({"name": "play", "type": 1, "options": [typed]});
    answer(
        Arc::clone(&waits) as _,
        Replies::default(),
        (Some(20), 2),
        play,
    )
    .await;
    let waits = waits.0.lock().unwrap().clone();
    assert_eq!(waits.len(), 3, "a lapsed window sends no search: {waits:?}");
    assert!(
        waits[0] > Duration::from_millis(900) && waits[0] <= SUGGEST,
        "{waits:?}"
    );
    assert!(
        waits[1] > Duration::ZERO && waits[1] <= Duration::from_millis(500),
        "{waits:?}"
    );
    assert_eq!(waits[2], TIMEOUT);
}

/// Finds one song after this long.
struct Slow(Duration);

impl MusicControl for Slow {
    fn search<'a>(&'a self, _: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        Box::pin(async {
            tokio::time::sleep(self.0).await;
            Ok(vec![song(MBID, "Rain")])
        })
    }
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
}

/// Regression for #3409: NNTune's live search takes 0.7 to 1.4 seconds, and suggestions gave up
/// after one. Discord waits three seconds.
#[tokio::test(start_paused = true)]
async fn suggestions_wait_for_a_live_search_but_not_past_discords_window() {
    for (search_ms, songs) in [(700, 1), (1_400, 1), (60_000, 0)] {
        let start = tokio::time::Instant::now();
        let search = Arc::new(Slow(Duration::from_millis(search_ms)));
        let sent = said_to(search, 4, "play", "x").await;
        let choices = sent.data.unwrap().choices.unwrap();
        assert_eq!(choices.len(), songs, "after a {search_ms} ms search");
        assert!(start.elapsed() < Duration::from_secs(3), "{search_ms} ms");
    }
}

async fn said(name: &str, option: Json, answer: Option<Reply>) -> String {
    let options: Vec<Json> = option.is_object().then_some(option).into_iter().collect();
    let sub = json!({"name": name, "type": 1, "options": options});
    let (sent, _) = reply(Fake(Vec::new(), answer, Mutex::default()), Some(20), 2, sub).await;
    text(&sent).to_owned()
}

#[tokio::test]
async fn timestamp_reports_ten_cells_and_handles_idle_playback() {
    for (position_ms, bar, start) in [
        (0, "----------", "0:00"),
        (174_000, "====------", "2:54"),
        (354_000, "========--", "5:54"),
        (429_000, "==========", "7:09"),
    ] {
        let reply = Reply::Timestamp(Some(PlaybackTime {
            position_ms,
            duration_ms: 429_000,
        }));
        assert_eq!(
            said("timestamp", Json::Null, Some(reply)).await,
            format!("{start} {bar} 7:09"),
        );
    }
    assert_eq!(
        said("timestamp", Json::Null, Some(Reply::Timestamp(None))).await,
        "Nothing is playing.",
    );
}

#[tokio::test]
async fn each_control_reports_its_reply_and_escapes_catalogue_markdown() {
    let loud = "\\*\\*Loud\\*\\* \\_x\\_ — Artist";
    let songs = vec![song(MBID, "**Loud** _x_")];
    let paged = json!({"name": "page", "type": 4, "value": 2});
    let page = Reply::Queue {
        page: 2,
        pages: 3,
        songs: songs.clone(),
    };
    assert_eq!(
        said("queue", paged, Some(page)).await,
        format!("Queue, page 2 of 3\n6. {loud}")
    );
    let empty = Reply::Queue {
        page: 1,
        pages: 1,
        songs: Vec::new(),
    };
    assert_eq!(
        said("queue", Json::Null, Some(empty)).await,
        "The queue is empty."
    );
    let playing = Some(Reply::NowPlaying(songs.first().cloned()));
    assert_eq!(
        said("np", Json::Null, playing).await,
        format!("Now playing: {loud}")
    );
    let idle = Some(Reply::NowPlaying(None));
    assert_eq!(said("np", Json::Null, idle).await, "Nothing is playing.");
    let stopped = "Stopping playback and leaving the channel.";
    for (name, done) in [
        ("pause", "Paused."),
        ("resume", "Resumed."),
        ("stop", stopped),
        ("remove-mine", "Your pending requests are cleared."),
    ] {
        assert_eq!(said(name, Json::Null, None).await, done);
    }
    for page in [0, 101, -1, 100] {
        let option = json!({"name": "page", "type": 4, "value": page});
        let sub = json!({"name": "queue", "type": 1, "options": [option]});
        let (said, calls) = reply(Fake::default(), Some(20), 2, sub).await;
        let refused = text(&said) == "Pick a queue page from 1 to 100.";
        let want = usize::from(page == 100);
        assert_eq!((refused, calls.len()), (want == 0, want));
        assert!(calls.iter().all(|call| call.1 == Control::Queue(100)));
    }
    let cut = song(MBID, "ab*");
    assert_eq!(line(&cut, 4) + &line(&cut, 5), "ab…ab\\*…");
    let blank = json!({"name": "song", "type": 3, "value": " "});
    assert_eq!(said("play", blank, None).await, "Name a song to play.");
    let long = |n| song(MBID, &format!("{n}{}", "🎵*".repeat(700)));
    let full = Reply::Queue {
        page: 1,
        pages: 1,
        songs: (0..25).map(long).collect(),
    };
    let listed = said("queue", Json::Null, Some(full)).await;
    assert_eq!(listed.lines().count(), 26);
    for (index, row) in listed.lines().skip(1).enumerate() {
        assert!(row.starts_with(&format!("{}. {index}🎵", index + 1)));
    }
    assert!(listed.encode_utf16().count() <= 2000);
    let playing = said("np", Json::Null, Some(Reply::NowPlaying(Some(long(0))))).await;
    assert!(playing.ends_with('…') && playing.encode_utf16().count() <= 2000);
    let unmatched = json!({"name": "song", "type": 3, "value": "zzz"});
    assert_eq!(
        said("play", unmatched, None).await,
        "Couldn't find anything for that search"
    );
}

#[tokio::test]
async fn music_controls_sign_the_discord_options() {
    let position = |name, value| json!({"name":name,"type":4,"value":value});
    let text_option = |name, value| json!({"name":name,"type":3,"value":value});
    for (name, options, mut expected) in [
        (
            "remove",
            vec![position("from", 6)],
            json!({"action":"remove","from":6}),
        ),
        ("remove-mine", vec![], json!({"action":"remove_mine"})),
        (
            "move",
            vec![position("to", 1), position("from", 6)],
            json!({"action":"move","from":6,"to":1}),
        ),
        (
            "loop",
            vec![text_option("mode", "queue")],
            json!({"action":"loop","mode":"queue"}),
        ),
        (
            "lyrics",
            vec![position("page", 2)],
            json!({"action":"lyrics","page":2}),
        ),
        ("shuffle", vec![], json!({"action":"shuffle"})),
        (
            "seek",
            vec![position("seconds", 10)],
            json!({"action":"seek","seconds":10}),
        ),
        ("previous", vec![], json!({"action":"previous"})),
        (
            "play-next",
            vec![text_option("song", MBID)],
            json!({"recording_mbid":MBID,"play_next":true}),
        ),
    ] {
        let (status, body) = if name == "lyrics" {
            (
                "200 OK",
                r#"{"kind":"lyrics","description":"Fixture lyric"}"#,
            )
        } else {
            ("204 No Content", "")
        };
        let (music, served) = serve(status, body.to_owned()).await;
        let sub = json!({"name": name, "type": 1, "options": options});
        let at = interaction(2, "10", "music", sub);
        let commands = commands(Arc::new(music));
        let job = commands.accept(&at, &cache(Some(20))).unwrap();
        let requested_at_ms = (at.id.get() >> 22) + DISCORD_EPOCH_MS;
        let MusicCommands { music, replies, .. } = commands;
        MusicCommands::run(music, Arc::clone(&replies), at.clone(), job).await;
        if name == "lyrics" {
            let replies = Arc::into_inner(replies).expect("sole owner");
            let sent = replies.0.into_inner().unwrap().remove(0);
            let embed = sent.data.unwrap().embeds.unwrap().remove(0);
            assert_eq!(*replies.1.lock().unwrap(), ["defer", "complete"]);
            let (discord, patched) = serve("204 No Content", String::new()).await;
            let port = discord.origin.rsplit_once(':').unwrap().1.parse().unwrap();
            let http = RoomHttp::for_loopback_test(port).unwrap();
            http.complete_lyrics(&at, embed).await.unwrap();
            let request = patched.await.unwrap();
            assert!(request.starts_with("PATCH /api/v10/webhooks/2/token/messages/@original "));
            assert!(!request.to_ascii_lowercase().contains("lrclib"));
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            let payload: Json = serde_json::from_str(body).unwrap();
            assert_eq!(payload["embeds"][0]["description"], "Fixture lyric");
            assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
        }
        let wire = served.await.unwrap();
        let (headers, body) = wire.split_once("\r\n\r\n").unwrap();
        let route = if name == "play-next" {
            expected["requested_at_ms"] = requested_at_ms.into();
            "play"
        } else {
            "control"
        };
        assert!(headers.starts_with(&format!("POST /internal/session/{route} HTTP/1.1")));
        assert!(headers.contains("x-music-signature:"));
        let mut body: Json = serde_json::from_str(body).unwrap();
        let fields = body.as_object_mut().unwrap();
        for (field, value) in [("guild_id", "10"), ("channel_id", "20"), ("member_id", "7")] {
            assert_eq!(fields.remove(field), Some(json!(value)));
        }
        let expires_at_ms = fields
            .remove("expires_at_ms")
            .and_then(|expires| expires.as_u64())
            .unwrap();
        if name == "remove-mine" {
            let invoked_at_ms = fields
                .remove("invoked_at_ms")
                .and_then(|invoked| invoked.as_u64())
                .unwrap();
            assert_eq!(invoked_at_ms, requested_at_ms);
            assert!(invoked_at_ms < expires_at_ms);
        }
        assert_eq!(body, expected);
    }
}

#[tokio::test]
async fn boot_wires_music_only_with_the_gate_and_a_lowercase_key() {
    let key = hex::encode(rand::random::<[u8; 32]>());
    let upper = key.to_uppercase();
    let on = HashMap::from([
        ("TWO_MUSIC_ENABLED", "1"),
        ("MUSIC_CONTROL_HMAC", key.as_str()),
    ]);
    assert!(from_vars(10, "token".into(), music_only(), None, &on).is_some());
    for (gate, key) in [("0", key.as_str()), ("1", upper.as_str())] {
        let vars = HashMap::from([("TWO_MUSIC_ENABLED", gate), ("MUSIC_CONTROL_HMAC", key)]);
        assert!(from_vars(10, "token".into(), music_only(), None, &vars).is_none());
    }
}

#[test]
fn only_a_32_byte_lowercase_key_is_accepted() {
    let key = hex::encode(rand::random::<[u8; 32]>());
    let upper = format!("A{}", &key[1..]);
    for bad in ["ab", upper.as_str()] {
        assert!(SignedMusic::new(bad).is_none(), "{bad}");
    }
    assert_eq!(
        SignedMusic::new(&key).unwrap().origin,
        "http://music.internal"
    );
}

#[test]
fn search_requests_carry_a_to_music_envelope_over_the_exact_target() {
    let key: [u8; 32] = rand::random();
    let music = SignedMusic::new(&hex::encode(key)).unwrap();
    let target = "/internal/search";
    let body = br#"{"q":"a b&c"}"#;
    let request = music.signed_post(target, body.to_vec(), 1_000).unwrap();
    assert_eq!(
        request.uri().to_string(),
        format!("http://music.internal{target}")
    );
    let header = |name| request.headers()[name].to_str().unwrap().to_owned();
    let mut nonce = [0; 16];
    hex::decode_to_slice(header("x-music-nonce"), &mut nonce).unwrap();
    let envelope = Envelope {
        method: "POST",
        target,
        body,
        timestamp: header("x-music-timestamp").parse().unwrap(),
        nonce,
    };
    let tag = hex::decode(header("x-music-signature")).unwrap();
    assert!(envelope.verify(&key, Direction::ToMusic, 1_000, &tag, |_, _| true));
    assert!(!envelope.verify(&key, Direction::ToBot, 1_000, &tag, |_, _| true));
    let again = music.signed_post(target, body.to_vec(), 1_000).unwrap();
    assert_ne!(again.headers()["x-music-nonce"], header("x-music-nonce"));
}

fn complete(request: &[u8]) -> bool {
    let text = String::from_utf8_lossy(request);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "));
    body.len() >= length.and_then(|value| value.parse().ok()).unwrap_or(0)
}

/// Serve one canned HTTP response and return the request it received.
async fn serve(status: &str, body: String) -> (SignedMusic, tokio::task::JoinHandle<String>) {
    let length = body.len();
    let reply =
        format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}");
    serve_raw(reply, Duration::ZERO).await
}

#[tokio::test]
async fn reservation_requires_matching_attempt_echo() {
    for attempt in ["live", "other"] {
        let (music, _) = serve("200 OK", r#""live""#.to_owned()).await;
        let reserved = music.reserve_autoplay(b"{}", attempt).await;
        assert_eq!(reserved, attempt == "live");
    }
}

#[tokio::test]
async fn pending_duplicate_replies_privately_to_play_and_play_next() {
    for (name, next) in [("play", false), ("play-next", true)] {
        let (music, served) = serve("200 OK", r#"{"kind":"already_queued"}"#.to_owned()).await;
        let commands = commands(Arc::new(music));
        let sub = json!({"name": name, "type": 1,
            "options": [{"name": "song", "type": 3, "value": MBID}]});
        let interaction = interaction(2, "10", "music", sub);
        let job = commands.accept(&interaction, &cache(Some(20))).unwrap();
        let discord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = RoomHttp::for_loopback_test(discord.local_addr().unwrap().port()).unwrap();
        let posted = tokio::spawn(async move {
            let ack = "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n";
            let (defer, _) = exchange_open(&discord, ack).await;
            let (edit, _) = exchange_open(&discord, ack).await;
            (defer, edit)
        });
        MusicCommands::run(commands.music, Arc::new(http), interaction, job).await;

        let request = served.await.unwrap();
        assert!(request.starts_with("POST /internal/session/play HTTP/1.1\r\n"));
        let body: Json = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["play_next"].as_bool(), next.then_some(true));
        let (defer, edit) = tokio::time::timeout(Duration::from_secs(5), posted)
            .await
            .expect("Discord received the defer and original response edit")
            .unwrap();
        assert!(defer.starts_with("POST /api/v10/interactions/"));
        let defer: Json = serde_json::from_str(defer.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(defer["type"], 5);
        assert_eq!(defer["data"]["flags"], 64);
        assert!(edit.starts_with("PATCH /api/v10/webhooks/2/token/messages/@original "));
        let edit: Json = serde_json::from_str(edit.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(edit["content"], "Already in your queue");
        assert_eq!(edit["allowed_mentions"]["parse"], json!([]));
    }
}

#[tokio::test]
async fn play_signs_the_resolved_recording_and_voice_context_and_requires_enqueue_confirmation() {
    let at = Invocation {
        guild_id: 10,
        channel_id: 20,
        member_id: 30,
        roles: vec![40],
        requested_at_ms: None,
    };
    for (status, reply, expected) in [
        ("204 No Content", "", Ok(Reply::Done)),
        ("200 OK", "", Err(ControlError::Unavailable)),
        (
            "409 Conflict",
            r#"{"kind":"already_queued"}"#,
            Err(ControlError::Unavailable),
        ),
        (
            "200 OK",
            r#"{"kind":"unknown_marker"}"#,
            Err(ControlError::Unavailable),
        ),
        (
            "200 OK",
            r#"{"kind":"already_queued","member_id":"30"}"#,
            Err(ControlError::Unavailable),
        ),
    ] {
        let (music, served) = serve(status, reply.to_owned()).await;
        let request = Control::Play("ABCDEF00-0000-4000-8000-000000000001".to_owned());
        assert_eq!(music.control(at.clone(), request).await, expected);
        let wire = served.await.unwrap();
        assert!(wire.starts_with("POST /internal/session/play HTTP/1.1\r\n"));
        assert!(wire.contains("x-music-signature:"));
        let (_, body) = wire.split_once("\r\n\r\n").unwrap();
        let mut body: Json = serde_json::from_str(body).unwrap();
        assert!(
            body.as_object_mut()
                .unwrap()
                .remove("expires_at_ms")
                .unwrap()
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(
            body,
            serde_json::json!({
                "guild_id": at.guild_id.to_string(), "channel_id": at.channel_id.to_string(),
                "member_id": at.member_id.to_string(), "recording_mbid": "abcdef00-0000-4000-8000-000000000001",
            })
        );
    }
}

#[tokio::test]
async fn a_full_pool_or_queue_replies_privately_to_play_and_play_next() {
    let pool = (
        r#"{"kind":"pool_busy"}"#,
        "All music slots are busy. Try again in a moment.",
    );
    let queue = (
        r#"{"kind":"queue_full"}"#,
        "The queue is full, so nothing was added. Try again when a song ends.",
    );
    for (name, next, (kind, expected)) in [
        ("play", false, pool),
        ("play-next", true, pool),
        ("play", false, queue),
        ("play-next", true, queue),
    ] {
        let (music, served) = serve("200 OK", kind.to_owned()).await;
        let commands = commands(Arc::new(music));
        let sub = json!({"name": name, "type": 1,
            "options": [{"name": "song", "type": 3, "value": MBID}]});
        let interaction = interaction(2, "10", "music", sub);
        let job = commands.accept(&interaction, &cache(Some(20))).unwrap();
        let discord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = RoomHttp::for_loopback_test(discord.local_addr().unwrap().port()).unwrap();
        let posted = tokio::spawn(async move {
            let ack = "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n";
            let (defer, _) = exchange_open(&discord, ack).await;
            let (edit, _) = exchange_open(&discord, ack).await;
            (defer, edit)
        });
        MusicCommands::run(commands.music, Arc::new(http), interaction, job).await;

        let request = served.await.unwrap();
        assert!(request.starts_with("POST /internal/session/play HTTP/1.1\r\n"));
        let body: Json = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["play_next"].as_bool(), next.then_some(true));

        let (defer, edit) = tokio::time::timeout(Duration::from_secs(5), posted)
            .await
            .expect("Discord received both the defer and original response edit")
            .unwrap();
        assert!(defer.starts_with("POST /api/v10/interactions/"));
        let defer: Json = serde_json::from_str(defer.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(defer["type"], 5);
        assert_eq!(defer["data"]["flags"], 64);
        assert!(edit.starts_with("PATCH /api/v10/webhooks/2/token/messages/@original "));
        let edit: Json = serde_json::from_str(edit.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(edit["content"], expected);
        assert_eq!(edit["allowed_mentions"]["parse"], json!([]));
    }
}

#[tokio::test]
async fn play_conflicts_and_upstream_failures_keep_their_existing_messages() {
    let at = Invocation {
        guild_id: 10,
        channel_id: 20,
        member_id: 7,
        ..Invocation::default()
    };
    for (control, expected) in [
        (Control::Play(MBID.into()), UNAVAILABLE),
        (
            Control::PlayNext(MBID.into()),
            "Couldn't confirm the queue change. Check the queue before trying again.",
        ),
    ] {
        for (status, body) in [
            ("409 Conflict", ""),
            ("409 Conflict", r#"{"kind":"pool_busy"}"#),
            ("409 Conflict", r#"{"kind":"queue_full"}"#),
            ("503 Service Unavailable", ""),
            ("422 Unprocessable Content", ""),
            ("200 OK", r#"{"kind":"unknown__"}"#),
            ("200 OK", r#"{"kind":"pool_busy","channel":"20"}"#),
        ] {
            let (music, served) = serve(status, body.to_owned()).await;
            assert_eq!(
                execute(&music, at.clone(), control.clone(), &mut Extras::default()).await,
                expected
            );
            served.await.unwrap();
        }
    }
}

#[tokio::test]
async fn signed_player_controls_require_acknowledgment_and_match_the_readback_kind() {
    let at = Invocation {
        guild_id: 1,
        channel_id: 2,
        member_id: 3,
        roles: Vec::new(),
        requested_at_ms: None,
    };
    for (control, action, code, body, expected) in [
        (
            Control::Pause,
            "pause",
            "204 No Content",
            "",
            Ok(Reply::Done),
        ),
        (
            Control::Resume,
            "resume",
            "204 No Content",
            "",
            Ok(Reply::Done),
        ),
        (Control::Skip, "skip", "204 No Content", "", Ok(Reply::Done)),
        (
            Control::Stop,
            "stop",
            "200 OK",
            r#"{"kind":"pool_busy"}"#,
            Err(ControlError::Unavailable),
        ),
        (
            Control::Stop,
            "stop",
            "200 OK",
            r#"{"kind":"already_queued"}"#,
            Err(ControlError::Unavailable),
        ),
        (
            Control::Stop,
            "stop",
            "409 Conflict",
            "",
            Err(ControlError::Unavailable),
        ),
        (
            Control::NowPlaying,
            "np",
            "200 OK",
            r#"{"kind":"now_playing","song":null}"#,
            Ok(Reply::NowPlaying(None)),
        ),
        (
            Control::Timestamp,
            "timestamp",
            "200 OK",
            r#"{"kind":"timestamp","time":{"position_ms":354000,"duration_ms":429000}}"#,
            Ok(Reply::Timestamp(Some(PlaybackTime {
                position_ms: 354_000,
                duration_ms: 429_000,
            }))),
        ),
        (
            Control::Timestamp,
            "timestamp",
            "200 OK",
            r#"{"kind":"timestamp","time":{"position_ms":2,"duration_ms":1}}"#,
            Err(ControlError::Unavailable),
        ),
        (
            Control::Queue(3),
            "queue",
            "200 OK",
            r#"{"kind":"queue","page":2,"pages":2,"songs":[]}"#,
            Ok(Reply::Queue {
                page: 2,
                pages: 2,
                songs: vec![],
            }),
        ),
        (
            Control::Queue(3),
            "queue",
            "200 OK",
            r#"{"kind":"now_playing","song":null}"#,
            Err(ControlError::Unavailable),
        ),
    ] {
        let (music, served) = serve(code, body.to_owned()).await;
        assert_eq!(music.control(at.clone(), control.clone()).await, expected);
        let wire = served.await.unwrap();
        assert!(wire.starts_with("POST /internal/session/control HTTP/1.1\r\n"));
        let (_, body) = wire.split_once("\r\n\r\n").unwrap();
        let body: Json = serde_json::from_str(body).unwrap();
        assert_eq!(body["action"], action);
        if let Control::Queue(page) = control {
            assert_eq!(body["page"], page);
        }
    }
    assert_eq!(
        execute(&Stalled, at, Control::Skip, &mut Extras::default()).await,
        "Couldn't confirm the skip. Check what's playing before trying again."
    );
}

/// Write `reply`, then hold the connection open for `hold` before closing it.
async fn serve_raw(
    reply: String,
    hold: Duration,
) -> (SignedMusic, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = hex::encode(rand::random::<[u8; 32]>());
    let mut music = SignedMusic::new(&key).unwrap();
    music.origin = format!("http://{}", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (request, _socket) = exchange_open(&listener, &reply).await;
        tokio::time::sleep(hold).await;
        request
    });
    (music, served)
}

async fn exchange_open(
    listener: &tokio::net::TcpListener,
    reply: &str,
) -> (String, tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut socket, _) = listener.accept().await.unwrap();
    let (mut request, mut chunk) = (Vec::new(), [0; 4096]);
    while !complete(&request) {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    let _ = socket.write_all(reply.as_bytes()).await;
    (String::from_utf8_lossy(&request).into_owned(), socket)
}

#[tokio::test]
async fn search_reads_at_most_25_songs_and_fails_closed() {
    let row = r#"{"mbid":"m","title":"T","artist":"A","release":"R"}"#;
    let (music, served) = serve("200 OK", format!("[{}]", [row; 25].join(","))).await;
    let over = Err(ControlError::Unavailable);
    let notes = |count| "🎵".repeat(count);
    assert_eq!(
        music.search(&notes(81), soon()).await,
        over,
        "refused before any request"
    );
    assert_eq!(
        music
            .search(&notes(80), soon())
            .await
            .map(|songs| songs.len()),
        Ok(25)
    );
    let request = served.await.unwrap();
    assert!(request.starts_with("POST /internal/search HTTP/1.1\r\n"));
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: Json = serde_json::from_str(body).unwrap();
    assert_eq!(
        body["q"],
        notes(80),
        "the query travels intact and only in the signed body"
    );
    assert!(request.contains("x-music-signature: "));
    let control = music.control(Invocation::default(), Control::Skip).await;
    assert_eq!(control, Err(ControlError::Unavailable));
    let over = format!("[{}]", [row; 26].join(","));
    for (status, body) in [
        ("503 Service Unavailable", "[]".into()),
        ("200 OK", "{".into()),
        ("200 OK", over),
    ] {
        let (music, _served) = serve(status, body).await;
        assert_eq!(
            music.search("x", soon()).await,
            Err(ControlError::Unavailable)
        );
    }
}

#[tokio::test]
async fn search_refuses_positional_repeated_and_oversized_answers() {
    let positional = r#"[["0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0","T","A"]]"#.to_owned();
    let repeated = r#"[{"mbid":"m","mbid":"n","title":"T","artist":"A"}]"#.to_owned();
    let sized = |bytes: usize| {
        let pad = bytes - r#"[{"mbid":"m","title":"","artist":"A"}]"#.len();
        format!(
            r#"[{{"mbid":"m","title":"{}","artist":"A"}}]"#,
            "T".repeat(pad)
        )
    };
    let (music, _served) = serve("200 OK", sized(65_536)).await;
    assert_eq!(
        music.search("x", soon()).await.map(|songs| songs.len()),
        Ok(1)
    );
    for body in [positional, repeated, sized(65_537)] {
        let (music, _served) = serve("200 OK", body).await;
        assert_eq!(
            music.search("x", soon()).await,
            Err(ControlError::Unavailable)
        );
    }
}

/// Real time, so the headers and the first body byte arrive before the stall.
#[tokio::test]
async fn a_stalled_search_body_ends_at_the_two_second_deadline() {
    let stalled = "HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n[".to_owned();
    let (music, _served) = serve_raw(stalled, Duration::from_secs(5)).await;
    let started = std::time::Instant::now();
    assert_eq!(
        music.search("x", soon()).await,
        Err(ControlError::Unavailable)
    );
    let waited = started.elapsed();
    let window = Duration::from_secs(2)..Duration::from_millis(2_900);
    assert!(window.contains(&waited), "{waited:?}");
}

#[test]
fn a_search_expires_with_its_wait_and_never_past_the_relay_window() {
    let now = UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
    let at = |wait| expires_at_ms(now, wait);
    assert_eq!(at(Duration::from_millis(750)), Some(1_700_000_000_873));
    assert_eq!(at(Duration::from_secs(10)), Some(1_700_000_010_123));
    assert_eq!(at(Duration::from_secs(60)), Some(1_700_000_010_123));
    assert_eq!(at(Duration::MAX), Some(1_700_000_010_123));
    assert_eq!(at(Duration::ZERO), None);
    let before_epoch = UNIX_EPOCH - Duration::from_secs(20);
    assert_eq!(expires_at_ms(before_epoch, Duration::from_secs(1)), None);
    let just_before = UNIX_EPOCH - Duration::from_millis(1);
    assert_eq!(
        expires_at_ms(just_before, Duration::from_secs(1)),
        Some(999)
    );
}

/// The signed body and its expiry, for one served search to `deadline`.
async fn signed_expiry(deadline: Instant, late: Duration) -> (Json, u64) {
    let row = r#"[{"mbid":"m","title":"T","artist":"A"}]"#;
    let (music, served) = serve("200 OK", row.to_owned()).await;
    tokio::time::sleep(late).await;
    let found = music.search("rain", deadline).await;
    assert_eq!(found.map(|songs| songs.len()), Ok(1));
    let request = served.await.unwrap();
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: Json = serde_json::from_str(body).unwrap();
    let expires = body["expires_at_ms"].as_u64().unwrap();
    (body, expires)
}

fn wall_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(now.as_millis()).unwrap()
}

/// The signed expiry is the caller's own deadline, even when the search is
/// polled late, and never more than the two-second search timeout ahead.
#[tokio::test]
async fn the_signed_search_body_expires_at_the_callers_deadline() {
    let before = wall_ms();
    let deadline = Instant::now() + Duration::from_millis(1_500);
    let after = wall_ms();
    let (body, expires) = signed_expiry(deadline, Duration::from_millis(300)).await;
    assert_eq!(body.as_object().unwrap().len(), 2, "{body}");
    assert_eq!(body["q"], "rain");
    let window = before + 1_450..=after + 1_501;
    assert!(window.contains(&expires), "{expires} not in {window:?}");
    let before = wall_ms();
    let (_, expires) =
        signed_expiry(Instant::now() + Duration::from_secs(60), Duration::ZERO).await;
    let window = before + 1_950..=wall_ms() + 2_001;
    assert!(window.contains(&expires), "{expires} not in {window:?}");
}

#[tokio::test(start_paused = true)]
async fn a_failed_defer_stops_and_a_stalled_catalogue_still_answers() {
    let np = json!({"name": "np", "type": 1});
    let fake = Arc::new(Fake::default());
    let failing = Replies(Mutex::default(), Mutex::default(), true, None);
    let failed = answer(Arc::clone(&fake) as _, failing, (Some(20), 2), np.clone()).await;
    assert_eq!(*failed.1.lock().unwrap(), ["defer"]);
    assert!(fake.2.lock().unwrap().is_empty() && failed.0.lock().unwrap().is_empty());
    let down = answer(Arc::new(Stalled), Replies::default(), (Some(20), 2), np).await;
    assert_eq!(text(&down.0.lock().unwrap()[0]), UNAVAILABLE);
    let option = json!({"name": "song", "type": 3, "value": "x", "focused": true});
    let sub = json!({"name": "play", "type": 1, "options": [option]});
    let start = tokio::time::Instant::now();
    let turn = (Some(20), 4);
    answer(Arc::new(Stalled), Replies::default(), turn, sub.clone()).await;
    assert_eq!(start.elapsed(), SUGGEST);
    let fake = Arc::new(Fake::default());
    let queued = aged(Arc::clone(&fake) as _, 60_000, sub.clone()).await;
    assert!(fake.2.lock().unwrap().is_empty() && queued.1.lock().unwrap().is_empty());
    let at = |ms| UNIX_EPOCH + Duration::from_millis(DISCORD_EPOCH_MS + ms);
    assert_eq!(window_left(5_000 << 22, at(6_500)).as_millis(), 1_500);
    assert_eq!(window_left(5_000 << 22, at(4_000)).as_millis(), 3_000);
    let start = tokio::time::Instant::now();
    aged(Arc::new(Stalled), 1_500, sub.clone()).await;
    assert!(start.elapsed() < SUGGEST);
    let commands = commands(Arc::new(Fake::default()));
    let mut two = interaction(2, "10", "music", json!({"name": "skip", "type": 1}));
    if let Some(InteractionData::ApplicationCommand(data)) = &mut two.data {
        data.options.push(data.options[0].clone());
    }
    assert!(commands.accept(&two, &cache(Some(20))).is_none());
    let start = tokio::time::Instant::now();
    let slow = answer(Arc::new(Stalled), gate(), turn, sub).await;
    assert!(start.elapsed() <= Duration::from_secs(3) && slow.0.lock().unwrap().is_empty());
    let other = json!({"name": "other", "type": 3, "value": "x"});
    let number = json!({"name": "song", "type": 4, "value": "1", "focused": true});
    let page = json!({"name": "page", "type": 4, "value": 2});
    let song = json!({"name": "song", "type": 3, "value": "x"});
    for (kind, name, options) in [
        (2, "play", json!([other])),
        (4, "play", json!([other])),
        (4, "play", json!([number])),
        (2, "queue", json!([other])),
        (2, "np", json!([page])),
        (2, "play", json!([song, page])),
    ] {
        let sub = json!({"name": name, "type": 1, "options": options});
        let interaction = interaction(kind, "10", "music", sub);
        assert!(commands.accept(&interaction, &cache(Some(20))).is_none());
    }
}

#[tokio::test]
async fn one_member_holds_one_slot_and_another_member_still_answers() {
    let commands = MusicCommands {
        replies: Arc::new(gate()),
        ..commands(Arc::new(Fake::default()))
    };
    let from = |member, kind, sub| {
        let mut at = interaction(kind, "10", "music", sub);
        at.member.as_mut().unwrap().user.as_mut().unwrap().id = twilight_model::id::Id::new(member);
        Event::InteractionCreate(Box::new(InteractionCreate(at)))
    };
    let np = json!({"name": "np", "type": 1});
    let option = json!({"name": "song", "type": 3, "value": "x", "focused": true});
    let play = json!({"name": "play", "type": 1, "options": [option]});
    for _ in 0..2 {
        commands.observe(&from(7, 4, play.clone()), &cache(None));
    }
    assert_eq!(commands.jobs.available_permits(), JOBS - 1);
    for _ in 0..3 {
        commands.observe(&from(7, 2, np.clone()), &cache(None));
    }
    assert_eq!(commands.jobs.available_permits(), JOBS - 2);
    commands.observe(&from(8, 2, np), &cache(None));
    assert_eq!(commands.jobs.available_permits(), JOBS - 3);
}

/// Holds a search for the query "slow" until the test lets it go; other queries find a song.
struct SlowThenFast(Notify, Mutex<Vec<String>>);

impl MusicControl for SlowThenFast {
    fn search<'a>(&'a self, query: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        self.1.lock().unwrap().push(query.to_owned());
        Box::pin(async move {
            if query == "slow" {
                self.0.notified().await;
            }
            Ok(vec![song(MBID, query)])
        })
    }
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        unreachable!("autocomplete never reaches a session")
    }
}

#[tokio::test]
async fn a_newer_autocomplete_replaces_the_search_still_running() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    let logs = crate::tuning_test_support::Capture::default();
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    let music = Arc::new(SlowThenFast(Notify::new(), Mutex::default()));
    let commands = MusicCommands {
        replies: Arc::new(Replies::default()),
        ..commands(Arc::clone(&music) as _)
    };
    let typed = |text: &str, id: u64| {
        let option = json!({"name": "song", "type": 3, "value": text, "focused": true});
        let play = json!({"name": "play", "type": 1, "options": [option]});
        let mut at = interaction(4, "10", "music", play);
        at.id = twilight_model::id::Id::new(at.id.get() + id);
        (
            at.id.to_string(),
            Event::InteractionCreate(Box::new(InteractionCreate(at))),
        )
    };
    let (older, first) = typed("slow", 1);
    let (newer, second) = typed("slower", 2);
    tokio::time::timeout(Duration::from_secs(3), async {
        commands.observe(&first, &cache(Some(20)));
        while music.1.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(commands.jobs.available_permits(), JOBS - 1);
        commands.observe(&second, &cache(Some(20)));
        assert_eq!(
            commands.jobs.available_permits(),
            JOBS - 1,
            "one slot per member"
        );
        let command = commands.jobs.try_acquire_many(7);
        assert!(
            command.is_ok(),
            "every slot but the member's stays free for commands"
        );
        drop(command);
        while commands.jobs.available_permits() < JOBS {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("autocomplete finishes and releases its permit");
    let replies = commands.replies.0.lock().unwrap();
    let [reply] = replies.as_slice() else {
        panic!("the newest keystroke gets one reply, got {}", replies.len());
    };
    let choices = reply.data.as_ref().unwrap().choices.as_ref().unwrap();
    assert_eq!(choices.len(), 1);
    assert_eq!(music.1.lock().unwrap().as_slice(), ["slow", "slower"]);
    assert!(commands.busy.lock().unwrap().is_empty());
    let records = logs.records();
    let [replaced, reply, released] = records.as_slice() else {
        panic!(
            "expected exactly three autocomplete records, got {}: {records:?}",
            records.len()
        );
    };
    assert_eq!(replaced.fields["msg"], "music_play_autocomplete_replaced");
    assert_eq!(replaced.fields["previous_interaction_id"], older);
    assert_eq!(replaced.fields["search_in_flight"], "true");
    assert_eq!(reply.fields["msg"], "music_play_autocomplete_reply");
    assert_eq!(reply.fields["outcome"], "delivered");
    assert_eq!(reply.fields["choice_count"], "1");
    assert_eq!(released.fields["msg"], "music_play_autocomplete_released");
    for record in &records {
        assert_eq!(record.fields["interaction_id"], newer);
        assert!(!record.fields.contains_key("member_id") && !record.fields.contains_key("user_id"));
    }
    let text = format!("{records:?}");
    assert!(!text.contains("slow") && !text.contains("token"));
}

#[tokio::test(start_paused = true)]
async fn play_autocomplete_reports_a_reply_timeout_without_logging_other_suggestions() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    let logs = crate::tuning_test_support::Capture::default();
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    for name in ["play", "play-next", "remove-favorite"] {
        let song = json!({"name": "song", "type": 3, "value": "private", "focused": true});
        let sub = json!({"name": name, "type": 1, "options": [song]});
        answer(Arc::new(Fake::default()), gate(), (Some(20), 4), sub).await;
    }
    let records = logs.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].fields["msg"], "music_play_autocomplete_reply");
    assert_eq!(records[0].fields["outcome"], "timeout");
    assert!(!format!("{records:?}").contains("private"));
}

/// Records staff changes and answers with fixed settings.
#[derive(Default)]
struct Staffed(Mutex<Vec<(u64, Setting)>>);

impl MusicControl for Staffed {
    fn search<'a>(&'a self, _: &'a str, _: Instant) -> Pending<'a, Vec<Song>> {
        unreachable!("settings never search")
    }
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        unreachable!("settings never reach a session")
    }
    fn configure(&self, guild_id: u64, setting: Setting) -> Pending<'_, Settings> {
        self.0.lock().unwrap().push((guild_id, setting));
        let saved = Settings {
            stay_247: true,
            pause_when_empty: true,
            autoplay_mode: AutoplayMode::Radio,
            accent: Accent::Cover,
        };
        Box::pin(async move { Ok(saved) })
    }
}

/// Runs a staff subcommand from a member holding `permissions`, outside any voice channel.
async fn staff(permissions: Option<&str>, sub: Json) -> (Option<String>, Vec<(u64, Setting)>) {
    let music = Arc::new(Staffed::default());
    let commands = commands(Arc::clone(&music) as _);
    let mut at = interaction(2, "10", "music", sub);
    let mut member = json!(at.member.take());
    member["permissions"] = json!(permissions);
    at.member = serde_json::from_value(member).unwrap();
    let Some(job) = commands.accept(&at, &cache(None)) else {
        return (None, Vec::new());
    };
    MusicCommands::run(commands.music, Arc::clone(&commands.replies), at, job).await;
    let sent = commands.replies.0.lock().unwrap().pop().expect("one reply");
    let calls = music.0.lock().unwrap().drain(..).collect();
    (Some(text(&sent).to_owned()), calls)
}

#[tokio::test]
async fn only_manage_server_changes_guild_settings_and_needs_no_voice() {
    let command = |name, option, value| json!({"name": name, "type": 1, "options": [{"name": option, "type": 3, "value": value}]});
    let radio = command("autoplay", "mode", "radio");
    let stay = command("247", "mode", "on");
    for (permissions, sub, setting, saved) in [
        (
            "32",
            radio.clone(),
            Setting::Autoplay(AutoplayMode::Radio),
            "Autoplay is set to Community Radio.",
        ),
        (
            "32",
            command("autoplay", "mode", "similar"),
            Setting::Autoplay(AutoplayMode::Similar),
            "Autoplay is set to Similar.",
        ),
        (
            "32",
            command("autoplay", "mode", "off"),
            Setting::Autoplay(AutoplayMode::Off),
            "Autoplay is off.",
        ),
        (
            "32",
            stay.clone(),
            Setting::Stay247(true),
            "24/7 mode is on.",
        ),
        (
            "32",
            command("247", "mode", "off"),
            Setting::Stay247(false),
            "24/7 mode is off.",
        ),
        (
            "8",
            command("accent", "style", "cover"),
            Setting::Accent(Accent::Cover),
            "Card accent is set to cover color.",
        ),
    ] {
        let (text, calls) = staff(Some(permissions), sub).await;
        assert_eq!(text.as_deref(), Some(saved));
        assert_eq!(calls, [(10, setting)]);
    }
    for sub in [radio, stay] {
        for permissions in [None, Some("0"), Some("16")] {
            let (text, calls) = staff(permissions, sub.clone()).await;
            assert_eq!(
                text.as_deref(),
                Some("Only members with Manage Server can change music settings.")
            );
            assert!(calls.is_empty());
        }
    }
    let off_menu = json!({"name": "accent", "type": 1, "options": [{"name": "style", "type": 3, "value": "red"}]});
    let crossed = json!({"name": "np", "type": 1, "options": [{"name": "enabled", "type": 5, "value": true}]});
    let bare = json!({"name": "autoplay", "type": 1});
    for sub in [
        off_menu,
        crossed,
        bare,
        command("247", "mode", "radio"),
        command("autoplay", "mode", "on"),
    ] {
        assert_eq!(staff(Some("32"), sub).await, (None, Vec::new()));
    }
}

#[tokio::test]
async fn settings_travel_signed_in_the_body_and_answers_decode_strictly() {
    let saved =
        r#"{"stay_247":true,"pause_when_empty":true,"autoplay_mode":"radio","accent":"cover"}"#;
    for (setting, expected) in [
        (
            Setting::Accent(Accent::Cover),
            r#"{"guild_id":"10","accent":"cover"}"#,
        ),
        (
            Setting::Stay247(true),
            r#"{"guild_id":"10","stay_247":true}"#,
        ),
        (
            Setting::Autoplay(AutoplayMode::Radio),
            r#"{"guild_id":"10","autoplay_mode":"radio"}"#,
        ),
    ] {
        let (music, served) = serve("200 OK", saved.into()).await;
        assert_eq!(
            music.configure(10, setting).await,
            serde_json::from_str(saved).map_err(|_| ControlError::Unavailable)
        );
        let request = served.await.unwrap();
        assert!(request.starts_with("POST /internal/settings/v2 HTTP/1.1\r\n"));
        assert!(request.contains("x-music-signature: "));
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        assert_eq!(body, expected);
    }
    for body in [
        r#"[true,true,"radio","off"]"#,
        r#"{"stay_247":true,"pause_when_empty":true,"autoplay_mode":"off","accent":"off"}"#,
        r#"{"stay_247":true,"pause_when_empty":true,"autoplay_mode":"radio","autoplay_mode":"radio","accent":"off"}"#,
        r#"{"stay_247":true,"pause_when_empty":true,"autoplay_mode":"radio","accent":"red"}"#,
        r#"{"autoplay_mode":"radio"}"#,
        r#"{"stay_247":true,"pause_when_empty":true,"autoplay_mode":"radio","accent":"off","actor":"7"}"#,
    ] {
        let (music, _served) = serve("200 OK", body.into()).await;
        let answer = music
            .configure(10, Setting::Autoplay(AutoplayMode::Radio))
            .await;
        assert_eq!(answer, Err(ControlError::Unavailable));
    }
}

/// `/music` runs in its own spawned task, so `observe` opens the flow: an
/// unconfirmed control ends with the flow's exact `Ref:`, a success has none.
#[tokio::test]
async fn music_failure_in_a_flow_shows_its_reference_and_success_does_not() {
    for (music, failed) in [
        (Arc::new(Stalled) as Arc<dyn MusicControl>, true),
        (Arc::new(Fake::default()), false),
    ] {
        let commands = commands(music);
        let interaction = interaction(2, "10", "music", json!({"name": "skip", "type": 1}));
        let reference = two_bot_core::reference::Reference::from_snowflake(interaction.id.get());
        let event = Event::InteractionCreate(Box::new(InteractionCreate(interaction)));
        commands.observe(&event, &cache(Some(20)));
        while commands.jobs.available_permits() < JOBS {
            tokio::task::yield_now().await;
        }
        let sent = commands.replies.0.lock().unwrap().pop().expect("one reply");
        if failed {
            let expected = "Couldn't confirm the skip. Check what's playing before trying again.";
            assert_eq!(text(&sent), format!("{expected}\n-# Ref: {reference}"));
        } else {
            assert_eq!(text(&sent), "Skipped.");
        }
    }
}

#[tokio::test]
async fn unavailable_lyrics_show_the_flow_reference_and_other_answers_do_not() {
    let interaction = interaction(2, "10", "music", json!({"name": "lyrics", "type": 1}));
    let reference = two_bot_core::reference::Reference::from_snowflake(interaction.id.get());
    let unavailable = format!("Lyrics unavailable right now\n-# Ref: {reference}");
    let event = Event::InteractionCreate(Box::new(InteractionCreate(interaction)));
    let lyrics = |text| json!({"kind": "lyrics", "description": text}).to_string();
    let failed = lyrics("Lyrics unavailable right now");
    let none = lyrics("No lyrics for this song");
    for (case, voice, status, body, expected) in [
        (
            "Worker down",
            Some(20),
            "503 Down",
            "".into(),
            &*unavailable,
        ),
        ("provider down", Some(20), "200 OK", failed, &*unavailable),
        ("not in voice", None, "200 OK", lyrics("La"), NOT_IN_VOICE),
        (
            "no lyrics",
            Some(20),
            "200 OK",
            none,
            "No lyrics for this song",
        ),
        ("lyrics", Some(20), "200 OK", lyrics("La"), "La"),
    ] {
        let (worker, _served) = serve(status, body).await;
        let discord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = RoomHttp::for_loopback_test(discord.local_addr().unwrap().port()).unwrap();
        let fixture = commands(Arc::new(worker));
        let commands = MusicCommands {
            guild_id: fixture.guild_id,
            music: fixture.music,
            replies: Arc::new(http),
            jobs: fixture.jobs,
            busy: fixture.busy,
            owns: fixture.owns,
            lyrics: fixture.lyrics,
        };
        commands.observe(&event, &cache(voice));
        let exchange = async {
            let ack = "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n";
            exchange_open(&discord, ack).await;
            exchange_open(&discord, ack).await.0
        };
        let edit = tokio::time::timeout(Duration::from_secs(5), exchange).await;
        let edit = edit.expect("Discord received the defer and the lyrics edit");
        let edit: Json = serde_json::from_str(edit.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(edit["embeds"][0]["description"], expected, "{case}");
    }
}

const THIRD: &str = "22222222-3333-4444-8555-666666666666";

fn lacks(mbid: &str, title: &str, artist: &str) -> Song {
    Song {
        artist: artist.into(),
        ..missing(mbid, title)
    }
}

#[test]
fn only_one_exact_title_or_title_and_artist_match_is_confident() {
    let rows = [
        lacks(MBID, "Don't Stop", "Queen"),
        lacks(OTHER, "Don't Stop", "Other"),
        lacks(THIRD, "Dont Stop Believin'", "Journey"),
    ];
    for query in [
        "don't stop queen",
        "Queen - Don't  Stop!",
        "DONT STOP, Queen",
    ] {
        assert_eq!(confident(query, &rows), Some(&rows[0]), "{query}");
    }
    assert_eq!(confident("dont stop believin", &rows), Some(&rows[2]));
    for query in ["dont stop", "don stop", "journey", ""] {
        assert_eq!(confident(query, &rows), None, "{query}");
    }
}

#[tokio::test]
async fn a_missing_song_plays_live_when_one_candidate_is_clearly_meant() {
    let rows = || {
        vec![
            lacks(OTHER, "Lack", "Artist"),
            lacks(MBID, "Other", "Artist"),
        ]
    };
    for (name, next) in [("play", false), ("play-next", true)] {
        let fake = Fake(rows(), Some(Reply::LiveStarted), Mutex::default());
        let sub = json!({"name": name, "type": 1, "options": [{"name": "song", "type": 3, "value": "lack artist"}]});
        let (sent, calls) = reply(fake, Some(20), 2, sub).await;
        assert!(
            text(&sent).contains("may take a few seconds"),
            "{}",
            text(&sent)
        );
        let (at, control) = &calls[1];
        assert_eq!(control, &Control::LivePlay(OTHER.into(), next));
        assert!(at.requested_at_ms.is_some());
    }
    let fake = Fake(rows(), Some(Reply::RequestLimit), Mutex::default());
    let sub = json!({"name": "play", "type": 1, "options": [{"name": "song", "type": 3, "value": format!("request:{OTHER}")}]});
    let (sent, calls) = reply(fake, Some(20), 2, sub).await;
    assert_eq!(
        text(&sent),
        "Live plays are used up for now. Try again later."
    );
    assert_eq!(calls[0].1, Control::LivePlay(OTHER.into(), false));
    let fake = Fake(rows(), Some(Reply::QueueFull), Mutex::default());
    let sub = json!({"name": "play", "type": 1, "options": [{"name": "song", "type": 3, "value": "lack artist"}]});
    assert_eq!(text(&reply(fake, Some(20), 2, sub).await.0), QUEUE_FULL);
}

#[tokio::test]
async fn live_plays_sign_the_live_flag_and_decode_the_worker_kinds() {
    let at = Invocation {
        guild_id: 10,
        channel_id: 20,
        member_id: 30,
        roles: Vec::new(),
        requested_at_ms: Some(1_800_000_000_000),
    };
    for (kind, expected) in [
        ("live_started", Reply::LiveStarted),
        ("not_available", Reply::NotAvailable),
        ("request_limit", Reply::RequestLimit),
    ] {
        let (music, served) = serve("200 OK", format!(r#"{{"kind":"{kind}"}}"#)).await;
        let live = Control::LivePlay(MBID.to_uppercase(), true);
        assert_eq!(music.control(at.clone(), live).await, Ok(expected));
        let wire = served.await.unwrap();
        let body: Json = serde_json::from_str(wire.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["live"], true);
        assert!(
            body.get("live_limit").is_none(),
            "the Worker keeps no daily cap"
        );
        assert_eq!(body["play_next"], true);
        assert_eq!(body["recording_mbid"], MBID);
        assert_eq!(body["requested_at_ms"], 1_800_000_000_000u64);
    }
}

fn recording(n: u8) -> String {
    format!("00000000-0000-4000-8000-00000000000{n}")
}

fn press(custom_id: &str) -> Interaction {
    let mut value = serde_json::to_value(interaction(
        2,
        "10",
        "music",
        json!({"name": "skip", "type": 1}),
    ))
    .unwrap();
    value["type"] = 3.into();
    value["data"] = json!({"custom_id": custom_id, "component_type": 2});
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn an_unclear_miss_offers_three_buttons_with_exact_matches_first() {
    let rows = vec![
        lacks(&recording(1), "Other", "Artist"),
        lacks(&recording(2), "Song", "One"),
        lacks(&recording(3), "Song", "Two"),
        lacks(&recording(2), "Song", "One"),
        lacks(&recording(4), "Another", "Artist"),
    ];
    let fake = Fake(rows, None, Mutex::default());
    let sub = json!({"name": "play-next", "type": 1, "options": [{"name": "song", "type": 3, "value": "song"}]});
    let (sent, _) = reply(fake, Some(20), 2, sub).await;
    let Some(Component::ActionRow(row)) = sent.data.unwrap().components.unwrap().pop() else {
        panic!("expected one row of buttons");
    };
    let ids: Vec<_> = row
        .components
        .iter()
        .map(|button| match button {
            Component::Button(button) => button.custom_id.clone().unwrap(),
            other => panic!("{other:?}"),
        })
        .collect();
    let want = [2, 3, 1].map(|n| format!("twmp:7:n:{}", recording(n)));
    assert_eq!(ids, want);
}

#[tokio::test]
async fn pressing_a_pick_plays_it_live_for_its_member_only() {
    let owner = MusicCommands {
        owns: Arc::new(is_pick),
        ..commands(Arc::new(Fake(
            Vec::new(),
            Some(Reply::LiveStarted),
            Mutex::default(),
        )))
    };
    let id = format!("twmp:7:n:{OTHER}");
    assert!(is_pick(&press(&id)) && !is_pick(&press("other")));
    let Some(Job::Run(Some(_), control)) = owner.accept(&press(&id), &cache(Some(20))) else {
        panic!("expected a live play");
    };
    assert_eq!(control, Control::LivePlay(OTHER.into(), true));
    for refused in [format!("twmp:8:n:{OTHER}"), format!("twmp:7:x:{OTHER}")] {
        assert!(
            owner.accept(&press(&refused), &cache(Some(20))).is_none(),
            "{refused}"
        );
    }
    let press = press(&id);
    let job = owner.accept(&press, &cache(Some(20))).unwrap();
    MusicCommands::run(owner.music, Arc::clone(&owner.replies), press, job).await;
    assert_eq!(*owner.replies.1.lock().unwrap(), ["respond", "complete"]);
    let clear = owner.replies.0.lock().unwrap().remove(0);
    assert_eq!(clear.kind, InteractionResponseType::UpdateMessage);
    let clear = clear.data.unwrap();
    assert_eq!(clear.components, Some(Vec::new()));
    assert_eq!(clear.content.as_deref(), Some("Getting that song..."));
    let sent = owner.replies.0.lock().unwrap().pop().unwrap();
    assert!(
        text(&sent).starts_with("Queued to play next."),
        "{}",
        text(&sent)
    );
}

#[tokio::test]
async fn a_live_play_the_worker_cannot_start_tells_the_member_to_try_again() {
    let (music, _) = serve("503 Service Unavailable", String::new()).await;
    let at = Invocation::default();
    assert_eq!(live_play(&music, at, MBID, false).await, LIVE_UNAVAILABLE);
}

#[tokio::test]
async fn a_denied_start_or_restart_tells_the_member_why_and_is_not_an_outage() {
    assert_start_refusal(
        "403 Forbidden",
        "You need to be in the voice channel and have permission to use music there.",
    )
    .await;
}

#[tokio::test]
async fn an_unverified_start_explains_the_failed_permission_check() {
    assert_start_refusal(
        "503 Service Unavailable\r\nx-music-permission: unverified",
        "Discord couldn't verify your permission to use music in this voice channel. Try again.",
    )
    .await;
}

async fn assert_start_refusal(response: &str, expected: &str) {
    for control in [
        Control::Play(MBID.into()),
        Control::PlayNext(MBID.into()),
        Control::LivePlay(MBID.into(), false),
        Control::Resume,
        Control::Previous,
    ] {
        let (music, _) = serve(response, String::new()).await;
        let at = Invocation::default();
        let text = execute(&music, at, control, &mut Extras::default()).await;
        assert_eq!(text, expected);
    }
    let (music, _) = serve(response, String::new()).await;
    let text = queue_playlist(&music, &Invocation::default(), vec![MBID.into()]).await;
    assert_eq!(text, expected);
}

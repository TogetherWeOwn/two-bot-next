//! A new process starts while the old one still runs, and Discord refuses one of them the
//! session. Discord sends an event only to the sessions that exist when it happens, so
//! until the new process has one, only the old process can save voice visits and XP.

use two_bot_core::funnel::{format_iso_millis, now_millis_for_test};
use two_bot_core::{OnboardingGates, OnboardingMode};
use two_bot_discord::LevelingRuntime;

use super::restart::saved;
use super::*;

mod window;

const OLD_FRIEND: u64 = MEMBER + 1;
const NEWCOMER: u64 = MEMBER + 2;
const ROOM: u64 = 500;

/// Both processes connect here, in the order that the test accepts them.
struct Discord {
    listener: TcpListener,
    url: String,
}

/// One connection, greeted only when the test says so.
struct Link {
    frames: mpsc::Sender<Value>,
    auth: mpsc::Receiver<Value>,
    task: JoinHandle<()>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Discord {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("ws://127.0.0.1:{port}");
        Self { listener, url }
    }

    async fn accept(&self) -> Link {
        let (stream, _) = self.listener.accept().await.unwrap();
        let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
        let (frames, mut queue) = mpsc::channel::<Value>(16);
        let (authenticated, auth) = mpsc::channel(4);
        let task = tokio::spawn(async move {
            loop {
                let answer = tokio::select! {
                    frame = queue.recv() => match frame {
                        Some(frame) => frame,
                        None => return,
                    },
                    message = ws.next() => {
                        let Some(Ok(message)) = message else { return };
                        let Some(text) = message.as_text() else { continue };
                        let packet: Value = serde_json::from_str(text).unwrap();
                        match packet["op"].as_u64() {
                            Some(1) => json!({"op":11,"d":null}),
                            Some(2 | 6) => {
                                authenticated.send(packet).await.unwrap();
                                continue;
                            }
                            _ => continue,
                        }
                    }
                };
                if ws.send(Message::text(answer.to_string())).await.is_err() {
                    return;
                }
            }
        });
        Link { frames, auth, task }
    }

    /// The next connection asks to resume `SESSION`.
    async fn resumes(&self) -> Link {
        let mut link = self.accept().await;
        let auth = link.greet().await;
        assert_eq!(
            (&auth["op"], &auth["d"]["session_id"]),
            (&json!(6), &json!(SESSION))
        );
        link
    }

    async fn start(&self, bench: &Bench) -> Runner {
        let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(bench.mock.origin())).unwrap();
        let leveling = LevelingRuntime::new(
            bench.db.pool().clone(),
            Arc::new(executor.clone()),
            server(),
            OnboardingGates {
                mode: OnboardingMode::Legacy,
                dry_run: true,
            },
        );
        let runtime = bench.runtime(executor);
        lost_session::run_with(
            bench,
            runtime,
            Some(leveling),
            &self.url,
            &self.url,
            |_, _| {},
        )
        .await
    }

    /// The old process, in `SESSION` at sequence 3. The member is in a room.
    async fn old_process(&self, bench: &Bench) -> (Link, Runner) {
        let runner = self.start(bench).await;
        let link = self.resumes().await;
        link.send(resumed(2)).await;
        link.send(voice(3, MEMBER, Some(ROOM))).await;
        saved(bench, 3).await;
        (link, runner)
    }

    /// A new process whose RESUME Discord refuses. It is connected again, and waits for
    /// Hello.
    async fn refused_process(&self, bench: &Bench) -> (Link, Runner) {
        let runner = self.start(bench).await;
        self.refuse(self.resumes().await).await;
        let link = self.accept().await;
        (link, runner)
    }

    async fn refuse(&self, link: Link) {
        link.send(json!({"op":9,"d":false})).await;
        // It closes the connection.
        while !link.task.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Discord accepts IDENTIFY. The list has whoever is in the room now.
    async fn begin(&self, link: &Link, session: &str, in_room: &[u64]) {
        let mut begins = ready(&self.url, session);
        begins["d"]["guilds"] = json!([{"id":server().to_string(),"unavailable":true}]);
        link.send(begins).await;
        link.send(list(2, in_room)).await;
    }
}

impl Link {
    /// A process that stopped does not read it.
    async fn send(&self, frame: Value) {
        let _ = self.frames.send(frame).await;
    }

    /// Hello. Returns IDENTIFY or RESUME.
    async fn greet(&mut self) -> Value {
        self.send(json!({"op":10,"d":{"heartbeat_interval":45000}}))
            .await;
        self.auth.recv().await.expect("the process authenticates")
    }
}

fn voice(seq: u64, member: u64, room: Option<u64>) -> Value {
    json!({"op":0,"s":seq,"t":"VOICE_STATE_UPDATE","d":{
        "guild_id":server().to_string(),"user_id":member.to_string(),
        "channel_id":room.map(|room| room.to_string()),"session_id":format!("voice-{member}"),
        "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_video":false,
        "suppress":false,
        "member":{"user":{"id":member.to_string(),"username":"mock-member","discriminator":"0",
            "bot":false},"roles":[],"deaf":false,"mute":false,"flags":0,
            "joined_at":joined_at_wire(JOINED_AT)}}})
}

fn list(seq: u64, in_room: &[u64]) -> Value {
    let mut list = lost_session::snapshot(seq, None);
    list["d"]["voice_states"] = in_room
        .iter()
        .map(|member| {
            let mut state = voice(0, *member, Some(ROOM))["d"].take();
            state.as_object_mut().unwrap().remove("guild_id");
            state
        })
        .collect();
    list
}

impl Runner {
    /// The members came `seconds` ago. A visit under a minute earns nothing.
    fn been_in_the_room(&self, members: &[u64], seconds: i64) {
        let since = format_iso_millis(now_millis_for_test() - seconds * 1000);
        let mut open = self.pipeline.handlers().voice_sessions.lock().unwrap();
        for member in members {
            open.start(server(), *member, ROOM, since.clone(), None);
        }
    }
}

impl Bench {
    /// Wait until a process saved `sequence` in `session`. False if `runner` stops first.
    async fn reaches(&self, runner: &Runner, session: &str, sequence: u64) -> bool {
        loop {
            let saved = self.store().load().await.unwrap();
            if saved
                .is_some_and(|saved| (&*saved.session_id, saved.sequence) == (session, sequence))
            {
                return true;
            }
            if runner.task.is_finished() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The voice visits in the order they were saved, without the times.
    async fn voice(&self) -> Vec<(u64, String)> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT member_id, event_type FROM events
             WHERE event_type IN ('voice_session_start', 'voice_session_end') ORDER BY id",
        )
        .fetch_all(self.db.pool())
        .await
        .unwrap();
        rows.into_iter()
            .map(|(member, event)| (member.parse().unwrap(), event))
            .collect()
    }

    async fn voice_xp(&self) -> Vec<(u64, i64)> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT member_id, voice_xp FROM member_levels WHERE voice_xp > 0 ORDER BY member_id",
        )
        .fetch_all(self.db.pool())
        .await
        .unwrap();
        rows.into_iter()
            .map(|(member, xp)| (member.parse().unwrap(), xp))
            .collect()
    }
}

fn start(member: u64) -> (u64, String) {
    (member, "voice_session_start".into())
}

fn end(member: u64) -> (u64, String) {
    (member, "voice_session_end".into())
}

/// Two members leave after two minutes, one before and one after IDENTIFY. A third joins,
/// and leaves once the new process has its list. No start, end or XP is lost or doubled.
#[tokio::test]
async fn onboarding_queue_voice_and_xp_outlive_a_refused_handover() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let (old_link, old) = discord.old_process(&bench).await;
        old_link.send(voice(4, OLD_FRIEND, Some(ROOM))).await;
        saved(&bench, 4).await;
        old.been_in_the_room(&[MEMBER, OLD_FRIEND], 120);

        let (mut link, new) = discord.refused_process(&bench).await;
        old_link.send(voice(5, MEMBER, None)).await;
        bench.reaches(&old, SESSION, 5).await;
        assert_eq!(link.greet().await["op"], 2);
        old_link.send(voice(6, OLD_FRIEND, None)).await;
        old_link.send(voice(7, NEWCOMER, Some(ROOM))).await;
        bench.reaches(&old, SESSION, 7).await;

        discord.begin(&link, "next", &[NEWCOMER]).await;
        link.send(voice(3, NEWCOMER, None)).await;
        assert!(bench.reaches(&new, "next", 3).await);
        assert_eq!(
            (bench.voice().await, bench.voice_xp().await),
            (
                vec![
                    start(MEMBER),
                    start(OLD_FRIEND),
                    end(MEMBER),
                    end(OLD_FRIEND),
                    start(NEWCOMER),
                    end(NEWCOMER),
                ],
                vec![(MEMBER, 10), (OLD_FRIEND, 10)],
            )
        );
        new.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The new process stops before it has a session. The old one goes on, and a third
/// resumes from there.
#[tokio::test]
async fn onboarding_queue_voice_outlives_a_new_process_that_stops_early() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let (old_link, old) = discord.old_process(&bench).await;
        let (link, new) = discord.refused_process(&bench).await;
        drop(link);
        new.stop().await;
        old_link.send(voice(4, MEMBER, None)).await;
        assert!(bench.reaches(&old, SESSION, 4).await, "the end is lost");
        old.stop().await;

        let third = discord.start(&bench).await;
        let mut link = discord.accept().await;
        let auth = link.greet().await;
        assert_eq!((&auth["op"], &auth["d"]["seq"]), (&json!(6), &json!(4)));
        link.send(voice(5, MEMBER, Some(ROOM))).await;
        link.send(resumed(6)).await;
        assert!(bench.reaches(&third, SESSION, 6).await);
        assert_eq!(
            bench.voice().await,
            [start(MEMBER), end(MEMBER), start(MEMBER)]
        );
        third.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The new process resumed the session, so Discord closes the connection of the old one
/// and refuses its RESUME. The new process goes on in the session, and could resume it at
/// any time. The old one stops.
#[tokio::test]
async fn onboarding_queue_resumed_session_outlives_the_process_before() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let (old_link, old) = discord.old_process(&bench).await;
        let new = discord.start(&bench).await;
        let link = discord.resumes().await;
        link.send(resumed(4)).await;
        assert!(bench.reaches(&new, SESSION, 4).await);

        old_link.send(json!({"op":7,"d":null})).await;
        discord.refuse(discord.resumes().await).await;
        let again = discord.accept().await;
        again
            .send(json!({"op":10,"d":{"heartbeat_interval":45000}}))
            .await;
        discord.begin(&again, "late", &[MEMBER]).await;
        let refusal = failure(old).await;
        assert!(refusal.contains("record changed from outside"), "{refusal}");
        let left = bench.store().load().await.unwrap().unwrap();
        assert_eq!(
            (&*left.session_id, left.sequence, &*left.resume_url),
            (SESSION, 4, &*discord.url),
            "the new process can resume its session"
        );

        link.send(voice(5, OLD_FRIEND, Some(ROOM))).await;
        link.send(voice(6, OLD_FRIEND, None)).await;
        assert!(bench.reaches(&new, SESSION, 6).await, "the visit is lost");
        assert_eq!(
            bench.voice().await,
            [start(MEMBER), start(OLD_FRIEND), end(OLD_FRIEND)]
        );
        new.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// A start that must not resume clears the address, for example because an operator said
/// so. The old process saves once more between the read and that.
#[tokio::test]
async fn onboarding_queue_start_that_may_not_resume_leaves_no_address() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let url = "ws://127.0.0.1:1";
        let (old, new) = (bench.store(), bench.store());
        let save = async |seq| {
            old.commit_dispatch(&checkpoint(SESSION, seq, url), FunnelBatch::default())
                .await
                .unwrap();
        };
        save(2).await;
        let (saved, _) = new.load_for_boot().await.unwrap();
        assert_eq!(saved.unwrap().resume_url, url);
        save(3).await;
        new.clear().await.unwrap();
        let left = bench.store().load().await.unwrap().unwrap();
        assert_eq!((left.sequence, &*left.resume_url), (3, ""));
    })
    .await;
    bench.finish(result).await;
}

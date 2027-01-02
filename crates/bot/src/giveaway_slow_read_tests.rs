//! A slow Discord read must not cost a member their giveaway click.
//!
//! Clicks go through `CommandRuntime`, the saved send lane and the real
//! transport. Discord is a local double that answers each read after [`SLOW`],
//! on a clock that only the test moves. That is longer than a click can wait and
//! shorter than the read's own five seconds.

use super::*;
use crate::discord_test_common::{
    MockRest as Discord, RestRequest as Request, ScriptedResponse as Answer,
};
use serde_json::{json, Value};
use two_bot_core::send_admission::{PgSendAdmission, SendCooldown};
use two_bot_discord::DiscordError;
use two_bot_testsupport::TestDatabase;

/// A placeholder, never a credential.
const TOKEN: &str = "giveaway-slow-read-fixture";
const GIVEAWAY: u64 = 7_000;
const MEMBER: u64 = 7_100;
const BOT: u64 = 7_200;
const SLOW: Duration = Duration::from_secs(4);
/// Discord drops an interaction that has no answer by then.
const DISCORD_WAITS: Duration = Duration::from_secs(3);

const ENTERED: &str = "You entered the giveaway.";
const ALREADY_ENTERED: &str = "You already entered this giveaway.";

/// The tests share the giveaway lock of the process, so they take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Copy, Debug)]
enum Read {
    /// One page, as the audit mirror reads it.
    Ordinary,
    /// The search for a post that was sent just before the bot stopped.
    Recovery,
    /// The list of the bot's servers, for which other calls wait in line.
    Servers,
}

#[derive(Debug, PartialEq)]
struct Click {
    acknowledged: bool,
    reply: Option<String>,
}

impl Click {
    fn answered(reply: &str) -> Self {
        Self {
            acknowledged: true,
            reply: Some(reply.to_owned()),
        }
    }

    fn ignored() -> Self {
        Self {
            acknowledged: false,
            reply: None,
        }
    }
}

fn lost_post_nonce() -> String {
    two_bot_core::lfg::lfg_nonce("lost-post")
}

fn history(channel: u64, ids: std::ops::Range<u64>, nonce: Option<&str>) -> Answer {
    let rows = ids.rev().map(|id| {
        json!({"id": id.to_string(), "channel_id": channel.to_string(),
               "author": {"id": BOT.to_string()}, "nonce": nonce})
    });
    Answer::json(200, rows.collect())
}

fn answer(request: &Request, reads: &Mutex<VecDeque<Answer>>) -> Answer {
    match request.method.as_str() {
        "GET" => {
            let next = reads.lock().unwrap().pop_front();
            next.expect("an expected read").delayed(SLOW)
        }
        "POST" if request.path.ends_with("/callback") => Answer::status(204),
        _ => Answer::json(200, json!({"id": "7300"})),
    }
}

struct World {
    db: TestDatabase,
    discord: Discord,
    runtime: Arc<CommandRuntime>,
    /// Background jobs build their own executor and lane client.
    jobs: ActionExecutor,
    channel: u64,
    _clock: std::sync::mpsc::Sender<()>,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl World {
    /// An open giveaway in `channel`, and a Discord with these history pages.
    async fn start(channel: u64, reads: Vec<Answer>) -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP giveaway slow reads: TWO_TEST_DATABASE_URL is not set");
            return None;
        };
        let turn = TURN.lock().await;
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable database");
        let reads = Mutex::new(VecDeque::from(reads));
        let discord = Discord::with_responder(move |request| answer(request, &reads)).await;
        let executor = || {
            let lane = PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap();
            ActionExecutor::with_admission(TOKEN.into(), Some(discord.origin()), Arc::new(lane))
                .unwrap()
        };
        let runtime = CommandRuntime::new(
            db.pool().clone(),
            executor(),
            router_with_commands(gates(true, true)),
            GUILD,
            true,
        );
        let mut create = slash(
            "giveaway",
            Some(channel),
            vec![option(
                "create",
                CommandOptionValue::SubCommand(vec![
                    option("prize", CommandOptionValue::String("Test prize".into())),
                    option("duration", CommandOptionValue::Integer(60)),
                    option("winners", CommandOptionValue::Integer(1)),
                ]),
            )],
        );
        create.id = Id::new(GIVEAWAY);
        runtime.on_interaction(&create).await;
        let jobs = executor();
        // Tokio leaves a paused clock alone while a blocking task runs.
        let (clock, held) = std::sync::mpsc::channel();
        tokio::task::spawn_blocking(move || held.recv());
        tokio::time::pause();
        Some(Self {
            db,
            discord,
            runtime,
            jobs,
            channel,
            _clock: clock,
            _turn: turn,
        })
    }

    /// Move the clock until `done`, for at most `limit`. Each step first
    /// leaves the real sockets and the database some real time.
    async fn pass_until(&self, limit: Duration, done: impl Fn() -> bool) -> bool {
        let end = Instant::now() + limit;
        while !done() {
            if Instant::now() >= end {
                return false;
            }
            let real = || std::thread::sleep(Duration::from_millis(10));
            tokio::task::spawn_blocking(real).await.unwrap();
            tokio::time::advance(Duration::from_millis(20)).await;
        }
        true
    }

    /// Start a read and wait until Discord has its first request.
    async fn read(&self, read: Read) -> JoinHandle<Result<Option<String>, DiscordError>> {
        let (jobs, channel) = (self.jobs.clone(), self.channel.to_string());
        let reading = tokio::spawn(async move {
            match read {
                Read::Ordinary => {
                    let page = jobs.fetch_channel_messages(&channel, None, 100).await?;
                    Ok(page[0]["id"].as_str().map(str::to_owned))
                }
                Read::Recovery => {
                    let nonce = lost_post_nonce();
                    jobs.recover_message_by_nonce(&channel, &nonce, BOT).await
                }
                Read::Servers => Ok(jobs.servers().await?.iter().next().map(u64::to_string)),
            }
        });
        assert!(self.pass_until(SLOW, || self.reads() == 1).await);
        reading
    }

    fn reads(&self) -> usize {
        let requests = self.discord.requests();
        requests.iter().filter(|r| r.method == "GET").count()
    }

    async fn click(&self, id: u64) -> Click {
        self.clicks(vec![(id, MEMBER)]).await.remove(0)
    }

    /// Clicks at the same moment, each with its id and its member.
    async fn clicks(&self, clicks: Vec<(u64, u64)>) -> Vec<Click> {
        let clicked = Instant::now();
        let handlers: Vec<_> = clicks
            .iter()
            .map(|&(id, member)| self.handle_click(id, member))
            .collect();
        assert!(
            self.pass_until(DISCORD_WAITS * 2, || {
                handlers.iter().all(JoinHandle::is_finished)
            })
            .await,
            "the click handlers end"
        );
        for handler in handlers {
            handler.await.unwrap();
        }
        let outcome = |&(id, _): &(u64, u64)| self.outcome(id, clicked);
        clicks.iter().map(outcome).collect()
    }

    fn handle_click(&self, id: u64, member: u64) -> JoinHandle<()> {
        let mut interaction = slash("giveaway", Some(self.channel), Vec::new());
        interaction.kind = InteractionType::MessageComponent;
        interaction.data = Some(InteractionData::MessageComponent(Box::new(
            MessageComponentInteractionData {
                custom_id: format!("gw:{GIVEAWAY}"),
                component_type: ComponentType::Button,
                resolved: None,
                values: Vec::new(),
            },
        )));
        let mut interaction = from_member(interaction, member, Permissions::empty());
        interaction.id = Id::new(id);
        interaction.token = format!("click-{id}");
        let runtime = Arc::clone(&self.runtime);
        tokio::spawn(async move { runtime.on_interaction(&interaction).await })
    }

    fn outcome(&self, id: u64, clicked: Instant) -> Click {
        let requests = self.discord.requests();
        let to = |path: String| {
            let mut found = requests.iter().filter(move |r| r.path.ends_with(&path));
            let first = found.next();
            assert!(found.next().is_none(), "Discord got the same reply twice");
            first
        };
        let callback = to(format!("/click-{id}/callback"));
        let edit = to(format!("/click-{id}/messages/@original"));
        Click {
            acknowledged: callback.is_some_and(|r| r.received_at - clicked < DISCORD_WAITS),
            reply: edit.map(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                body["content"].as_str().unwrap().to_owned()
            }),
        }
    }

    async fn entries(&self) -> i64 {
        let id = GIVEAWAY.to_string();
        two_bot_core::giveaway_store::entry_count(self.db.pool(), GUILD_S, &id)
            .await
            .unwrap()
    }

    async fn close(self) {
        tokio::time::resume();
        self.discord.shutdown().await;
        self.db.close().await.expect("drop the test database");
    }
}

/// Click during a slow read, again while it goes on, and again after it.
async fn three_clicks(read: Read, pages: Vec<Answer>) {
    let all_pages = pages.len();
    let Some(world) = World::start(CHANNEL, pages).await else {
        return;
    };
    let reading = world.read(read).await;
    let first = world.click(1).await;
    let still_reading = !reading.is_finished();
    // A search sends its next page. The member clicks again during it.
    // Page 1 itself takes SLOW, so allow time for page 2 to arrive (matching line 286).
    assert!(
        world
            .pass_until(SLOW * 2, || world.reads() == all_pages)
            .await
    );
    let during = world.click(2).await;
    assert!(world.pass_until(SLOW * 2, || reading.is_finished()).await);
    let found = reading.await.unwrap();
    let after = world.click(3).await;
    let entries = world.entries().await;
    world.close().await;

    let clicks = [
        Click::answered(ENTERED),
        Click::answered(ALREADY_ENTERED),
        Click::answered(ALREADY_ENTERED),
    ];
    assert_eq!(
        (still_reading, [first, during, after], entries),
        (true, clicks, 1)
    );
    assert_eq!(found, Ok(Some("8000".into())), "the read still works");
}

#[tokio::test]
async fn a_slow_history_read_does_not_cost_a_click() {
    let page = history(CHANNEL, 8_000..8_001, None);
    three_clicks(Read::Ordinary, vec![page]).await;
}

#[tokio::test]
async fn a_slow_recovery_search_does_not_cost_a_click() {
    let full_page = history(CHANNEL, 8_001..8_101, None);
    let last_page = history(CHANNEL, 8_000..8_001, Some(&lost_post_nonce()));
    three_clicks(Read::Recovery, vec![full_page, last_page]).await;
}

#[tokio::test]
async fn a_slow_server_list_does_not_cost_a_click() {
    let servers = Answer::json(200, json!([{"id": "8000"}]));
    three_clicks(Read::Servers, vec![servers]).await;
}

#[tokio::test]
async fn a_slow_read_does_not_cost_a_click_of_a_group() {
    for (read, page) in [
        (Read::Ordinary, history(CHANNEL, 8_000..8_001, None)),
        (Read::Servers, Answer::json(200, json!([{"id": "8000"}]))),
    ] {
        let Some(world) = World::start(CHANNEL, vec![page]).await else {
            return;
        };
        let _reading = world.read(read).await;
        let group = (0..5).map(|n| (1 + n, MEMBER + n)).collect();
        let clicks = world.clicks(group).await;
        let entries = world.entries().await;
        world.close().await;
        let unanswered = clicks.iter().filter(|click| !click.acknowledged).count();
        assert_eq!((unanswered, entries), (0, 5), "{read:?}: {clicks:?}");
    }
}

/// These callers send a reply once and do not try again themselves.
#[tokio::test]
async fn replies_at_the_same_moment_do_not_wait_for_a_slow_server_list() {
    use two_bot_core::router::replies::{InteractionReply, ReplyOperation};
    let servers = Answer::json(200, json!([{"id": "8000"}]));
    let Some(world) = World::start(CHANNEL, vec![servers]).await else {
        return;
    };
    let reading = world.read(Read::Servers).await;
    let content = || "Done.".to_owned();
    let reply = || InteractionReply::new(content(), true);
    let operations = [
        ReplyOperation::Defer { ephemeral: true },
        ReplyOperation::Respond(reply()),
        ReplyOperation::EditOriginal { content: content() },
        ReplyOperation::Followup(reply()),
        ReplyOperation::DeleteOriginal,
    ];
    let replies: Vec<_> = (1..)
        .zip(operations)
        .map(|(id, operation)| {
            let jobs = world.jobs.clone();
            let token = format!("reply-{id}");
            tokio::spawn(
                async move { jobs.execute_reply_operation(1, id, &token, operation).await },
            )
        })
        .collect();
    let sent = || replies.iter().all(JoinHandle::is_finished);
    let in_time = world.pass_until(DISCORD_WAITS, sent).await;
    let still_reading = !reading.is_finished();
    assert!(world.pass_until(SLOW * 2, sent).await);
    let mut refused = Vec::new();
    for reply in replies {
        refused.extend(reply.await.unwrap().err());
    }
    world.close().await;
    assert_eq!((in_time, still_reading, refused), (true, true, vec![]));
}

#[tokio::test]
async fn a_rate_limit_still_stops_clicks_during_a_slow_read() {
    let pages = vec![history(CHANNEL, 8_000..8_001, None)];
    let Some(world) = World::start(CHANNEL, pages).await else {
        return;
    };
    let reading = world.read(Read::Ordinary).await;
    // Discord told another part of the bot to wait.
    let lane = PgSendAdmission::new(world.db.pool().clone(), TOKEN).unwrap();
    lane.extend(SendCooldown::FiniteMs(60_000)).await.unwrap();
    let click = world.click(1).await;
    let still_reading = !reading.is_finished();
    let entries = world.entries().await;
    world.close().await;
    assert_eq!((still_reading, click, entries), (true, Click::ignored(), 0));
}

#[tokio::test]
async fn a_rate_limited_read_still_stops_the_next_click() {
    // The limit belongs to this channel's history, so no other test reads it.
    let channel = 3_551;
    let pages = vec![Answer::rate_limited(60.0, "60")];
    let Some(world) = World::start(channel, pages).await else {
        return;
    };
    let reading = world.read(Read::Ordinary).await;
    let before = world.click(1).await;
    assert!(world.pass_until(SLOW, || reading.is_finished()).await);
    let read = reading.await.unwrap();
    let after = world.click(2).await;
    let entries = world.entries().await;
    world.close().await;
    assert_eq!(read, Err(DiscordError::RateLimited));
    assert_eq!(
        (before, after, entries),
        (Click::answered(ENTERED), Click::ignored(), 1)
    );
}

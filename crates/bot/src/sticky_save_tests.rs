//! The bot posts a sticky, and the connection to its database breaks while it saves the post.
//! The bot, its database and its send lane are the real ones. A relay between the bot and the
//! database breaks the connection. Only Discord is a loopback double.

use super::sticky_cleanup_tests::{rate_limited, World, FIRST};
use super::sticky_lane_tests::{bot, put_sticky};
use super::{
    option, slash, wait_for_timeout, ActivityOutcome, CommandOptionValue, CHANNEL, CHANNEL_S,
    GUILD_S,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use two_bot_core::sticky::store;

/// The statements of the bot that can lose their answer.
const SAVE: &str = "last_message_id = $3";
const REMOVE: &str = "DELETE FROM sticky_messages";

/// What happens to a statement when the connection breaks.
#[derive(Clone, Copy)]
pub(super) enum Break {
    /// The database runs it, but the bot does not get the answer.
    AnswerLost,
    /// It never reaches the database.
    Lost,
    /// The database gets it after [`Relay::late`].
    Late,
    /// Let this matching statement pass through normally so a later match can break.
    Pass,
    /// As [`AnswerLost`](Self::AnswerLost), for the `COMMIT` that follows the statement.
    CommitAnswerLost,
    /// The database runs it, and does not notice that the bot is gone.
    Unnoticed,
}
use Break::{AnswerLost, CommitAnswerLost, Late, Lost, Pass, Unnoticed};

/// Passes everything on between the bot and its database, except what `breaks` says.
pub(super) struct Relay {
    breaks: Mutex<VecDeque<Break>>,
    statement: &'static str,
    /// No connection reaches the database after the first break.
    outage: bool,
    away: watch::Sender<bool>,
    late: watch::Sender<bool>,
    late_ran: watch::Sender<bool>,
}

fn has(bytes: &[u8], text: &[u8]) -> bool {
    bytes.windows(text.len()).any(|part| part == text)
}

pub(super) async fn soon<T>(wait: impl Future<Output = T>) -> T {
    let end = Duration::from_secs(30);
    tokio::time::timeout(end, wait).await.expect("in time")
}

async fn on(signal: &watch::Sender<bool>) {
    let _ = signal.subscribe().wait_for(|on| *on).await;
}

// Startup has no tag. All lengths include the four length bytes but exclude the tag.
async fn frame(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    tagged: bool,
) -> std::io::Result<Vec<u8>> {
    let prefix = usize::from(tagged);
    let mut packet = vec![0; prefix + 4];
    reader.read_exact(&mut packet).await?;
    let size = u32::from_be_bytes(packet[prefix..].try_into().unwrap()) as usize;
    assert!((4..=1_048_576).contains(&size));
    packet.resize(prefix + size, 0);
    reader.read_exact(&mut packet[prefix + 4..]).await?;
    Ok(packet)
}

#[tokio::test]
async fn relay_separates_coalesced_frames_and_reassembles_fragmented_frames() {
    let packets = b"P\0\0\0\x08abc\0B\0\0\0\x06\0\0S\0\0\0\x04";
    for capacity in [1, packets.len()] {
        let (mut writer, mut reader) = tokio::io::duplex(capacity);
        let write = writer.write_all(packets);
        let read = async {
            for expected in [&packets[..9], &packets[9..16], &packets[16..]] {
                assert_eq!(frame(&mut reader, true).await.unwrap(), expected);
            }
        };
        let (result, ()) = tokio::join!(write, read);
        result.unwrap();
    }
}

impl Relay {
    /// A bot of `world` that reaches the database through the relay.
    pub(super) async fn between(
        world: &mut World,
        statement: &'static str,
        breaks: &[Break],
        outage: bool,
    ) -> Arc<Self> {
        let relay = Arc::new(Self {
            breaks: Mutex::new(breaks.iter().copied().collect()),
            statement,
            outage,
            away: watch::Sender::new(false),
            late: watch::Sender::new(false),
            late_ran: watch::Sender::new(false),
        });
        let options = (*world.pool().connect_options()).clone();
        let database = (options.get_host().to_owned(), options.get_port());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::clone(&relay);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                if !*shared.away.borrow() {
                    let server = TcpStream::connect(&database).await.unwrap();
                    tokio::spawn(Arc::clone(&shared).pass_on(client, server));
                }
            }
        });
        let pool = PgPoolOptions::new().connect_lazy_with(
            options
                .host("127.0.0.1")
                .port(port)
                .ssl_mode(sqlx::postgres::PgSslMode::Disable),
        );
        world.bot = bot(&pool, &world.rest);
        relay
    }

    async fn pass_on(self: Arc<Self>, mut client: TcpStream, mut server: TcpStream) {
        let (mut input, mut output) = client.split();
        let (mut replies, mut requests) = server.split();
        let forward = async {
            let startup = frame(&mut input, false).await?;
            requests.write_all(&startup).await?;
            let mut target = None;
            let mut awaiting_commit = false;
            loop {
                let packet = frame(&mut input, true).await?;
                if packet[0] == b'P' {
                    let mut fields = packet[5..].split(|byte| *byte == 0);
                    let name = fields.next().unwrap();
                    let sql = fields.next().unwrap();
                    if awaiting_commit && has(sql, b"COMMIT") {
                        awaiting_commit = false;
                        let next = self.breaks.lock().unwrap().pop_front();
                        if let Some(next) = next {
                            return Ok::<_, std::io::Error>((next, packet));
                        }
                    } else if has(sql, self.statement.as_bytes()) {
                        target = Some(name.to_vec());
                    } else if target.as_deref() == Some(name) {
                        target = None;
                    }
                }
                if awaiting_commit && packet[0] == b'Q' && has(&packet, b"COMMIT") {
                    awaiting_commit = false;
                    let next = self.breaks.lock().unwrap().pop_front();
                    if let Some(next) = next {
                        return Ok::<_, std::io::Error>((next, packet));
                    }
                }
                if packet[0] == b'B'
                    && target.is_some()
                    && packet[5..].split(|byte| *byte == 0).nth(1) == target.as_deref()
                {
                    let front = self.breaks.lock().unwrap().front().copied();
                    if matches!(front, Some(CommitAnswerLost)) {
                        awaiting_commit = true;
                        requests.write_all(&packet).await?;
                        continue;
                    }
                    let next = self.breaks.lock().unwrap().pop_front();
                    if let Some(next) = next.filter(|next| !matches!(next, Pass)) {
                        let mut batch = packet;
                        loop {
                            let part = frame(&mut input, true).await?;
                            batch.extend_from_slice(&part);
                            if part[0] == b'S' {
                                return Ok::<_, std::io::Error>((next, batch));
                            }
                        }
                    }
                }
                requests.write_all(&packet).await?;
            }
        };
        let (next, batch) = tokio::select! {
            () = self.wait_for_the_outage() => return,
            _ = tokio::io::copy(&mut replies, &mut output) => return,
            result = forward => match result {
                Ok(pair) => pair,
                Err(_) => return,
            },
        };
        self.away.send_replace(self.outage);
        drop(client);
        self.break_off(next, &batch, server).await;
    }

    async fn break_off(&self, next: Break, packet: &[u8], mut server: TcpStream) {
        match next {
            Lost | Pass => return,
            AnswerLost | CommitAnswerLost => {}
            Unnoticed => {
                server.write_all(packet).await.unwrap();
                let _ = server.read_to_end(&mut Vec::new()).await;
                return;
            }
            Late => {
                on(&self.late).await;
            }
        }
        server.write_all(packet).await.unwrap();
        while frame(&mut server, true).await.unwrap() != b"Z\0\0\0\x05I" {}
        self.late_ran.send_replace(true);
    }

    async fn wait_for_the_outage(&self) {
        on(&self.away).await;
    }

    pub(super) fn end_the_outage(&self) {
        self.away.send_replace(false);
    }

    pub(super) fn remaining_breaks(&self) -> usize {
        self.breaks.lock().unwrap().len()
    }
}

/// The saved message, and whether the sticky is locked or claimed.
async fn sticky(pool: &PgPool) -> (Option<u64>, bool, bool) {
    let row: (Option<String>, bool, bool) = sqlx::query_as(
        "SELECT last_message_id, delivery_uncertain, claim_token IS NOT NULL FROM sticky_messages",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    (row.0.map(|id| id.parse().unwrap()), row.1, row.2)
}

async fn run_audit(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT concat_ws(' ', outcome, reason) FROM automation_audit_log
          WHERE action = 'sticky.run' ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `current` is the only sticky in the channel, the bot never tried to delete it, and the next
/// message moves it as usual.
pub(super) async fn only(world: World, current: u64) {
    world.wait_for(&[current]).await;
    assert_eq!(sticky(world.pool()).await, (Some(current), false, false));
    assert!(world.deletes_of(current).is_empty());
    let next = world.repost().await;
    world.wait_for(&[next]).await;
    world.end().await;
}

pub(super) fn chat(world: &World) -> JoinHandle<ActivityOutcome> {
    let (bot, message) = (Arc::clone(&world.bot), world.next_message());
    tokio::spawn(async move { bot.on_message(&message).await })
}

/// The bot posted, and it lost the database during the save. It waits and deletes nothing.
async fn nothing_is_deleted_in_the_outage(world: &World, relay: &Relay) -> u64 {
    soon(relay.wait_for_the_outage()).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let live = world.live();
    assert_eq!((live.len(), live[0]), (2, FIRST));
    assert!(world.deletes_of(FIRST).is_empty());
    assert!(world.deletes_of(live[1]).is_empty());
    live[1]
}

#[tokio::test]
async fn a_save_whose_answer_is_lost_keeps_the_new_sticky() {
    let mut world = World::new([]).await;
    Relay::between(&mut world, SAVE, &[AnswerLost], false).await;
    let current = world.repost().await;
    assert_eq!(world.live(), [current]);
    assert_eq!(run_audit(world.pool()).await, ["ok"]);
    only(world, current).await;
}

#[tokio::test]
async fn a_save_that_never_arrived_is_made_again() {
    let mut world = World::new([]).await;
    Relay::between(&mut world, SAVE, &[Lost], false).await;
    let current = world.repost().await;
    assert_eq!(world.live(), [current]);
    assert_eq!(run_audit(world.pool()).await, ["ok"]);
    only(world, current).await;
}

#[tokio::test]
async fn a_post_that_was_not_saved_goes_and_the_old_sticky_stays() {
    let mut world = World::new([]).await;
    Relay::between(&mut world, SAVE, &[Lost, Lost], false).await;
    assert_eq!(world.chat().await, ActivityOutcome::Held);
    assert_eq!(world.live(), [FIRST]);
    assert_eq!(run_audit(world.pool()).await, ["post_failed record failed"]);
    only(world, FIRST).await;
}

#[tokio::test]
async fn the_clean_up_takes_a_post_that_was_not_saved_and_not_deleted() {
    let mut world = World::new([rate_limited(0.05)]).await;
    Relay::between(&mut world, SAVE, &[Lost, Lost], false).await;
    assert_eq!(world.chat().await, ActivityOutcome::Held);
    let orphan = world.live()[1];
    assert_eq!(world.audit_of(orphan).await, ["pending rate_limited"]);
    only(world, FIRST).await;
}

/// An attempt that had lost the sticky before may have left a post that nobody knows.
#[tokio::test]
async fn a_post_that_was_not_saved_does_not_end_the_lock_of_an_unknown_one() {
    let mut world = World::new([]).await;
    Relay::between(&mut world, SAVE, &[Lost, Lost], false).await;
    let unknown = async {
        world.wait_for_a_post().await;
        store::mark_sticky_delivery_uncertain(world.pool(), GUILD_S, CHANNEL_S, "older").await
    };
    let (outcome, marked) = tokio::join!(world.chat(), unknown);
    marked.unwrap();
    assert_eq!(outcome, ActivityOutcome::Held);
    assert_eq!(world.live(), [FIRST]);
    assert_eq!(world.chat().await, ActivityOutcome::Held);
    assert_eq!(world.live(), [FIRST]);
    world.end().await;
}

#[tokio::test]
async fn a_save_that_arrives_after_the_delete_changes_nothing() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[Late, Lost], false).await;
    assert_eq!(world.chat().await, ActivityOutcome::Held);
    assert_eq!(world.live(), [FIRST]);
    relay.late.send_replace(true);
    soon(on(&relay.late_ran)).await;
    only(world, FIRST).await;
}

/// The bot lost both connections, and the first save still holds the row.
#[tokio::test]
async fn a_save_that_is_still_running_is_waited_for() {
    let mut world = World::new([]).await;
    sqlx::raw_sql(
        "CREATE FUNCTION save_slowly() RETURNS trigger AS $$
         BEGIN PERFORM pg_sleep(1); RETURN NEW; END; $$ LANGUAGE plpgsql;
         CREATE TRIGGER save_slowly BEFORE UPDATE OF last_message_id ON sticky_messages
         FOR EACH ROW EXECUTE FUNCTION save_slowly();",
    )
    .execute(world.pool())
    .await
    .unwrap();
    Relay::between(&mut world, SAVE, &[AnswerLost, Lost], false).await;
    let current = world.repost().await;
    assert_eq!(world.live(), [current]);
    only(world, current).await;
}

#[tokio::test]
async fn a_saved_post_stays_when_the_database_comes_back() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[AnswerLost], true).await;
    let chat = chat(&world);
    let current = nothing_is_deleted_in_the_outage(&world, &relay).await;
    relay.end_the_outage();
    assert_eq!(soon(chat).await.unwrap(), ActivityOutcome::Reposted);
    only(world, current).await;
}

#[tokio::test]
async fn a_post_is_saved_when_the_database_comes_back() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[Lost], true).await;
    let chat = chat(&world);
    let current = nothing_is_deleted_in_the_outage(&world, &relay).await;
    relay.end_the_outage();
    assert_eq!(soon(chat).await.unwrap(), ActivityOutcome::Reposted);
    only(world, current).await;
}

#[tokio::test]
async fn new_text_or_a_removal_during_the_outage_leaves_the_right_message() {
    for (lost, removed) in [
        (AnswerLost, false),
        (AnswerLost, true),
        (Lost, false),
        (Lost, true),
    ] {
        let mut world = World::new([]).await;
        let relay = Relay::between(&mut world, SAVE, &[lost], true).await;
        let chat = chat(&world);
        let post = nothing_is_deleted_in_the_outage(&world, &relay).await;
        if removed {
            store::delete_sticky(world.pool(), GUILD_S, CHANNEL_S)
                .await
                .unwrap();
        } else {
            put_sticky(world.pool(), "new rules").await;
        }
        relay.end_the_outage();
        soon(chat).await.unwrap();
        world.pass(10).await;
        if removed {
            world.wait_for(&[]).await;
            world.end().await;
        } else {
            let saved = matches!(lost, AnswerLost);
            only(world, if saved { post } else { FIRST }).await;
        }
    }
}

#[tokio::test]
async fn new_text_during_the_outage_is_posted_after_it() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[Lost], true).await;
    let chat = chat(&world);
    let post = nothing_is_deleted_in_the_outage(&world, &relay).await;
    put_sticky(world.pool(), "new rules").await;
    relay.end_the_outage();
    soon(chat).await.unwrap();
    let moved = || matches!(world.live()[..], [current] if current > post);
    wait_for_timeout(moved, "the new text", Duration::from_secs(20)).await;
    world.end().await;
}

/// No save arrived, so no save told the bot that the text had changed.
#[tokio::test]
async fn new_text_is_posted_after_a_post_that_was_not_saved() {
    let mut world = World::new([]).await;
    Relay::between(&mut world, SAVE, &[Lost, Lost], false).await;
    let changed = async {
        world.wait_for_a_post().await;
        put_sticky(world.pool(), "new rules").await;
        world.live()[1]
    };
    let (outcome, post) = tokio::join!(world.chat(), changed);
    assert_eq!(outcome, ActivityOutcome::Held);
    let moved = || matches!(world.live()[..], [current] if current > post);
    wait_for_timeout(moved, "the new text", Duration::from_secs(20)).await;
    world.end().await;
}

#[tokio::test]
async fn a_new_process_does_not_delete_a_saved_post() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[AnswerLost], true).await;
    let chat = chat(&world);
    let current = nothing_is_deleted_in_the_outage(&world, &relay).await;
    chat.abort();
    drop(world.bot.dispatch_guard());

    world.bot = bot(world.pool(), &world.rest);
    world.pass(10).await;
    only(world, current).await;
}

/// The bot never told the database about its post, so a new process cannot know it.
#[tokio::test]
async fn a_new_process_leaves_a_post_that_was_not_saved_to_an_administrator() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[Lost], true).await;
    let chat = chat(&world);
    let post = nothing_is_deleted_in_the_outage(&world, &relay).await;
    chat.abort();
    drop(world.bot.dispatch_guard());

    world.bot = bot(world.pool(), &world.rest);
    world.pass(10).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(world.chat().await, ActivityOutcome::Held);
    assert_eq!(world.live(), [FIRST, post]);
    assert_eq!(sticky(world.pool()).await, (Some(FIRST), true, true));
    world.end().await;
}

/// The command comes after the outage, and the bot stops before it saves the post again.
#[tokio::test]
async fn a_change_does_not_forget_a_post_that_only_the_bot_knew() {
    let change = |command: &'static str| async move {
        let mut world = World::new([]).await;
        let relay = Relay::between(&mut world, SAVE, &[Lost], true).await;
        let chat = chat(&world);
        let post = nothing_is_deleted_in_the_outage(&world, &relay).await;
        // The bot has just tried to save it again, and now waits for four seconds.
        tokio::time::sleep(Duration::from_millis(500)).await;
        relay.end_the_outage();
        let options = match command {
            "sticky" => {
                let body = CommandOptionValue::String("new rules".into());
                vec![option("body", body)]
            }
            _ => Vec::new(),
        };
        let interaction = slash(command, Some(CHANNEL), options);
        world.bot.on_interaction(&interaction).await;
        chat.abort();
        drop(world.bot.dispatch_guard());

        world.bot = bot(world.pool(), &world.rest);
        world.pass(10).await;
        if command == "sticky" {
            only(world, post).await;
        } else {
            world.wait_for(&[]).await;
            world.end().await;
        }
    };
    tokio::join!(change("sticky"), change("sticky-remove"));
}

#[tokio::test]
async fn a_removal_whose_answer_is_lost_still_deletes_the_sticky() {
    let mut world = World::new([]).await;
    Relay::between(&mut world, REMOVE, &[CommitAnswerLost], false).await;
    let remove = slash("sticky-remove", Some(CHANNEL), Vec::new());
    world.bot.on_interaction(&remove).await;
    assert_eq!(world.live(), [FIRST], "the bot does not know it yet");
    let gone = || world.live().is_empty();
    wait_for_timeout(gone, "the removed sticky to go", Duration::from_secs(15)).await;
    world.wait_for(&[]).await;
    world.end().await;
}

#[tokio::test]
async fn cancelling_the_handler_does_not_drop_the_receipt() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[Lost], true).await;
    let handler = chat(&world);
    let current = nothing_is_deleted_in_the_outage(&world, &relay).await;
    handler.abort();
    assert!(handler.await.unwrap_err().is_cancelled());
    relay.end_the_outage();
    only(world, current).await;
}

#[tokio::test]
async fn a_long_outage_releases_the_handler_but_keeps_the_receipt() {
    let mut world = World::new([]).await;
    let relay = Relay::between(&mut world, SAVE, &[Lost], true).await;
    let handler = chat(&world);
    let current = nothing_is_deleted_in_the_outage(&world, &relay).await;
    assert_eq!(soon(handler).await.unwrap(), ActivityOutcome::Held);
    assert_eq!(world.live(), [FIRST, current]);
    relay.end_the_outage();
    only(world, current).await;
}

#[tokio::test]
async fn a_removal_that_was_cut_off_changes_nothing_and_ends_by_itself() {
    let mut world = World::new([]).await;
    Relay::between(&mut world, REMOVE, &[Unnoticed], false).await;
    let remove = slash("sticky-remove", Some(CHANNEL), Vec::new());
    world.bot.on_interaction(&remove).await;
    assert_eq!(world.live(), [FIRST]);
    assert_eq!(sticky(world.pool()).await, (Some(FIRST), false, false));
    let next = soon(world.repost()).await;
    only(world, next).await;
}

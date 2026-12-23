//! The opening notice, the stored record, the close reply and the stored
//! deadline state one period. Discord's receipt decides it, never the text of a
//! message. A synthetic Discord channel and a disposable database only.

use super::*;
use crate::discord_test_common::{MockRest, ScriptedResponse};
use serde_json::json;
use two_bot_core::funnel::format_iso_millis;
use two_bot_testsupport::TestDatabase;

use TranscriptNotice::{NinetyDays, TwoYears};

const BOT: &str = "400";
const OPENER: &str = "500";
const STAFF: &str = "501";

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        eprintln!("SKIP ticket notice: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable test database"),
    )
}

/// The ticket channel as Discord keeps it, so it outlives a mock server.
#[derive(Clone, Default)]
struct Channel(Arc<TaskMutex<Stored>>);

#[derive(Default)]
struct Stored {
    topic: String,
    /// Oldest first.
    messages: Vec<Value>,
    /// Discord keeps this id after the message is deleted.
    last_message_id: Option<u64>,
    deleted: bool,
}

/// More messages than one recovery reads before it reposts the controls.
const OUT_OF_VIEW: usize = 50;

/// How Discord lets this bot down.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The post never reaches Discord, and no answer comes.
    LosesPosts,
    /// Discord accepts the post, and its answer never arrives.
    LosesReplies,
    /// Every message arrives without its text.
    HidesText,
    /// No message can be read at all.
    HidesHistory,
}

impl Channel {
    fn post(&self, author: &str, content: &str, components: Value) -> String {
        let mut channel = self.0.lock().unwrap();
        let id = channel.last_message_id.map_or(1000, |last| last + 1);
        channel.last_message_id = Some(id);
        let id = id.to_string();
        channel.messages.push(json!({
            "id": id, "timestamp": "2026-12-22T00:00:00.000Z", "content": content,
            "author": {"id": author, "username": "synthetic", "discriminator": "0"},
            "attachments": [], "components": components,
        }));
        id
    }

    fn post_controls(&self, content: &str) {
        let buttons =
            [TICKET_CLAIM_ID, TICKET_CLOSE_ID].map(|id| json!({"type": 2, "custom_id": id}));
        self.post(BOT, content, json!([{"type": 1, "components": buttons}]));
    }

    fn chat(&self, messages: usize) {
        for _ in 0..messages {
            self.post(OPENER, "hello", json!([]));
        }
    }

    fn delete_bot_messages(&self) {
        let mut channel = self.0.lock().unwrap();
        channel
            .messages
            .retain(|message| message["author"]["id"] != BOT);
    }

    fn topic(&self) -> String {
        self.0.lock().unwrap().topic.clone()
    }

    fn set_topic(&self, topic: &str) {
        self.0.lock().unwrap().topic = topic.into();
    }

    fn deleted(&self) -> bool {
        self.0.lock().unwrap().deleted
    }

    /// The ids of the bot's notices and the periods they state, oldest first.
    fn receipts(&self) -> Vec<(String, TranscriptNotice)> {
        let channel = self.0.lock().unwrap();
        let mut found = Vec::new();
        for message in &channel.messages {
            let content = message["content"].as_str().unwrap();
            for notice in [NinetyDays, TwoYears] {
                let states = content.contains(&format!("retained for {}", notice.period()));
                if states && message["author"]["id"] == BOT {
                    found.push((message["id"].as_str().unwrap().to_owned(), notice));
                }
            }
        }
        found
    }

    fn notices(&self) -> Vec<TranscriptNotice> {
        self.receipts().into_iter().map(|(_, told)| told).collect()
    }

    async fn discord(&self) -> MockRest {
        self.discord_with(Fault::None).await
    }

    async fn discord_with(&self, fault: Fault) -> MockRest {
        let channel = self.clone();
        MockRest::with_responder(move |request| {
            let path = request.path.strip_prefix("/api/v10").unwrap();
            let body = || serde_json::from_slice::<Value>(&request.body).unwrap();
            if path.starts_with("/channels/600") && channel.deleted() {
                return ScriptedResponse::json(404, json!({"code": 10003}));
            }
            match (request.method.as_str(), path) {
                ("GET", "/channels/200") => {
                    ScriptedResponse::json(200, json!({"id": "200", "guild_id": "100", "type": 4}))
                }
                ("POST", "/guilds/100/channels") => {
                    channel.set_topic(body()["topic"].as_str().unwrap());
                    ScriptedResponse::json(201, channel_document(&channel.0.lock().unwrap()))
                }
                ("GET", "/channels/600") => {
                    ScriptedResponse::json(200, channel_document(&channel.0.lock().unwrap()))
                }
                ("POST", "/channels/600/messages") => {
                    let delay = match fault {
                        Fault::LosesPosts | Fault::LosesReplies => Duration::from_secs(60),
                        Fault::None | Fault::HidesText | Fault::HidesHistory => Duration::ZERO,
                    };
                    if fault == Fault::LosesPosts {
                        return ScriptedResponse::status(500).delayed(delay);
                    }
                    let message = body();
                    let id = channel.post(
                        BOT,
                        message["content"].as_str().unwrap(),
                        message["components"].clone(),
                    );
                    ScriptedResponse::json(200, json!({"id": id})).delayed(delay)
                }
                ("GET", path) if path.starts_with("/channels/600/messages?") => {
                    if fault == Fault::HidesHistory {
                        return ScriptedResponse::status(403);
                    }
                    let query = |key: &str| {
                        path.split(['?', '&'])
                            .find_map(|pair| pair.strip_prefix(key)?.parse::<u64>().ok())
                    };
                    let before = query("before=").unwrap_or(u64::MAX);
                    let mut page: Vec<Value> = (channel.0.lock().unwrap().messages.iter().rev())
                        .filter(|m| m["id"].as_str().unwrap().parse::<u64>().unwrap() < before)
                        .take(query("limit=").unwrap() as usize)
                        .cloned()
                        .collect();
                    if fault == Fault::HidesText {
                        for message in &mut page {
                            message["content"] = json!("");
                        }
                    }
                    ScriptedResponse::json(200, json!(page))
                }
                ("DELETE", "/channels/600") => {
                    channel.0.lock().unwrap().deleted = true;
                    ScriptedResponse::status(204)
                }
                ("PUT", _) => ScriptedResponse::status(204),
                _ => ScriptedResponse::status(500),
            }
        })
        .await
    }
}

fn channel_document(channel: &Stored) -> Value {
    let last = channel.last_message_id.map(|id| id.to_string());
    let common = (Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::READ_MESSAGE_HISTORY)
        .bits();
    let bot = common | Permissions::MANAGE_CHANNELS.bits();
    json!({"id": "600", "guild_id": "100", "type": 0, "parent_id": "200",
    "topic": channel.topic, "last_message_id": last,
    "permission_overwrites": [
        {"id": "100", "type": 0, "allow": "0", "deny": Permissions::VIEW_CHANNEL.bits().to_string()},
        {"id": BOT, "type": 1, "allow": bot.to_string(), "deny": "0"},
        {"id": OPENER, "type": 1, "allow": common.to_string(), "deny": "0"},
        {"id": "300", "type": 0, "allow": common.to_string(), "deny": "0"},
    ]})
}

/// One process. A second call is a restart, because recovery progress is in memory.
fn runtime(db: &TestDatabase, mock: &MockRest, v12: Option<&str>) -> TicketRuntime {
    let config = TicketConfig {
        guild_id: "100".into(),
        category_id: "200".into(),
        panel_channel_id: "700".into(),
        staff_role_id: "300".into(),
        cooldown_seconds: COOLDOWN_SECONDS,
    };
    let executor =
        ActionExecutor::with_proxy("ticket-test-token".into(), Some(mock.origin())).unwrap();
    let mut runtime =
        TicketRuntime::new(db.pool().clone(), executor, config, HashMap::new()).unwrap();
    runtime.cutover = V12Cutover::from_setting(v12);
    runtime.set_bot_id(400);
    runtime
}

const V12: Option<&str> = Some("2026-12-02T10:21:42Z");

async fn press(runtime: &TicketRuntime, action: TicketAction) -> String {
    let (custom_id, actor) = match action {
        TicketAction::Open => (TICKET_OPEN_ID, OPENER),
        TicketAction::Claim => (TICKET_CLAIM_ID, STAFF),
        TicketAction::Close => (TICKET_CLOSE_ID, STAFF),
    };
    let interaction = serde_json::from_value(json!({
        "application_id": BOT, "authorizing_integration_owners": {"0": "100"},
        "id": "800", "token": "ticket-test", "type": 3, "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "100", "channel": {"id": "600", "type": 0, "name": "ticket", "permissions": "0"},
        "data": {"custom_id": custom_id, "component_type": 2},
        "member": {
            "roles": ["300"], "permissions": "0", "deaf": false, "mute": false, "flags": 0,
            "user": {"id": actor, "username": "synthetic", "discriminator": "0", "avatar": null}
        }
    }))
    .unwrap();
    match runtime.execute(&interaction, action).await {
        Ok(reply) => reply,
        Err(error) => panic!("{}", error.reply()),
    }
}

/// What release 8110ad0bb leaves behind for an open ticket.
async fn opened_by_old_release(db: &TestDatabase, channel: &Channel) {
    channel.set_topic("two-ticket:ticket");
    sqlx::query("INSERT INTO tickets (id, guild_id, channel_id, opener_id, status, created_at) VALUES ('ticket', '100', '600', '500', 'open', '2026-12-20T00:00:00.000Z')")
        .execute(db.pool()).await.unwrap();
}

/// The ticket's status, the terms it records and the proof of their delivery.
async fn record(db: &TestDatabase) -> (String, Option<String>, Option<String>) {
    sqlx::query_as("SELECT status, transcript_notice, transcript_notice_receipt FROM tickets")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

fn recorded(
    status: &str,
    notice: TranscriptNotice,
    receipt: &str,
) -> (String, Option<String>, Option<String>) {
    let period = notice.period().to_owned();
    (status.to_owned(), Some(period), Some(receipt.to_owned()))
}

/// A new process recovers every ticket, 16 minutes after it was created.
async fn restart_and_recover(db: &TestDatabase, mock: &MockRest) {
    sqlx::query("UPDATE tickets SET created_at = $1")
        .bind(format_iso_millis(now_millis_for_test() - 16 * 60_000))
        .execute(db.pool())
        .await
        .unwrap();
    let runtime = runtime(db, mock, V12);
    for ticket in runtime.store.recoverable().await.unwrap() {
        assert!(runtime.recover_ticket(&ticket).await.is_ok());
    }
}

/// Close under the active policy. Every statement of the period must agree.
async fn assert_closes_with(db: &TestDatabase, mock: &MockRest, notice: TranscriptNotice) {
    let reply = press(&runtime(db, mock, V12), TicketAction::Close).await;
    assert!(
        reply.contains(&format!("up to {}.", notice.period())),
        "{reply}"
    );
    let (closed, purge_after): (String, String) = sqlx::query_as(
        "SELECT closed_at, purge_after FROM tickets JOIN ticket_transcripts ON ticket_id = id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let millis = |iso: &str| two_bot_core::funnel::parse_iso_millis(iso).unwrap();
    assert_eq!(millis(&purge_after), notice.deadline(millis(&closed)));
}

/// Closing now must change nothing here or on Discord.
async fn assert_close_refused(db: &TestDatabase, mock: &MockRest) {
    let runtime = runtime(db, mock, V12);
    let ticket = runtime.store.recoverable().await.unwrap().remove(0);
    let before = mock.requests().len();
    assert!(runtime.close(&ticket).await.is_err());
    let kept = runtime.store.recoverable().await.unwrap();
    assert_eq!(kept, std::slice::from_ref(&ticket));
    assert!(!runtime.store.transcript_exists(&ticket.id).await.unwrap());
    let after = mock.requests();
    assert!(after[before..]
        .iter()
        .all(|request| request.method == "GET"));
}

/// The process dies while it waits for Discord to answer the opening notice.
async fn crash_while_opening(
    db: &TestDatabase,
    channel: &Channel,
    v12: Option<&str>,
    fault: Fault,
) {
    let mock = channel.discord_with(fault).await;
    let opening = runtime(db, &mock, v12);
    let sent = || {
        let mut requests = mock.requests().into_iter();
        requests.any(|request| request.method == "POST" && request.path.ends_with("/messages"))
    };
    tokio::select! {
        reply = press(&opening, TicketAction::Open) => panic!("{reply}"),
        () = async {
            while !sent() || (fault == Fault::LosesReplies && channel.notices().is_empty()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn a_new_ticket_is_told_the_policy_in_effect_and_keeps_it() {
    for (v12, notice) in [
        (V12, TwoYears),
        (None, NinetyDays),
        (Some("9999-01-01T00:00:00Z"), NinetyDays),
    ] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        let mock = channel.discord().await;
        press(&runtime(&db, &mock, v12), TicketAction::Open).await;
        let [(receipt, told)] = &channel.receipts()[..] else {
            panic!("one notice")
        };
        assert_eq!(*told, notice);
        assert_eq!(record(&db).await, recorded("open", notice, receipt));
        assert_closes_with(&db, &mock, notice).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// An older release recorded nothing and could only say 90 days. Its controls
/// are repeated when they are out of view, and Discord's receipt is then kept.
#[tokio::test]
async fn a_ticket_opened_before_the_rollout_keeps_90_days() {
    for (visible, notices) in [(true, vec![NinetyDays]), (false, vec![NinetyDays; 2])] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        opened_by_old_release(&db, &channel).await;
        channel.post_controls(&NinetyDays.opening_text());
        if !visible {
            channel.chat(OUT_OF_VIEW);
        }
        let mock = channel.discord().await;
        restart_and_recover(&db, &mock).await;
        assert_eq!(channel.notices(), notices);
        let expected = if visible {
            ("open".to_owned(), None, None)
        } else {
            recorded("open", NinetyDays, &channel.receipts()[1].0)
        };
        assert_eq!(record(&db).await, expected);
        assert_closes_with(&db, &mock, NinetyDays).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// The period never depends on what a message says, so it is the same when
/// Discord hides every text and when a member quotes the other period.
#[tokio::test]
async fn message_text_never_decides_the_period() {
    for fault in [Fault::HidesText, Fault::None] {
        for (v12, notice, other) in [(V12, TwoYears, NinetyDays), (None, NinetyDays, TwoYears)] {
            for restarted in [true, false] {
                let Some(db) = database().await else { return };
                let channel = Channel::default();
                let mock = channel.discord_with(fault).await;
                press(&runtime(&db, &mock, v12), TicketAction::Open).await;
                channel.post(OPENER, &other.opening_text(), json!([]));
                if restarted {
                    restart_and_recover(&db, &mock).await;
                }
                assert_closes_with(&db, &mock, notice).await;
                mock.shutdown().await;
                db.close().await.unwrap();
            }
        }
    }
}

/// Discord never got the notice, and nobody wrote in the channel. Discord's
/// empty `last_message_id` proves both, so the opening is undone.
#[tokio::test]
async fn an_opening_whose_notice_never_arrived_is_undone() {
    for (v12, notice) in [(V12, TwoYears), (None, NinetyDays)] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        crash_while_opening(&db, &channel, v12, Fault::LosesPosts).await;
        assert_eq!(record(&db).await, recorded("creating", notice, "unknown"));

        let mock = channel.discord_with(Fault::HidesHistory).await;
        assert_close_refused(&db, &mock).await;
        restart_and_recover(&db, &mock).await;
        assert!(channel.deleted());
        assert_eq!(record(&db).await.0, "closed");
        let transcripts: i64 = sqlx::query_scalar("SELECT count(*) FROM ticket_transcripts")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(transcripts, 0);
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// The channel has held a message, so the notice may have arrived. Nothing tells
/// a lost answer from a lost notice, or from one that was deleted since. The
/// ticket opens only once Discord accepts the same notice again.
#[tokio::test]
async fn an_unanswered_notice_is_repeated_until_discord_accepts_it() {
    for (v12, notice) in [(V12, TwoYears), (None, NinetyDays)] {
        for (fault, deleted) in [
            (Fault::LosesReplies, false),
            (Fault::LosesReplies, true),
            (Fault::LosesPosts, false),
        ] {
            let Some(db) = database().await else { return };
            let channel = Channel::default();
            crash_while_opening(&db, &channel, v12, fault).await;
            channel.chat(1);
            if deleted {
                channel.delete_bot_messages();
            }
            let earlier = channel.notices().len();
            let unproven = recorded("creating", notice, "unknown");
            assert_eq!(record(&db).await, unproven);

            // Too early to tell an interrupted opening from a slow one.
            let mock = channel.discord_with(Fault::HidesHistory).await;
            let early = runtime(&db, &mock, V12);
            let ticket = early.store.recoverable().await.unwrap().remove(0);
            assert!(early.recover_ticket(&ticket).await.is_ok());
            assert_eq!(record(&db).await, unproven);
            assert_close_refused(&db, &mock).await;

            restart_and_recover(&db, &mock).await;
            assert_eq!(channel.notices(), vec![notice; earlier + 1]);
            let (receipt, _) = channel.receipts().pop().unwrap();
            let proven = recorded("open", notice, &receipt);
            assert_eq!(record(&db).await, proven);
            mock.shutdown().await;

            let mock = channel.discord().await;
            restart_and_recover(&db, &mock).await;
            assert_eq!(channel.notices().len(), earlier + 1);
            assert_eq!(record(&db).await, proven);
            assert_closes_with(&db, &mock, notice).await;
            mock.shutdown().await;
            db.close().await.unwrap();
        }
    }
}

/// A delivered notice still holds after someone deletes it.
#[tokio::test]
async fn a_deleted_notice_keeps_its_promise() {
    for restarted in [true, false] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        let mock = channel.discord().await;
        press(&runtime(&db, &mock, V12), TicketAction::Open).await;
        let opened = record(&db).await;
        channel.delete_bot_messages();
        if restarted {
            restart_and_recover(&db, &mock).await;
            assert_eq!(channel.notices(), [TwoYears]);
        }
        assert_eq!(record(&db).await, opened);
        assert_closes_with(&db, &mock, TwoYears).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// Every release since October 2026 posts its own 90-day controls in an open
/// ticket only when the channel topic is exactly `two-ticket:<id>`. Another
/// topic therefore keeps them out of a two-year ticket after a rollback, with
/// nothing to detect later.
#[tokio::test]
async fn only_a_90_day_ticket_has_the_topic_older_releases_post_under() {
    for (v12, older_release_posts) in [(V12, false), (None, true)] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        let mock = channel.discord().await;
        press(&runtime(&db, &mock, v12), TicketAction::Open).await;
        let id: String = sqlx::query_scalar("SELECT id FROM tickets")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(
            channel.topic() == format!("two-ticket:{id}"),
            older_release_posts
        );
        // Message backfill skips every channel whose topic starts like this.
        assert!(channel.topic().starts_with("two-ticket:"));
        assert!(channel.topic().ends_with(&id));
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// Every ticket as release 8110ad0bb reads it. That release knows no notice
/// columns and gives each ticket 90 days, like a ticket without a record.
async fn read_by_older_release(db: &TestDatabase) -> Vec<Ticket> {
    type Row = (String, Option<String>, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, channel_id, opener_id, status FROM tickets WHERE guild_id = '100' AND status <> 'closed'",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(id, channel_id, opener_id, status)| Ticket {
            id,
            guild_id: "100".into(),
            channel_id,
            opener_id,
            claimed_by: None,
            status: TicketStatus::parse(&status).unwrap(),
            created_at: 0,
            closing_started_at: None,
            closed_at: None,
            notice: None,
        })
        .collect()
}

/// Anyone who can manage channels can edit a topic and put it back. An older
/// release that restarts in between must still not promise 90 days in a two-year
/// ticket, because nothing would show that promise afterwards.
#[tokio::test]
async fn an_older_release_never_promises_90_days_in_a_two_year_ticket() {
    for (v12, notice, repeated) in [(V12, TwoYears, 0), (None, NinetyDays, 1)] {
        for deleted in [false, true] {
            let Some(db) = database().await else { return };
            let channel = Channel::default();
            let mock = channel.discord().await;
            press(&runtime(&db, &mock, v12), TicketAction::Open).await;
            let (topic, opened) = (channel.topic(), record(&db).await);
            channel.chat(OUT_OF_VIEW);

            for _ in 0..2 {
                let older = runtime(&db, &mock, None);
                for ticket in read_by_older_release(&db).await {
                    channel.set_topic(&format!("two-ticket:{}", ticket.id));
                    assert!(older.recover_ticket(&ticket).await.is_ok());
                }
            }
            let mut expected = vec![notice];
            expected.extend(vec![NinetyDays; repeated]);
            assert_eq!(channel.notices(), expected);
            if deleted {
                channel.delete_bot_messages();
            }

            channel.set_topic(&topic);
            assert_eq!(record(&db).await, opened);
            assert_closes_with(&db, &mock, notice).await;
            mock.shutdown().await;
            db.close().await.unwrap();
        }
    }
}

/// Someone edited the topic of a two-year ticket, so an older release could have
/// posted 90 days there. No period is certain, so nothing is posted or closed.
#[tokio::test]
async fn a_two_year_ticket_without_its_topic_stops() {
    let Some(db) = database().await else { return };
    let channel = Channel::default();
    let mock = channel.discord().await;
    press(&runtime(&db, &mock, V12), TicketAction::Open).await;
    let (topic, opened) = (channel.topic(), record(&db).await);
    channel.set_topic(&topic.replace("v2:", ""));
    channel.chat(OUT_OF_VIEW);

    let blind = runtime(&db, &mock, V12);
    let ticket = blind.store.recoverable().await.unwrap().remove(0);
    assert!(blind.recover_ticket(&ticket).await.is_err());
    assert_eq!(channel.notices(), [TwoYears]);
    assert_close_refused(&db, &mock).await;
    assert_eq!(record(&db).await, opened);
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn reposted_controls_repeat_the_notice_the_ticket_received() {
    let Some(db) = database().await else { return };
    let channel = Channel::default();
    let mock = channel.discord().await;
    press(&runtime(&db, &mock, V12), TicketAction::Open).await;
    let opened = record(&db).await;
    channel.chat(OUT_OF_VIEW);
    restart_and_recover(&db, &mock).await;
    assert_eq!(channel.notices(), [TwoYears, TwoYears]);
    assert_eq!(record(&db).await, opened);
    assert_closes_with(&db, &mock, TwoYears).await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

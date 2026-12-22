//! The opening notice, the stored record, the close reply and the stored
//! deadline state one period. A synthetic Discord channel and a disposable
//! database only.

use super::*;
use crate::discord_test_common::{MockRest, ScriptedResponse};
use serde_json::json;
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

/// The ticket channel's messages, oldest first, and the topic that names its
/// ticket. Both outlive a mock server.
#[derive(Clone, Default)]
struct Channel(Arc<TaskMutex<Vec<Value>>>, Arc<TaskMutex<String>>);

/// More messages than an older release reads before it reposts its controls.
const OUT_OF_VIEW: usize = 50;
/// More messages than one transcript holds.
const BEYOND_TRANSCRIPT: usize = 1100;

/// How Discord lets this bot down.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The post never reaches Discord, and no answer comes.
    LosesPosts,
    /// Discord accepts the post, and its answer never arrives.
    LosesReplies,
    /// Messages older than this id cannot be read.
    HidesBefore(u64),
}

impl Channel {
    fn post(&self, author: &str, content: &str, components: Value) -> String {
        let mut messages = self.0.lock().unwrap();
        let id = messages.last().map_or(1000, |last| {
            last["id"].as_str().unwrap().parse::<u64>().unwrap() + 1
        });
        let id = id.to_string();
        messages.push(json!({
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
        let mut messages = self.0.lock().unwrap();
        messages.retain(|message| message["author"]["id"] != BOT);
    }

    fn topic(&self) -> String {
        self.1.lock().unwrap().clone()
    }

    /// The periods the bot's own messages state, oldest first.
    fn notices(&self) -> Vec<TranscriptNotice> {
        let messages = self.0.lock().unwrap();
        messages
            .iter()
            .filter(|message| message["author"]["id"] == BOT)
            .map(|message| message["content"].as_str().unwrap())
            .filter(|content| content.contains("retained for"))
            .map(TranscriptNotice::read)
            .collect()
    }

    async fn discord(&self) -> MockRest {
        self.discord_with(Fault::None).await
    }

    async fn discord_with(&self, fault: Fault) -> MockRest {
        let channel = self.clone();
        MockRest::with_responder(move |request| {
            let path = request.path.strip_prefix("/api/v10").unwrap();
            let body = || serde_json::from_slice::<Value>(&request.body).unwrap();
            match (request.method.as_str(), path) {
                ("GET", "/channels/200") => {
                    ScriptedResponse::json(200, json!({"id": "200", "guild_id": "100", "type": 4}))
                }
                ("POST", "/guilds/100/channels") => {
                    *channel.1.lock().unwrap() = body()["topic"].as_str().unwrap().into();
                    ScriptedResponse::json(201, channel_document(&channel.1.lock().unwrap()))
                }
                ("GET", "/channels/600") => {
                    ScriptedResponse::json(200, channel_document(&channel.1.lock().unwrap()))
                }
                ("POST", "/channels/600/messages") => {
                    let delay = match fault {
                        Fault::LosesPosts | Fault::LosesReplies => Duration::from_secs(60),
                        Fault::None | Fault::HidesBefore(_) => Duration::ZERO,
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
                    let query = |key: &str| {
                        path.split(['?', '&'])
                            .find_map(|pair| pair.strip_prefix(key)?.parse::<u64>().ok())
                    };
                    let before = query("before=").unwrap_or(u64::MAX);
                    if matches!(fault, Fault::HidesBefore(oldest) if before <= oldest) {
                        return ScriptedResponse::status(403);
                    }
                    let page: Vec<Value> = (channel.0.lock().unwrap().iter().rev())
                        .filter(|m| m["id"].as_str().unwrap().parse::<u64>().unwrap() < before)
                        .take(query("limit=").unwrap() as usize)
                        .cloned()
                        .collect();
                    ScriptedResponse::json(200, json!(page))
                }
                ("PUT", _) | ("DELETE", "/channels/600") => ScriptedResponse::status(204),
                _ => ScriptedResponse::status(500),
            }
        })
        .await
    }
}

fn channel_document(topic: &str) -> Value {
    let common = (Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::READ_MESSAGE_HISTORY)
        .bits();
    let bot = common | Permissions::MANAGE_CHANNELS.bits();
    json!({"id": "600", "guild_id": "100", "type": 0, "parent_id": "200", "topic": topic,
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
/// The stored record of a two-year notice whose delivery is unproven.
const UNCONFIRMED: &str = "2 years unconfirmed";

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
    *channel.1.lock().unwrap() = "two-ticket:ticket".into();
    sqlx::query("INSERT INTO tickets (id, guild_id, channel_id, opener_id, status, created_at) VALUES ('ticket', '100', '600', '500', 'open', '2026-12-20T00:00:00.000Z')")
        .execute(db.pool()).await.unwrap();
}

async fn promised(db: &TestDatabase) -> String {
    sqlx::query_scalar("SELECT COALESCE(transcript_notice, '90 days') FROM tickets")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn restart_and_recover(db: &TestDatabase, mock: &MockRest) {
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
    assert_eq!(promised(db).await, notice.period());
    let (closed, purge_after): (String, String) = sqlx::query_as(
        "SELECT closed_at, purge_after FROM tickets JOIN ticket_transcripts ON ticket_id = id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let millis = |iso: &str| two_bot_core::funnel::parse_iso_millis(iso).unwrap();
    assert_eq!(millis(&purge_after), notice.deadline(millis(&closed)));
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
        assert_eq!(channel.notices(), [notice]);
        assert_eq!(promised(&db).await, notice.period());
        assert_closes_with(&db, &mock, notice).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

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
        assert_eq!(promised(&db).await, "90 days");
        assert_closes_with(&db, &mock, NinetyDays).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// The first bot worded its 90 days differently. A close can also find no
/// notice at all.
#[tokio::test]
async fn unrecorded_tickets_with_another_wording_or_no_notice_keep_90_days() {
    for wording in [
        Some("Ticket messages are retained in a staff-only audit transcript for 90 days after close."),
        None,
    ] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        opened_by_old_release(&db, &channel).await;
        if let Some(wording) = wording {
            channel.post_controls(wording);
        }
        let mock = channel.discord().await;
        assert_closes_with(&db, &mock, NinetyDays).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// The process dies while it waits for Discord to answer the opening notice.
async fn crash_while_opening(db: &TestDatabase, channel: &Channel, fault: Fault) {
    let mock = channel.discord_with(fault).await;
    let opening = runtime(db, &mock, V12);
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

/// Closing now must change nothing, because nothing proves what was promised.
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

/// The notice was chosen and never reached Discord. It becomes a promise only
/// when a later post is accepted.
#[tokio::test]
async fn a_notice_lost_before_discord_received_it_is_not_a_promise_yet() {
    let Some(db) = database().await else { return };
    let channel = Channel::default();
    crash_while_opening(&db, &channel, Fault::LosesPosts).await;
    assert!(channel.notices().is_empty());
    assert_eq!(promised(&db).await, UNCONFIRMED);

    let mock = channel.discord().await;
    assert_close_refused(&db, &mock).await;
    restart_and_recover(&db, &mock).await;
    assert_eq!(channel.notices(), [TwoYears]);
    assert_eq!(promised(&db).await, "2 years");
    assert_closes_with(&db, &mock, TwoYears).await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

/// Discord has the notice and its answer was lost. The channel proves the
/// delivery, so nothing is posted twice.
#[tokio::test]
async fn a_lost_acknowledgement_is_settled_from_the_channel() {
    for (later, recovered) in [(0, true), (OUT_OF_VIEW, true), (0, false)] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        crash_while_opening(&db, &channel, Fault::LosesReplies).await;
        assert_eq!(promised(&db).await, UNCONFIRMED);

        channel.chat(later);
        let mock = channel.discord().await;
        if recovered {
            restart_and_recover(&db, &mock).await;
            assert_eq!(promised(&db).await, "2 years");
        }
        let reposted = usize::from(later > 0);
        assert_eq!(channel.notices(), vec![TwoYears; 1 + reposted]);
        assert_closes_with(&db, &mock, TwoYears).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// An empty channel means different things. A delivered notice was deleted and
/// still holds. An unconfirmed one may never have arrived, so it is posted again.
#[tokio::test]
async fn a_deleted_notice_keeps_its_promise_only_once_delivery_was_recorded() {
    for confirmed in [true, false] {
        for restarted in [true, false] {
            let Some(db) = database().await else { return };
            let channel = Channel::default();
            if confirmed {
                let mock = channel.discord().await;
                press(&runtime(&db, &mock, V12), TicketAction::Open).await;
                mock.shutdown().await;
            } else {
                crash_while_opening(&db, &channel, Fault::LosesReplies).await;
            }
            channel.delete_bot_messages();
            let mock = channel.discord().await;
            if !confirmed {
                assert_close_refused(&db, &mock).await;
            }
            if restarted || !confirmed {
                restart_and_recover(&db, &mock).await;
                assert_eq!(channel.notices(), [TwoYears]);
            }
            assert_closes_with(&db, &mock, TwoYears).await;
            mock.shutdown().await;
            db.close().await.unwrap();
        }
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

#[tokio::test]
async fn reposted_controls_repeat_the_notice_the_ticket_received() {
    let Some(db) = database().await else { return };
    let channel = Channel::default();
    let mock = channel.discord().await;
    press(&runtime(&db, &mock, V12), TicketAction::Open).await;
    channel.chat(OUT_OF_VIEW);
    restart_and_recover(&db, &mock).await;
    assert_eq!(channel.notices(), [TwoYears, TwoYears]);
    assert_closes_with(&db, &mock, TwoYears).await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

/// The topic keeps an older release out, unless someone edits it. A 90-day
/// notice in the channel still wins then, however many messages follow it.
#[tokio::test]
async fn a_90_day_notice_posted_during_a_rollback_wins() {
    for later in [0, OUT_OF_VIEW, BEYOND_TRANSCRIPT] {
        for restarted in [true, false] {
            let Some(db) = database().await else { return };
            let channel = Channel::default();
            let mock = channel.discord().await;
            press(&runtime(&db, &mock, V12), TicketAction::Open).await;
            channel.chat(OUT_OF_VIEW);
            channel.post_controls(&NinetyDays.opening_text());
            channel.chat(later);
            let mut notices = vec![TwoYears, NinetyDays];
            if restarted {
                restart_and_recover(&db, &mock).await;
                assert_eq!(promised(&db).await, "90 days", "{later}");
                notices.extend((later > 0).then_some(NinetyDays));
            }
            assert_eq!(channel.notices(), notices, "{later}");
            assert_closes_with(&db, &mock, NinetyDays).await;
            mock.shutdown().await;
            db.close().await.unwrap();
        }
    }
}

/// Discord fails before the page that holds the oldest notice. The ticket stays
/// open and nobody is told a period until the channel can be read.
#[tokio::test]
async fn an_unreadable_history_settles_nothing() {
    for (fault, notice) in [(Fault::None, NinetyDays), (Fault::LosesReplies, TwoYears)] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        if fault == Fault::None {
            let mock = channel.discord().await;
            press(&runtime(&db, &mock, V12), TicketAction::Open).await;
            channel.post_controls(&NinetyDays.opening_text());
            mock.shutdown().await;
        } else {
            crash_while_opening(&db, &channel, fault).await;
        }
        channel.chat(BEYOND_TRANSCRIPT);
        let (recorded, notices) = (promised(&db).await, channel.notices());

        let mock = channel.discord_with(Fault::HidesBefore(1050)).await;
        let blind = runtime(&db, &mock, V12);
        let ticket = blind.store.recoverable().await.unwrap().remove(0);
        assert!(blind.recover_ticket(&ticket).await.is_err());
        assert_close_refused(&db, &mock).await;
        assert_eq!(promised(&db).await, recorded);
        assert_eq!(channel.notices(), notices);
        mock.shutdown().await;

        let mock = channel.discord().await;
        assert_closes_with(&db, &mock, notice).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn quoting_a_notice_changes_nothing() {
    let Some(db) = database().await else { return };
    let channel = Channel::default();
    let mock = channel.discord().await;
    press(&runtime(&db, &mock, V12), TicketAction::Open).await;
    channel.post(OPENER, &NinetyDays.opening_text(), json!([]));
    channel.post(BOT, &NinetyDays.opening_text(), json!([]));
    // Another bot's message without action rows must not block a close.
    channel.post("402", "", json!([{"type": 10, "content": "hello"}]));
    channel.chat(OUT_OF_VIEW);
    restart_and_recover(&db, &mock).await;
    assert_closes_with(&db, &mock, TwoYears).await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

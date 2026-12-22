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

/// The ticket channel's messages, oldest first.
#[derive(Clone, Default)]
struct Channel(Arc<TaskMutex<Vec<Value>>>);

impl Channel {
    fn post(&self, author: &str, content: &str, components: Value) -> String {
        let mut messages = self.0.lock().unwrap();
        let id = (1000 + messages.len()).to_string();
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

    /// More messages than recovery reads.
    fn scroll_controls_out_of_view(&self) {
        for _ in 0..50 {
            self.post(OPENER, "hello", json!([]));
        }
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
        let channel = self.clone();
        let topic = TaskMutex::new("two-ticket:ticket".to_owned());
        MockRest::with_responder(move |request| {
            let path = request.path.strip_prefix("/api/v10").unwrap();
            let body = || serde_json::from_slice::<Value>(&request.body).unwrap();
            match (request.method.as_str(), path) {
                ("GET", "/channels/200") => {
                    ScriptedResponse::json(200, json!({"id": "200", "guild_id": "100", "type": 4}))
                }
                ("POST", "/guilds/100/channels") => {
                    *topic.lock().unwrap() = body()["topic"].as_str().unwrap().into();
                    ScriptedResponse::json(201, channel_document(&topic.lock().unwrap()))
                }
                ("GET", "/channels/600") => {
                    ScriptedResponse::json(200, channel_document(&topic.lock().unwrap()))
                }
                ("POST", "/channels/600/messages") => {
                    let message = body();
                    let id = channel.post(
                        BOT,
                        message["content"].as_str().unwrap(),
                        message["components"].clone(),
                    );
                    ScriptedResponse::json(200, json!({"id": id}))
                }
                ("GET", path) if path.starts_with("/channels/600/messages?") => {
                    let query = |key: &str| {
                        path.split(['?', '&'])
                            .find_map(|pair| pair.strip_prefix(key)?.parse::<u64>().ok())
                    };
                    let before = query("before=").unwrap_or(u64::MAX);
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
async fn opened_by_old_release(db: &TestDatabase) {
    sqlx::query("INSERT INTO tickets (id, guild_id, channel_id, opener_id, status, created_at) VALUES ('ticket', '100', '600', '500', 'open', '2026-12-20T00:00:00.000Z')")
        .execute(db.pool()).await.unwrap();
}

async fn recorded(db: &TestDatabase) -> Option<String> {
    sqlx::query_scalar("SELECT transcript_notice FROM tickets")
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
    assert_eq!(
        recorded(db).await.as_deref().unwrap_or("90 days"),
        notice.period()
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
        assert_eq!(recorded(&db).await.as_deref(), Some(notice.period()));
        assert_closes_with(&db, &mock, notice).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_ticket_opened_before_the_rollout_keeps_90_days() {
    for (visible, notices) in [(true, vec![NinetyDays]), (false, vec![NinetyDays; 2])] {
        let Some(db) = database().await else { return };
        opened_by_old_release(&db).await;
        let channel = Channel::default();
        channel.post_controls(&NinetyDays.opening_text());
        if !visible {
            channel.scroll_controls_out_of_view();
        }
        let mock = channel.discord().await;
        restart_and_recover(&db, &mock).await;
        assert_eq!(channel.notices(), notices);
        assert_eq!(recorded(&db).await.as_deref(), Some("90 days"));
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
        opened_by_old_release(&db).await;
        let channel = Channel::default();
        if let Some(wording) = wording {
            channel.post_controls(wording);
        }
        let mock = channel.discord().await;
        assert_closes_with(&db, &mock, NinetyDays).await;
        mock.shutdown().await;
        db.close().await.unwrap();
    }
}

/// Discord accepted the notice, then the process died before recording it.
#[tokio::test]
async fn a_lost_record_is_read_back_from_the_channel() {
    for recover_first in [true, false] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        let mock = channel.discord().await;
        press(&runtime(&db, &mock, V12), TicketAction::Open).await;
        sqlx::query("UPDATE tickets SET transcript_notice = NULL")
            .execute(db.pool())
            .await
            .unwrap();
        if recover_first {
            restart_and_recover(&db, &mock).await;
            assert_eq!(recorded(&db).await.as_deref(), Some("2 years"));
        }
        assert_eq!(channel.notices(), [TwoYears]);
        assert_closes_with(&db, &mock, TwoYears).await;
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
    channel.scroll_controls_out_of_view();
    restart_and_recover(&db, &mock).await;
    assert_eq!(channel.notices(), [TwoYears, TwoYears]);
    assert_closes_with(&db, &mock, TwoYears).await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

/// A rolled-back release reposts its own 90-day controls. That promise holds,
/// whether this release sees it at the next start or only at close.
#[tokio::test]
async fn a_90_day_notice_posted_during_a_rollback_wins() {
    for seen_at_start in [true, false] {
        let Some(db) = database().await else { return };
        let channel = Channel::default();
        let mock = channel.discord().await;
        press(&runtime(&db, &mock, V12), TicketAction::Open).await;
        channel.scroll_controls_out_of_view();
        channel.post_controls(&NinetyDays.opening_text());
        if !seen_at_start {
            channel.scroll_controls_out_of_view();
        }
        restart_and_recover(&db, &mock).await;
        let expected = if seen_at_start { "90 days" } else { "2 years" };
        assert_eq!(recorded(&db).await.as_deref(), Some(expected));
        assert_closes_with(&db, &mock, NinetyDays).await;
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
    restart_and_recover(&db, &mock).await;
    assert_closes_with(&db, &mock, TwoYears).await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

//! A reminder follows Discord's event list, not a stored copy that is minutes
//! or hours old. Discord and the database are disposable doubles.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::watch;
use two_bot_core::{
    now_iso,
    rsvp::{RsvpRecord, RsvpStatus},
    rsvp_store::put_rsvp,
};
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::{
    discord_test_common::{MockRest, RestRequest, ScriptedResponse},
    website_jobs::snapshot_events_once,
};

const GUILD: &str = "3333";
const EVENT: &str = "1546451670500642999";
const CHANNEL: &str = "1546451670500642111";
const MEMBER: &str = "1546451670500642888";
const MINUTE: u64 = 60_000;

/// Discord's answer to the event list: its events, or a refusal.
type EventList = Arc<Mutex<Option<Value>>>;

struct Server {
    db: TestDatabase,
    discord: MockRest,
    events: EventList,
    context: Context,
    shutdown: watch::Sender<bool>,
}

fn event(starts_at: u64, status: u8) -> Value {
    json!([{
        "id": EVENT, "guild_id": GUILD, "name": "Games night", "channel_id": CHANNEL,
        "scheduled_start_time": format_iso_ms(starts_at), "status": status,
    }])
}

impl Server {
    /// An event with one attendee that starts in ten minutes, as the last poll stored it.
    async fn with_due_event() -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP event reminder refresh: TWO_TEST_DATABASE_URL is not set");
            return None;
        };
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable database");
        let events: EventList = Arc::new(Mutex::new(Some(event(now_ms() + 10 * MINUTE, 1))));
        let list = events.clone();
        let discord = MockRest::with_responder(move |request: &RestRequest| {
            if request.method == "POST" {
                return ScriptedResponse::json(200, json!({"id": "9001"}));
            }
            match &*list.lock().expect("event list") {
                Some(events) => ScriptedResponse::json(200, events.clone()),
                None => ScriptedResponse::status(403),
            }
        })
        .await;
        crate::gateway::ensure_crypto_provider();
        let rest = ActionExecutor::with_proxy(
            "synthetic-reminder-test-token".to_owned(),
            Some(discord.origin()),
        )
        .expect("loopback executor");
        let context = Context::for_tests(url, db.pool().clone(), rest, GUILD.to_owned());
        let server = Self {
            db,
            discord,
            events,
            context,
            shutdown: watch::channel(false).0,
        };
        snapshot_events_once(
            server.db.pool(),
            &server.context.rest,
            GUILD,
            &server.shutdown.subscribe(),
            &now_iso(),
        )
        .await
        .expect("the poll stores the event");
        put_rsvp(
            server.db.pool(),
            &RsvpRecord {
                guild_id: GUILD.to_owned(),
                event_id: EVENT.to_owned(),
                user_id: MEMBER.to_owned(),
                status: RsvpStatus::Going,
                responded_at: now_iso(),
            },
        )
        .await
        .expect("store the RSVP");
        Some(server)
    }

    fn discord_now_lists(&self, events: Option<Value>) {
        *self.events.lock().expect("event list") = events;
    }

    async fn scheduler_runs(&self) {
        run(&self.context, &self.shutdown.subscribe())
            .await
            .expect("scheduler run");
    }

    fn reminders(&self) -> Vec<String> {
        self.discord
            .requests()
            .into_iter()
            .filter(|request| request.method == "POST")
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).expect("JSON body");
                body["content"].as_str().expect("content").to_owned()
            })
            .collect()
    }

    async fn close(self) {
        self.discord.shutdown().await;
        self.db.close().await.expect("verified teardown");
    }
}

#[tokio::test]
async fn an_event_cancelled_since_the_last_poll_reminds_nobody() {
    for cancelled in [json!([]), event(now_ms() + 10 * MINUTE, 4)] {
        let Some(server) = Server::with_due_event().await else {
            return;
        };
        server.discord_now_lists(Some(cancelled));
        server.scheduler_runs().await;
        assert_eq!(server.reminders(), Vec::<String>::new());
        server.close().await;
    }
}

#[tokio::test]
async fn an_event_moved_since_the_last_poll_is_reminded_at_its_new_time_only() {
    let Some(server) = Server::with_due_event().await else {
        return;
    };
    server.discord_now_lists(Some(event(now_ms() + 24 * 60 * MINUTE, 1)));
    server.scheduler_runs().await;
    assert_eq!(server.reminders(), Vec::<String>::new());

    server.discord_now_lists(Some(event(now_ms() + 5 * MINUTE, 1)));
    snapshot_events_once(
        server.db.pool(),
        &server.context.rest,
        GUILD,
        &server.shutdown.subscribe(),
        &now_iso(),
    )
    .await
    .expect("a later poll stores the new start");
    server.scheduler_runs().await;
    assert_eq!(server.reminders().len(), 1);
    server.close().await;
}

/// The stored event still reminds when Discord's list can't be read, and Discord's
/// list is read only while a reminder is due.
#[tokio::test]
async fn an_unreadable_event_list_keeps_the_reminder_and_one_read_is_enough() {
    let Some(server) = Server::with_due_event().await else {
        return;
    };
    server.discord_now_lists(None);
    let before = server.discord.requests().len();
    server.scheduler_runs().await;
    let reminders = server.reminders();
    assert_eq!(reminders.len(), 1);
    assert!(reminders[0].contains(&format!("<@{MEMBER}>")));
    let after = server.discord.requests().len();
    assert_eq!(after - before, 2, "one read of the list and one reminder");

    server.scheduler_runs().await;
    assert_eq!(server.discord.requests().len(), after);
    server.close().await;
}

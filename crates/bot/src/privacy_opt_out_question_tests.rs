//! `/privacy opt-out` under the opt-out policy, through the real dispatcher, a
//! migrated disposable database and a mock Discord.
#![cfg(test)]

use super::*;
use crate::privacy_opt_out_question::OptOutPolicy;
use two_bot_core::{
    leveling_store::{award_message, award_voice},
    router::{PRIVACY_OPT_OUT_KEEP_ID, PRIVACY_OPT_OUT_REVIEW_ID},
    settings::LiveSettingsWriter,
    voice_seeding::SparkCandidate,
    voice_seeding_store::{grant_founding_regular, record_solo, record_spark},
};
use two_bot_cutover::{
    db::{record_event, CutoverDb, FunnelWrite},
    parse::date_to_snowflake,
    privacy::{is_opted_out, opt_out_member},
};
use two_bot_testsupport::TestDatabase;

const SERVER: u64 = 100000000000000461;
const OTHER_SERVER: u64 = 100000000000000462;
const MEMBER: u64 = 100000000000000463;
const OTHER: u64 = 100000000000000464;
const STAFF_CHANNEL: &str = "100000000000000465";
const ROOM: u64 = 100000000000000466;
/// The production value in `wrangler/wrangler.toml`.
const START: &str = "2026-12-23T23:18:33Z";
const START_MS: u64 = 1_798_067_913_000;
const MINUTE_MS: u64 = 60_000;
const ANSWERS: [&str; 2] = [PRIVACY_OPT_OUT_KEEP_ID, PRIVACY_OPT_OUT_REVIEW_ID];

struct Fixture {
    test_db: TestDatabase,
    db: CutoverDb,
    runtime: Arc<CommandRuntime>,
    mock: MockRest,
    live: LiveSettingsWriter,
    now_ms: u64,
}

fn iso(ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

impl Fixture {
    async fn new(start: Option<&str>, staff_channel: Option<&str>, script: Vec<u16>) -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
        let test_db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database");
        let (mock, origin) = MockRest::start(script).await;
        let executor = ActionExecutor::with_proxy("mock-only-token".into(), Some(origin)).unwrap();
        let mut router_gates = gates(false, false);
        router_gates.configured_guild = Some(SERVER);
        let runtime = CommandRuntime::new(
            test_db.pool().clone(),
            executor,
            router_with_commands(router_gates),
            SERVER,
            false,
        );
        runtime
            .opt_out_policy
            .set(OptOutPolicy::from_setting(start))
            .unwrap();
        let (mut live, reader) = two_bot_core::settings::live_channel();
        runtime.set_live_settings(reader);
        // An empty row also keeps a channel in the test's own environment out.
        live.publish(&SettingsSnapshot {
            revision: 1,
            rows: vec![SettingRow {
                guild_id: SERVER.to_string(),
                key: crate::raid_runtime::CHANNEL_KEY.to_owned(),
                value: serde_json::json!(staff_channel.unwrap_or_default()),
                version: 1,
            }],
        });
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let fixture = Self {
            db: CutoverDb::from_pool(test_db.pool().clone()),
            test_db,
            runtime,
            mock,
            live,
            now_ms: u64::try_from(now).unwrap() * 1000,
        };
        fixture.take_part(OTHER + 100, 300).await;
        assert!(
            grant_founding_regular(fixture.db.pool(), SERVER, MEMBER, "fixture")
                .await
                .unwrap()
        );
        fixture
    }

    /// Have the member take part `minutes_ago`, through the bot's own writers. Each of them
    /// has to record it.
    async fn take_part(&self, partner: u64, minutes_ago: u64) {
        let pool = self.db.pool();
        let (guild, member) = (SERVER.to_string(), MEMBER.to_string());
        let start = self.now_ms - minutes_ago * MINUTE_MS;
        let at = iso(start);
        let (stored, _) = record_event(
            &self.db,
            &FunnelWrite {
                member_id: Some(member.clone()),
                guild_id: guild.clone(),
                // Unlike `first_message`, a member can have more than one of these.
                event_type: "voice_session_start".to_owned(),
                occurred_at: at.clone(),
                source: format!("opt-out-question-{minutes_ago}"),
                metadata: Some("{}".to_owned()),
            },
        )
        .await
        .unwrap();
        assert!(stored, "event");
        let message = award_message(pool, &guild, &member, &at, None, None, false)
            .await
            .unwrap();
        assert!(message.awarded > 0, "message XP");
        let voice = award_voice(pool, &guild, &member, 600, &at, None)
            .await
            .unwrap();
        assert!(voice.awarded > 0, "voice XP");
        let solo = record_solo(
            pool,
            SERVER,
            ROOM,
            (MEMBER, start..start + 5 * MINUTE_MS),
            60,
        )
        .await
        .unwrap();
        assert!(!solo.is_empty(), "solo XP");
        let spark = SparkCandidate {
            starter_id: MEMBER,
            joiner_id: partner,
            solo_eligible_since_ms: start,
            overlap_since_ms: start + 30 * MINUTE_MS,
        };
        assert!(
            record_spark(pool, SERVER, ROOM, spark)
                .await
                .unwrap()
                .is_some(),
            "Spark"
        );
    }

    async fn command(&self, name: &str, at_ms: u64) -> Vec<RestRequest> {
        let mut interaction = privacy_interaction_in(SERVER, MEMBER, Some(name));
        interaction.id = Id::new(date_to_snowflake(at_ms).parse().unwrap());
        self.send(&interaction).await
    }

    async fn press(&self, member: u64, button: &str) -> Vec<RestRequest> {
        self.send(&press(SERVER, member, button)).await
    }

    async fn send(&self, interaction: &Interaction) -> Vec<RestRequest> {
        let before = self.mock.requests().len();
        self.runtime.on_interaction(interaction).await;
        self.mock.requests().split_off(before)
    }

    async fn blocked(&self, member: u64) -> bool {
        is_opted_out(&self.db, &SERVER.to_string(), &member.to_string())
            .await
            .unwrap()
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    /// Every row of every table with the transaction that last wrote it, so that rewriting a
    /// row with the same values shows too.
    async fn everything_stored(&self) -> Vec<String> {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT quote_ident(tablename) FROM pg_tables WHERE schemaname = 'public' ORDER BY 1",
        )
        .fetch_all(self.db.pool())
        .await
        .unwrap();
        let mut stored = Vec::new();
        for table in tables {
            let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT '{table} ' || xmin::text || ' ' || t::text FROM {table} t ORDER BY 1"
            )))
            .fetch_all(self.db.pool())
            .await
            .unwrap();
            stored.extend(rows);
        }
        stored
    }

    async fn close(self) {
        drop(self.live);
        drop(self.runtime);
        self.mock.shutdown().await;
        self.test_db.close().await.unwrap();
    }
}

fn press(server: u64, member: u64, button: &str) -> Interaction {
    let mut interaction = privacy_interaction_in(server, member, Some("status"));
    interaction.id = Id::new(date_to_snowflake(START_MS + 1).parse().unwrap());
    interaction.kind = InteractionType::MessageComponent;
    interaction.data = Some(InteractionData::MessageComponent(Box::new(
        MessageComponentInteractionData {
            custom_id: button.to_owned(),
            component_type: ComponentType::Button,
            resolved: None,
            values: Vec::new(),
        },
    )));
    interaction
}

fn json(request: &RestRequest) -> serde_json::Value {
    serde_json::from_slice(&request.body).unwrap()
}

/// The text that the member's private message ends with.
fn reply(requests: &[RestRequest]) -> String {
    let last = requests.last().expect("one reply");
    assert!(last.path.ends_with("/messages/@original"), "{}", last.path);
    json(last)["content"].as_str().unwrap().to_owned()
}

fn staff_posts(requests: &[RestRequest]) -> Vec<&RestRequest> {
    requests
        .iter()
        .filter(|request| request.path.ends_with("/messages") && request.method == "POST")
        .collect()
}

/// No text may ask for, name or hint at a place.
fn assert_no_place(text: &str, source: &str) {
    let text = text.to_lowercase();
    let mut words = text.split(|c: char| !c.is_alphanumeric());
    let place = words.find(|word| {
        ["usa", "eu", "eea", "uk", "gdpr", "country", "region"].contains(word)
            || ["united", "europe", "residen"]
                .iter()
                .any(|start| word.starts_with(start))
    });
    assert_eq!(place, None, "{source}: {text}");
}

#[tokio::test]
async fn without_a_start_or_before_it_opt_out_acts_at_once() {
    for (start, at_ms) in [
        (None, START_MS + 1),
        (Some(""), START_MS + 1),
        (Some("on"), START_MS + 1),
        (Some("2027-01-11"), START_MS + 1),
        (Some("2027-01-11T12:00:00+01:00"), START_MS + 1),
        (Some(START), START_MS - 1),
    ] {
        let fixture = Fixture::new(start, Some(STAFF_CHANNEL), Vec::new()).await;
        let requests = fixture.command("opt-out", at_ms).await;

        assert_eq!(requests.len(), 2, "{start:?}: one defer, one reply");
        assert!(json(&requests[1]).get("components").is_none(), "{start:?}");
        assert!(reply(&requests).starts_with("You are opted out of analytics"));
        assert!(fixture.blocked(MEMBER).await, "{start:?}");
        assert_eq!(fixture.count("events").await, 0, "{start:?}");
        assert_eq!(fixture.count("privacy_opt_out_audit").await, 1, "{start:?}");
        fixture.close().await;
    }
}

#[tokio::test]
async fn from_the_start_opt_out_asks_privately_and_writes_nothing() {
    let fixture = Fixture::new(Some(START), Some(STAFF_CHANNEL), Vec::new()).await;
    let before = fixture.everything_stored().await;
    let requests = fixture.command("opt-out", START_MS).await;

    assert_eq!(requests.len(), 2);
    assert_eq!(json(&requests[0])["data"]["flags"], 64, "only they see it");
    let row = &json(&requests[1])["components"][0]["components"];
    let ids: Vec<_> = row
        .as_array()
        .unwrap()
        .iter()
        .map(|button| button["custom_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ANSWERS);
    assert_no_place(&String::from_utf8_lossy(&requests[1].body), "question");
    assert_eq!(fixture.everything_stored().await, before);

    // Every other privacy command still answers at once.
    for name in ["status", "opt-in", "delete", "leaderboard-opt-out"] {
        let requests = fixture.command(name, START_MS).await;
        assert!(json(&requests[1]).get("components").is_none(), "{name}");
    }
    fixture.close().await;
}

#[tokio::test]
async fn no_answer_writes_anything_and_recording_goes_on() {
    for (button, channel, script, text, posts) in [
        (
            PRIVACY_OPT_OUT_KEEP_ID,
            Some(STAFF_CHANNEL),
            Vec::new(),
            "Nothing changed. Your activity in this server still counts",
            0,
        ),
        (
            PRIVACY_OPT_OUT_REVIEW_ID,
            Some(STAFF_CHANNEL),
            Vec::new(),
            "Your request is with the server owner",
            1,
        ),
        (
            PRIVACY_OPT_OUT_REVIEW_ID,
            None,
            Vec::new(),
            "nobody has it yet",
            0,
        ),
        (
            PRIVACY_OPT_OUT_REVIEW_ID,
            Some("not-a-channel"),
            Vec::new(),
            "nobody has it yet",
            0,
        ),
        (
            PRIVACY_OPT_OUT_REVIEW_ID,
            Some(STAFF_CHANNEL),
            vec![200, 403],
            "nobody has it yet",
            1,
        ),
    ] {
        let case = format!("{button} {channel:?} {script:?}");
        let fixture = Fixture::new(Some(START), channel, script).await;
        for table in ["xp_awards", "member_badges", "voice_spark_events", "events"] {
            assert!(fixture.count(table).await > 0, "{table} has a row to lose");
        }
        let before = fixture.everything_stored().await;
        let interaction = press(SERVER, MEMBER, button);
        let capture = crate::logging::Capture::default();
        let requests = {
            let _logs = tracing::subscriber::set_default(crate::logging::capture_subscriber(
                capture.clone(),
            ));
            two_bot_discord::flow::in_interaction_flow(&interaction, fixture.send(&interaction))
                .await
        };

        assert_eq!(fixture.everything_stored().await, before, "{case}");
        assert!(!fixture.blocked(MEMBER).await, "{case}");
        assert_eq!(json(&requests[0])["type"], 6, "{case}: update in place");
        let shown = reply(&requests);
        assert!(shown.contains(text), "{case}: {shown}");
        assert_eq!(
            json(requests.last().unwrap())["components"],
            serde_json::json!([]),
            "{case}: the buttons are gone"
        );
        let notices = staff_posts(&requests);
        assert_eq!(notices.len(), posts, "{case}");
        for notice in notices {
            assert!(notice.path.contains(STAFF_CHANNEL), "{}", notice.path);
            let body = json(notice);
            assert_eq!(body["allowed_mentions"]["parse"], serde_json::json!([]));
            let content = body["content"].as_str().unwrap();
            assert!(content.contains(&MEMBER.to_string()), "{content}");
        }
        for request in &requests[1..] {
            let content = json(request)["content"].as_str().unwrap().to_owned();
            assert_no_place(&content, &case);
        }
        // No role or member call: only the callback, the staff post and the reply.
        assert_eq!(requests.len(), 2 + posts, "{case}");
        let logs = serde_json::to_string(&capture.lines()).unwrap();
        assert!(logs.contains("two:privacy"), "the flow was logged: {logs}");
        assert!(!logs.contains(button), "{case}: the answer is in the logs");

        fixture.take_part(OTHER, 120).await;
        assert_eq!(fixture.count("voice_spark_events").await, 2, "{case}");
        assert_eq!(fixture.count("events").await, 2, "{case}");
        fixture.close().await;
    }
}

#[tokio::test]
async fn an_answer_acts_only_on_whoever_gives_it_in_this_server() {
    let fixture = Fixture::new(Some(START), Some(STAFF_CHANNEL), Vec::new()).await;
    fixture.command("opt-out", START_MS).await;

    let requests = fixture.press(OTHER, PRIVACY_OPT_OUT_REVIEW_ID).await;
    let notice = json(staff_posts(&requests)[0]);
    let content = notice["content"].as_str().unwrap();
    assert!(content.contains(&OTHER.to_string()), "{content}");
    assert!(!content.contains(&MEMBER.to_string()), "{content}");
    for button in ANSWERS {
        let foreign = press(OTHER_SERVER, MEMBER, button);
        assert!(fixture.send(&foreign).await.is_empty(), "{button}");
    }
    fixture.close().await;
}

#[tokio::test]
async fn an_opted_out_member_is_not_asked_and_each_confirmation_advances_the_board_revision() {
    let fixture = Fixture::new(Some(START), Some(STAFF_CHANNEL), Vec::new()).await;
    fixture.command("opt-out", START_MS - 1).await;
    assert!(fixture.blocked(MEMBER).await);
    let stored = || async {
        let (since, revision, version): (time::OffsetDateTime, i64, String) = sqlx::query_as(
            "SELECT opted_out_at, revision, r.xmin::text
             FROM privacy_opt_outs CROSS JOIN leaderboard_hide_revision r
             WHERE r.singleton",
        )
        .fetch_one(fixture.test_db.pool())
        .await
        .unwrap();
        let mut others = fixture.everything_stored().await;
        others.retain(|row| !row.starts_with("privacy_opt_outs "));
        let count = others.len();
        others.retain(|row| !row.starts_with("leaderboard_hide_revision "));
        assert_eq!(count - others.len(), 1);
        (since, revision, version, others)
    };
    let (mut since, mut revision, mut version, others) = stored().await;

    let command = fixture.command("opt-out", START_MS).await;
    assert!(json(&command[1]).get("components").is_none());
    let mut answers = vec![("opt-out", command)];
    let mut times = vec![stored().await];
    for button in ANSWERS {
        answers.push((button, fixture.press(MEMBER, button).await));
        times.push(stored().await);
    }
    for ((asked, requests), (now, current, row_version, rows)) in answers.iter().zip(times) {
        assert!(reply(requests).contains("already opted out"), "{asked}");
        assert!(staff_posts(requests).is_empty(), "{asked}");
        if *asked == PRIVACY_OPT_OUT_KEEP_ID {
            assert_eq!(now, since, "{asked}");
            assert_eq!(row_version, version, "{asked}");
        } else {
            assert!(now > since, "{asked}");
            revision += 1;
        }
        assert_eq!(current, revision, "{asked}");
        assert_eq!(rows, others, "{asked}");
        since = now;
        version = row_version;
    }
    assert!(fixture.blocked(MEMBER).await);
    fixture.close().await;
}

/// Declining needs no step in the bot, so the member has to be as they were before asking.
#[tokio::test]
async fn a_declined_request_leaves_the_member_as_they_were() {
    let fixture = Fixture::new(Some(START), Some(STAFF_CHANNEL), Vec::new()).await;
    let before = fixture.everything_stored().await;
    fixture.command("opt-out", START_MS).await;
    let requests = fixture.press(MEMBER, PRIVACY_OPT_OUT_REVIEW_ID).await;
    assert_eq!(staff_posts(&requests).len(), 1);
    // The operator tool without `--execute` does this one read.
    assert!(!fixture.blocked(MEMBER).await);
    assert_eq!(fixture.everything_stored().await, before);

    fixture.take_part(OTHER, 120).await;
    assert_eq!(fixture.count("voice_spark_events").await, 2);
    assert_eq!(fixture.count("events").await, 2);
    let status = reply(&fixture.command("status", START_MS + 2).await);
    assert!(!status.contains("You are opted out"), "{status}");

    // They can ask again.
    let requests = fixture.command("opt-out", START_MS + 3).await;
    assert!(json(&requests[1]).get("components").is_some());
    fixture.close().await;
}

#[tokio::test]
async fn only_the_operator_step_opts_a_member_out_after_a_request() {
    let fixture = Fixture::new(Some(START), Some(STAFF_CHANNEL), Vec::new()).await;
    fixture.press(MEMBER, PRIVACY_OPT_OUT_REVIEW_ID).await;
    assert!(!fixture.blocked(MEMBER).await);
    let (guild, member) = (SERVER.to_string(), MEMBER.to_string());
    opt_out_member(&fixture.db, &guild, &member, "operator:owner-approved")
        .await
        .unwrap();

    assert!(fixture.blocked(MEMBER).await);
    assert_eq!(fixture.count("events").await, 0);
    let status = reply(&fixture.command("status", START_MS + 2).await);
    assert!(status.contains("opted out"), "{status}");
    fixture.close().await;
}

#[tokio::test]
async fn a_question_left_open_does_nothing_once_the_policy_is_off() {
    let fixture = Fixture::new(None, Some(STAFF_CHANNEL), Vec::new()).await;
    let before = fixture.everything_stored().await;
    for button in ANSWERS {
        let requests = fixture.press(MEMBER, button).await;
        assert!(reply(&requests).contains("no longer open"), "{button}");
        assert!(staff_posts(&requests).is_empty(), "{button}");
    }
    assert_eq!(fixture.everything_stored().await, before);
    fixture.close().await;
}

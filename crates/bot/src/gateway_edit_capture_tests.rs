//! A stored edit ends in a hash. It must not depend on anything a member wrote, and real edits must still count.
//! Each check runs on both captures that store edits.

use serde_json::{json, Value};
use sqlx::PgPool;
use std::future::Future;
use two_bot::channel_activity::{Capture, Kind};
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 100_000_000_000_000_001;
const EDITED: &str = "2026-11-30T00:01:02.000001+00:00";

#[derive(Clone, Copy, Debug)]
enum Path {
    Lifecycle,
    ChannelActivity,
}

/// One connection of a bot. Its deliveries are saved one at a time.
struct Bot {
    path: Path,
    pool: PgPool,
    session: GatewaySession,
}

impl Bot {
    fn new(path: Path, pool: &PgPool, session_id: &str) -> Self {
        Self {
            path,
            pool: pool.clone(),
            session: GatewaySession {
                session_id: session_id.into(),
                sequence: 0,
                resume_url: "wss://gateway.discord.gg".into(),
                updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
            },
        }
    }

    /// Stores what `edit` leaves when it arrives under the session's current sequence.
    async fn receive(&self, edit: &Value) {
        let (text, session) = (json!({"d": edit}).to_string(), &self.session);
        match self.path {
            Path::Lifecycle => {
                let row = super::message(
                    twilight_model::id::Id::new(GUILD),
                    Kind::MessageUpdate,
                    &text,
                )
                .expect("edit in the configured guild");
                GatewaySessionStore::new(self.pool.clone(), GUILD.to_string(), 0)
                    .commit_dispatch_with_captures(session, Default::default(), None, None, &[row])
                    .await
                    .expect("lifecycle commit");
            }
            Path::ChannelActivity => {
                let store = GatewaySessionStore::new(self.pool.clone(), GUILD.to_string(), 0);
                let (capture, writer) =
                    Capture::start(store, GUILD, Some("1"), Default::default()).unwrap();
                let (id, at) = (&session.session_id, session.updated_at_ms);
                assert!(capture.observe(Kind::MessageUpdate, &text, id, session.sequence, at));
                drop(capture);
                writer.await.unwrap();
            }
        }
    }

    /// The row count after each edit, every one under the next sequence.
    async fn rows_after(&mut self, edits: &[Value]) -> Vec<usize> {
        let mut rows = Vec::new();
        for edit in edits {
            self.session.sequence += 1;
            self.receive(edit).await;
            rows.push(stored_keys(&self.pool).await.len());
        }
        rows
    }
}

/// The `dedup_key` of each stored edit, oldest first.
async fn stored_keys(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT dedup_key FROM event_store WHERE event_type = 'MESSAGE_UPDATE' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// An edit with text in every place a message can hold it. `changed` replaces fields by their path.
fn edit(changed: &[(&str, Value)]) -> Value {
    let mut edit = json!({
        "guild_id": GUILD.to_string(), "channel_id": "11", "id": "12",
        "author": {"id": "200000000000000001", "username": "made up"},
        "edited_timestamp": EDITED, "pinned": false, "flags": 0, "content": "a",
        "referenced_message": {"content": "a"},
        "message_snapshots": [{"message": {"content": "a"}}],
        "embeds": [{"title": "a", "description": "a"}],
        "attachments": [{"id": "13", "filename": "a", "description": "a"}],
        "poll": {"question": {"text": "a"}, "answers": [{"poll_media": {"text": "a"}}]},
        "components": [{"components": [{"label": "a"}]}],
    });
    for (path, value) in changed {
        *edit.pointer_mut(path).unwrap() = value.clone();
    }
    edit
}

const TEXTS: [&str; 10] = [
    "/content",
    "/referenced_message/content",
    "/message_snapshots/0/message/content",
    "/embeds/0/title",
    "/embeds/0/description",
    "/attachments/0/filename",
    "/attachments/0/description",
    "/poll/question/text",
    "/poll/answers/0/poll_media/text",
    "/components/0/components/0/label",
];

/// Runs a check for each capture on its own database.
async fn on_both_paths<F: Future<Output = ()>>(check: impl Fn(Path, PgPool) -> F) {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    for path in [Path::Lifecycle, Path::ChannelActivity] {
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .unwrap();
        check(path, db.pool().clone()).await;
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn text_of_an_edit_changes_neither_its_key_nor_its_rows() {
    on_both_paths(|path, pool| async move {
        let same_edit: Vec<_> = std::iter::once(edit(&[]))
            .chain(TEXTS.map(|text| edit(&[(text, json!("b"))])))
            .collect();
        let rows = Bot::new(path, &pool, "one").rows_after(&same_edit).await;
        assert_eq!(rows, [1; 11], "{path:?} rows");

        // The same delivery with other text, each time into an empty table, so every key gets stored.
        let bot = Bot::new(path, &pool, "one");
        let mut keys = Vec::new();
        for edit in &same_edit {
            sqlx::query("TRUNCATE event_store")
                .execute(&pool)
                .await
                .unwrap();
            // The checkpoint would skip a sequence it has already saved.
            sqlx::query("DELETE FROM gateway_sessions")
                .execute(&pool)
                .await
                .unwrap();
            bot.receive(edit).await;
            keys.extend(stored_keys(&pool).await);
        }
        assert_eq!(keys.len(), 11, "{path:?} keys");
        keys.dedup();
        assert_eq!(keys.len(), 1, "{path:?} {keys:?}");
    })
    .await;
}

#[tokio::test]
async fn an_edit_with_its_fields_in_another_order_is_the_same_edit() {
    on_both_paths(|path, pool| async move {
        let edit = edit(&[]);
        let fields = edit.as_object().unwrap().clone();
        let other: Value = fields.into_iter().rev().collect();
        assert_ne!(edit.to_string(), other.to_string());
        let alternating = [edit.clone(), other.clone(), edit, other];
        let rows = Bot::new(path, &pool, "one").rows_after(&alternating).await;
        assert_eq!(rows, [1; 4], "{path:?}");
    })
    .await;
}

#[tokio::test]
async fn different_edits_are_all_kept() {
    on_both_paths(|path, pool| async move {
        let different = [
            edit(&[]),
            edit(&[(
                "/edited_timestamp",
                json!("2026-11-30T00:01:02.000002+00:00"),
            )]),
            // Discord repeats the old edit time when something else about the message changes.
            edit(&[("/pinned", json!(true))]),
            edit(&[("/flags", json!(4))]),
            edit(&[("/embeds", json!([]))]),
            edit(&[]),
        ];
        let twice: Vec<_> = different
            .iter()
            .flat_map(|edit| [edit.clone(), edit.clone()])
            .collect();
        let rows = Bot::new(path, &pool, "one").rows_after(&twice).await;
        assert_eq!(rows, [1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6], "{path:?}");
    })
    .await;
}

/// Without a time, a second pin or link preview can look like a repeat. Only the same delivery is dropped.
#[tokio::test]
async fn updates_without_an_edit_time_are_all_kept() {
    on_both_paths(|path, pool| async move {
        let mut partial = edit(&[]);
        for field in ["edited_timestamp", "pinned", "flags", "content"] {
            partial.as_object_mut().unwrap().remove(field);
        }
        let untimed = edit(&[("/edited_timestamp", json!(null))]);
        let preview = edit(&[
            ("/edited_timestamp", json!(null)),
            ("/embeds/0/title", json!("b")),
        ]);
        let mut bot = Bot::new(path, &pool, "one");
        let rows = bot
            .rows_after(&[untimed, preview, partial.clone(), partial.clone()])
            .await;
        assert_eq!(rows, [1, 2, 3, 4], "{path:?}");
        bot.receive(&partial).await;
        assert_eq!(stored_keys(&pool).await.len(), 4, "{path:?} same delivery");
    })
    .await;
}

/// An edit without its author can be stored only if the message itself was. It must not hide the same edit
/// with the author, which comes in the same batch here.
#[tokio::test]
async fn an_edit_without_its_author_hides_no_other() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    let store = GatewaySessionStore::new(db.pool().clone(), GUILD.to_string(), 0);
    let (capture, writer) = Capture::start(store, GUILD, Some("1"), Default::default()).unwrap();
    let named = edit(&[]);
    let mut unnamed = named.clone();
    unnamed.as_object_mut().unwrap().remove("author");
    let now = two_bot_core::funnel::now_millis_for_test();
    for (sequence, edit) in (1..).zip([unnamed, named]) {
        let text = json!({"d": edit}).to_string();
        assert!(capture.observe(Kind::MessageUpdate, &text, "one", sequence, now));
    }
    drop(capture);
    writer.await.unwrap();
    let stored = stored_keys(db.pool()).await;
    db.close().await.unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
}

#[tokio::test]
async fn two_connections_store_each_edit_once() {
    on_both_paths(|path, pool| async move {
        let mut bots = ["one", "two"].map(|session| Bot::new(path, &pool, session));
        for second in 0..10 {
            let time = json!(format!("2026-11-30T00:01:{second:02}.000001+00:00"));
            // The second connection gets it with other text, as after a change to the quoted message.
            let copies = ["a", "b"].map(|text| {
                edit(&[
                    ("/edited_timestamp", time.clone()),
                    ("/referenced_message/content", json!(text)),
                ])
            });
            let [one, two] = &mut bots;
            for bot in [&mut *one, &mut *two] {
                bot.session.sequence += 1;
                bot.session.updated_at_ms += 10;
            }
            tokio::join!(one.receive(&copies[0]), two.receive(&copies[1]));
        }
        assert_eq!(stored_keys(&pool).await.len(), 10, "{path:?}");
    })
    .await;
}

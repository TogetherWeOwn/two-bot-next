//! A ghost-cleanup delete that Discord confirmed frees the shared send lane, and
//! one that it did not confirm keeps the lane and the tracked rooms (#3529). The
//! send lane and the room store are the real PostgreSQL ones. Only Discord is
//! simulated.
use std::sync::{Arc, Mutex};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use two_bot_core::{
    send_admission::{AdmissionError, PgSendAdmission, SendAdmission},
    voice_rooms::VoiceRoom,
};
use two_bot_cutover::{ghost_cleanup::apply_deletes, voice_rooms::PgRoomStore, RestClient};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 100000000000000010;
const FIRST: &str = "100000000000000101";
const SECOND: &str = "100000000000000102";
const TOKEN: &str = "made-up-ghost-cleanup";

const DELETED: &str =
    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 11\r\n\r\n{\"id\":\"10\"}";
const NO_CONTENT: &str = "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n";
const ABSENT: &str =
    "HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 42\r\n\r\n{\"message\":\"Unknown Channel\",\"code\":10003}";
const FORBIDDEN: &str =
    "HTTP/1.1 403 Forbidden\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}";
const SERVER_ERROR: &str =
    "HTTP/1.1 500 Internal Server Error\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}";
const CUT_OFF: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 11\r\n\r\n{\"id\"";
const NO_ANSWER: &str = "";

/// What one cleanup left behind.
struct Cleanup {
    /// Channels whose delete reached Discord, in order.
    sent: Vec<String>,
    deleted: Vec<String>,
    failed: Vec<String>,
    tracked: Vec<String>,
    /// Whether another process may make the next Discord call.
    next_call: Result<(), AdmissionError>,
}

/// Cleans up both rooms while Discord gives each delete its answer.
async fn clean_up(first: &'static str, second: &'static str) -> Cleanup {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated fixture");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let seen = sent.clone();
    let discord = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let request = String::from_utf8(request).unwrap();
            let channel = request
                .strip_prefix("DELETE /api/v10/channels/")
                .and_then(|rest| rest.split(' ').next())
                .expect("only channel deletes are sent");
            seen.lock().unwrap().push(channel.to_owned());
            let answer = if channel == FIRST { first } else { second };
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
    });

    let store = PgRoomStore::new(db.pool().clone());
    let rooms = [FIRST, SECOND].map(|channel| VoiceRoom {
        guild_id: GUILD,
        channel_id: channel.parse().unwrap(),
        creator_channel_id: 7,
        owner_id: 41,
        original_creator_id: 41,
        name_seed: 1,
        created_at: "2026-09-20T12:00:00.000Z".to_owned(),
    });
    for room in &rooms {
        assert!(store.add_room(room).await.unwrap());
    }
    let lane = PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap();
    let client = RestClient::with_admission(TOKEN.to_owned(), Some(origin), Arc::new(lane));
    let (deleted, failed) = apply_deletes(&client, &store, GUILD, &rooms, "ghost cleanup").await;

    let other_process = db.independent_pool().await.unwrap();
    let next_call = PgSendAdmission::new(other_process, TOKEN)
        .unwrap()
        .admit()
        .await
        .map(|_| ());
    let mut tracked: Vec<String> = store
        .rooms_in_guild(GUILD)
        .await
        .unwrap()
        .iter()
        .map(|room| room.channel_id.to_string())
        .collect();
    tracked.sort();
    discord.abort();
    db.close().await.unwrap();
    let sent = sent.lock().unwrap().clone();
    Cleanup {
        sent,
        deleted,
        failed: failed.into_iter().map(|f| f.channel_id).collect(),
        tracked,
        next_call,
    }
}

#[tokio::test]
async fn a_confirmed_delete_lets_the_next_one_go_out() {
    for answer in [DELETED, NO_CONTENT] {
        let after = clean_up(answer, answer).await;
        assert_eq!(after.sent, [FIRST, SECOND], "{answer}");
        assert_eq!(after.deleted, [FIRST, SECOND], "{answer}");
        assert!(after.failed.is_empty(), "{answer}: {:?}", after.failed);
        assert!(after.tracked.is_empty(), "{answer}: {:?}", after.tracked);
        assert_eq!(after.next_call, Ok(()), "{answer}");
    }
}

#[tokio::test]
async fn an_unconfirmed_delete_keeps_the_lane_and_both_rooms() {
    for answer in [SERVER_ERROR, CUT_OFF, NO_ANSWER] {
        let after = clean_up(answer, DELETED).await;
        assert_eq!(after.sent, [FIRST], "{answer}");
        assert!(after.deleted.is_empty(), "{answer}: {:?}", after.deleted);
        assert_eq!(after.failed, [FIRST, SECOND], "{answer}");
        assert_eq!(after.tracked, [FIRST, SECOND], "{answer}");
        assert_eq!(after.next_call, Err(AdmissionError::Blocked), "{answer}");
    }
}

#[tokio::test]
async fn a_refused_room_stays_tracked_and_an_absent_one_is_forgotten() {
    let after = clean_up(FORBIDDEN, ABSENT).await;
    assert_eq!(after.sent, [FIRST, SECOND]);
    assert_eq!(after.deleted, [SECOND]);
    assert_eq!(after.failed, [FIRST]);
    assert_eq!(after.tracked, [FIRST]);
    assert_eq!(after.next_call, Ok(()));
}

//! Discord returns the newest entries first, up to 100 at a time, and `before` asks for older
//! ones: <https://docs.discord.com/developers/resources/audit-log>. An entry's ID holds its time.

use super::*;
use std::slice::from_ref;
use two_bot_core::send_admission::SendCooldown;

const AUDIT_LOG: &[&str] = &["--snapshot=audit-log"];
const KIND: &str = "SNAPSHOT_AUDIT_LOG";
const DAY: i64 = 86_400;
const ACTOR: &str = "777777777777777777";
const TARGET: &str = "888888888888888888";

fn entry(id: &str, action: u16, target: Option<&str>) -> Value {
    json!({
        "id": id, "action_type": action, "user_id": ACTOR, "target_id": target,
        "reason": SENTINEL, "options": {"channel_id": CHANNEL, "count": SENTINEL},
        "changes": [{"key": "name", "old_value": SENTINEL, "new_value": SENTINEL}],
    })
}

fn entries(ids: &[String]) -> Reply {
    let entries: Vec<_> = ids.iter().map(|id| entry(id, 10, Some(TARGET))).collect();
    page(json!({"audit_log_entries": entries, "users": [{"username": SENTINEL}]}))
}

/// A full page of IDs, one per second and newest first.
fn full_page(newest: i64) -> Vec<String> {
    (0..PAGE as i64).map(|age| id_at(newest - age)).collect()
}

async fn stored(backfill: &Backfill) -> Vec<String> {
    let rows = backfill.rows(KIND, "event_time DESC").await;
    let id = |row: &Value| row["audit_log_entry_id"].as_str().unwrap().to_owned();
    rows.iter().map(id).collect()
}

#[tokio::test]
async fn audit_log_pagination_limit_1_to_100_before_after_covers_45d_window() {
    let now = now();
    let first = full_page(now - 60);
    let (inside, outside) = (id_at(now - 44 * DAY), id_at(now - 46 * DAY));
    // Newer entries arrive between runs. Discord then returns them ahead of entries already stored.
    let later = [id_at(now - 10), id_at(now - 20)];
    let newest = [&later[..], &first[..PAGE - 2]].concat();
    let backfill = Backfill::start(vec![
        entries(&first),
        entries(&[inside.clone(), outside]),
        entries(&newest),
        entries(&[]),
        entries(&[]),
    ])
    .await;

    let cursor = backfill.snapshot(AUDIT_LOG).await.unwrap().unwrap();
    assert_eq!(cursor, first[PAGE - 1], "the page ends at its oldest entry");
    backfill.checkpoint("audit", &cursor).await;
    assert_eq!(backfill.cursor("audit").await.as_ref(), Some(&cursor));
    assert_eq!(backfill.resume(AUDIT_LOG, &cursor).await, Ok(None));
    let mut expected = [&first[..], &[inside]].concat();
    assert_eq!(stored(&backfill).await, expected, "44 days in, 46 days out");

    backfill.snapshot(AUDIT_LOG).await.unwrap();
    expected.splice(..0, later);
    assert_eq!(stored(&backfill).await, expected, "newer entries land once");

    for limit in ["--limit=0", "--limit=101"] {
        assert_eq!(backfill.snapshot(&[AUDIT_LOG[0], limit]).await, Ok(None));
    }
    let requests = backfill.discord.reads();
    assert_eq!(requests.len(), 5);
    assert_limits(&requests);
    for request in &requests {
        assert_eq!(request.path, format!("/api/v10/guilds/{GUILD}/audit-logs"));
        assert_eq!(request.query("after"), None);
    }
    let before: Vec<_> = requests
        .iter()
        .map(|request| request.query("before"))
        .collect();
    assert_eq!(before, [None, Some(cursor.as_str()), None, None, None]);
    backfill.finish().await;
}

#[tokio::test]
async fn audit_log_requests_ride_rate_limit_client_never_direct_rest() {
    let id = id_at(now() - 60);
    let backfill = Backfill::start(vec![entries(from_ref(&id))]).await;
    assert_eq!(backfill.snapshot(AUDIT_LOG).await, Ok(None));
    let requests = backfill.discord.all();
    assert_eq!(
        requests.len(),
        1,
        "only the admitted request reaches Discord"
    );
    assert_eq!(
        requests[0].path,
        format!("/api/v10/guilds/{GUILD}/audit-logs")
    );
    assert_eq!(requests[0].query("limit"), Some("100"));
    assert_eq!(backfill.rest.requests(), 1);
    assert_eq!(stored(&backfill).await, [id]);

    // While the shared admission is on hold, nothing may go around it.
    let hold = Some(SendCooldown::Indefinite);
    let permit = backfill.admission.durable.admit().await.unwrap();
    permit.complete(hold).await.unwrap();
    assert!(backfill.snapshot(AUDIT_LOG).await.is_err());
    assert_eq!(backfill.discord.all().len(), 1);
    assert_eq!(stored(&backfill).await.len(), 1);

    let shown = format!("{:?}", backfill.rest);
    for secret in [TOKEN, GUILD] {
        assert!(!shown.contains(secret), "the client's debug text leaks");
    }
    backfill.finish().await;
}

#[tokio::test]
async fn audit_cursor_persists_per_window_and_resumes_mid_window() {
    let now = now();
    let (first, second) = (full_page(now - 60), full_page(now - DAY));
    let mut backfill = Backfill::start(vec![entries(&first), entries(&second)]).await;
    let cursor = backfill.snapshot(AUDIT_LOG).await.unwrap().unwrap();
    backfill.checkpoint("audit", &cursor).await;

    backfill.restart().await;
    let resumed = backfill.cursor("audit").await.unwrap();
    assert_eq!(resumed, first[PAGE - 1], "a restart continues mid-window");
    assert_eq!(backfill.cursor("members").await, None);
    backfill.assert_no_zero_cursor().await;

    let next = backfill.resume(AUDIT_LOG, &resumed).await.unwrap().unwrap();
    let requests = backfill.discord.reads();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].query("before"), Some(first[PAGE - 1].as_str()));
    assert_eq!(stored(&backfill).await, [first, second.clone()].concat());
    backfill.checkpoint("audit", &next).await;
    assert_eq!(backfill.cursor("audit").await.as_ref(), second.last());
    backfill.finish().await;
}

#[tokio::test]
async fn audit_rows_hold_ids_timestamps_enums_only() {
    let now = now();
    let (newer, older) = (id_at(now - 60), id_at(now - 30 * DAY));
    let backfill = Backfill::start(vec![page(json!({"audit_log_entries": [
        entry(&newer, 10, Some(TARGET)), entry(&older, 11, None),
    ]}))])
    .await;
    assert_eq!(backfill.snapshot(AUDIT_LOG).await, Ok(None));

    assert_eq!(
        backfill.filled_columns(KIND).await,
        columns(&[
            ("action_type", "integer"),
            ("actor_id", "text"),
            ("audit_log_entry_id", "text"),
            ("dedup_key", "text"),
            ("event_time", "timestamp with time zone"),
            ("event_type", "text"),
            ("guild_id", "text"),
            ("id", "bigint"),
            ("received_at", "timestamp with time zone"),
            ("target_id", "text"),
        ]),
        "no reason, options or changes"
    );
    let rows: Vec<(String, i32, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT audit_log_entry_id, action_type, actor_id, target_id,
                extract(epoch FROM event_time)::bigint
         FROM event_store WHERE event_type = $1 AND guild_id = $2 ORDER BY event_time DESC",
    )
    .bind(KIND)
    .bind(GUILD)
    .fetch_all(&backfill.pool)
    .await
    .unwrap();
    let (actor, target) = (ACTOR.to_owned(), TARGET.to_owned());
    assert_eq!(
        rows,
        [
            (newer, 10, actor.clone(), Some(target), now - 60),
            (older, 11, actor, None, now - 30 * DAY),
        ],
        "each row keeps the time in the entry's ID"
    );
    backfill.finish().await;
}

#[tokio::test]
async fn audit_429_retry_after_pauses_without_losing_place() {
    let now = now();
    let first = full_page(now - 60);
    let last = id_at(now - DAY);
    let backfill = Backfill::start(vec![
        entries(&first),
        limited_for_one_second(),
        entries(from_ref(&last)),
    ])
    .await;
    let cursor = backfill.snapshot(AUDIT_LOG).await.unwrap().unwrap();
    backfill.checkpoint("audit", &cursor).await;
    assert_eq!(backfill.discord.all().len(), 1);

    let pause = async {
        // The refused request itself is the second one.
        while backfill.discord.all().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            backfill.discord.all().len(),
            2,
            "no request during the pause"
        );
        assert_eq!(stored(&backfill).await, first, "nothing is lost meanwhile");
        assert_eq!(backfill.cursor("audit").await.as_ref(), Some(&cursor));
    };
    let (resumed, ()) = tokio::join!(backfill.resume(AUDIT_LOG, &cursor), pause);
    assert_eq!(resumed, Ok(None));

    let requests = backfill.discord.all();
    assert_eq!(requests.len(), 3, "one page, one 429 and one retry");
    for request in &requests[1..] {
        assert_eq!(request.query("before"), Some(cursor.as_str()), "same place");
    }
    let gap = requests[2].at.duration_since(requests[1].at);
    assert!(
        gap >= Duration::from_secs(1),
        "Retry-After was cut to {gap:?}"
    );
    assert_eq!(stored(&backfill).await, [&first[..], &[last]].concat());
    backfill.finish().await;
}

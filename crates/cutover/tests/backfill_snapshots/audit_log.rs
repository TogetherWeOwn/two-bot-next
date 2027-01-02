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

    let requests = backfill.discord.reads();
    assert_eq!(requests.len(), 3);
    assert_limits(&requests, PAGE);
    for request in &requests {
        assert_eq!(request.path, format!("/api/v10/guilds/{GUILD}/audit-logs"));
        assert_eq!(request.query("after"), None);
    }
    let before: Vec<_> = requests
        .iter()
        .map(|request| request.query("before"))
        .collect();
    assert_eq!(before, [None, Some(cursor.as_str()), None]);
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
    permit
        .finish(two_bot_core::send_admission::LaneOutcome::Refused(hold))
        .await
        .unwrap();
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

/// Audit snapshots leave out members who opted out or asked for deletion. Live audit capture
/// keeps them until they expire or the member is fully erased. Both kinds expire together.
mod member_privacy {
    use super::*;
    use std::collections::HashSet;
    use two_bot_core::gateway_session::GatewaySession;
    use two_bot_core::self_roles::DISCORD_EPOCH_MS;
    use two_bot_cutover::gateway_session::{GatewayCapture, GatewaySessionStore};
    use two_bot_cutover::privacy::set_analytics_settings;
    use two_bot_cutover::retention::{
        fulfill_user_deletion, request_user_deletion, run_retention_with_cutover, RetentionMode,
        V12Cutover,
    };

    const LIVE: &str = "GUILD_AUDIT_LOG_ENTRY_CREATE";
    const OPTED_OUT: &str = "111111111111111111";
    const RETURNED: &str = "122222222222222222";
    const DELETION_PENDING: &str = "133333333333333333";
    const DELETION_COMPLETED: &str = "144444444444444444";

    /// An entry ID with its actor and target.
    type Named<'a> = (String, &'a str, &'a str);

    fn named_page(named: &[Named]) -> Reply {
        let entries: Vec<_> = named
            .iter()
            .map(|(id, actor, target)| {
                json!({"id": id, "action_type": 22, "user_id": actor, "target_id": target})
            })
            .collect();
        page(json!({"audit_log_entries": entries}))
    }

    /// One entry between two uninvolved members, then each member as actor and as target.
    fn each_as_actor_and_target<'a>(members: &[&'a str]) -> Vec<Named<'a>> {
        let mut pairs = vec![(ACTOR, TARGET)];
        for &member in members {
            pairs.extend([(member, TARGET), (ACTOR, member)]);
        }
        let newest = now() - 60;
        let named = |(age, (actor, target))| (id_at(newest - age), actor, target);
        (0..).zip(pairs).map(named).collect()
    }

    fn ids(named: &[Named]) -> Vec<String> {
        named.iter().map(|(id, ..)| id.clone()).collect()
    }

    async fn set_activity(backfill: &Backfill, enabled: bool) {
        let db = CutoverDb::from_pool(backfill.pool.clone());
        set_analytics_settings(&db, GUILD, true, enabled, true)
            .await
            .unwrap();
    }

    async fn erase(backfill: &Backfill, member: &str) {
        let request = request_user_deletion(&backfill.pool, GUILD, member)
            .await
            .unwrap();
        fulfill_user_deletion(&backfill.pool, &request)
            .await
            .unwrap();
    }

    /// Commit audit entries as the gateway does, one dispatch each.
    async fn capture_live(backfill: &Backfill, first_sequence: u64, named: &[Named<'_>]) {
        let store = GatewaySessionStore::new(backfill.pool.clone(), GUILD.to_owned(), 0);
        for (sequence, (id, actor, target)) in (first_sequence..).zip(named) {
            let session = GatewaySession {
                session_id: "fixture".to_owned(),
                sequence,
                resume_url: "wss://gateway.discord.gg".to_owned(),
                updated_at_ms: now() * 1_000,
            };
            let sent_at_ms = (id.parse::<u64>().unwrap() >> 22) + DISCORD_EPOCH_MS;
            let capture = GatewayCapture {
                event_type: LIVE,
                audit_log_entry_id: Some(id.clone()),
                action_type: Some(22),
                actor_id: Some((*actor).to_owned()),
                target_id: Some((*target).to_owned()),
                event_time_ms: Some(sent_at_ms.try_into().unwrap()),
                ..GatewayCapture::default()
            };
            store
                .commit_dispatch_with_capture(&session, Default::default(), None, Some(capture))
                .await
                .unwrap();
        }
    }

    async fn live(backfill: &Backfill) -> Vec<String> {
        let mut ids = backfill.column(LIVE, "audit_log_entry_id").await;
        ids.reverse();
        ids
    }

    #[tokio::test]
    async fn audit_snapshot_skips_actors_and_targets_with_an_opt_out_or_deletion_record() {
        let members = [OPTED_OUT, RETURNED, DELETION_PENDING, DELETION_COMPLETED];
        let named = each_as_actor_and_target(&members);

        let unrestricted = Backfill::start(vec![named_page(&named)]).await;
        unrestricted.snapshot(AUDIT_LOG).await.unwrap();
        assert_eq!(stored(&unrestricted).await, ids(&named), "no records yet");
        unrestricted.finish().await;

        let backfill = Backfill::start(vec![named_page(&named)]).await;
        backfill.opt_out(OPTED_OUT).await;
        backfill.opt_out_and_return(RETURNED).await;
        request_user_deletion(&backfill.pool, GUILD, DELETION_PENDING)
            .await
            .unwrap();
        erase(&backfill, DELETION_COMPLETED).await;
        // Message backfill admits what a member did after their deletion completed. Audit
        // snapshots do not, so the entries here are newer than the completion.
        sqlx::query(
            "UPDATE retention_deletion_requests SET requested_at = now() - interval '2 days',
                    completed_at = now() - interval '1 day' WHERE status = 'completed'",
        )
        .execute(&backfill.pool)
        .await
        .unwrap();
        let statuses: Vec<(String, String)> = sqlx::query_as(
            "SELECT user_id, status FROM retention_deletion_requests ORDER BY user_id",
        )
        .fetch_all(&backfill.pool)
        .await
        .unwrap();
        let status = |member: &str, status: &str| (member.to_owned(), status.to_owned());
        assert_eq!(
            statuses,
            [
                status(DELETION_PENDING, "pending"),
                status(DELETION_COMPLETED, "completed"),
            ]
        );

        backfill.snapshot(AUDIT_LOG).await.unwrap();
        assert_eq!(stored(&backfill).await, ids(&named[..1]));
        backfill.finish().await;
    }

    #[tokio::test]
    async fn opting_out_after_an_audit_snapshot_deletes_rows_naming_the_actor_or_target() {
        let named = each_as_actor_and_target(&[OPTED_OUT]);
        let backfill = Backfill::start(vec![named_page(&named), named_page(&named)]).await;
        backfill.snapshot(AUDIT_LOG).await.unwrap();
        assert_eq!(stored(&backfill).await, ids(&named));

        backfill.opt_out(OPTED_OUT).await;
        assert_eq!(stored(&backfill).await, ids(&named[..1]));
        backfill.snapshot(AUDIT_LOG).await.unwrap();
        assert_eq!(stored(&backfill).await, ids(&named[..1]), "they stay out");
        backfill.finish().await;
    }

    #[tokio::test]
    async fn audit_snapshot_needs_guild_activity_enabled() {
        let named = each_as_actor_and_target(&[]);
        let backfill = Backfill::start(vec![named_page(&named)]).await;
        set_activity(&backfill, false).await;
        assert!(backfill.snapshot(AUDIT_LOG).await.is_err());
        assert!(backfill.discord.all().is_empty(), "Discord is not asked");
        assert!(stored(&backfill).await.is_empty());

        set_activity(&backfill, true).await;
        backfill.snapshot(AUDIT_LOG).await.unwrap();
        assert_eq!(stored(&backfill).await, ids(&named));
        backfill.finish().await;
    }

    #[tokio::test]
    async fn live_audit_capture_ignores_opt_out_and_activity_but_not_full_erasure() {
        let named = each_as_actor_and_target(&[OPTED_OUT, DELETION_COMPLETED]);
        let backfill = Backfill::start(vec![named_page(&named)]).await;
        backfill.snapshot(AUDIT_LOG).await.unwrap();
        capture_live(&backfill, 1, &named[..3]).await;
        backfill.opt_out(OPTED_OUT).await;
        assert_eq!(
            live(&backfill).await,
            ids(&named[..3]),
            "opt-out keeps them"
        );

        set_activity(&backfill, false).await;
        let newest = now() - 10;
        let later = [
            (id_at(newest), OPTED_OUT, TARGET),
            (id_at(newest - 1), ACTOR, OPTED_OUT),
        ];
        capture_live(&backfill, 4, &later).await;
        capture_live(&backfill, 6, &named[3..]).await;
        let everything = [ids(&later), ids(&named)].concat();
        assert_eq!(live(&backfill).await, everything);

        erase(&backfill, OPTED_OUT).await;
        let others = [ids(&named[..1]), ids(&named[3..])].concat();
        assert_eq!(live(&backfill).await, others);
        assert_eq!(stored(&backfill).await, others);
        erase(&backfill, DELETION_COMPLETED).await;
        assert_eq!(live(&backfill).await, ids(&named[..1]));
        assert_eq!(stored(&backfill).await, ids(&named[..1]));

        capture_live(&backfill, 8, &later).await;
        let recaptured = [ids(&later), ids(&named[..1])].concat();
        assert_eq!(live(&backfill).await, recaptured, "erasure is not a block");
        backfill.finish().await;
    }

    /// Store each entry as live and as a snapshot, run retention once, and check that only the
    /// last entry goes, in both kinds. Ages are in days: fresh, just inside the window, just past it.
    async fn assert_both_kinds_expire_together(cutover: V12Cutover, ages: [i64; 3]) {
        let now = now();
        let named = ages.map(|age| (id_at(now - age * DAY), ACTOR, TARGET));
        let pages = named.iter().map(|entry| named_page(from_ref(entry)));
        let backfill = Backfill::start(pages.collect()).await;
        capture_live(&backfill, 1, &named).await;
        for age in ages {
            // A snapshot refuses old entries, so take each one when its entry was new.
            backfill.set_clock(now - age * DAY + 60).await;
            backfill.snapshot(AUDIT_LOG).await.unwrap();
        }
        assert_eq!(live(&backfill).await, ids(&named), "live before");
        assert_eq!(stored(&backfill).await, ids(&named), "snapshots before");

        let pool = backfill.db.pool();
        run_retention_with_cutover(pool, RetentionMode::Execute, cutover, |_| HashSet::new())
            .await
            .unwrap();
        assert_eq!(live(&backfill).await, ids(&named[..2]), "live after");
        assert_eq!(stored(&backfill).await, ids(&named[..2]), "snapshots after");
        backfill.finish().await;
    }

    #[tokio::test]
    async fn live_and_snapshot_audit_entries_expire_together_after_45_days_before_v12() {
        assert_both_kinds_expire_together(V12Cutover::default(), [1, 44, 46]).await;
    }

    #[tokio::test]
    async fn live_and_snapshot_audit_entries_expire_together_after_two_years_under_v12() {
        let cutover = V12Cutover::from_setting(Some("2020-01-01T00:00:00Z"));
        assert_both_kinds_expire_together(cutover, [1, 729, 732]).await;
    }
}

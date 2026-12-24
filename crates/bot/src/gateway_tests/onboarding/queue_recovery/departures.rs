//! Members leave while the bot is stopped, and in the same pause an operator erases
//! somebody else or brings a backup back. Discord still has those leaves. The next
//! start must process them as after any other restart, and must not take anything
//! else from before the erasure or the restore for new.

use two_bot_core::funnel::now_millis_for_test;
use two_bot_core::inactivity_store::run_sweep;

use super::lost_session::{run, start_after, wait_too_long};
use super::restart::{joins, leaves, next_start_sends_nothing_more, saved};
use super::round_trips::{Backup, Kind};
use super::*;

/// An operator erases this member. [`MEMBER`] is the one who leaves.
pub(super) const ERASED: u64 = MEMBER + 1;
/// They stay all the time.
pub(super) const STAYS: u64 = MEMBER + 2;
/// The bot has never seen them before.
pub(super) const NEWCOMER: u64 = MEMBER + 3;
const OTHER_SERVER: &str = "200000000000000099";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Pause {
    /// The bot only restarts.
    Restart,
    Erasure,
    /// The record goes into the same database, or into a fresh one.
    BroughtBack(Kind, Place),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Place {
    Same,
    Fresh,
}

pub(super) const ERASURE_AND_BACKUPS: [Pause; 5] = [
    Pause::Erasure,
    Pause::BroughtBack(Kind::Archive, Place::Same),
    Pause::BroughtBack(Kind::Archive, Place::Fresh),
    Pause::BroughtBack(Kind::RollbackExport, Place::Same),
    Pause::BroughtBack(Kind::RollbackExport, Place::Fresh),
];

impl Pause {
    pub(super) async fn happens(self, before: &Bench, after: &Bench) {
        match self {
            Self::Restart => {}
            Self::Erasure => before.erase(ERASED).await,
            Self::BroughtBack(kind, place) => {
                let backup = Backup::take(kind, before).await;
                if place == Place::Fresh {
                    sqlx::query("DELETE FROM gateway_sessions")
                        .execute(after.db.pool())
                        .await
                        .unwrap();
                    let here = before.world().here.clone();
                    after.world().here = here;
                }
                backup.bring_back(after).await;
                if self != Self::BroughtBack(Kind::RollbackExport, Place::Same) {
                    // No backup holds these. The operator puts them back by hand.
                    use_music(after).await;
                }
            }
        }
    }

    /// After any other change to the record, nothing says that the bot saw every
    /// member event since a join.
    fn keeps_proofs(self) -> bool {
        self == Self::Restart
    }
}

/// The servers before and after the pause. They differ only if the record goes into
/// a fresh database.
pub(super) struct Benches {
    pub(super) bench: Bench,
    lost: Option<Bench>,
}

impl Benches {
    pub(super) async fn new(pause: Pause) -> Self {
        let fresh = matches!(pause, Pause::BroughtBack(_, Place::Fresh));
        Self {
            bench: Bench::new().await,
            lost: if fresh {
                Some(Bench::new().await)
            } else {
                None
            },
        }
    }

    pub(super) fn before(&self) -> &Bench {
        self.lost.as_ref().unwrap_or(&self.bench)
    }

    pub(super) async fn finish(self, result: std::thread::Result<()>) {
        if let Some(lost) = self.lost {
            lost.finish(Ok(())).await;
        }
        self.bench.finish(result).await;
    }
}

/// [`MEMBER`] and [`STAYS`] get everything that leaving takes away, for this server
/// and another one.
async fn use_music(bench: &Bench) {
    for member in [MEMBER, STAYS] {
        uses_music(bench, member).await;
    }
}

async fn uses_music(bench: &Bench, member: u64) {
    for guild in [server().to_string(), OTHER_SERVER.to_owned()] {
        for statement in [
            "INSERT INTO music_favorites (guild_id, member_user_id, recording_mbid)
             VALUES ($1, $2, '00000000-0000-4000-8000-000000000001')",
            "INSERT INTO music_member_settings (guild_id, member_user_id) VALUES ($1, $2)",
            "INSERT INTO music_play_history
                 (guild_id, recording_mbid, requester_user_id, played_at, source)
             VALUES ($1, '00000000-0000-4000-8000-000000000001', $2, clock_timestamp(), 'queue')",
            "WITH list AS (
                 INSERT INTO music_playlists (guild_id, owner_user_id, name)
                 VALUES ($1, $2, 'mock') RETURNING id)
             INSERT INTO music_playlist_items (playlist_id, position, recording_mbid)
             SELECT id, 1, '00000000-0000-4000-8000-000000000001' FROM list",
        ] {
            sqlx::query(statement)
                .bind(&guild)
                .bind(member.to_string())
                .execute(bench.db.pool())
                .await
                .unwrap();
        }
    }
}

/// What the bot has on record about a member of this server.
pub(super) async fn on_record(bench: &Bench, member: u64) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'here', (SELECT left_at IS NULL FROM members
                 WHERE guild_id = $1 AND member_id = $2),
             'leaves', (SELECT count(*) FROM events
                 WHERE guild_id = $1 AND member_id = $2 AND event_type = 'member_leave'),
             'welcome receipts', (SELECT count(*) FROM events
                 WHERE guild_id = $1 AND member_id = $2 AND event_type = 'onboarding_prompted'),
             'favorites', (SELECT count(*) FROM music_favorites
                 WHERE guild_id = $1 AND member_user_id = $2),
             'music settings', (SELECT count(*) FROM music_member_settings
                 WHERE guild_id = $1 AND member_user_id = $2),
             'plays', (SELECT count(*) FROM music_play_history
                 WHERE guild_id = $1 AND requester_user_id = $2),
             'playlist items', (SELECT count(*) FROM music_playlists
                 LEFT JOIN music_playlist_items ON playlist_id = id
                 WHERE guild_id = $1 AND owner_user_id = $2),
             'music fences', (SELECT count(*) FROM music_member_erasure_fences
                 WHERE guild_id = $1
                   AND member_key = sha256(convert_to($1 || ':' || $2, 'UTF8'))))",
    )
    .bind(server().to_string())
    .bind(member.to_string())
    .fetch_one(bench.db.pool())
    .await
    .unwrap()
}

/// With music on, a leave also stops music commands that are still under way.
fn music_is_on() -> bool {
    let switches = ["TWO_MUSIC_ENABLED", "TWO_MUSIC"];
    switches.map(std::env::var).contains(&Ok("1".into()))
}

fn gone() -> Value {
    json!({"here": false, "leaves": 1, "welcome receipts": 0, "favorites": 0,
        "music settings": 0, "plays": 0, "playlist items": 0,
        "music fences": i32::from(music_is_on())})
}

fn still_here() -> Value {
    json!({"here": true, "leaves": 0, "welcome receipts": 1, "favorites": 1,
        "music settings": 1, "plays": 1, "playlist items": 1, "music fences": 0})
}

/// Members whom the inactivity sweep flags in a year from now.
async fn flagged_as_inactive(bench: &Bench) -> Vec<u64> {
    let year = 366 * 24 * 60 * 60 * 1000;
    let in_a_year = joined_at_wire(now_millis_for_test() + year);
    let outcome = run_sweep(bench.db.pool(), &in_a_year, 30).await.unwrap();
    let flagged = outcome.flagged.iter();
    flagged.map(|one| one.member_id.parse().unwrap()).collect()
}

/// Everything that names the member, except the other server's rows.
pub(super) async fn mentions(bench: &Bench, member: u64) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM members WHERE member_id = $1)
              + (SELECT count(*) FROM events WHERE member_id = $1)
              + (SELECT count(*) FROM event_store
                 WHERE $1 IN (user_id, actor_id, target_id, inviter_id))
              + (SELECT count(*) FROM gateway_onboarding_jobs WHERE strpos(payload, $1) > 0)",
    )
    .bind(member.to_string())
    .fetch_one(bench.db.pool())
    .await
    .unwrap()
}

pub(super) async fn join_and_wait(bench: &Bench, ws: &GatewayFixture, member: u64) {
    let joined_at = now_millis_for_test() + 1;
    bench.world().here.insert(member, joined_at);
    let seq = bench.sequence().await + 1;
    ws.send(join(seq, member, joined_at)).await;
    assert_eq!(bench.settled_now(seq).await, ("completed".into(), 1));
}

/// For a new session, whose sequences an earlier one used too.
async fn caught_up(bench: &Bench, seq: u64) {
    saved(bench, seq).await;
    while bench.open_jobs().await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn sent(bench: &Bench) -> (usize, usize) {
    (bench.welcomed().len(), bench.goodbyes())
}

/// Three members join, use music and get their welcomes. Then the bot stops.
pub(super) async fn members_before_the_pause(bench: &Bench) {
    let (ws, runner) = bench.start().await;
    joins(bench, &ws).await;
    for member in [ERASED, STAYS] {
        join_and_wait(bench, &ws, member).await;
    }
    runner.stop().await;
    use_music(bench).await;
    assert_eq!(bench.welcomed(), [MEMBER, ERASED, STAYS]);
}

/// The member leaves in the pause, and joins, leaves and joins again after it.
async fn leave_in_the_pause(pause: Pause) {
    eprintln!("{pause:?}");
    let benches = Benches::new(pause).await;
    let bench = &benches.bench;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(benches.before()).await;
        let first = benches.before().sequence().await + 1;
        pause.happens(benches.before(), bench).await;
        bench.world().here.remove(&MEMBER);
        let mut missed = vec![left(first, MEMBER)];
        if pause == Pause::Erasure {
            // Discord may also hold a rejoin from before the erasure.
            missed.push(left(first + 1, ERASED));
            missed.push(join(first + 2, ERASED, now_millis_for_test()));
        }
        let before = sent(bench);

        let (ws, runner) = start_after(bench, &missed).await;
        assert_eq!(on_record(bench, MEMBER).await, gone(), "{pause:?}");
        assert_eq!(on_record(bench, STAYS).await, still_here());
        let goodbye = usize::from(pause.keeps_proofs());
        assert_eq!(sent(bench), (before.0, before.1 + goodbye), "{pause:?}");
        if pause == Pause::Erasure {
            assert_eq!(mentions(bench, ERASED).await, 0, "they are back on record");
        }
        let elsewhere: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM music_favorites WHERE guild_id = $1)
                  + (SELECT count(*) FROM music_member_settings WHERE guild_id = $1)",
        )
        .bind(OTHER_SERVER)
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert_eq!(elsewhere, 4, "the other server keeps everything");

        joins(bench, &ws).await;
        let record = on_record(bench, MEMBER).await;
        assert_eq!(
            (&record["here"], &record["welcome receipts"]),
            (&json!(true), &json!(1))
        );
        let welcomed = before.0 + 1;
        assert_eq!(
            sent(bench).0,
            welcomed,
            "{pause:?}: a new stay is a normal one"
        );
        assert_eq!(leaves(bench, &ws).await, before.1 + goodbye + 1);
        joins(bench, &ws).await;
        assert_eq!(leaves(bench, &ws).await, before.1 + goodbye + 2);
        let flagged = flagged_as_inactive(bench).await;
        assert!(
            !flagged.contains(&MEMBER) && flagged.contains(&STAYS),
            "{flagged:?}"
        );
        runner.stop().await;
        next_start_sends_nothing_more(bench).await;
        assert_eq!(sent(bench).0, welcomed + 1);
    })
    .await;
    benches.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_leave_in_a_restart_is_processed() {
    leave_in_the_pause(Pause::Restart).await;
}

#[tokio::test]
async fn onboarding_queue_leave_while_an_operator_erases_someone_else_is_processed() {
    leave_in_the_pause(Pause::Erasure).await;
}

#[tokio::test]
async fn onboarding_queue_leave_before_an_archive_is_restored_is_processed() {
    for place in [Place::Same, Place::Fresh] {
        leave_in_the_pause(Pause::BroughtBack(Kind::Archive, place)).await;
    }
}

#[tokio::test]
async fn onboarding_queue_leave_before_a_rollback_import_is_processed() {
    for place in [Place::Same, Place::Fresh] {
        leave_in_the_pause(Pause::BroughtBack(Kind::RollbackExport, place)).await;
    }
}

/// The member leaves and comes back in the pause. They are here again, and nothing
/// but the leave itself says that their new stay is new.
async fn rejoin_in_the_pause(pause: Pause) {
    eprintln!("{pause:?}");
    let benches = Benches::new(pause).await;
    let bench = &benches.bench;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(benches.before()).await;
        let first = benches.before().sequence().await + 1;
        pause.happens(benches.before(), bench).await;
        let since = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, since);
        let before = sent(bench);
        let missed = [left(first, MEMBER), join(first + 1, MEMBER, since)];
        let (ws, runner) = start_after(bench, &missed).await;

        let here: (bool, i64) = sqlx::query_as(
            "SELECT left_at IS NULL, (extract(epoch FROM joined_at) * 1000)::bigint
             FROM members WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(server().to_string())
        .bind(MEMBER.to_string())
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert_eq!(here, (true, since), "{pause:?}: they are here again");
        let new = usize::from(pause == Pause::Restart);
        assert_eq!(sent(bench), (before.0 + new, before.1), "{pause:?}");

        assert_eq!(leaves(bench, &ws).await, before.1 + new, "{pause:?}");
        joins(bench, &ws).await;
        assert_eq!(leaves(bench, &ws).await, before.1 + new + 1);
        assert_eq!(sent(bench).0, before.0 + new + 1, "one welcome");
        runner.stop().await;
        next_start_sends_nothing_more(bench).await;
    })
    .await;
    benches.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_rejoin_in_the_pause_keeps_the_member_here() {
    rejoin_in_the_pause(Pause::Restart).await;
    for pause in ERASURE_AND_BACKUPS {
        rejoin_in_the_pause(pause).await;
    }
}

/// Somebody joins in the pause whom the record does not name. That is also what the
/// join of the erased member looks like. So the bot leaves them alone until it sees
/// them join again. They can use the picker, as after any missed join.
#[tokio::test]
async fn onboarding_queue_newcomer_in_the_pause_is_left_alone() {
    for pause in ERASURE_AND_BACKUPS {
        eprintln!("{pause:?}");
        let benches = Benches::new(pause).await;
        let bench = &benches.bench;
        let result = bounded_by(Duration::from_secs(60), async {
            members_before_the_pause(benches.before()).await;
            let first = benches.before().sequence().await + 1;
            pause.happens(benches.before(), bench).await;
            let since = now_millis_for_test() + 1;
            bench.world().here.insert(NEWCOMER, since);
            let before = sent(bench);
            let missed = [
                left(first, MEMBER),
                join(first + 1, NEWCOMER, since),
                message(first + 2, NEWCOMER),
                message(first + 3, STAYS),
            ];
            let (ws, runner) = start_after(bench, &missed).await;
            assert_eq!(mentions(bench, NEWCOMER).await, 0, "{pause:?}");
            assert_eq!(sent(bench).0, before.0, "{pause:?}");
            assert_eq!(bench.recorded("first_message").await, [STAYS]);
            assert_eq!(on_record(bench, MEMBER).await, gone(), "{pause:?}");

            let goodbyes = sent(bench).1;
            for due in 0..2 {
                bench.world().here.remove(&NEWCOMER);
                let seq = bench.sequence().await + 1;
                ws.send(left(seq, NEWCOMER)).await;
                assert_eq!(bench.settled_now(seq).await, ("completed".into(), 1));
                assert_eq!(sent(bench), (before.0 + due, goodbyes + due), "{pause:?}");
                join_and_wait(bench, &ws, NEWCOMER).await;
                assert_eq!(sent(bench).0, before.0 + due + 1, "{pause:?}");
            }
            runner.stop().await;
        })
        .await;
        benches.finish(result).await;
    }
}

pub(super) fn message(seq: u64, member: u64) -> Value {
    let id = seq + 500_000_000_000_000_000;
    json!({"op":0,"s":seq,"t":"MESSAGE_CREATE","d":{
        "id":id.to_string(),"channel_id":"12","guild_id":server().to_string(),"type":0,
        "author":{"id":member.to_string(),"username":"mock-member","discriminator":"0","bot":false},
        "member":{"roles":[],"deaf":false,"mute":false,"flags":0,"joined_at":joined_at_wire(JOINED_AT)},
        "timestamp":joined_at_wire(now_millis_for_test()),"edited_timestamp":null,
        "content":"hello","tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],
        "attachments":[],"embeds":[],"pinned":false,"flags":0
    }})
}

/// The member leaves another server of the same bot. An erasure for that server does
/// not touch this one either.
#[tokio::test]
async fn onboarding_queue_another_server_changes_nothing_here() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(&bench).await;
        let first = bench.sequence().await + 1;
        let execute = ErasureMode::Execute {
            actor: "queue-recovery-test",
        };
        erase_member(bench.db.pool(), OTHER_SERVER, &ERASED.to_string(), execute)
            .await
            .unwrap();
        let before = sent(&bench);
        let since = now_millis_for_test() + 1;
        bench.world().here.insert(NEWCOMER, since);
        let mut elsewhere = left(first, MEMBER);
        elsewhere["d"]["guild_id"] = OTHER_SERVER.into();
        let missed = [elsewhere, join(first + 1, NEWCOMER, since)];
        let (ws, runner) = start_after(&bench, &missed).await;
        assert_eq!(on_record(&bench, MEMBER).await, still_here());
        assert_eq!(sent(&bench), (before.0 + 1, before.1), "a normal restart");
        assert_eq!(leaves(&bench, &ws).await, before.1 + 1);
        assert_eq!(on_record(&bench, MEMBER).await, gone());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member opted out and leaves in the pause. Their music goes, and nothing says
/// that they were here or left.
#[tokio::test]
async fn onboarding_queue_opted_out_member_who_leaves_in_the_pause_is_not_recorded() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(&bench).await;
        let db = CutoverDb::from_pool(bench.db.pool().clone());
        let (guild, member) = (server().to_string(), MEMBER.to_string());
        opt_out_member(&db, &guild, &member, "queue-recovery-test")
            .await
            .unwrap();
        assert_eq!(on_record(&bench, MEMBER).await["music settings"], 1);
        let first = bench.sequence().await + 1;
        bench.erase(ERASED).await;
        bench.world().here.remove(&MEMBER);
        let before = sent(&bench);
        let (ws, runner) = start_after(&bench, &[left(first, MEMBER)]).await;
        assert_eq!(on_record(&bench, MEMBER).await["music settings"], 0);
        assert_eq!(mentions(&bench, MEMBER).await, 0);
        joins(&bench, &ws).await;
        leaves(&bench, &ws).await;
        assert_eq!(sent(&bench), before, "nothing about them");
        assert_eq!(mentions(&bench, MEMBER).await, 0);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The first start after the erasure ends before Discord has replayed everything.
/// What the next one still gets is from before the erasure too.
#[tokio::test]
async fn onboarding_queue_catch_up_that_is_cut_short_goes_on_at_the_next_start() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(&bench).await;
        let first = bench.sequence().await + 1;
        bench.erase(ERASED).await;
        bench.world().here.remove(&MEMBER);
        let before = sent(&bench);
        let (ws, runner) = bench.start().await;
        ws.send(left(first, MEMBER)).await;
        assert_eq!(bench.settled(first).await, ("completed".into(), 1));
        runner.stop().await;
        drop(ws);

        let late = join(first + 1, ERASED, now_millis_for_test());
        let (ws, runner) = start_after(&bench, &[late]).await;
        assert_eq!(mentions(&bench, ERASED).await, 0);
        assert_eq!(sent(&bench), before, "no proof of the stay");
        join_and_wait(&bench, &ws, ERASED).await;
        assert_eq!(
            sent(&bench).0,
            before.0 + 1,
            "a join after the catch-up counts"
        );
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The operator erases a second member while the bot still catches up. The bot
/// stops, because it may already have events about them, and starts over.
#[tokio::test]
async fn onboarding_queue_erasure_during_the_catch_up_begins_it_again() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(&bench).await;
        let first = bench.sequence().await + 1;
        bench.erase(ERASED).await;
        bench.world().here.remove(&MEMBER);
        let before = sent(&bench);
        let (ws, runner) = bench.start().await;
        ws.send(message(first, ERASED)).await;
        saved(&bench, first).await;
        bench.erase(STAYS).await;
        let missed = [message(first + 1, STAYS), left(first + 2, MEMBER)];
        for event in &missed {
            ws.send(event.clone()).await;
        }
        failure(runner).await;
        assert_eq!(bench.sequence().await, first, "nothing refused is saved");
        drop(ws);

        let (_ws, runner) = start_after(&bench, &missed).await;
        for member in [ERASED, STAYS] {
            assert_eq!(mentions(&bench, member).await, 0);
        }
        assert_eq!(on_record(&bench, MEMBER).await, gone());
        assert_eq!(sent(&bench), before, "no proof of the stay");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Discord numbers its `RESUMED` too. A resume from an older position can bring back
/// the one of an earlier start, and after it more from before the erasure.
#[tokio::test]
async fn onboarding_queue_resumed_from_an_earlier_start_does_not_end_the_catch_up() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(&bench).await;
        let first = bench.sequence().await + 1;
        bench.erase(ERASED).await;
        bench.world().here.remove(&MEMBER);
        let before = sent(&bench);
        let (mut ws, mut next) = (gateway(true).await, gateway(true).await);
        let runner = run(&bench, &ws.mock.url, &next.mock.url).await;
        assert_eq!(ws.mock.authentication().await["op"], 6);
        ws.send(left(first, MEMBER)).await;
        ws.send(resumed(first + 1)).await;
        let late = join(first + 2, ERASED, now_millis_for_test());
        // The bot may close this connection first.
        let (sent_it, _receipt) = tokio::sync::oneshot::channel();
        let _ = ws.dispatch.send((late, sent_it)).await;
        tokio::select! {
            auth = next.mock.authentication() => assert_eq!(auth["op"], 2),
            () = saved(&bench, first + 2) => {}
        }
        while bench.open_jobs().await > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(mentions(&bench, ERASED).await, 0, "they are back on record");
        assert_eq!(on_record(&bench, MEMBER).await, gone());
        assert_eq!(sent(&bench), before, "no proof of the stay");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The guide says to repeat an erasure after a restore. The archive then brings
/// back the member and their session, and Discord their late events.
#[tokio::test]
async fn onboarding_queue_erasure_repeated_after_a_restore_holds() {
    for place in [Place::Same, Place::Fresh] {
        let pause = Pause::BroughtBack(Kind::Archive, place);
        let benches = Benches::new(pause).await;
        let bench = &benches.bench;
        let result = bounded_by(Duration::from_secs(60), async {
            members_before_the_pause(benches.before()).await;
            let first = benches.before().sequence().await + 1;
            pause.happens(benches.before(), bench).await;
            assert!(mentions(bench, ERASED).await > 0, "the archive has them");
            bench.erase(ERASED).await;
            bench.world().here.remove(&MEMBER);
            let before = sent(bench);
            let missed = [
                left(first, MEMBER),
                left(first + 1, ERASED),
                join(first + 2, ERASED, now_millis_for_test()),
                message(first + 3, ERASED),
            ];
            let (_ws, runner) = start_after(bench, &missed).await;
            assert_eq!(mentions(bench, ERASED).await, 0, "{place:?}");
            assert_eq!(on_record(bench, MEMBER).await, gone(), "{place:?}");
            assert_eq!(sent(bench), before, "{place:?}");
            runner.stop().await;
        })
        .await;
        benches.finish(result).await;
    }
}

/// The archive is older than the last events that the bot stored, and it goes into
/// the same database. The queue is not part of it, so the jobs of those events are
/// still there when Discord sends them again.
#[tokio::test]
async fn onboarding_queue_restore_in_place_takes_known_events_again() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(&bench).await;
        let backup = Backup::take(Kind::Archive, &bench).await;
        let first = bench.sequence().await + 1;
        let since = now_millis_for_test() + 1;
        let (ws, runner) = bench.start().await;
        bench.world().here.remove(&MEMBER);
        ws.send(left(first, MEMBER)).await;
        bench.world().here.insert(STAYS, since);
        ws.send(left(first + 1, STAYS)).await;
        ws.send(join(first + 2, STAYS, since)).await;
        for seq in first..first + 3 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        runner.stop().await;
        let before = sent(&bench);
        backup.bring_back(&bench).await;
        assert_eq!(bench.sequence().await, first - 1);

        let missed = [
            left(first, MEMBER),
            left(first + 1, STAYS),
            join(first + 2, STAYS, since),
        ];
        let (ws, runner) = start_after(&bench, &missed).await;
        // The archive also brought the receipt back. The goodbye that took it is done.
        let mut record = on_record(&bench, MEMBER).await;
        assert_eq!(record["welcome receipts"], 1);
        record["welcome receipts"] = 0.into();
        assert_eq!(record, gone());
        assert_eq!(on_record(&bench, STAYS).await["here"], true);
        assert_eq!(sent(&bench), before, "none of it is new");
        joins(&bench, &ws).await;
        assert_eq!(sent(&bench).0, before.0 + 1);
        assert_eq!(leaves(&bench, &ws).await, before.1 + 1);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The session is lost, and the leave with it. The bot then sees the member join
/// again. The receipt of the earlier stay must not keep back the welcome, and one
/// stay still gets one welcome, also if Discord repeats the join with a time that is
/// a little later.
#[tokio::test]
async fn onboarding_queue_receipt_counts_only_for_its_own_stay() {
    for cut in [false, true] {
        let bench = Bench::new().await;
        let result = bounded_by(Duration::from_secs(60), async {
            members_before_the_pause(&bench).await;
            wait_too_long(&bench).await;
            bench.world().here.remove(&MEMBER);
            let (ws, runner) = start_after(&bench, &[]).await;
            let before = sent(&bench).0;

            let since = now_millis_for_test() + 2000;
            bench.world().here.insert(MEMBER, since);
            let first = bench.sequence().await + 1;
            let (ws, runner) = if cut {
                bench.world().post_delay = Duration::from_secs(30);
                ws.send(join(first, MEMBER, since)).await;
                while sent(&bench).0 == before {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                runner.stop().await;
                bench.world().post_delay = Duration::ZERO;
                start_after(&bench, &[]).await
            } else {
                ws.send(join(first, MEMBER, since)).await;
                caught_up(&bench, first).await;
                (ws, runner)
            };
            assert_eq!(sent(&bench).0, before + 1, "a new stay, cut: {cut}");
            for later in [0, 400] {
                bench.world().here.insert(MEMBER, since + later);
                let seq = bench.sequence().await + 1;
                ws.send(join(seq, MEMBER, since + later)).await;
                caught_up(&bench, seq).await;
            }
            assert_eq!(sent(&bench).0, before + 1, "one stay, cut: {cut}");
            let record = on_record(&bench, MEMBER).await;
            assert_eq!(record["welcome receipts"], 1);
            runner.stop().await;
        })
        .await;
        bench.finish(result).await;
    }
}

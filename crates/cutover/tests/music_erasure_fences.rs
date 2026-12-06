//! Music erasure-fence race proofs (PR9) on the disposable test service, via
//! real `/privacy delete`, operator erasure and `GUILD_MEMBER_REMOVE` purges.

use sqlx::PgPool;
use twilight_model::id::Id;
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::{EventType, FunnelEvent};
use two_bot_cutover::gateway_session::{GatewaySessionStore, MusicDeparture};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::music_history::{self, HistoryEntry};
use two_bot_cutover::music_member::{erase_departed_member, write, MusicWrite, WriteRefusal};
use two_bot_cutover::music_member::{playlist_tracks, playlists, write_playlist, PlaylistWrite};
use two_bot_cutover::retention::{
    fulfill_user_deletion, handle_guild_delete, request_user_deletion, run_retention, RetentionMode,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const OTHER_GUILD: &str = "1545644954272137298";
const A: &str = "123456789012345678";
const B: &str = "123456789012345679";
const SONG: &str = "5b11f4ce-a62d-471e-81fc-a69a8278c7da";
const OTHER_SONG: &str = "63ba772e-2b9c-4216-8203-ac9f28f64dd6";
const PLAYLIST: &str = "fixture-private-playlist";

fn millis(interaction: u64) -> i64 {
    i64::try_from((interaction >> 22) + 1_420_070_400_000).unwrap()
}

async fn play(pool: &PgPool, member: &str, requested: u64, played: u64) -> bool {
    music_history::record(
        pool,
        GUILD,
        &HistoryEntry {
            recording_mbid: SONG.into(),
            requester_user_id: Some(member.into()),
            played_at_us: millis(played) * 1000,
            source: "queue".into(),
        },
        Some(millis(requested)),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn play_history_keeps_newest_200_per_guild_and_clears_only_one_guild() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO music_play_history (guild_id, recording_mbid, played_at, source)
         SELECT $1, $3::uuid, now() - n * interval '1 second', 'similar'
         FROM generate_series(1, 199) n
         UNION ALL SELECT $2, $3::uuid, now() - age * interval '1 day', 'radio'
         FROM (VALUES (0), (91)) AS days(age)",
    )
    .bind(GUILD)
    .bind(OTHER_GUILD)
    .bind(SONG)
    .execute(pool)
    .await
    .unwrap();
    join(pool, A).await;
    join(pool, B).await;
    let at = interaction(pool).await;
    let (a, b) = tokio::join!(play(pool, A, at, at), play(pool, B, at, at + (1 << 22)));
    assert!(a && b);
    assert!(!play(pool, A, at, at).await);
    let rows = music_history::recent(pool, GUILD).await.unwrap();
    assert_eq!(rows.len(), 200);
    assert_eq!(rows[0].requester_user_id.as_deref(), Some(B));
    assert_eq!(rows[1].requester_user_id.as_deref(), Some(A));
    let count = |guild: &'static str| {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM music_play_history WHERE guild_id = $1")
            .bind(guild)
            .fetch_one(pool)
    };
    assert_eq!(count(GUILD).await.unwrap(), 200);
    assert_eq!(
        music_history::recent(pool, OTHER_GUILD)
            .await
            .unwrap()
            .len(),
        1
    );
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(count(OTHER_GUILD).await.unwrap(), 1);
    music_history::clear(pool, GUILD).await.unwrap();
    assert!(music_history::recent(pool, GUILD).await.unwrap().is_empty());
    assert_eq!(
        music_history::recent(pool, OTHER_GUILD).await.unwrap()[0].source,
        "radio"
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn history_schema_is_exact() {
    let Some(db) = database().await else { return };
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name || ':' || data_type || ':' || is_nullable FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = 'music_play_history' ORDER BY ordinal_position",
    ).fetch_all(db.pool()).await.unwrap();
    assert_eq!(
        columns,
        [
            "guild_id:text:NO",
            "recording_mbid:uuid:NO",
            "requester_user_id:text:YES",
            "played_at:timestamp with time zone:NO",
            "source:text:NO"
        ]
    );
    db.close().await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Removal {
    Fulfillment,
    OperatorErasure,
    MemberRemove,
}

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        eprintln!("SKIP music erasure fences: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

/// An interaction now by the database clock, past any earlier cutoff's 1 s margin.
async fn interaction(pool: &PgPool) -> u64 {
    let ms: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
         FROM (SELECT pg_sleep(1.1)) AS pause",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    (u64::try_from(ms).unwrap() - 1_420_070_400_000) << 22
}

async fn join(pool: &PgPool, member: &str) {
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, joined_at) VALUES ($1, $2, clock_timestamp())
         ON CONFLICT (guild_id, member_id) DO UPDATE SET joined_at = EXCLUDED.joined_at, left_at = NULL",
    )
    .bind(GUILD).bind(member).execute(pool).await.unwrap();
}

/// The member's music rows, then whether a fence exists for them.
async fn state(pool: &PgPool, member: &str) -> (Vec<String>, bool) {
    let rows = sqlx::query_scalar(
        "SELECT to_jsonb(f)::text FROM music_favorites f WHERE guild_id = $1 AND member_user_id = $2
         UNION ALL SELECT to_jsonb(s)::text FROM music_member_settings s
                   WHERE guild_id = $1 AND member_user_id = $2
         UNION ALL SELECT to_jsonb(p)::text FROM music_playlists p
                   WHERE guild_id = $1 AND owner_user_id = $2
         UNION ALL SELECT to_jsonb(i)::text FROM music_playlist_items i
                   JOIN music_playlists p ON p.id = i.playlist_id
                   WHERE p.guild_id = $1 AND p.owner_user_id = $2 ORDER BY 1",
    );
    let fence = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM music_member_erasure_fences WHERE guild_id = $1
                        AND member_key = sha256(convert_to($1 || ':' || $2, 'UTF8')))",
    );
    (
        rows.bind(GUILD).bind(member).fetch_all(pool).await.unwrap(),
        fence
            .bind(GUILD)
            .bind(member)
            .fetch_one(pool)
            .await
            .unwrap(),
    )
}

async fn save_playlist(pool: &PgPool, member: &str, at: u64) -> Result<bool, WriteRefusal> {
    let tracks = [SONG.into()];
    let change = PlaylistWrite::Append(PLAYLIST.into(), &tracks);
    write_playlist(pool, GUILD, member, at, change)
        .await
        .unwrap()
}

async fn write_both(pool: &PgPool, member: &str, at: u64) -> Result<(), WriteRefusal> {
    let mut verdicts = vec![];
    for change in [MusicWrite::Favorite(SONG), MusicWrite::ShowName(true)] {
        verdicts.push(write(pool, GUILD, member, at, change).await.unwrap());
    }
    assert_eq!(verdicts[0], verdicts[1]);
    verdicts[0]
}

async fn write_music(pool: &PgPool, member: &str, at: u64) -> Result<(), WriteRefusal> {
    let verdict = write_both(pool, member, at).await;
    let playlist = save_playlist(pool, member, at).await;
    assert_eq!(playlist, verdict.map(|()| true));
    verdict
}

#[tokio::test]
async fn playlist_repository_scopes_access_redacts_names_and_preserves_track_order() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    join(pool, B).await;
    let at = interaction(pool).await;
    let name = "é".repeat(100);
    let long = "é".repeat(101);
    let tracks = [SONG, OTHER_SONG, SONG].map(str::to_owned);
    let change = PlaylistWrite::Append(name.as_str().into(), &tracks);
    let mutate = async |owner, change| write_playlist(pool, GUILD, owner, at, change).await;
    let list = async |owner| playlists(pool, GUILD, owner, at).await.unwrap().unwrap();
    assert!(mutate(A, change).await.unwrap().unwrap());
    let saved = list(A).await;
    assert_eq!(saved[0].name.expose(), &name);
    assert!(!format!("{saved:#?}").contains(&name));
    assert!(list(B).await.is_empty());
    let id = saved[0].id;
    let lookup = async |guild, owner| playlist_tracks(pool, guild, owner, at, id).await.unwrap();
    assert_eq!(lookup(GUILD, A).await, Ok(Some(tracks.to_vec())));
    assert_eq!(lookup(GUILD, B).await, Ok(None));
    assert_eq!(lookup(OTHER_GUILD, A).await, Err(WriteRefusal::NotMember));
    let rename = || PlaylistWrite::Rename(id, PLAYLIST.into());
    assert!(!mutate(B, rename()).await.unwrap().unwrap());
    assert!(!mutate(B, PlaylistWrite::Delete(id)).await.unwrap().unwrap());
    for invalid in [long.as_str(), "\u{200b}", "name\t", "name\u{202e}"] {
        let change = PlaylistWrite::Append(invalid.into(), &tracks);
        assert!(matches!(
            mutate(A, change).await,
            Err(sqlx::Error::InvalidArgument(_))
        ));
    }
    assert!(mutate(A, rename()).await.unwrap().unwrap());
    assert!(save_playlist(pool, A, at).await.unwrap());
    let mut expected = tracks.to_vec();
    expected.push(SONG.into());
    assert_eq!(lookup(GUILD, A).await, Ok(Some(expected)));
    assert!(mutate(A, PlaylistWrite::Delete(id)).await.unwrap().unwrap());
    assert!(list(A).await.is_empty());
}

#[tokio::test]
async fn playlist_saves_refuse_past_the_track_and_playlist_limits_without_partial_writes() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    let at = interaction(pool).await;
    let append = async |name: &str, tracks: &[String]| {
        write_playlist(
            pool,
            GUILD,
            A,
            at,
            PlaylistWrite::Append(name.into(), tracks),
        )
        .await
    };
    let count = async || -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM music_playlists WHERE guild_id = $1),
                    (SELECT count(*) FROM music_playlist_items)",
        )
        .bind(GUILD)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let song = |n: usize| vec![SONG.to_owned(); n];
    for invalid in [0, 1001] {
        let result = append("bounds", &song(invalid)).await;
        assert!(matches!(result, Err(sqlx::Error::InvalidArgument(_))));
    }
    assert_eq!(count().await, (0, 0));
    assert!(append("full", &song(1000)).await.unwrap().unwrap());
    assert_eq!(count().await, (1, 1000));
    assert!(!append("full", &song(1)).await.unwrap().unwrap());
    assert!(append("second", &song(1)).await.unwrap().unwrap());
    assert_eq!(count().await, (2, 1001));
    sqlx::query(
        "INSERT INTO music_playlists (guild_id, owner_user_id, name)
         SELECT $1, $2, 'filler ' || n FROM generate_series(1, 98) AS n",
    )
    .bind(GUILD)
    .bind(A)
    .execute(pool)
    .await
    .unwrap();
    assert!(!append("one too many", &song(1)).await.unwrap().unwrap());
    assert_eq!(count().await, (100, 1001));
    assert!(append("second", &song(1)).await.unwrap().unwrap());
    assert_eq!(count().await, (100, 1002));
}

#[tokio::test]
async fn playlist_schema_stores_only_owner_name_and_ordered_recording_ids() {
    let Some(db) = database().await else { return };
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT string_agg(column_name || ':' || udt_name, ' ' ORDER BY ordinal_position)
         FROM information_schema.columns WHERE table_schema = 'public'
           AND table_name IN ('music_playlists', 'music_playlist_items')
         GROUP BY table_name ORDER BY table_name",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(columns, [
        "playlist_id:int8 position:int4 recording_mbid:uuid",
        "id:int8 guild_id:text owner_user_id:text name:text created_at:timestamptz updated_at:timestamptz",
    ]);
}

#[tokio::test]
async fn guild_purge_removes_music_deletion_codes_after_pending_receipts_complete() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "WITH existing_code AS (
            INSERT INTO music_member_erasure_fences (guild_id, member_key, fenced_at)
            VALUES ($1, sha256(convert_to($1 || ':' || $2, 'UTF8')), now())
         ), playlist AS (
            INSERT INTO music_playlists (guild_id, owner_user_id, name) VALUES ($1, $2, 'guild purge') RETURNING id
         ), playlist_item AS (
            INSERT INTO music_playlist_items SELECT id, 1, '5b11f4ce-a62d-471e-81fc-a69a8278c7da'::uuid FROM playlist
         )
         INSERT INTO event_store (event_type, guild_id, user_id, event_time, received_at, dedup_key)
         VALUES ('PRESENCE_UPDATE', $1, $2, now() - interval '900 days', now(), 'old-music-guild')",
    )
    .bind(GUILD)
    .bind(A)
    .execute(pool)
    .await
    .unwrap();
    // The target guild's request sorts after a full batch. Its completion will
    // create a second cutoff in the target guild in the next retention tick.
    sqlx::query(
        "INSERT INTO retention_deletion_requests (request_id, guild_id, user_id)
         SELECT 'req-a' || n, $1, $2 FROM generate_series(1, 25) AS n",
    )
    .bind(OTHER_GUILD)
    .bind(A)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO retention_deletion_requests (request_id, guild_id, user_id) VALUES ('req-z', $1, $2)")
        .bind(GUILD).bind(B).execute(pool).await.unwrap();
    assert!(handle_guild_delete(pool, GUILD, None).await.unwrap());
    for (completed, deferred, purged, expired) in [(25, 1, 0, 1), (1, 0, 4, 0)] {
        for mode in [RetentionMode::DryRun, RetentionMode::Execute] {
            let report = run_retention(pool, mode).await.unwrap();
            assert_eq!(report.deletions_completed, completed);
            assert_eq!(report.guild_purges_failed, 0);
            assert_eq!(report.guild_purges_deferred, deferred);
            assert_eq!(report.guild_rows_purged, purged);
            assert_eq!(report.presence_raw_deleted, expired);
        }
    }
    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT guild_id FROM music_member_erasure_fences")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(remaining, [OTHER_GUILD]);
    let receipt: Option<String> = sqlx::query_scalar(
        "SELECT receipt_id FROM retention_deletion_requests WHERE request_id = 'req-z' AND status = 'completed'",
    )
    .fetch_one(pool).await.unwrap();
    assert_eq!(receipt.as_deref(), Some("rcpt-req-z"));
    db.close().await.unwrap();
}

async fn remove(pool: &PgPool, removal: Removal, member: &str) {
    match removal {
        Removal::Fulfillment => {
            let id = request_user_deletion(pool, GUILD, member).await.unwrap();
            fulfill_user_deletion(pool, &id).await.unwrap();
        }
        Removal::OperatorErasure => {
            let mode = ErasureMode::Execute {
                actor: "fixture-privacy-operator",
            };
            erase_member(pool, GUILD, member, mode).await.unwrap();
        }
        Removal::MemberRemove => erase_departed_member(pool, GUILD, member).await.unwrap(),
    }
}

/// Both commit orders, post-removal and rejoin writes, then a lock race.
async fn prove(removal: Removal) {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    join(pool, B).await;
    let early = interaction(pool).await;
    write_music(pool, A, early).await.unwrap();
    write_music(pool, B, early).await.unwrap();
    assert!(play(pool, A, early, early).await);
    assert!(play(pool, B, early, early + (1 << 22)).await);
    let b_before = state(pool, B).await;
    assert_eq!((b_before.0.len(), b_before.1), (4, false));

    // A write that committed first is deleted; B stays byte-identical.
    let delayed = interaction(pool).await;
    remove(pool, removal, A).await;
    let rows = music_history::recent(pool, GUILD).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].requester_user_id.as_deref(), Some(B));
    assert_eq!(state(pool, A).await, (vec![], true), "{removal:?}");
    assert_eq!(state(pool, B).await, b_before, "{removal:?} touched B");

    // A delayed write whose interaction predates the removal is fenced.
    assert_eq!(
        write_music(pool, A, delayed).await,
        Err(WriteRefusal::Fenced)
    );
    // A later interaction before an authoritative rejoin fails, even after it.
    let before_rejoin = interaction(pool).await;
    let not_member = Err(WriteRefusal::NotMember);
    assert_eq!(write_music(pool, A, before_rejoin).await, not_member);
    join(pool, A).await;
    assert_eq!(write_music(pool, A, before_rejoin).await, not_member);
    assert!(!play(pool, A, early, interaction(pool).await).await);
    assert!(state(pool, A).await.0.is_empty());

    // Leave → rejoin → new interaction writes again.
    write_music(pool, A, interaction(pool).await).await.unwrap();
    assert_eq!(state(pool, A).await.0.len(), 4);
    assert_eq!(state(pool, B).await, b_before);

    // Hold the music locks while the removal and a pre-removal write queue on
    // them: whichever commits first, A ends with no music rows.
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE music_favorites IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let at = interaction(pool).await;
    let (purge_pool, write_pool) = (pool.clone(), pool.clone());
    let purge = tokio::spawn(async move { remove(&purge_pool, removal, A).await });
    let racer = tokio::spawn(async move { save_playlist(&write_pool, A, at).await });
    let mut queued = false;
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'music_favorites'::regclass",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        queued = waiting == 2;
        if queued {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        queued,
        "{removal:?}: removal and write must both wait on the music locks"
    );
    gate.commit().await.unwrap();
    purge.await.unwrap();
    assert!(matches!(racer.await.unwrap(), Ok(true) | Err(_)));
    assert!(state(pool, A).await.0.is_empty(), "{removal:?} race");
}

#[tokio::test]
async fn privacy_delete_fulfillment_fences_music_writes() {
    prove(Removal::Fulfillment).await;
}

#[tokio::test]
async fn operator_erasure_fences_music_writes() {
    prove(Removal::OperatorErasure).await;
}

#[tokio::test]
async fn member_remove_fences_music_writes() {
    prove(Removal::MemberRemove).await;
}

/// An accepted request refuses writes, including older interactions, until it
/// is fulfilled; then the fence refuses them.
#[tokio::test]
async fn accepted_deletion_request_refuses_writes_until_fulfilled() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    let early = interaction(pool).await;
    for at in [early - ((16 * 60_000) << 22), early + (60_000 << 22)] {
        assert_eq!(write_both(pool, A, at).await, Err(WriteRefusal::Fenced));
    }
    let id = request_user_deletion(pool, GUILD, A).await.unwrap();
    assert!(!play(pool, A, early, interaction(pool).await).await);
    for at in [early, interaction(pool).await] {
        let refused = write_both(pool, A, at).await;
        assert_eq!(refused, Err(WriteRefusal::DeletionRequested));
    }
    fulfill_user_deletion(pool, &id).await.unwrap();
    assert_eq!(write_both(pool, A, early).await, Err(WriteRefusal::Fenced));
    assert!(state(pool, A).await.0.is_empty());
}

/// A privacy-suppressed member's leave deletes their music rows but, like the
/// gateway projection, records no departure time and no fence digest; an
/// unsuppressed neighbor is untouched.
#[tokio::test]
async fn member_remove_of_suppressed_member_records_no_departure_or_fence() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    join(pool, B).await;
    let at = interaction(pool).await;
    write_both(pool, A, at).await.unwrap();
    write_both(pool, B, at).await.unwrap();
    let b_before = state(pool, B).await;
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(A)
        .execute(pool)
        .await
        .unwrap();

    erase_departed_member(pool, GUILD, A).await.unwrap();

    assert_eq!(state(pool, A).await, (vec![], false), "rows gone, no fence");
    let left_at: Option<String> = sqlx::query_scalar(
        "SELECT left_at::text FROM members WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD)
    .bind(A)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(left_at, None, "suppressed leave must not record left_at");
    assert_eq!(state(pool, B).await, b_before, "suppressed leave touched B");
}

/// Through the real opt-out flow: the member's projection row is gone, so a
/// delayed write replaying the pre-leave interaction is refused as
/// `NotMember` even though the suppressed leave wrote no fence.
#[tokio::test]
async fn opted_out_member_leave_refuses_delayed_writes() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    let at = interaction(pool).await;
    write_both(pool, A, at).await.unwrap();
    let cutover = two_bot_cutover::CutoverDb::from_pool(pool.clone());
    two_bot_cutover::privacy::opt_out_member(&cutover, GUILD, A, "fixture-music-opt-out")
        .await
        .unwrap();

    erase_departed_member(pool, GUILD, A).await.unwrap();

    assert_eq!(state(pool, A).await, (vec![], false), "rows gone, no fence");
    assert_eq!(write_both(pool, A, at).await, Err(WriteRefusal::NotMember));
    assert!(
        state(pool, A).await.0.is_empty(),
        "delayed write recreated rows"
    );
}

async fn checkpoint_leave(
    store: &GatewaySessionStore,
    member: &str,
    sequence: u64,
    fence: bool,
) -> Result<(DispatchAction, Option<i64>), sqlx::Error> {
    let guild_id = GUILD.parse().unwrap();
    let member_id = member.parse().unwrap();
    store
        .commit_dispatch_with_music_departure(
            &GatewaySession {
                session_id: "music-leave".into(),
                sequence,
                resume_url: "wss://gateway.discord.gg".into(),
                updated_at_ms: 1_800_000_000_000,
            },
            FunnelBatch {
                events: vec![FunnelEvent {
                    guild_id,
                    member_id: Some(member_id),
                    event_type: EventType::MemberLeave,
                    occurred_at: "2027-01-15T08:00:00Z".into(),
                    source: "gateway".into(),
                    metadata: None,
                    dedupe_token: None,
                }],
                ..Default::default()
            },
            None,
            None,
            &[],
            Some(MusicDeparture {
                guild: Id::new(guild_id),
                member: Id::new(member_id),
                fence,
            }),
        )
        .await
}

async fn departed(pool: &PgPool, member: &str) -> bool {
    sqlx::query_scalar(
        "SELECT left_at IS NOT NULL FROM members WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD)
    .bind(member)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn member_leave_purges_saved_music_only_with_checkpoint_commit() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
    join(pool, A).await;
    join(pool, B).await;
    let at = interaction(pool).await;
    write_music(pool, A, at).await.unwrap();
    write_music(pool, B, at).await.unwrap();
    assert!(play(pool, A, at, at).await);
    assert!(play(pool, B, at, at + (1 << 22)).await);
    let saved_a = state(pool, A).await;
    let saved_b = state(pool, B).await;
    assert_eq!((saved_a.0.len(), saved_b.0.len()), (4, 4));

    // Reject the final cursor write after the deletes and membership projection.
    sqlx::query(
        "ALTER TABLE gateway_sessions ADD CONSTRAINT fixture_hold_checkpoint CHECK (seq = 0)",
    )
    .execute(pool)
    .await
    .unwrap();
    for (member, sequence, fence, saved) in [(A, 1, false, &saved_a), (B, 2, true, &saved_b)] {
        let error = checkpoint_leave(&store, member, sequence, fence)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_database_error().and_then(|e| e.constraint()),
            Some("fixture_hold_checkpoint")
        );
        assert_eq!(&state(pool, member).await, saved);
        assert_eq!(music_history::recent(pool, GUILD).await.unwrap().len(), 2);
        assert!(!departed(pool, member).await);
        assert!(store.load().await.unwrap().is_none());
    }
    sqlx::query("ALTER TABLE gateway_sessions DROP CONSTRAINT fixture_hold_checkpoint")
        .execute(pool)
        .await
        .unwrap();

    assert_eq!(
        checkpoint_leave(&store, A, 1, false).await.unwrap().0,
        DispatchAction::Apply
    );
    assert_eq!(state(pool, A).await, (vec![], false));
    assert_eq!(
        music_history::recent(pool, GUILD).await.unwrap()[0]
            .requester_user_id
            .as_deref(),
        Some(B)
    );
    assert!(departed(pool, A).await);
    assert_eq!(state(pool, B).await, saved_b);
    assert_eq!(store.load().await.unwrap().unwrap().sequence, 1);
    assert_eq!(
        checkpoint_leave(&store, B, 2, true).await.unwrap().0,
        DispatchAction::Apply
    );
    assert_eq!(state(pool, B).await, (vec![], true));
    assert!(music_history::recent(pool, GUILD).await.unwrap().is_empty());
    assert!(departed(pool, B).await);
    assert_eq!(store.load().await.unwrap().unwrap().sequence, 2);
}

#[tokio::test]
async fn member_leave_with_music_off_skips_missing_table_and_purges_remaining_rows() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
    join(pool, A).await;
    write_music(pool, A, interaction(pool).await).await.unwrap();
    sqlx::query("DROP TABLE public.music_favorites")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        checkpoint_leave(&store, A, 1, false).await.unwrap().0,
        DispatchAction::Apply
    );
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM public.music_member_settings")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    for table in ["music_playlists", "music_playlist_items"] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }
    assert!(departed(pool, A).await);
    assert_eq!(store.load().await.unwrap().unwrap().sequence, 1);
}

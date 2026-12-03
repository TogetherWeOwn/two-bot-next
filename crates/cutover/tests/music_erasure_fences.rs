//! Music erasure-fence race proofs (PR9), only on the guarded disposable test
//! service. Each removal path runs for real: `/privacy delete` fulfillment,
//! operator erasure and the `GUILD_MEMBER_REMOVE` purge.

use std::time::Duration;

use sqlx::PgPool;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::music_member::{
    erase_departed_member, save_favorite, set_show_name, WriteRefusal,
};
use two_bot_cutover::retention::{fulfill_user_deletion, request_user_deletion};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const A: &str = "123456789012345678";
const B: &str = "123456789012345679";
const SONG: &str = "5b11f4ce-a62d-471e-81fc-a69a8278c7da";
const LATER_SONG: &str = "0f7c3b8e-6a3d-4c1e-9d55-2f0a51c0d6b1";

#[derive(Clone, Copy, Debug)]
enum Removal {
    Fulfillment,
    OperatorErasure,
    MemberRemove,
}

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the music erasure-fence database suite"
        );
        eprintln!("SKIP music erasure fences: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

/// A Discord interaction created now, by the database clock, after the clock
/// has moved past any cutoff written so far.
async fn interaction(pool: &PgPool) -> u64 {
    let ms: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
         FROM (SELECT pg_sleep(0.01)) AS pause",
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
    .bind(GUILD)
    .bind(member)
    .execute(pool)
    .await
    .unwrap();
}

async fn music_rows(pool: &PgPool, member: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT to_jsonb(f)::text FROM music_favorites f WHERE guild_id = $1 AND member_user_id = $2
         UNION ALL
         SELECT to_jsonb(s)::text FROM music_member_settings s WHERE guild_id = $1 AND member_user_id = $2
         ORDER BY 1",
    )
    .bind(GUILD)
    .bind(member)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn fenced(pool: &PgPool, member: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM music_member_erasure_fences WHERE guild_id = $1
                        AND member_key = sha256(convert_to($1 || ':' || $2, 'UTF8')))",
    )
    .bind(GUILD)
    .bind(member)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn write_both(pool: &PgPool, member: &str, at: u64) -> Result<(), WriteRefusal> {
    save_favorite(pool, GUILD, member, at, SONG)
        .await
        .unwrap()?;
    set_show_name(pool, GUILD, member, at, true).await.unwrap()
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
        Removal::MemberRemove => {
            sqlx::query("UPDATE members SET left_at = clock_timestamp() WHERE guild_id = $1 AND member_id = $2")
                .bind(GUILD)
                .bind(member)
                .execute(pool)
                .await
                .unwrap();
            erase_departed_member(pool, GUILD, member).await.unwrap();
        }
    }
}

/// Both commit orders, then post-removal and rejoin writes, for one path.
async fn prove(removal: Removal) {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    join(pool, B).await;
    let early = interaction(pool).await;
    write_both(pool, A, early).await.unwrap();
    write_both(pool, B, early).await.unwrap();
    let b_before = music_rows(pool, B).await;
    assert_eq!(b_before.len(), 2);

    // A write that commits first is deleted by the removal.
    let delayed = interaction(pool).await;
    remove(pool, removal, A).await;
    assert!(music_rows(pool, A).await.is_empty(), "{removal:?}");
    assert!(fenced(pool, A).await, "{removal:?} must fence");
    assert_eq!(music_rows(pool, B).await, b_before, "{removal:?} touched B");
    assert!(!fenced(pool, B).await);

    // A delayed write whose interaction predates the removal is fenced.
    assert_eq!(
        write_both(pool, A, delayed).await,
        Err(WriteRefusal::Fenced)
    );
    // A newer interaction before an authoritative rejoin fails membership.
    let before_rejoin = interaction(pool).await;
    assert_eq!(
        write_both(pool, A, before_rejoin).await,
        Err(WriteRefusal::NotMember)
    );
    assert!(music_rows(pool, A).await.is_empty());

    // Leave → rejoin → only an interaction after the rejoin writes again.
    join(pool, A).await;
    assert_eq!(
        write_both(pool, A, before_rejoin).await,
        Err(WriteRefusal::NotMember)
    );
    write_both(pool, A, interaction(pool).await).await.unwrap();
    assert_eq!(music_rows(pool, A).await.len(), 2);
    assert_eq!(music_rows(pool, B).await, b_before);
    race(pool, removal).await;
}

/// Hold the music locks while the removal and a pre-removal write queue on
/// them: whichever commits first, A ends with no music rows.
async fn race(pool: &PgPool, removal: Removal) {
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE music_favorites, music_member_erasure_fences, music_member_settings IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let at = interaction(pool).await;
    let (purge_pool, write_pool) = (pool.clone(), pool.clone());
    let purge = tokio::spawn(async move { remove(&purge_pool, removal, A).await });
    let write = tokio::spawn(async move {
        save_favorite(&write_pool, GUILD, A, at, LATER_SONG)
            .await
            .unwrap()
    });
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'music_favorites'::regclass",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    gate.commit().await.unwrap();
    purge.await.unwrap();
    assert!(matches!(
        write.await.unwrap(),
        Ok(()) | Err(WriteRefusal::Fenced | WriteRefusal::DeletionRequested)
    ));
    assert!(music_rows(pool, A).await.is_empty(), "{removal:?} race");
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

/// A request accepted before fulfillment refuses writes, including ones whose
/// interaction predates it; after fulfillment the fence refuses them.
#[tokio::test]
async fn accepted_deletion_request_refuses_writes_until_fulfilled() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    let early = interaction(pool).await;
    let id = request_user_deletion(pool, GUILD, A).await.unwrap();
    for at in [early, interaction(pool).await] {
        assert_eq!(
            write_both(pool, A, at).await,
            Err(WriteRefusal::DeletionRequested)
        );
    }
    fulfill_user_deletion(pool, &id).await.unwrap();
    assert_eq!(write_both(pool, A, early).await, Err(WriteRefusal::Fenced));
    assert!(music_rows(pool, A).await.is_empty());
}

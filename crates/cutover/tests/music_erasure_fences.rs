//! Music erasure-fence race proofs (PR9) on the guarded disposable test
//! service, through real `/privacy delete` fulfillment, operator erasure and
//! the `GUILD_MEMBER_REMOVE` purge.

use sqlx::PgPool;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::music_member::{erase_departed_member, write, MusicWrite, WriteRefusal};
use two_bot_cutover::retention::{fulfill_user_deletion, request_user_deletion};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const A: &str = "123456789012345678";
const B: &str = "123456789012345679";
const SONG: &str = "5b11f4ce-a62d-471e-81fc-a69a8278c7da";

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

async fn sql(pool: &PgPool, query: &str, member: &str) {
    sqlx::query(sqlx::AssertSqlSafe(query.to_owned()))
        .bind(GUILD)
        .bind(member)
        .execute(pool)
        .await
        .unwrap();
}

/// A Discord interaction created now by the database clock, after the clock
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
    let query = "INSERT INTO members (guild_id, member_id, joined_at) VALUES ($1, $2, clock_timestamp())
         ON CONFLICT (guild_id, member_id) DO UPDATE SET joined_at = EXCLUDED.joined_at, left_at = NULL";
    sql(pool, query, member).await;
}

/// The member's music rows, then whether a fence exists for them.
async fn state(pool: &PgPool, member: &str) -> (Vec<String>, bool) {
    let rows = sqlx::query_scalar(
        "SELECT to_jsonb(f)::text FROM music_favorites f WHERE guild_id = $1 AND member_user_id = $2
         UNION ALL SELECT to_jsonb(s)::text FROM music_member_settings s
                   WHERE guild_id = $1 AND member_user_id = $2 ORDER BY 1",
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

async fn write_both(pool: &PgPool, member: &str, at: u64) -> Result<(), WriteRefusal> {
    for change in [MusicWrite::Favorite(SONG), MusicWrite::ShowName(true)] {
        write(pool, GUILD, member, at, change).await.unwrap()?;
    }
    Ok(())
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
            let leave = "UPDATE members SET left_at = clock_timestamp() WHERE guild_id = $1 AND member_id = $2";
            sql(pool, leave, member).await;
            erase_departed_member(pool, GUILD, member).await.unwrap();
        }
    }
}

/// Both commit orders, post-removal and rejoin writes, then a lock race.
async fn prove(removal: Removal) {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    join(pool, A).await;
    join(pool, B).await;
    let early = interaction(pool).await;
    write_both(pool, A, early).await.unwrap();
    write_both(pool, B, early).await.unwrap();
    let b_before = state(pool, B).await;
    assert_eq!((b_before.0.len(), b_before.1), (2, false));

    // A write that committed first is deleted; B stays byte-identical.
    let delayed = interaction(pool).await;
    remove(pool, removal, A).await;
    assert_eq!(state(pool, A).await, (vec![], true), "{removal:?}");
    assert_eq!(state(pool, B).await, b_before, "{removal:?} touched B");

    // A delayed write whose interaction predates the removal is fenced.
    assert_eq!(
        write_both(pool, A, delayed).await,
        Err(WriteRefusal::Fenced)
    );
    // A later interaction before an authoritative rejoin fails, even after it.
    let before_rejoin = interaction(pool).await;
    let not_member = Err(WriteRefusal::NotMember);
    assert_eq!(write_both(pool, A, before_rejoin).await, not_member);
    join(pool, A).await;
    assert_eq!(write_both(pool, A, before_rejoin).await, not_member);
    assert!(state(pool, A).await.0.is_empty());

    // Leave → rejoin → new interaction writes again.
    write_both(pool, A, interaction(pool).await).await.unwrap();
    assert_eq!(state(pool, A).await.0.len(), 2);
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
    let racer = tokio::spawn(async move {
        write(&write_pool, GUILD, A, at, MusicWrite::ShowName(false))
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
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    gate.commit().await.unwrap();
    purge.await.unwrap();
    assert!(matches!(
        racer.await.unwrap(),
        Ok(()) | Err(WriteRefusal::Fenced | WriteRefusal::DeletionRequested)
    ));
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
    let id = request_user_deletion(pool, GUILD, A).await.unwrap();
    for at in [early, interaction(pool).await] {
        let refused = write_both(pool, A, at).await;
        assert_eq!(refused, Err(WriteRefusal::DeletionRequested));
    }
    fulfill_user_deletion(pool, &id).await.unwrap();
    assert_eq!(write_both(pool, A, early).await, Err(WriteRefusal::Fenced));
    assert!(state(pool, A).await.0.is_empty());
}

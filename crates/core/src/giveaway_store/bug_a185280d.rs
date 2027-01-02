use super::{self as store, EntryAdmission, NewGiveaway};
use crate::giveaway::{mint_draw_nonce, MemberStanding};
use time::{Duration, OffsetDateTime};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "100000000000000001";
const ID: &str = "1400000000000000000";
const STAFF: &str = "100000000000000002";

async fn click_after_resume(extra_pause: Duration) -> (Duration, EntryAdmission) {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable PostgreSQL required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create test database");
    let pool = db.pool();
    let start = OffsetDateTime::from_unix_timestamp(1_760_000_000).unwrap();
    let giveaway = NewGiveaway {
        guild_id: GUILD.into(),
        id: ID.into(),
        prize: "Book".into(),
        channel_id: "100000000000000003".into(),
        message_id: "pending".into(),
        created_by: STAFF.into(),
        winners_count: 1,
        ends_at: start + Duration::minutes(1),
        requirements_json: serde_json::json!({}),
        max_entries: store::MAX_GIVEAWAY_ENTRIES,
        draw_nonce: mint_draw_nonce(),
        created_at: start,
    };
    store::create_admitted(pool, &giveaway)
        .await
        .unwrap()
        .expect("created giveaway");
    assert!(
        store::attach_message(pool, GUILD, ID, "1400000000000000001")
            .await
            .unwrap()
    );
    let pause = start + Duration::seconds(10);
    assert!(store::pause_audited(pool, GUILD, ID, Some(STAFF), pause)
        .await
        .unwrap());
    let resume = start + Duration::seconds(20) + extra_pause;
    store::resume_audited(pool, GUILD, ID, Some(STAFF), resume)
        .await
        .unwrap()
        .expect("resumed giveaway");
    let reopened = store::get_giveaway(pool, GUILD, ID).await.unwrap().unwrap();
    assert_eq!(reopened.status, "open");

    // Discord timestamps the click in whole milliseconds, before processing.
    let click = start + Duration::seconds(70);
    let member = MemberStanding {
        role_ids: vec![],
        account_age_days: 365,
        guild_age_days: 30,
    };
    let admission = store::admit_entry_at(
        pool,
        GUILD,
        ID,
        "100000000000000004",
        &member,
        click,
        click + Duration::milliseconds(50),
    )
    .await
    .unwrap();
    db.close().await.expect("drop test database");
    (reopened.ends_at - click, admission)
}

#[tokio::test]
async fn control_click_one_millisecond_before_the_resumed_deadline_is_accepted() {
    assert_eq!(
        click_after_resume(Duration::milliseconds(1)).await,
        (Duration::milliseconds(1), EntryAdmission::Entered)
    );
}

/// bug a185280d: a click half a millisecond before the resumed deadline is accepted.
#[tokio::test]
async fn bug_a185280d_click_half_a_millisecond_before_the_resumed_deadline_is_accepted() {
    assert_eq!(
        click_after_resume(Duration::microseconds(500)).await,
        (Duration::microseconds(500), EntryAdmission::Entered),
        "bug a185280d"
    );
}

//! Actual recurring-drill CLI against independently allocated disposable DBs.
//! No Discord, staging/production URL, inherited credentials or host service.

use std::path::PathBuf;

use two_bot_core::backup::dump;
use two_bot_testsupport::TestDatabase;

#[tokio::test]
#[ignore = "requires explicitly authorized agent-testdb or ephemeral CI service"]
async fn restore_preserves_destination_channel_fence_and_parent() {
    let source_url =
        std::env::var("TWO_TEST_DATABASE_URL").expect("explicit approved source bootstrap");
    let target = TestDatabase::create(&source_url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("approved migrated test target");
    sqlx::raw_sql(include_str!("../src/restore_drill_schema.sql"))
        .execute(target.pool())
        .await
        .unwrap();
    let scratch = PathBuf::from(
        std::env::var_os("PAPERCLIP_RUN_SCRATCH_DIR")
            .expect("drill tests require run-owned scratch"),
    );
    let dir = scratch.join(format!(
        "channel-restore-test-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let archive = dir.join("empty.ndjson.gz");
    dump::dump(target.pool(), &archive).await.unwrap();
    let report = dump::restore(target.pool(), &archive)
        .await
        .expect("fresh restore explicitly includes the empty FK child without CASCADE");
    assert!(report.ok);
    sqlx::raw_sql(
        "INSERT INTO moderation_idempotency
           (guild_id, idempotency_key, action, request_hash, state, claimed_at)
         VALUES ('guild', 'channel-key', 'lockdown', 'synthetic-hash', 'in_flight', NOW());
         INSERT INTO moderation_channel_executions (channel_id, guild_id, idempotency_key, claim_token)
         VALUES ('channel', 'guild', 'channel-key', 'synthetic-fence');",
    ).execute(target.pool()).await.unwrap();
    let refused = dump::restore(target.pool(), &archive)
        .await
        .expect_err("destination history refuses");
    assert!(refused.to_string().contains("moderation history"));
    let fence: (String, String, String, String) = sqlx::query_as(
        "SELECT channel_id, guild_id, idempotency_key, claim_token FROM moderation_channel_executions"
    ).fetch_one(target.pool()).await.unwrap();
    assert_eq!(
        fence,
        (
            "channel".into(),
            "guild".into(),
            "channel-key".into(),
            "synthetic-fence".into()
        )
    );
    let parent: (String, String) = sqlx::query_as(
        "SELECT request_hash, state FROM moderation_idempotency WHERE guild_id = 'guild' AND idempotency_key = 'channel-key'"
    ).fetch_one(target.pool()).await.unwrap();
    assert_eq!(parent, ("synthetic-hash".into(), "in_flight".into()));
    target.close().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

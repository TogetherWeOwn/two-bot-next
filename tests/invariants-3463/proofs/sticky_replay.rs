
/// `run.sh` appends this to a copy of `sticky_uncertain_acceptance_tests.rs`, so it drives the real
/// message handler, store and HTTP client. The sticky waits 5 seconds between posts.
#[tokio::test]
async fn sticky_ends_up_below_the_last_message() {
    fixture(|db| {
        Box::pin(async move {
            let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
            let runtime = discord.runtime(db.pool().clone(), true);
            assert_eq!(activity(&runtime, 1).await, ActivityOutcome::Reposted);
            assert_eq!(activity(&runtime, 2).await, ActivityOutcome::Held);
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(
                discord.posts().len(),
                2,
                "shortest trace: [message, message within 5 s, silence]; message 2 stays below the sticky"
            );
        })
    })
    .await;
}

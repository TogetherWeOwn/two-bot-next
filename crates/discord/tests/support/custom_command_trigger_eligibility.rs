//! Protected behavior: absent dispatch facts must not become an enabled guess.
//! Known effective flags are exercised through the bot gateway acceptance tests.

use super::*;

#[tokio::test]
async fn inspect_eligibility_summary_scope_and_outage_controls_never_guess_a_result() {
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new().host("agent-testdb"));
    pool.close().await;
    let mock = discord().await;
    let runtime = runtime(pool, &mock, true);
    for guild in [None, Some(Id::new(7777))] {
        let mut input = inspect(620, "faq", Some("summary"), None);
        input.guild_id = guild;
        assert!(matches!(
            runtime.handle_interaction(&input, Some("TWO")).await,
            Ok(false)
        ));
    }
    assert!(
        mock.requests().is_empty(),
        "no foreign or DM inspection output"
    );
    let observed = observe(
        &runtime,
        &mock,
        &inspect(621, "faq", Some("summary"), None),
        Some("TWO"),
    )
    .await;
    assert!(runtime.published_commands().is_none());
    mock.shutdown().await;
    let content = private_content(&observed);
    assert!(content.contains("temporarily unavailable") && content.contains("try again"));
    assert!(!content.starts_with("Summary /"));
    assert!(!content.contains("PoolClosed") && !content.contains("agent-testdb"));
}

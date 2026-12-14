//! A member who skips the optional welcome is not mentioned again when
//! they rejoin, help stays available on request, and a member who answered
//! the welcome is still welcomed again (#1544). Synthetic member 44 in guild
//! 22 on the isolated test database; no live Discord.

use super::*;

/// Channel posts that are welcomes (landing 12 or anchor 14), not goodbyes.
fn welcome_posts(mock: &MockRest) -> Vec<RestRequest> {
    posts(mock)
        .into_iter()
        .filter(|post| !post.path.contains("/channels/13/"))
        .collect()
}

fn reopen() -> OnboardingJob {
    let interaction: Interaction = serde_json::from_value(json!({
        "attachment_size_limit": 10485760, "application_id": "111", "authorizing_integration_owners": {"0": "22"},
        "id": "333", "token": "mock-callback", "type": 2, "version": 1, "guild_id": "22",
        "member": {"permissions": "0", "roles": [], "deaf": false, "mute": false, "flags": 0,
            "user": {"id": "44", "username": "member", "discriminator": "0", "bot": false}},
        "data": {"id": "444", "name": "reopen", "type": 1},
    }))
    .unwrap();
    OnboardingJob::Interaction(Box::new(interaction))
}

/// The member's own answer to the welcome in this mode.
fn answer(mode: &str) -> OnboardingJob {
    if mode == "session" {
        component(SESSION_SELECT_ID, &["find-players"])
    } else {
        component(GAME_SELECT_ID, &["shooters"])
    }
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn skipping_the_welcome_is_not_mentioned_again_on_rejoin_and_help_stays_on_request() {
    let mut failed = Vec::new();
    for mode in ["legacy", "session", "anchor"] {
        let db = TestSchema::new().await;
        let result = std::panic::AssertUnwindSafe(async {
            let mock = discord(Arc::new(Mutex::new(DiscordState::default()))).await;
            let runtime = runtime(&db.pool, &mock, &vars(mode, false));
            let mention =
                |post: &RestRequest| String::from_utf8_lossy(&post.body).contains("<@44>");
            let mut misses = Vec::new();
            let mut row = |case: &str, observed: String, pass: bool| {
                eprintln!(
                    "skip-rejoin | {mode} | {case} | {observed} | {}",
                    if pass { "PASS" } else { "FAIL" }
                );
                if !pass {
                    misses.push(format!("{mode} {case}: {observed}"));
                }
            };

            runtime.handle(welcome(44), NOW).await.unwrap();
            let first = welcome_posts(&mock);
            let mentioned = first.first().is_some_and(mention);
            row(
                "first join",
                format!("welcome_posts={} mention={mentioned}", first.len()),
                first.len() == 1 && mentioned,
            );

            runtime.handle(goodbye_for(44), NOW + 1).await.unwrap();
            let kept = has_onboarding_prompt(&db.pool, "22", "44").await.unwrap();
            row(
                "skip, then leave",
                format!("prompt_guard_kept={kept}"),
                kept,
            );

            let before = welcome_posts(&mock);
            runtime.handle(welcome(44), NOW + 2).await.unwrap();
            let rejoin = welcome_posts(&mock)[before.len()..].to_vec();
            let mentioned = rejoin.iter().any(mention);
            row(
                "rejoin after skip",
                format!("new_welcome_posts={} mention={mentioned}", rejoin.len()),
                rejoin.is_empty() && !mentioned,
            );

            let before = mock.requests().len();
            runtime.handle(reopen(), NOW + 3).await.unwrap();
            let help = mock.requests()[before..].to_vec();
            let opened = help
                .iter()
                .rfind(|request| request.path.ends_with("/messages/@original"))
                .and_then(|request| serde_json::from_slice::<Value>(&request.body).ok())
                .is_some_and(|reply| {
                    reply["components"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty())
                });
            let posted = help
                .iter()
                .any(|request| request.method == "POST" && request.path.contains("/channels/"));
            row(
                "help on request (/reopen)",
                format!("private_picker_opened={opened} channel_posts={posted}"),
                opened && !posted,
            );

            runtime.handle(answer(mode), NOW + 4).await.unwrap();
            runtime.handle(goodbye_for(44), NOW + 5).await.unwrap();
            let before = welcome_posts(&mock).len();
            runtime.handle(welcome(44), NOW + 6).await.unwrap();
            let again = welcome_posts(&mock).len() - before;
            row(
                "answered, left, rejoined (#1544 control)",
                format!("new_welcome_posts={again}"),
                again == 1,
            );

            misses
        })
        .catch_unwind()
        .await;
        db.close().await;
        match result {
            Ok(rows) => failed.extend(rows),
            Err(error) => std::panic::resume_unwind(error),
        }
    }
    assert!(failed.is_empty(), "skip-rejoin rows failed: {failed:#?}");
}

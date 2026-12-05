#![cfg(test)]

use super::*;

const FIXTURE_ID: u64 = 765_432_109_876_543_210;

fn delivery_option(value: bool) -> Value {
    json!({"name":"check-delivery", "type":5, "value":value})
}

fn preview_job(options: Value, permissions: &str) -> OnboardingJob {
    let interaction = serde_json::from_value(json!({
        "application_id":"111", "authorizing_integration_owners":{"0":"22"},
        "id":"333", "token":"mock-callback", "type":2, "version":1, "guild_id":"22",
        "attachment_size_limit":10485760,
        "member":{
            "user":{"id":"44", "username":"staff", "discriminator":"0"},
            "permissions":permissions, "roles":[], "deaf":false, "mute":false, "flags":0
        },
        "data":{"id":"444", "name":"welcome-preview", "type":1, "options":options}
    }))
    .expect("valid preview interaction");
    OnboardingJob::Interaction(Box::new(interaction))
}

fn private_result(mock: &MockRest) -> (String, Vec<String>) {
    let requests = mock.requests();
    let (callback, rest) = requests.split_first().expect("private defer");
    assert_eq!(callback.method, "POST");
    assert!(callback.path.ends_with("/callback"));
    let defer: Value = serde_json::from_slice(&callback.body).unwrap();
    assert_eq!(defer["type"], 5);
    assert_eq!(defer["data"]["flags"], 64);
    let (response, reads) = rest.split_last().expect("private response edit");
    assert_eq!(response.method, "PATCH");
    assert!(response.path.ends_with("/messages/@original"));
    let reply: Value = serde_json::from_slice(&response.body).unwrap();
    for key in ["parse", "roles", "users"] {
        assert_eq!(reply["allowed_mentions"][key], json!([]));
    }
    let paths = reads
        .iter()
        .map(|request| {
            assert_eq!(request.method, "GET", "preview only reads Discord evidence");
            request.path.strip_prefix("/api/v10").unwrap().to_owned()
        })
        .collect();
    (reply["content"].as_str().unwrap().to_owned(), paths)
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn welcome_preview_check_matches_delivery_and_distinguishes_failures() {
    let db = TestSchema::new().await;
    let result = std::panic::AssertUnwindSafe(async {
        for (mode, dry_run, landing, checks, outcome) in [
            ("legacy", false, "17,12,16", &["17", "12"][..], Ok("12")),
            ("session", true, "17,12", &["17", "12"][..], Ok("12")),
            ("anchor", false, "12", &["14"][..], Ok("14")),
            (
                "legacy",
                false,
                "17,16",
                &["17", "16"][..],
                Err("unavailable."),
            ),
            ("legacy", false, "11,12", &["11"][..], Err("unknown.")),
            ("anchor", true, "12", &[][..], Err("unavailable. [dry run]")),
            (
                "legacy",
                false,
                "",
                &[][..],
                Err("unavailable. [missing landing channel]"),
            ),
        ] {
            let mut vars = vars(mode, dry_run);
            vars.insert("DISCORD_LANDING_CHANNEL_IDS".into(), landing.into());
            let mock = discord(Arc::new(Mutex::new(DiscordState {
                unavailable_channel: Some("11".into()),
                ..DiscordState::default()
            })))
            .await;
            let runtime = runtime(&db.pool, &mock, &vars);
            runtime
                .handle(preview_job(json!([delivery_option(true)]), "32"), NOW)
                .await
                .unwrap();
            let (reply, mut reads) = private_result(&mock);
            let status = match outcome {
                Ok(channel) => format!("postable in <#{channel}>"),
                Err(status) => status.to_owned(),
            };
            assert!(
                reply.contains(&format!("Delivery check: {status}")),
                "{reply}"
            );
            // A retry can repeat an unreadable channel, but must never advance
            // past it and choose a destination delivery could not yet choose.
            reads.dedup();
            let mut expected = Vec::new();
            if !checks.is_empty() {
                expected.extend(
                    ["/guilds/22", "/guilds/22/roles", "/guilds/22/members/999"].map(str::to_owned),
                );
                expected.extend(checks.iter().map(|id| format!("/channels/{id}")));
            }
            assert_eq!(reads, expected);
            for id in [44, FIXTURE_ID] {
                assert!(!has_onboarding_prompt(&db.pool, "22", &id.to_string())
                    .await
                    .unwrap());
            }
            let event_count: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
                .fetch_one(&db.pool)
                .await
                .unwrap();
            assert_eq!(event_count, 0);

            if let Ok(channel) = outcome {
                // Run the live join path against the same evidence in the
                // mock and keep its fixture writes in a separate schema.
                let live_db = TestSchema::new().await;
                let join_result = super::runtime(&live_db.pool, &mock, &vars)
                    .handle(welcome(FIXTURE_ID), NOW)
                    .await;
                live_db.close().await;
                join_result.unwrap();
                let posts = posts(&mock);
                assert_eq!(posts.len(), 1);
                assert_eq!(
                    posts[0].path,
                    format!("/api/v10/channels/{channel}/messages")
                );
            }
        }
    })
    .catch_unwind()
    .await;
    db.close().await;
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn welcome_preview_delivery_reads_only_for_authorized_opt_in() {
    let db = TestSchema::new().await;
    let result = std::panic::AssertUnwindSafe(async {
        for (options, permissions, expected) in [
            (json!([]), "32", "Configured destination: <#12>"),
            (
                json!([delivery_option(false)]),
                "32",
                "Configured destination: <#12>",
            ),
            (
                json!([delivery_option(true), delivery_option(true)]),
                "32",
                "Invalid option.",
            ),
            (
                json!([{"name":"check-delivery", "type":3, "value":"true"}]),
                "32",
                "Invalid option.",
            ),
            (json!([delivery_option(true)]), "0", "Manage Server"),
        ] {
            let mock = discord(Arc::new(Mutex::new(DiscordState::default()))).await;
            runtime(&db.pool, &mock, &vars("legacy", false))
                .handle(preview_job(options, permissions), NOW)
                .await
                .unwrap();
            let (reply, reads) = private_result(&mock);
            assert!(reply.contains(expected), "{reply}");
            assert!(reads.is_empty(), "{reads:?}");
        }
    })
    .catch_unwind()
    .await;
    db.close().await;
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

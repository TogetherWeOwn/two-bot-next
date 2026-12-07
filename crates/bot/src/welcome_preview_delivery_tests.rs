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

//! TOG-9970 guild-config regressions. In-process loopback only; no credentials.
use axum::{body::Body, extract::State, http::Method, response::Response, routing::get, Router};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};
use two_bot_core::backup::{
    guild_config_api::GuildConfigDiscordApi,
    guild_config_restore::{
        apply_restore_plan, plan_restore, remap_snapshot_ids, resolve_path, snapshots_equal,
        RestoreOperation, RestorePath, RestorePlan,
    },
};

fn snapshot() -> Map<String, Value> {
    serde_json::from_value(json!({
        "version": 1, "guildId": "1545644954272137297", "guild": {
            "name": "Guild", "system_channel_id": null, "rules_channel_id": null,
            "public_updates_channel_id": null, "afk_channel_id": null
        },
        "roles": [
            {"id": "1545644954272137297", "name": "@everyone", "managed": false, "permissions": "0", "position": 0},
            {"id": "r1", "name": "Member", "managed": false, "permissions": "0", "position": 1}
        ],
        "channels": [
            {"id": "c1", "name": "alpha", "type": 0, "parent_id": null, "position": 0,
             "topic": "alpha topic", "permission_overwrites": []},
            {"id": "c2", "name": "beta", "type": 0, "parent_id": null, "position": 1,
             "topic": "beta topic", "permission_overwrites": []}
        ], "emojis": []
    }))
    .unwrap()
}

fn role(id: &str, name: &str, position: i64, managed: bool) -> Value {
    json!({"id": id, "name": name, "position": position, "managed": managed, "permissions": "0"})
}

fn category(id: &str, name: &str, position: i64) -> Value {
    json!({"id": id, "name": name, "type": 4, "parent_id": null, "position": position, "permission_overwrites": []})
}

fn with_authority(mut source: Map<String, Value>) -> Map<String, Value> {
    let mut bot = role("botrole", "Bot", 10, true);
    bot["permissions"] = json!("8");
    source["roles"]
        .as_array_mut()
        .unwrap()
        .extend([bot, role("ownerrole", "Owner", 20, false)]);
    source
}

#[derive(Debug)]
struct FakeState {
    snapshot: Map<String, Value>,
    writes: Vec<(String, String, Value)>,
    next_id: usize,
}

struct FakeDiscord {
    api: GuildConfigDiscordApi,
    state: Arc<Mutex<FakeState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeDiscord {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn response(body: Value) -> Response {
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn member() -> Response {
    response(json!({"roles": ["botrole"]}))
}

fn merge(target: &mut Value, patch: &Value) {
    for (key, value) in patch.as_object().unwrap() {
        target[key] = value.clone();
    }
}

async fn write(
    State(state): State<Arc<Mutex<FakeState>>>,
    method: Method,
    uri: axum::http::Uri,
    body: Body,
) -> Response {
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        !body.to_string().contains("restoreReference"),
        "all dependencies must resolve before transport"
    );
    let path = uri.path();
    let mut state = state.lock().unwrap();
    state
        .writes
        .push((method.to_string(), path.to_owned(), body.clone()));
    if method == Method::POST {
        state.next_id += 1;
        let id = (9_000_000_000_000_000_000u64 + state.next_id as u64).to_string();
        let field = match path {
            "/guilds/1545644954272137297/roles" => "roles",
            "/guilds/1545644954272137297/channels" => "channels",
            "/guilds/1545644954272137297/emojis" => "emojis",
            _ => panic!("unexpected POST {path}"),
        };
        let mut created = body;
        created["id"] = json!(id);
        if field == "roles" {
            created["managed"] = json!(false);
            created["position"] = json!(0);
        } else if field == "channels" {
            created["permission_overwrites"] = json!([]);
            if created.get("parent_id").is_none() {
                created["parent_id"] = Value::Null;
            }
        }
        state.snapshot[field].as_array_mut().unwrap().push(created);
        return response(json!({"id": id}));
    }
    if path == "/guilds/1545644954272137297" {
        let guild = state.snapshot.get_mut("guild").unwrap();
        merge(guild, &body);
    } else if path == "/guilds/1545644954272137297/roles"
        || path == "/guilds/1545644954272137297/channels"
    {
        let field = if path.ends_with("roles") {
            "roles"
        } else {
            "channels"
        };
        for position in body.as_array().unwrap() {
            let target = state.snapshot[field]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|v| v["id"] == position["id"])
                .unwrap();
            merge(target, position);
        }
    } else {
        let (field, id) = if let Some(id) = path.strip_prefix("/guilds/1545644954272137297/roles/")
        {
            ("roles", id)
        } else if let Some(id) = path.strip_prefix("/channels/") {
            ("channels", id)
        } else if let Some(id) = path.strip_prefix("/guilds/1545644954272137297/emojis/") {
            ("emojis", id)
        } else {
            panic!("unexpected PATCH {path}");
        };
        let target = state.snapshot[field]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|v| v["id"].as_str() == Some(id))
            .unwrap();
        merge(target, &body);
    }
    response(json!({"id": "1"}))
}

async fn fake(live: Map<String, Value>) -> FakeDiscord {
    let state = Arc::new(Mutex::new(FakeState {
        snapshot: live,
        writes: vec![],
        next_id: 0,
    }));
    let app = Router::new()
        .route("/{*path}", get(member).post(write).patch(write))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let api = GuildConfigDiscordApi::new(
        Some(&base),
        Some(&base),
        "not-a-token".into(),
        "bot".into(),
        "1545644954272137297".into(),
    )
    .unwrap();
    FakeDiscord { api, state, task }
}

async fn converge(source: &Map<String, Value>, live: Map<String, Value>) -> RestorePlan {
    let plan = plan_restore(source, &live).unwrap();
    let mut fake = fake(live).await;
    let ids = apply_restore_plan(&mut fake.api, &plan).await.unwrap();
    let after = fake.state.lock().unwrap().snapshot.clone();
    assert!(
        snapshots_equal(&remap_snapshot_ids(source, &ids), &after),
        "restore must converge"
    );
    assert_eq!(fake.api.writes as usize, plan.operations.len());
    assert_eq!(
        plan_restore(&remap_snapshot_ids(source, &ids), &after)
            .unwrap()
            .counts
            .operations,
        0
    );
    plan
}

fn paths(plan: &RestorePlan) -> Vec<String> {
    plan.operations
        .iter()
        .map(|op| resolve_path(&op.path, &plan.known_ids.channels).unwrap())
        .collect()
}

#[tokio::test]
async fn renamed_and_swapped_roles_patch_their_surviving_ids() {
    let mut source = snapshot();
    source["roles"]
        .as_array_mut()
        .unwrap()
        .push(role("r2", "Other", 2, false));
    let mut live = source.clone();
    live["roles"][1]["name"] = json!("Other");
    live["roles"][2]["name"] = json!("Member");
    let plan = converge(&source, live).await;
    assert_eq!(plan.known_ids.roles["r1"], "r1");
    assert_eq!(plan.known_ids.roles["r2"], "r2");
    assert_eq!(
        paths(&plan),
        [
            "/guilds/1545644954272137297/roles/r1",
            "/guilds/1545644954272137297/roles/r2"
        ]
    );
}

#[tokio::test]
async fn swapped_channel_names_preserve_topics_and_history_identity() {
    let source = snapshot();
    let mut live = source.clone();
    live["channels"][0]["name"] = json!("beta");
    live["channels"][1]["name"] = json!("alpha");
    let plan = converge(&source, live).await;
    assert_eq!(plan.known_ids.channels["c1"], "c1");
    assert_eq!(plan.known_ids.channels["c2"], "c2");
    assert_eq!(paths(&plan), ["/channels/c1", "/channels/c2"]);
}

#[test]
fn literal_role_member_and_everyone_overwrite_sets_are_idempotent_and_order_independent() {
    let mut source = snapshot();
    source["channels"]
        .as_array_mut()
        .unwrap()
        .push(category("cat1", "Category", 2));
    let overwrites = json!([
        {"id": "r1", "type": 0, "allow": "1024", "deny": "0"},
        {"id": "member1", "type": 1, "allow": "0", "deny": "2048"},
        {"id": "1545644954272137297", "type": 0, "allow": "0", "deny": "1024"}
    ]);
    for channel in source["channels"].as_array_mut().unwrap() {
        channel["permission_overwrites"] = overwrites.clone();
    }
    assert_eq!(plan_restore(&source, &source).unwrap().counts.operations, 0);
    let mut live = source.clone();
    for channel in live["channels"].as_array_mut().unwrap() {
        channel["permission_overwrites"]
            .as_array_mut()
            .unwrap()
            .reverse();
    }
    assert_eq!(plan_restore(&source, &live).unwrap().counts.operations, 0);
    live["roles"][1]["id"] = json!("replacement");
    for channel in live["channels"].as_array_mut().unwrap() {
        for overwrite in channel["permission_overwrites"].as_array_mut().unwrap() {
            if overwrite["id"] == "r1" {
                overwrite["id"] = json!("replacement");
            }
        }
    }
    let mapped = plan_restore(&source, &live).unwrap();
    assert_eq!(mapped.known_ids.roles["r1"], "replacement");
    assert_eq!(mapped.counts.operations, 0);
}

#[test]
fn a_recreated_private_category_is_never_public_at_creation() {
    let mut source = snapshot();
    let mut private = category("cat1", "Staff", 2);
    private["permission_overwrites"] =
        json!([{"id": "1545644954272137297", "type": 0, "allow": "0", "deny": "1024"}]);
    source["channels"].as_array_mut().unwrap().push(private);
    let plan = plan_restore(&source, &snapshot()).unwrap();
    let create = plan
        .operations
        .iter()
        .find(|op| op.method == "POST" && op.body["name"] == "Staff")
        .expect("missing category is created");
    assert_eq!(
        create.body["permission_overwrites"],
        json!([{"id": "1545644954272137297", "type": 0, "allow": "0", "deny": "1024"}])
    );
}

#[test]
fn renamed_and_swapped_emojis_patch_their_surviving_ids() {
    let emoji =
        |id: &str, name: &str| json!({"id": id, "name": name, "managed": false, "roles": []});
    let mut source = snapshot();
    source["emojis"] = json!([
        emoji("e1", "smile"),
        emoji("e2", "wave"),
        emoji("e3", "frown")
    ]);
    let mut live = snapshot();
    live["emojis"] = json!([
        emoji("e1", "wave"),
        emoji("e2", "smile"),
        emoji("e3", "grin")
    ]);
    let plan = plan_restore(&source, &live).unwrap();
    assert_eq!(
        paths(&plan),
        [
            "/guilds/1545644954272137297/emojis/e1",
            "/guilds/1545644954272137297/emojis/e2",
            "/guilds/1545644954272137297/emojis/e3"
        ]
    );
}

#[tokio::test]
async fn existing_and_new_role_positions_at_or_above_bot_are_refused() {
    for (new_role, position) in [(false, 10), (false, 11), (true, 10), (true, 11)] {
        let mut source = with_authority(snapshot());
        let mut live = source.clone();
        if new_role {
            source["roles"][1]["position"] = json!(position);
            live["roles"].as_array_mut().unwrap().remove(1);
        } else {
            live["roles"][1]["position"] = json!(position);
        }
        let plan = plan_restore(&source, &live).unwrap();
        let fake = fake(live.clone()).await;
        let err = fake
            .api
            .assert_restore_permissions(&live, &plan)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Member"), "{err}");
        assert_eq!(fake.api.writes, 0);
    }
    let mut source = with_authority(snapshot());
    source["roles"][1]["position"] = json!(10);
    let mut live = source.clone();
    live["roles"][1]["position"] = json!(1);
    let plan = plan_restore(&source, &live).unwrap();
    let fake = fake(live.clone()).await;
    assert!(fake
        .api
        .assert_restore_permissions(&live, &plan)
        .await
        .unwrap_err()
        .to_string()
        .contains("planned position 10"));
}

async fn assert_refused_without_writes(
    source: Map<String, Value>,
    live: Map<String, Value>,
    dependency: &str,
) {
    let mut fake = fake(live.clone()).await;
    let result = match plan_restore(&source, &live) {
        Ok(plan) => apply_restore_plan(&mut fake.api, &plan).await.map(|_| ()),
        Err(err) => Err(err),
    };
    assert!(
        result.unwrap_err().0.contains(dependency),
        "must identify the bad dependency"
    );
    assert_eq!(fake.api.writes, 0);
    assert!(fake.state.lock().unwrap().writes.is_empty());
    assert!(
        plan_restore(&source, &live).is_err(),
        "refusal belongs at plan time, not just apply"
    );
}

#[tokio::test]
async fn malformed_snapshot_structure_refuses_before_any_write() {
    use two_bot_core::backup::guild_config::{seal_snapshot, verify_snapshot_integrity};

    let cases = [
        ("/roles", json!({}), "roles"),
        ("/channels", json!(null), "channels"),
        ("/emojis", json!(false), "emojis"),
        ("/roles/1", json!("private-fixture-marker"), "roles[1]"),
        ("/channels/1", json!(null), "channels[1]"),
        ("/emojis", json!([42]), "emojis[0]"),
        ("/guild", json!([]), "guild"),
        (
            "/channels/0/permission_overwrites",
            json!({}),
            "permission_overwrites",
        ),
        (
            "/channels/0/permission_overwrites",
            json!([null]),
            "permission_overwrites[0]",
        ),
    ];
    for sealed in [false, true] {
        for (pointer, value, defect) in &cases {
            let mut source = Value::Object(snapshot());
            *source.pointer_mut(pointer).unwrap() = value.clone();
            let source = source.as_object().unwrap().clone();
            let source = if sealed {
                seal_snapshot(source)
            } else {
                source
            };
            if sealed {
                verify_snapshot_integrity(&source).unwrap();
            }
            let mut live = snapshot();
            live["roles"][1]["permissions"] = json!("1");
            let err = plan_restore(&source, &live).unwrap_err();
            assert!(!err.0.contains("private-fixture-marker"));
            assert_refused_without_writes(source, live, defect).await;
        }
    }
}

#[tokio::test]
async fn supplied_plan_with_invalid_later_dependency_refuses_before_first_write() {
    let source = snapshot();
    let mut live = source.clone();
    live["roles"][1]["permissions"] = json!("1");
    for bad_path in [false, true] {
        let mut plan = plan_restore(&source, &live).unwrap();
        assert_eq!(plan.operations[0].label, "patch role Member");
        plan.operations.push(RestoreOperation {
            label: "bad later operation".into(), method: "PATCH".into(),
            path: if bad_path { RestorePath::Channel("ghost".into()) } else { RestorePath::Literal("/guilds/1545644954272137297".into()) },
            body: json!({"system_channel_id": {"restoreReference": "channel", "sourceId": "ghost"}}),
            capture_id: None,
        });
        let mut fake = fake(live.clone()).await;
        let err = apply_restore_plan(&mut fake.api, &plan).await.unwrap_err();
        assert!(err.0.contains("ghost"));
        assert_eq!(fake.api.writes, 0);
        assert!(fake.state.lock().unwrap().writes.is_empty());
    }
}

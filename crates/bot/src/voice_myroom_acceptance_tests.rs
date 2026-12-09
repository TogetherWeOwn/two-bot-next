//! Protected acceptance for member-owned live-room discovery. The paired
//! builder must not edit this file. Only persistence/Discord are doubles.
//! The read tests drive real parsing, gates, actor dispatch and replies; the
//! command-only actor driver excludes unrelated periodic maintenance writes.
#![cfg(test)]

use super::*;

const OTHER: u64 = 301;
type Worker = GuildRoomWorker<Arc<Store>, Http>;

/// The read result's channel references.
fn room_ids(reply: Option<MyRoomsReply>) -> Option<Vec<u64>> {
    reply.map(|reply| {
        reply
            .rooms
            .into_iter()
            .map(|room| room.channel_id)
            .collect()
    })
}

/// Discovery does not classify room access.
fn assert_unlabelled(row: &str) {
    let lower = row.to_ascii_lowercase();
    assert!(
        !lower.contains("public") && !lower.contains("private"),
        "no privacy label: {row}"
    );
}

fn owned(channel_id: u64, owner: u64, original: u64) -> VoiceRoom {
    let mut row = room(channel_id);
    row.owner_id = owner;
    row.original_creator_id = original;
    row
}

async fn refusal(reason: RefusalReason, known_rooms: bool) -> GuildRoomWorker<Store, Http> {
    let (live, mut store, http, _) = fixture();
    store.trace_claims = true;
    if known_rooms {
        store.rooms.lock().unwrap().extend([
            (500, owned(500, MEMBER, OTHER)),
            (501, owned(501, MEMBER, MEMBER)),
            // Original creation is not current ownership.
            (502, owned(502, OTHER, MEMBER)),
        ]);
        live.publish(snapshot(
            &[500, 501, 502],
            vec![VoiceMember {
                member_id: OTHER,
                channel_id: 502,
                bot: Some(false),
            }],
        ));
    }
    store
        .claim_script
        .lock()
        .unwrap()
        .push_back(Ok(CreateClaim::Refused(reason)));
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    worker.set_admission_config(CreateAdmissionConfig::default());
    join(&mut worker, MEMBER);
    dispatch(&mut worker, 0).await;
    worker
}

#[tokio::test]
async fn control_refusals_claim_once_before_any_discord_write_and_never_retry() {
    for reason in [
        RefusalReason::UserCap,
        RefusalReason::GuildCap,
        RefusalReason::Cooldown,
        RefusalReason::UserBurst,
        RefusalReason::GuildBurst,
    ] {
        let mut worker = refusal(reason, true).await;
        assert_eq!(*worker.store.trace.lock().unwrap(), ["claim"]);
        assert_eq!(worker.store.claims.lock().unwrap().len(), 1);
        assert_eq!(worker.store.claims.lock().unwrap()[0].0, MEMBER);
        assert!(worker.store.bound.lock().unwrap().is_empty());
        assert!(worker.store.settled.lock().unwrap().is_empty());
        assert_eq!(worker.tracked().len(), 3);
        assert!(!worker.dispatch_one(60_000).await);
        assert_eq!(*worker.store.trace.lock().unwrap(), ["claim"]);
    }
}

struct ReadFixture {
    runtime: VoiceRuntime<Arc<Store>, Http>,
    live: LiveGuild,
    store: Arc<Store>,
    task: tokio::task::JoinHandle<Worker>,
    trace: Trace,
    durable_rooms: HashMap<u64, VoiceRoom>,
    durable_privacy: BTreeMap<u64, PrivacyRecord>,
    live_privacy: HashMap<u64, PrivateRoom>,
}

async fn read_fixture() -> ReadFixture {
    let trace = Trace::default();
    let store = Arc::new(Store::new(trace.clone()));
    store.rooms.lock().unwrap().extend([
        (500, owned(500, MEMBER, OTHER)),
        (501, owned(501, MEMBER, MEMBER)),
        (502, owned(502, OTHER, MEMBER)),
    ]);
    store.privacy.lock().unwrap().insert(
        501,
        PrivacyRecord {
            private: true,
            join_channel_id: Some(701),
            blocked: BTreeSet::new(),
        },
    );
    let live = LiveGuild::new(GUILD);
    let mut guild = command_snapshot();
    guild.bot.roles[0].permissions = Permissions::VIEW_CHANNEL | Permissions::CONNECT;
    guild
        .channels
        .extend([500, 501, 502, 598, 701].into_iter().map(|id| {
            let mut room = channel(id, 2, Some(CATEGORY));
            if id == 501 {
                // An observed Connect deny must not leak into the listing.
                room.permission_overwrites = Some(vec![PermissionOverwrite {
                    id: Id::new(GUILD),
                    kind: PermissionOverwriteType::Role,
                    allow: Permissions::empty(),
                    deny: Permissions::CONNECT,
                }]);
            }
            room
        }));
    // Neither caller has to be in voice to discover what they own.
    live.publish(guild);
    live.set_lobby_member_access(399, LobbyMemberAccess::default());
    let worker = GuildRoomWorker::load(live.clone(), store.clone(), Http::new(trace.clone()))
        .await
        .unwrap();

    // Persistence now contradicts the loaded live worker. A database census
    // would omit a live room or invent room 599.
    store.rooms.lock().unwrap().remove(&500);
    store
        .rooms
        .lock()
        .unwrap()
        .insert(599, owned(599, MEMBER, MEMBER));
    store.privacy.lock().unwrap().get_mut(&501).unwrap().private = false;
    store
        .rooms_errors
        .lock()
        .unwrap()
        .push_back(StoreError::Unavailable);
    let durable_rooms = store.rooms.lock().unwrap().clone();
    let durable_privacy = store.privacy.lock().unwrap().clone();
    let live_privacy = worker.privacy.clone();
    let (runtime, task) = read_runtime(live.clone(), store.clone(), trace.clone(), worker);
    ReadFixture {
        runtime,
        live,
        store,
        task,
        trace,
        durable_rooms,
        durable_privacy,
        live_privacy,
    }
}

fn read_runtime(
    live: LiveGuild,
    store: Arc<Store>,
    trace: Trace,
    mut worker: Worker,
) -> (
    VoiceRuntime<Arc<Store>, Http>,
    tokio::task::JoinHandle<Worker>,
) {
    let (runtime, mut rx, backpressure) = controlled_read_runtime(live, store, trace);
    let task = tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            backpressure.release_for(&command);
            apply_command(&mut worker, command, 0, &backpressure);
            worker.drive_staged_ownership(0).await;
        }
        worker
    });
    (runtime, task)
}

fn controlled_read_runtime(
    live: LiveGuild,
    store: Arc<Store>,
    trace: Trace,
) -> (
    VoiceRuntime<Arc<Store>, Http>,
    mpsc::UnboundedReceiver<ActorCommand>,
    ActorInboxBackpressure,
) {
    let runtime = VoiceRuntime::new(
        move || (store.clone(), Http::new(trace.clone())),
        Duration::from_secs(60),
        true,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let backpressure = ActorInboxBackpressure::default();
    runtime.actors.lock().unwrap().insert(
        GUILD,
        GuildActor {
            live,
            tx,
            backpressure: backpressure.clone(),
        },
    );
    (runtime, rx, backpressure)
}

fn request(member: u64) -> Interaction {
    voice_interaction_as(
        Some(command_data("myroom", vec![])),
        Some(Permissions::empty()),
        member,
    )
}

async fn read(runtime: &VoiceRuntime<Arc<Store>, Http>, member: u64) -> InteractionResponse {
    let replies = Arc::new(Mutex::new(Vec::new()));
    let capture = replies.clone();
    let handled = handle_voice_interaction(runtime, &request(member), move |response| {
        capture.lock().unwrap().push(response);
        async {}
    })
    .await;
    assert!(handled, "/myroom must be claimed by the real voice handler");
    let mut replies = replies.lock().unwrap();
    assert_eq!(replies.len(), 1, "one read produces exactly one reply");
    let response = replies.remove(0);
    assert!(
        response
            .data
            .as_ref()
            .and_then(|data| data.flags)
            .is_some_and(|flags| flags.contains(MessageFlags::EPHEMERAL)),
        "owned-room information must remain private"
    );
    response
}

async fn assert_read_only(fixture: ReadFixture) {
    drop(fixture.runtime);
    let worker = fixture.task.await.expect("command-only actor exits");
    assert_eq!(worker.rooms[&500], owned(500, MEMBER, OTHER));
    assert_eq!(worker.rooms[&501], owned(501, MEMBER, MEMBER));
    assert_eq!(worker.rooms[&502], owned(502, OTHER, MEMBER));
    assert_eq!(worker.rooms.len(), 3, "no room mutation");
    assert_eq!(worker.privacy, fixture.live_privacy, "no privacy mutation");
    assert_eq!(
        worker.queue.pending_counts(GUILD),
        (0, 0),
        "no queued mutation"
    );
    assert_eq!(*fixture.store.rooms.lock().unwrap(), fixture.durable_rooms);
    assert_eq!(
        *fixture.store.privacy.lock().unwrap(),
        fixture.durable_privacy
    );
    assert_eq!(
        fixture.store.rooms_errors.lock().unwrap().len(),
        1,
        "no room-store read"
    );
    assert!(
        fixture.store.claims.lock().unwrap().is_empty(),
        "no create claim"
    );
    assert!(worker.http.written_overwrites.lock().unwrap().is_empty());
    assert!(
        fixture.trace.lock().unwrap().is_empty(),
        "no persistence/Discord write"
    );
}

#[tokio::test]
async fn myroom_lists_all_owned_live_channels_outside_voice() {
    // Break caught: current-channel-only lookup, persistence census, a leaked
    // privacy label, or using original creation rather than current ownership.
    let fixture = read_fixture().await;
    let rooms = fixture.runtime.run_myrooms(GUILD, MEMBER).await;
    let response = read(&fixture.runtime, MEMBER).await;
    let text = response_text(&response).to_ascii_lowercase();
    assert_eq!(room_ids(rooms), Some(vec![500, 501]), "channel order");
    for mention in ["<#500>", "<#501>"] {
        let row = text
            .lines()
            .find(|line| line.contains(mention))
            .unwrap_or_else(|| panic!("missing owned channel {mention}: {text}"));
        assert_unlabelled(row);
    }
    for excluded in ["<#502>", "<#598>", "<#599>", "<#701>"] {
        assert!(
            !text.contains(excluded),
            "not an owned tracked room: {text}"
        );
    }
    assert_read_only(fixture).await;
}

#[tokio::test]
async fn myroom_uses_authenticated_current_owner_not_original_creator_or_another_member() {
    let fixture = read_fixture().await;
    let response = read(&fixture.runtime, OTHER).await;
    let text = response_text(&response);
    assert!(
        text.contains("<#502>"),
        "current owner must find their room: {text}"
    );
    for excluded in ["<#500>", "<#501>", "<#599>"] {
        assert!(
            !text.contains(excluded),
            "another member's room leaked: {text}"
        );
    }
    assert_read_only(fixture).await;
}

#[tokio::test]
async fn myroom_capacity_follows_committed_ownership_transfer() {
    let (live, store, http, trace) = owned_room();
    let store = Arc::new(store);
    let worker = GuildRoomWorker::load(live.clone(), store.clone(), http)
        .await
        .unwrap();
    let (runtime, task) = read_runtime(live, store.clone(), trace, worker);
    let room_line = "<#500> · 2 connected · 8-seat limit";
    assert!(response_text(&read(&runtime, MEMBER).await).contains(room_line));
    assert!(!response_text(&read(&runtime, OTHER).await).contains("<#500>"));

    let transfer = runtime
        .run_ownership(
            GUILD,
            MEMBER,
            false,
            OwnershipCommand::Transfer { target_id: OTHER },
        )
        .await
        .unwrap();
    assert_eq!(
        transfer,
        format!("Transferred ownership of this room to <@{OTHER}>.")
    );
    assert_eq!(store.rooms.lock().unwrap()[&500].owner_id, OTHER);

    let former_owner = read(&runtime, MEMBER).await;
    assert_eq!(response_text(&former_owner), myroom_render(&[], None));
    let new_owner = read(&runtime, OTHER).await;
    assert!(response_text(&new_owner).contains(room_line));
    drop(runtime);
    task.await.unwrap();
}

#[tokio::test]
async fn myroom_lobby_requires_live_creator_and_both_permissions() {
    let (live, store, http, _) = fixture();
    let mut guild = command_snapshot();
    guild.bot.roles[0].permissions = Permissions::VIEW_CHANNEL | Permissions::CONNECT;
    let second = CREATOR + 1;
    guild.channels.extend([
        channel(second, 2, Some(CATEGORY)),
        channel(CREATOR - 1, 2, None),
    ]);
    store
        .creators
        .lock()
        .unwrap()
        .extend([second, CATEGORY].map(|id| CreatorChannel::new(GUILD, id)));
    live.protect_creators([CREATOR - 1]);
    live.publish(guild);
    let worker = GuildRoomWorker::load(live.clone(), store, http)
        .await
        .unwrap();
    let lobby = || worker.live_myrooms(MEMBER).unwrap().creator_lobby;

    assert_eq!(lobby(), None, "no current member evidence");
    for access in [
        LobbyMemberAccess {
            roles: vec![Id::new(805)],
            ..Default::default()
        },
        LobbyMemberAccess {
            timeout_until: Some("2099-01-01T00:00:00+00:00".parse().unwrap()),
            ..Default::default()
        },
        LobbyMemberAccess {
            pending: true,
            from_member_update: true,
            ..Default::default()
        },
        // A later partial interaction cannot clear the pending flag.
        LobbyMemberAccess::default(),
    ] {
        live.set_lobby_member_access(MEMBER, access);
        assert_eq!(lobby(), None);
    }
    live.set_lobby_member_access(
        MEMBER,
        LobbyMemberAccess {
            from_member_update: true,
            ..Default::default()
        },
    );
    assert_eq!(lobby(), Some(CREATOR));
    let mut creator = channel(CREATOR, 2, Some(CATEGORY));
    for (kind, id, deny) in [
        (
            PermissionOverwriteType::Role,
            GUILD,
            Permissions::VIEW_CHANNEL,
        ),
        (
            PermissionOverwriteType::Member,
            MEMBER,
            Permissions::CONNECT,
        ),
    ] {
        creator.permission_overwrites = Some(vec![PermissionOverwrite {
            id: Id::new(id),
            kind,
            allow: Permissions::empty(),
            deny,
        }]);
        live.upsert_channel(creator.clone());
        assert_eq!(lobby(), Some(second));
    }
    creator.permission_overwrites = None;
    live.upsert_channel(creator);
    live.remove_channel(second);
    assert_eq!(lobby(), None);
}

#[tokio::test]
async fn control_myroom_deleted_channel_is_omitted_without_reconciling_away_the_owned_row() {
    let fixture = read_fixture().await;
    fixture.live.remove_channel(501);
    let rooms = fixture.runtime.run_myrooms(GUILD, MEMBER).await;
    let response = read(&fixture.runtime, MEMBER).await;
    let text = response_text(&response).to_owned();
    assert_read_only(fixture).await;
    assert_eq!(room_ids(rooms), Some(vec![500]));
    assert!(
        text.contains("<#500>") && !text.contains("<#501>"),
        "{text}"
    );
}

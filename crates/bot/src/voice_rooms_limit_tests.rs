//! V3 `/limit` and `/unlimit` runtime tests. Discord is faked behind
//! `RoomWrites`; nothing here touches the network, a token or a database.

use super::super::limit::{decide_limit, outcome_text, LimitAck, LimitReply};
use super::*;
use two_bot_core::voice_room_controls::RoomLimit;

const OUTSIDER: u64 = 555;

fn response_text(response: &InteractionResponse) -> String {
    let data = response.data.as_ref().expect("response data");
    data.content
        .clone()
        .or_else(|| data.embeds.as_ref()?.first()?.description.clone())
        .unwrap_or_default()
}

fn assert_limit_embed(
    response: &InteractionResponse,
    kind: two_bot_discord::brand::EmbedKind,
    text: &str,
) {
    let data = response.data.as_ref().expect("response data");
    assert_eq!(data.flags, Some(MessageFlags::EPHEMERAL));
    assert!(data.content.is_none());
    let embeds = data.embeds.as_ref().expect("embed");
    assert_eq!(embeds.len(), 1);
    assert_eq!(embeds[0].description.as_deref(), Some(text));
    assert_eq!(embeds[0].color, Some(kind.color()));
    let footer = embeds[0].footer.as_ref().expect("footer");
    assert_eq!(footer.text, "Together We Own · Voice");
    assert!(footer.icon_url.is_none());
}

fn int_option(name: &str, value: i64) -> CommandDataOption {
    CommandDataOption {
        name: name.to_owned(),
        value: CommandOptionValue::Integer(value),
    }
}

fn limit_interaction(user_id: u64, options: Vec<CommandDataOption>) -> Interaction {
    voice_interaction_as(Some(command_data("limit", options)), None, user_id)
}

/// Run one command on the worker: queue it, dispatch the write once and
/// return the reply text plus the acknowledgement the caller would see.
async fn run_once(
    worker: &mut GuildRoomWorker<Store, Http>,
    actor: u64,
    is_admin: bool,
    command: LimitCommand,
) -> (String, Option<LimitAck>) {
    match worker.apply_limit(actor, is_admin, command) {
        LimitReply::Done(text) | LimitReply::Pending(text) => (text, None),
        LimitReply::Queued { limit, ack } => {
            assert!(worker.dispatch_one(0).await, "the queued write is due");
            let outcome = ack.await.ok();
            (outcome_text(command, limit, outcome), outcome)
        }
    }
}

fn limit_writes(trace: &Trace) -> Vec<String> {
    trace
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| entry.starts_with("limit:"))
        .cloned()
        .collect()
}

#[test]
fn parse_limit_reads_the_optional_count() {
    let bare = voice_interaction(Some(command_data("limit", Vec::new())), None, true);
    assert_eq!(
        parse_voice_command(&bare),
        Some(VoiceCommand::Limit(LimitArg::Absent))
    );
    let counted = voice_interaction(
        Some(command_data("limit", vec![int_option("count", 5)])),
        None,
        true,
    );
    assert_eq!(
        parse_voice_command(&counted),
        Some(VoiceCommand::Limit(LimitArg::Value(5)))
    );
    let malformed = voice_interaction(
        Some(command_data("limit", vec![command_option("count", "five")])),
        None,
        true,
    );
    assert_eq!(
        parse_voice_command(&malformed),
        Some(VoiceCommand::Limit(LimitArg::Malformed))
    );
}

#[test]
fn parse_unlimit_takes_no_options() {
    let interaction = voice_interaction(Some(command_data("unlimit", Vec::new())), None, true);
    assert_eq!(
        parse_voice_command(&interaction),
        Some(VoiceCommand::Unlimit)
    );
    let guildless = voice_interaction(Some(command_data("unlimit", Vec::new())), None, false);
    assert_eq!(parse_voice_command(&guildless), None);
}

#[test]
fn decide_limit_maps_the_documented_edge_table() {
    let arg = |value| LimitCommand::Limit(LimitArg::Value(value));
    assert_eq!(decide_limit(arg(0), 4), Ok(RoomLimit::Unlimited));
    assert_eq!(decide_limit(arg(1), 4), Ok(RoomLimit::Limited(1)));
    assert_eq!(decide_limit(arg(99), 4), Ok(RoomLimit::Limited(99)));
    for refused in [arg(100), arg(-1), arg(i64::MAX), arg(i64::MIN)] {
        let text = decide_limit(refused, 4).expect_err("out of range");
        assert!(text.contains("0 to 99"), "{text}");
        assert!(text.contains("Nothing was changed"), "{text}");
    }
    let malformed = decide_limit(LimitCommand::Limit(LimitArg::Malformed), 4);
    assert!(malformed.expect_err("malformed").contains("0 to 99"));
    let lock = LimitCommand::Limit(LimitArg::Absent);
    assert_eq!(decide_limit(lock, 0), Ok(RoomLimit::Unlimited));
    assert_eq!(decide_limit(lock, 3), Ok(RoomLimit::Limited(3)));
    assert_eq!(decide_limit(lock, 99), Ok(RoomLimit::Limited(99)));
    assert_eq!(decide_limit(lock, 100), Ok(RoomLimit::Limited(99)));
    assert_eq!(decide_limit(lock, u32::MAX), Ok(RoomLimit::Limited(99)));
    assert_eq!(
        decide_limit(LimitCommand::Unlimit, 7),
        Ok(RoomLimit::Unlimited)
    );
}

#[tokio::test]
async fn limit_sets_the_room_limit_through_the_queue() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, ack) = run_once(
        &mut worker,
        MEMBER,
        false,
        LimitCommand::Limit(LimitArg::Value(5)),
    )
    .await;
    assert_eq!(ack, Some(LimitAck::Applied));
    assert!(text.contains("limited to 5 people"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:5"]);
    let live = worker.live.inner.read().unwrap();
    assert_eq!(live.channels.get(&500).unwrap().user_limit, Some(5));
}

#[tokio::test]
async fn limit_above_the_range_is_refused_before_anything_is_queued() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    for arg in [
        LimitArg::Value(100),
        LimitArg::Value(-3),
        LimitArg::Malformed,
    ] {
        let reply = worker.apply_limit(MEMBER, false, LimitCommand::Limit(arg));
        let LimitReply::Done(text) = reply else {
            panic!("{arg:?} must be refused, not queued");
        };
        assert!(text.contains("0 to 99"), "{text}");
    }
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
    assert!(limit_writes(&trace).is_empty());
}

#[tokio::test]
async fn limit_without_a_count_locks_at_the_human_headcount() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    worker
        .live
        .voice_update_at(777, Some(500), Some(true), 1_000);
    let (text, ack) = run_once(
        &mut worker,
        MEMBER,
        false,
        LimitCommand::Limit(LimitArg::Absent),
    )
    .await;
    assert_eq!(ack, Some(LimitAck::Applied));
    assert!(text.contains("Locked this room at 2 people"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:2"]);
}

#[tokio::test]
async fn unlimit_clears_the_limit() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, ack) = run_once(&mut worker, MEMBER, false, LimitCommand::Unlimit).await;
    assert_eq!(ack, Some(LimitAck::Applied));
    assert!(text.contains("no longer has a user limit"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:0"]);
    let live = worker.live.inner.read().unwrap();
    assert_eq!(live.channels.get(&500).unwrap().user_limit, Some(0));
}

#[tokio::test]
async fn limit_refuses_a_non_owner_and_changes_nothing() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    for command in [
        LimitCommand::Limit(LimitArg::Value(3)),
        LimitCommand::Unlimit,
    ] {
        let (text, ack) = run_once(&mut worker, 301, false, command).await;
        assert_eq!(ack, None);
        assert!(text.contains("Only the room owner or an admin"), "{text}");
    }
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
    assert!(limit_writes(&trace).is_empty());
}

#[tokio::test]
async fn limit_refuses_a_caller_who_is_not_in_voice() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, _) = run_once(
        &mut worker,
        OUTSIDER,
        false,
        LimitCommand::Limit(LimitArg::Value(3)),
    )
    .await;
    assert_eq!(text, "You need to be in a voice room to use /limit.");
    let (text, _) = run_once(&mut worker, OUTSIDER, false, LimitCommand::Unlimit).await;
    assert_eq!(text, "You need to be in a voice room to use /unlimit.");
    let (text, _) = run_once(&mut worker, OUTSIDER, true, LimitCommand::Unlimit).await;
    assert!(text.contains("need to be in a voice room"), "{text}");
    assert!(limit_writes(&trace).is_empty());
}

#[tokio::test]
async fn limit_refuses_an_unmanaged_voice_channel() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    worker
        .live
        .voice_update_at(OUTSIDER, Some(600), Some(false), 1_000);
    for is_admin in [false, true] {
        let (text, _) = run_once(
            &mut worker,
            OUTSIDER,
            is_admin,
            LimitCommand::Limit(LimitArg::Value(3)),
        )
        .await;
        assert!(text.contains("isn't a temporary room I manage"), "{text}");
    }
    assert!(limit_writes(&trace).is_empty());
}

#[tokio::test]
async fn an_admin_in_the_room_may_limit_it_without_owning_it() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, ack) = run_once(
        &mut worker,
        301,
        true,
        LimitCommand::Limit(LimitArg::Value(4)),
    )
    .await;
    assert_eq!(ack, Some(LimitAck::Applied));
    assert!(text.contains("limited to 4 people"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:4"]);
}

#[tokio::test]
async fn limit_while_halted_refuses_as_paused() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    worker.halted = true;
    for command in [
        LimitCommand::Limit(LimitArg::Value(3)),
        LimitCommand::Unlimit,
    ] {
        let (text, ack) = run_once(&mut worker, MEMBER, false, command).await;
        assert_eq!(ack, None);
        assert_eq!(
            text,
            "Voice rooms are paused: Discord refused the bot credential. \
             Fix the token, then restart the bot."
        );
    }
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
    assert!(limit_writes(&trace).is_empty());
}

#[tokio::test]
async fn limit_without_manage_channels_refuses_before_queueing() {
    let (live, store, http, trace) = owned_room();
    let mut snap = snapshot(
        &[500],
        vec![
            VoiceMember {
                member_id: MEMBER,
                channel_id: 500,
                bot: Some(false),
            },
            VoiceMember {
                member_id: 301,
                channel_id: 500,
                bot: Some(false),
            },
        ],
    );
    snap.bot.roles = vec![role(Permissions::VIEW_CHANNEL | Permissions::CONNECT)];
    live.publish(snap);
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, _) = run_once(&mut worker, MEMBER, false, LimitCommand::Unlimit).await;
    assert!(text.contains("Manage Channels"), "{text}");
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
    assert!(limit_writes(&trace).is_empty());
}

#[tokio::test]
async fn a_terminal_discord_refusal_is_reported_and_recorded() {
    let (live, store, http, trace) = owned_room();
    http.limit_errors
        .lock()
        .unwrap()
        .push_back(RoomHttpError::AccessDenied);
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, ack) = run_once(
        &mut worker,
        MEMBER,
        false,
        LimitCommand::Limit(LimitArg::Value(3)),
    )
    .await;
    assert_eq!(ack, Some(LimitAck::Refused(RoomHttpError::AccessDenied)));
    assert!(text.contains("Manage Channels"), "{text}");
    assert!(text.contains("Nothing was changed"), "{text}");
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
    assert_eq!(limit_writes(&trace), ["limit:500:3"]);
    assert!(worker.failures().contains(&LifecycleFailure::Discord {
        channel_id: 500,
        error: RoomHttpError::AccessDenied,
    }));
    let live = worker.live.inner.read().unwrap();
    assert_eq!(live.channels.get(&500).unwrap().user_limit, Some(8));
}

#[tokio::test]
async fn a_write_for_a_room_that_is_gone_is_dropped() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let LimitReply::Queued { ack, .. } = worker.apply_limit(MEMBER, false, LimitCommand::Unlimit)
    else {
        panic!("the limit must queue");
    };
    worker.rooms.remove(&500);
    assert!(worker.dispatch_one(0).await);
    assert_eq!(ack.await.ok(), Some(LimitAck::Obsolete));
    assert!(limit_writes(&trace).is_empty());
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
}

/// Runtime whose single guild actor shares `access` and scripts `errors` for
/// the limit write, warmed up like `ownership_room_runtime`: one tracked room
/// (channel 500, owner `MEMBER`) with a second occupant 301.
async fn limit_room_runtime(
    trace: Trace,
    access: Arc<Mutex<AccessControls>>,
    errors: Vec<RoomHttpError>,
) -> VoiceRuntime<Store, Http> {
    let make_trace = trace.clone();
    let runtime = VoiceRuntime::new(
        move || {
            let mut store = Store::new(make_trace.clone());
            store.access = access.clone();
            let http = Http::new(make_trace.clone());
            http.limit_errors.lock().unwrap().extend(errors.clone());
            (store, http)
        },
        Duration::from_millis(10),
        true,
    );
    assert!(runtime.publish_snapshot(GUILD, command_snapshot()));
    assert!(runtime.voice_frame(
        GUILD,
        MEMBER,
        Some(CREATOR),
        Some(false),
        "ava's room".to_owned(),
    ));
    wait_trace(&trace, "persist:500").await;
    assert!(runtime.voice_frame(GUILD, MEMBER, Some(500), Some(false), "x".to_owned()));
    assert!(runtime.voice_frame(GUILD, 301, Some(500), Some(false), "x".to_owned()));
    runtime
}

fn open_access() -> Arc<Mutex<AccessControls>> {
    Arc::new(Mutex::new(AccessControls::default()))
}

#[tokio::test]
async fn an_unknown_limit_requires_a_write_before_reporting_unlimited() {
    use twilight_model::gateway::payload::incoming::ChannelUpdate;

    for interaction in [
        limit_interaction(MEMBER, vec![int_option("count", 0)]),
        voice_interaction_as(Some(command_data("unlimit", Vec::new())), None, MEMBER),
    ] {
        let trace = Trace::default();
        let runtime = limit_room_runtime(trace.clone(), open_access(), Vec::new()).await;
        let mut room = channel(500, 2, Some(CATEGORY));
        room.user_limit = None;
        runtime.handle(
            &Event::ChannelUpdate(Box::new(ChannelUpdate(room))),
            &DefaultInMemoryCache::new(),
        );

        for _ in 0..2 {
            let (_, response) = handle_capture(&runtime, &interaction).await;
            let text = response_text(&response.expect("reply"));
            assert!(text.contains("no longer has a user limit"), "{text}");
            assert_eq!(limit_writes(&trace), ["limit:500:0"]);
        }
        let myroom = voice_interaction_as(Some(command_data("myroom", Vec::new())), None, MEMBER);
        let (_, response) = handle_capture(&runtime, &myroom).await;
        let text = response_text(&response.expect("room listing"));
        assert!(text.contains("Unlimited seats"), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_unknown_limit_does_not_cancel_a_rate_limited_unlimit() {
    let (live, store, http, trace) = owned_room();
    http.limit_errors
        .lock()
        .unwrap()
        .push_back(RoomHttpError::RateLimited {
            retry_after_ms: 1_500,
            global: false,
        });
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (_, ack) = run_once(&mut worker, MEMBER, false, LimitCommand::Unlimit).await;
    assert_eq!(ack, Some(LimitAck::Delayed));

    let mut room = channel(500, 2, Some(CATEGORY));
    room.user_limit = None;
    worker.live.upsert_channel(room);
    assert!(worker.dispatch_one(1_500).await);
    assert_eq!(limit_writes(&trace), ["limit:500:0", "limit:500:0"]);
}

#[tokio::test]
async fn the_per_command_role_gate_covers_limit_and_unlimit() {
    let trace = Trace::default();
    let access = open_access();
    {
        let mut controls = access.lock().unwrap();
        controls.command_roles.insert("limit".to_owned(), vec![7]);
        controls.command_roles.insert("unlimit".to_owned(), vec![7]);
    }
    let runtime = limit_room_runtime(trace.clone(), access, Vec::new()).await;
    for interaction in [
        limit_interaction(MEMBER, vec![int_option("count", 5)]),
        voice_interaction_as(Some(command_data("unlimit", Vec::new())), None, MEMBER),
    ] {
        let (owned, response) = handle_capture(&runtime, &interaction).await;
        assert!(owned);
        let text = response_text(response.as_ref().expect("reply"));
        assert!(!text.is_empty() && !text.contains("limited to"), "{text}");
        assert_limit_embed(
            response.as_ref().expect("reply"),
            two_bot_discord::brand::EmbedKind::Danger,
            "You do not have a role that may use this command here.",
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(limit_writes(&trace).is_empty());
    let mut allowed = limit_interaction(MEMBER, vec![int_option("count", 5)]);
    allowed.member.as_mut().expect("member").roles = vec![Id::new(7)];
    let (_, response) = handle_capture(&runtime, &allowed).await;
    let text = response_text(response.as_ref().expect("reply"));
    assert!(text.contains("limited to 5 people"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:5"]);
}

/// Regression for #2211: a refused `/myroom` got plain text instead of the card.
#[tokio::test]
async fn every_room_command_refuses_a_missing_role_with_the_same_card() {
    let access = open_access();
    let names = ["limit", "unlimit", "reclaim", "myroom"];
    access
        .lock()
        .unwrap()
        .command_roles
        .extend(names.map(|name| (name.to_owned(), vec![7])));
    let runtime = limit_room_runtime(Trace::default(), access, Vec::new()).await;
    for name in names {
        let request = voice_interaction_as(Some(command_data(name, Vec::new())), None, MEMBER);
        let (_, reply) = handle_capture(&runtime, &request).await;
        assert_limit_embed(
            &reply.expect(name),
            two_bot_discord::brand::EmbedKind::Danger,
            "You do not have a role that may use this command here.",
        );
    }
}

fn room_members() -> Vec<VoiceMember> {
    vec![
        VoiceMember {
            member_id: MEMBER,
            channel_id: 500,
            bot: Some(false),
        },
        VoiceMember {
            member_id: 301,
            channel_id: 500,
            bot: Some(false),
        },
    ]
}

#[tokio::test]
async fn a_newer_gateway_update_survives_a_late_rest_completion() {
    let (live, store, mut http, trace) = owned_room();
    let gateway = live.clone();
    http.before_limit = Some(Arc::new(move || {
        gateway.upsert_channel(channel(500, 2, Some(CATEGORY)));
    }));
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, ack) = run_once(
        &mut worker,
        MEMBER,
        false,
        LimitCommand::Limit(LimitArg::Value(5)),
    )
    .await;
    assert_eq!(ack, Some(LimitAck::Applied));
    assert!(text.contains("limited to 5 people"), "{text}");
    {
        let live = worker.live.inner.read().unwrap();
        assert_eq!(live.channels.get(&500).unwrap().user_limit, Some(8));
    }
    let (text, ack) = run_once(
        &mut worker,
        MEMBER,
        false,
        LimitCommand::Limit(LimitArg::Value(5)),
    )
    .await;
    assert_eq!(ack, Some(LimitAck::Applied));
    assert!(text.contains("limited to 5 people"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:5", "limit:500:5"]);
}

#[tokio::test]
async fn a_transient_guard_loss_requeues_instead_of_retiring() {
    let (live, store, mut http, trace) = owned_room();
    let gateway = live.clone();
    http.before_limit = Some(Arc::new(move || {
        gateway.disconnect();
    }));
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let LimitReply::Queued { ack, .. } =
        worker.apply_limit(MEMBER, false, LimitCommand::Limit(LimitArg::Value(5)))
    else {
        panic!("the limit must queue");
    };
    assert!(worker.dispatch_one(0).await);
    assert_eq!(ack.await.ok(), Some(LimitAck::Delayed));
    assert!(limit_writes(&trace).is_empty());
    assert_eq!(worker.queue.pending_counts(GUILD), (1, 0));
    assert!(worker.failures().is_empty());
    Arc::get_mut(&mut worker.http)
        .expect("sole writer handle")
        .before_limit = None;
    worker.live.publish(snapshot(&[500], room_members()));
    assert!(worker.dispatch_one(0).await);
    assert_eq!(limit_writes(&trace), ["limit:500:5"]);
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
    let live = worker.live.inner.read().unwrap();
    assert_eq!(live.channels.get(&500).unwrap().user_limit, Some(5));
}

#[tokio::test]
async fn a_not_found_write_invalidates_the_cached_channel() {
    let (live, store, http, trace) = owned_room();
    http.limit_errors
        .lock()
        .unwrap()
        .push_back(RoomHttpError::NotFound);
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (text, ack) = run_once(
        &mut worker,
        MEMBER,
        false,
        LimitCommand::Limit(LimitArg::Value(3)),
    )
    .await;
    assert_eq!(ack, Some(LimitAck::Refused(RoomHttpError::NotFound)));
    assert!(text.contains("no longer exists"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:3"]);
    assert!(worker.failures().contains(&LifecycleFailure::Discord {
        channel_id: 500,
        error: RoomHttpError::NotFound,
    }));
    assert!(!worker
        .live
        .inner
        .read()
        .unwrap()
        .channels
        .contains_key(&500));
    let (text, ack) = run_once(
        &mut worker,
        MEMBER,
        false,
        LimitCommand::Limit(LimitArg::Value(8)),
    )
    .await;
    assert_eq!(ack, None);
    assert!(!text.contains("limited to 8"), "{text}");
    assert_eq!(limit_writes(&trace), ["limit:500:3"], "no second write");
}

#[tokio::test]
async fn a_delete_overtaking_a_queued_limit_settles_its_waiter() {
    let (live, store, http, trace) = owned_room();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    worker.live.set_empty_grace(Duration::ZERO);
    worker
        .live
        .voice_update_at(MEMBER, None, Some(false), 1_000);
    worker.live.voice_update_at(301, None, Some(false), 1_000);
    worker.reconcile();
    worker
        .live
        .voice_update_at(MEMBER, Some(500), Some(false), 2_000);
    let LimitReply::Queued { limit, ack } =
        worker.apply_limit(MEMBER, false, LimitCommand::Limit(LimitArg::Value(5)))
    else {
        panic!("the limit must queue behind the delete");
    };
    worker
        .live
        .voice_update_at(MEMBER, None, Some(false), 3_000);
    assert!(worker.dispatch_one(4_000).await, "the delete runs first");
    assert_eq!(ack.await.ok(), Some(LimitAck::Obsolete));
    assert!(worker.limit_acks.is_empty());
    assert_eq!(worker.queue.pending_counts(GUILD), (0, 0));
    assert_eq!(
        outcome_text(
            LimitCommand::Limit(LimitArg::Value(5)),
            limit,
            Some(LimitAck::Obsolete)
        ),
        "That room is gone or has changed, so nothing was changed."
    );
    assert!(limit_writes(&trace).is_empty());
}

/// Regression for #3284: time spent on a slow machine moved the retry later, so tests with a
/// paused clock failed at random. Members never saw it.
#[tokio::test(start_paused = true)]
async fn a_rate_limited_write_is_due_exactly_at_its_retry_time() {
    let (live, store, mut http, trace) = owned_room();
    http.before_limit = Some(Arc::new(|| std::thread::sleep(Duration::from_millis(20))));
    http.limit_errors
        .lock()
        .unwrap()
        .push_back(RoomHttpError::RateLimited {
            retry_after_ms: 1_500,
            global: false,
        });
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    worker.apply_limit(MEMBER, false, LimitCommand::Limit(LimitArg::Value(5)));
    for (now_ms, writes) in [(0, 1), (1_499, 1), (1_500, 2)] {
        worker.dispatch_one(now_ms).await;
        assert_eq!(limit_writes(&trace).len(), writes, "at {now_ms} ms");
    }
}

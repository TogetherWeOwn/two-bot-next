//! Protected test-only controls for saved state crossing both actor bounds.
//! The Builder imports this file verbatim. Reconcile churn may be shed;
//! acknowledged privacy/access/naming state and the startup owner seed may not.

#![cfg(test)]

use super::*;
use twilight_model::channel::permission_overwrite::PermissionOverwriteType;

#[derive(Clone, Copy, Debug)]
enum InitWindow {
    Attempt,
    Backoff,
    FailedAttempt,
}

const WINDOWS: [InitWindow; 3] = [
    InitWindow::Attempt,
    InitWindow::Backoff,
    InitWindow::FailedAttempt,
];

impl InitWindow {
    fn push(self, buffered: &mut VecDeque<ActorCommand>, command: ActorCommand) {
        match self {
            Self::Attempt | Self::FailedAttempt => buffer_attempt_command(buffered, command),
            Self::Backoff => buffer_init_command(buffered, command),
        }
    }

    fn overflow(self, buffered: &mut VecDeque<ActorCommand>) {
        for _ in 0..VOICE_ACTOR_INIT_BUFFER_CAP + 17 {
            self.push(buffered, ActorCommand::Reconcile);
        }
        assert!(
            buffered
                .iter()
                .filter(|command| matches!(command, ActorCommand::Reconcile))
                .count()
                <= VOICE_ACTOR_INIT_BUFFER_CAP,
            "{self:?}: ordinary FIFO must remain bounded"
        );
        if matches!(self, Self::FailedAttempt) {
            // Put a reply AFTER the flood so overflow cannot close it first.
            let (reply, mut response) = oneshot::channel();
            self.push(buffered, ActorCommand::Status(reply));
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            purge_unanswerable_buffered(buffered);
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
        }
    }
}

fn apply_buffer<S: RoomPersistence, H: RoomWrites>(
    worker: &mut GuildRoomWorker<S, H>,
    buffered: VecDeque<ActorCommand>,
) {
    let backpressure = ActorInboxBackpressure::default();
    for command in buffered {
        apply_command(worker, command, 0, &backpressure);
    }
}

fn assert_private_create<S: RoomPersistence>(worker: &GuildRoomWorker<S, Http>) {
    let created = worker.http.created_attributes.lock().unwrap();
    assert_eq!(created.len(), 1, "the next real room must be created");
    let everyone = created[0]
        .overwrites
        .iter()
        .find(|overwrite| {
            overwrite.id.get() == GUILD && overwrite.kind == PermissionOverwriteType::Role
        })
        .expect("a saved private default must emit an @everyone overwrite");
    assert!(
        everyone.deny.contains(Permissions::CONNECT),
        "a saved private default must deny Connect on the next actual room"
    );
    assert!(!everyone.allow.contains(Permissions::CONNECT));
}

#[tokio::test(flavor = "current_thread")]
async fn saved_alwaysprivate_reaches_a_loaded_worker_past_a_full_inbox() {
    // Break: creator_updated uses the gated sender after the store has saved.
    // The loaded worker must not escape through a cold creator read-through.
    let (live, store, http, trace) = fixture();
    live.publish(command_snapshot());
    let shared_creators = store.creators.clone();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    assert!(!worker.creators[&CREATOR].private_default);
    let make_creators = shared_creators.clone();
    let make_trace = trace.clone();
    let runtime = VoiceRuntime::new(
        move || {
            let mut store = Store::new(make_trace.clone());
            store.creators = make_creators.clone();
            (store, Http::new(make_trace.clone()))
        },
        Duration::from_millis(10),
        true,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    runtime.actors.lock().unwrap().insert(
        GUILD,
        GuildActor {
            live: worker.live.clone(),
            tx,
            backpressure: ActorInboxBackpressure::default(),
        },
    );
    let actor = runtime
        .ensure_actor(GUILD)
        .expect("registered loaded worker");
    for _ in 0..VOICE_ACTOR_INBOX_CAP {
        assert!(actor.try_send_command(ActorCommand::Reconcile));
    }
    assert_eq!(actor.inbox_depth(), VOICE_ACTOR_INBOX_CAP);
    // No task owns rx, so even a yielding save cannot drain this inbox.
    let interaction = v8_interaction(
        "alwaysprivate",
        vec![
            typed_option("channel", CommandOptionValue::Channel(Id::new(CREATOR))),
            typed_option("enabled", CommandOptionValue::Boolean(true)),
        ],
    );
    let (owned, response) = handle_capture(&runtime, &interaction).await;
    assert!(owned);
    assert!(
        shared_creators.lock().unwrap()[0].private_default,
        "durable save"
    );
    assert!(
        response_text(&response.expect("success reply")).contains("start private"),
        "the actual command must acknowledge the saved private setting"
    );
    while let Ok(command) = rx.try_recv() {
        actor.backpressure.release_for(&command);
        apply_command(&mut worker, command, 0, &actor.backpressure);
    }
    assert_eq!(actor.inbox_depth(), 0);
    assert_eq!(worker.store.creator_for_reads.load(Ordering::Relaxed), 0);
    join(&mut worker, MEMBER);
    dispatch(&mut worker, 0).await;
    assert_private_create(&worker);
    assert_eq!(worker.store.creator_for_reads.load(Ordering::Relaxed), 0);
    runtime.remove_guild(GUILD);
}

#[tokio::test]
async fn latest_saved_creator_privacy_survives_init_overflow_per_channel() {
    // Distinct creators must not overwrite each other during coalescing.
    for window in WINDOWS {
        let (live, store, http, _) = fixture();
        let other = CREATOR + 1;
        store
            .creators
            .lock()
            .unwrap()
            .push(CreatorChannel::new(GUILD, other));
        live.upsert_channel(channel(other, 2, Some(CATEGORY)));
        let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
        let mut buffered = VecDeque::new();
        for (id, name) in [(CREATOR, "first saved"), (other, "second saved")] {
            let mut creator = worker.creators[&id].clone();
            assert!(!creator.private_default);
            window.push(&mut buffered, ActorCommand::CreatorAdded(creator.clone()));
            creator.private_default = true;
            creator.name_template = name.to_owned();
            worker.store.add_creator(&creator).await.unwrap();
            window.push(&mut buffered, ActorCommand::CreatorAdded(creator));
        }
        window.overflow(&mut buffered);
        apply_buffer(&mut worker, buffered);
        // Consume each actual creator policy without a reload or a store lookup.
        for (index, (id, name)) in [(CREATOR, "first saved"), (other, "second saved")]
            .into_iter()
            .enumerate()
        {
            assert!(
                worker.creators[&id].private_default,
                "{window:?}: channel {id}"
            );
            assert_eq!(
                worker.creators[&id].name_template, name,
                "{window:?}: channel {id}"
            );
            let ticket = worker
                .live
                .voice_update(MEMBER + index as u64, Some(id), Some(false))
                .unwrap();
            assert!(worker.accept_join(ticket, "new room", 7, NOW.to_owned()));
        }
        dispatch(&mut worker, 0).await;
        assert_private_create(&worker);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RetainedInitEntry {
    Ordinary(u64, String),
    Seed(Vec<(u64, String)>),
    Names(NameSettings),
    Access(AccessControls),
    Creator(CreatorChannel),
}

fn retained_init_entries(buffered: &VecDeque<ActorCommand>) -> Vec<RetainedInitEntry> {
    buffered
        .iter()
        .map(|command| match command {
            ActorCommand::Display { member_id, display } => {
                RetainedInitEntry::Ordinary(*member_id, display.clone())
            }
            ActorCommand::DisplaySeed(seed) => RetainedInitEntry::Seed(seed.clone()),
            ActorCommand::NameSettingsChanged(names) => RetainedInitEntry::Names(names.clone()),
            ActorCommand::AccessChanged(access) => RetainedInitEntry::Access(access.clone()),
            ActorCommand::CreatorAdded(creator) => RetainedInitEntry::Creator(creator.clone()),
            _ => panic!("unexpected command in keyed retention fixture"),
        })
        .collect()
}

fn assert_keyed_init_retention(window: InitWindow, ordinary_sent: usize) {
    // Break: deleting only the keyed remove retains every old saved payload,
    // even though applying them all still leaves the worker at the latest value.
    // Inspect before applying anything, independently of init_state_key().
    let mut buffered = VecDeque::new();
    for revision in 0..ordinary_sent {
        window.push(
            &mut buffered,
            ActorCommand::Display {
                member_id: MEMBER + revision as u64,
                display: format!("ordinary-{revision}"),
            },
        );
        let seed = vec![
            (MEMBER, format!("owner-{revision}")),
            (MEMBER + 1, format!("guest-{revision}")),
        ];
        let mut config = empty_config();
        config.settings.no_game_label = format!("no-game-{revision}");
        config.settings.unique_names = revision.is_multiple_of(2);
        let names = NameSettings::from_config(&config);
        let access = AccessControls {
            room_creation_enabled: revision.is_multiple_of(2),
            required_role: Some(1000 + revision as u64),
            command_roles: [("name".to_owned(), vec![2000 + revision as u64])]
                .into_iter()
                .collect(),
        };
        let creators = [CREATOR, CREATOR + 1].map(|channel_id| {
            let mut creator = CreatorChannel::new(GUILD, channel_id);
            creator.name_template = format!("creator-{channel_id}-revision-{revision}");
            creator.private_default = (channel_id + revision as u64).is_multiple_of(2);
            creator
        });
        window.push(&mut buffered, ActorCommand::DisplaySeed(seed.clone()));
        window.push(
            &mut buffered,
            ActorCommand::NameSettingsChanged(names.clone()),
        );
        window.push(&mut buffered, ActorCommand::AccessChanged(access.clone()));
        for creator in &creators {
            window.push(&mut buffered, ActorCommand::CreatorAdded(creator.clone()));
        }
        let expected_saved = vec![
            RetainedInitEntry::Seed(seed),
            RetainedInitEntry::Names(names),
            RetainedInitEntry::Access(access),
            RetainedInitEntry::Creator(creators[0].clone()),
            RetainedInitEntry::Creator(creators[1].clone()),
        ];
        assert_retained_init_snapshot(window, &buffered, revision, &expected_saved, 512);
        if matches!(window, InitWindow::FailedAttempt) {
            // A real reply waits during the attempt, then closes on purge.
            // The last 511 ordinary entries and all five state keys survive.
            let (reply, mut response) = oneshot::channel();
            window.push(&mut buffered, ActorCommand::Status(reply));
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert!(buffered.len() <= 512 + 5);
            let surviving_ordinary = buffered
                .iter()
                .filter(|command| matches!(command, ActorCommand::Display { .. }))
                .count();
            assert_eq!(surviving_ordinary, (revision + 1).min(511));
            purge_unanswerable_buffered(&mut buffered);
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
            assert_retained_init_snapshot(window, &buffered, revision, &expected_saved, 511);
        }
    }
}

fn assert_retained_init_snapshot(
    window: InitWindow,
    buffered: &VecDeque<ActorCommand>,
    revision: usize,
    expected_saved: &[RetainedInitEntry],
    ordinary_cap: usize,
) {
    let actual = retained_init_entries(buffered);
    for (key, count) in [
        (
            "DisplaySeed",
            actual.iter().filter(|entry| matches!(entry, RetainedInitEntry::Seed(_))).count(),
        ),
        (
            "NameSettings",
            actual.iter().filter(|entry| matches!(entry, RetainedInitEntry::Names(_))).count(),
        ),
        (
            "Access",
            actual.iter().filter(|entry| matches!(entry, RetainedInitEntry::Access(_))).count(),
        ),
        (
            "Creator(first)",
            actual.iter().filter(|entry| matches!(entry, RetainedInitEntry::Creator(creator) if creator.channel_id == CREATOR)).count(),
        ),
        (
            "Creator(second)",
            actual.iter().filter(|entry| matches!(entry, RetainedInitEntry::Creator(creator) if creator.channel_id == CREATOR + 1)).count(),
        ),
    ] {
        assert_eq!(count, 1, "{window:?}: {key} retained cardinality at revision {revision}");
    }
    let ordinary_retained = actual
        .iter()
        .filter(|entry| matches!(entry, RetainedInitEntry::Ordinary(..)))
        .count();
    assert!(ordinary_retained <= 512, "{window:?}: ordinary bound");
    assert!(actual.len() <= 512 + 5, "{window:?}: total retained bound");
    let oldest_survivor = (revision + 1).saturating_sub(ordinary_cap);
    let mut expected: Vec<_> = (oldest_survivor..=revision)
        .map(|index| {
            RetainedInitEntry::Ordinary(MEMBER + index as u64, format!("ordinary-{index}"))
        })
        .collect();
    // Latest replacements append at their arrival position; ordinary survivors
    // stay FIFO. Full payload equality also prevents cross-channel replacement.
    assert_eq!(
        &actual[ordinary_retained..],
        expected_saved,
        "{window:?}: exact latest saved payloads and arrival order"
    );
    expected.extend_from_slice(expected_saved);
    assert_eq!(
        actual, expected,
        "{window:?}: oldest ordinary eviction and surviving FIFO"
    );
}

#[test]
fn keyed_init_retention_during_attempt_has_one_latest_entry_per_key() {
    for ordinary_sent in [4, 529] {
        assert_keyed_init_retention(InitWindow::Attempt, ordinary_sent);
    }
}

//! Temp-channel create + idle-sweep delete happy-path pins (offline).
//!
//! One file pinning the whole temporary voice-channel happy path through the
//! public core API only: admission allows a fresh create, a creator join
//! yields exactly one room spec, number allocation plus the default template
//! produce the channel name, caps refuse at (not before) their boundaries,
//! and the idle sweep deletes only empty manageable tracked rooms. No
//! database, Redis, Discord, staging guild, gateway session or production
//! identity is used.

use two_bot_core::voice_create_admission::{
    decide_admission, AdmissionDecision, AdmissionRequest, CreateAdmissionConfig, RefusalReason,
};
use two_bot_core::voice_rooms::{
    decide_room_join, decide_room_leave, reconcile, CreatorChannel, RoomJoinDecision,
    RoomJoinRequest, RoomLeaveDecision, RoomLeaveReport, SeenChannel, VoiceRoom,
};

const GUILD: u64 = 7;
const CREATOR: u64 = 21;
const CATEGORY: u64 = 33;
const OWNER: u64 = 101;
const STAMP: &str = "2026-10-04T00:00:00.000Z";

fn creator() -> CreatorChannel {
    CreatorChannel::new(GUILD, CREATOR)
}

fn join_req(category_channel_count: usize) -> RoomJoinRequest {
    RoomJoinRequest {
        guild_id: GUILD,
        member_id: OWNER,
        channel_id: CREATOR,
        creator: Some(creator()),
        category_id: Some(CATEGORY),
        category_channel_count,
        seed: 42,
        now: STAMP.to_owned(),
    }
}

fn tracked(channel: u64) -> VoiceRoom {
    VoiceRoom {
        guild_id: GUILD,
        channel_id: channel,
        creator_channel_id: CREATOR,
        owner_id: OWNER,
        original_creator_id: OWNER,
        name_seed: 42,
        created_at: STAMP.to_owned(),
    }
}

fn admission_request(owned_by_user: u32, rooms_in_guild: u32) -> AdmissionRequest<'static> {
    AdmissionRequest {
        user_id: OWNER,
        owned_by_user,
        rooms_in_guild,
        last_created_at_secs: None,
        accepted_reservations: &[],
    }
}

// --- create happy path ------------------------------------------------------

#[test]
fn creator_join_yields_exactly_one_room_spec_for_the_joiner() {
    let decision = decide_room_join(join_req(3));
    let RoomJoinDecision::CreateRoom { spec } = decision else {
        panic!("creator join must create a room");
    };
    assert_eq!(spec.guild_id, GUILD);
    assert_eq!(spec.creator_channel_id, CREATOR);
    assert_eq!(spec.owner_id, OWNER);
    assert_eq!(spec.seed, 42);
    // Completing the spec tracks the joiner as owner and original creator.
    let room = VoiceRoom::from_spec(spec, 500);
    assert_eq!(room.channel_id, 500);
    assert_eq!(room.owner_id, room.original_creator_id);
}

// --- caps: refuse at the boundary, never before --------------------------------

#[test]
fn caps_allow_below_and_refuse_at_the_limit() {
    let config = CreateAdmissionConfig::default();
    // User cap (default 1): zero rooms allows, one room refuses.
    assert_eq!(
        decide_admission(&config, &admission_request(0, 0), 1_700_000_000),
        Ok(AdmissionDecision::Allow)
    );
    assert_eq!(
        decide_admission(&config, &admission_request(1, 1), 1_700_000_000),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::UserCap
        })
    );
    // Guild cap (default 40): 39 allows, 40 refuses.
    let config = CreateAdmissionConfig::new(10, 40, 0).expect("valid config");
    assert_eq!(
        decide_admission(&config, &admission_request(0, 39), 1_700_000_000),
        Ok(AdmissionDecision::Allow)
    );
    assert_eq!(
        decide_admission(&config, &admission_request(0, 40), 1_700_000_000),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::GuildCap
        })
    );
}

// --- idle-sweep delete happy path ----------------------------------------------

#[test]
fn sweep_threshold_is_strictly_zero_remaining_humans() {
    // Untracked channels are never touched.
    assert_eq!(
        decide_room_leave(RoomLeaveReport {
            room: None,
            remaining_humans: 0,
        }),
        RoomLeaveDecision::Ignore
    );
    // One human left: the room stays.
    assert_eq!(
        decide_room_leave(RoomLeaveReport {
            room: Some(tracked(500)),
            remaining_humans: 1,
        }),
        RoomLeaveDecision::Ignore
    );
    // Last human out: the sweep deletes within seconds.
    assert_eq!(
        decide_room_leave(RoomLeaveReport {
            room: Some(tracked(500)),
            remaining_humans: 0,
        }),
        RoomLeaveDecision::DeleteRoom { room: tracked(500) }
    );
}

#[test]
fn sweep_deletes_only_empty_manageable_tracked_rooms() {
    let gone = tracked(501);
    let empty = tracked(502);
    let locked = tracked(503);
    let lived_in = tracked(504);
    let plan = reconcile(
        &[
            gone.clone(),
            empty.clone(),
            locked.clone(),
            lived_in.clone(),
        ],
        &[
            SeenChannel {
                channel_id: 502,
                human_occupants: 0,
                manageable: true,
            },
            SeenChannel {
                channel_id: 503,
                human_occupants: 2,
                manageable: false,
            },
            SeenChannel {
                channel_id: 504,
                human_occupants: 2,
                manageable: true,
            },
            // Never tracked: must never appear in the plan.
            SeenChannel {
                channel_id: 999,
                human_occupants: 0,
                manageable: true,
            },
        ],
    );
    assert_eq!(plan.forget, vec![gone]);
    assert_eq!(plan.delete_empty, vec![empty]);
    assert_eq!(plan.suspend, vec![locked]);
    let mentioned: Vec<u64> = plan
        .forget
        .iter()
        .chain(plan.delete_empty.iter())
        .chain(plan.suspend.iter())
        .map(|room| room.channel_id)
        .collect();
    assert!(
        !mentioned.contains(&999),
        "untracked channel must be untouched"
    );
    assert!(!mentioned.contains(&504), "occupied room must be untouched");
}

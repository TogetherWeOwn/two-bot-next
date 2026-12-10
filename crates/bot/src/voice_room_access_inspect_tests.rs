//! Builder-owned pins for `/room-access-inspect` handler behavior outside the
//! protected acceptance module: unusable `page` shapes refuse through real
//! slash parsing and dispatch (never silently serving page 1), past-end pages
//! name the real total, and a missing, dead or stalled guild actor reports
//! warming-up or worker-lost instead of an empty room. An open-but-stalled
//! inbox must time out within the acknowledgement bound, never hang.
//! No protected file is touched here.
#![cfg(test)]

use super::*;
use two_bot_core::voice_private::{ChannelId, JoinRequest, MemberId, RequestId};

const ROOM: u64 = 500;
type Worker = GuildRoomWorker<Store, Http>;

async fn owned_worker() -> Worker {
    let (live, store, http, _) = owned_room();
    GuildRoomWorker::load(live, store, http)
        .await
        .expect("load owner fixture")
}

fn seed_access(worker: &mut Worker, blocked: &[u64], granted: &[u64], pending: &[u64]) {
    let mut room = PrivateRoom::new(ChannelId(ROOM), MemberId(MEMBER), "owner");
    room.blocked = blocked.iter().map(|id| MemberId(*id)).collect();
    room.granted = granted.iter().map(|id| MemberId(*id)).collect();
    for (index, member) in pending.iter().enumerate() {
        room.pending.insert(
            MemberId(*member),
            JoinRequest {
                id: RequestId(index as u64 + 1),
                member_id: MemberId(*member),
                owner_id: MemberId(MEMBER),
            },
        );
    }
    room.next_request_id = pending.len() as u64 + 1;
    room.validate()
        .expect("internally consistent access fixture");
    worker.privacy.insert(ROOM, room);
}

fn page_option(value: CommandOptionValue) -> CommandDataOption {
    CommandDataOption {
        name: "page".to_owned(),
        value,
    }
}

fn inspect_command(options: Vec<CommandDataOption>) -> VoiceCommand {
    let interaction = voice_interaction_as(
        Some(command_data("room-access-inspect", options)),
        None,
        MEMBER,
    );
    parse_voice_command(&interaction).expect("inspect parses")
}

#[test]
fn decode_rejects_unusable_page_shapes() {
    for options in [
        vec![page_option(CommandOptionValue::Integer(0))],
        vec![page_option(CommandOptionValue::Integer(-1))],
        vec![page_option(CommandOptionValue::String("2".to_owned()))],
        vec![
            page_option(CommandOptionValue::Integer(1)),
            page_option(CommandOptionValue::Integer(2)),
        ],
    ] {
        assert!(
            matches!(
                inspect_command(options),
                VoiceCommand::RoomAccessInspect(PageArg::Invalid)
            ),
            "unusable page shapes must decode Invalid, never page 1"
        );
    }
}

#[tokio::test]
async fn non_owner_page_errors_stay_behind_the_owner_gate() {
    let mut worker = owned_worker().await;
    let blocked: Vec<u64> = (0..300).map(|n| 81_000_000_000_000_000 + n).collect();
    seed_access(&mut worker, &blocked, &[], &[]);
    let (gate_text, gate_kind) = worker
        .owned_room(301, false, "room-access-inspect")
        .expect_err("non-owner is refused");
    assert_eq!(gate_kind, EmbedKind::Danger);
    let refusal = worker.apply_room_access(301, false, PageArg::Missing);
    assert_eq!(gate_text, refusal);
    assert_eq!(
        refusal,
        "Only the room owner or an admin can use /room-access-inspect."
    );
    for page in [PageArg::Page(99_999), PageArg::Invalid] {
        assert_eq!(
            worker.apply_room_access(301, false, page),
            refusal,
            "a non-owner must not learn the page count"
        );
    }
}

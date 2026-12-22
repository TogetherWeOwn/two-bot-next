use super::*;
use crate::realtime_wire::{
    tests::{id, now},
    EventStatus, Permissions,
};

fn baseline() -> (Id, WireTime, Topics) {
    let (guild_id, room_id, user_id, event_id) = (id(100), id(200), id(300), id(400));
    let now = now();
    let topics = Topics {
        guild: Guild {
            owner_id: user_id,
            afk_channel_id: None,
        },
        channels: vec![Channel {
            id: room_id,
            name: "Test room".into(),
            kind: ChannelKind::Voice,
            parent_id: None,
            position: Some(1),
            overwrites: vec![],
        }],
        roles: vec![Role {
            id: guild_id,
            permissions: Permissions(1024),
        }],
        members: vec![Member {
            user_id,
            role_ids: vec![],
            nick: None,
            bot: false,
            pending: false,
        }],
        voice: vec![Voice {
            user_id,
            channel_id: room_id,
        }],
        events: vec![Event {
            id: event_id,
            channel_id: Some(room_id),
            status: EventStatus::Active,
            title: "Test event".into(),
            description: None,
            location: None,
            starts_at: now,
            ends_at: None,
        }],
    };
    (guild_id, now, topics)
}

#[test]
fn rejects_inconsistent_or_over_limit_snapshot_state() {
    let (guild_id, now, mut topics) = baseline();
    let room = topics.channels[0].clone();
    topics.channels.push(room.clone());
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_none());
    topics.channels.pop();

    topics.channels[0].parent_id = Some(room.id);
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_none());
    topics.channels[0].parent_id = None;
    topics.guild.afk_channel_id = Some(id(999));
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_none());
    topics.guild.afk_channel_id = Some(room.id);
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_some());

    topics.roles.clear();
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_none());
    topics.roles.extend((1..=251).map(|n| Role {
        id: id(n),
        permissions: Permissions(0),
    }));
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_none());
    topics.roles.pop();
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_some());
    topics.members[0].role_ids.push(id(999));
    assert!(encode_snapshot(guild_id, 2, now, &topics).is_none());
}

//! Guild-scoped projections of dispatches shared with other bot features.

use serde::Deserialize;
use twilight_cache_inmemory::InMemoryCache;
use twilight_gateway::Event;
use twilight_model::{
    gateway::payload::incoming::GuildCreate,
    id::{
        marker::{ChannelMarker, GuildMarker, MessageMarker, UserMarker},
        Id,
    },
    util::Timestamp,
};
use two_bot_cutover::{
    gateway_session::LifecycleCapture, guild_dispatch_capture::event_identity::EventIdentity,
};

use two_bot::channel_activity::Kind;

#[derive(Deserialize)]
struct MessageDispatch {
    d: MessageMetadata,
}

#[derive(Deserialize)]
struct MessageMetadata {
    guild_id: Id<GuildMarker>,
    channel_id: Id<ChannelMarker>,
    id: Id<MessageMarker>,
    author: Option<Author>,
    edited_timestamp: Option<Timestamp>,
}

#[derive(Deserialize)]
struct Author {
    id: Id<UserMarker>,
}

pub(crate) fn message(guild: Id<GuildMarker>, kind: Kind, text: &str) -> Option<LifecycleCapture> {
    let event_type = match kind {
        Kind::MessageUpdate => "MESSAGE_UPDATE",
        Kind::MessageDelete => "MESSAGE_DELETE",
        _ => return None,
    };
    let MessageDispatch { d } = serde_json::from_str(text).ok()?;
    if d.guild_id != guild {
        return None;
    }
    Some(LifecycleCapture {
        identity: EventIdentity::of_dispatch(event_type, text).map(Box::new),
        event_type,
        channel_id: Some(d.channel_id),
        message_id: Some(d.id),
        user_id: d.author.map(|author| author.id),
        message_edited: (kind == Kind::MessageUpdate).then_some(d.edited_timestamp.is_some()),
        edited_at_ms: d
            .edited_timestamp
            .map(|ts| ts.as_micros().div_euclid(1_000)),
        ..LifecycleCapture::default()
    })
}

pub(crate) fn attribute_message(
    row: &mut LifecycleCapture,
    cache: &InMemoryCache,
    guild: Id<GuildMarker>,
) {
    if row.user_id.is_none() {
        row.user_id = row.message_id.and_then(|id| {
            let message = cache.message(id)?;
            (message.guild_id() == Some(guild) && Some(message.channel_id()) == row.channel_id)
                .then(|| message.author())
        });
    }
}

/// Only hashes cross the gateway queue. Compute them before Twilight discards
/// unmodeled fields. Other collectors read their own dispatches directly.
#[derive(Default)]
pub(crate) struct Identities {
    pub single: Option<EventIdentity>,
    members: Vec<Option<EventIdentity>>,
}

impl Identities {
    pub fn read(kind: &str, text: &str) -> Self {
        let mut ids = Self::default();
        match kind {
            "THREAD_MEMBERS_UPDATE" => {
                ids.members = EventIdentity::thread_entries(text).unwrap_or_default()
            }
            "CHANNEL_CREATE"
            | "CHANNEL_UPDATE"
            | "CHANNEL_DELETE"
            | "GUILD_UPDATE"
            | "GUILD_SCHEDULED_EVENT_CREATE"
            | "GUILD_SCHEDULED_EVENT_UPDATE"
            | "GUILD_SCHEDULED_EVENT_DELETE"
            | "GUILD_SCHEDULED_EVENT_USER_ADD"
            | "GUILD_SCHEDULED_EVENT_USER_REMOVE"
            | "INVITE_CREATE"
            | "INVITE_DELETE"
            | "GUILD_MEMBER_ADD"
            | "GUILD_MEMBER_UPDATE"
            | "GUILD_MEMBER_REMOVE"
            | "PRESENCE_UPDATE"
            | "GUILD_ROLE_CREATE"
            | "GUILD_ROLE_UPDATE"
            | "GUILD_ROLE_DELETE"
            | "STAGE_INSTANCE_CREATE"
            | "STAGE_INSTANCE_UPDATE"
            | "STAGE_INSTANCE_DELETE"
            | "VOICE_STATE_UPDATE"
            | "THREAD_MEMBER_UPDATE" => {
                ids.single = EventIdentity::of_dispatch(kind, text);
            }
            _ => {}
        }
        ids
    }
}

pub(crate) fn dispatch(
    guild: Id<GuildMarker>,
    event: &Event,
    ids: Identities,
) -> Vec<LifecycleCapture> {
    if event.guild_id() != Some(guild) {
        return Vec::new();
    }
    let mut row = LifecycleCapture {
        event_type: event.kind().name().unwrap_or_default(),
        ..LifecycleCapture::default()
    };
    match event {
        Event::GuildCreate(event) if matches!(event.as_ref(), GuildCreate::Available(_)) => {}
        Event::GuildUpdate(_) => {}
        Event::GuildDelete(event) if event.unavailable != Some(true) => {}
        Event::ChannelCreate(event) => row.channel_id = Some(event.id),
        Event::ChannelUpdate(event) => row.channel_id = Some(event.id),
        Event::ChannelDelete(event) => row.channel_id = Some(event.id),
        Event::RoleCreate(event) => row.target_id = Some(event.role.id.to_string()),
        Event::RoleUpdate(event) => row.target_id = Some(event.role.id.to_string()),
        Event::RoleDelete(event) => row.target_id = Some(event.role_id.to_string()),
        Event::MemberAdd(event) => row.user_id = Some(event.user.id),
        Event::MemberRemove(event) => row.user_id = Some(event.user.id),
        Event::ThreadMemberUpdate(event) => {
            let Some((thread, user)) = event.id.zip(event.user_id) else {
                return Vec::new();
            };
            row.channel_id = Some(thread);
            row.thread_id = Some(thread);
            row.user_id = Some(user);
        }
        Event::ThreadMembersUpdate(event) => {
            // Pair before filtering so a missing user cannot shift the next identity.
            let added = event
                .added_members
                .iter()
                .map(|m| ("THREAD_MEMBER_ADD", m.user_id));
            let removed = event
                .removed_member_ids
                .iter()
                .map(|id| ("THREAD_MEMBER_REMOVE", Some(*id)));
            return added
                .chain(removed)
                .zip(ids.members.into_iter().chain(std::iter::repeat(None)))
                .filter_map(|((event_type, user), identity)| {
                    Some(LifecycleCapture {
                        event_type,
                        channel_id: Some(event.id),
                        thread_id: Some(event.id),
                        user_id: Some(user?),
                        identity: identity.map(Box::new),
                        ..LifecycleCapture::default()
                    })
                })
                .collect();
        }
        _ => return Vec::new(),
    }
    row.identity = ids.single.map(Box::new);
    vec![row]
}

#[cfg(test)]
#[path = "gateway_edit_capture_tests.rs"]
mod edit_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use twilight_model::gateway::payload::incoming::GuildDelete;
    use two_bot_core::gateway_session::GatewaySession;
    use two_bot_cutover::gateway_session::GatewaySessionStore;
    use two_bot_testsupport::TestDatabase;

    #[test]
    fn message_scope_and_edit_metadata() {
        let guild = Id::new(10);
        let input = json!({"d": {"guild_id": "10", "channel_id": "11", "id": "12",
            "author": {"id": "13", "username": "sentinel"}, "content": "sentinel",
            "edited_timestamp": "2026-11-30T00:01:02+00:00"}});
        let row = message(guild, Kind::MessageUpdate, &input.to_string()).expect("guild edit");
        assert_eq!(row.user_id, Some(Id::new(13)));
        assert!(row.edited_at_ms.is_some());
        assert!(!serde_json::to_string(&row)
            .expect("capture metadata")
            .contains("sentinel"));
        assert!(message(Id::new(20), Kind::MessageUpdate, &input.to_string()).is_none());

        let input = r#"{"d":{"guild_id":"10","channel_id":"11","id":"12"}}"#;
        let mut edit = message(guild, Kind::MessageUpdate, input).expect("guild partial update");
        attribute_message(&mut edit, &InMemoryCache::new(), guild);
        assert!(edit.edited_at_ms.is_none() && edit.user_id.is_none());
        let deletion = message(guild, Kind::MessageDelete, input).expect("guild delete");
        assert!(deletion.edited_at_ms.is_none());
        assert_eq!(deletion.message_id, Some(Id::new(12)));
        let dm = r#"{"d":{"channel_id":"11","id":"12"}}"#;
        assert!(message(guild, Kind::MessageDelete, dm).is_none());
    }

    #[test]
    fn guild_removal_capture_excludes_temporary_unavailability() {
        for unavailable in [false, true] {
            let payload = json!({"id": "10", "unavailable": unavailable});
            let event = Event::GuildDelete(serde_json::from_value(payload).expect("guild delete"));
            let expected = usize::from(!unavailable);
            assert_eq!(
                dispatch(Id::new(10), &event, Identities::default()).len(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn each_removal_of_the_bot_is_stored() {
        const GUILD: &str = "100000000000000001";
        let url =
            std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("test database");
        let server = include_str!("../tests/fixtures/voice_guild.json")
            .replace("\"100\"", &format!("\"{GUILD}\""));
        let removed: GuildDelete = serde_json::from_value(json!({"id": GUILD})).expect("removal");
        let deliveries = [
            (1, 0, Event::GuildDelete(removed.clone())),
            (
                2,
                30,
                Event::GuildCreate(serde_json::from_str(&server).expect("server")),
            ),
            (3, 60, Event::GuildDelete(removed)),
        ];
        let start = two_bot_core::funnel::now_millis_for_test();
        for (sequence, seconds, event) in deliveries {
            let session = GatewaySession {
                session_id: "one".into(),
                sequence,
                resume_url: "wss://gateway.discord.gg".into(),
                updated_at_ms: start + seconds * 1_000,
            };
            let rows = dispatch(
                event.guild_id().expect("server ID"),
                &event,
                Identities::default(),
            );
            GatewaySessionStore::new(db.pool().clone(), GUILD.into(), 0)
                .commit_dispatch_with_captures(&session, Default::default(), None, None, &rows)
                .await
                .expect("lifecycle commit");
        }
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT event_type FROM event_store ORDER BY id")
                .fetch_all(db.pool())
                .await
                .expect("stored events");
        db.close().await.expect("test database closed");
        assert_eq!(stored, ["GUILD_DELETE", "GUILD_CREATE", "GUILD_DELETE"]);
    }

    #[test]
    fn thread_deltas_have_one_erasable_row_per_member() {
        let input = include_str!("../tests/fixtures/gateway_lifecycle_members.json");
        let event = Event::ThreadMembersUpdate(serde_json::from_str(input).expect("thread delta"));
        let ids = Identities::read("THREAD_MEMBERS_UPDATE", &format!(r#"{{"d":{input}}}"#));
        let rows = dispatch(Id::new(10), &event, ids);
        assert!(rows.iter().all(|row| row.identity.is_some()));
        let members = rows.iter().map(|row| row.user_id.map(Id::get));
        assert!(members.eq([Some(12), Some(13), Some(14)]));
        assert_eq!(rows[0].event_type, "THREAD_MEMBER_ADD");
        assert_eq!(rows[2].event_type, "THREAD_MEMBER_REMOVE");
        assert!(rows.iter().all(|row| row.thread_id == Some(Id::new(11))));
        assert!(dispatch(Id::new(20), &event, Identities::default()).is_empty());
    }
}

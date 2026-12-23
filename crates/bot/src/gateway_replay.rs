//! What a start takes from Discord after an erasure, a restore or an import changed
//! the record without the bot.
//!
//! Discord sends everything that the bot missed, also what happened before that
//! change. An erased member would get back on record with it. Nothing that the bot
//! may use here says who was erased, so it passes over every event that names
//! somebody who is not on record. A leave, or anything else about the others, is
//! processed as usual.

use std::collections::HashSet;

use serde_json::Value;

pub(crate) struct LimitedReplay {
    pub(crate) on_record: HashSet<String>,
}

impl LimitedReplay {
    /// Whether everybody whom the event names is on record.
    pub(crate) fn takes(&self, packet: &str) -> bool {
        let Ok(packet) = serde_json::from_str::<Value>(packet) else {
            return false;
        };
        // It describes the server as it is now, and may call off its deletion.
        packet["t"] == "GUILD_CREATE" || !self.names_a_stranger("d", &packet["d"])
    }

    fn names_a_stranger(&self, key: &str, value: &Value) -> bool {
        match value {
            Value::String(id) => holds_a_person(key) && !self.on_record.contains(id),
            Value::Array(items) => items.iter().any(|item| self.names_a_stranger(key, item)),
            Value::Object(fields) => {
                let is_person = (key == "user" || fields.contains_key("username"))
                    && fields.get("bot") != Some(&Value::Bool(true));
                let person = fields.get("id").filter(|_| is_person);
                let target = fields.get("target_id").filter(|_| {
                    let action = fields.get("action_type").and_then(Value::as_u64);
                    action.is_some_and(acts_on_a_member)
                });
                [person, target]
                    .into_iter()
                    .flatten()
                    .any(|id| self.names_a_stranger("user_id", id))
                    || fields
                        .iter()
                        .any(|(key, value)| self.names_a_stranger(key, value))
            }
            _ => false,
        }
    }
}

fn holds_a_person(key: &str) -> bool {
    ["user_id", "author_id", "owner_id", "creator_id"]
        .iter()
        .any(|end| key.ends_with(end))
        || matches!(key, "user_ids" | "removed_member_ids")
}

/// Audit log actions whose target is a user.
/// <https://docs.discord.com/developers/resources/audit-log#audit-log-entry-object-audit-log-events>
fn acts_on_a_member(action: u64) -> bool {
    matches!(action, 20..=28 | 72 | 74 | 75 | 143..=146)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn takes(kind: &str, event: Value) -> bool {
        let replay = LimitedReplay {
            on_record: HashSet::from(["1".to_owned(), "2".to_owned()]),
        };
        replay.takes(&json!({"op": 0, "s": 7, "t": kind, "d": event}).to_string())
    }

    #[test]
    fn events_about_people_on_record_are_taken() {
        for (kind, event) in [
            (
                "GUILD_MEMBER_REMOVE",
                json!({"guild_id": "9", "user": {"id": "1", "username": "a"}}),
            ),
            (
                "MESSAGE_CREATE",
                json!({"id": "8", "channel_id": "7", "author": {"id": "1", "username": "a"},
                    "mentions": [{"id": "2", "username": "b"}]}),
            ),
            (
                "GUILD_AUDIT_LOG_ENTRY_CREATE",
                json!({"id": "8", "user_id": "1", "target_id": "2", "action_type": 20}),
            ),
            (
                "GUILD_AUDIT_LOG_ENTRY_CREATE",
                json!({"id": "8", "user_id": "1", "target_id": "7", "action_type": 10}),
            ),
            (
                "CHANNEL_CREATE",
                json!({"id": "7", "guild_id": "9", "name": "a"}),
            ),
            (
                "MESSAGE_DELETE",
                json!({"id": "8", "channel_id": "7", "guild_id": "9"}),
            ),
            ("GUILD_DELETE", json!({"id": "9"})),
            (
                "GUILD_MEMBER_ADD",
                json!({"guild_id": "9", "user": {"id": "3", "username": "c", "bot": true}}),
            ),
            (
                "GUILD_CREATE",
                json!({"id": "9", "owner_id": "3", "members": [{"user": {"id": "3", "username": "c"}}]}),
            ),
        ] {
            assert!(takes(kind, event.clone()), "{kind} {event}");
        }
    }

    #[test]
    fn events_that_name_anybody_else_are_passed_over() {
        for (kind, event) in [
            (
                "GUILD_MEMBER_ADD",
                json!({"guild_id": "9", "user": {"id": "3", "username": "c"}}),
            ),
            (
                "PRESENCE_UPDATE",
                json!({"guild_id": "9", "user": {"id": "3"}}),
            ),
            (
                "MESSAGE_CREATE",
                json!({"id": "8", "author": {"id": "1", "username": "a"},
                    "mentions": [{"id": "3", "username": "c"}]}),
            ),
            (
                "MESSAGE_CREATE",
                json!({"id": "8", "author": {"id": "1", "username": "a"},
                    "referenced_message": {"id": "6", "author": {"id": "3", "username": "c"}}}),
            ),
            (
                "VOICE_STATE_UPDATE",
                json!({"guild_id": "9", "user_id": "3"}),
            ),
            (
                "MESSAGE_REACTION_ADD",
                json!({"user_id": "1", "message_author_id": "3"}),
            ),
            ("THREAD_CREATE", json!({"id": "7", "owner_id": "3"})),
            (
                "THREAD_MEMBERS_UPDATE",
                json!({"id": "7", "added_members": [{"user_id": "3"}]}),
            ),
            (
                "THREAD_MEMBERS_UPDATE",
                json!({"id": "7", "removed_member_ids": ["1", "3"]}),
            ),
            (
                "GUILD_SCHEDULED_EVENT_CREATE",
                json!({"id": "7", "creator_id": "3"}),
            ),
            (
                "INVITE_CREATE",
                json!({"code": "x", "inviter": {"id": "3", "username": "c"}}),
            ),
            (
                "GUILD_AUDIT_LOG_ENTRY_CREATE",
                json!({"id": "8", "user_id": "1", "target_id": "3", "action_type": 22}),
            ),
        ] {
            assert!(!takes(kind, event.clone()), "{kind} {event}");
        }
    }
}

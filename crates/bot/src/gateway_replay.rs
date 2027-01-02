//! What a start takes from Discord after an erasure, a restore or an import changed
//! the record without the bot.
//!
//! Discord sends everything that the bot missed, also what happened before that
//! change. An erased member would get back on record with it. Nothing that the bot
//! may use here says who was erased, so it passes over every event that names
//! somebody who is not on record as a member. For a member who was erased and has
//! since returned, it also passes over any message sent at or before their erasure
//! cutoff in `steam_member_erasure_fences`. A leave, or anything else about the
//! others, is processed as usual. This lasts until the bot begins a new session, which
//! it does as soon as it is up to date.
//!
//! That includes somebody who opted out. Their opt-out outlives an erasure, so it does
//! not say that the bot may record them. Only their leave is taken, if it has to delete
//! their music.
//!
//! The server still needs its protection from what is passed over. So a raid alert
//! counts these joins, automod checks these messages and containment counts these
//! audit entries. They keep what they need in memory. Nobody who is not on record is
//! stored, logged or named to staff.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;
use twilight_gateway::Event;
use twilight_model::id::{marker::UserMarker, Id};
use two_bot_core::automod::AutomodFilter;
use two_bot_core::automod_runtime::{
    AutomodClaimLedger, AutomodMatch, DeliveryKey, LedgerClaim, MessageDelivery, MessageSubject,
    StoredOutcome, ViolationRecord,
};
use two_bot_core::automod_store::AutomodStore;
use two_bot_cutover::gateway_session::ReplayLimit;
use two_bot_discord::{AuditLogObservation, InviteSource};

use crate::automod_gateway::ProductionAutomod;
use crate::gateway::{GatewayPipeline, TYPED_DISPATCHES};

pub(crate) struct LimitedReplay {
    limit: Arc<ReplayLimit>,
    guild_id: String,
    /// A raid alert counts an account once.
    joined: HashSet<Id<UserMarker>>,
}

/// What the server's protection needs from a passed-over event.
pub(crate) enum Unrecorded {
    Join {
        guild_id: u64,
        joined_at_ms: i64,
    },
    Message {
        delivery: Box<MessageDelivery>,
        observed_at: String,
        /// True when the author returned after erasure and this message was sent
        /// at or before their erasure cutoff, so automod must keep it in memory.
        before_erasure: bool,
    },
    AuditEntry {
        entry: AuditLogObservation,
        executor_on_record: bool,
    },
}

impl LimitedReplay {
    pub(crate) fn new(limit: Arc<ReplayLimit>, guild_id: &str) -> Self {
        Self {
            limit,
            guild_id: guild_id.to_owned(),
            joined: HashSet::new(),
        }
    }

    /// Whether the bot may process the event as usual.
    pub(crate) fn takes(&self, packet: &str) -> bool {
        let Ok(packet) = serde_json::from_str::<Value>(packet) else {
            return false;
        };
        let event = &packet["d"];
        match packet["t"].as_str() {
            // It describes the server as it is now, and may call off its deletion.
            Some("GUILD_CREATE") => true,
            Some("GUILD_MEMBER_REMOVE") if self.owns_music(&event["user"]) => true,
            // Discord may leave out who wrote it.
            Some("MESSAGE_UPDATE")
                if event["author"].is_null()
                    || self.names_a_stranger("d", event)
                    || self.is_before_erasure(event, false) =>
            {
                false
            }
            Some("MESSAGE_CREATE")
                if self.names_a_stranger("d", event) || self.is_before_erasure(event, true) =>
            {
                false
            }
            _ => !self.names_a_stranger("d", event),
        }
    }

    pub(crate) fn pass_over(
        &mut self,
        packet: String,
        observed_at: &str,
        automod: bool,
    ) -> Result<Option<Unrecorded>, sqlx::Error> {
        let failed = || sqlx::Error::InvalidArgument("gateway dispatch parse failed".into());
        let fields: Value = serde_json::from_str(&packet).map_err(|_| failed())?;
        if fields["d"]["guild_id"] != self.guild_id {
            return Ok(None);
        }
        let before_erasure = match fields["t"].as_str() {
            Some("MESSAGE_CREATE") => self.is_before_erasure(&fields["d"], true),
            Some("MESSAGE_UPDATE") => self.is_before_erasure(&fields["d"], false),
            _ => false,
        };
        let message = |delivery| Unrecorded::Message {
            delivery: Box::new(delivery),
            observed_at: observed_at.to_owned(),
            before_erasure,
        };
        match fields["t"].as_str() {
            Some("GUILD_MEMBER_ADD" | "GUILD_AUDIT_LOG_ENTRY_CREATE") => {}
            Some("MESSAGE_CREATE") if automod => {}
            Some("MESSAGE_UPDATE") if automod => {
                let edit = crate::automod_gateway::partial_edit_received(&packet, observed_at);
                return Ok(edit.map(message));
            }
            _ => return Ok(None),
        }
        let event = twilight_gateway::parse(packet, TYPED_DISPATCHES)
            .map_err(|_| failed())?
            .map(Event::from);
        Ok(match event {
            Some(Event::MemberAdd(add)) => add
                .member
                .joined_at
                .map_or_else(
                    || two_bot_core::parse_iso_millis(observed_at),
                    |at| Some(at.as_micros().div_euclid(1000)),
                )
                .filter(|_| self.joined.insert(add.user.id))
                .map(|joined_at_ms| Unrecorded::Join {
                    guild_id: add.guild_id.get(),
                    joined_at_ms,
                }),
            Some(Event::GuildAuditLogEntryCreate(created)) => AuditLogObservation::new(&created)
                .map(|entry| Unrecorded::AuditEntry {
                    executor_on_record: entry
                        .executor_id
                        .is_some_and(|id| self.limit.on_record.contains(&id.to_string())),
                    entry,
                }),
            Some(event) => crate::automod_gateway::received_at_ms(observed_at)
                .and_then(|at| two_bot_discord::automod::event_to_automod(&event, at))
                .map(message),
            None => None,
        })
    }

    fn owns_music(&self, user: &Value) -> bool {
        let owners = &self.limit.music_owners;
        user["id"].as_str().is_some_and(|id| owners.contains(id))
    }

    fn is_before_erasure(&self, event: &Value, fail_closed_on_missing: bool) -> bool {
        let Some(cutoff_ms) = event["author"]["id"]
            .as_str()
            .and_then(|id| self.limit.erased_at.get(id))
        else {
            return false;
        };
        match event["timestamp"]
            .as_str()
            .and_then(two_bot_core::parse_iso_millis)
        {
            Some(sent_ms) => sent_ms <= *cutoff_ms,
            None => fail_closed_on_missing,
        }
    }

    fn names_a_stranger(&self, key: &str, value: &Value) -> bool {
        match value {
            Value::String(id) => holds_a_person(key) && !self.limit.on_record.contains(id),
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

impl Unrecorded {
    pub(crate) async fn protect<I: InviteSource>(
        self,
        pipeline: &GatewayPipeline<I>,
        automod: Option<(&ProductionAutomod, &UnrecordedLedger)>,
    ) {
        match self {
            Self::Join {
                guild_id,
                joined_at_ms,
            } => pipeline.observe_unrecorded_join(guild_id, joined_at_ms),
            Self::AuditEntry {
                entry,
                executor_on_record,
            } => pipeline.observe_unrecorded_audit_entry(entry, executor_on_record),
            Self::Message {
                delivery,
                observed_at,
                before_erasure,
            } => {
                if let Some((automod, ledger)) = automod {
                    if before_erasure {
                        let memory_only = MemoryOnlyLedger(ledger);
                        crate::automod_gateway::process_unrecorded(
                            automod,
                            &memory_only,
                            *delivery,
                            &observed_at,
                        )
                        .await;
                    } else {
                        crate::automod_gateway::process_unrecorded(
                            automod,
                            ledger,
                            *delivery,
                            &observed_at,
                        )
                        .await;
                    }
                }
            }
        }
    }
}

/// Automod's record of messages that name somebody who is not on record. It stores
/// only the violation of an author who is.
pub(crate) struct UnrecordedLedger {
    store: AutomodStore,
    limit: Arc<ReplayLimit>,
    /// The messages of everybody else that broke a rule.
    violations: Mutex<HashMap<String, HashSet<String>>>,
}

impl UnrecordedLedger {
    pub(crate) fn new(store: AutomodStore, limit: Arc<ReplayLimit>) -> Self {
        Self {
            store,
            limit,
            violations: Mutex::default(),
        }
    }

    fn record_in_memory(&self, subject: &MessageSubject) -> ViolationRecord {
        let mut violations = self
            .violations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let messages = violations.entry(subject.author_id.clone()).or_default();
        let inserted = messages.insert(subject.message_id.clone());
        ViolationRecord {
            count: messages.len() as u64,
            inserted,
        }
    }
}

/// View over [`UnrecordedLedger`] for a returned member's pre-erasure message:
/// keeps violations in memory and hides the message ID from logs.
struct MemoryOnlyLedger<'a>(&'a UnrecordedLedger);

impl AutomodClaimLedger for MemoryOnlyLedger<'_> {
    type Claim = ();
    type Error = sqlx::Error;

    async fn ledger_claim(&self, _: &DeliveryKey) -> Result<LedgerClaim<()>, sqlx::Error> {
        Ok(LedgerClaim::Acquired(()))
    }

    async fn ledger_preserve(&self, _: &(), _: &AutomodMatch) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    async fn ledger_mark_started(&self, _: &()) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    async fn ledger_complete(&self, _: &(), _: &StoredOutcome) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    async fn ledger_release(&self, _: &()) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    fn author_on_record(&self, _author_id: &str) -> bool {
        false
    }

    async fn ledger_record(
        &self,
        _: &(),
        subject: &MessageSubject,
        _: AutomodFilter,
        _: &str,
    ) -> Result<ViolationRecord, sqlx::Error> {
        Ok(self.0.record_in_memory(subject))
    }
}

impl AutomodClaimLedger for UnrecordedLedger {
    type Claim = ();
    type Error = sqlx::Error;

    async fn ledger_claim(&self, _key: &DeliveryKey) -> Result<LedgerClaim<()>, sqlx::Error> {
        Ok(LedgerClaim::Acquired(()))
    }

    async fn ledger_preserve(&self, _: &(), _: &AutomodMatch) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    async fn ledger_mark_started(&self, _: &()) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    async fn ledger_complete(&self, _: &(), _: &StoredOutcome) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    async fn ledger_release(&self, _: &()) -> Result<bool, sqlx::Error> {
        Ok(true)
    }

    fn author_on_record(&self, author_id: &str) -> bool {
        self.limit.on_record.contains(author_id)
    }

    async fn ledger_record(
        &self,
        _: &(),
        subject: &MessageSubject,
        filter: AutomodFilter,
        at_iso: &str,
    ) -> Result<ViolationRecord, sqlx::Error> {
        if self.author_on_record(&subject.author_id) {
            return self
                .store
                .record_unclaimed_violation(subject, filter, at_iso)
                .await;
        }
        Ok(self.record_in_memory(subject))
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

    /// "1" and "2" are on record. "4" opted out and has music.
    fn replay() -> LimitedReplay {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect();
        let limit = ReplayLimit {
            on_record: ids(&["1", "2"]),
            music_owners: ids(&["1", "4"]),
            erased_at: HashMap::new(),
        };
        LimitedReplay::new(Arc::new(limit), "9")
    }

    fn takes(kind: &str, event: Value) -> bool {
        replay().takes(&json!({"op": 0, "s": 7, "t": kind, "d": event}).to_string())
    }

    #[test]
    fn events_about_people_on_record_are_taken() {
        for (kind, event) in [
            (
                "GUILD_MEMBER_REMOVE",
                json!({"guild_id": "9", "user": {"id": "1", "username": "a"}}),
            ),
            (
                "GUILD_MEMBER_REMOVE",
                json!({"guild_id": "9", "user": {"id": "4", "username": "d"}}),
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
            (
                "MESSAGE_UPDATE",
                json!({"id": "8", "channel_id": "7", "guild_id": "9",
                    "author": {"id": "1", "username": "a"}}),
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
                "GUILD_MEMBER_ADD",
                json!({"guild_id": "9", "user": {"id": "4", "username": "d"}}),
            ),
            (
                "GUILD_MEMBER_REMOVE",
                json!({"guild_id": "9", "user": {"id": "3", "username": "c"}}),
            ),
            (
                "GUILD_AUDIT_LOG_ENTRY_CREATE",
                json!({"id": "8", "user_id": "1", "target_id": "4", "action_type": 20}),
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
                "MESSAGE_UPDATE",
                json!({"id": "8", "channel_id": "7", "guild_id": "9"}),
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

    const AT: &str = "2026-10-20T12:00:00.000Z";
    const AT_MS: i64 = 1_792_497_600_000;

    fn passed_over(replay: &mut LimitedReplay, kind: &str, event: Value) -> Option<Unrecorded> {
        let packet = json!({"op": 0, "s": 7, "t": kind, "d": event}).to_string();
        assert!(!replay.takes(&packet), "{packet}");
        replay.pass_over(packet, AT, true).unwrap()
    }

    #[test]
    fn a_raid_alert_counts_an_account_of_this_server_once() {
        let mut replay = replay();
        let mut join = |guild: &str, user: &str, joined_at: Value| {
            let event = json!({"guild_id": guild, "joined_at": joined_at, "roles": [],
                "deaf": false, "mute": false, "flags": 0, "pending": false,
                "user": {"id": user, "username": "a", "discriminator": "0"}});
            match passed_over(&mut replay, "GUILD_MEMBER_ADD", event) {
                Some(Unrecorded::Join {
                    guild_id: 9,
                    joined_at_ms,
                }) => Some(joined_at_ms - AT_MS),
                None => None,
                _ => panic!("a join"),
            }
        };
        let later = json!("2026-10-20T12:00:01.500000+00:00");
        assert_eq!(join("9", "3", later.clone()), Some(1500));
        assert_eq!(join("9", "3", later.clone()), None);
        assert_eq!(join("8", "4", later), None);
        assert_eq!(join("9", "4", Value::Null), Some(0));
    }

    #[test]
    fn an_audit_entry_says_whether_its_executor_is_on_record() {
        let entry = |user: Value| {
            json!({"id": "8", "guild_id": "9", "user_id": user, "target_id": "3",
                "action_type": 22})
        };
        for (user, on_record) in [
            (json!("1"), true),
            (json!("4"), false),
            (json!("5"), false),
            (Value::Null, false),
        ] {
            match passed_over(&mut replay(), "GUILD_AUDIT_LOG_ENTRY_CREATE", entry(user)) {
                Some(Unrecorded::AuditEntry {
                    entry,
                    executor_on_record,
                }) => {
                    assert_eq!(executor_on_record, on_record);
                    assert_eq!(entry.target_id, Some(3));
                }
                _ => panic!("an audit entry"),
            }
        }
    }

    #[test]
    fn only_automod_sees_a_message() {
        let message = |author: Value| {
            json!({"id": "8", "channel_id": "7", "guild_id": "9", "type": 0, "author": author,
                "timestamp": "2026-10-20T12:00:00.000000+00:00", "edited_timestamp": null, "content": "a", "tts": false,
                "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": [], "embeds": [], "pinned": false})
        };
        let stranger = json!({"id": "3", "username": "c", "discriminator": "0"});
        for (kind, event) in [
            ("MESSAGE_CREATE", message(stranger)),
            ("MESSAGE_UPDATE", message(Value::Null)),
        ] {
            let found = passed_over(&mut replay(), kind, event.clone());
            assert!(matches!(found, Some(Unrecorded::Message { .. })), "{kind}");
            let packet = json!({"op": 0, "s": 7, "t": kind, "d": event}).to_string();
            let without = replay().pass_over(packet, AT, false).unwrap();
            assert!(without.is_none(), "{kind}");
        }
        let voice = json!({"guild_id": "9", "user_id": "3"});
        assert!(passed_over(&mut replay(), "VOICE_STATE_UPDATE", voice).is_none());
    }

    #[test]
    fn a_returned_members_message_from_before_erasure_is_passed_over() {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect();
        let limit = ReplayLimit {
            on_record: ids(&["1", "2"]),
            music_owners: HashSet::new(),
            erased_at: HashMap::from([("1".to_owned(), AT_MS)]),
        };
        let mut replay = LimitedReplay::new(Arc::new(limit), "9");
        let message = |author: &str, timestamp: Value| {
            json!({"id": "8", "channel_id": "7", "guild_id": "9", "type": 0,
                "author": {"id": author, "username": "a", "discriminator": "0"},
                "timestamp": timestamp, "edited_timestamp": null, "content": "a", "tts": false,
                "mention_everyone": false, "mentions": [], "mention_roles": [],
                "attachments": [], "embeds": [], "pinned": false})
        };
        let packet =
            |event: &Value| json!({"op": 0, "s": 7, "t": "MESSAGE_CREATE", "d": event}).to_string();

        let before = message("1", json!("2026-10-20T11:59:59.999000+00:00"));
        let exact = message("1", json!("2026-10-20T12:00:00.000000+00:00"));
        let missing = message("1", Value::Null);
        let invalid = message("1", json!("not-a-timestamp"));
        let after = message("1", json!("2026-10-20T12:00:00.001000+00:00"));
        let other_before = message("2", json!("2026-10-20T11:00:00.000000+00:00"));

        for blocked in [&before, &exact, &missing, &invalid] {
            assert!(!replay.takes(&packet(blocked)), "{blocked}");
        }
        assert!(replay.takes(&packet(&after)), "{after}");
        assert!(replay.takes(&packet(&other_before)), "{other_before}");

        // Automod still checks the passed-over message in memory without recording it.
        assert!(matches!(
            replay.pass_over(packet(&before), AT, true).unwrap(),
            Some(Unrecorded::Message {
                before_erasure: true,
                ..
            })
        ));
        assert!(replay
            .pass_over(packet(&before), AT, false)
            .unwrap()
            .is_none());

        // Dated pre-erasure MESSAGE_UPDATE is passed over in memory; partial update
        // without a timestamp is not dropped solely because timestamp is absent.
        let update_packet =
            |event: &Value| json!({"op": 0, "s": 7, "t": "MESSAGE_UPDATE", "d": event}).to_string();
        let old_edit = message("1", json!("2026-10-20T11:59:59.999000+00:00"));
        assert!(!replay.takes(&update_packet(&old_edit)));
        assert!(matches!(
            replay
                .pass_over(update_packet(&old_edit), AT, true)
                .unwrap(),
            Some(Unrecorded::Message {
                before_erasure: true,
                ..
            })
        ));
        let partial_new_edit = json!({
            "id": "9", "channel_id": "7", "guild_id": "9",
            "author": {"id": "1", "username": "a", "discriminator": "0"},
            "edited_timestamp": "2026-10-20T12:00:01.000000+00:00",
            "content": "ok"
        });
        assert!(replay.takes(&update_packet(&partial_new_edit)));

        // A post-erasure message mentioning a stranger is NOT marked before_erasure.
        let mut after_with_stranger = after;
        after_with_stranger["mentions"] = json!([{"id": "3", "username": "c", "discriminator": "0", "avatar": null, "public_flags": 0}]);
        assert!(!replay.takes(&packet(&after_with_stranger)));
        assert!(matches!(
            replay
                .pass_over(packet(&after_with_stranger), AT, true)
                .unwrap(),
            Some(Unrecorded::Message {
                before_erasure: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn memory_only_ledger_never_persists_or_logs_returned_pre_erasure_author() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .expect("lazy pool");
        let limit = Arc::new(ReplayLimit {
            on_record: HashSet::from(["1".to_owned()]),
            music_owners: HashSet::new(),
            erased_at: HashMap::from([("1".to_owned(), AT_MS)]),
        });
        let ledger = UnrecordedLedger::new(AutomodStore::new(pool), limit);
        assert!(ledger.author_on_record("1"));

        let memory_only = MemoryOnlyLedger(&ledger);
        assert!(!memory_only.author_on_record("1"));

        let subject = MessageSubject {
            guild_id: "9".to_owned(),
            channel_id: "7".to_owned(),
            message_id: "8".to_owned(),
            author_id: "1".to_owned(),
        };
        let first = memory_only
            .ledger_record(&(), &subject, AutomodFilter::BadWords, AT)
            .await
            .expect("in-memory record");
        assert_eq!((first.count, first.inserted), (1, true));
        let dup = memory_only
            .ledger_record(&(), &subject, AutomodFilter::BadWords, AT)
            .await
            .expect("duplicate in-memory record");
        assert_eq!((dup.count, dup.inserted), (1, false));
        let second_subject = MessageSubject {
            message_id: "9".to_owned(),
            ..subject
        };
        let second = memory_only
            .ledger_record(&(), &second_subject, AutomodFilter::BadWords, AT)
            .await
            .expect("second in-memory record");
        assert_eq!((second.count, second.inserted), (2, true));
    }
}

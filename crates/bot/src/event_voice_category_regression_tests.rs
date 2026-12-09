#![cfg(test)]

use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;

const GUILD: Snowflake = 900;
const CATEGORY: Snowflake = 700;
const MOVED_CATEGORY: Snowflake = 701;
const NEW_CATEGORY: Snowflake = 702;
const EVENT: Snowflake = 800;

struct Reader(Mutex<VecDeque<Result<CategorySnapshot, RoomHttpError>>>);

impl Reader {
    fn new(script: impl IntoIterator<Item = Result<CategorySnapshot, RoomHttpError>>) -> Self {
        Self(Mutex::new(script.into_iter().collect()))
    }
}

impl CategoryReader for Reader {
    async fn category_grant(
        &self,
        guild: Snowflake,
        category: Snowflake,
    ) -> Result<CategorySnapshot, RoomHttpError> {
        assert_eq!(guild, GUILD);
        let result = self.0.lock().unwrap().pop_front().unwrap();
        if let Ok(snapshot) = result {
            assert_eq!(category, snapshot.id);
        }
        result
    }
}

#[derive(Default)]
struct Alerts(Mutex<Vec<StaffAlert>>);

impl StaffAlertSink for Alerts {
    fn send_staff_alert(&self, alert: StaffAlert) {
        self.0.lock().unwrap().push(alert);
    }
}

fn snapshot(permissions: Option<Permissions>) -> CategorySnapshot {
    CategorySnapshot {
        id: CATEGORY,
        bot_permissions: permissions,
        everyone_can_view: true,
    }
}

#[tokio::test]
async fn manage_channels_without_view_channel_is_denied() {
    // Removing VIEW_CHANNEL from required_category_grant must not make this Ready.
    let reader = Reader::new([Ok(snapshot(Some(
        Permissions::MANAGE_CHANNELS | Permissions::CONNECT,
    )))]);
    let mut gate = EventVoiceCategoryGate::new(Some(CATEGORY));
    assert_eq!(
        gate.preflight(&reader, &Alerts::default(), GUILD, Instant::now())
            .await,
        PreflightDecision::Waiting {
            reason: EventVoiceTbdReason::PermDenied,
        }
    );
}

struct Patcher(Mutex<Vec<(Snowflake, Snowflake)>>);

impl EventStatusPatcher for Patcher {
    async fn patch_event_completed(
        &self,
        guild: Snowflake,
        event: Snowflake,
    ) -> Result<(), RoomHttpError> {
        let mut calls = self.0.lock().unwrap();
        calls.push((guild, event));
        match calls.len() {
            1 => Err(RoomHttpError::AccessDenied),
            2 => Ok(()),
            _ => panic!("published patch must not call Discord again"),
        }
    }
}

#[tokio::test]
async fn completed_patch_preserves_guild_and_event_ids_on_retry() {
    // Swapping same-typed guild/event arguments must fail on the first call and retry.
    let patcher = Patcher(Mutex::new(Vec::new()));
    let mut patch = PendingCompletedPatch::for_event(GUILD, EVENT);
    let now = Instant::now();
    assert_eq!(
        patch.ensure_published(&patcher, now).await,
        PatchOutcome::QueuedForRetry
    );
    assert_eq!(*patcher.0.lock().unwrap(), vec![(900, 800)]);
    assert_eq!(
        patch
            .ensure_published(&patcher, now + EVENT_PATCH_RETRY_AFTER)
            .await,
        PatchOutcome::Published
    );
    assert_eq!(*patcher.0.lock().unwrap(), vec![(900, 800), (900, 800)]);
}

#[test]
fn reconfigure_discards_a_move_to_a_different_third_category() {
    // The moved parent and new configuration differ, exposing a stale cached move.
    let mut gate = EventVoiceCategoryGate::new(Some(CATEGORY));
    gate.note_mod_move(MOVED_CATEGORY, false);
    assert_eq!(gate.effective_category(), Some(MOVED_CATEGORY));
    assert!(gate.members_only_link());
    gate.reconfigure(Some(NEW_CATEGORY));
    assert_eq!(gate.configured(), Some(NEW_CATEGORY));
    assert_eq!(gate.effective_category(), Some(NEW_CATEGORY));
    assert_eq!(gate.create_parent(), Some(NEW_CATEGORY));
    assert!(!gate.members_only_link());
}

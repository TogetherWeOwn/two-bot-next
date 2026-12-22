use super::*;
use crate::activation::fixtures::LIVE_TOKEN;
use two_bot_core::backup::guild_config::{LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID as HOME};
use two_bot_core::router::MOD_PREFLIGHT_COMMAND;

const STAFF: u64 = 88;

fn invocation() -> Interaction {
    let mut event = from_member(
        slash(MOD_PREFLIGHT_COMMAND, Some(CHANNEL), Vec::new()),
        STAFF,
        Permissions::MODERATE_MEMBERS | Permissions::VIEW_CHANNEL | Permissions::USE_SLASH_COMMANDS,
    );
    event.application_id = Id::new(LIVE_BOT_APPLICATION_ID.parse().expect("application ID"));
    set_guild(&mut event, Some(Id::new(HOME.parse().expect("guild ID"))));
    event.channel.as_mut().expect("channel").guild_id = event.guild_id;
    event
}

#[tokio::test]
async fn expired_preflight_receipt_starts_no_callback_or_permission_reads() {
    let (mock, origin) = MockRest::start(vec![200]).await;
    let runtime = activation_runtime(HOME.parse().expect("guild ID"), LIVE_TOKEN, origin);
    let event = interaction_event(invocation());
    let expired = Instant::now()
        - Duration::from_millis(two_bot_discord::executor::RECEIPT_ADMISSION_BUDGET_MS);
    preview_callback_acceptance::dispatch_worker(|| {
        assert!(runtime.dispatch_received(&event, true, expired, "2026-01-01T00:00:00Z"));
    })
    .await
    .expect("expired preflight worker completed");

    assert_eq!(runtime.executor().requests(), 0);
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

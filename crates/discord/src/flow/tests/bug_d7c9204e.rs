use super::{in_interaction_flow, interaction};
use crate::{
    dispatch_interaction,
    executor::InteractionAck,
    test_clock::{advance, stall_watchdog, ClockHold, STALL_GRACE},
    test_wire::{MockRest, ScriptedResponse},
    ActionExecutor, DispatchOptions, InteractionReplyTransport,
};
use serde_json::json;
use tokio::time::{Duration, Instant};
use two_bot_core::{
    metrics::Metrics, router::replies::InteractionReply, FeatureGates, InteractionRouter,
    ModerationGates, RouterGates,
};

// Return the gateway's 150 ms receipt-to-callback bucket and Prometheus's 3 s ACK bucket.
async fn rank_buckets(before_callback: Duration, expected_misses: u64) -> (u64, u64) {
    let command = interaction(2, json!({"id": "5555", "name": "rank", "type": 1}));
    let gates = RouterGates::from_slices(
        command.guild_id.map(|id| id.get()),
        &FeatureGates::from_map(&Default::default()).unwrap(),
        &ModerationGates::from_map(&Default::default()).unwrap(),
        Default::default(),
    );
    let router = InteractionRouter::production_router(gates, true);
    let metrics: &'static Metrics = Box::leak(Box::default());
    let _clock = ClockHold::start().await;
    let (discord, gate) = MockRest::start_gated(
        vec![ScriptedResponse::status(204)],
        ScriptedResponse::json(200, json!({"id": "700"})),
    )
    .await;
    let executor = ActionExecutor::with_proxy("fixture".into(), Some(discord.origin())).unwrap();
    let transport = InteractionReplyTransport::new(&executor, &command);
    let ack = InteractionAck::new(&command, Instant::now(), metrics);
    advance(before_callback).await;
    let dispatch = Box::pin(dispatch_interaction(
        &router,
        &command,
        &transport,
        DispatchOptions::default(),
        |_, session| async move {
            session
                .defer(true)
                .await
                .map(|()| InteractionReply::new("Rank 1", true))
        },
    ));
    let flow = in_interaction_flow(&command, InteractionAck::track(ack, dispatch));
    stall_watchdog(STALL_GRACE, async {
        tokio::pin!(flow);
        tokio::select! {
            result = &mut flow => panic!("missing initial callback: {result:?}"),
            () = gate.wait_for_request() => {}
        }
        advance(Duration::from_millis(2850)).await;
        gate.release();
        assert!(flow.await.unwrap());
    })
    .await
    .unwrap();
    discord.shutdown().await;

    let scrape = metrics.render(None);
    let value = |series: &str| {
        scrape
            .lines()
            .find_map(|line| line.strip_prefix(series))
            .unwrap_or_else(|| panic!("missing series {series}"))
            .parse::<u64>()
            .unwrap()
    };
    assert_eq!(
        value(r#"two_bot_interaction_ack_seconds_count{kind="slash"} "#),
        1
    );
    assert_eq!(
        value(r#"two_bot_command_invocations_total{command="rank",outcome="missed_3s_deadline"} "#),
        expected_misses
    );
    let phases = metrics.interaction_ack_phases();
    let phase = phases
        .samples
        .iter()
        .find(|sample| sample.kind == "slash" && sample.phase == "receipt_to_callback")
        .unwrap();
    assert_eq!(phase.count, 1);
    let index = phases
        .bucket_upper_bounds_micros
        .iter()
        .position(|&bound| bound == 150_000)
        .unwrap();
    (
        phase.cumulative_counts[index],
        value(r#"two_bot_interaction_ack_seconds_bucket{kind="slash",le="3"} "#),
    )
}

#[tokio::test(start_paused = true)]
async fn control_buckets_include_a_callback_at_150_ms_and_confirmation_at_three_seconds() {
    assert_eq!(rank_buckets(Duration::from_millis(150), 0).await, (1, 1));
}

/// bug d7c9204e: Both buckets exclude observations one nanosecond past their limits.
#[tokio::test(start_paused = true)]
async fn bug_d7c9204e_both_buckets_exclude_observations_one_nanosecond_past_their_limits() {
    let buckets = rank_buckets(Duration::from_nanos(150_000_001), 1).await;
    assert_eq!(buckets, (0, 0), "bug d7c9204e");
}

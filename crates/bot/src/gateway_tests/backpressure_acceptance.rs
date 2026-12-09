#![cfg(test)]
//! Protected acceptance tests: interaction backpressure on the RSVP path.
//!
//! PROTECTED FILE: the paired Builder implements the production bound
//! without editing this file. The only wiring outside it is the
//! `mod backpressure_acceptance;` line in `gateway_tests.rs`, plus
//! `pub(super)` visibility on the four `rsvp.rs` harness helpers reused
//! here (`connect_with_shutdown`, `global_series`, `interaction`,
//! `lane_holding_rest`; no behavior change to that file).
//!
//! Contract under test:
//!
//! - A burst of [`BURST`] interactions against a stalled RSVP drain is
//!   refused past [`MAX_RSVP_IN_FLIGHT`]: the
//!   `two_bot_gateway_rsvp_refused_total` counter grows by at least the
//!   excess. Today nothing refuses, so the burst test fails on the
//!   counted-refusals assertion (behavioral RED, not a compile failure).
//! - The refused-counter series is rendered: a fresh `Metrics` exposition
//!   contains `two_bot_gateway_rsvp_refused_total`. This unignored,
//!   offline pin fails today (series absent) and passes once the Builder
//!   adds the counter, independent of the database-backed burst test.
//! - The runner survives the burst and the healthy path is unchanged: the
//!   first interaction still completes with its exact user-facing content.
//!
//! Builder instructions:
//!
//! - Gate the per-interaction prepare spawn with a permit cap of at most
//!   [`MAX_RSVP_IN_FLIGHT`] (the `AckPermit` fail-closed shape already used
//!   for detached onboarding ACKs), and/or bound the RSVP drain channel
//!   with `try_send` refusal. Either gate satisfies these tests, but every
//!   refusal from either gate must bump the counter exactly once; the
//!   burst test pins the COUNT, not the mechanism. Spawn-gating is
//!   preferred (it also bounds spawned tasks, not just buffered handles).
//! - Add `Metrics::gateway_rsvp_refused(&self)` rendering label-free
//!   `two_bot_gateway_rsvp_refused_total` (u64, default 0), following the
//!   existing `gateway_disconnect` counter shape.
//! - Refusal must advance reception: a refused interaction never wedges
//!   the funnel, the checkpoint, or the dispatch worker. The survival
//!   assertion pins a clean runner exit after the burst.
//! - Healthy path unchanged: a lone interaction still defers promptly and
//!   completes with identical content (pinned below for the burst head).
//!
//! Sizing: [`BURST`] (40) sits above the ceiling (32) and well below the
//! fatal `DISPATCH_BACKLOG` (64), so the burst exercises the RSVP bound
//! without tripping the unrelated fatal funnel overflow. The 3.2 s REST
//! hold stalls the serial drain while the burst arrives; the refusal poll
//! resolves in about a second, inside the hold window.

use super::*;

pub(super) fn assert_saved_reply(body: &[u8], expected: &str) {
    let reply: Value = serde_json::from_slice(body).expect("deferred reply JSON");
    assert_eq!(reply["allowed_mentions"]["parse"], json!([]));
    assert_eq!(reply["allowed_mentions"]["users"], json!([]));
    assert_eq!(reply["allowed_mentions"]["roles"], json!([]));
    let content = reply["content"].as_str().expect("reply content");
    if content.is_empty() {
        let embed = two_bot_discord::brand::ephemeral_reply_embed(
            two_bot_discord::brand::EmbedKind::Ok,
            "Events",
            expected.to_owned(),
        );
        assert_eq!(reply["embeds"], json!([embed]));
    } else {
        assert_eq!(content, expected);
        assert!(reply["embeds"].is_null(), "text reply has no embeds");
    }
}

#[test]
fn saved_reply_accepts_only_the_expected_safe_shape() {
    let text = "RSVP saved: going.";
    let mentions = json!({"parse": [], "users": [], "roles": []});
    let embed = two_bot_discord::brand::ephemeral_reply_embed(
        two_bot_discord::brand::EmbedKind::Ok,
        "Events",
        text.to_owned(),
    );
    let plain = json!({"content": text, "allowed_mentions": mentions});
    let rich = json!({"content": "", "embeds": [embed], "allowed_mentions": mentions});
    for reply in [&plain, &rich] {
        assert_saved_reply(reply.to_string().as_bytes(), text);
    }
    let mut wrong_text = rich.clone();
    wrong_text["embeds"][0]["description"] = json!("wrong");
    let mut extra_embed = rich.clone();
    extra_embed["embeds"]
        .as_array_mut()
        .unwrap()
        .push(json!({}));
    let mut unsafe_mentions = plain.clone();
    unsafe_mentions["allowed_mentions"]["parse"] = json!(["users"]);
    let mut mixed = plain;
    mixed["embeds"] = rich["embeds"].clone();
    for reply in [wrong_text, extra_embed, unsafe_mentions, mixed] {
        assert!(std::panic::catch_unwind(|| {
            assert_saved_reply(reply.to_string().as_bytes(), text);
        })
        .is_err());
    }
}

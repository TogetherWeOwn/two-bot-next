//! Hermetic acceptance cases for the pure room-create admission core.
//!
//! Every case pins legacy behavior from `TogetherWeOwn/two-bot@bffccf3e`
//! (`tempVoice/store.ts`, `tempVoice/service.ts`, `tempVoice/config.ts`):
//! the refusal order, the strict 60 s window, cooldown-0 disabling, burst
//! counting accepted reservations (never live rooms or the attempt itself),
//! the config bounds, and the stable codes plus legacy user-facing messages.

use two_bot_core::voice_create_admission::{
    decide_admission, AcceptedReservation, AdmissionDecision, AdmissionError, AdmissionRequest,
    CreateAdmissionConfig, RefusalReason, CREATE_BURST_PER_GUILD, CREATE_BURST_PER_USER,
};

const NOW: i64 = 1_700_000_000;
const USER: u64 = 7;
const OTHER: u64 = 9;

fn config() -> CreateAdmissionConfig {
    CreateAdmissionConfig::new(2, 4, 30).expect("valid fixture config")
}

fn request<'a>(
    owned_by_user: u32,
    rooms_in_guild: u32,
    last_created_at_secs: Option<i64>,
    accepted_reservations: &'a [AcceptedReservation],
) -> AdmissionRequest<'a> {
    AdmissionRequest {
        user_id: USER,
        owned_by_user,
        rooms_in_guild,
        last_created_at_secs,
        accepted_reservations,
    }
}

fn reservation(user_id: u64, age_secs: i64) -> AcceptedReservation {
    AcceptedReservation {
        user_id,
        created_at_secs: NOW - age_secs,
    }
}

#[test]
fn refusal_order_is_user_cap_guild_cap_cooldown_user_burst_guild_burst() {
    // Every gate tripped at once: the user cap wins.
    let history = vec![reservation(USER, 10); CREATE_BURST_PER_USER as usize];
    let history = fill_guild(history);
    assert_eq!(
        decide_admission(&config(), &request(2, 4, Some(NOW - 1), &history), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::UserCap
        })
    );
    // Guild cap beats the later gates.
    assert_eq!(
        decide_admission(&config(), &request(0, 4, Some(NOW - 1), &history), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::GuildCap
        })
    );
    // Cooldown beats both burst gates.
    assert_eq!(
        decide_admission(&config(), &request(0, 0, Some(NOW - 1), &history), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::Cooldown
        })
    );
    // User burst beats guild burst.
    assert_eq!(
        decide_admission(&config(), &request(0, 0, None, &history), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::UserBurst
        })
    );
    // Only the guild burst tripped.
    let guild_only = fill_guild(vec![reservation(USER, 10)]);
    assert_eq!(
        decide_admission(&config(), &request(0, 0, None, &guild_only), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::GuildBurst
        })
    );
}

/// Extend a per-user-burst history to exactly the guild burst limit with
/// reservations from another member.
fn fill_guild(mut history: Vec<AcceptedReservation>) -> Vec<AcceptedReservation> {
    while history.len() < CREATE_BURST_PER_GUILD as usize {
        history.push(reservation(OTHER, 10));
    }
    history
}

#[test]
fn caps_count_reservations_not_just_live_rooms() {
    // At the caps minus one the attempt is still allowed ...
    assert_eq!(
        decide_admission(&config(), &request(1, 3, None, &[]), NOW),
        Ok(AdmissionDecision::Allow)
    );
    // ... and equality refuses, since the cap is a live-plus-reserved count.
    assert_eq!(
        decide_admission(&config(), &request(2, 0, None, &[]), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::UserCap
        })
    );
    assert_eq!(
        decide_admission(&config(), &request(0, 4, None, &[]), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::GuildCap
        })
    );
}

#[test]
fn cooldown_boundary_is_exact_and_zero_disables() {
    // Waiting exactly the cooldown passes; one second less refuses.
    assert_eq!(
        decide_admission(&config(), &request(0, 0, Some(NOW - 30), &[]), NOW),
        Ok(AdmissionDecision::Allow)
    );
    assert_eq!(
        decide_admission(&config(), &request(0, 0, Some(NOW - 29), &[]), NOW),
        Ok(AdmissionDecision::Deny {
            reason: RefusalReason::Cooldown
        })
    );
    // A member with no previous create is never throttled.
    assert_eq!(
        decide_admission(&config(), &request(0, 0, None, &[]), NOW),
        Ok(AdmissionDecision::Allow)
    );
    // Cooldown 0 disables the check even for a create one second ago.
    let no_cooldown = CreateAdmissionConfig::new(2, 4, 0).expect("cooldown 0 is valid");
    assert_eq!(
        decide_admission(&no_cooldown, &request(0, 0, Some(NOW - 1), &[]), NOW),
        Ok(AdmissionDecision::Allow)
    );
}

#[test]
fn zero_user_id_is_refused() {
    let mut bad = request(0, 0, None, &[]);
    bad.user_id = 0;
    assert_eq!(
        decide_admission(&config(), &bad, NOW),
        Err(AdmissionError::InvalidUserId)
    );
}

// ---- display pins ----

//! Hermetic V10 logging-channel resolution acceptance cases.

use two_bot_core::voice_logging::{
    parse_detail_level, resolve_log_target, DetailLevel, LogTarget, LoggingCandidates,
    LoggingError, MAX_LEVEL_ECHO_CHARS,
};

fn candidates(
    system: Option<u64>,
    dm: Option<u64>,
    dm_reachable: bool,
    creator: Option<u64>,
    setup: Option<u64>,
) -> LoggingCandidates {
    LoggingCandidates {
        system_channel_id: system,
        dm_user_id: dm,
        dm_reachable,
        creator_channel_id: creator,
        setup_user_id: setup,
    }
}

#[test]
fn targets_fall_back_in_order() {
    // Everything works: system channel wins, carrying the setup user mention.
    assert_eq!(
        resolve_log_target(candidates(Some(11), Some(22), true, Some(33), Some(44))),
        Some(LogTarget::SystemChannel {
            channel_id: 11,
            mention_user_id: Some(44),
        })
    );
    // No system channel: DM wins.
    assert_eq!(
        resolve_log_target(candidates(None, Some(22), true, Some(33), Some(44))),
        Some(LogTarget::DirectMessage { user_id: 22 })
    );
    // DM unreachable: creator chat wins.
    assert_eq!(
        resolve_log_target(candidates(None, Some(22), false, Some(33), Some(44))),
        Some(LogTarget::CreatorChat { channel_id: 33 })
    );
    // Nothing works: None.
    assert_eq!(
        resolve_log_target(candidates(None, Some(22), false, None, Some(44))),
        None
    );
    assert_eq!(
        resolve_log_target(candidates(None, None, true, None, None)),
        None
    );
}

#[test]
fn unknown_level_refused_fail_closed() {
    assert_eq!(parse_detail_level("off"), Ok(DetailLevel::Off));
    assert_eq!(parse_detail_level(" Brief "), Ok(DetailLevel::Brief));
    assert_eq!(parse_detail_level("FULL"), Ok(DetailLevel::Full));
    for raw in ["", "verbose", "everything", "offf"] {
        let Err(LoggingError::UnknownLevel { value }) = parse_detail_level(raw) else {
            panic!("{raw:?} must be refused");
        };
        assert!(value.chars().count() <= MAX_LEVEL_ECHO_CHARS);
    }
    // Long junk is truncated, never echoed in full.
    let Err(LoggingError::UnknownLevel { value }) = parse_detail_level(&"x".repeat(200)) else {
        panic!("long level must be refused");
    };
    assert_eq!(value.chars().count(), MAX_LEVEL_ECHO_CHARS);
}

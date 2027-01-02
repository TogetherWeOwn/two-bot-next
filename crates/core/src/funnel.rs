//! Funnel event vocabulary and row identity (port of two-bot `src/core/events.ts`).
//!
//! Every string literal here matches the legacy TypeScript source exactly:
//! event types, source prefixes (`invite:`, `ambiguous:`, `channel:`, `job:`,
//! `backfill:`, `web:one_click`), and the idempotency-key formats. The
//! replay test (`crates/core/tests/funnel_replay.rs`) pins this parity
//! against rows produced by the real legacy handlers.

#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

use serde::{Deserialize, Serialize};

/// Discord snowflake IDs. Legacy stores them as text; the core keeps raw u64
/// and formats at the store boundary (S6 persists them as TEXT).
pub type Snowflake = u64;

/// The funnel event vocabulary: the only event types the dashboard may report.
/// Order and spelling mirror legacy `EVENT_TYPES` (two-bot `src/core/events.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventType {
    #[serde(rename = "invite_click")]
    InviteClick,
    #[serde(rename = "member_join")]
    MemberJoin,
    #[serde(rename = "gate_cleared")]
    GateCleared,
    #[serde(rename = "onboarding_prompted")]
    OnboardingPrompted,
    #[serde(rename = "game_roles_selected")]
    GameRolesSelected,
    #[serde(rename = "channel_routed")]
    ChannelRouted,
    #[serde(rename = "first_message")]
    FirstMessage,
    #[serde(rename = "second_message")]
    SecondMessage,
    #[serde(rename = "third_message")]
    ThirdMessage,
    #[serde(rename = "first_voice_session")]
    FirstVoiceSession,
    #[serde(rename = "voice_session_start")]
    VoiceSessionStart,
    #[serde(rename = "voice_session_end")]
    VoiceSessionEnd,
    #[serde(rename = "member_inactive")]
    MemberInactive,
    #[serde(rename = "member_leave")]
    MemberLeave,
}

impl EventType {
    /// Legacy wire string (also the `event_type` column value).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InviteClick => "invite_click",
            Self::MemberJoin => "member_join",
            Self::GateCleared => "gate_cleared",
            Self::OnboardingPrompted => "onboarding_prompted",
            Self::GameRolesSelected => "game_roles_selected",
            Self::ChannelRouted => "channel_routed",
            Self::FirstMessage => "first_message",
            Self::SecondMessage => "second_message",
            Self::ThirdMessage => "third_message",
            Self::FirstVoiceSession => "first_voice_session",
            Self::VoiceSessionStart => "voice_session_start",
            Self::VoiceSessionEnd => "voice_session_end",
            Self::MemberInactive => "member_inactive",
            Self::MemberLeave => "member_leave",
        }
    }

    /// Parse a legacy wire string (also the `event_type` column value) back
    /// into its variant. `None` for anything else: the durable read model
    /// fails closed on unknown strings rather than projecting a guess.
    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "invite_click" => Some(Self::InviteClick),
            "member_join" => Some(Self::MemberJoin),
            "gate_cleared" => Some(Self::GateCleared),
            "onboarding_prompted" => Some(Self::OnboardingPrompted),
            "game_roles_selected" => Some(Self::GameRolesSelected),
            "channel_routed" => Some(Self::ChannelRouted),
            "first_message" => Some(Self::FirstMessage),
            "second_message" => Some(Self::SecondMessage),
            "third_message" => Some(Self::ThirdMessage),
            "first_voice_session" => Some(Self::FirstVoiceSession),
            "voice_session_start" => Some(Self::VoiceSessionStart),
            "voice_session_end" => Some(Self::VoiceSessionEnd),
            "member_inactive" => Some(Self::MemberInactive),
            "member_leave" => Some(Self::MemberLeave),
            _ => None,
        }
    }
}

/// The message milestones in ladder order. A member's Nth message fills the
/// lowest empty rung; `second_message` exists only so the third is
/// identifiable (legacy `MESSAGE_RUNGS`).
pub const MESSAGE_RUNGS: [EventType; 3] = [
    EventType::FirstMessage,
    EventType::SecondMessage,
    EventType::ThirdMessage,
];

/// A member's earliest messages, one slot per rung of [`MESSAGE_RUNGS`].
pub type MessageLadder = [Option<FunnelEvent>; MESSAGE_RUNGS.len()];

/// Put a message where its time belongs. Later messages move up a rung and the
/// fourth falls off, so a rung only ever moves to an earlier message and the
/// order in which messages arrive does not matter. Returns false for a message
/// that is already on the ladder and for one later than a full ladder.
pub fn place_message(ladder: &mut MessageLadder, message: FunnelEvent) -> bool {
    let sent = parse_iso_millis(&message.occurred_at);
    if ladder
        .iter()
        .flatten()
        .any(|held| parse_iso_millis(&held.occurred_at) == sent)
    {
        return false;
    }
    let mut moving = message;
    let mut placed = false;
    for (slot, rung) in ladder.iter_mut().zip(MESSAGE_RUNGS) {
        match slot {
            Some(held)
                if parse_iso_millis(&held.occurred_at) < parse_iso_millis(&moving.occurred_at) => {}
            Some(held) => {
                moving.event_type = rung;
                std::mem::swap(held, &mut moving);
                placed = true;
            }
            None => {
                moving.event_type = rung;
                *slot = Some(moving);
                return true;
            }
        }
    }
    placed
}

/// One funnel row. `occurred_at` is always set by the emitter (ISO-8601 UTC),
/// never by the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunnelEvent {
    pub guild_id: Snowflake,
    /// `None` only for `invite_click` (anonymous until a join links it).
    pub member_id: Option<Snowflake>,
    pub event_type: EventType,
    pub occurred_at: String,
    /// Attribution: `invite:CODE`, `vanity`, `ambiguous:a+b`, `unknown`,
    /// `channel:<id>`, `gateway`, `job:inactivity`, `backfill:*`, `web:one_click`.
    pub source: String,
    pub metadata: Option<serde_json::Value>,
    /// Per-request random bytes, set only by the invite-click redirect so two
    /// same-millisecond anonymous clicks do not collapse into one row.
    pub dedupe_token: Option<String>,
}

/// Repeatable event types: told apart by member + time (+ channel for voice
/// boundaries, + token for clicks). Everything else is once-per-member.
/// Mirrors legacy `idempotencyKey()`.
fn is_repeatable(t: EventType) -> bool {
    matches!(
        t,
        EventType::InviteClick
            | EventType::MemberJoin
            | EventType::MemberInactive
            | EventType::MemberLeave
            | EventType::GameRolesSelected
            | EventType::ChannelRouted
            | EventType::VoiceSessionStart
            | EventType::VoiceSessionEnd
    )
}

/// Stable key making event writes idempotent. Format is byte-identical to
/// legacy: voice boundaries carry their channel so a same-tick move end/start
/// pair does not collapse (TOG-5981).
#[must_use]
pub fn idempotency_key(e: &FunnelEvent) -> String {
    if is_repeatable(e.event_type) {
        let token = e
            .dedupe_token
            .as_deref()
            .map_or_else(String::new, |t| format!(":{t}"));
        let channel = match e.event_type {
            EventType::VoiceSessionStart | EventType::VoiceSessionEnd => {
                format!(":{}", e.source)
            }
            _ => String::new(),
        };
        let member = e
            .member_id
            .map_or_else(|| "anon".to_owned(), |m| m.to_string());
        format!(
            "{}:{}:{}:{}{}{}",
            e.guild_id,
            member,
            e.event_type.as_str(),
            e.occurred_at,
            channel,
            token
        )
    } else {
        format!(
            "{}:{}:{}",
            e.guild_id,
            e.member_id
                .map_or_else(|| "anon".to_owned(), |m| m.to_string()),
            e.event_type.as_str()
        )
    }
}

/// Whether a `gate_cleared` row may feed time-to-clear arithmetic (TOG-6474).
/// Backfilled clearings say THAT a member is through, never WHEN: either the
/// `backfill:` source prefix or `metadata.timestampIsJoinTime` disqualifies.
/// Counting them stays fine; only time arithmetic must exclude them.
#[must_use]
pub fn is_measurable_gate_clearing(source: &str, metadata: Option<&serde_json::Value>) -> bool {
    if source.starts_with("backfill:") {
        return false;
    }
    if metadata
        .and_then(|m| m.get("timestampIsJoinTime"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return false;
    }
    true
}

/// Current time as `YYYY-MM-DDTHH:MM:SS.sssZ` (millis, like `toISOString()`).
#[must_use]
pub fn now_iso() -> String {
    format_iso_millis(now_millis())
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Current epoch millis for the injectable test clock in `expected_joins`.
#[doc(hidden)]
pub fn now_millis_for_test() -> i64 {
    now_millis()
}

/// Format epoch millis as `YYYY-MM-DDTHH:MM:SS.sssZ`.
#[must_use]
pub fn format_iso_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (y, mo, d, h, mi, s) = civil_from_secs(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.frac](Z|±hh:mm)` to epoch millis.
/// Returns `None` for garbage (legacy `Date.parse` NaN path, TOG-7512).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn parse_iso_millis(s: &str) -> Option<i64> {
    let t = s.trim();
    let (date, rest) = t.split_once('T').or_else(|| t.split_once('t'))?;
    let (y, mo, d) = parse_date(date)?;
    let (time_part, offset_secs) = if let Some(core) = rest.strip_suffix(['Z', 'z']) {
        (core, 0_i64)
    } else {
        let mut idx = None;
        for (i, c) in rest.char_indices().skip(8) {
            if c == '+' || c == '-' {
                idx = Some(i);
            }
        }
        let (core, zone) = rest.split_at(idx?);
        (core, parse_zone(zone)?)
    };
    let (h, mi, sec, millis) = parse_time(time_part)?;
    let days = days_from_civil(y, mo, d)?;
    let secs = days * 86_400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(sec);
    Some((secs - offset_secs) * 1000 + i64::from(millis))
}

fn parse_date(s: &str) -> Option<(i64, u32, u32)> {
    let mut parts = s.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let mo: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, mo, d))
}

fn parse_time(s: &str) -> Option<(u32, u32, u32, u32)> {
    let mut parts = s.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let mi: u32 = parts.next()?.parse().ok()?;
    let (sec_part, frac) = match parts.next()? {
        with_frac if with_frac.contains(['.', ',']) => {
            let mut it = with_frac.split(['.', ',']);
            (it.next()?, Some(it.next().unwrap_or("")))
        }
        whole => (whole, None),
    };
    if parts.next().is_some() || h > 23 || mi > 59 {
        return None;
    }
    let sec: u32 = sec_part.parse().ok()?;
    if sec > 60 {
        return None;
    }
    let millis = match frac {
        None => 0,
        Some(f) => {
            if f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let padded = format!("{f:0<3}");
            padded[..3].parse().ok()?
        }
    };
    Some((h, mi, sec, millis))
}

fn parse_zone(s: &str) -> Option<i64> {
    let (sign, rest) = match s.strip_prefix('+') {
        Some(r) => (1_i64, r),
        None => (-1, s.strip_prefix('-')?),
    };
    if !rest.bytes().all(|b| b.is_ascii_digit() || b == b':') {
        return None;
    }
    let (hh, mm): (i64, i64) = match rest.len() {
        2 => (rest.parse().ok()?, 0),
        4 => (rest[..2].parse().ok()?, rest[2..].parse().ok()?),
        5 if rest.as_bytes().get(2) == Some(&b':') => {
            (rest[..2].parse().ok()?, rest[3..].parse().ok()?)
        }
        _ => return None,
    };
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm). `None` if out of range.
fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    if y.unsigned_abs() > 300_000 {
        return None;
    }
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let mp = (i64::from(m) + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    if days.abs() > 73_000_000 {
        return None;
    }
    Some(days)
}

/// Inverse of `days_from_civil`: (year, month, day, hour, min, sec).
fn civil_from_secs(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    #[allow(clippy::cast_possible_truncation)]
    let (h, mi, s) = (
        (sod / 3600) as u32,
        ((sod % 3600) / 60) as u32,
        (sod % 60) as u32,
    );
    (year, m, d, h, mi, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_stored_event_name_reads_back() {
        for kind in [
            EventType::InviteClick,
            EventType::MemberJoin,
            EventType::GateCleared,
            EventType::OnboardingPrompted,
            EventType::GameRolesSelected,
            EventType::ChannelRouted,
            EventType::FirstMessage,
            EventType::SecondMessage,
            EventType::ThirdMessage,
            EventType::FirstVoiceSession,
            EventType::VoiceSessionStart,
            EventType::VoiceSessionEnd,
            EventType::MemberInactive,
            EventType::MemberLeave,
        ] {
            assert_eq!(EventType::from_wire(kind.as_str()), Some(kind));
        }
        assert_eq!(EventType::from_wire("not_an_event"), None);
    }

    #[test]
    fn repeatable_key_carries_time_and_voice_channel() {
        let e = FunnelEvent {
            guild_id: 1,
            member_id: Some(2),
            event_type: EventType::VoiceSessionEnd,
            occurred_at: "2026-09-20T12:00:00.000Z".to_owned(),
            source: "channel:10".to_owned(),
            metadata: None,
            dedupe_token: None,
        };
        assert_eq!(
            idempotency_key(&e),
            "1:2:voice_session_end:2026-09-20T12:00:00.000Z:channel:10"
        );
    }

    #[test]
    fn backfill_gate_clearing_not_measurable() {
        assert!(!is_measurable_gate_clearing("backfill:member_list", None));
        assert!(!is_measurable_gate_clearing(
            "gateway",
            Some(&serde_json::json!({"timestampIsJoinTime": true}))
        ));
        assert!(is_measurable_gate_clearing("gateway", None));
    }

    #[test]
    fn multibyte_zone_is_unparseable_not_a_panic() {
        for bad in [
            "2026-09-20T12:00:00+1é1",
            "2026-09-20T12:00:00+0é0",
            "2026-09-20T12:00:00-1é1",
            "2026-09-20T12:00:00+é1",
            "2026-09-20T12:00:00+1é",
            "2026-09-20T12:00:00+12é",
            "2026-09-20T12:00:00+12:é",
            "2026-09-20T12:00:00+１２:００",
        ] {
            assert_eq!(parse_iso_millis(bad), None, "{bad}");
        }
        let utc = parse_iso_millis("2026-09-20T12:00:00Z");
        assert!(utc.is_some());
        for zone in ["+00", "+0000", "+00:00", "-00:00"] {
            assert_eq!(
                parse_iso_millis(&format!("2026-09-20T12:00:00{zone}")),
                utc,
                "{zone}"
            );
        }
        assert_eq!(
            parse_iso_millis("2026-09-20T14:00:00+0200"),
            utc,
            "offset without a colon"
        );
    }

    #[test]
    fn non_ascii_anywhere_in_a_timestamp_never_panics() {
        let base = "2026-09-20T12:00:00.123+01:00";
        for (i, _) in base.char_indices() {
            for glyph in ["é", "日", "🙂"] {
                let mut s = String::from(&base[..i]);
                s.push_str(glyph);
                s.push_str(&base[i + 1..]);
                assert_eq!(parse_iso_millis(&s), None, "{s}");
                let mut inserted = String::from(&base[..i]);
                inserted.push_str(glyph);
                inserted.push_str(&base[i..]);
                assert_eq!(parse_iso_millis(&inserted), None, "{inserted}");
            }
        }
    }

    #[test]
    fn absurd_years_are_unparseable_not_an_overflow() {
        for bad in [
            "9223372036854775807-01-01T00:00:00Z",
            "9223372036854775806-06-15T00:00:00Z",
            "99999999999-01-01T00:00:00Z",
            "300001-01-01T00:00:00Z",
        ] {
            assert_eq!(parse_iso_millis(bad), None, "{bad}");
        }
        assert!(parse_iso_millis("9999-12-31T23:59:59.999Z").is_some());
    }

    #[test]
    fn a_rung_only_ever_moves_to_an_earlier_message() {
        let message = |minute: u32| FunnelEvent {
            guild_id: 1,
            member_id: Some(2),
            event_type: EventType::FirstMessage,
            occurred_at: format!("2026-09-20T12:{minute:02}:00.000Z"),
            source: format!("channel:{minute}"),
            metadata: None,
            dedupe_token: None,
        };
        let on_rung = |minute: u32, rung: usize| {
            Some(FunnelEvent {
                event_type: MESSAGE_RUNGS[rung],
                ..message(minute)
            })
        };
        let mut ladder = MessageLadder::default();
        assert!(place_message(&mut ladder, message(2)));
        assert!(place_message(&mut ladder, message(1)));
        assert!(place_message(&mut ladder, message(4)));
        assert_eq!(ladder, [on_rung(1, 0), on_rung(2, 1), on_rung(4, 2)]);
        assert!(place_message(&mut ladder, message(3)));
        let first_three = [on_rung(1, 0), on_rung(2, 1), on_rung(3, 2)];
        assert_eq!(ladder, first_three);
        for repeated_or_later in 1..=5 {
            assert!(!place_message(&mut ladder, message(repeated_or_later)));
        }
        assert_eq!(ladder, first_three);

        // An older version can have stored messages out of order. A repeat
        // still counts once, and no row moves to a later message.
        let mut ladder = [on_rung(2, 0), on_rung(1, 1), on_rung(4, 2)];
        assert!(!place_message(&mut ladder, message(1)));
        assert!(place_message(&mut ladder, message(3)));
        assert_eq!(ladder, [on_rung(2, 0), on_rung(1, 1), on_rung(3, 2)]);
    }
}

//! Bounded rejection telemetry acceptance (TOG-12018, threat-model F4).
//!
//! Pure: no database, no network. The receiver wiring lives with TOG-10603;
//! this pins the core contract: exhaustive classification, scalar records,
//! bounded suppression, and no marker escape under hostile input.

use two_bot_core::internal_actions::ErrorCode;
use two_bot_core::rejection_telemetry::{
    ActionLabel, KeyLabel, Rejection, RejectionClass, RejectionRecord, RejectionTelemetry,
    TelemetryConfig, DEFAULT_WINDOW_MS,
};

#[allow(dead_code)]
fn configured(id: &str) -> KeyLabel {
    KeyLabel::new(id, true)
}

fn telemetry() -> RejectionTelemetry {
    RejectionTelemetry::new(TelemetryConfig::default())
}

fn record_all(
    tele: &mut RejectionTelemetry,
    rejection: Rejection,
    now_ms: u64,
) -> Vec<RejectionRecord> {
    tele.record(rejection, now_ms)
}

// ---------------------------------------------------------------------------
// Marker fixtures: hostile caller-controlled text that must never reach a
// record. Tokens, bodies, SQL and paths.
// ---------------------------------------------------------------------------

const TOKEN_MARKERS: &[&str] = &[
    "sha256=deadbeef0123456789abcdef0123456789abcdef0123456789abcdef",
    "Bearer secret-caller-token",
    "access_token",
    "TWO_INTERNAL_KEYS=web:super-secret-value-that-is-long-enough",
];

const BODY_MARKERS: &[&str] = &[
    r#"{"action":"role.assign","access_token":"oauth-secret"}"#,
    "<script>alert(1)</script>",
    "guild_id=123456789",
];

const SQL_MARKERS: &[&str] = &[
    "SELECT * FROM guilds",
    "'; DROP TABLE members; --",
    "pg_sleep(1)",
    "internal_actions",
];

const PATH_MARKERS: &[&str] = &["/internal/actions", "/guilds/123/members", "X-TWO-Key-Id"];

fn all_markers() -> Vec<&'static str> {
    TOKEN_MARKERS
        .iter()
        .chain(BODY_MARKERS)
        .chain(SQL_MARKERS)
        .chain(PATH_MARKERS)
        .copied()
        .collect()
}

/// Deterministic hostile-input generator (xorshift64, fixed seed): no new
/// dependencies, same sweep on every run.
struct Hostile {
    state: u64,
}

impl Hostile {
    fn new() -> Self {
        Self {
            state: 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// A caller-controlled string: marker embedded in hostile padding, drawn
    /// from shapes that stress the label validators (spaces, `=`, `;`, quotes,
    /// overlong runs).
    fn string(&mut self, marker: &str) -> String {
        const PADS: &[&str] = &[" ", "=", ";", "\"", "'", ":", "\n", "x"];
        let pad = PADS[(self.next() as usize) % PADS.len()];
        let reps = 1 + (self.next() % 70) as usize;
        format!("{}{marker}{}", pad.repeat(reps), pad.repeat(reps >> 2))
    }
}

fn record_text(record: &RejectionRecord) -> String {
    format!("{record} {record:?}")
}

/// No token, body, SQL or path marker appears in any emitted record,
/// however hostile the caller-controlled input.
#[test]
fn markers_never_escape_into_records() {
    let markers = all_markers();
    let mut hostile = Hostile::new();
    let mut tele = telemetry();
    let mut checked = 0usize;

    for round in 0..2_000 {
        let marker = markers[round % markers.len()];
        let text = hostile.string(marker);
        let now_ms = (round / 500) as u64 * DEFAULT_WINDOW_MS;

        // Hostile key id through the real constructor: configured ids come
        // from the operator's ring, so only "web" is ever configured here.
        let key = KeyLabel::new(&text, text == "web");
        // Hostile bodies through the real extractor.
        let body = format!(r#"{{"action":"{text}","token":"{marker}"}}"#);
        let action = ActionLabel::from_body(body.as_bytes());
        let code = match round % 12 {
            0 => ErrorCode::Unauthorized,
            1 => ErrorCode::StaleRequest,
            2 => ErrorCode::Replayed,
            3 => ErrorCode::RateLimited,
            4 => ErrorCode::ActionNotAllowed,
            5 => ErrorCode::Malformed,
            6 => ErrorCode::VersionConflict,
            7 => ErrorCode::InProgress,
            8 => ErrorCode::DiscordRejected,
            9 => ErrorCode::DiscordUnavailable,
            10 => ErrorCode::UpstreamTimeout,
            _ => ErrorCode::Internal,
        };
        for out in record_all(&mut tele, Rejection::new(code, key, action), now_ms) {
            let text = record_text(&out);
            for marker in &markers {
                assert!(
                    !text.contains(marker),
                    "marker {marker:?} escaped into {text:?}"
                );
            }
            checked += 1;
        }
    }
    for out in tele.close_window() {
        let text = record_text(&out);
        for marker in &markers {
            assert!(
                !text.contains(marker),
                "marker {marker:?} escaped into summary {text:?}"
            );
        }
        checked += 1;
    }
    assert!(checked > 0, "sweep must emit at least one record");
}

/// A hostile key id is never echoed even when its shape is valid: only the
/// operator's ring membership earns print.
#[test]
fn valid_shaped_unknown_key_never_echoes() {
    let hostile_id = "attacker-controlled-id";
    assert!(two_bot_core::rejection_telemetry::valid_key_id_shape(
        hostile_id
    ));
    let rejection = Rejection::new(
        ErrorCode::Unauthorized,
        KeyLabel::new(hostile_id, false),
        ActionLabel::Unknown,
    );
    assert_eq!(rejection.class(), RejectionClass::UnknownKey);
    let mut tele = telemetry();
    let out = record_all(&mut tele, rejection, 0);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].key.as_str(), "unknown");
    assert!(!record_text(&out[0]).contains(hostile_id));
}

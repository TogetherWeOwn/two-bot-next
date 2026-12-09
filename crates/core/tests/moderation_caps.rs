//! Dedicated cap-refusal enforcement for moderation durations and
//! schedule/sticky bounds (TOG-11718).
//!
//! Builders advertise the same duration minima and maxima enforced by the
//! validators in `crate::moderation`. This suite pins every inclusive edge
//! plus the adjacent refusal,
//! missing/non-integer refusal, and the no-echo error-text rule. Synthetic
//! fixtures only: no Discord, network, or database.

use serde_json::{json, Value};
use two_bot_core::commands::{STICKY_DEBOUNCE_MAX_SECONDS, STICKY_DEBOUNCE_MIN_SECONDS};
use two_bot_core::moderation::validate_sticky_debounce;

fn assert_edges(
    validate: fn(Option<&Value>) -> Result<i64, two_bot_core::moderation::ModerationCapError>,
    min: i64,
    max: i64,
) {
    // Inclusive edges accept.
    for n in [min, min + 1, max - 1, max] {
        let value = json!(n);
        assert_eq!(
            validate(Some(&value)),
            Ok(n),
            "inclusive value {n} in [{min}, {max}] must accept"
        );
    }
    // Adjacent outsiders refuse.
    for n in [min - 1, max + 1] {
        let value = json!(n);
        assert!(
            validate(Some(&value)).is_err(),
            "adjacent value {n} outside [{min}, {max}] must refuse"
        );
    }
}

fn assert_refuses_missing_and_non_integer(
    validate: fn(Option<&Value>) -> Result<i64, two_bot_core::moderation::ModerationCapError>,
    field: &str,
    min: i64,
    max: i64,
) {
    // Missing refuses.
    let err = validate(None).expect_err("missing field must refuse");
    assert_eq!(err.field, field);
    assert_eq!((err.min, err.max), (min, max));

    // Non-integer JSON refuses: string, float, bool, null, array, object.
    for invalid in [
        json!("not-a-number"),
        json!(1.5),
        json!(true),
        Value::Null,
        json!([1]),
        json!({"n": 1}),
    ] {
        assert!(
            validate(Some(&invalid)).is_err(),
            "non-integer {invalid} must refuse for {field}"
        );
    }

    // Wire strings never coerce the way legacy `Number()` did.
    let coerced = json!(min.to_string());
    assert!(
        validate(Some(&coerced)).is_err(),
        "numeric string must refuse for {field}"
    );
}

fn assert_error_names_bound_without_echo(
    validate: fn(Option<&Value>) -> Result<i64, two_bot_core::moderation::ModerationCapError>,
    field: &str,
    min: i64,
    max: i64,
) {
    // A hostile payload must not be reflected in the error text.
    let hostile = json!("evil-input-987654321");
    let err = validate(Some(&hostile)).expect_err("hostile input must refuse");
    let text = err.to_string();
    assert!(text.contains(field), "error must name the field: {text}");
    assert!(
        text.contains(&min.to_string()) && text.contains(&max.to_string()),
        "error must name both bounds: {text}"
    );
    assert!(
        !text.contains("evil-input-987654321"),
        "error must not echo user input: {text}"
    );

    // Same rule for an out-of-range integer: bounds named, input echoed nowhere
    // beyond the bound digits themselves.
    let over = json!(max + 1);
    let err = validate(Some(&over)).expect_err("max+1 must refuse");
    let text = err.to_string();
    assert!(text.contains(field));
    assert!(text.contains(&min.to_string()) && text.contains(&max.to_string()));
}

#[test]
fn sticky_debounce_enforces_inclusive_edges() {
    assert_eq!(
        (STICKY_DEBOUNCE_MIN_SECONDS, STICKY_DEBOUNCE_MAX_SECONDS),
        (1, 300)
    );
    assert_edges(
        validate_sticky_debounce,
        STICKY_DEBOUNCE_MIN_SECONDS,
        STICKY_DEBOUNCE_MAX_SECONDS,
    );
    assert_refuses_missing_and_non_integer(
        validate_sticky_debounce,
        "debounce",
        STICKY_DEBOUNCE_MIN_SECONDS,
        STICKY_DEBOUNCE_MAX_SECONDS,
    );
    assert_error_names_bound_without_echo(
        validate_sticky_debounce,
        "debounce",
        STICKY_DEBOUNCE_MIN_SECONDS,
        STICKY_DEBOUNCE_MAX_SECONDS,
    );
}

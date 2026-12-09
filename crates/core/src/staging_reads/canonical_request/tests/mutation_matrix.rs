//! Additional CR-C14N-1 section 7 Q-byte negatives. Transport and trusted state are separate.

use super::{decode_request, request_fixture, Verb, MANIFEST};

const VERBS: [Verb; 5] = [
    Verb::Challenge,
    Verb::Begin,
    Verb::Read,
    Verb::Status,
    Verb::Close,
];

fn accepted_fixture(verb: Verb) -> &'static str {
    let fixture = request_fixture(verb);
    assert_eq!(
        decode_request(fixture.as_bytes()).map(|request| request.prefix.verb),
        Some(verb),
        "unmutated fixture"
    );
    fixture
}

fn assert_refused(verb: Verb, label: &str, bytes: &[u8]) {
    assert!(decode_request(bytes).is_none(), "{verb:?}: {label}");
}

fn replace_once(fixture: &str, from: &str, to: &str) -> String {
    assert_ne!(from, to, "mutation must change bytes");
    assert_eq!(fixture.match_indices(from).count(), 1, "target: {from:?}");
    fixture.replacen(from, to, 1)
}

fn reject_edit(verb: Verb, fixture: &str, from: &str, to: &str) {
    let mutated = replace_once(fixture, from, to);
    assert_refused(verb, &format!("{from:?} became {to:?}"), mutated.as_bytes());
}

fn field(key: &str, value: &str) -> String {
    format!(r#""{key}":"{value}""#)
}

fn reject_field(verb: Verb, fixture: &str, key: &str, old: &str, new: &str) {
    reject_edit(verb, fixture, &field(key, old), &field(key, new));
}

#[test]
fn refuses_late_field_and_byte_mutations_for_every_verb() {
    let digest = field("manifest_sha256", MANIFEST);
    let epoch = r#""owner_epoch":"1""#;
    for verb in VERBS {
        let fixture = accepted_fixture(verb);
        for (from, to) in [
            (epoch, r#""owner_epoch":"1","owner_epoch":"1""#),
            (epoch, r#""owner_epoch":"1","extra":"x""#),
            (
                r#""owner_epoch":"1","lifecycle_run_id":"100""#,
                r#""lifecycle_run_id":"100","owner_epoch":"1""#,
            ),
            (r#""owner_epoch""#, r#""owner_\u0065poch""#),
            (&format!(",{digest}"), ""),
            (&digest, r#""manifest_sha256":null"#),
            (epoch, r#""owner_epoch":true"#),
            (epoch, r#""owner_epoch":1"#),
        ] {
            reject_edit(verb, fixture, from, to);
        }
        for replacement in ["99\0-2", "99\x7f-2", "99é-2"] {
            reject_field(verb, fixture, "build_id", "99-2", replacement);
        }
        let mut invalid_utf8 = fixture.as_bytes().to_vec();
        let marker = r#""build_id":""#;
        let start = fixture.find(marker).expect("build field") + marker.len();
        invalid_utf8[start] = 0xff;
        assert_refused(verb, "invalid UTF-8 inside a field", &invalid_utf8);
        assert_refused(
            verb,
            "missing closing brace",
            &fixture.as_bytes()[..fixture.len() - 1],
        );
        assert_refused(verb, "trailing object", format!("{fixture}{{}}").as_bytes());
    }
}

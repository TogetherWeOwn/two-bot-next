use std::collections::BTreeMap;

pub fn take_revision(rows: &mut BTreeMap<String, Vec<String>>) -> i64 {
    let entries = rows
        .remove("leaderboard_hide_revision")
        .expect("hide revision");
    let [entry] = entries.as_slice() else {
        panic!("expected one hide revision")
    };
    let value: serde_json::Value = serde_json::from_str(entry).expect("revision row");
    let revision = value["revision"].as_i64().expect("integer revision");
    assert_eq!(
        value,
        serde_json::json!({"singleton": true, "revision": revision})
    );
    revision
}

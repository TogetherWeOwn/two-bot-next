//! `evidence/zones.tsv` lists every offset change from the IANA database. `zones.py` wrote it.

use std::collections::BTreeMap;

/// Each zone's offset changes: the second they take effect and the minutes from then on.
pub fn changes() -> BTreeMap<&'static str, Vec<(i64, i32)>> {
    let mut changes: BTreeMap<&str, Vec<(i64, i32)>> = BTreeMap::new();
    for line in include_str!("../evidence/zones.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        let fields: Vec<&str> = line.split('\t').collect();
        let [zone, at, offset] = fields[..] else {
            panic!("{line}")
        };
        changes.entry(zone).or_default().push((
            at.parse().expect("a time"),
            offset.parse().expect("minutes"),
        ));
    }
    assert_eq!(changes.len(), 52);
    changes
}

/// The first moment in 2026 through 2037 when the bot has the wrong offset, for each zone that has
/// one, and the number of moments tried. Both sides change only on quarter hours, so trying each one
/// settles every second between.
pub fn wrong(only: impl Fn(&str) -> bool) -> (BTreeMap<&'static str, String>, u64) {
    let (mut wrong, mut tried) = (BTreeMap::new(), 0);
    for (zone, changes) in changes().into_iter().filter(|(zone, _)| only(zone)) {
        let mut at = 0;
        for now in (1_767_225_600..2_145_916_800).step_by(900) {
            while changes.get(at + 1).is_some_and(|(next, _)| *next <= now) {
                at += 1;
            }
            tried += 1;
            let shown = two_bot_core::voice_time_zone::offset_minutes(zone, now);
            if shown != Some(changes[at].1) {
                let when = two_bot_core::funnel::format_iso_millis(now * 1_000);
                wrong.insert(
                    zone,
                    format!("{when}: {shown:?} minutes, not {}", changes[at].1),
                );
                break;
            }
        }
    }
    (wrong, tried)
}

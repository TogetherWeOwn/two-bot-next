use super::*;
use serde_json::json;

const MIN: i64 = 60_000_000;
const SCOPE: AttendanceScope<'static> = AttendanceScope {
    guild_id: 42,
    event_key: "game-night",
};
const WINDOW: AttendanceWindowUs<'static> = AttendanceWindowUs {
    scope: SCOPE,
    starts_us: 60 * MIN,
    ends_us: 120 * MIN,
};
const CLOSE: i64 = 135 * MIN;

fn session<'a>(member_id: Snowflake, joined_us: i64, left_us: i64) -> SessionUs<'a> {
    SessionUs {
        scope: SCOPE,
        member_id,
        channel_id: 7,
        channel_name: "lobby",
        name_observed_ns: i128::from(left_us) * 1_000,
        is_bot: false,
        afk: false,
        joined_us,
        left_us: Some(left_us),
    }
}

fn project(rows: &[SessionUs<'_>]) -> Result<Value, AttendanceRefusal> {
    project_attendance(&WINDOW, rows, CLOSE)
}

#[test]
fn afk_time_and_touching_members_do_not_raise_peak() {
    let start = 60 * MIN;
    let mut afk = session(u64::MAX, start + 3 * MIN, start + 18 * MIN);
    afk.channel_id = u64::MAX;
    afk.afk = true;
    let late = session(u64::MAX, start + 15 * MIN, start + 20 * MIN);
    let mut zero = session(2, CLOSE, CLOSE);
    zero.channel_name = "last at tied stamp";
    zero.name_observed_ns = late.name_observed_ns;
    let rows = [
        session(u64::MAX, start, start + 5 * MIN),
        afk,
        late,
        session(10, start + 10 * MIN, start + 15 * MIN),
        zero,
    ];
    let result = project(&rows).unwrap();
    assert_eq!(result["peak_concurrent"], 1);
    assert_eq!(result["members"][0]["discord_id"], "2");
    assert_eq!(result["members"][0]["minutes"], 0);
    assert_eq!(result["members"][1]["discord_id"], "10");
    assert_eq!(result["members"][2]["discord_id"], u64::MAX.to_string());
    assert_eq!(result["members"][2]["minutes"], 20);
    assert_eq!(result["rooms"][0]["name_at_close"], "last at tied stamp");
    assert_eq!(result["rooms"][1]["channel_id"], u64::MAX.to_string());
}

#[test]
fn no_eligible_observation_or_invalid_window_refuses() {
    let mut bot = session(1, 60 * MIN, 70 * MIN);
    bot.is_bot = true;
    let outside = session(2, 40 * MIN, 45 * MIN - 1);
    assert_eq!(project(&[]), Err(AttendanceRefusal::NoRecord));
    assert_eq!(project(&[bot, outside]), Err(AttendanceRefusal::NoRecord));
    for (starts_us, ends_us) in [(1, 0), (0, i64::MAX), (i64::MIN, 0)] {
        let window = AttendanceWindowUs {
            starts_us,
            ends_us,
            scope: SCOPE,
        };
        let result = project_attendance(&window, &[], i64::MAX);
        assert_eq!(result, Err(AttendanceRefusal::InvalidWindow));
    }
}

#[test]
fn sub_millisecond_overlap_counts_but_below_threshold_time_does_not_round_up() {
    let ten = WINDOW.starts_us + 10 * MIN;
    let near_threshold = session(2, WINDOW.starts_us + 900, ten + 100);
    let mut empty_rename = session(2, ten + 100, ten + 100);
    empty_rename.channel_name = "";
    let mut unnamed = session(3, ten, ten + 10 * MIN);
    unnamed.channel_id = 8;
    unnamed.channel_name = "";
    let result = project(&[near_threshold, empty_rename, unnamed]).unwrap();
    assert_eq!(result["members"][0]["minutes"], 9);
    assert_eq!(result["members"][1]["minutes"], 10);
    assert_eq!(result["peak_concurrent"], 2);
    assert_eq!(
        result["rooms"],
        json!([{"channel_id": "7", "name_at_close": "lobby"}])
    );
}

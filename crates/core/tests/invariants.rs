//! Rules the bot depends on. Each test states one and tries every case in its bound.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use two_bot_core::message_safety::text_len;
use two_bot_testsupport::exhaustive::{ensure, every_sequence, orders, tuples};

const DAY_MS: i64 = 86_400_000;

mod groups {
    use super::*;
    use two_bot_core::lfg::*;

    fn post() -> LfgPost {
        LfgPost {
            id: "3f0c2d1e-0000-4000-8000-000000000001".into(),
            guild_id: "100000000000000001".into(),
            channel_id: "100000000000000002".into(),
            message_id: None,
            title: "Raid".into(),
            starts_at: "2027-01-15T18:30:00.000Z".into(),
            status: LfgStatus::Open,
            created_by: "100000000000000003".into(),
            created_at: "2027-01-01T00:00:00.000Z".into(),
            closed_at: None,
        }
    }

    fn roles(count: usize, label: usize, slots: u8) -> Vec<LfgRole> {
        (0..count)
            .map(|position| LfgRole {
                lfg_id: post().id,
                role_key: format!("r{position}"),
                label: format!("{position:0label$}"),
                slots,
                position,
            })
            .collect()
    }

    fn signups(roles: &[LfgRole], each: usize) -> Vec<LfgSignup> {
        let mut next = 100_000_000_000_000_000_u64;
        let mut all = Vec::new();
        for role in roles {
            for _ in 0..each {
                next += 1;
                all.push(LfgSignup {
                    lfg_id: role.lfg_id.clone(),
                    user_id: next.to_string(),
                    role_key: role.role_key.clone(),
                    joined_at: "2027-01-02T00:00:00.000Z".into(),
                });
            }
        }
        all
    }

    /// Above 100 used seats the answer cannot change, because a role has at most 99.
    #[test]
    fn group_signup_never_oversells_a_role() {
        for slots in 1..=MAX_ROLE_SLOTS {
            for used in 0..=100u64 {
                for current in [None, Some("tank"), Some("healer")] {
                    let outcome = adjudicate_signup(
                        true,
                        LfgStatus::Open,
                        Some(slots),
                        current,
                        "tank",
                        used,
                    );
                    let expected = match current {
                        Some("tank") => SignupOutcome::Joined,
                        _ if used >= u64::from(slots) => SignupOutcome::Full,
                        Some(_) => SignupOutcome::Moved,
                        None => SignupOutcome::Joined,
                    };
                    assert_eq!(
                        outcome, expected,
                        "{slots} seats, {used} used, holding {current:?}"
                    );
                    for (exists, status, role) in [
                        (false, LfgStatus::Open, Some(slots)),
                        (true, LfgStatus::Closed, Some(slots)),
                        (true, LfgStatus::Open, None),
                    ] {
                        let refused =
                            adjudicate_signup(exists, status, role, current, "tank", used);
                        assert!(matches!(
                            refused,
                            SignupOutcome::Missing | SignupOutcome::Closed
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn group_card_always_fits_and_names_its_id() {
        for count in 1..=MAX_LFG_ROLES {
            for label in [2, 20, MAX_ROLE_LABEL_CHARS] {
                let roles = roles(count, label, MAX_ROLE_SLOTS);
                for each in [0, 1, 5, 20, 99] {
                    let card = lfg_content(&post(), &roles, &signups(&roles, each));
                    assert!(text_len(&card) <= 2_000);
                    assert!(card.ends_with("close with `/lfg-close`") && card.contains(&post().id));
                }
            }
        }
    }
}

mod giveaways {
    use super::*;
    use two_bot_core::giveaway::*;

    fn people(count: usize) -> Vec<String> {
        (1..=count)
            .map(|id| format!("10000000000000000{id}"))
            .collect()
    }

    #[test]
    fn giveaway_draw_is_fair_to_order_and_never_repeats_a_winner() {
        for count in 0..=6 {
            let sorted = people(count);
            for round in 0..5 {
                let seed = draw_seed(&mint_draw_nonce(), round).expect("a nonce");
                for winners in 0..=count + 1 {
                    let expected = draw(&sorted, &seed, winners);
                    let distinct: BTreeSet<_> = expected.iter().collect();
                    assert_eq!(expected.len(), winners.min(count));
                    assert_eq!(distinct.len(), expected.len());
                    assert!(expected.iter().all(|winner| sorted.contains(winner)));
                    for order in orders(count) {
                        let shuffled: Vec<_> = order.iter().map(|&at| sorted[at].clone()).collect();
                        assert_eq!(draw(&shuffled, &seed, winners), expected);
                    }
                }
            }
        }
    }

    /// The steps of `/giveaway reroll` for one winner, on every small giveaway.
    #[test]
    fn giveaway_reroll_replaces_one_seat_and_keeps_the_rest() {
        let everyone = people(5);
        let seed = draw_seed(&mint_draw_nonce(), 1).expect("a nonce");
        for eligible_mask in 0..32u32 {
            let eligible: Vec<_> = (0..5)
                .filter(|at| eligible_mask & (1 << at) != 0)
                .map(|at| everyone[at].clone())
                .collect();
            for picks in (1..=3).flat_map(|length| tuples(length, 5)) {
                let winners: Vec<_> = picks.iter().map(|&at| everyone[at].clone()).collect();
                if picks.iter().collect::<BTreeSet<_>>().len() != picks.len() {
                    continue;
                }
                for replaced in &winners {
                    let keep = single_reroll_keep(&eligible, &winners, replaced);
                    let pool = single_reroll_pool(&eligible, &keep);
                    let next = single_reroll_winners(&winners, replaced, &draw(&pool, &seed, 1));
                    let distinct: BTreeSet<_> = next.iter().collect();
                    let has_replacement = eligible.iter().any(|person| !winners.contains(person));
                    let expected_len = winners.len() - 1 + usize::from(has_replacement);
                    assert_eq!(distinct.len(), next.len(), "{winners:?} -> {next:?}");
                    assert_eq!(
                        next.len(),
                        expected_len,
                        "{eligible:?} / {winners:?} - {replaced} -> {next:?}"
                    );
                    assert!(!next.contains(replaced), "{replaced} kept their seat");
                    for kept in winners.iter().filter(|winner| *winner != replaced) {
                        assert!(next.contains(kept), "{kept} lost their seat");
                    }
                    for person in &next {
                        assert!(
                            winners.contains(person) || eligible.contains(person),
                            "{person} was neither kept nor eligible"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn giveaway_never_leaves_drawn_or_cancelled() {
        use GiveawayEvent::*;
        let events = [Pause, Resume, BeginDraw, CompleteDraw, Cancel];
        for status in GiveawayStatus::ALL {
            for event in events {
                let next = transition(status, event);
                let closed = matches!(status, GiveawayStatus::Drawn | GiveawayStatus::Cancelled);
                assert!(
                    !closed || next.is_err(),
                    "{event:?} reopened a {status:?} giveaway"
                );
                if next == Ok(GiveawayStatus::Drawn) {
                    assert_eq!((status, event), (GiveawayStatus::Drawing, CompleteDraw));
                }
            }
        }
    }
}

mod levels {
    use super::*;
    use two_bot_core::leveling::*;

    /// `level_for_xp` can only change at a level's first XP, so the two values beside each such
    /// boundary settle every value in between.
    #[test]
    fn level_matches_xp_for_every_storable_total() {
        let mut level = 0;
        while total_xp_for_level(level + 1) <= MAX_STORED_XP {
            let next = total_xp_for_level(level + 1);
            assert_eq!(
                5 * (level + 1) * (2 * (level + 1).pow(2) + 27 * (level + 1) + 91) % 6,
                0
            );
            assert!(total_xp_for_level(level) < next);
            assert_eq!(level_for_xp(next - 1), level);
            assert_eq!(level_for_xp(next), level + 1);
            level += 1;
        }
        assert_eq!(level_for_xp(MAX_STORED_XP), level);
    }

    /// A day of awards, with every mix of busy and quiet channels.
    #[test]
    fn message_xp_tops_out_at_100_a_day() {
        let mut most = 0;
        for busy in tuples(12, 2) {
            let (mut total, mut awards) = (0, 0);
            for same_channel in busy {
                let award = adjudicate_message_award(MessageAwardInput {
                    previous_xp: 0,
                    daily_award_index: awards,
                    day_total_xp: total,
                    seconds_since_last_award: None,
                    content_len: 100,
                    has_embed_or_attachment: false,
                    same_channel_awards_in_10min: same_channel * 2,
                    headroom: MAX_STORED_XP,
                });
                total += award.awarded;
                awards += usize::from(award.awarded > 0);
            }
            most = most.max(total);
        }
        assert_eq!(most, 100);
        assert!(
            most < MESSAGE_DAILY_CAP_XP,
            "the daily cap can take effect after all"
        );
    }

    #[test]
    fn decay_is_the_same_however_the_weeks_are_split() {
        for xp in (0..=500).chain([9_999, 1_000_000, MAX_STORED_XP / 9]) {
            for ticks in 0..1u32 << 8 {
                let (mut value, mut applied, mut last) = (xp, 0, 0);
                for week in (1..=8).filter(|week| ticks & (1 << (week - 1)) != 0) {
                    let days = SEASONAL_DECAY_GRACE_DAYS + week * 7;
                    let new = seasonal_decay_new_weeks(days, applied);
                    let next = seasonal_xp_after_decay_weeks(value, new);
                    assert!(next <= value);
                    (value, applied, last) = (next, applied + new, days);
                }
                let at_once = seasonal_decay_new_weeks(last, 0);
                assert_eq!(value, seasonal_xp_after_decay_weeks(xp, at_once));
            }
        }
    }

    #[test]
    fn seasons_change_only_on_a_monday_and_never_repeat() {
        let mut seen = BTreeSet::new();
        let mut current = String::new();
        for day in 0..=84_005i64 {
            let first = season_id_for_ms(day * DAY_MS);
            assert_eq!(
                first,
                season_id_for_ms(day * DAY_MS + DAY_MS - 1),
                "day {day}"
            );
            if first != current {
                assert!(
                    day == 0 || (day + 3) % 7 == 0,
                    "{first} starts on day {day}"
                );
                assert!(seen.insert(first.clone()), "{first} came back on day {day}");
                current = first;
            }
        }
    }
}

mod clocks {
    use super::*;
    use two_bot_core::funnel::{format_iso_millis, parse_iso_millis};
    use two_bot_core::scheduled::{
        advance_next_run_iso, format_iso_ms, parse_iso_ms, resolve_scheduled_id, IdResolution,
    };

    /// Dates repeat every 400 years, so this tries every day of 1970 to 2370, and every 97th day from
    /// there to 9999. Days and times of day are formatted apart, so it adds every second of one day.
    #[test]
    fn stored_times_round_trip_and_sort_as_text() {
        const CYCLE: u64 = 146_097;
        const DAYS: u64 = 2_932_896;
        let mut last = String::new();
        for day in (0..CYCLE).chain((CYCLE..DAYS).step_by(97)).chain([DAYS]) {
            for at in [day * 86_400_000, day * 86_400_000 + 86_399_999] {
                let text = format_iso_ms(at);
                assert_eq!(parse_iso_ms(&text), Some(at));
                assert_eq!(
                    format_iso_millis(at as i64),
                    text,
                    "the two writers disagree"
                );
                assert_eq!(parse_iso_millis(&text), Some(at as i64));
                assert!(last < text, "{last} sorts after {text}");
                last = text;
            }
        }
        last.clear();
        for second in 0..86_400 {
            for millis in [0, 1, 999] {
                let at = second * 1_000 + millis;
                let text = format_iso_ms(at);
                assert!(parse_iso_ms(&text) == Some(at) && last < text, "{text}");
                last = text;
            }
        }
    }

    #[derive(Clone, Copy)]
    enum NextRunMode {
        FromRun,
        FromSlot,
    }

    trait AdvanceNextRun<Marker> {
        fn advance(&self, slot: &str, ran_at: &str, interval: i64)
            -> (Option<String>, NextRunMode);
    }

    impl<F: Fn(&str, i64) -> Option<String>> AdvanceNextRun<[(); 2]> for F {
        fn advance(
            &self,
            _slot: &str,
            ran_at: &str,
            interval: i64,
        ) -> (Option<String>, NextRunMode) {
            (self(ran_at, interval), NextRunMode::FromRun)
        }
    }

    impl<F: Fn(&str, &str, i64) -> Option<String>> AdvanceNextRun<[(); 3]> for F {
        fn advance(
            &self,
            slot: &str,
            ran_at: &str,
            interval: i64,
        ) -> (Option<String>, NextRunMode) {
            (self(slot, ran_at, interval), NextRunMode::FromSlot)
        }
    }

    fn advance_next<Marker, F: AdvanceNextRun<Marker>>(
        f: F,
        slot: &str,
        ran_at: &str,
        interval: i64,
    ) -> (Option<String>, NextRunMode) {
        f.advance(slot, ran_at, interval)
    }

    /// Works against both the two-argument `advance_next_run_iso(ran_at, interval)` on `main` and
    /// the three-argument `advance_next_run_iso(slot, ran_at, interval)` from #3735.
    #[test]
    fn repeating_post_is_never_early_and_never_twice() {
        let slot = 1_790_000_000_000u64;
        let slot_iso = format_iso_ms(slot);
        let (bad_run, mode) = advance_next(advance_next_run_iso, &slot_iso, "not-a-time", 3_600);
        assert_eq!(bad_run, None);

        for interval in [3_600, 86_400, 604_800, 31_536_000] {
            let interval_ms = interval as u64 * 1_000;
            for late in 0..=60_000u64 {
                let ran_at = slot + late;
                let (next, call_mode) = advance_next(
                    advance_next_run_iso,
                    &slot_iso,
                    &format_iso_ms(ran_at),
                    interval,
                );
                let next_ms = parse_iso_ms(&next.expect("a time")).expect("valid iso");
                let expected = match call_mode {
                    NextRunMode::FromRun => ran_at + interval_ms,
                    NextRunMode::FromSlot => slot + interval_ms,
                };
                assert_eq!(next_ms, expected);
            }
        }

        for interval in [60, 3_600, 86_400, 604_800, 31_536_000] {
            let interval_ms = interval as u64 * 1_000;
            let half = interval_ms / 2;
            for missed in [0u64, 1, 2, 5] {
                for offset in [0, 1, half - 1, half, half + 1, interval_ms - 1] {
                    let ran_at = slot + missed * interval_ms + offset;
                    let (next, call_mode) = advance_next(
                        advance_next_run_iso,
                        &slot_iso,
                        &format_iso_ms(ran_at),
                        interval,
                    );
                    let next_ms = parse_iso_ms(&next.expect("a time")).expect("valid iso");
                    match call_mode {
                        NextRunMode::FromRun => assert_eq!(next_ms, ran_at + interval_ms),
                        NextRunMode::FromSlot => {
                            let expected_slots = if offset < half {
                                missed + 1
                            } else {
                                missed + 2
                            };
                            assert_eq!((next_ms - slot) % interval_ms, 0);
                            assert!(next_ms > ran_at + half);
                            assert!(next_ms <= ran_at + interval_ms + half);
                            assert_eq!(next_ms, slot + expected_slots * interval_ms);
                        }
                    }
                }
            }

            let early_run = slot - 1_000;
            let (early_next, _) = advance_next(
                advance_next_run_iso,
                &slot_iso,
                &format_iso_ms(early_run),
                interval,
            );
            let early_ms = parse_iso_ms(&early_next.expect("a time")).expect("valid iso");
            let expected_early = match mode {
                NextRunMode::FromRun => early_run + interval_ms,
                NextRunMode::FromSlot => slot + interval_ms,
            };
            assert_eq!(early_ms, expected_early);

            let ran_at = slot + 5_000;
            let (fallback, _) = advance_next(
                advance_next_run_iso,
                "not-a-time",
                &format_iso_ms(ran_at),
                interval,
            );
            assert_eq!(
                parse_iso_ms(&fallback.expect("a time")),
                Some(ran_at + interval_ms)
            );
        }
    }

    /// Schedule ids all have the same length. Without that, an exact id can be refused as ambiguous.
    #[test]
    fn exact_schedule_id_always_resolves() {
        let ids: Vec<String> = tuples(3, 2)
            .map(|picks| picks.iter().map(|&pick| ["a", "b"][pick]).collect())
            .collect();
        for mask in 1..1u32 << ids.len() {
            let saved: Vec<&str> = (0..ids.len())
                .filter(|at| mask & (1 << at) != 0)
                .map(|at| ids[at].as_str())
                .collect();
            for id in &saved {
                let found = resolve_scheduled_id(saved.iter().copied(), id);
                assert_eq!(found, IdResolution::Unique(id));
            }
        }
    }

    #[test]
    fn schedule_list_shows_every_row_once_in_order() {
        use two_bot_core::scheduled::{schedule_list_pages, schedule_list_pages_global};
        for rows in (0..=25).chain((30..=120).step_by(10)) {
            for widths in tuples(3, 4) {
                let lines: Vec<String> = (0..rows)
                    .map(|row| format!("{row:0width$}", width = [12, 60, 99, 640][widths[row % 3]]))
                    .collect();
                for pages in [
                    schedule_list_pages(&lines),
                    schedule_list_pages_global(&lines, 9),
                ] {
                    assert!(pages.iter().all(|page| text_len(page) <= 2_000));
                    let shown: Vec<&str> = pages
                        .iter()
                        .flat_map(|page| page.lines())
                        .filter(|line| line.bytes().all(|byte| byte.is_ascii_digit()))
                        .collect();
                    assert_eq!(shown, lines);
                }
            }
        }
    }

    #[test]
    fn time_zones_match_the_iana_database_until_2037() {
        let wrong = super::zones::wrong();
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}

mod rooms {
    use super::*;
    use two_bot_core::voice_naming::*;
    use two_bot_core::voice_ownership::*;
    use two_bot_core::voice_placement::*;

    #[test]
    fn new_room_gets_the_lowest_free_number() {
        for mask in 0..1u32 << 10 {
            // Discord lists channels in any order. Highest first is as unsorted as it gets.
            let used: Vec<u32> = (0..10).rev().filter(|n| mask & (1 << n) != 0).collect();
            for start in 0..=10 {
                let number = next_room_number(&used, start);
                assert_eq!(Some(number), (start..).find(|n| !used.contains(n)));
            }
        }
    }

    fn category(positions: &[usize]) -> Vec<CategoryChannel> {
        positions
            .iter()
            .enumerate()
            .map(|(at, &position)| CategoryChannel {
                id: at as u64 + 1,
                position: position as i32,
                kind: CategoryEntryKind::Room,
            })
            .collect()
    }

    fn order(channels: &[(u64, u64)]) -> Vec<u64> {
        let mut sorted = channels.to_vec();
        sorted.sort_by_key(|&(id, position)| (position, id));
        sorted.into_iter().map(|(id, _)| id).collect()
    }

    fn patched(channels: &[CategoryChannel], patch: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let moved: HashMap<u64, u64> = patch.iter().copied().collect();
        channels
            .iter()
            .map(|channel| {
                let kept = channel.position as u64;
                (channel.id, moved.get(&channel.id).copied().unwrap_or(kept))
            })
            .collect()
    }

    /// Ties are included, because Discord allows them. The new channel has the highest id.
    #[test]
    fn new_room_lands_in_its_slot_and_moves_nothing_else() {
        const NEW: u64 = 99;
        for size in 0..=5 {
            for positions in tuples(size, 5) {
                let channels = category(&positions);
                let before = order(&patched(&channels, &[]));
                for slot in 0..=size {
                    let plan = create_slot(&channels, slot);
                    let mut after = patched(&channels, &plan.respace);
                    after.push((NEW, plan.position));
                    let mut expected = before.clone();
                    expected.insert(slot, NEW);
                    assert_eq!(
                        order(&after),
                        expected,
                        "{positions:?} slot {slot}: {plan:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn room_order_repair_settles_after_one_pass() {
        const ROOM: u64 = 3;
        for size in 0..=4 {
            for positions in tuples(size, 5) {
                let mut channels = category(&positions);
                for channel in &mut channels {
                    channel.id += 2 * u64::from(channel.id >= ROOM);
                }
                let before = order(&patched(&channels, &[]));
                for slot in 0..=size {
                    for at in 0..5 {
                        let patch = suffix_respace(&channels, slot, ROOM, at);
                        let mut after = patched(&channels, &patch);
                        let place = patch.iter().find(|(id, _)| *id == ROOM);
                        let place = place.map_or(at as u64, |(_, position)| *position);
                        let settled: Vec<CategoryChannel> = after
                            .iter()
                            .map(|&(id, position)| CategoryChannel {
                                id,
                                position: position as i32,
                                kind: CategoryEntryKind::Room,
                            })
                            .collect();
                        after.push((ROOM, place));
                        let mut expected = before.clone();
                        expected.insert(slot, ROOM);
                        assert_eq!(
                            order(&after),
                            expected,
                            "{positions:?} slot {slot} from {at}"
                        );
                        assert!(
                            settled.iter().all(|other| other.position as u64 != place),
                            "{positions:?} slot {slot} from {at}: the room shares a position"
                        );
                        assert!(suffix_respace(&settled, slot, ROOM, place as i32).is_empty());
                    }
                }
            }
        }
    }

    /// Four accounts, account 4 is a bot. A stay order is a permutation of who is inside.
    #[test]
    fn room_with_a_human_always_has_a_present_human_owner() {
        for mask in 0..16u32 {
            for order in orders(4) {
                let members: Vec<RoomMember> = order
                    .iter()
                    .enumerate()
                    .filter(|(_, &who)| mask & (1 << who) != 0)
                    .map(|(joined, &who)| RoomMember {
                        member_id: who as u64 + 1,
                        joined_at_ms: joined as u64,
                        is_bot: who == 3,
                    })
                    .collect();
                for (owner_id, original_creator_id) in [(1, 1), (1, 2), (2, 1), (2, 3), (3, 3)] {
                    let ownership = RoomOwnership {
                        owner_id,
                        original_creator_id,
                    };
                    let decided =
                        decide_ownership(ownership, &members, OwnershipRequest::Reconcile);
                    let humans: Vec<_> = members.iter().filter(|member| !member.is_bot).collect();
                    let next = match decided.expect("a valid room") {
                        OwnershipDecision::EmptyRoom => {
                            assert!(humans.is_empty());
                            continue;
                        }
                        OwnershipDecision::Unchanged(same) => {
                            assert_eq!(same, ownership);
                            same
                        }
                        OwnershipDecision::Changed { next, .. } => {
                            assert!(!humans.iter().any(|human| human.member_id == owner_id));
                            next
                        }
                    };
                    assert!(humans.iter().any(|human| human.member_id == next.owner_id));
                    assert_eq!(next.original_creator_id, original_creator_id);
                    assert_eq!(
                        decide_ownership(next, &members, OwnershipRequest::Reconcile),
                        Ok(OwnershipDecision::Unchanged(next))
                    );
                }
            }
        }
    }

    fn crowded() -> RoomContext {
        RoomContext {
            room_number: 4_294_967_295,
            owner_name: "W".repeat(40),
            original_creator_name: "é".repeat(40),
            member_count: 3,
            owner_present: true,
            live_count: 1,
            user_limit: 10,
            game_name: "👾 ".repeat(20),
            stream_title: "live".into(),
            members_playing: 2,
            timestamp: 1_790_000_000,
            room_minutes: 90,
            game_minutes: 200,
            seed: 7,
            ..RoomContext::default()
        }
    }

    #[test]
    fn room_name_is_never_empty_or_over_100_characters() {
        let pieces = [
            "",
            " ",
            "a",
            "👾 ",
            "〢",
            "##",
            "$00#",
            "+#",
            "@@nato@@",
            "@@owner@@",
            "@@creator@@",
            "@@game_name@@",
            "@@stream_name@@",
            "@@slots@@",
            "@@party_state@@",
            "@@weekday@@",
            "@@unknown@@",
            "@@random_emoji@@",
            "<<one/many>>",
            "<<|>>",
            "[[a/b]]",
            "[[/]]",
            "[[list:none]]",
            "__rest/use__",
            "{{LIVE ??a//b}}",
            "\"\"upper:@@owner@@\"\"",
            "@@",
            "<<",
            "[[",
            "{{",
            "\"\"",
        ];
        let blank = RoomContext::default();
        let crowded = crowded();
        for picks in (1..=3).flat_map(|length| tuples(length, pieces.len())) {
            let template: String = picks.iter().map(|&pick| pieces[pick]).collect();
            for (room, fallback) in [(&blank, ""), (&blank, " 👾 "), (&crowded, "Lounge")] {
                let name = resolve_room_name(&template, room, fallback);
                let length = name.chars().count();
                assert!(
                    (1..=MAX_NAME_LEN).contains(&length),
                    "{template:?} gave {name:?}"
                );
                assert!(
                    !name.trim().is_empty() && name == name.trim_end(),
                    "{template:?} gave {name:?}"
                );
            }
        }
    }

    #[test]
    fn room_name_separator_is_stable_across_renames() {
        let pieces = ["👾", "⚔️", " ", "〢", "a", "\u{200d}", "🏽"];
        for picks in (0..=6).flat_map(|length| tuples(length, pieces.len())) {
            let name: String = picks.iter().map(|&pick| pieces[pick]).collect();
            let once = join_emoji_separator(&name);
            assert_eq!(join_emoji_separator(&once), once, "{name:?}");
        }
    }

    #[test]
    fn room_game_does_not_depend_on_who_is_listed_first() {
        let games = [None, Some("Ark"), Some("Bo"), Some("Cs")];
        for options in 0..4 {
            let options = GameOptions {
                force_single: options & 1 != 0,
                count_idle_toward_majority: options & 2 != 0,
                ..GameOptions::default()
            };
            for picks in (1..=5).flat_map(|length| tuples(length, games.len())) {
                let playing: Vec<Option<String>> = picks
                    .iter()
                    .map(|&pick| games[pick].map(str::to_owned))
                    .collect();
                let mut sorted = playing.clone();
                sorted.sort();
                let shown = resolve_majority_game(&playing, Some("Bo"), &options);
                assert_eq!(shown, resolve_majority_game(&sorted, Some("Bo"), &options));
                assert!(!shown.is_empty());
                let titles = majority_games(&playing, Some("Bo"), &options);
                assert!(titles.len() <= if options.force_single { 1 } else { 2 });
            }
        }
    }
}

mod lobby_cards {
    use super::*;
    use two_bot_core::lobby_beacon::*;

    const STEP: Duration = Duration::from_secs(5);

    #[test]
    fn lobby_card_edits_stay_ten_seconds_apart() {
        struct Card {
            beacon: Beacon,
            now: Duration,
            edited: Duration,
        }
        let start = || Card {
            beacon: Beacon::new(1, 1, "A".into(), Duration::ZERO, 0),
            now: Duration::ZERO,
            edited: Duration::ZERO,
        };
        let rooms: [&[u64]; 4] = [&[1], &[1, 2], &[2], &[]];
        every_sequence(8, &rooms, start, |card, humans| {
            card.now += STEP;
            card.beacon.observe(humans, None, card.now);
            if let Some(content) = card.beacon.edit(card.now) {
                let gap = card.now - card.edited;
                card.edited = card.now;
                ensure(gap >= Duration::from_secs(10), || {
                    format!("edited again after {gap:?}")
                })?;
                ensure(content == card.beacon.render(), || {
                    "posted an old state".into()
                })?;
                card.beacon.published(content);
            }
            Ok(())
        });
    }

    #[test]
    fn lobby_invites_once_per_solo_stay() {
        struct Stay {
            slot: Option<Dwell>,
            now: Duration,
            solo_since: Option<(u64, Duration)>,
            posted: bool,
        }
        let start = || Stay {
            slot: None,
            now: Duration::ZERO,
            solo_since: None,
            posted: false,
        };
        let timing = Timing::default();
        every_sequence(9, &[None, Some(1), Some(2)], start, |stay, starter| {
            stay.now += Duration::from_secs(40);
            if stay.solo_since.map(|(who, _)| who) != starter {
                stay.solo_since = starter.map(|who| (who, stay.now));
                stay.posted = false;
            }
            Dwell::observe(&mut stay.slot, starter, stay.now);
            let due = stay
                .slot
                .as_ref()
                .and_then(|dwell| dwell.due(stay.now, timing));
            let expected = stay
                .solo_since
                .filter(|(_, since)| !stay.posted && stay.now - *since >= timing.dwell);
            ensure(due == expected.map(|(who, _)| who), || {
                format!("due {due:?}, not {expected:?}")
            })?;
            if due.is_some() {
                stay.posted = true;
                stay.slot.as_mut().expect("a stay is due").mark_attempted();
            }
            Ok(())
        });
    }

    #[test]
    fn lobby_card_fits_with_the_longest_text() {
        for piece in ["*", "<", "@", "@here", "@everyone", "👾", "\u{200b}", "a"] {
            let long = piece.repeat(200);
            let mut beacon = Beacon::new(u64::MAX, 1, long.clone(), Duration::ZERO, u64::MAX);
            beacon.set_note(1, Some(long.clone()));
            beacon.observe(&[1, 2], Some(long), STEP);
            assert!(text_len(&beacon.render()) <= 2_000, "{piece:?}");
        }
    }
}

mod statistics {
    use super::*;
    use time::OffsetDateTime;
    use two_bot_core::game_activity::*;
    use two_bot_core::voice_heat::*;

    /// The sampler reads every 5 minutes and the saver writes past hours. A save can fail, and a
    /// retry can sample the same 5 minutes twice.
    #[test]
    fn voice_sample_is_counted_once_and_never_lost() {
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Sample,
            Wait(i64),
            Read,
            Saved,
        }
        #[derive(Default)]
        struct Hours {
            now: i64,
            live: Accumulator,
            read: Vec<HourBucket>,
            stored: BTreeMap<i64, i64>,
            seen: BTreeSet<i64>,
        }
        const HOUR: i64 = 3_600;
        let at = |second| OffsetDateTime::from_unix_timestamp(second).expect("a time");
        let hour = |bucket: &HourBucket| bucket.hour_start.unix_timestamp() / HOUR;
        let ops = [
            Op::Sample,
            Op::Wait(299),
            Op::Wait(300),
            Op::Wait(HOUR),
            Op::Read,
            Op::Saved,
        ];
        every_sequence(6, &ops, Hours::default, |hours, op| {
            match op {
                Op::Wait(seconds) => hours.now += seconds,
                Op::Sample => {
                    hours.live.record(at(hours.now), 3);
                    hours.seen.insert(hours.now / 300);
                }
                Op::Read => hours.read = hours.live.completed(at(hours.now)),
                Op::Saved => {
                    for bucket in &hours.read {
                        hours.stored.insert(hour(bucket), bucket.samples);
                    }
                    hours.live.acknowledge(&hours.read);
                }
            }
            let mut counted = hours.stored.clone();
            for bucket in hours.live.completed(at(hours.now + HOUR)) {
                ensure(bucket.occupancy_sum == 3 * bucket.samples, || {
                    format!("{bucket:?}")
                })?;
                counted.insert(hour(&bucket), bucket.samples);
            }
            let mut due = BTreeMap::new();
            for slot in &hours.seen {
                *due.entry(slot * 300 / HOUR).or_insert(0) += 1;
            }
            ensure(counted == due, || {
                format!("counted {counted:?}, sampled {due:?}")
            })
        });
    }

    #[test]
    fn game_time_in_voice_never_exceeds_game_time() {
        let game = |name: &str| ActivitySnapshot {
            activity_type: ActivityType::Playing,
            name: name.into(),
            application_id: None,
            details: None,
            state: None,
            party_size: None,
            assets: false,
            button_labels: Vec::new(),
            button_urls: Vec::new(),
            stream_url: None,
        };
        let spans: Vec<(i64, i64)> = tuples(2, 5).map(|p| (p[0] as i64, p[1] as i64)).collect();
        for seen in tuples(4, 3) {
            let deltas: Vec<PresenceDelta> = seen
                .iter()
                .enumerate()
                .map(|(minute, &playing)| PresenceDelta {
                    user_key: "m".into(),
                    observed_at_ms: minute as i64 * 60_000,
                    activities: [vec![], vec![game("Ark")], vec![game("Bo")]][playing].clone(),
                })
                .collect();
            for first in &spans {
                for second in &spans {
                    let voices: Vec<VoiceSpan> = [first, second]
                        .iter()
                        .map(|(join, leave)| VoiceSpan {
                            user_key: "m".into(),
                            join_ms: join * 45_000,
                            leave_ms: leave * 45_000,
                            self_stream: false,
                        })
                        .collect();
                    let sessions = sessionize(&deltas, &voices, 60_000);
                    for pair in sessions.windows(2) {
                        assert!(pair[0].started_at_ms < pair[1].started_at_ms);
                    }
                    for session in &sessions {
                        // Every time here is a multiple of 15 seconds.
                        let in_voice = (session.started_at_ms..session.ended_at_ms)
                            .step_by(15_000)
                            .filter(|now| {
                                voices.iter().any(|stay| {
                                    (stay.join_ms.min(stay.leave_ms)
                                        ..stay.join_ms.max(stay.leave_ms))
                                        .contains(now)
                                })
                            })
                            .count();
                        assert_eq!(
                            session.in_voice_ms,
                            in_voice as i64 * 15_000,
                            "{session:?} with stays {first:?} and {second:?}"
                        );
                    }
                    for row in aggregate_guild("g", &sessions) {
                        assert!(
                            (0..=row.total_play_ms).contains(&row.in_voice_ms),
                            "{row:?}"
                        );
                    }
                    let counted = sessions.len() as u64;
                    let rows = aggregate_guild("g", &sessions);
                    assert_eq!(
                        rows.iter().map(|row| row.session_count).sum::<u64>(),
                        counted
                    );
                }
            }
        }
    }

    #[test]
    fn expected_join_is_credited_once_and_only_within_30_seconds() {
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::Arc;
        use two_bot_core::expected_joins::ExpectedJoins;
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Expect,
            Join,
            Wait(i64),
        }
        struct Notes {
            real: ExpectedJoins,
            clock: Arc<AtomicI64>,
            noted_at: Option<i64>,
        }
        let start = || {
            let clock = Arc::new(AtomicI64::new(0));
            let reader = clock.clone();
            Notes {
                real: ExpectedJoins::with_clock(30, move || reader.load(Ordering::Relaxed)),
                clock,
                noted_at: None,
            }
        };
        let ops = [
            Op::Expect,
            Op::Join,
            Op::Wait(1),
            Op::Wait(14_999),
            Op::Wait(15_000),
        ];
        every_sequence(7, &ops, start, |notes, op| {
            let now = notes.clock.load(Ordering::Relaxed);
            match op {
                Op::Wait(millis) => notes.clock.store(now + millis, Ordering::Relaxed),
                Op::Expect => {
                    notes.real.expect(1, 2, "web".into());
                    notes.noted_at = Some(now);
                }
                Op::Join => {
                    let credited = notes.real.consume(1, 2).is_some();
                    let due = notes.noted_at.take().is_some_and(|at| now - at < 30_000);
                    ensure(credited == due, || {
                        format!("credited {credited}, due {due}")
                    })?;
                }
            }
            Ok(())
        });
    }

    #[test]
    fn leave_report_counts_every_joined_member_once() {
        super::leave_report::cases(3, |rows, roster, result| {
            let joined: BTreeSet<u64> = rows.iter().filter(|row| row.1).map(|row| row.0).collect();
            let counted = result.present + result.resolved + result.gaps.len();
            assert_eq!(counted, joined.len(), "{rows:?} with {roster:?} present");
        });
    }
}

mod welcome {
    use super::*;
    use two_bot_core::onboarding::*;

    #[test]
    fn next_event_is_the_next_sunday_at_8pm_in_new_york() {
        let changes = &zones::changes()["America/New_York"];
        let is_start = |now: &i64| {
            let (_, minutes) = changes[changes.partition_point(|(at, _)| at <= now) - 1];
            let local = now + i64::from(minutes) * 60;
            // Day 0 was a Thursday.
            local.rem_euclid(86_400) == 20 * 3_600 && (local.div_euclid(86_400) + 4) % 7 == 0
        };
        let starts: Vec<i64> = (1_767_225_600..2_145_916_800)
            .step_by(900)
            .filter(is_start)
            .collect();
        for pair in starts.windows(2) {
            let around = [pair[0] + 1, pair[0] + 3_599, pair[1] - 1];
            for now in (pair[0]..pair[1]).step_by(900).chain(around) {
                assert_eq!(
                    next_anchor_occurrence(now, SUNDAY_SQUAD),
                    pair[1],
                    "at {now}"
                );
                let shown = occurrence_context(now, SUNDAY_SQUAD);
                assert_eq!(shown.live, now < pair[0] + 3_600, "at {now}");
                assert_eq!(
                    shown.start_epoch,
                    pair[usize::from(!shown.live)],
                    "at {now}"
                );
            }
        }
    }

    #[test]
    fn welcome_says_happening_now_only_during_the_event() {
        let start = SUNDAY_SQUAD.series_start_epoch;
        for second in -180 * 60..180 * 60 {
            let text = anchor_welcome_text(1, start + second, SUNDAY_SQUAD);
            let (says, runs) = (
                text.contains("happening right now"),
                (0..3_600).contains(&second),
            );
            assert_eq!(
                says, runs,
                "{second} seconds after the start, the welcome says it runs: {says}"
            );
        }
    }

    #[test]
    fn game_menu_leaves_exactly_the_picked_games() {
        const PICKS: usize = 6;
        let picks = &GAME_PICKS[..PICKS];
        for (chosen, held) in (0..1 << PICKS).flat_map(|a| (0..1 << PICKS).map(move |b| (a, b))) {
            let bits = |mask: usize| (0..PICKS).filter(move |at| mask >> at & 1 == 1);
            let before: BTreeSet<&str> = bits(held)
                .map(|at| picks[at].role_id)
                .chain([PLATFORM_PICKS[0].role_id, "900000000000000001"])
                .collect();
            for stale in [false, true] {
                let keys: Vec<&str> = stale
                    .then_some("a-game-we-dropped")
                    .into_iter()
                    .chain(bits(chosen).map(|at| picks[at].key))
                    .collect();
                let roles: Vec<&str> = before.iter().copied().collect();
                let result = adjudicate_game_select(
                    OnboardingMode::Legacy,
                    &keys,
                    &roles,
                    &|_| true,
                    100_000_000_000_000_001,
                    false,
                )
                .expect("the menu is live");
                let after: BTreeSet<&str> = before
                    .iter()
                    .copied()
                    .filter(|role| !result.remove_role_ids.iter().any(|gone| gone == role))
                    .chain(result.add_role_ids.iter().map(String::as_str))
                    .collect();
                // A menu that names only dropped games is out of date and changes nothing.
                let wanted: BTreeSet<&str> = if stale && chosen == 0 {
                    before.clone()
                } else {
                    bits(chosen)
                        .map(|at| picks[at].role_id)
                        .chain([PLATFORM_PICKS[0].role_id, "900000000000000001"])
                        .collect()
                };
                assert_eq!(after, wanted, "{keys:?} with {before:?}");
                assert!(text_len(&result.reply) <= 2_000);
            }
        }
    }

    #[test]
    fn role_panel_leaves_exactly_what_was_picked() {
        use std::collections::HashSet;
        use two_bot_core::self_roles::*;
        const ROLES: [&str; 3] = ["1", "2", "3"];
        let panel = |mode, exclusive| SelfRolePanel {
            id: "panel".into(),
            channel_id: "5".into(),
            message_id: "6".into(),
            mode,
            exclusive,
            color: false,
            options: ROLES
                .iter()
                .map(|role| SelfRoleOption {
                    key: format!("k{role}"),
                    label: format!("Role {role}"),
                    role_id: (*role).into(),
                    permissions: "0".into(),
                    emoji: None,
                    description: None,
                })
                .collect(),
        };
        let apply = |held: &HashSet<String>, plan: &SelfRolePlan| -> HashSet<String> {
            held.iter()
                .filter(|role| !plan.remove_role_ids.contains(role))
                .chain(&plan.add_role_ids)
                .cloned()
                .collect()
        };
        let subset = |mask: usize| -> Vec<String> {
            (0..3)
                .filter(|at| mask >> at & 1 == 1)
                .map(|at| ROLES[at].to_string())
                .collect()
        };
        for (mask, exclusive) in (0..8).flat_map(|mask| [(mask, false), (mask, true)]) {
            let held: HashSet<String> = subset(mask).into_iter().chain(["9".into()]).collect();
            for wanted in 0..8 {
                let wanted = subset(wanted);
                let menu = panel(PanelMode::Select, exclusive);
                let plan = plan_select_delta(&menu, &held, &wanted);
                if exclusive && wanted.len() > 1 {
                    assert!(plan.is_err());
                    continue;
                }
                let after = apply(&held, &plan.expect("a plan"));
                let expected = wanted.iter().cloned().chain(["9".into()]).collect();
                assert_eq!(after, expected, "{held:?}, picked {wanted:?}");
            }
            for (role, remove) in ROLES
                .iter()
                .flat_map(|role| [(*role, false), (*role, true)])
            {
                let buttons = panel(PanelMode::Button, exclusive);
                let press = |held: &HashSet<String>| {
                    let key = format!("k{role}");
                    let plan =
                        plan_self_role_change(&buttons, &key, held, PanelMode::Button, remove);
                    apply(held, &plan.expect("a plan"))
                };
                let mut expected = held.clone();
                if remove {
                    expected.remove(role);
                } else {
                    if exclusive {
                        expected.retain(|held| held == "9");
                    }
                    expected.insert(role.into());
                }
                let after = press(&held);
                assert_eq!(after, expected, "{held:?}, {role}, remove {remove}");
                assert_eq!(press(&after), after);
            }
        }
    }
}

mod tickets {
    use super::*;
    use two_bot_core::tickets::*;

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Activate,
        Claim(&'static str),
        Close,
        Save,
        SaveLate,
        Reopen,
        FinishSaved,
        ChannelGone,
        RollBack,
        Delete,
    }

    #[test]
    fn ticket_channel_is_deleted_only_after_its_transcript_is_saved() {
        use Op::*;
        struct Case {
            ticket: Ticket,
            now: i64,
            closes: Vec<i64>,
            saved: bool,
            without_transcript: bool,
        }
        let start = |notice: Option<NoticeRecord>| Case {
            ticket: Ticket {
                id: "t".into(),
                guild_id: "1".into(),
                channel_id: None,
                opener_id: "2".into(),
                claimed_by: None,
                status: TicketStatus::Creating,
                created_at: 0,
                closing_started_at: None,
                closed_at: None,
                notice,
            },
            now: 0,
            closes: vec![-1],
            saved: false,
            without_transcript: false,
        };
        let ops = [
            Activate,
            Claim("a"),
            Claim("b"),
            Close,
            Save,
            SaveLate,
            Reopen,
            FinishSaved,
            ChannelGone,
            RollBack,
            Delete,
        ];
        let step = |case: &mut Case, op| {
            case.now += 1;
            let (now, before) = (case.now, case.ticket.clone());
            let ticket = &mut case.ticket;
            let token = *case.closes.last().expect("a close");
            let snapshot = || TranscriptSnapshot {
                content: "hello".into(),
                message_count: 1,
            };
            match op {
                Activate if ticket.notice.is_none() => drop(ticket.activate("7")),
                Activate => {
                    if ticket.start_notice("7").is_ok() {
                        ticket.confirm_notice("8").expect("the notice arrived");
                    }
                }
                Claim(who) => drop(ticket.claim(who)),
                Close => {
                    if ticket.begin_close(now).is_ok() {
                        case.closes.push(now);
                    }
                }
                Save => case.saved |= ticket.capture_close(token, now, snapshot()).is_ok(),
                SaveLate => {
                    for old in &case.closes[..case.closes.len() - 1] {
                        let saved = ticket.capture_close(*old, now, snapshot());
                        ensure(saved.is_err(), || "a replaced close still saved".into())?;
                    }
                }
                Reopen => drop(ticket.reopen_interrupted(token, case.saved)),
                // The store calls this only when it found a saved transcript.
                FinishSaved if case.saved => drop(ticket.recover_saved_close(token, now)),
                FinishSaved => {}
                ChannelGone => {
                    case.without_transcript |= ticket.abandon_unsaved_close(token, now).is_ok()
                }
                RollBack => case.without_transcript |= ticket.queue_open_rollback(now).is_ok(),
                Delete => {
                    if ticket.finish_cleanup(now).is_ok() {
                        ensure(case.saved || case.without_transcript, || {
                            "deleted without a transcript".into()
                        })?;
                    }
                }
            }
            ensure(
                before.status != TicketStatus::Closed || before == *ticket,
                || "a closed ticket changed".into(),
            )?;
            ensure(
                before.claimed_by.is_none() || before.claimed_by == ticket.claimed_by,
                || "the ticket changed hands".into(),
            )
        };
        // An older release recorded no notice. A new ticket opens once its notice has arrived.
        let chosen = NoticeRecord {
            terms: TranscriptNotice::TwoYears,
            delivery: NoticeDelivery::NotSent,
        };
        every_sequence(5, &ops, || start(None), step);
        every_sequence(5, &ops, || start(Some(chosen.clone())), step);
    }
}

mod feeds {
    use super::*;
    use two_bot_core::feeds::*;

    #[test]
    fn feed_post_fits_and_keeps_its_whole_link() {
        let feed = |kind| FeedRelay {
            id: "f".into(),
            guild_id: "1".into(),
            channel_id: "2".into(),
            kind,
            source: "https://example.com/feed".into(),
            enabled: true,
            last_checked_at: None,
            created_by: "3".into(),
            created_at: 0,
            updated_at: 0,
        };
        for kind in [FeedKind::Rss, FeedKind::Youtube, FeedKind::Twitch] {
            for url_length in [
                30, 1_000, 1_900, 1_970, 1_973, 1_974, 1_978, 1_979, 1_980, 2_000,
            ] {
                let mut url = String::from("https://example.com/");
                url.extend(std::iter::repeat_n('a', url_length - url.len()));
                for piece in ["a", "*", "\\", "\n", "🎮", "a*🎮"] {
                    for length in (0..=16)
                        .chain(70..=85)
                        .chain(385..=395)
                        .chain(965..=985)
                        .chain(1_940..=1_960)
                        .chain([1_999, 2_000, 2_050, 2_100])
                    {
                        let item = FeedItem {
                            key: "k".into(),
                            title: piece.repeat(length),
                            url: url.clone(),
                            published_at: None,
                        };
                        let Ok(post) = plan_post(&feed(kind), &item) else {
                            assert!(url_length > 1_970, "{kind:?} refused {url_length}");
                            continue;
                        };
                        let text = &post.content;
                        assert!(text_len(text) <= 2_000, "{kind:?} {piece:?} {length}");
                        let title = text
                            .strip_suffix(&format!("**\n{url}"))
                            .unwrap_or_else(|| panic!("cut link: {kind:?} {piece:?} {length}"));
                        let slashes = title.len() - title.trim_end_matches('\\').len();
                        assert_eq!(slashes % 2, 0, "the last slash hides the bold end");
                        assert!(!title.contains('\n'));
                    }
                }
            }
        }
    }

    #[test]
    fn feed_poll_never_overlaps_or_runs_early() {
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Begin,
            Finish,
            Wait(i64),
            Every(u64),
        }
        struct Case {
            real: FeedPollSchedule,
            now: i64,
            every: i64,
            last: Option<i64>,
            running: bool,
        }
        let start = || Case {
            real: FeedPollSchedule::new(60).expect("a schedule"),
            now: 0,
            every: 60_000,
            last: None,
            running: false,
        };
        let ops = [
            Op::Begin,
            Op::Finish,
            Op::Wait(1),
            Op::Wait(59_999),
            Op::Every(60),
            Op::Every(120),
        ];
        every_sequence(7, &ops, start, |case, op| {
            match op {
                Op::Wait(millis) => case.now += millis,
                Op::Finish => {
                    case.real.finish();
                    case.running = false;
                }
                Op::Every(seconds) => {
                    case.real.set_interval_seconds(seconds);
                    case.every = seconds as i64 * 1_000;
                }
                Op::Begin => {
                    let due = case.last.is_none_or(|last| case.now - last >= case.every);
                    let began = case.real.begin(case.now);
                    ensure(began == (due && !case.running), || {
                        format!("began {began}, due {due}, running {}", case.running)
                    })?;
                    if began {
                        (case.last, case.running) = (Some(case.now), true);
                    }
                }
            }
            Ok(())
        });
    }
}

mod room_queue {
    use super::*;
    use two_bot_core::voice_rooms::*;

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Limit(u64),
        Move(u64),
        Delete(u64),
        Next,
        Done,
        Fail,
        Limited,
        Wait(u64),
    }

    #[test]
    fn room_changes_happen_in_order_and_none_is_lost() {
        use Op::*;
        const GUILD: u64 = 1;
        #[derive(Default)]
        struct Case {
            real: ActionQueue,
            now: u64,
            running: Option<QueuedAction>,
            /// Per room, the ids that still have to happen, oldest first.
            owed: BTreeMap<u64, Vec<u64>>,
        }
        let ops = [
            Limit(7),
            Limit(8),
            Move(7),
            Delete(7),
            Next,
            Done,
            Fail,
            Limited,
            Wait(1_000),
            Wait(60_000),
        ];
        every_sequence(5, &ops, Case::default, |case, op| {
            let mut add = |room, action| {
                let id = case.real.enqueue(GUILD, action);
                case.owed.entry(room).or_default().push(id);
            };
            match op {
                Limit(room) => add(
                    room,
                    RoomAction::SetUserLimit {
                        channel_id: room,
                        user_limit: 5,
                    },
                ),
                Move(room) => add(
                    room,
                    RoomAction::MoveMember {
                        member_id: 3,
                        channel_id: room,
                    },
                ),
                Delete(room) => add(room, RoomAction::DeleteRoom { channel_id: room }),
                Wait(millis) => case.now += millis,
                Next => {
                    if let Some(action) = case.real.pop_due(GUILD, case.now) {
                        ensure(case.running.is_none(), || "two at once".into())?;
                        let room = action.action.channel_id().expect("a room");
                        ensure(case.owed[&room].first() == Some(&action.id), || {
                            format!("room {room} ran {} of {:?}", action.id, case.owed[&room])
                        })?;
                        case.running = Some(action);
                    }
                }
                Done | Fail | Limited => {
                    let Some(action) = case.running.take() else {
                        return Ok(());
                    };
                    let room = action.action.channel_id().expect("a room");
                    let known = match op {
                        Done => {
                            case.owed.get_mut(&room).expect("a room").remove(0);
                            case.real.mark_succeeded(&action)
                        }
                        Fail => case.real.mark_failed(action, "no".into(), case.now),
                        _ => case.real.mark_rate_limited(GUILD, 5_000, case.now, action),
                    };
                    ensure(known, || "the queue forgot what it runs".into())?;
                }
            }
            let owed: usize = case.owed.values().map(Vec::len).sum();
            let (urgent, deferred) = case.real.pending_counts(GUILD);
            let held = urgent + deferred + usize::from(case.running.is_some());
            ensure(held == owed, || format!("{owed} owed, {held} held"))
        });
    }

    #[test]
    fn room_is_renamed_every_five_minutes_at_most_and_ends_with_the_last_name() {
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Want(&'static str),
            Apply,
            Wait(u64),
        }
        #[derive(Default)]
        struct Case {
            real: RenameCoalescer,
            now: u64,
            live: String,
            wanted: String,
            renamed_at: Option<u64>,
        }
        const FIVE_MINUTES_MS: u64 = 5 * 60 * 1_000;
        let ops = [
            Op::Want("Ark"),
            Op::Want("Bo"),
            Op::Apply,
            Op::Wait(FIVE_MINUTES_MS - 1),
            Op::Wait(FIVE_MINUTES_MS),
        ];
        every_sequence(7, &ops, Case::default, |case, op| {
            match op {
                Op::Wait(millis) => case.now += millis,
                Op::Want(name) => {
                    case.real.propose(7, &case.live, name, case.now);
                    case.wanted = name.into();
                }
                Op::Apply => {
                    let allowed = case
                        .renamed_at
                        .is_none_or(|at| case.now - at >= FIVE_MINUTES_MS);
                    let due = case.real.take_due(case.now);
                    ensure(due.is_empty() || allowed, || format!("{due:?} too early"))?;
                    if let Some((_, name)) = due.into_iter().next() {
                        (case.live, case.renamed_at) = (name, Some(case.now));
                    }
                    ensure(!allowed || case.live == case.wanted, || {
                        format!("named {:?}, wanted {:?}", case.live, case.wanted)
                    })?;
                }
            }
            Ok(())
        });
    }
}

mod command_list {
    use super::*;
    use two_bot_core::custom_commands::*;

    #[test]
    fn command_list_shows_every_command_once_in_order() {
        for count in 0..=120 {
            for mix in 0..16 {
                let rows: Vec<StoredCommand> = (0..count)
                    .map(|at| StoredCommand {
                        guild_id: "1".into(),
                        name: format!("c{at:03}{}", "x".repeat([0, 9, 28, 28][(at % 4) & mix])),
                        description: "d".into(),
                        template: "t".into(),
                        text_trigger: (mix >> 2 & at & 1 == 1)
                            .then(|| format!("!{}", "_".repeat(31))),
                        enabled: at % 3 == 0,
                    })
                    .collect();
                let mut shown = Vec::new();
                for page in 1.. {
                    let Ok(text) = format_command_list_page(&rows, page) else {
                        break;
                    };
                    assert!(text_len(&text) <= 2_000, "page {page} of {count} rows");
                    let names = text.lines().filter_map(|line| line.strip_prefix('/'));
                    shown.extend(names.map(|line| line[..4].to_owned()));
                }
                let expected: Vec<_> = rows.iter().map(|row| row.name[..4].to_owned()).collect();
                assert_eq!(shown, expected);
            }
        }
    }
}

/// Every short history of joins and leaves for two members, through the real leave report.
mod leave_report {
    use super::tuples;
    use two_bot_core::member_leave_gap::{
        classify_leave_gaps, ClassifyResult, GapJoin, GapLeave, GapRosterMember,
    };

    const GUILD: u64 = 100_000_000_000_000_001;

    /// Calls `check` with each history as (member, joined) rows, who is present, and the report.
    pub fn cases(length: usize, mut check: impl FnMut(&[(u64, bool)], &[u64], &ClassifyResult)) {
        for picks in (1..=length).flat_map(|length| tuples(length, 4)) {
            let rows: Vec<(u64, bool)> = picks
                .iter()
                .map(|pick| (1 + (pick / 2) as u64, pick % 2 == 0))
                .collect();
            for present in 0..4u64 {
                let roster: Vec<u64> = (1..=2)
                    .filter(|member| present & (1 << (member - 1)) != 0)
                    .collect();
                let at = |minute: usize| format!("2026-01-01T00:0{minute}:00.000Z");
                let mut joins = Vec::new();
                let mut leaves = Vec::new();
                for (minute, &(member, joined)) in rows.iter().enumerate() {
                    if joined {
                        joins.push(GapJoin {
                            guild_id: GUILD,
                            member_id: Some(member),
                            occurred_at: at(minute),
                            source: "log".into(),
                        });
                    } else {
                        leaves.push(GapLeave {
                            guild_id: GUILD,
                            member_id: Some(member),
                            occurred_at: at(minute),
                        });
                    }
                }
                let members: Vec<GapRosterMember> = roster
                    .iter()
                    .map(|&member| GapRosterMember {
                        guild_id: GUILD,
                        member_id: Some(member),
                    })
                    .collect();
                let report = classify_leave_gaps(&joins, &leaves, &members, None, &[]);
                check(&rows, &roster, &report);
            }
        }
    }
}

/// `fixtures/zone_offsets.tsv` lists every offset change from 2026 through 2037 in the IANA database.
mod zones {
    use std::collections::{BTreeMap, BTreeSet};

    /// Each zone's offset changes: the second they take effect and the minutes from then on.
    pub fn changes() -> BTreeMap<&'static str, Vec<(i64, i32)>> {
        let mut changes: BTreeMap<&str, Vec<(i64, i32)>> = BTreeMap::new();
        for line in include_str!("fixtures/zone_offsets.tsv")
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
    /// one. It tries every day at noon UTC, and every quarter hour from a day before to a day after each
    /// real change. A wrong change that is undone before the next noon would go unnoticed.
    pub fn wrong() -> BTreeMap<&'static str, String> {
        const DAY: i64 = 86_400;
        let (first, end) = (1_767_225_600, 2_145_916_800);
        let mut wrong = BTreeMap::new();
        for (zone, changes) in changes() {
            let mut at = 0;
            let mut moments: BTreeSet<i64> = (first + DAY / 2..end).step_by(86_400).collect();
            for (change, _) in &changes {
                let near = (change - DAY..=change + DAY).step_by(900);
                moments.extend(near.filter(|now| (first..end).contains(now)));
            }
            for now in moments {
                while changes.get(at + 1).is_some_and(|(next, _)| *next <= now) {
                    at += 1;
                }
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
        wrong
    }
}

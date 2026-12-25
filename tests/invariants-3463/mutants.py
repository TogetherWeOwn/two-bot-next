#!/usr/bin/env python3
"""One plausible slip per rule that holds, to compare today's tests with the new checks.

    mutants.py list            the slips as TSV
    mutants.py groups          the same slips in even groups that never share a file, after the clean tree as group 0
    mutants.py plant TREE      build every slip into TREE, a throwaway copy. The file /tmp/inv-mutant
                               names the active ones, so one build serves every run.
    mutants.py swap ID FILE    make one slip in FILE for good, for the proofs

In each slip the text inside ⟦ ⟧ is replaced. `sql:` marks text inside an SQL string. All slips were
written before either side ran. Those in queue.rs were later rewritten for new code. Nothing may notice the
`harmless-*` controls.
"""
import sys
from pathlib import Path

CORE, MUSIC = "crates/core/src/", "crates/music-core/src/"
# id, rule it breaks, file, place, new text
SLIPS = [
    ("queue-limit", "queue_member_stays_within_their_limit", MUSIC + "queue.rs",
     ".is_some_and(|requester| ⟦self.request_count(requester) >= self.limits.per_member⟧)",
     "self.request_count(requester) > self.limits.per_member"),
    ("queue-restore", "queue_save_and_restore_loses_nothing", MUSIC + "queue.rs",
     "self.start(entry);\n                ⟦self.seek(position);⟧", "let _ = position;"),
    ("queue-loop", "queue_loop_keeps_every_requested_song", MUSIC + "queue.rs",
     "loop_mode == LoopMode::Queue && ⟦finished.request.is_some()⟧",
     "finished.request.is_some() && !self.upcoming.is_empty()"),
    ("queue-previous", "queue_previous_puts_the_interrupted_song_next", MUSIC + "queue.rs",
     "⟦self.upcoming.push_front(Entry {\n                priority: true,\n                ..entry\n            });⟧",
     "self.upcoming.push_back(Entry { priority: true, ..entry });"),
    ("queue-seek", "queue_position_stays_inside_the_song", MUSIC + "queue.rs",
     "Some(playing) if ⟦position <= playing.entry.track.duration⟧ =>",
     "position <= playing.entry.track.duration + Duration::from_secs(1)"),
    ("queue-autoplay", "autoplay_answer_is_dropped_once_anyone_queued_a_song", MUSIC + "queue.rs",
     "if ⟦self.autoplay_revision() != Some(revision)⟧", "revision > self.revision || self.autoplay_revision().is_none()"),
    ("queue-shuffle", "queue_shuffle_never_jumps_ahead_of_play_next", MUSIC + "queue.rs",
     "random_range(⟦first⟧..=self.upcoming.len())", "first.min(1)"),
    ("vote-rounding", "skip_vote_passes_exactly_at_the_percentage", MUSIC + "policy.rs",
     "let needed = ⟦(occupants.len() as u128 * u128::from(percent)).div_ceil(100)⟧;",
     "occupants.len() as u128 * u128::from(percent) / 100"),
    ("vote-leavers", "skip_vote_forgets_people_who_left", MUSIC + "policy.rs",
     "⟦self.voters.retain(|voter| occupants.contains(voter));⟧", ""),
    ("lease-expired", "voice_lease_gives_a_new_session_only_when_free", MUSIC + "lease.rs",
     "if ⟦self.expiry.is_some()⟧ {", "self.expiry.is_some_and(|expiry| expiry.is_none_or(|expiry| now < expiry))"),
    ("lease-stale", "voice_lease_ignores_every_old_session", MUSIC + "lease.rs",
     "if ⟦self.session != session⟧ || self.expiry.is_none()", "self.session.epoch != session.epoch"),
    ("lease-exit", "voice_lease_stays_taken_until_the_exit_is_confirmed", MUSIC + "lease.rs",
     "|| ⟦self.expiry != Some(None)⟧", "self.expiry.is_none()"),
    ("room-second-look", "voice_room_is_left_as_empty_only_after_a_second_look", MUSIC + "occupancy.rs",
     "(Presence::Empty, Some(deadline)) if ⟦sent >= deadline⟧", "now >= deadline"),
    ("room-people", "voice_room_with_people_is_kept", MUSIC + "occupancy.rs",
     "(Presence::Occupied, _) if signalled => ⟦self.check(now)⟧", "self.end(End::Empty)"),
    ("room-limit", "voice_room_is_left_after_two_minutes_without_an_answer", MUSIC + "occupancy.rs",
     "⟦(now >= self.limit())⟧.then(", "(now > self.limit())"),
    ("room-restart", "voice_room_two_minutes_restart_only_on_a_real_answer", MUSIC + "occupancy.rs",
     "if ⟦presence == Presence::Empty || (presence == Presence::Occupied && !signalled)⟧ {", "!signalled"),
    ("room-ended", "voice_room_ends_once", MUSIC + "occupancy.rs",
     "⟦(!self.ended).then_some(wake.min(self.next_check))⟧", "Some(wake.min(self.next_check))"),
    ("room-wake", "voice_room_timer_never_fires_early_or_spins", MUSIC + "occupancy.rs",
     "|deadline| ⟦deadline.min(self.limit())⟧", "deadline.saturating_add(1).min(self.limit())"),
    ("socket-wake", "voice_socket_is_never_silent_past_two_seconds", MUSIC + "timers.rs",
     "⟦keepalive.min(idle).min(occupancy)⟧", "keepalive.saturating_add(1_000).min(idle).min(occupancy)"),
    ("idle-cancel", "voice_session_leaves_when_idle", MUSIC + "timers.rs",
     "if ⟦!self.idle_due(now)⟧ {", "self.idle_since.is_some()"),
    ("end-again", "voice_session_does_nothing_after_its_end", MUSIC + "timers.rs",
     "if ⟦self.ended⟧ {\n            return Vec::new();", "self.ended && self.idle_since.is_some()"),
    ("group-full", "group_signup_never_oversells_a_role", CORE + "lfg.rs",
     "if ⟦used_slots >= u64::from(slots)⟧ {", "used_slots > u64::from(slots)"),
    ("group-card", "group_card_always_fits_and_names_its_id", CORE + "lfg.rs",
     '⟦format!("{}{footer}", truncate_utf16(&content, budget))⟧',
     'truncate_utf16(&format!("{content}{footer}"), crate::message_safety::CONTENT_LIMIT)'),
    ("gift-order", "giveaway_draw_is_fair_to_order_and_never_repeats_a_winner", CORE + "giveaway.rs",
     "let mut order = eligible_user_ids.to_vec();\n    ⟦order.sort();⟧", ""),
    ("gift-reroll", "giveaway_reroll_replaces_one_seat_and_keeps_the_rest", CORE + "giveaway.rs",
     "if ⟦!next.contains(id)⟧ {", "!next.contains(id) || winner == replaced_user_id"),
    ("gift-cancel", "giveaway_never_leaves_drawn_or_cancelled", CORE + "giveaway.rs",
     "_ => ⟦Err(GiveawayError::InvalidTransition(status, event))⟧,",
     "match (status, event) { (GiveawayStatus::Drawn, GiveawayEvent::Cancel) => Ok(GiveawayStatus::Cancelled), "
     "_ => Err(GiveawayError::InvalidTransition(status, event)) }"),
    ("level-edge", "level_matches_xp_for_every_storable_total", CORE + "leveling.rs",
     "if ⟦total_xp_for_level(mid) <= xp⟧ {", "total_xp_for_level(mid) < xp"),
    ("xp-ladder", "message_xp_tops_out_at_100_a_day", CORE + "leveling.rs",
     "if ⟦input.daily_award_index < 10⟧ {", "input.daily_award_index < 11"),
    ("decay-again", "decay_is_the_same_however_the_weeks_are_split", CORE + "leveling.rs",
     "⟦seasonal_decay_total_weeks(days_inactive).saturating_sub(already_applied)⟧",
     "seasonal_decay_total_weeks(days_inactive).saturating_sub(already_applied.min(1))"),
    ("season-monday", "seasons_change_only_on_a_monday_and_never_repeat", CORE + "leveling.rs",
     "if ⟦days >= monday_aligned_season_start_days(year, quarter)⟧ {",
     "days > monday_aligned_season_start_days(year, quarter)"),
    ("clock-millis", "stored_times_round_trip_and_sort_as_text", CORE + "funnel.rs",
     '⟦format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")⟧',
     'format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis}Z")'),
    ("post-interval", "repeating_post_is_never_early_and_never_twice", CORE + "scheduled.rs",
     "⟦ran_at_ms.saturating_add(interval_seconds as u64 * 1_000)⟧",
     "(ran_at_ms / 60_000 * 60_000).saturating_add(interval_seconds as u64 * 1_000)"),
    ("post-id", "exact_schedule_id_always_resolves", CORE + "scheduled.rs",
     ".filter(|id| ⟦*id == prefix || id.starts_with(prefix)⟧)", "id.len() > prefix.len() && id.starts_with(prefix)"),
    ("post-pages", "schedule_list_shows_every_row_once_in_order", CORE + "scheduled.rs",
     "schedule_list_page_indicator(total_guess as i64, total_guess as i64)\n            );\n"
     "            ⟦crate::message_safety::text_len(&widest)⟧", "crate::message_safety::text_len(&widest) / 2"),
    ("zone-week", "time_zones_match_the_iana_database_until_2037", CORE + "voice_time_zone.rs",
     "let start = ⟦at(nth_sunday(year, 10, 1), 120 - standard)⟧;", "at(nth_sunday(year, 10, 1), 180 - standard)"),
    ("room-number", "new_room_gets_the_lowest_free_number", CORE + "voice_placement.rs",
     "⟦taken.sort_unstable();⟧", ""),
    ("room-slot", "new_room_lands_in_its_slot_and_moves_nothing_else", CORE + "voice_placement.rs",
     "if ⟦upper - lower > 1⟧ {", "upper - lower >= 1"),
    ("room-repair", "room_order_repair_settles_after_one_pass", CORE + "voice_placement.rs",
     "if ⟦rank == index && unique⟧ {", "rank == index"),
    ("room-owner", "room_with_a_human_always_has_a_present_human_owner", CORE + "voice_ownership.rs",
     ".filter(|m| ⟦!m.is_bot⟧)\n        .min_by_key", "!m.is_bot || members.len() > 2"),
    ("name-trim", "room_name_is_never_empty_or_over_100_characters", CORE + "voice_naming.rs",
     "⟦out = out.trim_end().to_string();⟧\n    if out.is_empty() {\n        let fallback", ""),
    ("name-separator", "room_name_separator_is_stable_across_renames", CORE + "voice_naming.rs",
     "Some(tail) => (⟦tail.trim_start_matches(char::is_whitespace)⟧, true)", "{ let _ = tail; spaceless }"),
    ("name-tie", "room_game_does_not_depend_on_who_is_listed_first", CORE + "voice_naming.rs",
     "ranked.sort_by(|a, b| ⟦b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))⟧);", "b.1.cmp(&a.1)"),
    ("card-interval", "lobby_card_edits_stay_ten_seconds_apart", CORE + "lobby_beacon.rs",
     "⟦self.last_attempt = now;⟧\n        Some(desired)", ""),
    ("card-again", "lobby_invites_once_per_solo_stay", CORE + "lobby_beacon.rs",
     "if ⟦slot.as_ref().map(|dwell| dwell.starter) != starter⟧ {",
     "starter.is_some() && slot.as_ref().map(|dwell| dwell.starter) != starter"),
    ("card-length", "lobby_card_fits_with_the_longest_text", CORE + "lobby_beacon.rs",
     "⟦field(value, MAX_NOTE_LENGTH)⟧", "field(value, 1_000)"),
    ("heat-slot", "voice_sample_is_counted_once_and_never_lost", CORE + "voice_heat.rs",
     "if ⟦entry.slots & mask != 0⟧ {", "entry.slots == mask"),
    ("game-overlap", "game_time_in_voice_never_exceeds_game_time", CORE + "game_activity.rs",
     "if ⟦start <= current_end⟧ {", "end <= current_end"),
    ("join-note", "expected_join_is_credited_once_and_only_within_30_seconds", CORE + "expected_joins.rs",
     "⟦self.notes.insert((guild_id, member_id), (source, t));⟧",
     "self.notes.entry((guild_id, member_id)).or_insert((source, t));"),
    ("leave-present", "leave_report_counts_every_joined_member_once", CORE + "member_leave_gap.rs",
     "⟦result.resolved += 1;⟧", "result.resolved += usize::from(!on_roster.contains(&key));"),
    ("gift-pause", "giveaway_draws_once_and_a_pause_costs_no_time", CORE + "giveaway_store.rs",
     "sql:status = 'open'⟦ AND claim_token IS NULL⟧\n          RETURNING *", ""),
    ("gift-places", "giveaway_never_takes_more_entries_than_places", CORE + "giveaway_store.rs",
     "if ⟦count >= i64::from(row.max_entries)⟧ {", "count > i64::from(row.max_entries)"),
    ("group-move", "group_member_holds_one_seat_and_a_failed_move_keeps_it", CORE + "lfg_store.rs",
     "sql:⟦role_key = excluded.role_key, ⟧joined_at = excluded.joined_at", ""),
    ("group-lock", "group_seats_are_never_oversold_in_a_rush", CORE + "lfg_store.rs",
     '.bind(⟦format!("lfg:{guild_id}:{id}")⟧)\n        .execute(&mut *tx)\n        .await?;\n'
     '    let post: Option<(String,)> = sqlx::query_as(\n        "SELECT CASE WHEN starts_at',
     'format!("lfg:{guild_id}:{id}:{user_id}")'),
    ("voice-cap", "voice_xp_is_five_a_minute_up_to_120_a_day", CORE + "leveling_store.rs",
     "let amount = ⟦base.min(remaining)⟧;", "base"),
    ("level-total", "level_total_is_the_sum_of_its_awards", CORE + "leveling_store.rs",
     ".bind(0_i64)\n    .bind(⟦amount as i64⟧)", "base as i64"),
    ("post-doubt", "scheduled_post_is_sent_once_per_occurrence", CORE + "scheduled_store.rs",
     "sql:AND enabled⟦ AND delivery_uncertain = FALSE⟧ AND occurrence_nonce", ""),
    ("sticky-doubt", "sticky_is_reposted_by_one_worker_at_a_time", CORE + "sticky.rs",
     "sql:⟦AND NOT delivery_uncertain⟧\n                AND (claim_token IS NULL", ""),
    ("live-start", "stream_is_announced_by_one_worker", CORE + "stream_live_store.rs",
     "sql:SET send_started_at = clock_timestamp()\n         WHERE dedup_key = $1 AND claim_token = $2\n"
     "           AND delivered_at IS NULL⟦ AND send_started_at IS NULL⟧", ""),
    ("event-start", "next_event_is_the_next_sunday_at_8pm_in_new_york", CORE + "onboarding.rs",
     "if ⟦start > now_secs⟧ {", "start >= now_secs"),
    ("menu-stale", "game_menu_leaves_exactly_the_picked_games", CORE + "onboarding.rs",
     "if ⟦plan.role_ids.is_empty()⟧ {", "!plan.unknown_keys.is_empty()"),
    ("panel-clear", "role_panel_leaves_exactly_what_was_picked", CORE + "self_roles.rs",
     ".filter(|o| ⟦current.contains(o.role_id.as_str()) && !desired.contains(o.role_id.as_str())⟧)",
     "!desired.is_empty() && current.contains(o.role_id.as_str()) && !desired.contains(o.role_id.as_str())"),
    ("ticket-late", "ticket_channel_is_deleted_only_after_its_transcript_is_saved", CORE + "tickets.rs",
     "self.status != TicketStatus::Closing\n            || ⟦self.closing_started_at != Some(expected_started_at)⟧",
     "self.closing_started_at.is_none()"),
    ("feed-link", "feed_post_fits_and_keeps_its_whole_link", CORE + "feeds.rs",
     "truncate_escaped_markdown(&title, ⟦DISCORD_MESSAGE_CONTENT_LIMIT - fixed_units⟧)",
     "DISCORD_MESSAGE_CONTENT_LIMIT - prefix.len()"),
    ("feed-overlap", "feed_poll_never_overlaps_or_runs_early", CORE + "feeds.rs",
     "if ⟦self.running || now_ms < self.next_ms⟧ {", "now_ms < self.next_ms"),
    ("feed-recover", "feed_item_is_posted_once", CORE + "feeds_store.rs",
     "(reclaimed == 1).then_some(⟦DeliveryClaim::Recovered⟧)", "DeliveryClaim::Fresh"),
    ("answer-time", "event_answer_is_the_last_one_each_member_gave", CORE + "rsvp_store.rs",
     "sql:status = excluded.status, ⟦responded_at = excluded.responded_at⟧", "responded_at = event_rsvps.responded_at"),
    ("room-order", "room_changes_happen_in_order_and_none_is_lost", CORE + "voice_rooms.rs",
     "if channel.is_some_and(|ch| ⟦waiting_channels.contains(&ch)⟧) {",
     "waiting_channels.contains(&ch) && queued.not_before_ms > now_ms"),
    ("rename-again", "room_is_renamed_every_five_minutes_at_most_and_ends_with_the_last_name", CORE + "voice_rooms.rs",
     "⟦inner.applied_at_ms.insert(id, now_ms);⟧", "inner.applied_at_ms.entry(id).or_insert(now_ms);"),
    ("command-page", "command_list_shows_every_command_once_in_order", CORE + "custom_commands.rs",
     "let body_limit = ⟦MAX_RENDERED_CHARS.saturating_sub(reserved)⟧;", "MAX_RENDERED_CHARS"),
    ("harmless-queue", "none", MUSIC + "queue.rs",
     ".rposition(|queued| ⟦queued.requester() == entry.requester()⟧)", "entry.requester() == queued.requester()"),
    ("harmless-level", "none", CORE + "leveling.rs",
     "⟦duration_seconds / 60⟧", "(duration_seconds - duration_seconds % 60) / 60"),
    ("harmless-group", "none", CORE + "lfg_store.rs",
     "sql:⟦AND user_id <> $3⟧", "AND NOT (user_id = $3)"),
]
SWITCH = '''//! Added by tests/invariants-3463/mutants.py to a throwaway copy.
pub fn on(id: &str) -> bool {
    static ACTIVE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let active = ACTIVE.get_or_init(|| std::fs::read_to_string("/tmp/inv-mutant").unwrap_or_default());
    active.split(',').any(|slip| slip == id)
}
'''


def locate(text, place, slip):
    """Start and end of the marked piece. `place` must occur exactly once."""
    place = place.removeprefix("sql:")
    before, rest = place.split("⟦")
    old, after = rest.split("⟧")
    assert text.count(before + old + after) == 1, f"{slip}: found {text.count(before + old + after)} times"
    start = text.index(before + old + after) + len(before)
    return start, start + len(old)


def plant(tree):
    # Work on positions in the original text, last one first, so no slip lands inside another.
    by_file = {}
    for slip, _, file, place, new in SLIPS:
        text = (tree / file).read_text()
        start, end = locate(text, place, slip)
        old = text[start:end]
        if place.startswith("sql:"):
            left, right = text.rindex('"', 0, start), text.index('"', end) + 1
            new = text[left:start] + new + text[end:right]
            start, end, old = left, right, text[left:right]
        choice = f'if crate::inv::on("{slip}") {{ {new} }} else {{ {old} }}'
        by_file.setdefault(file, []).append((start, end, choice if old.endswith(";") else f"({choice})"))
    for file, edits in by_file.items():
        text = (tree / file).read_text()
        for start, end, choice in sorted(edits, reverse=True):
            text = text[:start] + choice + text[end:]
        (tree / file).write_text(text)
    for source in (CORE, MUSIC):
        (tree / source / "inv.rs").write_text(SWITCH)
        with (tree / source / "lib.rs").open("a") as lib:
            lib.write("\npub mod inv;\n")


def groups():
    """Spread the slips over as many groups as the busiest file has slips."""
    files = [slip[2] for slip in SLIPS]
    filled = [[] for _ in range(max(map(files.count, files)))]
    for slip in sorted(SLIPS, key=lambda slip: -files.count(slip[2])):
        min((group for group in filled if slip[2] not in [other[2] for other in group]), key=len).append(slip)
    return [[("clean", "none", "none")], *filled]


match sys.argv[1:]:
    case ["groups"]:
        for number, group in enumerate(groups()):
            for slip, rule, file, *_ in group:
                print(number, slip, rule, file, sep="\t")
    case ["list"]:
        for slip, rule, file, place, new in SLIPS:
            old = place[place.index("⟦") + 1:place.index("⟧")]
            print(slip, rule, file, " ".join(old.split()), " ".join(new.split()) or "(removed)", sep="\t")
    case ["plant", tree]:
        plant(Path(tree))
    case ["swap", wanted, file]:
        [(_, _, _, place, new)] = [slip for slip in SLIPS if slip[0] == wanted]
        text = Path(file).read_text()
        start, end = locate(text, place, wanted)
        Path(file).write_text(text[:start] + new + text[end:])
    case _:
        sys.exit(__doc__)

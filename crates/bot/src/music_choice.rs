//! The `/music play` suggestion line, spelled the way Euphony's `/play` spells it:
//! `Title 🅴 – Artists [m:ss]`.

use std::time::Duration;

use music_core::card::format_duration;

/// Euphony cuts a suggestion at 90 UTF-16 units, 10 under Discord's 100-character limit,
/// so the cut is the same however Discord counts.
const LIMIT: usize = 90;
const ELLIPSIS: &str = "...";

/// Euphony pads the explicit badge and the duration with non-breaking spaces, which Discord keeps.
const NBSP: char = '\u{a0}';
const EXPLICIT: &str = "\u{a0}\u{1F174}\u{a0}";

/// The suggestion name for a song. A song with no duration or no artist leaves that part out.
pub fn choice_name(title: &str, artist: &str, duration_ms: Option<u32>, explicit: bool) -> String {
    let badge = if explicit { EXPLICIT } else { "" };
    let mut name = format!("{title} {badge}");
    if !artist.is_empty() {
        name.push_str(" \u{2013} ");
        name.push_str(artist);
    }
    if let Some(ms) = duration_ms {
        let length = format_duration(Duration::from_millis(u64::from(ms)));
        name.push_str(&format!("{NBSP} [{length}]"));
    }
    if name.encode_utf16().count() <= LIMIT {
        return name;
    }
    let mut room = LIMIT - ELLIPSIS.len();
    let mut cut = String::new();
    for ch in name.chars() {
        match room.checked_sub(ch.len_utf16()) {
            Some(left) => room = left,
            None => break,
        }
        cut.push(ch);
    }
    cut + ELLIPSIS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(text: &str) -> usize {
        text.encode_utf16().count()
    }

    #[test]
    fn a_plain_song_has_two_spaces_before_the_dash_and_a_bracketed_length() {
        let name = choice_name(
            "Sugar, We're Goin Down",
            "Fall Out Boy",
            Some(229_000),
            false,
        );
        assert_eq!(
            name,
            "Sugar, We're Goin Down  \u{2013} Fall Out Boy\u{a0} [3:49]"
        );
    }

    #[test]
    fn an_explicit_song_carries_the_squared_e_between_non_breaking_spaces() {
        let name = choice_name("Sugar", "Maroon 5", Some(235_000), true);
        assert_eq!(
            name,
            "Sugar \u{a0}\u{1F174}\u{a0} \u{2013} Maroon 5\u{a0} [3:55]"
        );
    }

    #[test]
    fn artists_arrive_already_joined_and_long_songs_show_hours() {
        let name = choice_name("Mix", "Ty Dolla $ign, The Weeknd", Some(3_728_000), false);
        assert_eq!(
            name,
            "Mix  \u{2013} Ty Dolla $ign, The Weeknd\u{a0} [1:02:08]"
        );
    }

    #[test]
    fn a_missing_length_or_artist_leaves_that_part_out() {
        assert_eq!(
            choice_name("Song", "Band", None, false),
            "Song  \u{2013} Band"
        );
        assert_eq!(
            choice_name("Song", "", Some(61_000), false),
            "Song \u{a0} [1:01]"
        );
    }

    #[test]
    fn a_long_artist_list_is_cut_at_90_with_three_dots_and_loses_the_length() {
        let artists =
            "Pyotr Ilyich Tchaikovsky, Lior Rosner, Scott Dunn, Royce Hall Orchestra, More";
        let name = choice_name(
            "Dance of the Sugar Plum Fairy",
            artists,
            Some(120_000),
            false,
        );
        assert_eq!(units(&name), 90);
        assert!(name.ends_with("Scott Dunn, Roy..."), "{name}");
    }

    #[test]
    fn a_long_title_is_cut_at_90_too() {
        let title = "The Nutcracker, Op. 71, TH 14, Act II: No. 14c, Var. II. Dance of the Sugar-Plum Fairy and more";
        let name = choice_name(title, "Tchaikovsky", Some(120_000), false);
        assert_eq!(units(&name), 90);
        assert!(name.starts_with("The Nutcracker, Op. 71"));
        assert!(name.ends_with("..."));
    }

    #[test]
    fn a_line_of_exactly_90_is_kept_and_91_is_cut() {
        let at = |title: &str| choice_name(title, "A", None, false);
        let fill = 90 - units(&at(""));
        assert_eq!(units(&at(&"x".repeat(fill))), 90);
        assert!(!at(&"x".repeat(fill)).ends_with("..."));
        assert!(at(&"x".repeat(fill + 1)).ends_with("..."));
        assert_eq!(units(&at(&"x".repeat(fill + 1))), 90);
    }

    #[test]
    fn the_cut_counts_utf16_units_and_never_splits_a_pair() {
        // Each note is one char and two UTF-16 units.
        let name = choice_name(&"\u{1F3B5}".repeat(60), "A", None, false);
        assert!(units(&name) <= 90);
        assert!(name.chars().count() < 60);
        assert!(name.ends_with("\u{1F3B5}..."));
        assert!(units(&name) <= 100);
    }

    #[test]
    fn non_latin_titles_pass_through() {
        let name = choice_name("傷口にお砂糖", "CARAMEL CANDiD", Some(178_000), false);
        assert_eq!(name, "傷口にお砂糖  \u{2013} CARAMEL CANDiD\u{a0} [2:58]");
    }
}

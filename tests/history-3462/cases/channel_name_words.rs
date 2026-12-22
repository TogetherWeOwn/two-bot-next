//! Fix 151749199 (#1140): channels such as `login-help` or `blog` count as member conversation.
//! The old code skipped every channel whose name merely contained `log`, `audit` or `wick`.

use proptest::prelude::*;
use two_bot_cutover::message_scan::is_conversation_channel;

const TALK: [&str; 11] = [
    "blog",
    "catalogs",
    "dialog",
    "dialogue",
    "login",
    "logic",
    "prologue",
    "auditions",
    "auditorium",
    "wicked",
    "candlewick",
];
const BOT_OUTPUT: [&str; 6] = ["log", "logs", "audit", "wick", "modmail", "modlogs"];
const PLAIN: [&str; 4] = ["chat", "help", "movies", "team"];

proptest! {
    #![proptest_config(history_3462::config(256))]

    #[test]
    fn only_whole_words_mark_bot_output(
        talk in prop::sample::select(&TALK[..]),
        bot in prop::sample::select(&BOT_OUTPUT[..]),
        plain in prop::sample::select(&PLAIN[..]),
        separator in prop::sample::select(vec!["-", "_", " ", "・"]),
        plain_first in any::<bool>(),
        upper in any::<bool>(),
    ) {
        let channel = |word: &str| {
            let name = if plain_first { format!("{plain}{separator}{word}") } else { format!("{word}{separator}{plain}") };
            if upper { name.to_uppercase() } else { name }
        };
        prop_assert!(is_conversation_channel(&channel(talk), "Community", 0), "skipped {}", channel(talk));
        prop_assert!(is_conversation_channel(plain, &channel(talk), 0), "skipped category {}", channel(talk));
        prop_assert!(!is_conversation_channel(&channel(bot), "Community", 0), "kept {}", channel(bot));
    }
}

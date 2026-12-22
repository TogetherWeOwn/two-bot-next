//! Fix 71032927a (#3224): preparing a command list never changes who answers `/music`.
//! Only the list Discord accepted may, or a rejected update leaves the command unanswered.

use proptest::prelude::*;
use two_bot_core::commands::CustomCommand;
use two_bot_core::router::{InteractionRouter, RouterGates};

fn router() -> InteractionRouter {
    InteractionRouter::new(RouterGates {
        configured_guild: Some(10),
        scorecard: false,
        automations: true,
        announcements: false,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    })
}

proptest! {
    #![proptest_config(history_3462::config(128))]

    #[test]
    fn a_prepared_command_list_does_not_change_the_owner(
        lyrics in any::<bool>(),
        saved in prop::collection::vec(prop::sample::subsequence(vec!["music", "faq", "hello"], 0..=3), 1..4),
    ) {
        let router = router();
        router.enable_music(lyrics);
        prop_assert!(!router.music_owns_command("music"), "owned before any list was accepted");
        for names in saved {
            let commands: Vec<CustomCommand> = names
                .iter()
                .map(|name| CustomCommand {
                    name: (*name).to_owned(),
                    description: "example".to_owned(),
                    enabled: true,
                })
                .collect();
            let prepared = router.publish_set(&commands).expect("a command list");
            prop_assert!(prepared.iter().any(|command| command.name == "music"));
            prop_assert!(!router.music_owns_command("music"), "owned after preparing {:?}", names);
        }
    }
}

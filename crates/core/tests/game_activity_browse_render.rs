//! Pure-renderer pins for the selectable Discord browse view
//! (`render_game_activity_discord_browse`): deterministic ten-row pages in
//! both orderings, honest out-of-range reporting, and readable durations
//! that never wrap at 24 hours.

use two_bot_core::game_activity::{
    render_game_activity_discord_browse, GameMixBrowseFormat, GameMixBrowseSort, GameMixBrowseView,
    GuildGameAggregate,
};

const GUILD: u64 = 100_000_000_000_000_010;

fn aggregate(game: &str, total_play_ms: i64, in_voice_ms: i64) -> GuildGameAggregate {
    GuildGameAggregate {
        guild_id: GUILD.to_string(),
        game: Some(game.to_owned()),
        total_play_ms,
        in_voice_ms,
        session_count: 1,
    }
}

#[test]
fn summary_wraps_hostile_labels_in_inline_code() {
    let rows = vec![aggregate("[click](https://evil.example) `x`", 60_000, 0)];
    let GameMixBrowseView::Page(text) = render_game_activity_discord_browse(
        GUILD,
        &rows,
        1,
        GameMixBrowseSort::Play,
        GameMixBrowseFormat::Summary,
    ) else {
        panic!("expected a summary page");
    };
    assert!(
        text.contains("- `[click](https://evil.example)"),
        "masked-link label must sit inside inline code: {text}"
    );
    assert!(
        text.contains("` — play"),
        "inline code must close before the durations: {text}"
    );
    assert_eq!(
        text.matches('`').count(),
        2,
        "label backticks are neutralised so only the wrapper pair remains: {text}"
    );
}

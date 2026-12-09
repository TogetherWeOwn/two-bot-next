//! Renderer boundary tests supplement the protected dispatched-list acceptance.
#![cfg(test)]

use super::{list::render_active_list, *};

fn saved_row(index: usize) -> GiveawayRow {
    let at = OffsetDateTime::from_unix_timestamp(253_402_300_799).expect("fixture time");
    GiveawayRow {
        guild_id: u64::MAX.to_string(),
        id: format!("draw-{index:02}-{}", "x".repeat(56)),
        prize: "@everyone 🎁 *prize* ".repeat(10),
        channel_id: u64::MAX.to_string(),
        message_id: u64::MAX.to_string(),
        created_by: "1".into(),
        winners_count: 1,
        ends_at: at,
        status: "open".into(),
        requirements_json: serde_json::json!({}),
        max_entries: 100,
        draw_nonce: "not-for-display".into(),
        claim_token: Some("not-for-display".into()),
        claimed_at: None,
        paused_at: None,
        announced_at: None,
        created_at: at,
        updated_at: at,
    }
}

#[test]
fn malformed_saved_snowflakes_never_become_links() {
    for invalid in [
        "",
        "pending",
        "0",
        "01",
        "+1",
        "-1",
        "18446744073709551616",
        "1/2",
        "1\n2",
    ] {
        let mut row = saved_row(0);
        row.message_id = invalid.into();
        let text = render_active_list(&[row.clone()]);
        assert!(text.contains("message unconfirmed"), "{invalid:?}");
        assert!(!text.contains("https://discord.com"));
        row.channel_id = invalid.into();
        let text = render_active_list(&[row.clone()]);
        assert!(text.contains("destination unavailable"), "{invalid:?}");
        assert!(!text.contains("https://discord.com"));
        row.channel_id = "1".into();
        row.message_id = "2".into();
        row.guild_id = invalid.into();
        let text = render_active_list(&[row]);
        assert!(text.contains("destination unavailable"), "{invalid:?}");
        assert!(!text.contains("https://discord.com"));
    }
}

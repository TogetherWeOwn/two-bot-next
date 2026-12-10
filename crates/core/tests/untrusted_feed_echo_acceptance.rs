//! Protected feed lifecycle copy: a supplied ID must not escape trusted framing.

use two_bot_core::feeds::feed_paused_text;

type Renderer = fn(&str) -> String;

fn assert_hostile_id_receipts(render: Renderer, heading: &str) {
    for (id, escaped, stripped) in [
        (
            "relay` **forged**",
            "relay\\` \\*\\*forged\\*\\*",
            "relay forged",
        ),
        (
            "relay```\n**forged**",
            "relay\\`\\`\\` \\*\\*forged\\*\\*",
            "relay forged",
        ),
        ("relay\r\nnext", "relay  next", "relay  next"),
        (
            "relay[forged](https://example.org)",
            "relay\\[forged\\](https://example.org)",
            "relayforgedhttps://example.org",
        ),
        (
            "relay`<@&8888> @everyone",
            "relay\\`<@&8888> @everyone",
            "relay@&8888 @everyone",
        ),
    ] {
        let text = render(id);
        // Backslash escapes do NOT protect a delimiter inside inline code.
        // Accept inspect-style escaping outside code OR inert text inside it.
        let accepted = [
            format!("{heading}{escaped}."),
            format!("{heading}`{stripped}`."),
        ];
        assert!(
            accepted.contains(&text),
            "active or unreadable feed receipt: {text:?}"
        );
        assert!(text.encode_utf16().count() <= 2000);
    }
}

#[test]
fn paused_receipt_renders_hostile_ids_inert() {
    assert_hostile_id_receipts(feed_paused_text, "Feed relay paused: ");
}

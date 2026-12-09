use serde_json::{json, Value};
use two_bot_discord::brand::{ephemeral_reply_embed, EmbedKind};

/// Accept only the legacy text edit or the exact event embed edit.
pub fn deferred_text(body: &Value, kind: EmbedKind) -> &str {
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    assert_eq!(body["allowed_mentions"]["users"], json!([]));
    assert_eq!(body["allowed_mentions"]["roles"], json!([]));
    let content = body["content"].as_str().expect("reply content");
    if content.is_empty() {
        let description = body["embeds"][0]["description"]
            .as_str()
            .expect("embed description");
        let expected = ephemeral_reply_embed(kind, "Events", description.to_owned());
        assert_eq!(body["embeds"], json!([expected]));
        description
    } else {
        assert!(body["embeds"].is_null(), "text reply has no embeds");
        content
    }
}

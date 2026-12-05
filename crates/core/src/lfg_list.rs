//! Read-only, current-channel LFG discovery: authenticated keysets and whole rows.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;
use std::sync::OnceLock;
use time::OffsetDateTime;

use crate::{lfg, message_safety, Secret};

pub const PAGE_ROWS: usize = 5;
pub const MAX_CURSOR_LEN: usize = 512;
pub const EMPTY: &str = "No open game posts in this channel.";
const EMPTY_UPCOMING: &str = "No open game posts with an upcoming start in this channel.";
pub const INVALID_PAGE: &str = "This list page is invalid or stale. Run /lfg-list again.";
pub const UNAVAILABLE: &str = "Unable to list game posts. Try /lfg-list again.";
pub const PILOT_COMMAND: &str = "lfg-find";
pub const UPCOMING_OPTION: &str = "upcoming";
pub const PILOT_REFUSAL: &str = "Game discovery is unavailable in this channel.";
const END: &str = "End of list.";
const QUERY: &[u8] = b"lfg-list:v1:open-confirmed:created_at,id:5";
const OPEN_CURSOR: u8 = 1;
const UPCOMING_CURSOR: u8 = 2;

/// Shared within one process, including across runtime instances. Restarts make
/// old pages stale; no credential provisioning or unbounded cursor cache needed.
static CURSOR_KEY: OnceLock<Secret<[u8; 32]>> = OnceLock::new();

#[derive(Debug)]
pub struct ListCursor {
    pub created_at: OffsetDateTime,
    pub id: String,
    pub upcoming: bool,
}

fn cursor_mac(guild: &str, channel: &str, payload: &[u8]) -> Hmac<Sha256> {
    let key = CURSOR_KEY.get_or_init(|| Secret::new(rand::random()));
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.expose()).expect("HMAC accepts keys of any length");
    mac.update(QUERY);
    for field in [guild.as_bytes(), channel.as_bytes(), payload] {
        mac.update(&(field.len() as u64).to_be_bytes());
        mac.update(field);
    }
    mac
}

impl ListCursor {
    fn encode(&self, guild: &str, channel: &str) -> String {
        let mut payload = vec![if self.upcoming {
            UPCOMING_CURSOR
        } else {
            OPEN_CURSOR
        }];
        payload.extend(self.created_at.unix_timestamp_nanos().to_be_bytes());
        // Two bytes per UTF-16 unit guarantees even a maximum multibyte ID
        // fits: 1 + 16 + 256 + 32 bytes => at most 407 URL-safe characters.
        for unit in self.id.encode_utf16() {
            payload.extend(unit.to_be_bytes());
        }
        let tag = cursor_mac(guild, channel, &payload).finalize().into_bytes();
        payload.extend(tag);
        URL_SAFE_NO_PAD.encode(payload)
    }

    /// Validate shape, signature, scope, ID and timestamp before any SQL access.
    pub fn decode(token: &str, guild: &str, channel: &str) -> Option<Self> {
        if token.is_empty() || token.len() > MAX_CURSOR_LEN {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
        if bytes.len() < 51 || bytes.len() > 305 {
            return None;
        }
        let upcoming = match bytes[0] {
            OPEN_CURSOR => false,
            UPCOMING_CURSOR => true,
            _ => return None,
        };
        let (payload, tag) = bytes.split_at(bytes.len() - 32);
        cursor_mac(guild, channel, payload).verify_slice(tag).ok()?;
        let nanos = i128::from_be_bytes(payload[1..17].try_into().ok()?);
        let created_at = OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
        let encoded_id = &payload[17..];
        if !encoded_id.len().is_multiple_of(2) {
            return None;
        }
        let units: Vec<_> = encoded_id
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes(*pair))
            .collect();
        let id = String::from_utf16(&units).ok()?;
        lfg::valid_post_id(&id).then_some(Self {
            created_at,
            id,
            upcoming,
        })
    }
}

/// Only public discovery fields, never member, role, signup or audit data.
#[derive(Debug)]
pub struct ListPost {
    pub id: String,
    pub title: String,
    pub message_id: String,
    pub starts_at: Option<i64>,
    pub created_at: OffsetDateTime,
}

pub fn canonical_snowflake(value: &str) -> bool {
    value
        .parse::<u64>()
        .is_ok_and(|id| id != 0 && id.to_string() == value)
}

/// Keep Unicode and complete names, but not mentions, links or active markdown.
fn inert_title(text: &str) -> String {
    let mut safe = String::new();
    for ch in text.chars() {
        match ch {
            '@' => safe.push_str("@\u{200b}"),
            ':' => safe.push_str(":\u{200b}"),
            '\n' | '\r' | '\t' => safe.push(' '),
            '\\' | '*' | '_' | '~' | '`' | '[' | ']' | '(' | ')' | '<' | '>' | '#' | '|' | '!' => {
                safe.push('\\');
                safe.push(ch);
            }
            ch if ch.is_control()
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                safe.push_str(&ch.escape_unicode().to_string());
            }
            _ => safe.push(ch),
        }
    }
    safe
}

fn quoted_id(id: &str) -> String {
    // A delimiter longer than any run in the ID cannot be closed by that ID.
    // Space padding preserves IDs that begin/end in backticks. Control chars
    // use their explicit Unicode spelling so a stored ID cannot add fake rows.
    let longest = id.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let delimiter = "`".repeat(longest + 1);
    let visible: String = id
        .chars()
        .flat_map(|ch| {
            if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ch.escape_unicode().to_string().chars().collect::<Vec<_>>()
            } else {
                vec![ch]
            }
        })
        .collect();
    if longest == 0 {
        format!("`{visible}`")
    } else {
        format!("{delimiter} {visible} {delimiter}")
    }
}

fn footer(post: &ListPost, guild: &str, channel: &str, command: &str, upcoming: bool) -> String {
    let token = ListCursor {
        created_at: post.created_at,
        id: post.id.clone(),
        upcoming,
    }
    .encode(guild, channel);
    format!("Continue: `/{command} cursor:{token}`")
}

/// At most five whole rows plus a continuation. The caller supplies at most
/// six rows (one lookahead). Never silently truncate a row, ID, title or footer.
/// Malformed persisted identities/oversized individual rows fail explicitly.
pub fn render_page(
    guild: &str,
    channel: &str,
    posts: &[ListPost],
    continued: bool,
    now: i64,
) -> Result<String, &'static str> {
    render_page_for("lfg-list", guild, channel, posts, continued, now, false)
}

pub fn render_page_for(
    command: &str,
    guild: &str,
    channel: &str,
    posts: &[ListPost],
    continued: bool,
    now: i64,
    upcoming: bool,
) -> Result<String, &'static str> {
    if !canonical_snowflake(guild) || !canonical_snowflake(channel) || posts.len() > PAGE_ROWS + 1 {
        return Err(UNAVAILABLE);
    }
    if posts.is_empty() {
        return Ok(match (continued, upcoming) {
            (true, _) => END,
            (false, true) => EMPTY_UPCOMING,
            (false, false) => EMPTY,
        }
        .into());
    }
    let mut content = String::new();
    let mut rendered = 0_usize;
    for post in posts.iter().take(PAGE_ROWS) {
        if !lfg::valid_post_id(&post.id) || !canonical_snowflake(&post.message_id) {
            return Err(UNAVAILABLE);
        }
        let start = match post.starts_at {
            Some(start) if start < now => format!("<t:{start}:f> (past)"),
            Some(start) => format!("<t:{start}:f>"),
            None => "Start time unknown".into(),
        };
        let row = format!(
            "{} — {} — {start} — <https://discord.com/channels/{guild}/{channel}/{}>\n",
            quoted_id(&post.id),
            inert_title(&post.title),
            post.message_id,
        );
        // Account for the same mention normalization as the REST boundary,
        // including unusual persisted IDs, before reserving the whole row.
        let row = message_safety::neutralize_mentions(&row);
        // Reserve this row's actual continuation, not a rough byte estimate.
        let end = if rendered + 1 < posts.len() {
            footer(post, guild, channel, command, upcoming)
        } else {
            END.into()
        };
        if message_safety::text_len(&content)
            + message_safety::text_len(&row)
            + message_safety::text_len(&end)
            > message_safety::CONTENT_LIMIT
        {
            break;
        }
        content.push_str(&row);
        rendered += 1;
    }
    let Some(last) = rendered.checked_sub(1).and_then(|n| posts.get(n)) else {
        return Err(UNAVAILABLE);
    };
    if rendered < posts.len() {
        content.push_str(&footer(last, guild, channel, command, upcoming));
    } else {
        content.push_str(END);
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUILD: &str = "100000000000000001";
    const CHANNEL: &str = "100000000000000002";

    fn cursor(id: &str) -> ListCursor {
        ListCursor {
            created_at: OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap(),
            id: id.to_owned(),
            upcoming: false,
        }
    }

    /// Correctly signed, so only the structural checks can refuse it.
    fn signed(mut payload: Vec<u8>) -> String {
        let tag = cursor_mac(GUILD, CHANNEL, &payload).finalize().into_bytes();
        payload.extend(tag);
        URL_SAFE_NO_PAD.encode(payload)
    }

    fn payload(version: u8, id_bytes: &[u8]) -> Vec<u8> {
        let mut payload = vec![version];
        payload.extend(1_767_225_600_000_000_000i128.to_be_bytes());
        payload.extend(id_bytes);
        payload
    }

    #[test]
    fn shortest_and_longest_ids_round_trip_in_scope_only() {
        let longest = "é".repeat(crate::commands::MAX_RESOURCE_ID_CHARS);
        for id in ["a", longest.as_str()] {
            let token = cursor(id).encode(GUILD, CHANNEL);
            assert!(token.len() <= MAX_CURSOR_LEN);
            let decoded = ListCursor::decode(&token, GUILD, CHANNEL).unwrap();
            assert_eq!(decoded.id, id);
            assert_eq!(decoded.created_at, cursor(id).created_at);
            assert!(ListCursor::decode(&token, CHANNEL, CHANNEL).is_none());
            assert!(ListCursor::decode(&token, GUILD, GUILD).is_none());
        }
    }

    #[test]
    fn signed_but_malformed_payloads_are_refused() {
        assert!(ListCursor::decode(&signed(payload(1, &[0, b'a'])), GUILD, CHANNEL).is_some());
        // Unknown version.
        assert!(ListCursor::decode(&signed(payload(3, &[0, b'a'])), GUILD, CHANNEL).is_none());
        // A dangling half UTF-16 unit.
        assert!(
            ListCursor::decode(&signed(payload(1, &[0, b'a', 0, b'b', 0])), GUILD, CHANNEL)
                .is_none()
        );
        // A lone surrogate.
        assert!(ListCursor::decode(&signed(payload(1, &[0xd8, 0])), GUILD, CHANNEL).is_none());
        // Empty ID.
        assert!(ListCursor::decode(&signed(payload(1, &[])), GUILD, CHANNEL).is_none());
        // Timestamp outside the supported range.
        let mut far = payload(1, &[0, b'a']);
        far[1..17].copy_from_slice(&i128::MAX.to_be_bytes());
        assert!(ListCursor::decode(&signed(far), GUILD, CHANNEL).is_none());
    }

    #[test]
    fn tampered_and_oversized_tokens_are_refused() {
        let token = cursor("post").encode(GUILD, CHANNEL);
        let mut bytes = URL_SAFE_NO_PAD.decode(&token).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        let tampered = URL_SAFE_NO_PAD.encode(bytes);
        assert!(ListCursor::decode(&tampered, GUILD, CHANNEL).is_none());
        assert!(ListCursor::decode("", GUILD, CHANNEL).is_none());
        assert!(ListCursor::decode(&"A".repeat(MAX_CURSOR_LEN + 1), GUILD, CHANNEL).is_none());
    }

    #[test]
    fn cursor_authenticates_the_filter() {
        let mut position = cursor("post");
        for upcoming in [false, true] {
            position.upcoming = upcoming;
            let token = position.encode(GUILD, CHANNEL);
            let decoded = ListCursor::decode(&token, GUILD, CHANNEL).unwrap();
            assert_eq!(decoded.upcoming, upcoming);

            let mut payload = URL_SAFE_NO_PAD.decode(token).unwrap();
            payload[0] = if upcoming {
                OPEN_CURSOR
            } else {
                UPCOMING_CURSOR
            };
            let switched = URL_SAFE_NO_PAD.encode(payload);
            assert!(ListCursor::decode(&switched, GUILD, CHANNEL).is_none());
        }
    }
}

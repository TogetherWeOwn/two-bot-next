//! LFG (looking-for-group) raid signup domain: role-spec parsing, post
//! validation, signup adjudication, message rendering, and select-menu data.
//!
//! Slice TOG-10084 of TOG-9809. Ports the DB/Discord-free core of the legacy
//! announcements LFG feature as framework-free data plus pure functions, same
//! style as `leveling.rs`/`moderation.rs`. The sqlx store lives in
//! `lfg_store.rs` (behind the `db` feature); the interaction-router handlers
//! and REST side effects (post/edit the signup message, refresh on
//! signup/leave/close) wire in a follow-up once the S4 router (TOG-10075) and
//! REST executor (TOG-10076) slices land — this module exposes outcome enums
//! and reply-text helpers so that wiring is mechanical. No private dispatcher
//! or HTTP client lives here.
//!
//! Source files (legacy `two-bot`, frozen `main`):
//! - shapes: `src/announcements/discord.ts` (`announcementCommandData`
//!   `lfg`/`lfg-close`, both `ManageEvents` at builder AND runtime;
//!   `LFG_PREFIX = 'two:lfg:'` select handler with the `__leave__` value).
//! - domain: `src/announcements/service.ts` (`parseRoleSpec`,
//!   `normalizeRoles`, `normalizeFutureTimestamp`, title bounds,
//!   `renderLfg`, `lfgNonce`).
//! - store semantics: `src/announcements/store.ts` (`signupLfg` outcome order
//!   missing → closed → missing-role → joined(same) → full → moved/joined,
//!   `pg_advisory_xact_lock` fencing, `closeLfg` open-only update).
//! - DDL: `migrations/0024_announcements_feeds.sql` (`lfg_posts`,
//!   `lfg_roles`, `lfg_signups`; table/column names preserved verbatim).
//!
//! Deliberately out of scope: RSVP/feed tables in the same legacy migration
//! file (TOG-10083 / TOG-10085 own those), the `announcements_audit_log`
//! writes (the shared audit table lands with the S6 store port, TOG-9811 —
//! the outcome enums here carry everything the audit rows need), and the
//! temp-voice runtime (matrix §9 drop 6).

#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

use super::commands::PERM_MANAGE_EVENTS;

/// Legacy `MAX_TITLE_CHARS`.
pub const MAX_TITLE_CHARS: usize = 100;
/// Legacy `MAX_LFG_ROLES`.
pub const MAX_LFG_ROLES: usize = 20;
pub const MAX_ROLE_KEY_CHARS: usize = 32;
pub const MAX_ROLE_LABEL_CHARS: usize = 80;
/// Longest canonical comma-separated role specification accepted by `/lfg`.
pub const MAX_ROLE_SPEC_CHARS: usize =
    MAX_LFG_ROLES * (MAX_ROLE_KEY_CHARS + 1 + MAX_ROLE_LABEL_CHARS + 1 + 2) + (MAX_LFG_ROLES - 1);
const MAX_ROLE_KEY_ERROR_CHARS: usize = 128;
/// Legacy role slot bounds (1–99).
pub const MAX_ROLE_SLOTS: u8 = 99;
/// Legacy `LFG_PREFIX` — select `custom_id` is `two:lfg:<post id>`.
pub const LFG_SELECT_PREFIX: &str = "two:lfg:";
/// Legacy leave value in the signup select.
pub const LFG_LEAVE_VALUE: &str = "__leave__";
/// Legacy `renderLfg` content cap (`content.slice(0, 2000)`).
pub const MAX_MESSAGE_CHARS: usize = 2000;
/// Legacy select option label cap (`.slice(0, 100)`).
pub const MAX_OPTION_LABEL_CHARS: usize = 100;

/// One parsed `key:label:slots` role entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfgRoleSpec {
    /// Lowercased key (`tank`); matches `^[a-z0-9_-]{1,32}$`.
    pub key: String,
    /// Display label (`Tank`); 1–80 chars.
    pub label: String,
    /// Slot count; 1–99.
    pub slots: u8,
}

/// Role-spec refusal (legacy `normalizeRoles` / `parseRoleSpec` throws).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RoleSpecError {
    /// A comma-separated entry is not exactly `key:label:slots`.
    #[error("roles must be key:label:slots entries separated by commas.")]
    BadShape,
    /// Key fails `^[a-z0-9_-]{{1,32}}$` after trim+lowercase; carries a
    /// bounded raw prefix, rendered inert by the `Display` impl so a crafted
    /// key cannot forge markup in the refusal reply.
    #[error(
        "Invalid LFG role key \"{}\".",
        crate::custom_commands::escape_inspect_text(.0)
    )]
    BadKey(String),
    /// The raw specification exceeds the published input bound.
    #[error("LFG role specification is too long.")]
    TooLong,
    /// Normalized key equals the reserved leave-action value (`__leave__`);
    /// carries the normalized key. Legacy `normalizeRoles` throws
    /// `LFG role key "__leave__" is reserved for leaving the group.`
    #[error(
        "LFG role key \"{}\" is reserved for leaving the group.",
        crate::custom_commands::escape_inspect_text(.0)
    )]
    ReservedKey(String),
    /// Label empty or longer than 80 chars.
    #[error("LFG role labels must be 1-80 characters.")]
    BadLabel,
    /// Slots not an integer in 1–99.
    #[error("LFG role slots must be integers from 1-99.")]
    BadSlots,
    /// Not 1–20 roles.
    #[error("LFG needs 1-20 roles.")]
    BadCount,
    /// Normalized key seen twice; carries the normalized key.
    #[error(
        "Duplicate LFG role key \"{}\".",
        crate::custom_commands::escape_inspect_text(.0)
    )]
    DuplicateKey(String),
}

/// ECMAScript WhiteSpace + LineTerminator for legacy `trim()` / `Number()`.
/// Unlike Rust whitespace, this includes BOM and excludes U+0085 (NEL).
fn trim_ecmascript(value: &str) -> &str {
    value.trim_matches(|ch| {
        matches!(
            ch,
            '\u{0009}'..='\u{000d}'
                | '\u{0020}'
                | '\u{00a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

/// Parse a `tank:Tank:2,healer:Healer:2,dps:DPS:6` role spec (legacy
/// `parseRoleSpec` + `normalizeRoles`).
pub fn parse_role_spec(spec: &str) -> Result<Vec<LfgRoleSpec>, RoleSpecError> {
    if spec.encode_utf16().take(MAX_ROLE_SPEC_CHARS + 1).count() > MAX_ROLE_SPEC_CHARS {
        return Err(RoleSpecError::TooLong);
    }
    let parts: Vec<&str> = spec.split(',').collect();
    if parts.is_empty() || parts.len() > MAX_LFG_ROLES {
        return Err(RoleSpecError::BadCount);
    }
    let mut seen = std::collections::HashSet::new();
    let mut roles = Vec::with_capacity(parts.len());
    for part in parts {
        let fields: Vec<&str> = part.split(':').collect();
        let [raw_key, raw_label, raw_slots] = fields.as_slice() else {
            return Err(RoleSpecError::BadShape);
        };
        let raw_key = *raw_key;
        let key = trim_ecmascript(raw_key).to_lowercase();
        if !valid_role_key(&key) {
            return Err(RoleSpecError::BadKey(
                raw_key.chars().take(MAX_ROLE_KEY_ERROR_CHARS).collect(),
            ));
        }
        if key == LFG_LEAVE_VALUE {
            return Err(RoleSpecError::ReservedKey(key));
        }
        let label = trim_ecmascript(raw_label);
        if label.is_empty() || label.encode_utf16().count() > MAX_ROLE_LABEL_CHARS {
            return Err(RoleSpecError::BadLabel);
        }
        let slots = parse_slots(raw_slots).ok_or(RoleSpecError::BadSlots)?;
        if !seen.insert(key.clone()) {
            return Err(RoleSpecError::DuplicateKey(key));
        }
        roles.push(LfgRoleSpec {
            key,
            label: label.to_owned(),
            slots,
        });
    }
    Ok(roles)
}

/// Legacy key pattern `/^[a-z0-9_-]{1,32}$/` on the normalized key.
#[must_use]
pub fn valid_role_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_ROLE_KEY_CHARS
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn parse_radix_number(digits: &str, radix: u32) -> Option<f64> {
    if digits.starts_with('+') || digits.starts_with('-') {
        return None;
    }
    Some(u64::from_str_radix(digits, radix).ok()? as f64)
}

/// Legacy `Number(fields[2])`: decimal/exponent and unsigned radix forms,
/// followed by the integer/range check. Empty and non-finite values fail.
fn parse_slots(raw: &str) -> Option<u8> {
    let trimmed = trim_ecmascript(raw);
    if trimmed.is_empty() {
        return None;
    }
    let value = if let Some(digits) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        parse_radix_number(digits, 16)?
    } else if let Some(digits) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        parse_radix_number(digits, 2)?
    } else if let Some(digits) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        parse_radix_number(digits, 8)?
    } else {
        trimmed.parse::<f64>().ok()?
    };
    if !value.is_finite() || value.fract() != 0.0 {
        return None;
    }
    if value < 1.0 || value > f64::from(MAX_ROLE_SLOTS) {
        return None;
    }
    Some(value as u8)
}

/// Invalid `title` (legacy `createLfg` title check).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TitleError {
    #[error("LFG title must be 1-100 characters.")]
    BadTitle,
}

/// Trim and enforce the legacy 1–100 UTF-16 code-unit title limit.
pub fn validate_title(title: &str) -> Result<String, TitleError> {
    let trimmed = trim_ecmascript(title);
    if trimmed.is_empty() || trimmed.encode_utf16().count() > MAX_TITLE_CHARS {
        return Err(TitleError::BadTitle);
    }
    Ok(trimmed.to_owned())
}

/// Invalid `starts-at` (legacy `normalizeFutureTimestamp` throws).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartsAtError {
    #[error("starts-at must be an ISO-8601 timestamp.")]
    NotIso8601,
    #[error("starts-at must be in the future.")]
    NotFuture,
}

/// Validate `starts-at` and normalize to a UTC `toISOString()`-shaped string
/// (`YYYY-MM-DDTHH:mm:ss.sssZ`).
///
/// Legacy runs `Date.parse`, which also accepts non-ISO strings ("September
/// 11, 2026"); this port only accepts RFC-3339/ISO-8601 per the command
/// option's documented "ISO-8601 start time" contract, and refuses anything
/// else with the same legacy message. `now_unix_ms` is the caller's clock
/// (unix millis), mirroring legacy's injectable `now` parameter.
pub fn normalize_starts_at(value: &str, now_unix_ms: i64) -> Result<String, StartsAtError> {
    use time::format_description::well_known::Rfc3339;
    let parsed = time::OffsetDateTime::parse(value.trim(), &Rfc3339)
        .map_err(|_| StartsAtError::NotIso8601)?;
    let ms = parsed.unix_timestamp() * 1000 + i64::from(parsed.millisecond());
    if ms <= now_unix_ms {
        return Err(StartsAtError::NotFuture);
    }
    Ok(iso_millis_utc(parsed))
}

/// Format an instant as legacy `Date.toISOString()` does
/// (`YYYY-MM-DDTHH:mm:ss.sssZ`, always UTC, always millis).
#[must_use]
pub fn iso_millis_utc(dt: time::OffsetDateTime) -> String {
    let utc = dt.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
        utc.millisecond(),
    )
}

/// Post status (legacy `lfg_posts.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfgStatus {
    Open,
    Closed,
}

impl LfgStatus {
    /// Legacy stored string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    /// Legacy rendered word (`Open`/`Closed`).
    #[must_use]
    pub fn display(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Closed => "Closed",
        }
    }

    /// Parse the stored string; `None` for anything else.
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

/// One `lfg_posts` row (plain data; column names match the DDL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfgPost {
    pub id: String,
    pub guild_id: String,
    pub channel_id: String,
    pub message_id: Option<String>,
    pub title: String,
    /// Normalized UTC ISO-8601 (`normalize_starts_at` output).
    pub starts_at: String,
    pub status: LfgStatus,
    pub created_by: String,
    pub created_at: String,
    pub closed_at: Option<String>,
}

/// One `lfg_roles` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfgRole {
    pub lfg_id: String,
    pub role_key: String,
    pub label: String,
    pub slots: u8,
    pub position: usize,
}

/// One `lfg_signups` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfgSignup {
    pub lfg_id: String,
    pub user_id: String,
    pub role_key: String,
    pub joined_at: String,
}

/// Build [`LfgRole`] rows from a validated spec (legacy `createLfg` mapping).
#[must_use]
pub fn spec_roles(lfg_id: &str, spec: &[LfgRoleSpec]) -> Vec<LfgRole> {
    spec.iter()
        .enumerate()
        .map(|(position, role)| LfgRole {
            lfg_id: lfg_id.to_owned(),
            role_key: role.key.clone(),
            label: role.label.clone(),
            slots: role.slots,
            position,
        })
        .collect()
}

/// Signup outcome (legacy `signupLfg` return strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignupOutcome {
    Joined,
    Moved,
    Full,
    Closed,
    Missing,
}

impl SignupOutcome {
    /// Legacy wire string (also the ephemeral reply word).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Joined => "joined",
            Self::Moved => "moved",
            Self::Full => "full",
            Self::Closed => "closed",
            Self::Missing => "missing",
        }
    }
}

/// Pure capacity adjudication mirroring the legacy `signupLfg` transaction
/// order: missing post → closed post → unknown role → same-role re-signup →
/// capacity → moved/joined. The store reads the facts (`used` excludes the
/// requesting user, like the legacy `user_id <> ?` count) and calls this, so
/// the decision order is unit-testable without a database.
#[must_use]
pub fn adjudicate_signup(
    post_exists: bool,
    status: LfgStatus,
    role: Option<u8>,
    current_role_key: Option<&str>,
    requested_role_key: &str,
    used_slots: u64,
) -> SignupOutcome {
    if !post_exists {
        return SignupOutcome::Missing;
    }
    if status != LfgStatus::Open {
        return SignupOutcome::Closed;
    }
    let Some(slots) = role else {
        return SignupOutcome::Missing;
    };
    if current_role_key == Some(requested_role_key) {
        return SignupOutcome::Joined;
    }
    if used_slots >= u64::from(slots) {
        return SignupOutcome::Full;
    }
    if current_role_key.is_some() {
        SignupOutcome::Moved
    } else {
        SignupOutcome::Joined
    }
}

/// Count signups holding a role (legacy `renderLfg` per-role filter).
#[must_use]
pub fn role_fill(signups: &[LfgSignup], role_key: &str) -> usize {
    signups.iter().filter(|s| s.role_key == role_key).count()
}

/// Every role has as many signups as places.
fn group_full(roles: &[LfgRole], signups: &[LfgSignup]) -> bool {
    !roles.is_empty()
        && roles
            .iter()
            .all(|role| role_fill(signups, &role.role_key) >= usize::from(role.slots))
}

/// Cap UTF-16 length like legacy without splitting a Unicode scalar.
fn truncate_utf16(value: &str, limit: usize) -> String {
    crate::message_safety::truncate(value, limit)
}

/// Full post content (legacy `renderLfg` content): title, state, Discord
/// timestamp, and one `**label** n/slots[ — mentions]` line per role, plus the
/// persisted-post identity footer (`LFG id: ... — close with /lfg-close`).
/// Private previews leave out that footer, so a preview can never look like a
/// persisted post.
#[must_use]
pub fn lfg_content(post: &LfgPost, roles: &[LfgRole], signups: &[LfgSignup]) -> String {
    let footer = crate::message_safety::content(&format!(
        "\nLFG id: `{}` — close with `/lfg-close`",
        truncate_utf16(&post.id, crate::commands::MAX_RESOURCE_ID_CHARS)
    ));
    let budget = crate::message_safety::CONTENT_LIMIT
        .saturating_sub(crate::message_safety::text_len(&footer));
    let body = lfg_body_text(
        post,
        roles,
        signups,
        budget,
        crate::message_safety::neutralize_mentions,
    );
    format!("{body}{footer}")
}

/// Disclosure header starting every private `/lfg preview:true` reply.
pub const LFG_PREVIEW_HEADER: &str = "Preview — nothing posted";

/// Render a private `/lfg preview:true` reply: the same title, future-time
/// and role-spec validation and the same creation body as a real post, with
/// the [`LFG_PREVIEW_HEADER`] disclosure instead of the identity footer.
///
/// Pure and framework-free: no store, quota, identity, audit or channel
/// effect. Validation failures return the same fixed refusal text as real
/// creation. The body additionally breaks mention-pill syntax (real posts
/// need member `<@user>` signup lines, so the shared renderer preserves
/// pills; a preview has no signups, so no pill is legitimate). Discord
/// timestamps (`<t:...>`) are untouched, and the whole reply stays within
/// the 2000 UTF-16 content bound.
pub fn preview_lfg_content(
    title: &str,
    starts_at: &str,
    roles: &str,
    now_unix_ms: i64,
) -> Result<String, String> {
    let title = validate_title(title).map_err(|error| error.to_string())?;
    let starts_at =
        normalize_starts_at(starts_at, now_unix_ms).map_err(|error| error.to_string())?;
    let specs = parse_role_spec(roles).map_err(|error| error.to_string())?;
    let post = LfgPost {
        id: String::new(),
        guild_id: String::new(),
        channel_id: String::new(),
        message_id: None,
        title,
        starts_at,
        status: LfgStatus::Open,
        created_by: String::new(),
        created_at: String::new(),
        closed_at: None,
    };
    let header = format!("{LFG_PREVIEW_HEADER}\n");
    let budget = crate::message_safety::CONTENT_LIMIT
        .saturating_sub(crate::message_safety::text_len(&header));
    let body = lfg_body_text(&post, &spec_roles("", &specs), &[], budget, |text| {
        break_mention_pills(&crate::message_safety::neutralize_mentions(text))
    });
    Ok(format!("{header}{body}"))
}

/// Break mention-pill syntax (`<@user>`, `<@&role>`, `<#channel>`,
/// `<:emoji>`, `<a:animated:>`, `</command:>`) so hostile titles/labels
/// render as literal text in an ephemeral preview. Inserts a zero-width
/// space after `<` — the same invisible technique
/// `message_safety::neutralize_mentions` uses for mass mentions, and neutral
/// for every legitimate preview character. Discord timestamps (`<t:...>`)
/// are untouched.
fn break_mention_pills(text: &str) -> String {
    let mut broken = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('<') {
        let (before, from) = rest.split_at(index);
        broken.push_str(before);
        broken.push('<');
        let after = &from[1..];
        if after.starts_with(['@', '#', ':', '/']) || after.starts_with("a:") {
            broken.push('\u{200b}');
        }
        rest = after;
    }
    broken.push_str(rest);
    broken
}

/// Body lines within `budget` UTF-16 code units, after `make_safe` breaks
/// unwanted mentions: the single source shared by [`lfg_content`] and
/// [`preview_lfg_content`]. Every role keeps its line and seat count. A body
/// over budget loses the latest member names first, then part of each long
/// label. A role that names only some of its members ends in `+N more`; one
/// that names none shows only its seat count.
fn lfg_body_text(
    post: &LfgPost,
    roles: &[LfgRole],
    signups: &[LfgSignup],
    budget: usize,
    make_safe: fn(&str) -> String,
) -> String {
    use time::format_description::well_known::Rfc3339;
    let unix_secs = time::OffsetDateTime::parse(&post.starts_at, &Rfc3339)
        .map(|dt| dt.unix_timestamp())
        .unwrap_or(0);
    let state = if post.status == LfgStatus::Open && group_full(roles, signups) {
        "Full"
    } else {
        post.status.display()
    };
    let members: Vec<Vec<String>> = roles
        .iter()
        .map(|role| {
            signups
                .iter()
                .filter(|s| s.role_key == role.role_key)
                .map(|s| format!("<@{}>", s.user_id))
                .collect()
        })
        .collect();
    let render = |shown: &[usize], labels: &[String]| {
        let mut lines = Vec::with_capacity(roles.len() + 2);
        lines.push(format!("**{}** — {state}", post.title));
        lines.push(format!("Starts <t:{unix_secs}:F>"));
        for (((role, names), &shown), label) in roles.iter().zip(&members).zip(shown).zip(labels) {
            let mut line = format!("**{label}** {}/{}", names.len(), role.slots);
            if shown > 0 {
                line.push_str(&format!(
                    " — {}",
                    names.get(..shown).unwrap_or_default().join(", ")
                ));
                if shown < names.len() {
                    line.push_str(&format!(" +{} more", names.len() - shown));
                }
            }
            lines.push(line);
        }
        make_safe(&lines.join("\n"))
    };
    let fits = |text: &str| crate::message_safety::text_len(text) <= budget;

    let mut shown: Vec<usize> = members.iter().map(Vec::len).collect();
    let full = render(&shown, &shorten_labels(roles, usize::MAX));
    if fits(&full) {
        return full;
    }
    shown.fill(0);
    let labels = std::iter::once(usize::MAX)
        .chain((1..MAX_ROLE_LABEL_CHARS).rev())
        .map(|limit| shorten_labels(roles, limit))
        .find(|labels| fits(&render(&shown, labels)))
        .unwrap_or_else(|| shorten_labels(roles, 1));
    // The store returns signups in join order, across all roles.
    let mut body = render(&shown, &labels);
    for signup in signups {
        let Some((_, count)) = roles
            .iter()
            .zip(&mut shown)
            .find(|(role, _)| role.role_key == signup.role_key)
        else {
            continue;
        };
        *count += 1;
        let next = render(&shown, &labels);
        if !fits(&next) {
            break;
        }
        body = next;
    }
    truncate_utf16(&body, budget)
}

/// Every role's label, with `…` in place of what a label over `limit` UTF-16
/// code units loses. The cut is at the end unless what is left also fits
/// another role; then it is in the middle. When neither tells the roles
/// apart, every label starts with its place in the list.
fn shorten_labels(roles: &[LfgRole], limit: usize) -> Vec<String> {
    let too_long = |label: &str| crate::message_safety::text_len(label) > limit;
    let room = limit.saturating_sub(1);
    let mut cuts = std::collections::HashSet::new();
    let shorten = |role: &LfgRole| {
        let label = &role.label;
        if !too_long(label) {
            return Some(label.clone());
        }
        [0, room / 2].into_iter().find_map(|end| {
            let end = keep_end(label, end);
            let start = truncate_utf16(label, room - crate::message_safety::text_len(end));
            let cut = format!("{start}…{end}");
            let fits_another = roles.iter().any(|other| {
                other.label != *label
                    && if too_long(&other.label) {
                        other.label.starts_with(&start) && other.label.ends_with(end)
                    } else {
                        other.label == cut
                    }
            });
            // A literal ellipsis can make a middle cut match an earlier end cut.
            (!fits_another && cuts.insert(cut.clone())).then_some(cut)
        })
    };
    roles
        .iter()
        .map(shorten)
        .collect::<Option<_>>()
        .unwrap_or_else(|| {
            (1..)
                .zip(roles)
                .map(|(place, role)| match truncate_utf16(&role.label, room) {
                    start if too_long(&role.label) => format!("{place}. {start}…"),
                    _ => format!("{place}. {}", role.label),
                })
                .collect()
        })
}

/// The last `limit` UTF-16 code units, without splitting a Unicode scalar.
fn keep_end(text: &str, limit: usize) -> &str {
    text.char_indices()
        .filter_map(|(start, _)| text.get(start..))
        .find(|end| crate::message_safety::text_len(end) <= limit)
        .unwrap_or("")
}

/// One signup-select option (plain data; the adapter maps this to the
/// Discord string-select shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfgSelectOption {
    pub label: String,
    pub value: String,
}

/// Select options for an open post: one per role (`label (n/slots)`, capped
/// at 100 chars like legacy) plus the leave entry. A group with every role
/// full offers only the leave entry, so it offers no seat. Closed posts render no
/// components (legacy `components = []`), so this returns empty.
#[must_use]
pub fn lfg_select_options(
    status: LfgStatus,
    roles: &[LfgRole],
    signups: &[LfgSignup],
) -> Vec<LfgSelectOption> {
    if status != LfgStatus::Open {
        return Vec::new();
    }
    let offered = if group_full(roles, signups) {
        &[][..]
    } else {
        roles
    };
    let mut options: Vec<LfgSelectOption> = offered
        .iter()
        .map(|role| {
            let label = truncate_utf16(
                &format!(
                    "{} ({}/{})",
                    role.label,
                    role_fill(signups, &role.role_key),
                    role.slots
                ),
                MAX_OPTION_LABEL_CHARS,
            );
            LfgSelectOption {
                label,
                value: role.role_key.clone(),
            }
        })
        .collect();
    options.push(LfgSelectOption {
        label: "Leave this group".to_owned(),
        value: LFG_LEAVE_VALUE.to_owned(),
    });
    options
}

/// Resource IDs use the same nonempty, 128-UTF-16-unit bound at every LFG edge.
#[must_use]
pub fn valid_post_id(post_id: &str) -> bool {
    let limit = crate::commands::MAX_RESOURCE_ID_CHARS;
    !post_id.is_empty() && post_id.encode_utf16().take(limit + 1).count() <= limit
}

/// Select `custom_id` for a post (legacy `` `two:lfg:${post.id}` ``).
#[must_use]
pub fn lfg_custom_id(post_id: &str) -> String {
    format!("{LFG_SELECT_PREFIX}{post_id}")
}

/// What a signup-select interaction asks for (legacy select handler).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LfgSelectAction {
    Signup { post_id: String, role_key: String },
    Leave { post_id: String },
}

/// Parse a select interaction (`custom_id` + chosen value). `None` for
/// foreign prefixes or empty/overlong post IDs. An empty/unknown role value
/// parses as a signup and the store answers `missing`, exactly like legacy
/// (`role ?? ''` → `signupLfg`
/// → unknown role → `'missing'`).
#[must_use]
pub fn parse_lfg_select(custom_id: &str, value: &str) -> Option<LfgSelectAction> {
    let post_id = custom_id.strip_prefix(LFG_SELECT_PREFIX)?;
    if !valid_post_id(post_id) {
        return None;
    }
    if value == LFG_LEAVE_VALUE {
        Some(LfgSelectAction::Leave {
            post_id: post_id.to_owned(),
        })
    } else {
        Some(LfgSelectAction::Signup {
            post_id: post_id.to_owned(),
            role_key: value.to_owned(),
        })
    }
}

/// Missing `ManageEvents` at runtime (legacy `/lfg` + `/lfg-close` handler
/// throw; the builder-side gate already lives in `feature_commands.rs`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LfgPermissionError {
    #[error("Manage Events permission is required.")]
    ManageEventsRequired,
}

/// Runtime permission gate (legacy `interaction.memberPermissions?.has(...)`).
pub fn require_manage_events(permissions: u64) -> Result<(), LfgPermissionError> {
    if permissions & PERM_MANAGE_EVENTS == 0 {
        return Err(LfgPermissionError::ManageEventsRequired);
    }
    Ok(())
}

/// Ephemeral reply after `/lfg` (legacy `` `LFG posted: \`${post.id}\`.` ``).
#[must_use]
pub fn created_reply(post_id: &str) -> String {
    format!("LFG posted: `{post_id}`.")
}

/// Ephemeral reply after a select signup (legacy `` `LFG ${outcome}.` ``).
#[must_use]
pub fn signup_reply(outcome: SignupOutcome) -> String {
    format!("LFG {}.", outcome.as_str())
}

/// Ephemeral reply after a select leave (legacy `'left'` /
/// `'were not signed up'`).
#[must_use]
pub fn leave_reply(removed: bool) -> String {
    if removed {
        "LFG left.".to_owned()
    } else {
        "LFG were not signed up.".to_owned()
    }
}

/// Ephemeral reply after `/lfg-close` (legacy `'LFG closed.'` /
/// `'LFG was already closed or missing.'`).
#[must_use]
pub fn close_reply(closed: bool) -> String {
    if closed {
        "LFG closed.".to_owned()
    } else {
        "LFG was already closed or missing.".to_owned()
    }
}

/// Stable post-message nonce (legacy `lfgNonce`: `sha256('lfg\0' + id)`,
/// hex, first 24 chars). Lets an ambiguous post (accepted-but-unknown)
/// recover the accepted message instead of double-posting.
#[must_use]
pub fn lfg_nonce(post_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"lfg\0");
    hasher.update(post_id.as_bytes());
    let digest = hasher.finalize();
    digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..24]
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn property_lfg_parsers_accept_arbitrary_unicode_without_panicking(
            text in proptest::collection::vec(any::<char>(), 0..256)
                .prop_map(|chars| chars.into_iter().collect::<String>()),
            now in any::<i64>(),
        ) {
            if let Ok(roles) = parse_role_spec(&text) {
                let wire = roles.iter().map(|r| format!("{}:{}:{}", r.key, r.label, r.slots))
                    .collect::<Vec<_>>().join(",");
                prop_assert_eq!(parse_role_spec(&wire), Ok(roles));
            }
            if let Ok(title) = validate_title(&text) {
                prop_assert_eq!(validate_title(&title), Ok(title));
            }
            if let Ok(instant) = normalize_starts_at(&text, now) {
                prop_assert_eq!(normalize_starts_at(&instant, now), Ok(instant));
            }
            let _ = parse_lfg_select(&text, &text);
        }

        #[test]
        fn property_starts_at_normalizes_offsets_and_enforces_future_boundary(
            seconds in 946_684_800i64..4_102_444_800,
            millis in 0u16..1000,
            offset_minutes in -720i32..=840,
        ) {
            use time::format_description::well_known::Rfc3339;
            let instant = time::OffsetDateTime::from_unix_timestamp(seconds).unwrap()
                + time::Duration::milliseconds(i64::from(millis));
            let local = instant.to_offset(time::UtcOffset::from_whole_seconds(offset_minutes * 60).unwrap());
            let input = local.format(&Rfc3339).unwrap();
            let now = seconds * 1000 + i64::from(millis);
            let normalized = normalize_starts_at(&input, now - 1).unwrap();
            prop_assert_eq!(&normalized, &iso_millis_utc(instant));
            prop_assert_eq!(normalize_starts_at(&normalized, now - 1), Ok(normalized));
            prop_assert_eq!(normalize_starts_at(&input, now), Err(StartsAtError::NotFuture));
            prop_assert_eq!(normalize_starts_at(&input, now + 1), Err(StartsAtError::NotFuture));
        }
    }

    #[test]
    fn role_spec_refusals_match_legacy() {
        assert_eq!(parse_role_spec("tank:2"), Err(RoleSpecError::BadShape));
        assert_eq!(parse_role_spec("a:b:c:d"), Err(RoleSpecError::BadShape));
        assert_eq!(parse_role_spec(""), Err(RoleSpecError::BadShape));
        assert_eq!(
            parse_role_spec("tank:Tank:2,"),
            Err(RoleSpecError::BadShape)
        );
        assert_eq!(
            parse_role_spec("Tank!:Tank:2"),
            Err(RoleSpecError::BadKey("Tank!".to_owned()))
        );
        assert_eq!(
            parse_role_spec("UPPER:Tank:2").expect("upper is lowered")[0].key,
            "upper"
        );
        assert_eq!(
            parse_role_spec(":Tank:2"),
            Err(RoleSpecError::BadKey(String::new()))
        );
        assert_eq!(
            parse_role_spec(&format!("{}:Tank:2", "k".repeat(33))),
            Err(RoleSpecError::BadKey("k".repeat(33)))
        );
        assert_eq!(parse_role_spec("tank::2"), Err(RoleSpecError::BadLabel));
        assert_eq!(
            parse_role_spec(&format!("tank:{}:2", "L".repeat(81))),
            Err(RoleSpecError::BadLabel)
        );
        for bad in [
            "tank:Tank:0",
            "tank:Tank:100",
            "tank:Tank:2.5",
            "tank:Tank:lots",
            "tank:Tank:",
        ] {
            assert_eq!(parse_role_spec(bad), Err(RoleSpecError::BadSlots), "{bad}");
        }
        assert_eq!(
            parse_role_spec(&vec!["a:A:1"; 21].join(",")),
            Err(RoleSpecError::BadCount)
        );
        assert_eq!(
            parse_role_spec("tank:Tank:1,TANK:Other:1"),
            Err(RoleSpecError::DuplicateKey("tank".to_owned()))
        );
    }

    #[test]
    fn role_key_errors_echo_only_a_bounded_raw_prefix() {
        let raw_key = "k".repeat(MAX_ROLE_KEY_ERROR_CHARS + 64);
        let bounded_key = "k".repeat(MAX_ROLE_KEY_ERROR_CHARS);
        let error = parse_role_spec(&format!("{raw_key}:Tank:2")).unwrap_err();

        assert_eq!(error, RoleSpecError::BadKey(bounded_key.clone()));
        assert_eq!(
            error.to_string(),
            format!("Invalid LFG role key \"{bounded_key}\".")
        );
    }

    #[test]
    fn role_spec_rejects_input_over_the_published_utf16_bound() {
        for oversized in [
            "x".repeat(MAX_ROLE_SPEC_CHARS + 1),
            "😀".repeat(MAX_ROLE_SPEC_CHARS / 2 + 1),
        ] {
            let error = parse_role_spec(&oversized).unwrap_err();
            assert_eq!(error, RoleSpecError::TooLong);
            assert_eq!(error.to_string(), "LFG role specification is too long.");
        }
    }

    #[test]
    fn role_spec_refuses_reserved_leave_key() {
        let reserved = RoleSpecError::ReservedKey(LFG_LEAVE_VALUE.to_owned());
        assert_eq!(parse_role_spec("__leave__:Leave:1"), Err(reserved.clone()));
        assert_eq!(
            parse_role_spec("tank:Tank:1,__leave__:Leave:1"),
            Err(reserved.clone())
        );
        assert_eq!(
            parse_role_spec("tank:Tank:1,__leave__:Leave:1,dps:DPS:1"),
            Err(reserved.clone())
        );
        assert_eq!(
            parse_role_spec("tank:Tank:1,dps:DPS:1,__leave__:Leave:1"),
            Err(reserved.clone())
        );
        for raw in [
            "__LEAVE__",
            "__Leave__",
            "__lEaVe__",
            " __leave__ ",
            "\t__LEAVE__\n",
            "\u{feff}__leave__\u{feff}",
        ] {
            assert_eq!(
                parse_role_spec(&format!("{raw}:Leave:1")),
                Err(reserved.clone()),
                "{raw:?}"
            );
            assert_eq!(
                parse_role_spec(&format!("tank:Tank:1,{raw}:Leave:1")),
                Err(reserved.clone()),
                "{raw:?}"
            );
        }
        let roles = parse_role_spec("tank:Tank:1,leave:Leave:1,__leave___:Near:1").expect("parses");
        assert_eq!(
            roles
                .iter()
                .map(|role| role.key.as_str())
                .collect::<Vec<_>>(),
            ["tank", "leave", "__leave___"]
        );
        assert_eq!(
            parse_role_spec("tank:Tank:1,TANK:Other:1"),
            Err(RoleSpecError::DuplicateKey("tank".to_owned()))
        );
        assert_eq!(
            parse_role_spec("__leave__:Leave:1,__leave__:Leave:1"),
            Err(reserved.clone())
        );
    }

    #[test]
    fn title_bounds_match_legacy() {
        assert_eq!(
            validate_title("  Friday raid  "),
            Ok("Friday raid".to_owned())
        );
        assert_eq!(validate_title("   "), Err(TitleError::BadTitle));
        assert_eq!(validate_title(""), Err(TitleError::BadTitle));
        assert_eq!(validate_title(&"x".repeat(101)), Err(TitleError::BadTitle));
        assert!(validate_title(&"x".repeat(100)).is_ok());
        assert_eq!(
            TitleError::BadTitle.to_string(),
            "LFG title must be 1-100 characters."
        );
    }

    #[test]
    fn starts_at_requires_future_iso8601() {
        let now_ms = 1_789_034_400_000;
        assert_eq!(
            normalize_starts_at("2026-09-11T20:00:00Z", now_ms),
            Ok("2026-09-11T20:00:00.000Z".to_owned())
        );
        assert_eq!(
            normalize_starts_at("2026-09-11T22:00:00+02:00", now_ms),
            Ok("2026-09-11T20:00:00.000Z".to_owned())
        );
        assert_eq!(
            normalize_starts_at("2026-09-10T10:00:00Z", now_ms),
            Err(StartsAtError::NotFuture)
        );
        assert_eq!(
            normalize_starts_at("2020-01-01T00:00:00Z", now_ms),
            Err(StartsAtError::NotFuture)
        );
        for bad in ["tomorrow", "2026-09-11 20:00:00", "not-a-date", ""] {
            assert_eq!(
                normalize_starts_at(bad, now_ms),
                Err(StartsAtError::NotIso8601),
                "{bad:?}"
            );
        }
        assert_eq!(
            StartsAtError::NotIso8601.to_string(),
            "starts-at must be an ISO-8601 timestamp."
        );
        assert_eq!(
            StartsAtError::NotFuture.to_string(),
            "starts-at must be in the future."
        );
    }

    #[test]
    fn adjudication_order_matches_legacy_transaction() {
        assert_eq!(
            adjudicate_signup(false, LfgStatus::Open, Some(1), None, "tank", 0),
            SignupOutcome::Missing
        );
        assert_eq!(
            adjudicate_signup(true, LfgStatus::Closed, Some(1), None, "tank", 0),
            SignupOutcome::Closed
        );
        assert_eq!(
            adjudicate_signup(true, LfgStatus::Open, None, None, "nope", 0),
            SignupOutcome::Missing
        );
        assert_eq!(
            adjudicate_signup(true, LfgStatus::Open, Some(1), Some("tank"), "tank", 1),
            SignupOutcome::Joined
        );
        assert_eq!(
            adjudicate_signup(true, LfgStatus::Open, Some(1), None, "tank", 1),
            SignupOutcome::Full
        );
        assert_eq!(
            adjudicate_signup(true, LfgStatus::Open, Some(1), Some("dps"), "tank", 1),
            SignupOutcome::Full
        );
        assert_eq!(
            adjudicate_signup(true, LfgStatus::Open, Some(2), Some("dps"), "tank", 0),
            SignupOutcome::Moved
        );
        assert_eq!(
            adjudicate_signup(true, LfgStatus::Open, Some(2), None, "tank", 0),
            SignupOutcome::Joined
        );
    }

    #[test]
    fn full_group_stops_offering_a_seat_until_one_frees() {
        let post = sample_post(LfgStatus::Open);
        let roles = sample_roles();
        let signup = |user: &str, role: &str| LfgSignup {
            lfg_id: post.id.clone(),
            user_id: user.to_owned(),
            role_key: role.to_owned(),
            joined_at: post.created_at.clone(),
        };
        let offered = |signups: &[LfgSignup]| -> Vec<String> {
            lfg_select_options(post.status, &roles, signups)
                .into_iter()
                .map(|option| option.value)
                .collect()
        };
        let seeking_one = [signup("1", "tank")];
        assert!(lfg_content(&post, &roles, &seeking_one).starts_with("**Friday raid** — Open"));
        assert_eq!(offered(&seeking_one), ["tank", "dps", LFG_LEAVE_VALUE]);

        let full = [signup("1", "tank"), signup("2", "dps")];
        assert!(lfg_content(&post, &roles, &full).starts_with("**Friday raid** — Full"));
        assert_eq!(offered(&full), [LFG_LEAVE_VALUE]);

        let closed = sample_post(LfgStatus::Closed);
        assert!(lfg_content(&closed, &roles, &seeking_one).starts_with("**Friday raid** — Closed"));
        assert!(lfg_select_options(closed.status, &roles, &seeking_one).is_empty());
    }

    #[test]
    fn small_group_card_lists_every_member() {
        let roles = spec_roles(
            "lfg-proof",
            &parse_role_spec("tank:Tank:2,heal:治療:1,dps:DPS:3").expect("parses"),
        );
        let mut signups = crowd(&roles[..1], 1);
        signups.extend(crowd(&roles[2..], 2));
        assert_eq!(
            lfg_content(&sample_post(LfgStatus::Open), &roles, &signups),
            "**Friday raid** — Open\n\
             Starts <t:1789156800:F>\n\
             **Tank** 1/2 — <@400000000000000000>\n\
             **治療** 0/1\n\
             **DPS** 2/3 — <@400000000000000000>, <@400000000000000001>\n\
             LFG id: `lfg-proof` — close with `/lfg-close`"
        );
    }

    #[test]
    fn crowded_group_card_counts_the_members_it_leaves_out() {
        let roles = twenty_roles("Role");
        let card = lfg_content(&raid_post(), &roles, &crowd(&roles, 70));
        for line in [
            "**00 Role** 4/99 — <@400000000000000000>, <@400000000000000020>, \
             <@400000000000000040>, <@400000000000000060>",
            "**09 Role** 4/99 — <@400000000000000009>, <@400000000000000029>, \
             <@400000000000000049> +1 more",
            "**19 Role** 3/99 — <@400000000000000019>, <@400000000000000039>, \
             <@400000000000000059>",
        ] {
            assert!(card.lines().any(|found| found == line), "{line} in {card}");
        }
    }

    #[test]
    fn crowded_card_keeps_the_earliest_signups_across_roles() {
        let post = LfgPost {
            title: "Friday raid @everyone".to_owned(),
            ..raid_post()
        };
        let roles = spec_roles(
            &post.id,
            &parse_role_spec("a:Team A:99,b:Team B:99").expect("parses"),
        );
        let mut signups = crowd(&roles, 81);
        for (i, signup) in signups.iter_mut().enumerate() {
            signup.role_key = if i < 42 { "a" } else { "b" }.to_owned();
        }
        let card = lfg_content(&post, &roles, &signups);
        let missing: Vec<_> = signups
            .iter()
            .enumerate()
            .filter(|(_, signup)| !card.contains(&format!("<@{}>", signup.user_id)))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(missing, [79, 80]);
        assert!(card.contains("**Team A** 42/99"));
        assert!(card.contains("**Team B** 39/99"));
        assert!(card.contains("<@400000000000000078> +2 more"));
    }

    #[test]
    fn group_card_shows_every_role() {
        let longest = LfgPost {
            id: "i".repeat(128),
            title: "😀".repeat(50),
            ..sample_post(LfgStatus::Open)
        };
        for (post, name, people) in [
            (raid_post(), "Role".to_owned(), 70),
            (longest.clone(), "坦".repeat(77), 70),
            (longest.clone(), "😀".repeat(38), 1_980),
            (longest, "@here".repeat(15), 70),
        ] {
            let roles = twenty_roles(&name);
            let signups = crowd(&roles, people);
            let card = lfg_content(&post, &roles, &signups);
            assert!(card.encode_utf16().count() <= MAX_MESSAGE_CHARS, "{card}");
            assert!(!crate::message_safety::contains_mass_mention(&card));
            assert!(card.ends_with(&format!(
                "\nLFG id: `{}` — close with `/lfg-close`",
                post.id
            )));
            for (n, role) in roles.iter().enumerate() {
                let seats = format!("** {}/99", role_fill(&signups, &role.role_key));
                assert!(
                    card.lines().any(
                        |line| line.starts_with(&format!("**{n:02} ")) && line.contains(&seats)
                    ),
                    "{people} signups: role {n:02} or its seat count is missing from {card}"
                );
            }
        }
    }

    #[test]
    fn preview_shows_every_role_when_names_hold_mentions() {
        for name in ["@here", "@everyone", "<@", "<@&5555>", "坦", "😀"] {
            let room = MAX_ROLE_LABEL_CHARS - "00 ".len();
            let name = name.repeat(room / crate::message_safety::text_len(name));
            let spec: Vec<String> = (0..MAX_LFG_ROLES)
                .map(|n| format!("r{n}:{n:02} {name}:{}", n + 1))
                .collect();
            let preview = preview_lfg_content(
                &"<@".repeat(MAX_TITLE_CHARS / 2),
                "2099-09-11T20:00:00Z",
                &spec.join(","),
                0,
            )
            .expect("previews");
            assert!(preview.encode_utf16().count() <= MAX_MESSAGE_CHARS);
            assert!(!crate::message_safety::contains_mass_mention(&preview));
            assert!(!preview.contains("<@"), "{preview}");
            let lines: Vec<&str> = preview.lines().skip(3).collect();
            assert_eq!(lines.len(), MAX_LFG_ROLES, "{preview}");
            for (n, line) in lines.iter().enumerate() {
                assert!(
                    line.starts_with(&format!("**{n:02} "))
                        && line.ends_with(&format!("** 0/{}", n + 1)),
                    "role {n:02} or its seat count is missing from {preview}"
                );
            }
        }
    }

    #[test]
    fn shortened_role_names_still_tell_roles_apart() {
        let long_post = LfgPost {
            id: "i".repeat(128),
            title: "😀".repeat(50),
            ..sample_post(LfgStatus::Open)
        };
        for fill in [
            "@here",
            "<@",
            "Raid night at nine with the old guard",
            "坦",
            "😀",
        ] {
            for (before, after) in [("", " "), (" ", ""), (" ", " ")] {
                // The number sits at the start, at the end, or in the middle.
                let parts = usize::from(!before.is_empty()) + usize::from(!after.is_empty());
                let side = fill.repeat(74 / parts / crate::message_safety::text_len(fill));
                let head = if before.is_empty() { "" } else { &side };
                let tail = if after.is_empty() { "" } else { &side };
                let spec: Vec<String> = (0..MAX_LFG_ROLES)
                    .map(|n| format!("r{n}:{head}{before}{n:02}{after}{tail}:{}", 99 - n))
                    .collect();
                let spec = spec.join(",");
                let roles = spec_roles("lfg-proof", &parse_role_spec(&spec).expect("parses"));
                let preview =
                    preview_lfg_content(&long_post.title, "2099-09-11T20:00:00Z", &spec, 0)
                        .expect("previews");
                for (people, text) in [
                    (0, preview),
                    (0, lfg_content(&long_post, &roles, &[])),
                    (70, lfg_content(&long_post, &roles, &crowd(&roles, 70))),
                ] {
                    assert!(text.encode_utf16().count() <= MAX_MESSAGE_CHARS, "{text}");
                    assert!(!crate::message_safety::contains_mass_mention(&text));
                    for n in 0..MAX_LFG_ROLES {
                        let seats = format!("** {}/{}", (people + 19 - n) / 20, 99 - n);
                        let named: Vec<&str> = text
                            .lines()
                            .filter(|line| line.contains(&format!("{before}{n:02}{after}")))
                            .filter(|line| line.starts_with("**") && line.contains("/"))
                            .collect();
                        assert_eq!(named.len(), 1, "role {n:02} in {text}");
                        assert!(named[0].contains(&seats), "role {n:02} in {text}");
                        if !after.is_empty() && named[0].contains('…') {
                            assert!(named[0].contains("…** "), "cut at the end: {text}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn crowded_preview_keeps_labels_with_literal_ellipses_distinct() {
        let head = "Friday veteran dungeon training group |";
        let tail = " reserved for members using voice chat";
        let mut spec = format!("r0:{head}…{tail} A:99,r1:{head}EU{tail}…:99,r2:{head}EU{tail}!:99");
        let mentions = "<@&400000000000000001>".repeat(3);
        for n in 3..20 {
            spec.push_str(&format!(",r{n}:Raid squad {n:02} {mentions}:99"));
        }
        let preview = preview_lfg_content(&"t".repeat(100), "2099-09-11T20:00:00Z", &spec, 0)
            .expect("previews");
        let labels: std::collections::HashSet<_> = preview
            .lines()
            .filter_map(|line| line.strip_suffix("** 0/99"))
            .collect();
        assert_eq!(labels.len(), 20, "{preview}");
    }

    #[test]
    fn role_names_that_differ_only_in_length_are_numbered_when_shortened() {
        let spec: Vec<String> = (0..MAX_LFG_ROLES)
            .map(|n| format!("r{n}:{}:{}", "<@".repeat(21 + n), n + 1))
            .collect();
        let preview =
            preview_lfg_content("Friday raid", "2099-09-11T20:00:00Z", &spec.join(","), 0)
                .expect("previews");
        assert!(preview.encode_utf16().count() <= MAX_MESSAGE_CHARS);
        assert!(!preview.contains("<@"), "{preview}");
        let lines: Vec<&str> = preview.lines().skip(3).collect();
        assert_eq!(lines.len(), MAX_LFG_ROLES, "{preview}");
        for (n, line) in lines.iter().enumerate() {
            assert!(
                line.starts_with(&format!("**{}. ", n + 1))
                    && line.ends_with(&format!("** 0/{}", n + 1)),
                "{line} in {preview}"
            );
        }
    }

    /// A post with an id as long as the bot's own.
    fn raid_post() -> LfgPost {
        LfgPost {
            id: "lfg-1420000000000000000".to_owned(),
            ..sample_post(LfgStatus::Open)
        }
    }

    fn twenty_roles(name: &str) -> Vec<LfgRole> {
        let spec: Vec<String> = (0..MAX_LFG_ROLES)
            .map(|n| format!("r{n}:{n:02} {name}:99"))
            .collect();
        spec_roles(
            "lfg-proof",
            &parse_role_spec(&spec.join(",")).expect("parses"),
        )
    }

    /// `people` signups dealt over `roles` in turn, with ids as long as Discord's.
    fn crowd(roles: &[LfgRole], people: usize) -> Vec<LfgSignup> {
        (0..people)
            .map(|person| LfgSignup {
                lfg_id: "lfg-proof".to_owned(),
                user_id: (400_000_000_000_000_000 + person).to_string(),
                role_key: roles[person % roles.len()].role_key.clone(),
                joined_at: "2026-09-10T10:00:00.000Z".to_owned(),
            })
            .collect()
    }

    fn sample_post(status: LfgStatus) -> LfgPost {
        LfgPost {
            id: "lfg-proof".to_owned(),
            guild_id: "111111111111111111".to_owned(),
            channel_id: "222222222222222222".to_owned(),
            message_id: Some("333333333333333333".to_owned()),
            title: "Friday raid".to_owned(),
            starts_at: "2026-09-11T20:00:00.000Z".to_owned(),
            status,
            created_by: "444444444444444444".to_owned(),
            created_at: "2026-09-10T10:00:00.000Z".to_owned(),
            closed_at: None,
        }
    }

    fn sample_roles() -> Vec<LfgRole> {
        spec_roles(
            "lfg-proof",
            &parse_role_spec("tank:Tank:1,dps:DPS:1").expect("parses"),
        )
    }

    #[test]
    fn preview_breaks_pills_preserves_timestamps_and_stays_bounded() {
        let preview = preview_lfg_content(
            "Raid @everyone <@3333>",
            "2099-09-11T20:00:00Z",
            "tank:坦克 @everyone:2,heal:治療 <@&5555>:1",
            0,
        )
        .expect("hostile preview renders");
        assert!(preview.contains("坦克") && preview.contains("治療"));
        assert!(preview.contains("<t:4092840000:F>"));
        assert!(!preview.contains("@everyone"));
        assert!(!preview.contains("<@3333>"));
        assert!(!preview.contains("<@&5555>"));
        assert_eq!(
            break_mention_pills("<a:dance:123> </lfg:456> <t:789:F> 1<a <#12> <:e:34>"),
            "<\u{200b}a:dance:123> <\u{200b}/lfg:456> <t:789:F> 1<a <\u{200b}#12> <\u{200b}:e:34>"
        );
        assert!(preview.encode_utf16().count() <= MAX_MESSAGE_CHARS);
        let title = "😀".repeat(50);
        let roles = (0..20)
            .map(|n| format!("{n:032}:{}:99", "😀".repeat(40)))
            .collect::<Vec<_>>()
            .join(",");
        let preview = preview_lfg_content(&title, "2099-09-11T20:00:00Z", &roles, 0)
            .expect("maximum preview renders");
        assert!(preview.contains(&title));
        assert!(preview.encode_utf16().count() <= MAX_MESSAGE_CHARS);
    }

    #[test]
    fn select_parsing_routes_signup_and_leave() {
        assert_eq!(
            parse_lfg_select("two:lfg:lfg-proof", "tank"),
            Some(LfgSelectAction::Signup {
                post_id: "lfg-proof".to_owned(),
                role_key: "tank".to_owned(),
            })
        );
        assert_eq!(
            parse_lfg_select("two:lfg:lfg-proof", "__leave__"),
            Some(LfgSelectAction::Leave {
                post_id: "lfg-proof".to_owned()
            })
        );
        assert_eq!(
            parse_lfg_select("two:lfg:lfg-proof", ""),
            Some(LfgSelectAction::Signup {
                post_id: "lfg-proof".to_owned(),
                role_key: String::new(),
            })
        );
        assert_eq!(parse_lfg_select("two:other:x", "tank"), None);
        assert_eq!(lfg_custom_id("lfg-proof"), "two:lfg:lfg-proof");
    }

    #[test]
    fn permission_gate_matches_legacy_runtime_check() {
        assert!(require_manage_events(PERM_MANAGE_EVENTS).is_ok());
        assert!(require_manage_events(PERM_MANAGE_EVENTS | 8).is_ok());
        assert!(require_manage_events(8).is_err());
        assert_eq!(
            require_manage_events(0),
            Err(LfgPermissionError::ManageEventsRequired)
        );
        assert_eq!(
            LfgPermissionError::ManageEventsRequired.to_string(),
            "Manage Events permission is required."
        );
    }

    /// Gate M4.36 hostile matrix, shared from #718 (vote-kick #692 matrix) so
    /// LFG proves the same inputs: mass mentions (plain and zero-width-split),
    /// user/role/channel/emoji pills, links (scheme, www, bare domain,
    /// invite), markdown and multiline block markup. Overlong payloads are
    /// driven separately below (title >100, label >80 refuse with fixed
    /// text).
    const HOSTILE_LFG_TITLES_AND_LABELS: &[&str] = &[
        "@everyone get in here",
        "@here vote yes",
        "@\u{200b}everyone split obfuscation",
        "@\u{200c}here split obfuscation",
        "<@&7654321> role pill",
        "<@987654321> user pill",
        "<#123456789> channel pill",
        "<:custom:123456789> emoji pill",
        "<a:dance:123456789> animated emoji pill",
        "see https://evil.example/phish for proof",
        "see http://evil.example/phish for proof",
        "see HTTPS://evil.example/phish for proof",
        "[click here](https://evil.example/phish)",
        "www.evil.example/phish",
        "WWW.EVIL.EXAMPLE/PHISH",
        "Www.evil.example/phish",
        "join discord.gg/abc123 for backup",
        "join DISCORD.GG/ABC123 for backup",
        "visit evil.com/phish for proof",
        "visit EVIL.COM/PHISH for proof",
        "**BAN THEM** __now__ ~~please~~ `code` ||spoiler||",
        "# heading\n> quote\n```fence```\n- list\nmultiline",
    ];

    /// Gate M4.36 board-render half: hostile titles and labels render
    /// mention-safe and bounded. `lfg_content` goes through
    /// `message_safety::content` (mass-mention neutralization + 2000
    /// UTF-16 cap); links, markdown and pills are preserved by design, so
    /// only mass mentions are asserted absent here. Full no-echo proof for
    /// refusal/error paths lives in
    /// `hostile_titles_and_labels_never_echo_in_refusals_errors_or_logs`.
    #[test]
    fn hostile_titles_and_labels_render_mention_safe_and_bounded() {
        use crate::message_safety::{contains_mass_mention, text_len, CONTENT_LIMIT};
        for hostile in HOSTILE_LFG_TITLES_AND_LABELS.iter().copied() {
            if let Ok(title) = validate_title(hostile) {
                let mut post = sample_post(LfgStatus::Open);
                post.title = title;
                let content = lfg_content(&post, &sample_roles(), &[]);
                assert!(
                    !content.contains("@everyone"),
                    "{hostile:?} mass mention in board content: {content:?}"
                );
                assert!(
                    !content.contains("@here"),
                    "{hostile:?} mass mention in board content: {content:?}"
                );
                assert!(
                    !contains_mass_mention(&content),
                    "{hostile:?} obfuscated mention survives: {content:?}"
                );
                assert!(
                    text_len(&content) <= CONTENT_LIMIT,
                    "{hostile:?} board content over the bound"
                );
            }
            match parse_role_spec(&format!("tank:{hostile}:2")) {
                Ok(parsed) => {
                    let roles = spec_roles("lfg-proof", &parsed);
                    let content = lfg_content(&sample_post(LfgStatus::Open), &roles, &[]);
                    assert!(
                        !content.contains("@everyone"),
                        "{hostile:?} label mention in board content: {content:?}"
                    );
                    assert!(
                        !content.contains("@here"),
                        "{hostile:?} label mention in board content: {content:?}"
                    );
                    assert!(
                        !contains_mass_mention(&content),
                        "{hostile:?} label obfuscation survives: {content:?}"
                    );
                    assert!(
                        text_len(&content) <= CONTENT_LIMIT,
                        "{hostile:?} label board content over the bound"
                    );
                    // Select option labels are Discord plain-text entries (no
                    // mention parsing); the mention-safe surface is
                    // `lfg_content` via `message_safety::content`. Options
                    // must stay within the legacy 100 UTF-16 cap without
                    // panicking on hostile Unicode.
                    for option in lfg_select_options(LfgStatus::Open, &roles, &[]) {
                        assert!(
                            option.label.encode_utf16().count() <= MAX_OPTION_LABEL_CHARS,
                            "{hostile:?} option label over the bound: {option:?}"
                        );
                    }
                }
                Err(err) => {
                    assert!(
                        !err.to_string().contains(hostile),
                        "{hostile:?} label echoed in refusal: {err:?}"
                    );
                }
            }
        }
        for hostile in [
            format!("@everyone {}", "x".repeat(200)),
            "x".repeat(600),
            format!("**{}**", "x".repeat(600)),
        ] {
            assert_eq!(validate_title(&hostile), Err(TitleError::BadTitle));
            assert!(
                !TitleError::BadTitle.to_string().contains(&hostile),
                "overlong title echoed"
            );
        }
        for label in ["y".repeat(81), "y".repeat(600)] {
            assert_eq!(
                parse_role_spec(&format!("tank:{label}:2")),
                Err(RoleSpecError::BadLabel)
            );
            assert!(
                !RoleSpecError::BadLabel.to_string().contains(&label),
                "overlong label echoed"
            );
        }
    }
}

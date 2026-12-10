//! Owner brand for user-visible Discord surfaces.
//!
//! Icon 1 (gradient "T" in a broken octagon) is the owner's chosen mark.
//! The raster asset lives at `assets/brand/two-icon-1-dark-512.png`; its
//! approved Cloudflare Images copy is served through [`BRAND_ICON_URL`]
//! for embed footer icons. Avatar synchronization is a separate operation.
//!
//! Colours come from the Ember Hours design kit
//! (`TogetherWeOwn/two-design-kit`), not from hand-set hex: the generated
//! file `brand_tokens.rs` is vendored byte-exact from the kit's
//! `dist/rust/brand_tokens.rs` at the pinned tag in [`BRAND_KIT_TAG`], and
//! the mapping from kit colours to embed kinds is declared once here, in
//! [`EmbedKind`]. The drift test in this module fails on any hand edit of
//! the vendored file (it checks every byte, offline); the re-vendor script
//! `scripts/vendor_brand_tokens.py --check-upstream` compares the pinned
//! tag's bytes against the committed copy (needs network); `--check` checks
//! the pinned digest offline.
//!
//! Pinned kit tag: `v0.2.0` (the tag the kit owner announced for consumers;
//! the roadmap card was written when only `v0.1.0` existed, and `v0.2.0` is
//! a superset of it).
//!
//! Kit Discord spec notes that shape this module:
//!
//! * The default embed colour is ember (`BRAND_DISCORD_EMBED_DEFAULT`), the
//!   logo's top stop and the site's action colour. Pink means *live* on the
//!   site and nowhere else, so the old pink default moved to
//!   [`EmbedKind::Live`]; every bot embed keeps the brand while the colour
//!   language matches the site. Icon 1 (the asset) and the footer text do
//!   not change; Icon 1 is delivered through Cloudflare Images.
//! * [`BRAND_ICON_URL`] and [`BRAND_FOOTER_TEXT`] stay hand-kept here: the
//!   kit spec leaves assets and copy in `brand.rs`; only colours are tokens.
//! * Per-surface footers read `Together We Own · <surface>` (spec §2); the
//!   shared [`brand_footer`] keeps the base text so this card changes no
//!   embed's visible layout, and [`brand_footer_for`] builds the suffixed
//!   form for the restyle cards.
//!
//! Update procedure (bump tag → re-vendor → drift green), in full in
//! `docs/staging-help-embed-smoke.md`: run
//! `scripts/vendor_brand_tokens.py` (optionally `--tag`), and keep the green
//! `cargo test -p two-bot-discord brand` run in the PR.

use twilight_model::channel::message::embed::{Embed, EmbedFooter};

/// Byte-exact generated tokens from `TogetherWeOwn/two-design-kit` `v0.2.0`.
#[path = "brand_tokens.rs"]
pub mod brand_tokens;

/// Pinned design-kit release tag the vendored tokens were copied from.
///
/// `scripts/vendor_brand_tokens.py --check-upstream` compares exactly this
/// tag against `brand_tokens.rs`; use `--tag` to re-vendor a new release.
pub const BRAND_KIT_TAG: &str = "v0.2.0";

/// FNV-1a 64 hash of the vendored `brand_tokens.rs` bytes at [`BRAND_KIT_TAG`].
///
/// The drift test recomputes this over `include_bytes!`, so any hand edit —
/// even one constant — fails offline. `scripts/vendor_brand_tokens.py`
/// prints the replacement value after a legitimate re-vendor.
pub const BRAND_TOKENS_FNV1A64: u64 = 0x8EBB19B4E7C8C29F;

/// Kit Discord embed colour, by meaning (kit Discord spec §3).
///
/// Later restyle cards call [`brand_embed`] with one of these instead of
/// setting colours inline; the mapping to kit constants lives only in
/// [`EmbedKind::color`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedKind {
    /// The community speaking: events posted, help, announcements.
    Default,
    /// Something is happening now.
    Live,
    /// Frozen attendance.
    Echo,
    /// A member's own action succeeded.
    Ok,
    /// A change or degraded state.
    Warn,
    /// Cancelled or failed.
    Danger,
    /// Moderator-only and diagnostics.
    Neutral,
}

impl EmbedKind {
    /// The kit colour for this kind. The generated module is the only
    /// source: no hex literal may appear here.
    #[must_use]
    pub fn color(self) -> u32 {
        use self::brand_tokens::*;
        match self {
            Self::Default => BRAND_DISCORD_EMBED_DEFAULT,
            Self::Live => BRAND_DISCORD_EMBED_LIVE,
            Self::Echo => BRAND_DISCORD_EMBED_ECHO,
            Self::Ok => BRAND_DISCORD_EMBED_OK,
            Self::Warn => BRAND_DISCORD_EMBED_WARN,
            Self::Danger => BRAND_DISCORD_EMBED_DANGER,
            Self::Neutral => BRAND_DISCORD_EMBED_NEUTRAL,
        }
    }
}

/// Public Cloudflare Images delivery URL of the approved Icon 1 dark PNG (512x512).
///
/// The committed original remains the rollback asset; see
/// `docs/staging-help-embed-smoke.md` for the delivery and rollback contract.
pub const BRAND_ICON_URL: &str =
    "https://imagedelivery.net/cNVnKlHCCMxI9vqDkwBbUQ/two-icon1-dark512-4469ca165f03/public";

/// Footer text shown on bot-authored embeds.
pub const BRAND_FOOTER_TEXT: &str = "Together We Own";

/// Footer block shared by every bot-authored embed.
#[must_use]
pub fn brand_footer() -> EmbedFooter {
    brand_footer_for("")
}

/// Footer block for one named surface, per the kit Discord spec
/// (`Together We Own · <surface>`). An empty surface keeps the base text,
/// which is what [`brand_footer`] does.
#[must_use]
pub fn brand_footer_for(surface: &str) -> EmbedFooter {
    let text = if surface.is_empty() {
        BRAND_FOOTER_TEXT.to_owned()
    } else {
        format!("{BRAND_FOOTER_TEXT} · {surface}")
    };
    EmbedFooter {
        icon_url: Some(BRAND_ICON_URL.to_owned()),
        proxy_icon_url: None,
        text,
    }
}

/// Apply one kit embed colour and the shared footer to an embed under
/// construction.
#[must_use]
pub fn brand_embed(kind: EmbedKind, mut embed: Embed) -> Embed {
    embed.color = Some(kind.color());
    embed.footer = Some(brand_footer());
    embed
}

/// Build a text-only-footer embed for an ephemeral reply (kit Discord spec §7).
#[must_use]
pub fn ephemeral_reply_embed(kind: EmbedKind, surface: &str, text: String) -> Embed {
    let mut footer = brand_footer_for(surface);
    footer.icon_url = None;
    let mut embed = brand_embed(
        kind,
        Embed {
            author: None,
            color: None,
            description: Some(text),
            fields: Vec::new(),
            flags: None,
            footer: None,
            image: None,
            kind: "rich".to_owned(),
            provider: None,
            thumbnail: None,
            timestamp: None,
            title: None,
            url: None,
            video: None,
        },
    );
    embed.footer = Some(footer);
    embed
}

/// Render RSVP outcomes without the database-backed interaction machinery.
pub(crate) fn rsvp_reply_embed(result: Result<String, String>) -> Embed {
    let (kind, text) = match result {
        Ok(text) => (EmbedKind::Ok, text),
        Err(text) => (EmbedKind::Danger, text),
    };
    // Preserve the existing content sanitizer and its 2000-character bound.
    ephemeral_reply_embed(kind, "Events", two_bot_core::message_safety::content(&text))
}

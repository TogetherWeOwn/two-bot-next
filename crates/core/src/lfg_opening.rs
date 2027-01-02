//! Host-approved group opening contract for TWO Web game pages (#3955).
//!
//! Pure, DB-free projection matching `two-web-next` `src/games/group-opening.ts`
//! and `src/games/offer-selection.ts` (at commit `7e2e726eab324f9394351dafc089f0e5831ee451`).
//!
//! Invariants enforced here:
//! - Only posts with explicit host-selected `game_id`, `platform`,
//!   `public_listing = true`, and `listing_approved_at` are ever projected.
//!   Nothing is inferred from the post title.
//! - Private, unlisted, withdrawn, closed, started, stale (> 15 min), and
//!   future-skewed (`checked_at > now`) posts are excluded.
//! - Output carries seat counts (`places`, `taken`) and never any member or
//!   host identity.
//! - Wire `platform` values stay lowercase (`"pc"`, `"console"`) because
//!   `two-web-next`'s `platformName()` maps `"pc" -> "PC"` and
//!   `"console" -> "Console"` (passing `"PC"` yields `"Pc"` and fails to match).
//! - [`select_group_opening`] strips `destination`, `places`, and `open` for
//!   full groups, matching `groupOpening()` on the website.

#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::lfg::{iso_millis_utc, LfgStatus};

/// Maximum age of a listing's seat check (`15 * 60 * 1000` ms), matching
/// `LISTING_FRESH_MS` in `two-web-next` `src/games/group-opening.ts`.
pub const LISTING_FRESH_MS: i64 = 15 * 60 * 1000;

/// Minimal read-only metadata and aggregate seat counts for one `lfg_posts` row.
///
/// Intentionally omits `created_by` and any signup `user_id` values so member
/// identities can never cross into the web feed projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupOpeningRecord {
    pub id: String,
    pub guild_id: String,
    pub channel_id: String,
    pub message_id: Option<String>,
    pub game_id: Option<String>,
    pub platform: Option<String>,
    pub title: String,
    /// RFC-3339 / ISO-8601 UTC start timestamp.
    pub starts_at: String,
    pub public_listing: bool,
    /// RFC-3339 / ISO-8601 UTC timestamp when the host explicitly approved listing.
    pub listing_approved_at: Option<String>,
    pub status: LfgStatus,
    /// Total configured role slots (`SUM(lfg_roles.slots)`).
    pub places: i64,
    /// Total current signups (`COUNT(lfg_signups.*)`).
    pub taken: i64,
    /// RFC-3339 / ISO-8601 UTC timestamp when the feed read this row and counts.
    pub checked_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListingVisibility {
    Public,
    Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListingStatus {
    Open,
    Closed,
}

/// One feed item in the exact shape parsed by `two-web-next` `group-opening.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupOpeningListing {
    pub id: String,
    pub game_id: String,
    pub platform: String,
    pub title: String,
    pub starts_at: String,
    pub visibility: ListingVisibility,
    pub host_approved: bool,
    pub status: ListingStatus,
    pub places: u32,
    pub taken: u32,
    pub destination: String,
    pub checked_at: String,
}

/// Feed envelope `{ "data": [...] }` matching `readGroupFeed` in `two-web-next`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupOpeningFeed {
    pub data: Vec<GroupOpeningListing>,
}

/// Visitor-facing opening decision matching `GroupOpening` in `group-opening.ts`.
///
/// Full groups omit `destination`, `places`, and `open` so no join link is
/// exposed once all seats are taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum GroupOpening {
    Open {
        id: String,
        title: String,
        #[serde(rename = "startsAt")]
        starts_at: String,
        #[serde(rename = "checkedAt")]
        checked_at: String,
        platform: String,
        places: u32,
        open: u32,
        destination: String,
    },
    Full {
        id: String,
        title: String,
        #[serde(rename = "startsAt")]
        starts_at: String,
        #[serde(rename = "checkedAt")]
        checked_at: String,
        platform: String,
    },
    None,
}

/// Matches `platformName` in `two-web-next` `src/games/offer-selection.ts`.
#[must_use]
pub fn platform_name(platform: &str) -> String {
    match platform {
        "pc" => "PC".to_owned(),
        "console" => "Console".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// Matches `^[a-z0-9][a-z0-9_-]{0,31}$` from migration `0522`.
#[must_use]
pub fn is_valid_platform_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    bytes.len() <= 32
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && rest
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

fn is_channel_snowflake(value: &str) -> bool {
    (17..=20).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

/// Build a validated Discord message URL matching `group-opening.ts`:
/// `^https://discord\.com/channels/\d{17,20}/\d{17,20}/\d{17,20}$`.
#[must_use]
pub fn discord_destination(guild_id: &str, channel_id: &str, message_id: &str) -> Option<String> {
    (is_channel_snowflake(guild_id)
        && is_channel_snowflake(channel_id)
        && is_channel_snowflake(message_id))
    .then(|| format!("https://discord.com/channels/{guild_id}/{channel_id}/{message_id}"))
}

fn is_valid_destination(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://discord.com/channels/") else {
        return false;
    };
    let mut parts = rest.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(guild), Some(channel), Some(message), None)
            if is_channel_snowflake(guild)
                && is_channel_snowflake(channel)
                && is_channel_snowflake(message)
    )
}

fn parse_rfc3339_ms(value: &str) -> Option<(OffsetDateTime, i128)> {
    use time::format_description::well_known::Rfc3339;
    let parsed = OffsetDateTime::parse(value, &Rfc3339).ok()?;
    let ms = i128::from(parsed.unix_timestamp()) * 1000 + i128::from(parsed.millisecond());
    Some((parsed, ms))
}

fn is_fresh(checked_ms: i128, now_ms: i128) -> bool {
    let age_ms = now_ms - checked_ms;
    age_ms >= 0 && age_ms <= i128::from(LISTING_FRESH_MS)
}

/// Project one record into a public feed entry, returning `None` if any host
/// approval, metadata, destination, status, start-time, or freshness gate fails.
#[must_use]
pub fn project_listing(
    record: &GroupOpeningRecord,
    now: OffsetDateTime,
) -> Option<GroupOpeningListing> {
    if !record.public_listing || record.status != LfgStatus::Open {
        return None;
    }
    let game_id = record.game_id.as_deref()?;
    if game_id.trim().is_empty() {
        return None;
    }
    let platform = record.platform.as_deref()?;
    if !is_valid_platform_slug(platform) {
        return None;
    }
    let approved_at = record.listing_approved_at.as_deref()?;
    let _ = parse_rfc3339_ms(approved_at)?;

    let message_id = record.message_id.as_deref()?;
    let destination = discord_destination(&record.guild_id, &record.channel_id, message_id)?;

    let now_ms = i128::from(now.unix_timestamp()) * 1000 + i128::from(now.millisecond());
    let (starts_dt, starts_ms) = parse_rfc3339_ms(&record.starts_at)?;
    if starts_ms <= now_ms {
        return None;
    }
    let (checked_dt, checked_ms) = parse_rfc3339_ms(&record.checked_at)?;
    if !is_fresh(checked_ms, now_ms) {
        return None;
    }

    let places = u32::try_from(record.places).ok().filter(|&p| p >= 1)?;
    let taken = u32::try_from(record.taken).ok()?;

    Some(GroupOpeningListing {
        id: record.id.clone(),
        game_id: game_id.to_owned(),
        platform: platform.to_owned(),
        title: record.title.clone(),
        starts_at: iso_millis_utc(starts_dt),
        visibility: ListingVisibility::Public,
        host_approved: true,
        status: ListingStatus::Open,
        places,
        taken,
        destination,
        checked_at: iso_millis_utc(checked_dt),
    })
}

/// Filter and sort records into a [`GroupOpeningFeed`] for one exact game ID
/// and normalized platform, ordered by earliest `startsAt` then `id`.
#[must_use]
pub fn project_group_feed(
    records: &[GroupOpeningRecord],
    game_id: &str,
    platform: &str,
    now: OffsetDateTime,
) -> GroupOpeningFeed {
    let wanted_platform = platform.trim().to_ascii_lowercase();
    if game_id.trim().is_empty() || !is_valid_platform_slug(&wanted_platform) {
        return GroupOpeningFeed { data: Vec::new() };
    }
    let wanted_display = platform_name(&wanted_platform);
    let mut entries: Vec<(i128, GroupOpeningListing)> = records
        .iter()
        .filter_map(|record| {
            let listing = project_listing(record, now)?;
            if listing.game_id != game_id || platform_name(&listing.platform) != wanted_display {
                return None;
            }
            let (_, starts_ms) = parse_rfc3339_ms(&listing.starts_at)?;
            Some((starts_ms, listing))
        })
        .collect();
    entries.sort_by(|(a_ms, a), (b_ms, b)| a_ms.cmp(b_ms).then_with(|| a.id.cmp(&b.id)));
    GroupOpeningFeed {
        data: entries.into_iter().map(|(_, listing)| listing).collect(),
    }
}

/// Mirror of `groupOpening(feed, gameId, offer, now)` in `two-web-next`.
///
/// Selects the earliest open listing with free seats, falling back to the
/// earliest full listing (with its join link stripped). Returns
/// [`GroupOpening::None`] when nothing matches or is fresh and upcoming.
#[must_use]
pub fn select_group_opening(
    feed: &GroupOpeningFeed,
    game_id: &str,
    offer_platform: &str,
    now: OffsetDateTime,
) -> GroupOpening {
    if game_id.trim().is_empty() || offer_platform.trim().is_empty() {
        return GroupOpening::None;
    }
    let wanted_platform = if is_valid_platform_slug(offer_platform) {
        platform_name(offer_platform)
    } else {
        offer_platform.to_owned()
    };
    let now_ms = i128::from(now.unix_timestamp()) * 1000 + i128::from(now.millisecond());
    let mut offered: Vec<(i128, &GroupOpeningListing)> = feed
        .data
        .iter()
        .filter_map(|group| {
            if group.game_id != game_id
                || platform_name(&group.platform) != wanted_platform
                || group.visibility != ListingVisibility::Public
                || !group.host_approved
                || group.status != ListingStatus::Open
                || group.places < 1
                || !is_valid_destination(&group.destination)
            {
                return None;
            }
            let (_, starts_ms) = parse_rfc3339_ms(&group.starts_at)?;
            let (_, checked_ms) = parse_rfc3339_ms(&group.checked_at)?;
            if starts_ms <= now_ms || !is_fresh(checked_ms, now_ms) {
                return None;
            }
            Some((starts_ms, group))
        })
        .collect();
    offered.sort_by_key(|(starts_ms, _)| *starts_ms);

    let chosen = offered
        .iter()
        .map(|(_, g)| *g)
        .find(|g| g.taken < g.places)
        .or_else(|| offered.first().map(|(_, g)| *g));
    let Some(group) = chosen else {
        return GroupOpening::None;
    };
    if group.taken >= group.places {
        return GroupOpening::Full {
            id: group.id.clone(),
            title: group.title.clone(),
            starts_at: group.starts_at.clone(),
            checked_at: group.checked_at.clone(),
            platform: wanted_platform,
        };
    }
    GroupOpening::Open {
        id: group.id.clone(),
        title: group.title.clone(),
        starts_at: group.starts_at.clone(),
        checked_at: group.checked_at.clone(),
        platform: wanted_platform,
        places: group.places,
        open: group.places - group.taken,
        destination: group.destination.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const GUILD: &str = "111111111111111111";
    const CHANNEL: &str = "222222222222222222";
    const MESSAGE: &str = "333333333333333333";
    const GAME: &str = "gda_elden_ring";

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_798_891_200).unwrap() // 2027-01-02T12:00:00Z
    }

    fn base_record(id: &str) -> GroupOpeningRecord {
        GroupOpeningRecord {
            id: id.to_owned(),
            guild_id: GUILD.to_owned(),
            channel_id: CHANNEL.to_owned(),
            message_id: Some(MESSAGE.to_owned()),
            game_id: Some(GAME.to_owned()),
            platform: Some("pc".to_owned()),
            title: "Co-op bosses".to_owned(),
            starts_at: "2027-01-02T14:00:00.000Z".to_owned(),
            public_listing: true,
            listing_approved_at: Some("2027-01-02T11:30:00.000Z".to_owned()),
            status: LfgStatus::Open,
            places: 4,
            taken: 1,
            checked_at: "2027-01-02T11:55:00.000Z".to_owned(),
        }
    }

    #[test]
    fn unlisted_private_withdrawn_and_title_only_posts_stay_hidden() {
        // Legacy/default row whose title names the game and platform.
        let mut legacy = base_record("legacy");
        legacy.title = "Elden Ring PC co-op!".to_owned();
        legacy.game_id = None;
        legacy.platform = None;
        legacy.public_listing = false;
        legacy.listing_approved_at = None;

        let mut missing_game = base_record("no-game");
        missing_game.title = "gda_elden_ring pc".to_owned();
        missing_game.game_id = None;

        let mut missing_platform = base_record("no-platform");
        missing_platform.title = "PC group".to_owned();
        missing_platform.platform = None;

        let mut private = base_record("private");
        private.public_listing = false;

        let mut unapproved = base_record("unapproved");
        unapproved.listing_approved_at = None;

        let mut wrong_game = base_record("wrong-game");
        wrong_game.game_id = Some("gda_other".to_owned());

        let mut wrong_platform = base_record("wrong-platform");
        wrong_platform.platform = Some("console".to_owned());

        let mut uppercase_platform = base_record("upper-platform");
        uppercase_platform.platform = Some("PC".to_owned());

        let records = [
            legacy,
            missing_game,
            missing_platform,
            private,
            unapproved,
            wrong_game,
            wrong_platform,
            uppercase_platform,
        ];
        let feed = project_group_feed(&records, GAME, "pc", now());
        assert!(feed.data.is_empty());
        assert_eq!(
            select_group_opening(&feed, GAME, "PC", now()),
            GroupOpening::None
        );
    }

    #[test]
    fn closed_started_stale_and_future_skewed_posts_disappear() {
        let mut closed = base_record("closed");
        closed.status = LfgStatus::Closed;

        let mut started_exact = base_record("started-exact");
        started_exact.starts_at = "2027-01-02T12:00:00.000Z".to_owned();

        let mut started_past = base_record("started-past");
        started_past.starts_at = "2027-01-02T11:59:59.999Z".to_owned();

        let mut stale = base_record("stale");
        stale.checked_at = "2027-01-02T11:44:59.999Z".to_owned();

        let mut skewed = base_record("skewed");
        skewed.checked_at = "2027-01-02T12:00:00.001Z".to_owned();

        let mut zero_places = base_record("zero-places");
        zero_places.places = 0;

        let mut bad_message = base_record("bad-message");
        bad_message.message_id = Some("not-a-snowflake".to_owned());

        let records = [
            closed,
            started_exact,
            started_past,
            stale,
            skewed,
            zero_places,
            bad_message,
        ];
        let feed = project_group_feed(&records, GAME, "pc", now());
        assert!(feed.data.is_empty());

        // Exact boundary checks: +1ms start and exact 15-minute check remain valid.
        let mut edge = base_record("edge");
        edge.starts_at = "2027-01-02T12:00:00.001Z".to_owned();
        edge.checked_at = "2027-01-02T11:45:00.000Z".to_owned();
        let edge_feed = project_group_feed(&[edge], GAME, "pc", now());
        assert_eq!(edge_feed.data.len(), 1);
    }

    #[test]
    fn full_group_loses_join_link_and_open_group_wins_over_earlier_full() {
        let mut full = base_record("full");
        full.starts_at = "2027-01-02T13:00:00.000Z".to_owned();
        full.places = 3;
        full.taken = 3;

        let full_feed = project_group_feed(&[full.clone()], GAME, "pc", now());
        assert_eq!(full_feed.data.len(), 1);
        let selected_full = select_group_opening(&full_feed, GAME, "PC", now());
        let json = serde_json::to_value(&selected_full).expect("serialize");
        assert_eq!(json["state"], "full");
        assert_eq!(json["platform"], "PC");
        assert!(json.get("destination").is_none());
        assert!(json.get("places").is_none());
        assert!(json.get("open").is_none());

        // Adding a later open group prefers the open seats.
        let mut open_later = base_record("open-later");
        open_later.starts_at = "2027-01-02T15:00:00.000Z".to_owned();
        open_later.places = 4;
        open_later.taken = 2;

        let both_feed = project_group_feed(&[full, open_later], GAME, "pc", now());
        assert_eq!(both_feed.data.len(), 2);
        let selected = select_group_opening(&both_feed, GAME, "PC", now());
        assert_eq!(
            selected,
            GroupOpening::Open {
                id: "open-later".to_owned(),
                title: "Co-op bosses".to_owned(),
                starts_at: "2027-01-02T15:00:00.000Z".to_owned(),
                checked_at: "2027-01-02T11:55:00.000Z".to_owned(),
                platform: "PC".to_owned(),
                places: 4,
                open: 2,
                destination: format!("https://discord.com/channels/{GUILD}/{CHANNEL}/{MESSAGE}"),
            }
        );
    }

    #[test]
    fn serialized_feed_matches_web_contract_without_member_identities() {
        let feed = project_group_feed(&[base_record("ok")], GAME, "pc", now());
        let value = serde_json::to_value(&feed).expect("serialize");
        let item = value["data"][0].as_object().expect("listing object");
        let keys: BTreeSet<&str> = item.keys().map(String::as_str).collect();
        let expected: BTreeSet<&str> = [
            "id",
            "gameId",
            "platform",
            "title",
            "startsAt",
            "visibility",
            "hostApproved",
            "status",
            "places",
            "taken",
            "destination",
            "checkedAt",
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, expected);
        assert_eq!(item["platform"], "pc");
        assert_eq!(item["visibility"], "public");
        assert_eq!(item["hostApproved"], true);
        assert_eq!(item["status"], "open");
        assert_eq!(item["places"], 4);
        assert_eq!(item["taken"], 1);
        assert_eq!(
            item["destination"],
            format!("https://discord.com/channels/{GUILD}/{CHANNEL}/{MESSAGE}")
        );
        // Confirm platformName matches two-web-next offer-selection.ts.
        assert_eq!(platform_name("pc"), "PC");
        assert_eq!(platform_name("console"), "Console");
        assert_eq!(platform_name("switch"), "Switch");
    }

    #[test]
    fn select_group_opening_rejects_stale_or_tampered_feed_entries() {
        let feed = project_group_feed(&[base_record("ok")], GAME, "pc", now());

        // Advancing now past LISTING_FRESH_MS makes the listing disappear.
        let stale_now = now() + time::Duration::milliseconds(LISTING_FRESH_MS + 1);
        assert_eq!(
            select_group_opening(&feed, GAME, "PC", stale_now),
            GroupOpening::None
        );

        // Tampered destination is dropped.
        let mut bad_dest = feed.clone();
        bad_dest.data[0].destination = "https://discord.com/invite/abc".to_owned();
        assert_eq!(
            select_group_opening(&bad_dest, GAME, "PC", now()),
            GroupOpening::None
        );

        // Flipped visibility or approval is dropped.
        let mut private = feed;
        private.data[0].visibility = ListingVisibility::Private;
        assert_eq!(
            select_group_opening(&private, GAME, "PC", now()),
            GroupOpening::None
        );
    }
}

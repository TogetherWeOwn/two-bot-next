//! Keeps the website's picture of the server current.
//!
//! Every post carries everything the site shows live: who is in which voice
//! room, the member counts and Discord's scheduled events. A post replaces the
//! one before it, so a lost post, a bot restart or a site deploy is repaired by
//! the next one and nothing has to be replayed.
//!
//! The site hides its live numbers when posts stop, so the feed only posts
//! while the gateway is connected and the cache holds the whole server with no
//! gateway event missed since Discord sent it.

use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::{
    sync::{watch, RwLock},
    time::{sleep, sleep_until, timeout, Instant},
};
use tracing::Instrument as _;
use twilight_cache_inmemory::DefaultInMemoryCache;
use twilight_model::{
    guild::{Permissions, Role},
    id::{marker::GuildMarker, Id},
};
use two_bot::{live_delivery::Delivery, live_transport::LiveTransport};
use two_bot_core::{
    backup::guild_config::LIVE_GUILD_ID,
    community_snapshots::{
        build_community_snapshot, build_counter_reading, match_rank_roles, RaidWindow, RankRole,
        RosterMember,
    },
    internal_action_store::InternalActionStore,
    website_store::read_raid_windows,
    Secret, Snowflake,
};
use two_bot_discord::{channel_access::resolve_channel_access, ActionExecutor, SharedCache};

use crate::{
    gateway::GatewayState,
    voice_snapshot::{collect_rooms, observed_at_now, project, RoomDraft, VoiceOccupancyClock},
    website_jobs,
};

/// The site this bot posts to, for example `https://site.example`. Unset
/// leaves the feed off.
const SITE_ORIGIN: &str = "TWO_LIVE_SITE_ORIGIN";
/// The site and the bot already share this key for signed actions. The signed
/// text names the path, so a signature for one route is refused by the other.
const KEY_ID: &str = "TWO_INTERNAL_WEB_JOBS_KEY_ID";
const KEY: &str = "TWO_INTERNAL_WEB_JOBS_SECRET";

/// Collect a burst of gateway events into one post.
const SETTLE: Duration = Duration::from_millis(100);
/// Post at least this often. The site treats a longer silence as an outage.
const HEARTBEAT: Duration = Duration::from_secs(10);
const POST_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(10);
/// Facts that Discord or the database has to be asked for.
const LOOKUP_EVERY: Duration = Duration::from_secs(60);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// A lookup that keeps failing stops being shown after this long.
const LOOKUP_MAX_AGE: Duration = Duration::from_secs(180);
/// Discord allows this many scheduled events in a server.
const MAX_EVENTS: usize = 100;

pub(crate) struct LiveFeed {
    guild: Snowflake,
    /// The configured rank roles, read only for the home server.
    home_rank_role_ids: Option<String>,
    cache: Arc<SharedCache>,
    clock: Arc<VoiceOccupancyClock>,
    gateway: Arc<RwLock<GatewayState>>,
    transport: LiveTransport,
    rest: ActionExecutor,
    pool: PgPool,
    lookups: watch::Sender<Lookups>,
}

#[derive(Default)]
struct Lookups {
    online: Option<Dated<i64>>,
    raid_windows: Option<Dated<Vec<RaidWindow>>>,
    event_keys: Option<Dated<HashMap<Snowflake, String>>>,
    scheduled_events: Option<Dated<Vec<Value>>>,
}

struct Dated<T>(Instant, T);

fn current<T>(value: Option<&Dated<T>>) -> Option<&T> {
    value
        .filter(|Dated(at, _)| at.elapsed() < LOOKUP_MAX_AGE)
        .map(|Dated(_, value)| value)
}

impl LiveFeed {
    /// `None` when the feed is off. A bad setting is logged and leaves the feed
    /// off, because the rest of the bot does not depend on it.
    pub(crate) fn from_env(
        guild: Snowflake,
        cache: Arc<SharedCache>,
        clock: Arc<VoiceOccupancyClock>,
        gateway: Arc<RwLock<GatewayState>>,
        rest: ActionExecutor,
        pool: PgPool,
    ) -> Option<Self> {
        let setting = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        let origin = setting(SITE_ORIGIN)?;
        let transport = setting(KEY_ID)
            .zip(setting(KEY).map(Secret::new))
            .and_then(|(key_id, key)| LiveTransport::new(&origin, &key_id, key));
        let Some(transport) = transport else {
            tracing::error!(
                error_class = "live_feed_misconfigured",
                "live feed needs an https site origin and the web-jobs signing key; feed off"
            );
            return None;
        };
        Some(Self {
            guild,
            home_rank_role_ids: std::env::var(website_jobs::HOME_RANK_ROLE_IDS).ok(),
            cache,
            clock,
            gateway,
            transport,
            rest,
            pool,
            lookups: watch::Sender::default(),
        })
    }

    pub(crate) fn start(self, stopping: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        tracing::info!(msg = "live_feed_started", "live feed started");
        tokio::spawn(
            async move {
                tokio::select! {
                    () = crate::server::shutdown_requested(stopping) => {}
                    _ = async {
                        tokio::join!(self.look_up(), self.follow_events(), self.post_changes())
                    } => {}
                }
            }
            .in_current_span(),
        )
    }

    async fn post_changes(&self) {
        let transport = &self.transport;
        drive(
            self.cache.site_changes(),
            self.lookups.subscribe(),
            || self.observe(),
            move |body| async move { transport.attempt(&body).await },
        )
        .await;
    }

    /// Refresh the lookups beside the posts, so a slow answer from Discord or
    /// the database never holds back a voice change.
    async fn look_up(&self) {
        let guild = self.guild.to_string();
        let store = InternalActionStore::new(self.pool.clone());
        loop {
            let counts_path = format!("/guilds/{guild}?with_counts=true");
            let (counts, windows, keys) = tokio::join!(
                timeout(LOOKUP_TIMEOUT, website_jobs::get(&self.rest, &counts_path)),
                timeout(LOOKUP_TIMEOUT, read_raid_windows(&self.pool, &guild)),
                timeout(LOOKUP_TIMEOUT, store.windowed_event_voice_keys(&guild)),
            );
            let now = Instant::now();
            self.lookups.send_modify(|lookups| {
                if let Ok(Ok(counts)) = counts {
                    lookups.online = counts["approximate_presence_count"]
                        .as_i64()
                        .filter(|online| *online >= 0)
                        .map(|online| Dated(now, online));
                }
                if let Ok(Ok(windows)) = windows {
                    lookups.raid_windows = windows.map(|windows| Dated(now, windows));
                }
                if let Ok(Ok(keys)) = keys {
                    let keys = keys
                        .into_iter()
                        .filter_map(|(room, key)| Some((room.parse().ok()?, key)))
                        .collect();
                    lookups.event_keys = Some(Dated(now, keys));
                }
            });
            sleep(LOOKUP_EVERY).await;
        }
    }

    /// Read Discord's list again after each change to it. The list is the whole
    /// truth, so a missed gateway event is repaired by the next read.
    async fn follow_events(&self) {
        let path = format!("/guilds/{}/scheduled-events", self.guild);
        let mut changes = self.cache.site_changes();
        loop {
            let seen = *changes.borrow_and_update();
            if let Ok(Ok(Value::Array(events))) =
                timeout(LOOKUP_TIMEOUT, website_jobs::get(&self.rest, &path)).await
            {
                let shown = events.iter().take(MAX_EVENTS).map(shown_event).collect();
                self.lookups.send_modify(|lookups| {
                    lookups.scheduled_events = Some(Dated(Instant::now(), shown));
                });
            }
            tokio::select! {
                _ = changes.wait_for(|count| *count != seen) => {}
                () = sleep(LOOKUP_EVERY) => {}
            }
        }
    }

    /// The whole live state, or `None` while it cannot be proven complete.
    fn observe(&self) -> Option<Vec<u8>> {
        if *self.gateway.try_read().ok()? != GatewayState::Connected {
            return None;
        }
        let (mut rooms, private, roster, roles) =
            self.cache
                .with_continuous_voice_snapshot(self.guild, |cache| {
                    let rooms = collect_rooms(cache, self.guild)?;
                    let roles = roles(cache, self.guild)?;
                    let private = private_rooms(cache, self.guild, &rooms, &roles)?;
                    Some((rooms, private, complete_roster(cache, self.guild), roles))
                })??;
        self.clock.stamp_rooms(self.guild, &mut rooms);
        let lookups = self.lookups.borrow();
        if let Some(keys) = current(lookups.event_keys.as_ref()) {
            for room in &mut rooms {
                room.event_key = keys.get(&room.channel_id).cloned();
            }
        }
        let voice = project(observed_at_now(), rooms)
            .inspect_err(|_| tracing::warn!(msg = "live_feed_too_large", "voice state too large"))
            .ok()?;
        let counts = counts(
            roster.as_deref(),
            current(lookups.online.as_ref()).copied(),
            current(lookups.raid_windows.as_ref()).map(Vec::as_slice),
            &rank_ladder(self.guild, self.home_rank_role_ids.as_deref(), &roles)
                .unwrap_or_default(),
        );
        let events = current(lookups.scheduled_events.as_ref());
        encode(self.guild, voice, private, counts, events)
    }
}

fn encode(
    guild: Snowflake,
    mut voice: Value,
    private: HashMap<String, Vec<String>>,
    counts: Value,
    scheduled_events: Option<&Vec<Value>>,
) -> Option<Vec<u8>> {
    for room in voice["rooms"].as_array_mut()? {
        if let Some(viewers) = room["channel_id"].as_str().and_then(|id| private.get(id)) {
            room["viewer_ids"] = json!(viewers);
        }
    }
    serde_json::to_vec(&json!({
        "v": 2,
        "guild_id": guild.to_string(),
        "seq": two_bot_core::funnel::now_millis_for_test(),
        "voice": voice,
        "counts": counts,
        "scheduled_events": scheduled_events,
    }))
    .ok()
}

/// The parts of Discord's own object that the site shows.
fn shown_event(event: &Value) -> Value {
    json!({
        "id": event["id"],
        "name": event["name"],
        "description": event["description"],
        "status": event["status"],
        "scheduled_start_time": event["scheduled_start_time"],
        "scheduled_end_time": event["scheduled_end_time"],
        "entity_metadata": { "location": event["entity_metadata"]["location"] },
    })
}

fn roles(cache: &DefaultInMemoryCache, guild: Snowflake) -> Option<Vec<Role>> {
    cache
        .guild_roles(Id::<GuildMarker>::new(guild))?
        .iter()
        .map(|role| Some(cache.role(*role)?.resource().clone()))
        .collect()
}

/// The rooms that are not open to every member, each with the members who can
/// see them. The site shows these to nobody else, so an unread permission hides
/// the room.
fn private_rooms(
    cache: &DefaultInMemoryCache,
    guild: Snowflake,
    rooms: &[RoomDraft],
    roles: &[Role],
) -> Option<HashMap<String, Vec<String>>> {
    let guild_id = Id::<GuildMarker>::new(guild);
    let owner = cache.guild(guild_id)?.owner_id();
    let members = cache.guild_members(guild_id)?;
    let mut private = HashMap::new();
    for room in rooms {
        let channel = cache.channel(Id::new(room.channel_id))?;
        let overwrites = channel.permission_overwrites.as_deref().unwrap_or_default();
        let sees =
            |user, held: &[_]| resolve_channel_access(guild, user, held, roles, overwrites).view;
        let closed_to_some = overwrites
            .iter()
            .any(|overwrite| overwrite.deny.contains(Permissions::VIEW_CHANNEL));
        // No member has the server's own ID, so this asks for @everyone alone.
        if channel.permission_overwrites.is_some() && sees(guild, &[]) && !closed_to_some {
            continue;
        }
        let mut viewers: Vec<_> = members
            .iter()
            .filter(|user| {
                **user == owner
                    || cache
                        .member(guild_id, **user)
                        .is_some_and(|member| sees(user.get(), member.roles()))
            })
            .map(ToString::to_string)
            .collect();
        viewers.sort_unstable();
        private.insert(room.channel_id.to_string(), viewers);
    }
    Some(private)
}

/// Everyone in the server, or `None` until Discord has listed them all. The
/// first server frame only has the bot and the members in voice.
fn complete_roster(cache: &DefaultInMemoryCache, guild: Snowflake) -> Option<Vec<RosterMember>> {
    let guild_id = Id::<GuildMarker>::new(guild);
    let expected = cache.guild(guild_id)?.member_count()?;
    let members = cache.guild_members(guild_id)?;
    if u64::try_from(members.len()).ok()? < expected {
        return None;
    }
    members
        .iter()
        .map(|user| {
            Some(RosterMember {
                user_id: user.to_string(),
                is_bot: cache.user(*user)?.bot,
                roles: cache
                    .member(guild_id, *user)?
                    .roles()
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            })
        })
        .collect()
}

/// The rank roles, or `None` unless each one is a current role of the server.
/// The rank job refuses the same servers, so the site never gets a count here
/// that the job would not publish.
fn rank_ladder(
    guild: Snowflake,
    home_rank_role_ids: Option<&str>,
    roles: &[Role],
) -> Option<Vec<RankRole>> {
    match home_rank_role_ids {
        Some(ids) if guild.to_string() == LIVE_GUILD_ID => {
            website_jobs::configured_home_rank_roles(ids).filter(|ladder| {
                ladder.iter().all(|rung| {
                    roles
                        .iter()
                        .any(|role| role.id.to_string() == rung.role_id && !role.managed)
                })
            })
        }
        _ => {
            let named: Vec<_> = roles
                .iter()
                .map(|role| (role.id.to_string(), role.name.clone()))
                .collect();
            match_rank_roles(&named)
        }
    }
}

/// Counts with the same rules as the published counters. A number that cannot
/// be known right now is `null`, never a guess. Without the raid history, nobody
/// can say which accounts the member and rank counts must leave out.
fn counts(
    roster: Option<&[RosterMember]>,
    online: Option<i64>,
    raid_windows: Option<&[RaidWindow]>,
    ladder: &[RankRole],
) -> Value {
    let Some(roster) = roster else {
        return json!({ "members": null, "online": null, "ranks": null });
    };
    // Discord counts online bots too, and offers no count without them.
    let bots = roster.iter().filter(|member| member.is_bot).count();
    let online = online.map(|online| (online - i64::try_from(bots).unwrap_or(i64::MAX)).max(0));
    let ranks = raid_windows.and_then(|windows| build_community_snapshot(roster, ladder, windows));
    let ranks = ranks.map(|snapshot| {
        snapshot
            .rank_rows
            .iter()
            .map(|row| (row.key.key().to_owned(), json!(row.member_count)))
            .collect::<serde_json::Map<_, _>>()
    });
    json!({
        "members": raid_windows
            .and_then(|windows| build_counter_reading(roster, windows))
            .map(|reading| reading.human_member_count),
        "online": online,
        "ranks": ranks,
    })
}

/// Post after each change, and start a post at least every [`HEARTBEAT`]. Every
/// attempt reads the state again, so a retry never sends an old picture.
async fn drive<Post: Future<Output = Delivery>>(
    mut cache: watch::Receiver<u64>,
    mut lookups: watch::Receiver<Lookups>,
    observe: impl Fn() -> Option<Vec<u8>>,
    post: impl Fn(Vec<u8>) -> Post,
) {
    let mut failures = 0u32;
    loop {
        // This attempt carries every change so far. Only later ones need another.
        cache.mark_unchanged();
        lookups.mark_unchanged();
        let Some(body) = observe() else {
            // Reconnecting, or the cache is mid-write.
            sleep(SETTLE).await;
            continue;
        };
        let next = Instant::now() + HEARTBEAT;
        match timeout(POST_TIMEOUT, post(body)).await {
            Ok(Delivery::Accepted) => {
                if failures > 0 {
                    tracing::info!(msg = "live_feed_restored", failures, "live feed restored");
                }
                failures = 0;
                tokio::select! {
                    _ = cache.changed() => sleep(SETTLE).await,
                    _ = lookups.changed() => sleep(SETTLE).await,
                    () = sleep_until(next) => {}
                }
            }
            outcome => {
                if failures == 0 {
                    let reason = match outcome {
                        Ok(Delivery::Rejected) => "rejected",
                        Ok(_) => "unavailable",
                        Err(_) => "timeout",
                    };
                    tracing::warn!(msg = "live_feed_down", reason, "live feed post failed");
                }
                sleep((FIRST_RETRY * 2u32.saturating_pow(failures.min(8))).min(LAST_RETRY)).await;
                failures = failures.saturating_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests;

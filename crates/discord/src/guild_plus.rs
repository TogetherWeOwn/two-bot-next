//! Read-only Discord entitlements for the configured guild.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use twilight_model::{
    application::monetization::{Entitlement, EntitlementType},
    gateway::event::Event,
    id::{
        marker::{ApplicationMarker, EntitlementMarker, GuildMarker, SkuMarker},
        Id,
    },
    util::Timestamp,
};

use crate::ActionExecutor;

const REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
const MAX_AGE: Duration = Duration::from_secs(15 * 60);
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 10;

type Windows = HashMap<Id<EntitlementMarker>, Window>;

struct Window {
    starts_at: i64,
    ends_at: i64,
    verified: Instant,
}

impl Window {
    fn is_current(&self, now: i64) -> bool {
        self.verified.elapsed() < MAX_AGE && now < self.ends_at
    }

    fn is_active(&self, now: i64) -> bool {
        self.is_current(now) && self.starts_at <= now
    }
}

fn now_micros() -> i64 {
    // The full calendar range supported by time fits in i64 microseconds.
    let nanos = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    nanos.div_euclid(1_000) as i64
}

#[derive(Default)]
struct Cache {
    revision: u64,
    windows: Windows,
}

/// One cache per configured guild. It retains only entitlement IDs and access windows.
pub struct GuildPlus {
    application: Id<ApplicationMarker>,
    guild: Id<GuildMarker>,
    sku: Id<SkuMarker>,
    cache: Mutex<Cache>,
    reconnect: Notify,
}

impl GuildPlus {
    /// Only the exact enable value and valid guild, app and SKU snowflakes arm the cache.
    pub fn from_config(
        flag: Option<&str>,
        sku: Option<&str>,
        application: Option<u64>,
        guild: u64,
    ) -> Option<Self> {
        if flag != Some("1") {
            return None;
        }
        Some(Self {
            application: Id::new_checked(application?)?,
            guild: Id::new_checked(guild)?,
            sku: sku?.parse().ok()?,
            cache: Mutex::default(),
            reconnect: Notify::new(),
        })
    }

    /// Check locally, including the start, end and freshness of each grant.
    pub fn is_guild_plus(&self, guild: Id<GuildMarker>) -> bool {
        self.is_guild_plus_at(guild, now_micros())
    }

    fn is_guild_plus_at(&self, guild: Id<GuildMarker>, now: i64) -> bool {
        guild == self.guild
            && self
                .cache
                .lock()
                .is_ok_and(|cache| cache.windows.values().any(|window| window.is_active(now)))
    }

    pub(crate) fn observe(&self, event: &Event) {
        match event {
            Event::EntitlementCreate(event) => self.observe_entitlement(&event.0, false),
            Event::EntitlementUpdate(event) => self.observe_entitlement(&event.0, false),
            Event::EntitlementDelete(event) => self.observe_entitlement(&event.0, true),
            Event::Ready(_) | Event::Resumed => self.reconnect.notify_one(),
            // Stub for reusable event templates. This only records eligibility.
            Event::GuildScheduledEventCreate(event) if self.is_guild_plus(event.guild_id) => {
                tracing::debug!("Guild Plus event template reuse eligible");
            }
            _ => {}
        }
    }

    fn matches(&self, entitlement: &Entitlement) -> bool {
        entitlement.application_id == self.application
            && entitlement.sku_id == self.sku
            && entitlement.guild_id == Some(self.guild)
    }

    fn window(entitlement: &Entitlement, now: i64) -> Option<Window> {
        let ends_at = entitlement.ends_at.map_or(i64::MAX, Timestamp::as_micros);
        if entitlement.deleted
            || entitlement.kind != EntitlementType::ApplicationSubscription
            || ends_at <= now
        {
            return None;
        }
        Some(Window {
            starts_at: entitlement.starts_at.map_or(i64::MIN, Timestamp::as_micros),
            ends_at,
            verified: Instant::now(),
        })
    }

    fn observe_entitlement(&self, entitlement: &Entitlement, deleted: bool) {
        if !self.matches(entitlement) {
            return;
        }
        let Ok(mut cache) = self.cache.lock() else {
            return;
        };
        cache.revision += 1;
        let now = now_micros();
        cache.windows.retain(|_, window| window.is_current(now));
        cache.windows.remove(&entitlement.id);
        if !deleted && cache.windows.len() < PAGE_SIZE * MAX_PAGES {
            if let Some(window) = Self::window(entitlement, now) {
                cache.windows.insert(entitlement.id, window);
            }
        }
    }

    /// Reconcile at boot, after reconnects and periodically to recover missed revocations.
    /// The caller supervises cancellation alongside the other bot workers.
    pub async fn reconcile(&self, executor: &ActionExecutor) {
        let mut tick = tokio::time::interval(REFRESH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = self.reconnect.notified() => {}
            }
            if self.refresh(executor).await.is_none() {
                tracing::warn!("Discord Guild Plus entitlement list unavailable");
            }
        }
    }

    async fn refresh(&self, executor: &ActionExecutor) -> Option<()> {
        let revision = self.cache.lock().ok()?.revision;
        let windows = self.list_windows(executor).await?;
        self.publish(revision, windows);
        Some(())
    }

    fn publish(&self, revision: u64, windows: Windows) {
        // A gateway update received during paging wins over the REST snapshot.
        let Ok(mut cache) = self.cache.lock() else {
            return;
        };
        if cache.revision == revision {
            cache.windows = windows;
        }
    }

    async fn list_windows(&self, executor: &ActionExecutor) -> Option<Windows> {
        let skus = [self.sku];
        let mut windows = Windows::new();
        let mut after = None;
        for _ in 0..MAX_PAGES {
            let mut list = executor
                .request_factory()
                .entitlements(self.application)
                .guild_id(self.guild)
                .sku_ids(&skus)
                .exclude_ended(true);
            if let Some(cursor) = after {
                list = list.after(cursor);
            }
            let request = ActionExecutor::request_of(list).ok()?;
            let mut response = executor.call_once_raw_paced(request, &[200]).await.ok()?;
            let page: Vec<Entitlement> = serde_json::from_slice(&response.body).ok()?;
            if page.len() > PAGE_SIZE || page.iter().any(|item| Some(item.id) <= after) {
                return None;
            }
            response.complete().await;
            let now = now_micros();
            windows.extend(
                page.iter()
                    .filter(|item| self.matches(item))
                    .filter_map(|item| Self::window(item, now).map(|window| (item.id, window))),
            );
            if page.len() < PAGE_SIZE {
                return Some(windows);
            }
            after = page.iter().map(|item| item.id).max();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::OriginalUri, routing::get, Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    #[cfg(feature = "db")]
    use twilight_gateway::EventTypeFlags;
    use twilight_model::gateway::payload::incoming::{EntitlementCreate, EntitlementDelete};

    const GUILD: Id<GuildMarker> = Id::new(30);

    fn guild_plus() -> GuildPlus {
        GuildPlus::from_config(Some("1"), Some("20"), Some(10), GUILD.get()).unwrap()
    }

    fn entitlement(id: u64) -> Entitlement {
        serde_json::from_value(json!({
            "id": id.to_string(), "application_id": "10", "sku_id": "20",
            "guild_id": "30", "user_id": "40", "type": 8, "deleted": false
        }))
        .unwrap()
    }

    #[test]
    #[cfg(feature = "db")]
    fn entitlement_lifecycle_through_ordered_pipeline() {
        let cache = Arc::new(guild_plus());
        let pipeline = crate::OrderedLevelingPipeline::new(two_bot_core::MemStore::new(), None);
        pipeline.set_guild_plus(cache.clone());
        let mut grant = entitlement(1);
        assert!(!cache.is_guild_plus(GUILD));
        let dispatch = |kind, grant: &Entitlement| {
            let frame = json!({"op": 0, "s": 1, "t": kind, "d": grant});
            let parsed = twilight_gateway::parse(frame.to_string(), EventTypeFlags::all())
                .unwrap()
                .unwrap();
            pipeline
                .collect_at(
                    &Event::from(parsed),
                    &two_bot_core::now_iso(),
                    Default::default(),
                )
                .unwrap();
        };
        dispatch("ENTITLEMENT_CREATE", &grant);
        assert!(cache.is_guild_plus(GUILD));
        // Discord grants current subscriptions without an end or renewal update.
        assert!(cache.is_guild_plus_at(GUILD, now_micros() + 32 * 86_400_000_000));
        assert!(!cache.is_guild_plus(Id::new(31)));
        dispatch("ENTITLEMENT_DELETE", &grant);
        assert!(!cache.is_guild_plus(GUILD));

        grant.ends_at = Some(Timestamp::from_micros(now_micros() + 60_000_000).unwrap());
        let end = grant.ends_at.unwrap().as_micros();
        dispatch("ENTITLEMENT_CREATE", &grant);
        assert!(cache.is_guild_plus_at(GUILD, end - 1));
        assert!(!cache.is_guild_plus_at(GUILD, end));
        grant.ends_at = Some(Timestamp::from_micros(now_micros() - 1).unwrap());
        dispatch("ENTITLEMENT_UPDATE", &grant);
        assert!(!cache.is_guild_plus(GUILD));
    }

    #[test]
    fn flag_off_and_mismatched_entitlements_never_grant() {
        for flag in [None, Some("0"), Some("true"), Some("")] {
            assert!(GuildPlus::from_config(flag, Some("20"), Some(10), 30).is_none());
        }
        for sku in [None, Some("0"), Some("wrong")] {
            assert!(GuildPlus::from_config(Some("1"), sku, Some(10), 30).is_none());
        }
        let cache = guild_plus();
        for (guild, sku, app, deleted) in [
            (None, 20, 10, false),
            (Some(31), 20, 10, false),
            (Some(30), 21, 10, false),
            (Some(30), 20, 11, false),
            (Some(30), 20, 10, true),
        ] {
            let wrong = Entitlement {
                guild_id: guild.map(Id::new),
                sku_id: Id::new(sku),
                application_id: Id::new(app),
                deleted,
                ..entitlement(1)
            };
            cache.observe(&Event::EntitlementCreate(EntitlementCreate(wrong)));
            assert!(!cache.is_guild_plus(GUILD));
        }
    }

    #[tokio::test]
    async fn rest_pages_seed_reconcile_and_preserve_newer_gateway_events() {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let empty = Arc::new(AtomicBool::new(false));
        let list_empty = empty.clone();
        let route = get(move |OriginalUri(uri): OriginalUri| async move {
            let query = uri.query().unwrap();
            assert!(query.contains("guild_id=30"));
            assert!(query.contains("sku_ids=20"));
            assert!(query.contains("exclude_ended=true"));
            Json(if list_empty.load(Ordering::Relaxed) {
                Vec::new()
            } else if query.contains("after=100") {
                vec![entitlement(101)]
            } else {
                (1..=100)
                    .map(|id| Entitlement {
                        guild_id: None,
                        ..entitlement(id)
                    })
                    .collect()
            })
        });
        let app = Router::new().route("/api/v10/applications/10/entitlements", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let mut mock = tokio::task::JoinSet::new();
        mock.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let executor = ActionExecutor::with_proxy("fixture-token".into(), Some(proxy)).unwrap();
        let cache = guild_plus();
        cache.refresh(&executor).await.unwrap();
        assert!(cache.is_guild_plus(GUILD));
        let revision = cache.cache.lock().unwrap().revision;
        let windows = cache.list_windows(&executor).await.unwrap();
        cache.observe(&Event::EntitlementDelete(EntitlementDelete(entitlement(
            101,
        ))));
        cache.publish(revision, windows);
        assert!(!cache.is_guild_plus(GUILD));
        cache.refresh(&executor).await.unwrap();
        assert!(cache.is_guild_plus(GUILD));
        empty.store(true, Ordering::Relaxed);
        cache.refresh(&executor).await.unwrap();
        assert!(!cache.is_guild_plus(GUILD));
    }
}

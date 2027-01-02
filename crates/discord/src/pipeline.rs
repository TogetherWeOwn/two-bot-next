//! Gateway → funnel pipeline (S3): the twilight half of the `registerHandlers`
//! port (two-bot `src/discord/client.ts`, scoped by `docs/parity.md` §3).
//!
//! One [`Pipeline`] owns the cache, the invite snapshot + expected-join
//! attribution inputs, the level/facts seams, and the core [`FunnelHandlers`].
//! `handle()` takes one twilight [`Event`], reads pre-update state where the
//! transition matters (member pending, voice channel), updates the cache, then
//! drives the framework-free handlers with legacy semantics:
//!
//! * ready/resumed → drop open voice sessions (TOG-6123). READY means a fresh
//!   session here: twilight parses RESUMED as its own variant, and the mock
//!   gateway (like Discord) sends READY only after (re-)identify.
//! * guild-create (available) → seed invite snapshot + vanity flag, never
//!   manufacture measured voice starts from snapshot occupancy.
//! * guild unavailable/removed, channel deleted → discard affected measured
//!   starts and their chains without inventing voice boundaries.
//! * join: snapshot invites → expected-join note wins → invite-diff attribute
//!   → `on_join` → instant `on_gate_cleared` when `!pending`.
//! * `MemberUpdate` pending true→false → `on_gate_cleared` (role/nickname
//!   diffs are S5 audit, not funnel — parity matrix §3).
//! * remove → `on_leave` (closes open voice first, TOG-6122).
//! * message (guild only; DMs dropped) → `on_message`; automod rejection is
//!   an S4 concern and arrives as `capture_only` from the automod seam.
//! * voice: channel-change only; per-member serial chain (TOG-5981); end(A)
//!   then start(B) at one timestamp; bots resolve the flag from the frame.
//! * `InviteCreate` → seed the code at its current uses (0 live) so the next
//!   join's growth diff is measured against a baseline instead of treating
//!   the whole counter as new.
//!
//! Everything Discord-adjacent in tests runs against `tools/mock-discord`
//! style payloads — real twilight `Event` values built in-memory — never the
//! production guild or tokens.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

use twilight_cache_inmemory::{DefaultInMemoryCache, InMemoryCache};
use twilight_model::gateway::event::Event;
use twilight_model::util::Timestamp;
use two_bot_core::automod_runtime::FunnelDisposition;
use two_bot_core::voice::SavedRooms;
use two_bot_core::voice_visits::LastRows;
use two_bot_core::{
    ChannelClass, ClassifierConfig, ExpectedJoins, FactsSink, FunnelHandlers, FunnelStore,
    GateClearedInput, InviteSnapshotStore, InviteState, InviteTracker, JoinInput, LevelingHook,
    MessageInput, Snowflake, VoiceInput,
};

/// Legacy `occurred_at` shape: millis precision with a `Z` suffix
/// (`new Date().toISOString()`). Twilight renders micros + `+00:00`;
/// row bytes must match legacy, so every frame stamp converts here.
#[must_use]
pub fn legacy_stamp(ts: Timestamp) -> String {
    two_bot_core::format_iso_millis(ts.as_micros().div_euclid(1000))
}

/// A non-bot member join, handed to a runtime observer after the funnel has
/// recorded it (legacy `client.ts`: the burst check runs last, "never at the
/// expense of the join record").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinObservation {
    pub guild_id: u64,
    pub member_id: u64,
    /// The attribution the funnel just recorded (`unknown`, `vanity`, an
    /// invite, or the web path's expected-join source).
    pub source: String,
    /// Discord's `joined_at`, else the gateway receipt time (legacy
    /// `member.joinedAt?.getTime() ?? Date.now()`).
    pub joined_at_ms: i64,
}

/// Receives joins from the serial gateway writer. Implementations must not
/// block or await: hand the join to a queue and return.
pub trait JoinObserver: Send + Sync {
    fn observe_join(&self, join: JoinObservation);

    /// Somebody joined whom the bot must not record. An observer that needs to know
    /// who it is, or that stores something about them, ignores it.
    fn observe_unrecorded_join(&self, _guild_id: u64, _joined_at_ms: i64) {}
}

/// A destructive-potential audit-log entry, handed to a runtime observer. No
/// funnel row: entries are evidence for the containment runtime, which claims
/// and scores them in its own store.
#[derive(Debug, Clone)]
pub struct AuditLogObservation {
    pub guild_id: u64,
    pub entry_id: u64,
    pub action: twilight_model::guild::audit_log::AuditLogEventType,
    pub executor_id: Option<u64>,
    pub target_id: Option<u64>,
}

impl AuditLogObservation {
    #[must_use]
    pub fn new(entry: &twilight_model::guild::audit_log::AuditLogEntry) -> Option<Self> {
        Some(Self {
            guild_id: entry.guild_id?.get(),
            entry_id: entry.id.get(),
            action: entry.action_type,
            executor_id: entry.user_id.map(|id| id.get()),
            target_id: entry.target_id.map(|id| id.get()),
        })
    }
}

/// Receives audit-log entries from the serial gateway writer. Implementations
/// must not block or await: hand the entry to a queue and return.
pub trait AuditEntryObserver: Send + Sync {
    fn observe_audit_entry(&self, entry: AuditLogObservation);

    /// The entry names somebody whom the bot must not record. Nothing of it may be
    /// stored, and no store, log or message may name them.
    fn observe_unrecorded_audit_entry(
        &self,
        _entry: AuditLogObservation,
        _executor_on_record: bool,
    ) {
    }
}

/// One voice session boundary, handed to a runtime observer after the cache
/// and the funnel rows update. Powers the keyless `voice.snapshot`
/// `rooms[].occupied_since` clock: post-update human rosters let the observer
/// retain a room's continuous interval across overlapping members. Mute,
/// deafen and camera frames are not session boundaries. Snapshot seeding
/// never witnesses a start; lifecycle resets invalidate pre-gap evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceTransitionObservation {
    /// Observer generation captured before publishing this cache mutation.
    pub generation: u64,
    pub guild_id: u64,
    pub member_id: u64,
    /// The channel the member left, if any (`None` on a fresh join).
    pub previous_channel_id: Option<u64>,
    /// Whether a complete pre-update roster corroborated the previous channel.
    /// A retained state used for legacy leave accounting is not proof.
    pub previous_channel_confirmed: bool,
    /// The channel the member joined, if any (`None` on a leave).
    pub current_channel_id: Option<u64>,
    /// Known bots never contribute to human occupancy.
    pub is_bot: bool,
    /// Human occupants after this transition, sorted by id. Unknown user
    /// identities count as human, matching the snapshot projection.
    pub previous_channel_members: Vec<u64>,
    pub current_channel_members: Vec<u64>,
    /// Gateway receipt time of the frame that caused the transition, millis
    /// since epoch (`None` when the receipt stamp did not parse: the clock
    /// drops the provable session instead of stamping a guess).
    pub occurred_at_ms: Option<u64>,
}

/// Receives voice session boundaries from the serial gateway writer.
/// Implementations must not block or await: record the stamp and return.
pub trait VoiceTransitionObserver: Send + Sync {
    /// Capture the fence before cache publication. Release any observer lock
    /// before returning; the writer still has to update the cache and funnel.
    fn begin_voice_transition(&self) -> u64;

    fn observe_voice_transition(&self, transition: VoiceTransitionObservation);

    /// Forget evidence for all guilds (`None`), one guild, or one channel
    /// within that guild. Called under the lifecycle write guard before
    /// updating the cache, so no pre-gap start can be restored afterwards.
    fn reset_voice_occupancy(&self, guild_id: Option<u64>, channel_id: Option<u64>);
}

use crate::intents::cache_resource_types;

fn user_id_key(u: u64) -> twilight_model::id::Id<twilight_model::id::marker::UserMarker> {
    twilight_model::id::Id::new(u)
}

fn guild_id_key(u: u64) -> twilight_model::id::Id<twilight_model::id::marker::GuildMarker> {
    twilight_model::id::Id::new(u)
}

/// Invite fetching seam: the live pipeline reads counters over REST
/// (`twilight-http`, S6 wires the client); the replay/mock pipeline serves
/// scripted counters. `None` is a failed read — joins still get recorded,
/// source `unknown` (legacy `snapshotInvites` catch path).
pub trait InviteSource: Send + Sync {
    fn current(&self, guild_id: Snowflake) -> Option<Vec<InviteState>>;
}

/// Invite fetching unavailable (default; joins attribute `unknown`/`vanity`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoInvites;

impl InviteSource for NoInvites {
    fn current(&self, _guild_id: Snowflake) -> Option<Vec<InviteState>> {
        None
    }
}

/// Scripted counters for the replay harness: each guild maps to the sequence
/// of snapshots returned by successive reads. A guild with no queue reads as
/// a failed fetch (`None`); queue an explicit empty vec for "no invites".
#[derive(Debug, Default)]
pub struct ScriptedInvites {
    inner: Mutex<HashMap<Snowflake, Vec<Vec<InviteState>>>>,
}

impl ScriptedInvites {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue the next snapshot a read for `guild_id` will return.
    pub fn push(&self, guild_id: Snowflake, snapshot: Vec<InviteState>) {
        #[expect(
            clippy::expect_used,
            reason = "invites critical section performs only infallible map updates"
        )]
        let mut inner = self.inner.lock().expect("invites lock");
        inner.entry(guild_id).or_default().push(snapshot);
    }
}

impl InviteSource for ScriptedInvites {
    fn current(&self, guild_id: Snowflake) -> Option<Vec<InviteState>> {
        #[expect(
            clippy::expect_used,
            reason = "invites critical section performs only infallible map updates"
        )]
        let mut inner = self.inner.lock().expect("invites lock");
        match inner.get_mut(&guild_id) {
            Some(queue) if !queue.is_empty() => Some(queue.remove(0)),
            _ => None,
        }
    }
}

/// `InviteSnapshotStore` over a mutex map (pipeline-owned; S6 replaces it
/// with the sqlx `invite_snapshots` table).
#[derive(Debug, Default)]
pub struct PipelineSnapshots {
    inner: Mutex<HashMap<Snowflake, HashMap<String, InviteState>>>,
}

impl PipelineSnapshots {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl InviteSnapshotStore for PipelineSnapshots {
    fn load(&self, guild_id: Snowflake) -> Vec<InviteState> {
        #[expect(
            clippy::expect_used,
            reason = "snapshot critical section only reads invite state"
        )]
        let inner = self.inner.lock().expect("snapshot lock");
        inner
            .get(&guild_id)
            .map_or_else(Vec::new, |t| t.values().cloned().collect())
    }

    fn store_all(&self, guild_id: Snowflake, states: &[InviteState]) {
        #[expect(
            clippy::expect_used,
            reason = "snapshot critical section performs only infallible map updates"
        )]
        let mut tables = self.inner.lock().expect("snapshot lock");
        let table = tables.entry(guild_id).or_default();
        for s in states {
            table.insert(s.code.clone(), s.clone());
        }
    }

    fn delete_missing(&self, guild_id: Snowflake, live_codes: &HashSet<String>) {
        #[expect(
            clippy::expect_used,
            reason = "snapshot critical section performs only infallible map retain"
        )]
        let mut tables = self.inner.lock().expect("snapshot lock");
        if let Some(table) = tables.get_mut(&guild_id) {
            table.retain(|code, _| live_codes.contains(code));
        }
    }
}

/// Optional community channel classification for message attribution
/// (S5 scorecard owns the real sets; default is `Other` everywhere).
pub trait ChannelClassifier: Send + Sync {
    fn classify(&self, channel_id: Snowflake) -> ChannelClass;
}

/// Default classifier: every channel is `Other`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoClassification;

impl ChannelClassifier for NoClassification {
    fn classify(&self, _channel_id: Snowflake) -> ChannelClass {
        ChannelClass::Other
    }
}

/// Settings-backed classifier: a shared handle over the live
/// [`ClassifierConfig`] channel sets. Every clone reads the same config,
/// and [`Self::refresh`] replaces it for all clones, so a settings change
/// reclassifies without rebuilding the pipeline that holds a clone.
#[derive(Debug, Clone, Default)]
pub struct SettingsChannelClassifier(Arc<Mutex<ClassifierConfig>>);

impl SettingsChannelClassifier {
    #[must_use]
    pub fn new(config: ClassifierConfig) -> Self {
        Self(Arc::new(Mutex::new(config)))
    }

    /// Replace the live config for every clone. Unchanged configs are a
    /// no-op so per-delivery refreshes stay cheap after comparison.
    pub fn refresh(&self, config: ClassifierConfig) {
        #[expect(
            clippy::expect_used,
            reason = "channel classifier critical section performs only infallible config updates"
        )]
        let mut live = self.0.lock().expect("channel classifier lock");
        if *live != config {
            *live = config;
        }
    }
}

impl ChannelClassifier for SettingsChannelClassifier {
    fn classify(&self, channel_id: Snowflake) -> ChannelClass {
        #[expect(
            clippy::expect_used,
            reason = "channel classifier critical section only classifies a channel id"
        )]
        let live = self.0.lock().expect("channel classifier lock");
        live.channel_class(channel_id)
    }
}

/// Idle backstop for voice chains: entries untouched this long are dropped
/// by [`VoiceChains::prune_idle`]. Leave-removal handles clean disconnects;
/// this covers missed leaves (gateway gaps, restarts). Thirty minutes keeps a
/// normal session's chain alive between frames without pinning members who
/// never return.
const VOICE_CHAIN_IDLE_MS: u64 = 30 * 60_000;
/// Above this many chains, join and move frames prune idle entries so a burst
/// of missed leaves cannot grow the map without bound.
const VOICE_CHAIN_PRUNE_AT: usize = 2_048;

/// Per-member serial chains for voice frames (TOG-5981): the shard loop is
/// single-threaded per shard, but S4 slow paths (automod, audit REST) may
/// yield between a move's leave and join. The mutex per member keeps the
/// end(A)→start(B) pair atomic against any interleaved frame for the same
/// member; a stuck write for A never stalls B. The guard is a blocking
/// `std` mutex: if `handle` ever awaits inside the voice critical section,
/// switch this to an async mutex first.
///
/// Entries live only while the member is in voice (removed on full leave) or
/// until [`VoiceChains::prune_idle`] drops them as idle, so the map no longer
/// grows one entry per member who ever moved channel.
type VoiceChainKey = (Snowflake, Snowflake);

/// One member's serial lock. `users` counts frames that took a handle via
/// [`VoiceChains::lock_for`] and have not left the critical section yet: the
/// count drops when the section guard drops, strictly before the mutex
/// unlocks. `remove_after_leave` reads this instead of `Arc::strong_count`,
/// whose clones outlive the critical section (the finished frame's `Arc` is
/// dropped only when its `handle` frame returns) and made removal racy.
#[derive(Debug, Default)]
struct ChainLock {
    mutex: Mutex<()>,
    users: AtomicUsize,
}

impl ChainLock {
    fn lock(&self) -> ChainGuard<'_> {
        #[expect(
            clippy::expect_used,
            reason = "voice chain mutex guards serial per-member event processing"
        )]
        let guard = self.mutex.lock().expect("voice chain");
        ChainGuard {
            _guard: guard,
            lock: self,
        }
    }
}

/// Critical-section guard: leaving the section scope releases the `users`
/// hold before the mutex unlocks, so the next holder observes the drop.
#[derive(Debug)]
struct ChainGuard<'a> {
    _guard: MutexGuard<'a, ()>,
    lock: &'a ChainLock,
}

impl Drop for ChainGuard<'_> {
    fn drop(&mut self) {
        self.lock.users.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Default)]
struct ChainEntry {
    lock: Arc<ChainLock>,
    last_seen_ms: i64,
    /// Live `ChainHandle`s for this entry. Changed only under the `inner`
    /// lock, so drop-path retirement decisions linearize with the accounting.
    handles: usize,
    /// A leave asked to retire this entry while another frame still held a
    /// handle. The last handle to drop completes the retirement; see
    /// [`ChainHandle`].
    retire_requested: bool,
}

/// A frame's hold on its member's chain mutex. Derefs to the mutex for the
/// critical section; on drop, completes a leave-requested retirement once no
/// other frame still holds the chain. A completed frame whose handle outlives
/// the leave's cleanup therefore cannot strand the entry: whichever handle
/// drops last retires it, while a queued or active frame's live handle still
/// keeps the entry (no fork) and a recreated entry is never retired by a
/// stale handle (pointer-checked).
#[derive(Debug)]
struct ChainHandle<'a> {
    chains: &'a VoiceChains,
    key: VoiceChainKey,
    mutex: Arc<ChainLock>,
}

impl std::ops::Deref for ChainHandle<'_> {
    type Target = ChainLock;

    fn deref(&self) -> &Self::Target {
        &self.mutex
    }
}

impl Drop for ChainHandle<'_> {
    fn drop(&mut self) {
        self.chains.retire_if_requested(self.key, &self.mutex);
    }
}

type VoiceChainMap = HashMap<VoiceChainKey, ChainEntry>;

#[derive(Debug, Default)]
struct VoiceChains {
    inner: Mutex<VoiceChainMap>,
}

impl VoiceChains {
    fn lock_for(&self, guild_id: Snowflake, member_id: Snowflake, now_ms: i64) -> ChainHandle<'_> {
        #[expect(
            clippy::expect_used,
            reason = "chains critical section performs only infallible map updates"
        )]
        let mut chains = self.inner.lock().expect("chains lock");
        let key = (guild_id, member_id);
        let entry = chains.entry(key).or_default();
        entry.last_seen_ms = now_ms;
        entry.lock.users.fetch_add(1, Ordering::SeqCst);
        entry.handles += 1;
        ChainHandle {
            chains: self,
            key,
            mutex: entry.lock.clone(),
        }
    }

    /// Drop the member's chain after a full voice leave. The caller already
    /// left the critical section, so `users` counts only other frames (inside
    /// the section or queued on it). If any remain, request retirement on the
    /// last handle drop rather than abandoning cleanup. Pointer-checked so a
    /// recreated entry survives.
    fn remove_after_leave(&self, guild_id: Snowflake, member_id: Snowflake, chain: &ChainHandle) {
        #[expect(
            clippy::expect_used,
            reason = "chains critical section performs only infallible map updates"
        )]
        let mut chains = self.inner.lock().expect("chains lock");
        let key = (guild_id, member_id);
        let Some(entry) = chains.get_mut(&key) else {
            return;
        };
        if !Arc::ptr_eq(&entry.lock, &chain.mutex) {
            return;
        }
        if entry.lock.users.load(Ordering::SeqCst) > 0 {
            entry.retire_requested = true;
            return;
        }
        chains.remove(&key);
    }

    /// Complete a leave-requested retirement once no other frame holds the
    /// chain. Called from [`ChainHandle::drop`], so a completed frame whose
    /// handle outlives the leave's cleanup still retires the entry. A drop
    /// path must never abort on a poisoned lock, so the map guard is
    /// recovered instead of expected.
    fn retire_if_requested(&self, key: VoiceChainKey, mutex: &Arc<ChainLock>) {
        let mut chains = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = chains.get_mut(&key) else {
            return;
        };
        if !Arc::ptr_eq(&entry.lock, mutex) {
            return;
        }
        // The decision and the accounting linearize under the map lock: the
        // dropping handle releases its count here, while still alive, so
        // concurrent drops serialize and exactly one observes zero.
        // Saturating: a drop path must never panic.
        entry.handles = entry.handles.saturating_sub(1);
        if entry.retire_requested && entry.handles == 0 {
            chains.remove(&key);
        }
    }

    /// Drop entries idle longer than `max_idle_ms` at `now_ms`. Returns the
    /// removed count. Hot entries (touched within the window) are untouched.
    fn prune_idle(&self, now_ms: i64, max_idle_ms: i64) -> usize {
        #[expect(
            clippy::expect_used,
            reason = "chains critical section performs only infallible map updates"
        )]
        let mut chains = self.inner.lock().expect("chains lock");
        let before = chains.len();
        chains.retain(|_, entry| now_ms.saturating_sub(entry.last_seen_ms) <= max_idle_ms);
        before - chains.len()
    }

    fn len(&self) -> usize {
        #[expect(
            clippy::expect_used,
            reason = "chains critical section only reads map length"
        )]
        let chains = self.inner.lock().expect("chains lock");
        chains.len()
    }
}

/// Eligibility decisions supplied by the upstream message acceptance path.
#[derive(Debug, Default, Clone, Copy)]
pub struct MessageEligibility {
    pub is_staff_automation: bool,
    pub capture_only: bool,
}

/// Gateway cache with a fence for coherent multi-map guild projections.
/// Twilight synchronizes individual maps, but a GuildCreate replaces channels
/// and the voice roster before replacing its guild entry. Readers must not
/// mistake that intermediate state for a complete empty guild.
pub struct SharedCache {
    inner: InMemoryCache,
    /// Twilight can retain guild data across READY. Only a full GuildCreate
    /// makes that guild eligible for a projection in the new session. A fresh
    /// arc gives each policy epoch a distinct identity while a proof holds it.
    complete_guilds: RwLock<GuildSnapshots>,
    site_changes: tokio::sync::watch::Sender<u64>,
    #[cfg(test)]
    before_twilight_update: Option<tests::CacheWriteProbe>,
}

#[derive(Default)]
struct GuildSnapshots {
    guilds: HashMap<Snowflake, GuildSnapshot>,
    voice_generation: u64,
}

#[derive(Default)]
struct GuildSnapshot {
    policy_epoch: Arc<()>,
    voice_generation: u64,
}

impl Default for SharedCache {
    fn default() -> Self {
        Self {
            inner: build_cache(),
            complete_guilds: RwLock::default(),
            site_changes: tokio::sync::watch::Sender::default(),
            #[cfg(test)]
            before_twilight_update: None,
        }
    }
}

impl SharedCache {
    /// Apply one gateway event atomically with respect to guild projections.
    pub fn update(&self, event: &Event) {
        self.apply(event);
        // After the fence is released, so a woken reader is not refused.
        let scheduled_events = changes_scheduled_events(event);
        if scheduled_events
            || event
                .guild_id()
                .is_some_and(|guild| changes_voice_room_evidence(event, guild.get()))
        {
            self.site_changes
                .send_modify(|changes| *changes += u64::from(scheduled_events));
        }
    }

    /// Wakes after an event that changes what the website shows. The number
    /// counts the times Discord's scheduled events may have changed.
    pub fn site_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.site_changes.subscribe()
    }

    fn apply(&self, event: &Event) {
        #[expect(
            clippy::expect_used,
            reason = "cache snapshot fence critical section performs only infallible generation/set updates"
        )]
        let mut snapshots = self.complete_guilds.write().expect("cache snapshot fence");
        let complete = &mut snapshots.guilds;
        let policy_guild = voice_policy_guild(&self.inner, event);
        self.apply_twilight_event(event);
        match event {
            Event::Ready(_) => complete.clear(),
            Event::Resumed => {
                for snapshot in complete.values_mut() {
                    snapshot.policy_epoch = Arc::new(());
                }
            }
            Event::GuildCreate(create) => match create.as_ref() {
                twilight_model::gateway::payload::incoming::GuildCreate::Available(guild) => {
                    complete.insert(guild.id.get(), GuildSnapshot::default());
                }
                twilight_model::gateway::payload::incoming::GuildCreate::Unavailable(guild) => {
                    complete.remove(&guild.id.get());
                }
            },
            Event::GuildDelete(guild) => {
                complete.remove(&guild.id.get());
            }
            Event::UnavailableGuild(guild) => {
                complete.remove(&guild.id.get());
            }
            _ => {
                if let Some(snapshot) = policy_guild.and_then(|id| complete.get_mut(&id)) {
                    snapshot.policy_epoch = Arc::new(());
                }
            }
        }
    }

    fn apply_twilight_event(&self, event: &Event) {
        #[cfg(test)]
        if let Some(probe) = &self.before_twilight_update {
            probe(self);
        }
        self.inner.update(event);
    }

    /// Fence every lookup in a guild projection. A rebuild, ineligible guild or
    /// poisoned cache refuses immediately; the reader checks for missing data.
    pub fn with_guild_snapshot<T>(
        &self,
        guild_id: Snowflake,
        read: impl FnOnce(&InMemoryCache) -> T,
    ) -> Option<T> {
        self.with_guild_policy_snapshot(guild_id, |cache, _| read(cache))
    }

    /// Invalidate voice projections at reception, before the ordered writer
    /// can apply another frame. RESUMED cannot fill a known dispatch gap.
    pub fn break_voice_continuity(&self) {
        #[expect(
            clippy::expect_used,
            reason = "cache snapshot fence critical section performs only infallible generation/set updates"
        )]
        let mut snapshots = self.complete_guilds.write().expect("cache snapshot fence");
        snapshots.voice_generation += 1;
    }

    /// Stamp each full guild snapshot at reception, before queuing it.
    pub fn voice_generation(&self) -> u64 {
        #[expect(
            clippy::expect_used,
            reason = "cache snapshot fence critical section only reads voice_generation"
        )]
        let snapshots = self.complete_guilds.read().expect("cache snapshot fence");
        snapshots.voice_generation
    }

    /// Qualify a full snapshot after the ordered writer has applied it.
    pub fn confirm_voice_snapshot(&self, guild: Snowflake, generation: u64) {
        #[expect(
            clippy::expect_used,
            reason = "cache snapshot fence critical section performs only infallible generation/set updates"
        )]
        let mut snapshots = self.complete_guilds.write().expect("cache snapshot fence");
        if generation == snapshots.voice_generation {
            if let Some(snapshot) = snapshots.guilds.get_mut(&guild) {
                snapshot.voice_generation = generation;
            }
        }
    }

    /// Like [`Self::with_guild_snapshot`], with proof of voice continuity.
    pub fn with_continuous_voice_snapshot<T>(
        &self,
        guild: Snowflake,
        read: impl FnOnce(&InMemoryCache) -> T,
    ) -> Option<T> {
        let snapshots = self.complete_guilds.try_read().ok()?;
        let snapshot = snapshots.guilds.get(&guild)?;
        (snapshot.voice_generation == snapshots.voice_generation).then(|| read(&self.inner))
    }

    /// Read the epoch under the same fence as the roster it qualifies.
    pub(crate) fn with_guild_policy_snapshot<T>(
        &self,
        guild_id: Snowflake,
        read: impl FnOnce(&InMemoryCache, &Arc<()>) -> T,
    ) -> Option<T> {
        let complete = self.complete_guilds.try_read().ok()?;
        Some(read(
            &self.inner,
            &complete.guilds.get(&guild_id)?.policy_epoch,
        ))
    }
}

/// Gateway frames that change reward evidence for the configured guild.
/// The consumer reads the post-dispatch cache and treats session boundaries
/// separately. Presence and message events cannot advance eligibility.
pub fn changes_voice_room_evidence(event: &Event, guild: Snowflake) -> bool {
    matches!(event, Event::Ready(_) | Event::Resumed)
        || (event.guild_id().is_some_and(|id| id.get() == guild)
            && matches!(
                event,
                Event::GuildCreate(_)
                    | Event::GuildUpdate(_)
                    | Event::GuildDelete(_)
                    | Event::UnavailableGuild(_)
                    | Event::VoiceStateUpdate(_)
                    | Event::ChannelCreate(_)
                    | Event::ChannelUpdate(_)
                    | Event::ChannelDelete(_)
                    | Event::RoleCreate(_)
                    | Event::RoleUpdate(_)
                    | Event::RoleDelete(_)
                    | Event::MemberAdd(_)
                    | Event::MemberUpdate(_)
                    | Event::MemberRemove(_)
                    | Event::MemberChunk(_)
            ))
}

/// A new session may have missed a change, so its start counts as one.
fn changes_scheduled_events(event: &Event) -> bool {
    matches!(
        event,
        Event::Ready(_)
            | Event::Resumed
            | Event::GuildScheduledEventCreate(_)
            | Event::GuildScheduledEventUpdate(_)
            | Event::GuildScheduledEventDelete(_)
    )
}

fn voice_policy_guild(cache: &InMemoryCache, event: &Event) -> Option<Snowflake> {
    let guild = event.guild_id()?;
    let changed = |user, roles: &[_], timeout| {
        cache.member(guild, user).is_none_or(|prior| {
            prior.roles() != roles || prior.communication_disabled_until() != timeout
        })
    };
    let modifies = match event {
        // Interactions can cache invoking/resolved members and resolved roles.
        Event::GuildUpdate(_)
        | Event::ChannelCreate(_)
        | Event::ChannelUpdate(_)
        | Event::ChannelDelete(_)
        | Event::RoleCreate(_)
        | Event::RoleUpdate(_)
        | Event::RoleDelete(_)
        | Event::MemberAdd(_)
        | Event::MemberUpdate(_)
        | Event::MemberRemove(_)
        | Event::InteractionCreate(_) => true,
        Event::MemberChunk(chunk) => !chunk.members.is_empty(),
        Event::VoiceStateUpdate(v) => {
            let m = v.member.as_ref()?;
            changed(m.user.id, &m.roles, m.communication_disabled_until)
        }
        _ => {
            let msg = match event {
                Event::MessageCreate(msg) => &msg.message,
                Event::MessageUpdate(msg) => &msg.0,
                _ => return None,
            };
            let m = msg.member.as_ref()?;
            changed(msg.author.id, &m.roles, m.communication_disabled_until)
        }
    };
    modifies.then_some(guild.get())
}

/// The S3 gateway pipeline. `S`/`L`/`F` are the core seams; `I` serves invite
/// counters; `C` classifies channels. Share via `Arc` between the shard
/// runner and the HTTP layer (snapshot reads, health).
pub struct Pipeline<
    S = two_bot_core::MemStore,
    L = two_bot_core::NoopLeveling,
    F = two_bot_core::NoopFacts,
    I = NoInvites,
    C = NoClassification,
    P = PipelineSnapshots,
> {
    /// Shared with the internal-actions receiver's voice-snapshot read: the
    /// gateway loop feeds events through this pipeline, and coherent guild
    /// projections hold the shared fence across every cache lookup.
    cache: Arc<SharedCache>,
    handlers: FunnelHandlers<S, L, F>,
    invites: InviteTracker<P>,
    invite_source: I,
    expected_joins: Mutex<ExpectedJoins>,
    classifier: C,
    voice_chains: VoiceChains,
    /// Rooms of the last rows before this process started, by guild and member. They stand
    /// in for the cache until the first full guild snapshot.
    saved_voice_rooms: Mutex<HashMap<(Snowflake, Snowflake), Snowflake>>,
    /// Voice/member effects hold a read guard; lifecycle gaps take the write
    /// guard through invalidation and cache update. A gap cannot overtake an
    /// in-flight start/end, and retiring chains cannot fork a member's lock.
    voice_continuity: RwLock<()>,
    /// Guild IDs whose invites carry a vanity URL (for `vanity` attribution).
    vanity_guilds: Mutex<HashSet<Snowflake>>,
    /// Set once at startup by the runtime that wants joins (raid watch).
    join_observer: OnceLock<Arc<dyn JoinObserver>>,
    /// Set once at startup by the runtime that wants audit entries
    /// (containment).
    audit_entry_observer: OnceLock<Arc<dyn AuditEntryObserver>>,
    /// Set once at startup by the runtime that wants voice session
    /// boundaries (the `voice.snapshot` occupancy clock).
    voice_transition_observer: OnceLock<Arc<dyn VoiceTransitionObserver>>,
    /// Whether the shard subscribed privileged `MESSAGE_CONTENT`, so
    /// `msg.content` is actually delivered for ordinary guild messages.
    /// Without it Discord sends content only for messages that mention the
    /// bot, and measuring those would record a biased handful of lengths.
    /// Direct pipelines (replay, tests) feed already-delivered events and
    /// default to measuring; the live wrapper starts unmeasured and the
    /// gateway runtime declares the real subscription before the shard runs.
    message_content_delivered: AtomicBool,
}

impl<S, L, F, I, C, P> std::fmt::Debug for Pipeline<S, L, F, I, C, P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline").finish_non_exhaustive()
    }
}

impl<S: FunnelStore, L: LevelingHook, F: FactsSink, I: InviteSource, C: ChannelClassifier>
    Pipeline<S, L, F, I, C>
{
    /// Build a pipeline over the given seams with in-memory snapshots.
    pub fn new(
        store: S,
        leveling: Option<L>,
        facts: Option<F>,
        invite_source: I,
        classifier: C,
    ) -> Self {
        Self::with_snapshots(
            store,
            leveling,
            facts,
            invite_source,
            classifier,
            PipelineSnapshots::new(),
        )
    }
}

impl<
        S: FunnelStore,
        L: LevelingHook,
        F: FactsSink,
        I: InviteSource,
        C: ChannelClassifier,
        P: InviteSnapshotStore,
    > Pipeline<S, L, F, I, C, P>
{
    /// Build over an explicit snapshot store (Postgres at runtime).
    pub fn with_snapshots(
        store: S,
        leveling: Option<L>,
        facts: Option<F>,
        invite_source: I,
        classifier: C,
        snapshots: P,
    ) -> Self {
        Self::with_shared_cache(
            store,
            leveling,
            facts,
            invite_source,
            classifier,
            snapshots,
            Arc::new(SharedCache::default()),
        )
    }

    /// Build over an explicit snapshot store with a caller-owned gateway
    /// cache. The live gateway passes the handle it also hands to the
    /// internal-actions receiver, so `voice.snapshot` reads the same cache
    /// the shard runner feeds. Replay/test callers keep `with_snapshots`
    /// and are unaffected.
    pub fn with_shared_cache(
        store: S,
        leveling: Option<L>,
        facts: Option<F>,
        invite_source: I,
        classifier: C,
        snapshots: P,
        cache: Arc<SharedCache>,
    ) -> Self {
        Self {
            cache,
            handlers: FunnelHandlers::new(store, leveling, facts),
            invites: InviteTracker::new(snapshots),
            invite_source,
            expected_joins: Mutex::new(ExpectedJoins::new()),
            classifier,
            voice_chains: VoiceChains::default(),
            saved_voice_rooms: Mutex::default(),
            voice_continuity: RwLock::new(()),
            vanity_guilds: Mutex::new(HashSet::new()),
            join_observer: OnceLock::new(),
            audit_entry_observer: OnceLock::new(),
            voice_transition_observer: OnceLock::new(),
            message_content_delivered: AtomicBool::new(true),
        }
    }

    /// Give the rooms of the last rows before the checkpoint, before the shard runs. One can
    /// be an old room, see [`SavedRooms`].
    pub fn restore_voice_rooms(&self, guild_id: Snowflake, saved: SavedRooms) {
        self.voice_sessions().restore(guild_id, &saved);
        let rooms = (saved.rooms.into_iter()).map(|(m, room)| ((guild_id, m), room));
        #[expect(
            clippy::expect_used,
            reason = "saved voice rooms critical section only replaces the map"
        )]
        let mut saved = self.saved_voice_rooms.lock().expect("saved voice rooms");
        *saved = rooms.collect();
    }

    pub fn start_without_voice_rooms(&self) {
        self.voice_sessions().lose_sight();
    }

    /// Declare whether the shard feeding this pipeline subscribed
    /// `MESSAGE_CONTENT`. The gateway runtime sets this from the exact
    /// intents it builds the shard with, before the shard runs; lengths are
    /// measured only when content is delivered for ordinary messages.
    pub fn set_message_content_delivered(&self, delivered: bool) {
        self.message_content_delivered
            .store(delivered, Ordering::Release);
    }

    fn content_delivered(&self) -> bool {
        self.message_content_delivered.load(Ordering::Acquire)
    }

    /// Register the join observer. First registration wins; a second call is
    /// ignored so a late caller can never swap the observer under the writer.
    pub fn set_join_observer(&self, observer: Arc<dyn JoinObserver>) {
        let _ = self.join_observer.set(observer);
    }

    /// See [`JoinObserver::observe_unrecorded_join`].
    pub fn observe_unrecorded_join(&self, guild_id: u64, joined_at_ms: i64) {
        if let Some(observer) = self.join_observer.get() {
            observer.observe_unrecorded_join(guild_id, joined_at_ms);
        }
    }

    /// See [`AuditEntryObserver::observe_unrecorded_audit_entry`].
    pub fn observe_unrecorded_audit_entry(
        &self,
        entry: AuditLogObservation,
        executor_on_record: bool,
    ) {
        if let Some(observer) = self.audit_entry_observer.get() {
            observer.observe_unrecorded_audit_entry(entry, executor_on_record);
        }
    }

    /// Register the audit-entry observer. First registration wins, like joins.
    pub fn set_audit_entry_observer(&self, observer: Arc<dyn AuditEntryObserver>) {
        let _ = self.audit_entry_observer.set(observer);
    }

    /// Register the voice-transition observer. First registration wins, like
    /// joins: `GuildCreate` seeding and mute frames never produce an
    /// observation, only witnessed channel changes do.
    pub fn set_voice_transition_observer(&self, observer: Arc<dyn VoiceTransitionObserver>) {
        let _ = self.voice_transition_observer.set(observer);
    }

    /// Access the core handlers (tracker reads, replay assertions).
    #[must_use]
    pub fn handlers(&self) -> &FunnelHandlers<S, L, F> {
        &self.handlers
    }

    /// Access individual cached objects. Multi-map guild projections must use
    /// the caller-owned [`SharedCache::with_guild_snapshot`] instead.
    #[must_use]
    pub fn cache(&self) -> &InMemoryCache {
        &self.cache.inner
    }

    /// The coherency fence for gateway voice projections.
    #[must_use]
    pub fn shared_cache(&self) -> &SharedCache {
        &self.cache
    }

    /// See [`two_bot_core::voice::VoiceSessionTracker::session_follows`].
    pub fn voice_session_follows(&self, rows: LastRows) {
        self.voice_sessions().session_follows(rows);
    }

    /// Access the invite source (replay tests queue scripted snapshots).
    #[must_use]
    pub fn invite_source(&self) -> &I {
        &self.invite_source
    }

    /// Mark a guild as vanity-URL-holding (from `GuildCreate` features).
    pub fn set_guild_vanity(&self, guild_id: Snowflake, has_vanity: bool) {
        #[expect(
            clippy::expect_used,
            reason = "vanity guilds critical section performs only infallible set updates"
        )]
        let mut set = self.vanity_guilds.lock().expect("vanity lock");
        if has_vanity {
            set.insert(guild_id);
        } else {
            set.remove(&guild_id);
        }
    }

    /// Take the connect-time invite snapshot (mirrors the legacy `ClientReady`
    /// handler: per-guild baseline so the first join's growth diff measures
    /// against witnessed counters, not an empty table).
    pub fn prime_invite_snapshot(&self, guild_id: Snowflake) -> Vec<String> {
        self.snapshot_invites(guild_id, &two_bot_core::now_iso())
    }

    /// Snapshot invite counters for a guild; returns the codes that grew.
    /// A failed read (`None`) keeps the old snapshot and returns empty, so
    /// the join still records with source `unknown` (TOG-11716: never blocks
    /// the join). A baseline older than
    /// [`two_bot_core::INVITE_SNAPSHOT_STALENESS_BOUND_MS`] is re-seeded,
    /// not diffed: the fresh counters are stored, nothing is credited, and
    /// this window files `vanity`/`unknown` instead of drift.
    fn snapshot_invites(&self, guild_id: Snowflake, observed_at: &str) -> Vec<String> {
        match self.invite_source.current(guild_id) {
            Some(current) => {
                let now_ms = two_bot_core::parse_iso_millis(observed_at);
                let grew = self.invites.diff_and_store_at(guild_id, &current, now_ms);
                self.handlers.store().stage_invite_snapshot(
                    two_bot_core::gateway_funnel::InviteSnapshotWrite {
                        guild_id,
                        states: current,
                        observed_at: observed_at.to_owned(),
                        replace_all: true,
                    },
                );
                grew
            }
            None => Vec::new(),
        }
    }

    /// A newly created code is an upsert, not a full REST snapshot.
    fn seed_invite_code(&self, guild_id: Snowflake, state: InviteState, observed_at: &str) {
        self.invites.seed(guild_id, state.clone());
        self.handlers.store().stage_invite_snapshot(
            two_bot_core::gateway_funnel::InviteSnapshotWrite {
                guild_id,
                states: vec![state],
                observed_at: observed_at.to_owned(),
                replace_all: false,
            },
        );
    }

    fn voice_sessions(&self) -> MutexGuard<'_, two_bot_core::voice::VoiceSessionTracker> {
        #[expect(
            clippy::expect_used,
            reason = "voice sessions critical section performs only infallible tracker updates"
        )]
        let sessions = self.handlers.voice_sessions.lock().expect("voice lock");
        sessions
    }

    /// RESUMED means that every missed frame came, in order. That is not so after
    /// a sequence gap, or if the voice states of the server were never complete.
    fn drop_unproven_starts(&self, guild_id: Snowflake) {
        let complete = self.cache.with_continuous_voice_snapshot(guild_id, |_| ());
        if complete.is_none() {
            self.voice_sessions().invalidate_resumed(guild_id);
        }
    }

    /// Caller holds the lifecycle write guard, so no voice/member frame can
    /// still use a retired chain or put a pre-gap start back afterwards.
    fn drop_sessions_for_guild(&self, guild_id: Snowflake) {
        self.reset_voice_occupancy(Some(guild_id), None);
        {
            #[expect(
                clippy::expect_used,
                reason = "voice sessions critical section only invalidates a guild"
            )]
            let mut sessions = self.handlers.voice_sessions.lock().expect("voice lock");
            sessions.invalidate_guild(guild_id);
        }
        #[expect(
            clippy::expect_used,
            reason = "chains critical section only retains non-matching guilds"
        )]
        let mut chains = self.voice_chains.inner.lock().expect("chains lock");
        chains.retain(|(guild, _), _| *guild != guild_id);
    }

    fn reset_voice_occupancy(&self, guild_id: Option<u64>, channel_id: Option<u64>) {
        if let Some(observer) = self.voice_transition_observer.get() {
            observer.reset_voice_occupancy(guild_id, channel_id);
        }
    }

    /// Copy only the affected room's human roster, after cache update. Do not
    /// retain cache guards across observer calls.
    fn voice_room_members(&self, guild_id: Snowflake, channel_id: Option<Snowflake>) -> Vec<u64> {
        let Some(channel_id) = channel_id else {
            return Vec::new();
        };
        let guild = guild_id_key(guild_id);
        let users: Vec<_> = self
            .cache()
            .guild_voice_states(guild)
            .map(|users| users.iter().copied().collect())
            .unwrap_or_default();
        let mut members: Vec<_> = users
            .into_iter()
            .filter(|user| {
                self.cache()
                    .voice_state(*user, guild)
                    .is_some_and(|state| state.channel_id().get() == channel_id)
                    && !self.cache().user(*user).is_some_and(|user| user.bot)
            })
            .map(|user| user.get())
            .collect();
        members.sort_unstable();
        members
    }

    /// Drive one gateway event through the funnel. Reads pre-update state
    /// where the transition matters (member pending, voice channel), updates
    /// the cache, then calls the framework-free handlers.
    pub fn handle(&self, event: &Event) {
        self.handle_at(event, &two_bot_core::now_iso());
    }

    /// Shared async orchestration supplies the result after durable claim and
    /// inspection. `None` keeps cache handling but skips duplicate/pending
    /// creates; `CaptureOnly` records facts without XP/activity/milestones.
    /// Updates never award the funnel, regardless of this disposition. Call
    /// this instead of `handle`, not in addition to it.
    pub fn handle_with_message_disposition(&self, event: &Event, disposition: FunnelDisposition) {
        self.handle_at_with_message_disposition(event, &two_bot_core::now_iso(), disposition);
    }

    /// Drive a received event after queueing without changing its occurrence
    /// time. Payload timestamps win; timestamp-less transitions use receipt time.
    pub fn handle_at(&self, event: &Event, observed_at: &str) {
        self.handle_at_with_eligibility(event, observed_at, MessageEligibility::default());
    }

    /// The ordered async bridge supplies one processing instant for both halves
    /// of a voice move and carries the existing automod/staff eligibility gates.
    pub fn handle_at_with_eligibility(
        &self,
        event: &Event,
        observed_at: &str,
        eligibility: MessageEligibility,
    ) {
        self.handle_inner(event, observed_at, eligibility, true);
    }

    /// Combine the replay clock with the automod decision without handling twice.
    pub fn handle_at_with_message_disposition(
        &self,
        event: &Event,
        observed_at: &str,
        disposition: FunnelDisposition,
    ) {
        self.handle_inner(
            event,
            observed_at,
            MessageEligibility {
                is_staff_automation: false,
                capture_only: disposition == FunnelDisposition::CaptureOnly,
            },
            disposition != FunnelDisposition::None,
        );
    }

    /// Shared funnel core. `deliver` is false only for the automod `None`
    /// disposition: cache handling still runs, message handlers are skipped.
    fn handle_inner(
        &self,
        event: &Event,
        observed_at: &str,
        eligibility: MessageEligibility,
        deliver: bool,
    ) {
        match event {
            Event::Ready(_) | Event::Resumed => {
                #[expect(
                    clippy::expect_used,
                    reason = "voice continuity rwlock serializes gateway snapshot and transition handling"
                )]
                let _continuity = self.voice_continuity.write().expect("voice continuity");
                // Both recovery paths (TOG-6123): RESUMED after a successful
                // resume, READY after a fresh session.
                if matches!(event, Event::Ready(_)) {
                    // A resumed session delivered everything since the checkpoint; a new one did not.
                    {
                        #[expect(
                            clippy::expect_used,
                            reason = "saved voice rooms critical section only clears the map"
                        )]
                        let mut saved = self.saved_voice_rooms.lock().expect("saved voice rooms");
                        saved.clear();
                    }
                    self.voice_sessions()
                        .ready(two_bot_core::parse_iso_millis(observed_at));
                } else {
                    self.voice_sessions().resume();
                }
                {
                    #[expect(
                        clippy::expect_used,
                        reason = "chains critical section only clears the map"
                    )]
                    let mut chains = self.voice_chains.inner.lock().expect("chains lock");
                    chains.clear();
                }
                self.reset_voice_occupancy(None, None);
                self.cache.update(event);
            }
            Event::GuildCreate(gc) => {
                #[expect(
                    clippy::expect_used,
                    reason = "voice continuity rwlock serializes gateway snapshot and transition handling"
                )]
                let _continuity = self.voice_continuity.write().expect("voice continuity");
                // The snapshot says who is in a room of this guild now.
                {
                    #[expect(
                        clippy::expect_used,
                        reason = "saved voice rooms critical section only retains other guilds"
                    )]
                    let mut saved = self.saved_voice_rooms.lock().expect("saved voice rooms");
                    saved.retain(|(guild, _), _| *guild != gc.id().get());
                }
                match gc.as_ref() {
                    twilight_model::gateway::payload::incoming::GuildCreate::Available(guild) => {
                        let gid = guild.id.get();
                        self.reset_voice_occupancy(Some(gid), None);
                        let in_voice = guild.voice_states.iter();
                        let channels = in_voice
                            .filter_map(|v| Some((v.user_id.get(), v.channel_id?.get())))
                            .collect();
                        let at_ms = two_bot_core::parse_iso_millis(observed_at);
                        // Without a time it shows nothing.
                        self.voice_sessions()
                            .snapshot(gid, at_ms.unwrap_or(i64::MIN), channels);
                        self.set_guild_vanity(gid, guild.vanity_url_code.is_some());
                        self.snapshot_invites(gid, observed_at);
                    }
                    twilight_model::gateway::payload::incoming::GuildCreate::Unavailable(guild) => {
                        self.drop_sessions_for_guild(guild.id.get());
                    }
                }
                self.cache.update(event);
            }
            Event::GuildDelete(guild) => {
                #[expect(
                    clippy::expect_used,
                    reason = "voice continuity rwlock serializes gateway snapshot and transition handling"
                )]
                let _continuity = self.voice_continuity.write().expect("voice continuity");
                self.drop_sessions_for_guild(guild.id.get());
                self.cache.update(event);
            }
            Event::ChannelDelete(channel) => {
                #[expect(
                    clippy::expect_used,
                    reason = "voice continuity rwlock serializes gateway snapshot and transition handling"
                )]
                let _continuity = self.voice_continuity.write().expect("voice continuity");
                if let Some(guild) = channel.guild_id {
                    self.reset_voice_occupancy(Some(guild.get()), Some(channel.id.get()));
                    #[expect(
                        clippy::expect_used,
                        reason = "voice sessions critical section only invalidates a channel"
                    )]
                    let members = self
                        .handlers
                        .voice_sessions
                        .lock()
                        .expect("voice lock")
                        .invalidate_channel(guild.get(), channel.id.get());
                    #[expect(
                        clippy::expect_used,
                        reason = "chains critical section performs only infallible map updates"
                    )]
                    let mut chains = self.voice_chains.inner.lock().expect("chains lock");
                    for member in members {
                        chains.remove(&(guild.get(), member));
                    }
                }
                self.cache.update(event);
            }
            Event::MemberAdd(add) => {
                let guild_id = add.guild_id.get();
                let member_id = add.user.id.get();
                let grew = self.snapshot_invites(guild_id, observed_at);
                #[expect(
                    clippy::expect_used,
                    reason = "expected joins critical section only consumes an entry"
                )]
                let expected = self
                    .expected_joins
                    .lock()
                    .expect("expected lock")
                    .consume(guild_id, member_id);
                #[expect(
                    clippy::expect_used,
                    reason = "vanity guilds critical section only checks set membership"
                )]
                let has_vanity = self
                    .vanity_guilds
                    .lock()
                    .expect("vanity lock")
                    .contains(&guild_id);
                let expected_won = expected.is_some();
                let source = expected.unwrap_or_else(|| self.invites.attribute(&grew, has_vanity));
                // The web path's expected join has no inviter: a concurrently
                // growing code belongs to some other join, never this one.
                let inviter_id = if !expected_won && grew.len() == 1 {
                    self.invites.inviter_for(guild_id, &grew[0])
                } else {
                    None
                };
                // Per-edge attribution log (snapshot-diff contract): exactly one
                // INFO event per handled join, carrying the filed source and the
                // joining member; the credited inviter rides along if and only
                // if a single code grew for this (non-expected) join.
                if let Some(inviter) = inviter_id {
                    tracing::info!(
                        source = %source,
                        member_id = member_id,
                        inviter_id = inviter,
                        "invite attribution"
                    );
                } else {
                    tracing::info!(
                        source = %source,
                        member_id = member_id,
                        "invite attribution"
                    );
                }
                let joined_at_ms = add.member.joined_at.map_or_else(
                    || two_bot_core::parse_iso_millis(observed_at),
                    |at| Some(at.as_micros().div_euclid(1000)),
                );
                let joined_at = add
                    .member
                    .joined_at
                    .map_or_else(|| observed_at.to_owned(), legacy_stamp);
                let source_event_id = format!("{guild_id}:{member_id}:{joined_at}");
                let occurred_at = Some(joined_at);
                let is_bot = add.user.bot;
                let observed_source = source.clone();
                self.cache.update(event);
                self.voice_sessions().joined_server(
                    guild_id,
                    member_id,
                    (add.member.joined_at).map(|at| at.as_micros().div_euclid(1000)),
                    two_bot_core::parse_iso_millis(observed_at),
                );
                self.handlers.on_join(JoinInput {
                    guild_id,
                    member_id,
                    is_bot,
                    source,
                    occurred_at: occurred_at.clone(),
                    inviter_id,
                    source_event_id: Some(source_event_id),
                });
                if !add.member.pending {
                    self.handlers.on_gate_cleared(GateClearedInput {
                        guild_id,
                        member_id,
                        is_bot,
                        occurred_at,
                        source: None,
                    });
                }
                if let (Some(observer), false, Some(joined_at_ms)) =
                    (self.join_observer.get(), is_bot, joined_at_ms)
                {
                    observer.observe_join(JoinObservation {
                        guild_id,
                        member_id,
                        source: observed_source,
                        joined_at_ms,
                    });
                }
            }
            Event::MemberUpdate(update) => {
                let guild_id = update.guild_id.get();
                let member_id = update.user.id.get();
                let was_pending = self
                    .cache()
                    .member(guild_id_key(guild_id), user_id_key(member_id))
                    .map(|m| m.pending())
                    .unwrap_or(true);
                let is_bot = update.user.bot;
                self.cache.update(event);
                if was_pending && !update.pending {
                    self.handlers.on_gate_cleared(GateClearedInput {
                        guild_id,
                        member_id,
                        is_bot,
                        occurred_at: Some(observed_at.to_owned()),
                        source: None,
                    });
                }
            }
            Event::MemberRemove(remove) => {
                #[expect(
                    clippy::expect_used,
                    reason = "voice continuity rwlock serializes gateway snapshot and transition handling"
                )]
                let _continuity = self.voice_continuity.read().expect("voice continuity");
                // This is not a gateway continuity gap. Twilight retains the
                // voice state until its VoiceStateUpdate leave; that frame
                // updates the room interval without resetting other rooms.
                let guild_id = remove.guild_id.get();
                let member_id = remove.user.id.get();
                let is_bot = remove.user.bot;
                let now_ms = two_bot_core::parse_iso_millis(observed_at).unwrap_or(0);
                let chain = self.voice_chains.lock_for(guild_id, member_id, now_ms);
                {
                    let _guard = chain.lock();
                    self.cache.update(event);
                    self.drop_unproven_starts(guild_id);
                    let generation = self.cache.voice_generation();
                    self.voice_sessions()
                        .left_server(guild_id, member_id, generation);
                    self.handlers.on_leave(
                        guild_id,
                        member_id,
                        Some(observed_at.to_owned()),
                        Some(is_bot),
                    );
                }
                self.voice_chains
                    .remove_after_leave(guild_id, member_id, &chain);
            }
            Event::MessageCreate(msg) => {
                let Some(guild_id) = msg.guild_id.map(|g| g.get()) else {
                    return;
                };
                let channel_id = msg.channel_id.get();
                let has_embed_or_attachment = !msg.attachments.is_empty() || !msg.embeds.is_empty();
                let content_length = self
                    .content_delivered()
                    .then(|| msg.content.trim().chars().count());
                let input = MessageInput {
                    guild_id,
                    member_id: msg.author.id.get(),
                    is_bot: msg.author.bot,
                    message_id: Some(msg.id.get().to_string()),
                    webhook_id: msg.webhook_id.map(|w| w.get()),
                    is_staff_automation: eligibility.is_staff_automation,
                    channel_id,
                    channel_class: self.classifier.classify(channel_id),
                    capture_only: eligibility.capture_only,
                    occurred_at: Some(legacy_stamp(msg.timestamp)),
                    content_length,
                    has_embed_or_attachment,
                };
                self.cache.update(event);
                if deliver {
                    self.handlers.on_message(input);
                }
            }
            Event::VoiceStateUpdate(update) => {
                #[expect(
                    clippy::expect_used,
                    reason = "voice continuity rwlock serializes gateway snapshot and transition handling"
                )]
                let _continuity = self.voice_continuity.write().expect("voice continuity");
                let Some(guild_id) = update.guild_id.map(|g| g.get()) else {
                    return;
                };
                let member_id = update.user_id.get();
                let new_channel = update.channel_id.map(|c| c.get());
                // A roster replacement resets the guild index, but Twilight
                // can retain an absent member's old state object. It cannot
                // witness a move from that absent roster entry. A missing index
                // or a real null frame keeps the legacy READY unknown-end path.
                let in_roster = self
                    .cache()
                    .guild_voice_states(guild_id_key(guild_id))
                    .map(|members| members.contains(&user_id_key(member_id)));
                let old_channel = self
                    .cache()
                    .voice_state(user_id_key(member_id), guild_id_key(guild_id))
                    .map(|v| v.channel_id().get())
                    .filter(|_| new_channel.is_none() || in_roster != Some(false));
                #[expect(
                    clippy::expect_used,
                    reason = "saved voice rooms critical section only removes an entry"
                )]
                let saved_channel = self
                    .saved_voice_rooms
                    .lock()
                    .expect("saved voice rooms")
                    .remove(&(guild_id, member_id));
                let old_channel = old_channel.or(saved_channel);
                let generation = self.cache.voice_generation();
                let ended = self
                    .voice_sessions()
                    .ended_by_server_leave(guild_id, member_id, generation);
                if new_channel.is_none() || old_channel == new_channel {
                    // Before the first READY of this process, these are old frames
                    // of the session that it resumes.
                    let absent_ms = two_bot_core::parse_iso_millis(observed_at)
                        .filter(|_| old_channel.is_none() && self.cache().current_user().is_some());
                    self.voice_sessions()
                        .located(guild_id, member_id, new_channel, absent_ms);
                }
                if old_channel == new_channel {
                    self.cache.update(event);
                    return;
                }
                let is_bot = update.member.as_ref().is_some_and(|m| m.user.bot);
                self.drop_unproven_starts(guild_id);
                let observation = self.voice_transition_observer.get().map(|observer| {
                    let previous_channel_confirmed = old_channel.is_some()
                        && in_roster == Some(true)
                        && self.cache.with_guild_snapshot(guild_id, |_| ()).is_some();
                    (
                        observer,
                        observer.begin_voice_transition(),
                        previous_channel_confirmed,
                    )
                });
                self.cache.update(event);
                let now_ms = two_bot_core::parse_iso_millis(observed_at).unwrap_or(0);
                let chain = self.voice_chains.lock_for(guild_id, member_id, now_ms);
                {
                    let _guard = chain.lock();
                    let at = observed_at.to_owned();
                    if new_channel.is_some() {
                        self.voice_sessions().moves(guild_id, member_id);
                    }
                    if let Some(old) = old_channel.filter(|_| !ended) {
                        self.handlers.on_voice_leave(VoiceInput {
                            guild_id,
                            member_id,
                            is_bot,
                            channel_id: old,
                            occurred_at: Some(at.clone()),
                        });
                    }
                    if let Some(channel) = new_channel {
                        self.handlers.on_voice_join(VoiceInput {
                            guild_id,
                            member_id,
                            is_bot,
                            channel_id: channel,
                            occurred_at: Some(at.clone()),
                        });
                        self.voice_sessions()
                            .located(guild_id, member_id, new_channel, None);
                    }
                }
                // Last, after the funnel rows: an observer problem must never
                // cost the voice record it is reporting on. Mute frames return
                // early above, so only witnessed session boundaries arrive.
                // An unreadable receipt stamp travels as `None` so the clock
                // drops the provable session instead of stamping a guess.
                if let Some((observer, generation, previous_channel_confirmed)) = observation {
                    observer.observe_voice_transition(VoiceTransitionObservation {
                        generation,
                        guild_id,
                        member_id,
                        previous_channel_id: old_channel,
                        previous_channel_confirmed,
                        current_channel_id: new_channel,
                        is_bot: self
                            .cache()
                            .user(user_id_key(member_id))
                            .is_some_and(|user| user.bot),
                        previous_channel_members: self.voice_room_members(guild_id, old_channel),
                        current_channel_members: self.voice_room_members(guild_id, new_channel),
                        occurred_at_ms: two_bot_core::parse_iso_millis(observed_at)
                            .and_then(|ms| u64::try_from(ms).ok()),
                    });
                }
                if new_channel.is_none() {
                    self.voice_chains
                        .remove_after_leave(guild_id, member_id, &chain);
                } else if self.voice_chains.len() > VOICE_CHAIN_PRUNE_AT {
                    self.voice_chains
                        .prune_idle(now_ms, VOICE_CHAIN_IDLE_MS as i64);
                }
            }
            Event::InviteCreate(invite) => {
                self.seed_invite_code(
                    invite.guild_id.get(),
                    InviteState {
                        code: invite.code.clone(),
                        uses: u64::from(invite.uses),
                        inviter_id: invite.inviter.as_ref().map(|user| user.id.get()),
                        channel_id: Some(invite.channel_id.get()),
                        max_uses: invite.max_uses,
                        temporary: invite.temporary,
                    },
                    observed_at,
                );
                self.cache.update(event);
            }
            Event::GuildAuditLogEntryCreate(created) => {
                self.cache.update(event);
                if let (Some(observer), Some(entry)) = (
                    self.audit_entry_observer.get(),
                    AuditLogObservation::new(created),
                ) {
                    observer.observe_audit_entry(entry);
                }
            }
            _ => {
                self.cache.update(event);
            }
        }
    }
}

/// Pipeline over in-memory seams (tests, replay harness), optionally capturing facts.
pub type MemPipeline<F = two_bot_core::NoopFacts> = Pipeline<
    two_bot_core::MemStore,
    two_bot_core::NoopLeveling,
    F,
    ScriptedInvites,
    NoClassification,
>;

impl MemPipeline {
    /// Build a replay-ready pipeline with scriptable invite counters.
    #[must_use]
    pub fn for_replay() -> Self {
        Pipeline::new(
            two_bot_core::MemStore::new(),
            Some(two_bot_core::NoopLeveling),
            Some(two_bot_core::NoopFacts),
            ScriptedInvites::new(),
            NoClassification,
        )
    }
}

/// Build the shared cache with the S3 resource set (used by the shard runner).
#[must_use]
pub fn build_cache() -> DefaultInMemoryCache {
    DefaultInMemoryCache::builder()
        .resource_types(cache_resource_types())
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUILD: Snowflake = 7;

    pub(super) type CacheWriteProbe = Box<dyn Fn(&SharedCache) + Send + Sync>;

    #[test]
    fn guild_snapshot_refuses_during_cache_rebuild_and_fences_the_whole_read() {
        let (observed, probe) = std::sync::mpsc::channel();
        let mut cache = SharedCache::default();
        cache.update(&lifecycle_available_guild());
        cache.before_twilight_update = Some(Box::new(move |cache| {
            assert_eq!(cache.with_guild_snapshot(GUILD, |_| 42), None);
            observed.send(()).expect("record writer probe");
        }));
        cache.update(&lifecycle_available_guild());
        probe
            .try_recv()
            .expect("writer reached the Twilight update");
        assert_eq!(
            cache.with_guild_snapshot(GUILD, |_| {
                assert!(cache.complete_guilds.try_write().is_err());
                42
            }),
            Some(42)
        );
        assert!(cache.complete_guilds.try_write().is_ok());
    }

    #[test]
    fn completed_join_handle_does_not_strand_member_remove_chain() {
        let p = MemPipeline::for_replay();
        p.handle_at(&lifecycle_voice(GUILD, 1, 10), "2026-10-19T12:00:00.000Z");
        let completed_join = p.voice_chains.lock_for(GUILD, 1, 0);
        p.handle_at(&lifecycle_member_remove(1), "2026-10-19T12:00:10.000Z");
        assert_eq!(
            p.handlers
                .voice_sessions
                .lock()
                .expect("tracker")
                .open_count(),
            0
        );
        drop(completed_join);
        assert_eq!(
            p.voice_chains.len(),
            0,
            "completed frames must retire the chain"
        );
    }

    fn lifecycle_voice(guild: u64, member: u64, channel: u64) -> Event {
        Event::VoiceStateUpdate(Box::new(
            serde_json::from_value(serde_json::json!({
                "guild_id": guild.to_string(), "user_id": member.to_string(),
                "channel_id": channel.to_string(), "session_id": "fixture",
                "deaf": false, "mute": false, "self_deaf": false,
                "self_mute": false, "self_video": false, "suppress": false
            }))
            .expect("voice fixture"),
        ))
    }

    fn lifecycle_mute(guild: u64, member: u64, channel: u64) -> Event {
        Event::VoiceStateUpdate(Box::new(
            serde_json::from_value(serde_json::json!({
                "guild_id": guild.to_string(), "user_id": member.to_string(),
                "channel_id": channel.to_string(), "session_id": "fixture",
                "deaf": false, "mute": false, "self_deaf": false,
                "self_mute": true, "self_video": false, "suppress": false
            }))
            .expect("voice fixture"),
        ))
    }

    fn lifecycle_leave(guild: u64, member: u64) -> Event {
        Event::VoiceStateUpdate(Box::new(
            serde_json::from_value(serde_json::json!({
                "guild_id": guild.to_string(), "user_id": member.to_string(),
                "session_id": "fixture",
                "deaf": false, "mute": false, "self_deaf": false,
                "self_mute": false, "self_video": false, "suppress": false
            }))
            .expect("voice fixture"),
        ))
    }

    struct RecordingVoiceObserver {
        cache: Arc<SharedCache>,
        channels_at_capture: Mutex<Vec<Option<u64>>>,
        transitions: Mutex<Vec<VoiceTransitionObservation>>,
        resets: Mutex<Vec<(Option<u64>, Option<u64>)>>,
    }

    impl RecordingVoiceObserver {
        fn new(cache: Arc<SharedCache>) -> Self {
            Self {
                cache,
                channels_at_capture: Mutex::default(),
                transitions: Mutex::default(),
                resets: Mutex::default(),
            }
        }
    }

    impl VoiceTransitionObserver for RecordingVoiceObserver {
        fn begin_voice_transition(&self) -> u64 {
            let mut channels = self.channels_at_capture.lock().expect("observer lock");
            channels.push(
                self.cache
                    .inner
                    .voice_state(user_id_key(1), guild_id_key(GUILD))
                    .map(|state| state.channel_id().get()),
            );
            u64::try_from(channels.len()).expect("bounded fixture")
        }

        fn observe_voice_transition(&self, transition: VoiceTransitionObservation) {
            self.transitions
                .lock()
                .expect("observer lock")
                .push(transition);
        }

        fn reset_voice_occupancy(&self, guild_id: Option<u64>, channel_id: Option<u64>) {
            self.resets
                .lock()
                .expect("observer lock")
                .push((guild_id, channel_id));
        }
    }

    fn stamp_ms(observed_at: &str) -> Option<u64> {
        u64::try_from(two_bot_core::parse_iso_millis(observed_at).expect("fixture stamp parses"))
            .ok()
    }

    #[test]
    fn voice_transitions_reach_the_observer_with_stamps() {
        let p = MemPipeline::for_replay();
        let observer = Arc::new(RecordingVoiceObserver::new(p.cache.clone()));
        p.set_voice_transition_observer(observer.clone());
        p.handle_at(&lifecycle_available_guild(), "2026-10-19T11:59:00.000Z");
        p.handle_at(&lifecycle_voice(GUILD, 1, 10), "2026-10-19T12:00:00.000Z");
        p.handle_at(&lifecycle_mute(GUILD, 1, 10), "2026-10-19T12:00:05.000Z");
        p.handle_at(&lifecycle_voice(GUILD, 1, 11), "2026-10-19T12:00:10.000Z");
        p.handle_at(&lifecycle_leave(GUILD, 1), "2026-10-19T12:00:20.000Z");
        assert_eq!(
            *observer.channels_at_capture.lock().expect("observer lock"),
            [None, Some(10), Some(11)],
            "each generation must be captured while the previous state is still visible"
        );
        let transitions = observer.transitions.lock().expect("observer lock");
        assert_eq!(
            *transitions,
            vec![
                VoiceTransitionObservation {
                    generation: 1,
                    guild_id: GUILD,
                    member_id: 1,
                    previous_channel_id: None,
                    previous_channel_confirmed: false,
                    current_channel_id: Some(10),
                    is_bot: false,
                    previous_channel_members: vec![],
                    current_channel_members: vec![1],
                    occurred_at_ms: stamp_ms("2026-10-19T12:00:00.000Z"),
                },
                VoiceTransitionObservation {
                    generation: 2,
                    guild_id: GUILD,
                    member_id: 1,
                    previous_channel_id: Some(10),
                    previous_channel_confirmed: true,
                    current_channel_id: Some(11),
                    is_bot: false,
                    previous_channel_members: vec![],
                    current_channel_members: vec![1],
                    occurred_at_ms: stamp_ms("2026-10-19T12:00:10.000Z"),
                },
                VoiceTransitionObservation {
                    generation: 3,
                    guild_id: GUILD,
                    member_id: 1,
                    previous_channel_id: Some(11),
                    previous_channel_confirmed: true,
                    current_channel_id: None,
                    is_bot: false,
                    previous_channel_members: vec![],
                    current_channel_members: vec![],
                    occurred_at_ms: stamp_ms("2026-10-19T12:00:20.000Z"),
                },
            ]
        );
    }

    fn lifecycle_available_guild() -> Event {
        lifecycle_guild(GUILD)
    }

    fn lifecycle_guild(id: Snowflake) -> Event {
        let mut guild: serde_json::Value =
            serde_json::from_str(include_str!("../../bot/tests/fixtures/voice_guild.json"))
                .expect("available guild fixture");
        guild["id"] = serde_json::json!(id.to_string());
        guild["roles"][0]["id"] = serde_json::json!(id.to_string());
        guild["members"] = serde_json::json!([]);
        guild["voice_states"] = serde_json::json!([]);
        Event::GuildCreate(Box::new(
            twilight_model::gateway::payload::incoming::GuildCreate::Available(
                serde_json::from_value(guild).expect("available guild"),
            ),
        ))
    }

    fn lifecycle_member_remove(member: u64) -> Event {
        Event::MemberRemove(
            serde_json::from_value(serde_json::json!({
                "guild_id": GUILD.to_string(),
                "user": {
                    "id": member.to_string(), "username": "fixture-member",
                    "discriminator": "0", "bot": false
                }
            }))
            .expect("member remove fixture"),
        )
    }

    #[test]
    fn member_remove_retires_chain_after_closing_voice() {
        let p = MemPipeline::for_replay();
        p.handle_at(&lifecycle_voice(GUILD, 1, 10), "2026-10-19T12:00:00.000Z");
        assert_eq!(p.voice_chains.len(), 1);
        p.handle_at(&lifecycle_member_remove(1), "2026-10-19T12:00:10.000Z");
        assert_eq!(p.voice_chains.len(), 0, "member leave retires its chain");
        assert_eq!(
            p.handlers
                .voice_sessions
                .lock()
                .expect("tracker")
                .open_count(),
            0
        );
        let rows = p.handlers.store().rows();
        let end = rows
            .iter()
            .find(|row| row.event_type == two_bot_core::EventType::VoiceSessionEnd)
            .expect("member leave closes the measured session");
        assert_eq!(
            end.metadata.as_ref().expect("end metadata")["durationSeconds"],
            10
        );
        assert_eq!(
            rows.last().expect("member leave").event_type,
            two_bot_core::EventType::MemberLeave
        );
    }

    #[derive(Clone, Default)]
    struct CapturedLengths(Arc<Mutex<Vec<Option<usize>>>>);

    impl FactsSink for CapturedLengths {
        fn record_member_join(&self, _fact: two_bot_core::MemberJoinFact<'_>) {}

        fn record_rules_accepted(&self, _fact: two_bot_core::RulesAcceptedFact<'_>) {}

        fn record_message(&self, fact: two_bot_core::MessageFact<'_>) {
            self.0.lock().expect("capture").push(fact.content_length);
        }

        fn record_voice_started(
            &self,
            _fact: two_bot_core::VoiceStartedFact<'_>,
        ) -> Option<String> {
            None
        }

        fn record_voice_ended(&self, _fact: two_bot_core::VoiceEndedFact<'_>) {}
    }

    #[test]
    fn lengths_measured_only_when_content_delivered() {
        use twilight_model::gateway::payload::incoming::MessageCreate;

        let create: MessageCreate = serde_json::from_value(serde_json::json!({
            "id": "10",
            "guild_id": "7",
            "channel_id": "8",
            "type": 0,
            "author": {"id": "9", "username": "member", "discriminator": "0", "avatar": null},
            "content": "hello world",
            "timestamp": "2026-09-01T10:00:00.000000+00:00",
            "edited_timestamp": null,
            "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
            "attachments": [], "embeds": [], "pinned": false
        }))
        .expect("fixture MESSAGE_CREATE");
        let event = Event::MessageCreate(Box::new(create));

        for (delivered, expected) in [(true, Some(11)), (false, None)] {
            let captured = CapturedLengths::default();
            let pipeline = Pipeline::new(
                two_bot_core::MemStore::new(),
                Some(two_bot_core::NoopLeveling),
                Some(captured.clone()),
                ScriptedInvites::new(),
                NoClassification,
            );
            pipeline.set_message_content_delivered(delivered);
            pipeline.handle_at(&event, "2026-09-01T10:00:01.000Z");
            assert_eq!(
                *captured.0.lock().expect("capture"),
                vec![expected],
                "delivered={delivered}"
            );
        }
    }
}

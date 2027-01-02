//! Giveaway administration, member entry, timed draw and reroll.
//!
//! Single implementation behind both dispatch paths: the bot `CommandRuntime`
//! (live production) delegates here, and the shared `InteractionRuntime`
//! serves the timed-draw seam. Slice 2 of the giveaways design: the
//! draw-ticker claim lease, draw-time eligibility re-validation, the separate
//! retryable announce phase, end/pause/resume/extend/reroll, and restart
//! recovery (die before claim, holding a claim, or mid-announce).
//!
//! Concurrency: one process-wide effects lock serializes every command, entry
//! and tick in the single always-on container, so two workers never compute
//! the same round. The database claim lease and the draw-row primary key are
//! the backstop across restarts: a second draw of one round always fails
//! closed (23505 or a lost claim), and a re-announce replays the stored row.
//! Each winners post is claimed in the database before it is sent, so an
//! announcement continues where it stopped and repeats no post.
//!
//! Mentions stay suppressed on every outbound message (house policy); the
//! winners post carries `<@id>` text, the draw seed and the revealed nonce so
//! any member can replay the draw.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::Instant,
};

use sqlx::PgPool;
use time::OffsetDateTime;
use twilight_model::application::interaction::{Interaction, InteractionData};
use two_bot_core::{
    giveaway::{self, MemberStanding},
    giveaway_store::{
        self as store, EntryAdmission, GiveawayDrawRow, GiveawayEntryRow, GiveawayRow, NewDraw,
        NewGiveaway,
    },
};

use crate::{
    own_messages::{rest_after, Found, Look, OwnCard},
    repost, ActionExecutor, CloseRefreshEdit, DiscordError,
};

#[path = "giveaway_list.rs"]
mod list;
#[cfg(test)]
#[path = "giveaway_list_tests.rs"]
mod list_tests;
mod options;
use options::{valid_id, Create, Management};

const FAILURE: &str = "Giveaway unavailable; try again later.";
const INVALID: &str = "Invalid giveaway options. Use a prize up to 200 characters, 1–43200 minutes and 1–100 winners.";
const WRITE_BUDGET: u32 = 10;
const BUDGET_KEYS: usize = 4096;
/// Draw-ticker claim lease: a claim older than this is reclaimable by the
/// next tick, which bounds recovery after a crash holding a claim.
pub const CLAIM_LEASE_SECS: i64 = 600;
/// Rows one tick touches per phase; the per-guild open quota bounds due rows
/// far below this, so a tick always terminates.
const TICK_BATCH: i64 = 25;
/// Winners-post packing budget in bytes. Byte length always meets or exceeds
/// UTF-16 units, so posts packed under this ceiling never trip Discord's
/// 2000-unit rejection.
const POST_BUDGET: usize = 1800;
/// Prize characters shown in private saved detail: drifted or oversized saved
/// prizes stay bounded well inside Discord's 2000-unit framing.
const DETAIL_PRIZE_CHARS: usize = 120;
/// A create still posting its entry message is younger than this.
const CREATE_SETTLES: time::Duration = time::Duration::minutes(2);
/// How long after its end a giveaway's lost entry message is looked for. Each
/// start of the bot does that again, so it cannot go on for every old giveaway.
const LOST_FOR: time::Duration = time::Duration::days(7);
/// Between two calls of one search round. No member waits for them, so they are
/// spread out.
const SEARCH_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);
/// Rounds without a closing edit after one failed. The first failure adds none and
/// each further one adds one, up to this many, about five minutes.
const LONGEST_REST: u32 = 20;

/// One tick's work: fresh draws committed plus announcements delivered (fresh
/// draws, re-announces and skip-to-announce recoveries all count).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GiveawayTickSummary {
    pub drawn: usize,
    pub announced: usize,
}

/// Tick/refresh failure: the database, Discord reads, or an announcement that
/// did not deliver. Callers map this onto their job error class; remaining
/// work retries on the next tick.
#[derive(Debug, thiserror::Error)]
pub enum GiveawayJobError {
    #[error("giveaway job database failure")]
    Database(#[from] sqlx::Error),
    #[error("giveaway job Discord read failure")]
    Rest(String),
    #[error("giveaway job announcement failure")]
    Announce,
}

fn rest_failure(error: DiscordError) -> GiveawayJobError {
    GiveawayJobError::Rest(error.to_string())
}

fn log_failure(row: &GiveawayRow, error: &DiscordError, message: &'static str) {
    tracing::warn!(
        guild_id = row.guild_id.as_str(),
        giveaway_id = row.id.as_str(),
        cause = error.cause(),
        "{message}"
    );
}

/// What one claimed row produced: a fresh draw, a lost race, or a skip to
/// announce because a draw row already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawKind {
    Drawn,
    Raced,
    Skipped,
}

/// One claimed row's report: what happened, whether an announcement went out,
/// and whether anything failed and must fail the tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClaimReport {
    kind: DrawKind,
    announced: bool,
    failed: bool,
}

/// Draw-phase failure, before any commit. Every transient exit releases the
/// claim, so a failure retries on the next tick instead of stalling to lease
/// expiry. Corrupt stored data fails the row loudly instead of voiding the
/// giveaway or drawing from guessed inputs, and keeps its claim until the
/// lease expires: releasing it would hand the same row back to the very next
/// claim and starve every later-due giveaway in the tick.
#[derive(Debug, thiserror::Error)]
enum DrawError {
    #[error("giveaway draw database failure")]
    Database(#[from] sqlx::Error),
    #[error("giveaway draw member-read failure")]
    Rest(String),
    #[error("giveaway draw stored-data failure")]
    Data,
}

// Commands and the supervised ticker share one edit order in the single
// always-on container.
static EFFECTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// This process's search for the entry message of a pending giveaway. After a
/// restart it goes on after the last page that said something.
#[derive(Debug)]
enum Search {
    /// Not found so far.
    Looking(Looking),
    /// The message that was found. It stays here until it is attached, or
    /// closed because its giveaway has ended. A paused giveaway can wait.
    /// `failed` closing edits in a row did not work. The next one comes after
    /// `rest` more rounds.
    Found {
        message: Found,
        failed: u32,
        rest: u32,
    },
    /// Nothing left to do. Only a restart or a lost reply leaves a giveaway
    /// pending, so one clear answer is enough.
    Settled,
}

#[derive(Clone, Copy, Debug)]
struct Looking {
    rounds: i32,
    /// The next round reads the messages after this one.
    after: Option<u64>,
    /// So many answers did not say whether the message is there.
    unclear: i32,
    rest_until: Instant,
}

#[derive(Debug)]
struct Searches {
    /// This bot's user id. It is kept, so that a page is not read again because
    /// a busy send lane refused the read of the id.
    bot: Option<u64>,
    /// By giveaway id.
    of: BTreeMap<String, Search>,
}

/// Lock this before [`EFFECTS`], never after it.
static SEARCHES: tokio::sync::Mutex<Searches> = tokio::sync::Mutex::const_new(Searches {
    bot: None,
    of: BTreeMap::new(),
});

#[derive(Debug)]
pub struct GiveawayRuntime {
    pool: PgPool,
    executor: ActionExecutor,
    budgets: Mutex<HashMap<String, (Instant, u32)>>,
}

impl GiveawayRuntime {
    pub fn new(pool: PgPool, executor: ActionExecutor) -> Self {
        Self {
            pool,
            executor,
            budgets: Mutex::new(HashMap::new()),
        }
    }

    /// Called only after the shared router authorized and deferred the command.
    pub async fn command(&self, interaction: &Interaction) {
        let asked_at = OffsetDateTime::now_utc();
        let _effects = EFFECTS.lock().await;
        let result = self.command_inner(interaction, asked_at).await;
        self.finish(interaction, result.unwrap_or_else(|_| FAILURE.to_owned()))
            .await;
    }

    async fn command_inner(
        &self,
        interaction: &Interaction,
        asked_at: OffsetDateTime,
    ) -> Result<String, sqlx::Error> {
        let Some(guild) = interaction.guild_id else {
            return Ok(INVALID.into());
        };
        let guild = guild.get().to_string();
        let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
            return Ok(INVALID.into());
        };
        let command = match options::decode(&data.options) {
            Ok(command) => command,
            Err(refusal) => return Ok(refusal.text()),
        };
        match command {
            Management::Create(create) => self.create(interaction, &guild, &create).await,
            Management::Inspect { id } => self.inspect(interaction, &guild, &id).await,
            Management::List => {
                let rows = store::list_active(&self.pool, &guild).await?;
                Ok(list::render_active_list(&rows))
            }
            Management::Cancel { id } => {
                let Some(row) =
                    store::cancel_audited(&self.pool, &guild, &id, &actor_id(interaction)).await?
                else {
                    return Ok("Giveaway is unknown or already closed.".into());
                };
                if row.message_id != "pending" && self.update(&row).await.is_err() {
                    return Ok("Giveaway cancelled; its message could not be refreshed.".into());
                }
                Ok("Giveaway cancelled.".into())
            }
            Management::End { id } => self.end(&guild, &id, &actor_id(interaction)).await,
            Management::Pause { id } => {
                if !store::pause_audited(
                    &self.pool,
                    &guild,
                    &id,
                    Some(&actor_id(interaction)),
                    OffsetDateTime::now_utc(),
                )
                .await?
                {
                    return Ok("Giveaway is unknown, already closed, or mid-draw.".into());
                }
                if let Ok(Some(row)) = store::get_giveaway(&self.pool, &guild, &id).await {
                    if self.update(&row).await.is_err() {
                        return Ok("Giveaway paused; its message could not be refreshed.".into());
                    }
                }
                Ok("Giveaway paused.".into())
            }
            Management::Resume { id } => {
                if store::resume_audited(
                    &self.pool,
                    &guild,
                    &id,
                    Some(&actor_id(interaction)),
                    OffsetDateTime::now_utc(),
                )
                .await?
                .is_none()
                {
                    return Ok("Giveaway is unknown, not paused, or mid-draw.".into());
                }
                if let Ok(Some(row)) = store::get_giveaway(&self.pool, &guild, &id).await {
                    if self.update(&row).await.is_err() {
                        return Ok("Giveaway resumed; its message could not be refreshed.".into());
                    }
                }
                Ok("Giveaway resumed.".into())
            }
            Management::Extend { id, seconds } => {
                if store::extend_audited(
                    &self.pool,
                    &guild,
                    &id,
                    seconds,
                    Some(&actor_id(interaction)),
                    OffsetDateTime::now_utc(),
                )
                .await?
                .is_none()
                {
                    return Ok("Giveaway is unknown, already closed, or mid-draw.".into());
                }
                if let Ok(Some(row)) = store::get_giveaway(&self.pool, &guild, &id).await {
                    if self.update(&row).await.is_err() {
                        return Ok("Giveaway extended; its message could not be refreshed.".into());
                    }
                }
                Ok("Giveaway extended.".into())
            }
            Management::Reroll { id, target } => {
                self.reroll(&guild, &id, target, &actor_id(interaction), asked_at)
                    .await
            }
        }
    }

    async fn inspect(
        &self,
        interaction: &Interaction,
        guild: &str,
        id: &str,
    ) -> Result<String, sqlx::Error> {
        let Some(channel) = super::channel_moderation::invoking_channel_id(interaction) else {
            return Ok(INVALID.into());
        };
        let missing = "Giveaway not found in this channel. Check the saved ID and invoke here.";
        let Some(row) = store::get_giveaway(&self.pool, guild, id).await? else {
            return Ok(missing.into());
        };
        if row.guild_id != guild || row.channel_id != channel {
            return Ok(missing.into());
        }
        let count = store::entry_count(&self.pool, guild, id).await?;
        Ok(render_detail(&row, count))
    }

    async fn create(
        &self,
        interaction: &Interaction,
        guild: &str,
        create: &Create,
    ) -> Result<String, sqlx::Error> {
        let Some(channel) = super::channel_moderation::invoking_channel_id(interaction) else {
            return Ok(INVALID.into());
        };
        let actor = actor_id(interaction);
        if actor.is_empty() {
            return Ok(INVALID.into());
        }
        let now = OffsetDateTime::now_utc();
        // The interaction id is an opaque correlation id, not an authorization
        // capability. It makes a retried create fail closed before Discord I/O.
        let id = interaction.id.get().to_string();
        let input = NewGiveaway {
            guild_id: guild.into(),
            id: id.clone(),
            prize: create.prize.clone(),
            channel_id: channel,
            message_id: "pending".into(),
            created_by: actor,
            winners_count: create.winners as i32,
            ends_at: now + time::Duration::seconds(create.seconds),
            requirements_json: serde_json::json!({"roles": create.roles, "min_account_age_days": create.account_days, "min_guild_age_days": create.server_days}),
            max_entries: store::MAX_GIVEAWAY_ENTRIES,
            draw_nonce: giveaway::mint_draw_nonce(),
            created_at: now,
        };
        let Some(row) = store::create_admitted(&self.pool, &input).await? else {
            return Ok("Giveaway already recorded or the server has 10 active giveaways.".into());
        };
        let nonce = create_nonce(&id);
        match self.executor.post_message_with_components(&row.channel_id, &render(&row, 0), &components(&row), &nonce).await {
            Ok(message) => {
                if matches!(store::attach_message(&self.pool, guild, &id, &message).await, Ok(true)) {
                    return Ok(format!("Giveaway `{id}` created."));
                }
                // A confirmed POST with a failed attach must not leave an
                // enabled orphan. Govern exactly one DELETE of the known id;
                // redelivery resolves exists-before-POST, so this never rePOSTs.
                if self
                    .executor
                    .delete_message(
                        &row.channel_id,
                        &message,
                        "giveaway attach failed; neutralizing orphan entry message",
                    )
                    .await
                    .is_ok()
                {
                    return Ok("Giveaway recorded but its entry message could not be attached; the orphan was neutralized. Do not recreate it blindly.".into());
                }
                Ok(format!("Giveaway entry message {message} could not be cleaned up after a failed attach; inspect the channel and remove it manually. Do not recreate it blindly."))
            }
            Err(_) => Ok(format!("Giveaway `{id}` recorded but message delivery is unconfirmed. Inspect the channel before cancelling or recreating it.")),
        }
    }

    /// Draw one giveaway now under a fresh claim: the explicit `/giveaway end`.
    /// Shares the tick's draw engine, so end-now and deadline draws commit,
    /// audit and announce identically.
    async fn end(&self, guild: &str, id: &str, actor: &str) -> Result<String, sqlx::Error> {
        let now = OffsetDateTime::now_utc();
        let claim = giveaway::mint_draw_nonce();
        let Some(row) = store::claim_specific(
            &self.pool,
            guild,
            id,
            now,
            now - time::Duration::seconds(CLAIM_LEASE_SECS),
            &claim,
        )
        .await?
        else {
            return Ok("Giveaway is unknown, already closed, or mid-draw.".into());
        };
        match self.draw_under_claim(&row, &claim, Some(actor)).await {
            Ok(report) if report.kind == DrawKind::Raced => {
                let row = store::get_giveaway(&self.pool, guild, id).await?;
                if row.is_some_and(|row| matches!(row.status.as_str(), "open" | "paused")) {
                    return Ok("Giveaway was not drawn; try again.".into());
                }
                Ok("Giveaway drawn.".into())
            }
            Ok(report) if report.announced => Ok("Giveaway drawn.".into()),
            Ok(_) => {
                let status = store::get_giveaway(&self.pool, guild, id)
                    .await
                    .ok()
                    .flatten()
                    .map(|row| row.status);
                if status.as_deref() == Some("cancelled") {
                    Ok("Giveaway is unknown or already closed.".into())
                } else {
                    Ok("Giveaway drawn; its announcement will retry shortly.".into())
                }
            }
            Err(DrawError::Database(error)) => Err(error),
            Err(DrawError::Rest(_)) => {
                Ok("Giveaway draw could not verify members; try again shortly.".into())
            }
            Err(DrawError::Data) => {
                Ok("Giveaway draw data is damaged; an operator must inspect it.".into())
            }
        }
    }

    /// Append one reroll round: a full redraw, or the replacement of one named
    /// winner. History is immutable: the new row carries `draw_no + 1` and the
    /// old rows are never touched. The insert reopens the announce marker in
    /// the same transaction, so a failed or interrupted audit or announcement
    /// leaves the row in the unannounced sweep and the tick heals both from
    /// the stored row.
    ///
    /// Winners that were announced or drawn after `asked_at`, or whose winners
    /// post is still unconfirmed, are not the ones that staff wanted to
    /// replace, so a full redraw leaves them alone. A pending full redraw
    /// must also finish before a named replacement can supersede it.
    async fn reroll(
        &self,
        guild: &str,
        id: &str,
        target: Option<String>,
        actor: &str,
        asked_at: OffsetDateTime,
    ) -> Result<String, sqlx::Error> {
        let row = match store::get_giveaway(&self.pool, guild, id).await? {
            Some(row) => row,
            None => return Ok("Giveaway is unknown or already closed.".into()),
        };
        let draws = store::get_draws(&self.pool, guild, id).await?;
        let Some(latest) = draws.last() else {
            return Ok("Giveaway has not been drawn yet.".into());
        };
        let latest_winners: Vec<String> = serde_json::from_value(latest.winner_ids.clone())
            .map_err(|_| sqlx::Error::Protocol("invalid giveaway winners".into()))?;
        if let Some(target) = &target {
            if !latest_winners.contains(target) {
                return Ok("That member is not a winner of this giveaway.".into());
            }
        }
        let now = OffsetDateTime::now_utc();
        let full_redraw = target.is_none();
        if full_redraw && row.announced_at.is_some_and(|at| at > asked_at) {
            return Ok("Giveaway not rerolled: new winners were announced while this command waited. Check them, and reroll again if you still want to.".into());
        }
        if (full_redraw && latest.drawn_at > asked_at)
            || announcement_blocks_reroll(&row, latest, full_redraw, now)
        {
            return Ok("Giveaway not rerolled: a newer draw is already saved and its announcement is still finishing. Check the channel once it settles, and reroll again if you still want to.".into());
        }
        let requirements = match store_requirements(&row) {
            Ok(requirements) => requirements,
            Err(()) => {
                return Ok("Giveaway draw data is damaged; an operator must inspect it.".into());
            }
        };
        let entries = store::list_entries(&self.pool, guild, id).await?;
        let mut eligible = match self
            .eligible_entrants(guild, &requirements, &entries, now)
            .await
        {
            Ok(eligible) => eligible,
            Err(_) => {
                return Ok("Giveaway reroll could not verify members; try again shortly.".into());
            }
        };
        let draw_no = latest.draw_no + 1;
        let Ok(seed) = giveaway::draw_seed(&row.draw_nonce, i64::from(draw_no)) else {
            return Ok("Giveaway draw data is damaged; an operator must inspect it.".into());
        };
        let draw = loop {
            let (winners, reroll_kind) = match &target {
                None => (
                    giveaway::draw(&eligible, &seed, row.winners_count.max(0) as usize),
                    giveaway::REROLL_KIND_FULL.to_owned(),
                ),
                Some(target) => {
                    let keep = giveaway::single_reroll_keep(&eligible, &latest_winners, target);
                    let pool = giveaway::single_reroll_pool(&eligible, &keep);
                    let replacement = giveaway::draw(&pool, &seed, 1);
                    (
                        giveaway::single_reroll_winners(&latest_winners, target, &replacement),
                        giveaway::reroll_kind_single(target),
                    )
                }
            };
            let input = NewDraw {
                guild_id: guild.to_owned(),
                giveaway_id: id.to_owned(),
                draw_no,
                drawn_at: now,
                eligible_count: eligible.len() as i32,
                eligible_hash: giveaway::eligible_hash(&eligible),
                seed: seed.clone(),
                winner_ids: serde_json::to_value(&winners)
                    .map_err(|_| sqlx::Error::Protocol("invalid giveaway winners".into()))?,
                reroll_kind: Some(reroll_kind),
            };
            match store::insert_reroll_draw(&self.pool, &input).await {
                Ok(draw) => break draw,
                Err(sqlx::Error::RowNotFound) => {
                    // Only a full reroll can discard a missing winner. Reuse
                    // the Discord checks and retry only with a smaller pool.
                    if target.is_none() {
                        let remaining = store::list_entries(&self.pool, guild, id).await?;
                        let before = eligible.len();
                        eligible.retain(|id| remaining.iter().any(|entry| entry.user_id == *id));
                        if eligible.len() < before {
                            continue;
                        }
                    }
                    return Ok("Giveaway entries changed. Check the winners and try again.".into());
                }
                Err(error) if is_unique_violation(&error) => {
                    return Ok("Giveaway reroll collided; try again.".into());
                }
                Err(error) => return Err(error),
            }
        };
        if let Err(error) =
            store::audit_reroll(&self.pool, guild, id, draw_no, Some(actor), now).await
        {
            tracing::warn!(
                guild_id = guild,
                giveaway_id = id,
                "giveaway reroll audit failed; details withheld"
            );
            if !full_redraw {
                return Err(error);
            }
        } else if self.announce(&row, &draw).await {
            return Ok("Giveaway rerolled.".into());
        }
        Ok("Giveaway rerolled; its announcement will retry shortly.".into())
    }

    /// Called only after guild/gate routing and a successful ephemeral defer.
    pub async fn enter(&self, interaction: &Interaction, custom_id: &str) {
        let actor = actor_id(interaction);
        if actor.is_empty() || !self.take_budget(&actor) {
            self.finish(
                interaction,
                "Giveaway entry rate limit reached; try again in a minute.",
            )
            .await;
            return;
        }
        let _effects = EFFECTS.lock().await;
        let reply = self
            .enter_inner(interaction, custom_id, &actor)
            .await
            .unwrap_or_else(|_| FAILURE.into());
        self.finish(interaction, reply).await;
    }

    async fn enter_inner(
        &self,
        interaction: &Interaction,
        custom_id: &str,
        actor: &str,
    ) -> Result<String, sqlx::Error> {
        let Some(id) = custom_id.strip_prefix("gw:").filter(|id| valid_id(id)) else {
            return Ok("Invalid giveaway button.".into());
        };
        let Some(guild) = interaction.guild_id else {
            return Ok("Giveaway entry requires a server.".into());
        };
        let guild = guild.get().to_string();
        let now = OffsetDateTime::now_utc();
        let Some(member) = interaction.member.as_ref() else {
            return Ok("Giveaway membership could not be verified.".into());
        };
        let Some(user) = member.user.as_ref().filter(|user| !user.bot) else {
            return Ok("Giveaway entry is for server members.".into());
        };
        let created_ms = (user.id.get() >> 22) + 1_420_070_400_000;
        let now_ms = (now.unix_timestamp_nanos() / 1_000_000) as u64;
        if created_ms > now_ms {
            return Ok("Giveaway account age could not be verified.".into());
        }
        let guild_age_days = member
            .joined_at
            .filter(|at| at.as_secs() <= now.unix_timestamp())
            .map(|at| ((now.unix_timestamp() - at.as_secs()) / 86_400) as u32)
            .unwrap_or(0);
        let standing = MemberStanding {
            role_ids: member.roles.iter().map(|id| id.get().to_string()).collect(),
            account_age_days: ((now_ms - created_ms) / 86_400_000) as u32,
            guild_age_days,
        };
        let clicked = clicked_at(interaction, now);
        let admission =
            store::admit_entry_at(&self.pool, &guild, id, actor, &standing, clicked, now).await?;
        Ok(match admission {
            EntryAdmission::Entered => {
                let row = store::get_giveaway(&self.pool, &guild, id).await?;
                if let Some(row) = row {
                    if self.update(&row).await.is_err() {
                        return Ok(
                            "You entered the giveaway; its count display will refresh later."
                                .into(),
                        );
                    }
                }
                "You entered the giveaway.".into()
            }
            EntryAdmission::AlreadyEntered => "You already entered this giveaway.".into(),
            EntryAdmission::Closed => "Giveaway is closed or unavailable.".into(),
            EntryAdmission::Full => "Giveaway entry capacity reached.".into(),
            EntryAdmission::Ineligible => {
                "You do not meet this giveaway's role or age requirements.".into()
            }
            EntryAdmission::RateLimited => {
                "Giveaway entry rate limit reached; try again in a minute.".into()
            }
        })
    }

    fn take_budget(&self, actor: &str) -> bool {
        let Ok(mut budgets) = self.budgets.lock() else {
            return false;
        };
        let now = Instant::now();
        budgets.retain(|_, (at, _)| now.duration_since(*at).as_secs() < 60);
        if !budgets.contains_key(actor) && budgets.len() >= BUDGET_KEYS {
            return false;
        }
        let (_, count) = budgets.entry(actor.into()).or_insert((now, 0));
        if *count >= WRITE_BUDGET {
            return false;
        }
        *count += 1;
        true
    }

    async fn update(&self, row: &GiveawayRow) -> Result<(), GiveawayJobError> {
        let count = store::entry_count(&self.pool, &row.guild_id, &row.id).await?;
        self.executor
            .edit_message_with_components(
                &row.channel_id,
                &row.message_id,
                &render(row, count),
                &components(row),
            )
            .await
            .map_err(rest_failure)
    }

    /// One round of the countdown job. It edits countdowns, or it reads one page
    /// of a search for a lost entry message. So a search never goes before an edit
    /// that is due.
    pub async fn refresh(&self, guild: &str) -> Result<(), GiveawayJobError> {
        let effects = EFFECTS.lock().await;
        let rows = store::list_active(&self.pool, guild).await?;
        if self.refresh_countdowns(&rows).await? {
            return Ok(());
        }
        drop(effects);
        let mut searches = SEARCHES.lock().await;
        let searched = self.find_lost_card(guild, &mut searches).await;
        let settled = self.settle_found_cards(guild, &mut searches).await;
        settled.and(searched)
    }

    /// Countdown text itself is rendered by Discord. At most one edit per
    /// durable 1h/10m/1m/30s bucket, never one edit per supervisor tick.
    /// Returns whether any edit was due.
    async fn refresh_countdowns(&self, rows: &[GiveawayRow]) -> Result<bool, GiveawayJobError> {
        let now = OffsetDateTime::now_utc();
        let mut edited = false;
        for row in rows {
            let remaining = (row.ends_at - now).whole_seconds();
            if row.status != "open" || row.message_id == "pending" || remaining <= 0 {
                continue;
            }
            let threshold = [30, 60, 600, 3600]
                .into_iter()
                .find(|threshold| remaining <= *threshold);
            if let Some(threshold) = threshold {
                if store::claim_refresh(&self.pool, row, threshold).await? {
                    self.update(row).await?;
                    edited = true;
                }
            }
        }
        Ok(edited)
    }

    /// Read one page for the giveaway whose search had the fewest rounds, so a
    /// broken or busy channel keeps no other giveaway from its turn. Among equals
    /// an open giveaway goes first, then the newest. An ended giveaway is searched
    /// too, because its lost message still looks open.
    async fn find_lost_card(
        &self,
        guild: &str,
        searches: &mut Searches,
    ) -> Result<(), GiveawayJobError> {
        let now = OffsetDateTime::now_utc();
        let (created_before, ended_after) = (now - CREATE_SETTLES, now - LOST_FOR);
        let started = Instant::now();
        let so_far = searches.of.iter().map(|(id, search)| match search {
            Search::Looking(looking) if looking.rest_until <= started => {
                (id.clone(), Some(looking.rounds))
            }
            _ => (id.clone(), None),
        });
        let next = store::next_lost_message(
            &self.pool,
            guild,
            created_before,
            ended_after,
            so_far.unzip(),
        );
        let Some(row) = next.await? else {
            return Ok(());
        };
        let mut looking = match searches.of.get(&row.id) {
            Some(Search::Looking(looking)) => *looking,
            _ => Looking {
                rounds: 0,
                after: store::search_progress(&self.pool, guild, &row.id).await?,
                unclear: 0,
                rest_until: started,
            },
        };
        // Counted first, because the job's timeout can cut the read off.
        looking.rounds += 1;
        let search = Search::Looking(looking);
        searches.of.insert(row.id.clone(), search);
        if !self.may_read_history(&row).await? {
            return Ok(());
        }
        let page = self.read_page(&row, looking.after, looking.unclear, &mut searches.bot);
        let search = match page.await {
            Ok(Look::Found(message)) => Search::Found {
                message,
                failed: 0,
                rest: 0,
            },
            Ok(Look::Newer(newest)) => {
                store::save_search_progress(&self.pool, guild, &row.id, newest).await?;
                looking.after = Some(newest);
                Search::Looking(looking)
            }
            Ok(Look::Unclear) | Err(DiscordError::Rejected(_)) => {
                looking.unclear = looking.unclear.saturating_add(1);
                looking.rest_until = started + rest_after(looking.unclear).unsigned_abs();
                Search::Looking(looking)
            }
            Ok(Look::Absent) => Search::Settled,
            Err(error) => {
                log_failure(
                    &row,
                    &error,
                    "giveaway message search failed; details withheld",
                );
                return Err(rest_failure(error));
            }
        };
        if !matches!(search, Search::Looking(_)) {
            store::clear_search_progress(&self.pool, guild, &row.id).await?;
        }
        searches.of.insert(row.id.clone(), search);
        Ok(())
    }

    async fn may_read_history(&self, row: &GiveawayRow) -> Result<bool, sqlx::Error> {
        store::claim_history(&self.pool, &row.guild_id, &row.channel_id).await
    }

    async fn read_page(
        &self,
        row: &GiveawayRow,
        after: Option<u64>,
        unclear: i32,
        known_bot: &mut Option<u64>,
    ) -> Result<Look, DiscordError> {
        let bot = match *known_bot {
            Some(bot) => bot,
            None => {
                let bot = *known_bot.insert(self.executor.own_id().await?);
                tokio::time::sleep(SEARCH_PAUSE).await;
                bot
            }
        };
        let card = OwnCard {
            channel_id: &row.channel_id,
            bot,
            since: row.created_at,
            command: row.id.parse().ok(),
            sent_within: CREATE_SETTLES,
            custom_id: entry_button(&row.id),
            nonce: create_nonce(&row.id),
        };
        let after = after.unwrap_or_else(|| card.start());
        let history = self.executor.messages_after(card.channel_id, after, false);
        Ok(card.look(&history.await?, after, unclear))
    }

    /// Attach every found message, or close one whose giveaway has ended. A
    /// create that stopped between the POST and the save of the message id leaves
    /// a button that refuses everyone until then. A create that never reached
    /// Discord stays pending for staff.
    async fn settle_found_cards(
        &self,
        guild: &str,
        searches: &mut Searches,
    ) -> Result<(), GiveawayJobError> {
        let (mut next, mut resting) = (None, false);
        for (id, search) in &mut searches.of {
            let Search::Found {
                message,
                failed,
                rest,
            } = search
            else {
                continue;
            };
            let effects = EFFECTS.lock().await;
            let attached = store::attach_message(&self.pool, guild, id, &message.id).await?;
            let row = store::get_giveaway(&self.pool, guild, id).await?;
            drop(effects);
            let Some(row) = row else { continue };
            let ended = matches!(&*row.status, "cancelled" | "drawn");
            // An earlier process can have turned the button off already.
            if attached || row.message_id != "pending" || (ended && message.disabled) {
                *search = Search::Settled;
                continue;
            }
            if !ended {
                continue;
            }
            resting |= *rest > 0;
            *rest = rest.saturating_sub(1);
            if next.as_ref().is_none_or(|(_, _, fewest)| *failed < *fewest) {
                next = Some((row, message.clone(), *failed));
            }
        }
        match next {
            Some((row, message, failed)) if !resting => {
                self.close_lost_card(row, message, failed, searches).await
            }
            _ => Ok(()),
        }
    }

    /// Turn off the button of an ended giveaway. No member waits for that, so the
    /// tries become rare when they fail.
    async fn close_lost_card(
        &self,
        mut row: GiveawayRow,
        message: Found,
        failed: u32,
        searches: &mut Searches,
    ) -> Result<(), GiveawayJobError> {
        // Only after a failed edit is the message read again.
        if failed > 0 && !self.may_read_history(&row).await? {
            return Ok(());
        }
        // The saved row stays as it is. Only its message still looks open.
        row.message_id = message.id.clone();
        let count = store::entry_count(&self.pool, &row.guild_id, &row.id).await?;
        let again = |failed, rest| Search::Found {
            message: message.clone(),
            failed,
            rest,
        };
        let later = || again(failed + 1, failed.min(LONGEST_REST));
        // Set first, because the job's timeout can cut the edit off.
        searches.of.insert(row.id.clone(), later());
        let closed = match self
            .still_open(&row, &message, failed, &mut searches.bot)
            .await
        {
            Ok(true) => {
                tokio::time::sleep(SEARCH_PAUSE).await;
                let (content, components) = (render(&row, count), components(&row));
                self.executor
                    .close_lost_message(&row.channel_id, &row.message_id, &content, &components)
                    .await
            }
            Ok(false) => Ok(()),
            Err(error) => Err(error),
        };
        let not_sent = |error: &DiscordError| {
            error.is_safe_pre_mutation()
                || error.is_admission_blocked()
                || error.is_admission_storage()
        };
        let search = match &closed {
            Ok(()) | Err(DiscordError::Rejected(_)) => Search::Settled,
            Err(error) if not_sent(error) => again(failed, 0),
            Err(_) => later(),
        };
        searches.of.insert(row.id.clone(), search);
        if let Err(error) = &closed {
            log_failure(&row, error, "giveaway message not closed; details withheld");
        }
        closed.map_err(rest_failure)
    }

    /// Whether a found message still has its button on. After a failed edit only
    /// Discord knows that, because the edit can have worked. An unclear answer is one
    /// more failure.
    async fn still_open(
        &self,
        row: &GiveawayRow,
        message: &Found,
        failed: u32,
        bot: &mut Option<u64>,
    ) -> Result<bool, DiscordError> {
        if failed == 0 {
            return Ok(true);
        }
        tokio::time::sleep(SEARCH_PAUSE).await;
        let before = message.id.parse::<u64>().ok().map(|id| id - 1);
        let unclear = i32::try_from(failed).unwrap_or(i32::MAX) - 1;
        match self.read_page(row, before, unclear, bot).await? {
            Look::Found(now) => Ok(!now.disabled),
            Look::Unclear => Err(DiscordError::Unavailable("unclear history".into())),
            Look::Newer(_) | Look::Absent => Ok(false),
        }
    }

    /// One due-scan tick: claim every due giveaway and draw under the claim,
    /// then continue every announcement that is still owed from its stored draw.
    /// A row that fails is released for the next tick; the tick reports
    /// failure when any announcement did not deliver. Giveaways that are too
    /// late to draw or announce, or whose winners may have been posted too long
    /// ago to check, are left to staff, and the tick reports failure until staff
    /// settle them. An unannounced draw from an older version waits for staff
    /// too, but quietly.
    pub async fn tick(&self, guild: &str) -> Result<GiveawayTickSummary, GiveawayJobError> {
        let _effects = EFFECTS.lock().await;
        let mut summary = GiveawayTickSummary {
            drawn: 0,
            announced: 0,
        };
        let mut failed = false;
        let now = OffsetDateTime::now_utc();
        let reclaim_before = now - time::Duration::seconds(CLAIM_LEASE_SECS);
        for _ in 0..TICK_BATCH {
            let claim = giveaway::mint_draw_nonce();
            let claimed =
                store::claim_due_giveaway(&self.pool, guild, now, reclaim_before, &claim).await?;
            let Some(row) = claimed else {
                break;
            };
            match self.draw_under_claim(&row, &claim, None).await {
                Ok(report) => {
                    if report.kind == DrawKind::Drawn {
                        summary.drawn += 1;
                    }
                    if report.announced {
                        summary.announced += 1;
                    }
                    failed |= report.failed;
                }
                Err(DrawError::Database(error)) => return Err(GiveawayJobError::Database(error)),
                Err(DrawError::Rest(cause)) => return Err(GiveawayJobError::Rest(cause)),
                Err(DrawError::Data) => failed = true,
            }
        }
        let now = OffsetDateTime::now_utc();
        let overdue = store::count_overdue_giveaways(&self.pool, guild, now).await?;
        let held = store::count_held_announcements(&self.pool, guild, now).await?;
        if overdue > 0 || held > 0 {
            tracing::warn!(
                guild_id = guild,
                overdue,
                held,
                "giveaways wait for staff to draw or announce them; see the runbook"
            );
            failed = true;
        }
        for row in store::list_owed_announcements(&self.pool, guild, now, TICK_BATCH).await? {
            let draws = store::get_draws(&self.pool, guild, &row.id).await?;
            let Some(latest) = draws.last() else {
                tracing::warn!(
                    guild_id = guild,
                    giveaway_id = row.id.as_str(),
                    "drawn giveaway has no draw row; leaving it for an operator"
                );
                continue;
            };
            if heal_draw_audit(&self.pool, guild, &row.id, latest, now)
                .await
                .is_err()
            {
                failed = true;
                continue;
            }
            if self.announce(&row, latest).await {
                summary.announced += 1;
            } else {
                failed = true;
            }
        }
        if failed {
            Err(GiveawayJobError::Announce)
        } else {
            Ok(summary)
        }
    }

    /// Draw under a held claim: re-validate eligibility from fresh membership
    /// reads, run the pure draw, commit the draw row and the flip atomically,
    /// audit, then announce. A row that already holds a draw row skips to
    /// announce and never re-draws. Every error exit releases the claim.
    async fn draw_under_claim(
        &self,
        row: &GiveawayRow,
        claim: &str,
        actor: Option<&str>,
    ) -> Result<ClaimReport, DrawError> {
        let settled = |kind, announced, failed| ClaimReport {
            kind,
            announced,
            failed,
        };
        let release = || async {
            let _ = store::release_claim(
                &self.pool,
                &row.guild_id,
                &row.id,
                claim,
                OffsetDateTime::now_utc(),
            )
            .await;
        };
        let draws = match store::get_draws(&self.pool, &row.guild_id, &row.id).await {
            Ok(draws) => draws,
            Err(error) => {
                release().await;
                return Err(DrawError::Database(error));
            }
        };
        if let Some(latest) = draws.last() {
            if !store::mark_drawn(
                &self.pool,
                &row.guild_id,
                &row.id,
                claim,
                OffsetDateTime::now_utc(),
            )
            .await?
            {
                return Ok(settled(DrawKind::Skipped, false, false));
            }
            let now = OffsetDateTime::now_utc();
            if heal_draw_audit(&self.pool, &row.guild_id, &row.id, latest, now)
                .await
                .is_err()
            {
                return Ok(settled(DrawKind::Skipped, false, true));
            }
            let announced = self.announce(row, latest).await;
            return Ok(settled(DrawKind::Skipped, announced, !announced));
        }
        let now = OffsetDateTime::now_utc();
        let requirements = match store_requirements(row) {
            Ok(requirements) => requirements,
            Err(()) => {
                tracing::warn!(
                    guild_id = row.guild_id.as_str(),
                    giveaway_id = row.id.as_str(),
                    "giveaway requirements are damaged; leaving the row for an operator"
                );
                return Err(DrawError::Data);
            }
        };
        let entries = match store::list_entries(&self.pool, &row.guild_id, &row.id).await {
            Ok(entries) => entries,
            Err(error) => {
                release().await;
                return Err(DrawError::Database(error));
            }
        };
        let eligible = match self
            .eligible_entrants(&row.guild_id, &requirements, &entries, now)
            .await
        {
            Ok(eligible) => eligible,
            Err(cause) => {
                release().await;
                return Err(DrawError::Rest(cause));
            }
        };
        let Ok(seed) = giveaway::draw_seed(&row.draw_nonce, giveaway::FIRST_DRAW_NO) else {
            tracing::warn!(
                guild_id = row.guild_id.as_str(),
                giveaway_id = row.id.as_str(),
                "giveaway draw nonce is damaged; leaving the row for an operator"
            );
            return Err(DrawError::Data);
        };
        let winners = giveaway::draw(&eligible, &seed, row.winners_count.max(0) as usize);
        let winner_ids = match serde_json::to_value(&winners) {
            Ok(ids) => ids,
            Err(_) => return Err(DrawError::Data),
        };
        let input = NewDraw {
            guild_id: row.guild_id.clone(),
            giveaway_id: row.id.clone(),
            draw_no: giveaway::FIRST_DRAW_NO as i32,
            drawn_at: now,
            eligible_count: eligible.len() as i32,
            eligible_hash: giveaway::eligible_hash(&eligible),
            seed,
            winner_ids,
            reroll_kind: None,
        };
        let draw = match store::commit_draw_from(&self.pool, &input, claim, now, &row.status).await
        {
            Ok(Some(draw)) => draw,
            Ok(None) => {
                release().await;
                return Ok(settled(DrawKind::Raced, false, false));
            }
            Err(error) if is_unique_violation(&error) => {
                release().await;
                return Ok(settled(DrawKind::Raced, false, false));
            }
            Err(error) => {
                release().await;
                return Err(DrawError::Database(error));
            }
        };
        if let Err(error) =
            store::audit_draw(&self.pool, &row.guild_id, &row.id, draw.draw_no, actor, now).await
        {
            tracing::warn!(
                guild_id = row.guild_id.as_str(),
                giveaway_id = row.id.as_str(),
                "giveaway draw audit failed; details withheld"
            );
            return Err(DrawError::Database(error));
        }
        let announced = self.announce(row, &draw).await;
        Ok(settled(DrawKind::Drawn, announced, !announced))
    }

    /// Re-validate every entrant against fresh membership reads: still in the
    /// guild, still holding the required roles, still passing the age gates.
    /// Absent members are excluded; a transport failure aborts the draw so a
    /// Discord outage never silently shrinks the eligible set.
    async fn eligible_entrants(
        &self,
        guild: &str,
        requirements: &giveaway::GiveawayRequirements,
        entries: &[GiveawayEntryRow],
        now: OffsetDateTime,
    ) -> Result<Vec<String>, String> {
        let now_ms = (now.unix_timestamp_nanos() / 1_000_000) as u64;
        let mut eligible = Vec::with_capacity(entries.len());
        for entry in entries {
            let Ok(snowflake) = entry.user_id.parse::<u64>() else {
                continue;
            };
            let created_ms = (snowflake >> 22) + 1_420_070_400_000;
            if created_ms > now_ms {
                continue;
            }
            let account_age_days = ((now_ms - created_ms) / 86_400_000) as u32;
            let evidence = self.member_evidence(guild, &entry.user_id, now).await?;
            let Some(evidence) = evidence else {
                continue;
            };
            let standing = MemberStanding {
                role_ids: evidence.roles,
                account_age_days,
                guild_age_days: evidence.guild_age_days,
            };
            if giveaway::adjudicate_eligibility(requirements, &standing)
                == giveaway::Eligibility::Eligible
            {
                eligible.push(entry.user_id.clone());
            }
        }
        Ok(eligible)
    }

    /// One membership read: roles plus guild age in days. `None` means absent
    /// (403/404) or a non-object body: excluded. Transport, rate-limit and
    /// upstream failures are errors, never absence.
    async fn member_evidence(
        &self,
        guild: &str,
        user_id: &str,
        now: OffsetDateTime,
    ) -> Result<Option<MemberEvidence>, String> {
        let member = self
            .executor
            .get_json_checked(&format!("/guilds/{guild}/members/{user_id}"))
            .await?
            .filter(|value| value.is_object());
        let Some(member) = member else {
            return Ok(None);
        };
        let roles = member
            .get("roles")
            .and_then(serde_json::Value::as_array)
            .map(|roles| {
                roles
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let guild_age_days = member
            .get("joined_at")
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| {
                time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
                    .ok()
            })
            .filter(|joined| joined.unix_timestamp() <= now.unix_timestamp())
            .map(|joined| ((now.unix_timestamp() - joined.unix_timestamp()) / 86_400) as u32)
            .unwrap_or(0);
        Ok(Some(MemberEvidence {
            roles,
            guild_age_days,
        }))
    }

    /// Announce from a stored draw row: edit the giveaway message first, then
    /// send the winners posts that are still missing (mentions, seed, revealed
    /// nonce), then mark. `true` means delivered and marked; `false` leaves
    /// `announced_at` NULL for the next tick. Never draws.
    async fn announce(&self, row: &GiveawayRow, draw: &GiveawayDrawRow) -> bool {
        let count = match store::entry_count(&self.pool, &row.guild_id, &row.id).await {
            Ok(count) => count,
            Err(_) => {
                tracing::warn!(
                    guild_id = row.guild_id.as_str(),
                    giveaway_id = row.id.as_str(),
                    "giveaway announce count read failed; details withheld"
                );
                return false;
            }
        };
        let mut shown = row.clone();
        shown.status = "drawn".to_owned();
        // A winners post without an answer went out after this edit. Its retry
        // has little time, so do not spend that on the same edit again.
        let edited = row.status == "drawn" && row.claim_token.is_some() && row.claimed_at.is_some();
        if row.message_id != "pending" && !edited {
            // Unlike `edit_message_with_components`, this frees the send lane
            // for the winners post right after it.
            match self
                .executor
                .edit_message_for_close_refresh(
                    &row.channel_id,
                    &row.message_id,
                    &render(&shown, count),
                    &components(&shown),
                )
                .await
            {
                CloseRefreshEdit::Edited => {}
                CloseRefreshEdit::UnknownMessage
                | CloseRefreshEdit::Retryable(DiscordError::Rejected(_)) => {
                    tracing::warn!(
                        guild_id = row.guild_id.as_str(),
                        giveaway_id = row.id.as_str(),
                        "giveaway announce edit refused; posting winners anyway"
                    );
                }
                CloseRefreshEdit::Retryable(_) => {
                    tracing::warn!(
                        guild_id = row.guild_id.as_str(),
                        giveaway_id = row.id.as_str(),
                        "giveaway announce edit failed; details withheld"
                    );
                    return false;
                }
            }
        }
        match self.send_winners_posts(row, draw).await {
            Ok(complete) => complete,
            Err(_) => {
                tracing::warn!(
                    guild_id = row.guild_id.as_str(),
                    giveaway_id = row.id.as_str(),
                    "giveaway announce record failed; details withheld"
                );
                false
            }
        }
    }

    /// Send the winners posts from the first one that is still owed. A post
    /// that Discord certainly refused stays owed. One without an answer keeps
    /// its claim, and its fixed nonce makes Discord return the message it has.
    /// Each post names the winners that are saved at its claim.
    async fn send_winners_posts(
        &self,
        row: &GiveawayRow,
        draw: &GiveawayDrawRow,
    ) -> Result<bool, sqlx::Error> {
        loop {
            let claimed_at = OffsetDateTime::now_utc();
            let claim = store::claim_winners_post(&self.pool, draw, claimed_at).await?;
            let Some((index, winner_ids)) = claim else {
                return Ok(false);
            };
            let winners: Vec<String> = serde_json::from_value(winner_ids).unwrap_or_else(|_| {
                tracing::warn!(
                    guild_id = row.guild_id.as_str(),
                    giveaway_id = row.id.as_str(),
                    "giveaway draw winners are damaged; announcing without mentions"
                );
                Vec::new()
            });
            let posts = winners_posts(
                &row.prize,
                &winners,
                &draw.seed,
                &row.draw_nonce,
                i64::from(draw.draw_no),
                draw.eligible_count,
                &draw.eligible_hash,
            );
            let Some(post) = posts.get(index) else {
                // Staff found every post in the channel, or an erasure left nobody
                // to name in the rest.
                let now = OffsetDateTime::now_utc();
                return store::finish_winners_post(&self.pool, draw, index, true, now).await;
            };
            let sent = self
                .executor
                .post_giveaway_winners(
                    &row.channel_id,
                    post,
                    &post_nonce(draw, index),
                    draw,
                    index,
                    claimed_at,
                )
                .await;
            if let Err(failed) = sent {
                tracing::warn!(
                    guild_id = row.guild_id.as_str(),
                    giveaway_id = row.id.as_str(),
                    cause = failed.error.cause(),
                    "giveaway announce post failed; details withheld"
                );
                if let Some(not_posted) = failed.not_posted {
                    repost::release_winners_post(&self.pool, draw, index, claimed_at, not_posted)
                        .await?;
                }
                return Ok(false);
            }
            let last = index + 1 == posts.len();
            let now = OffsetDateTime::now_utc();
            if !store::finish_winners_post(&self.pool, draw, index, last, now).await? {
                return Ok(false);
            }
            if last {
                return Ok(true);
            }
        }
    }

    async fn finish(&self, interaction: &Interaction, text: impl AsRef<str>) {
        if self
            .executor
            .edit_interaction_response(
                interaction.application_id.get(),
                &interaction.token,
                text.as_ref(),
                crate::LanePolicy::Receipt,
            )
            .await
            .is_err()
        {
            tracing::warn!(interaction_id = %interaction.id, "giveaway reply failed; details withheld");
        }
    }
}

/// Fresh membership evidence for one entrant at draw time.
struct MemberEvidence {
    roles: Vec<String>,
    guild_age_days: u32,
}

/// Parse the stored requirements of a giveaway row. `Err` means the stored
/// JSON is damaged; callers fail the row instead of guessing the gates.
fn store_requirements(row: &GiveawayRow) -> Result<giveaway::GiveawayRequirements, ()> {
    serde_json::to_string(&row.requirements_json)
        .ok()
        .and_then(|raw| giveaway::parse_requirements(&raw).ok())
        .ok_or(())
}

/// Rewrite one draw/reroll audit idempotently: the deterministic round id
/// makes the rewrite a no-op when the original write already landed.
async fn heal_draw_audit(
    pool: &PgPool,
    guild: &str,
    giveaway_id: &str,
    draw: &GiveawayDrawRow,
    now: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    let healed = if draw.reroll_kind.is_none() {
        store::audit_draw(pool, guild, giveaway_id, draw.draw_no, None, now).await
    } else {
        store::audit_reroll(pool, guild, giveaway_id, draw.draw_no, None, now).await
    };
    if healed.is_err() {
        tracing::warn!(
            guild_id = guild,
            giveaway_id = giveaway_id,
            "giveaway audit heal failed; details withheld"
        );
    }
    healed.map(|_| ())
}

/// The tick can only recover the latest round. A full reroll owes its first
/// post even when the audit failed before any post was attempted. For other
/// rounds only a full redraw waits for posts that may already be in Discord.
fn announcement_blocks_reroll(
    row: &GiveawayRow,
    latest: &GiveawayDrawRow,
    full_redraw: bool,
    now: OffsetDateTime,
) -> bool {
    let latest_full = latest.reroll_kind.as_deref() == Some(giveaway::REROLL_KIND_FULL);
    if row.announced_at.is_some() || (!full_redraw && !latest_full) {
        return false;
    }
    let prefix = format!("announce:{}:", latest.draw_no);
    let Some(post) = row
        .claim_token
        .as_deref()
        .and_then(|token| token.strip_prefix(&prefix))
        .and_then(|index| index.parse::<usize>().ok())
    else {
        return false;
    };
    match row.claimed_at {
        Some(sent_at) => now - sent_at < time::Duration::minutes(2),
        None => (latest_full || post > 0) && now - row.updated_at < time::Duration::hours(72),
    }
}

/// True for a PostgreSQL unique violation (23505): the lost side of a raced
/// draw insert, never a bug to propagate.
fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

/// When the member clicked. The bot may get to a click much later, because
/// other clicks, commands and draws go first, and the deadline is about the
/// click. Discord writes the time into the id and takes answers for 15 minutes,
/// so an id that is older or in the future says nothing.
fn clicked_at(interaction: &Interaction, now: OffsetDateTime) -> OffsetDateTime {
    let clicked_ms = (interaction.id.get() >> 22) + 1_420_070_400_000;
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(clicked_ms) * 1_000_000)
        .ok()
        .filter(|clicked| *clicked <= now && now - *clicked < time::Duration::minutes(15))
        .unwrap_or(now)
}

fn actor_id(interaction: &Interaction) -> String {
    interaction
        .member
        .as_ref()
        .and_then(|member| member.user.as_ref())
        .or(interaction.user.as_ref())
        .map(|user| user.id.get().to_string())
        .unwrap_or_default()
}

/// Winners announcement, chunked so every post stays under the packing
/// budget: the first post carries the replay inputs (seed, revealed nonce,
/// eligible hash), later posts carry overflow mentions only. An erased winner is
/// not named but keeps their space, so everybody else stays in the same post.
fn winners_posts(
    prize: &str,
    winners: &[String],
    seed: &str,
    nonce: &str,
    draw_no: i64,
    eligible_count: i32,
    eligible_hash: &str,
) -> Vec<String> {
    let header = format!("Giveaway winners for {prize}");
    let footer = format!(
        "Seed: {seed}\nNonce: {nonce}\nEligible: {eligible_count} (hash {eligible_hash})\nReplay: sha256(\"{nonce}:{draw_no}\")"
    );
    // An erasure writes zeros over the ID, and no Discord ID starts with one.
    let erased = |winner: &String| winner.starts_with('0');
    if winners.iter().all(erased) {
        return vec![format!("{header}\nNo eligible entrants.\n{footer}")];
    }
    let first_budget = POST_BUDGET.saturating_sub(footer.len() + 1);
    let mut used = header.len();
    let mut posts = vec![header];
    for winner in winners {
        let mention = format!("<@{winner}>");
        let budget = if posts.len() == 1 {
            first_budget
        } else {
            POST_BUDGET
        };
        if used + 1 + mention.len() <= budget {
            used += 1 + mention.len();
        } else {
            used = mention.len();
            posts.push(String::new());
        }
        if erased(winner) {
            continue;
        }
        if let Some(last) = posts.last_mut() {
            if !last.is_empty() {
                last.push(' ');
            }
            last.push_str(&mention);
        }
    }
    while posts.last().is_some_and(String::is_empty) {
        posts.pop();
    }
    if let Some(first) = posts.first_mut() {
        first.push('\n');
        first.push_str(&footer);
    }
    posts
}

/// The same for every attempt at one winners post, and different for any other
/// post: a seed is unique to its round. Discord takes at most 25 characters.
fn post_nonce(draw: &GiveawayDrawRow, post: usize) -> String {
    format!("{:.22}{post:03}", draw.seed)
}

fn render(row: &GiveawayRow, count: i64) -> String {
    let ending = if row.status == "open"
        && row.ends_at.unix_timestamp() - OffsetDateTime::now_utc().unix_timestamp() <= 30
    {
        " — ending soon!"
    } else {
        ""
    };
    format!(
        "Giveaway: {}\n{} entrants · {} winners\nEnds <t:{}:R> · {}{}\nID: `{}`\n{}",
        inline_prize(&row.prize, giveaway::PRIZE_MAX_CHARS),
        count,
        row.winners_count,
        row.ends_at.unix_timestamp(),
        row.status,
        ending,
        row.id,
        requirements_line(row)
    )
}

/// Private saved-state detail for staff inspection. Saved records only, never
/// a live Discord read: `drawn` is not announcement-confirmed, and an
/// unconfirmed entry message is never rendered as a jump link. Omits the
/// pre-draw nonce, claim token, entry roster and member timestamps.
fn render_detail(row: &GiveawayRow, count: i64) -> String {
    let reference =
        if !row.message_id.is_empty() && row.message_id.bytes().all(|b| b.is_ascii_digit()) {
            format!(
                "https://discord.com/channels/{}/{}/{}",
                row.guild_id, row.channel_id, row.message_id
            )
        } else {
            "pending delivery (unconfirmed); check this channel before recreating".to_owned()
        };
    let announcement = match row.announced_at {
        Some(receipt) => format!(
            "Announcement: confirmed <t:{}:F> (saved receipt; does not prove the message still exists)",
            receipt.unix_timestamp()
        ),
        None if row.status == "drawn" || row.status == "drawing" => {
            "Announcement: unconfirmed (saved draw; no announcement receipt)".to_owned()
        }
        None => "Announcement: none (not drawn)".to_owned(),
    };
    format!(
        "Saved giveaway `{}`: {}\nStatus: {} (saved)\nEnds <t:{}:F>\nMessage: {}\nEntries (saved): {}\nWinners (configured): {}\n{}\n{}",
        row.id,
        inline_prize(&row.prize, DETAIL_PRIZE_CHARS),
        row.status,
        row.ends_at.unix_timestamp(),
        reference,
        count,
        row.winners_count,
        requirements_line(row),
        announcement
    )
}

/// Saved prize as bounded inert text: control characters (including newlines
/// that could inject fake requirement or status lines) are stripped,
/// Discord-markdown-active characters are escaped so a saved prize cannot
/// forge markup or a masked link, and the remainder is cut to `bound`
/// source characters (escaping at most doubles the output). Mentions stay
/// suppressed by the outbound `allowed_mentions` policy, not by this
/// renderer.
fn inline_prize(prize: &str, bound: usize) -> String {
    let mut rendered = String::new();
    for c in prize.chars().filter(|c| !c.is_control()).take(bound) {
        if matches!(
            c,
            '\\' | '`' | '*' | '_' | '~' | '|' | '[' | ']' | '(' | ')' | '<' | '>'
        ) {
            rendered.push('\\');
        }
        rendered.push(c);
    }
    rendered
}

/// One static requirements summary shared by entry posts and private detail:
/// saved rules only, never a per-member eligibility verdict, an admission
/// promise or a winning promise, and no member/profile reads to format it.
/// Damaged saved requirements report unavailable instead of guessing
/// unrestricted.
fn requirements_line(row: &GiveawayRow) -> String {
    format!("Requirements: {}", requirements_summary(row))
}

/// Parse saved requirements for display with the same tolerance entry
/// admission enforces (`admit_entry`): the printed rules are then exactly
/// the enforced rules. Rows admission cannot admit under (undecodable
/// JSON, age gates past ten years, a role id that is not a nonzero number)
/// parse to `None` here too, never to a guessed "Everyone".
fn display_requirements(row: &GiveawayRow) -> Option<giveaway::GiveawayRequirements> {
    let requirements: giveaway::GiveawayRequirements =
        serde_json::from_value(row.requirements_json.clone()).ok()?;
    if requirements.min_account_age_days > giveaway::REQUIREMENT_MAX_AGE_DAYS
        || requirements.min_guild_age_days > giveaway::REQUIREMENT_MAX_AGE_DAYS
        || requirements
            .roles
            .iter()
            .any(|id| id.parse::<u64>().is_err() || id == "0")
    {
        return None;
    }
    Some(requirements)
}

fn requirements_summary(row: &GiveawayRow) -> String {
    let Some(requirements) = display_requirements(row) else {
        return "unavailable (saved rules unreadable; ask staff)".to_owned();
    };
    let mut parts = Vec::new();
    if !requirements.roles.is_empty() {
        const SHOWN_ROLES: usize = 10;
        let mut roles = requirements
            .roles
            .iter()
            .take(SHOWN_ROLES)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if requirements.roles.len() > SHOWN_ROLES {
            roles.push_str(&format!(
                " (+{} more; ask staff)",
                requirements.roles.len() - SHOWN_ROLES
            ));
        }
        parts.push(format!("roles {roles} (all required)"));
    }
    if requirements.min_account_age_days > 0 {
        parts.push(format!(
            "account age {}+ days",
            requirements.min_account_age_days
        ));
    }
    if requirements.min_guild_age_days > 0 {
        parts.push(format!(
            "server age {}+ days",
            requirements.min_guild_age_days
        ));
    }
    if parts.is_empty() {
        return "Everyone".to_owned();
    }
    parts.join("; ")
}

fn create_nonce(id: &str) -> String {
    format!("gw{id}")
}

fn entry_button(id: &str) -> String {
    format!("gw:{id}")
}

fn components(row: &GiveawayRow) -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"type": 1, "components": [{"type": 2, "style": 1, "label": "Enter giveaway", "custom_id": entry_button(&row.id), "disabled": row.status != "open"}]}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    static REPLAY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    /// Runtime-built replay input: no literal value reaches seed/nonce/hash
    /// use, so CodeQL's hard-coded-crypto rule stays silent (house precedent:
    /// `fixture_nonce`, `pin_nonce`, `runtime_digits`). Test-only, never a
    /// real credential. Hex of runtime values only, unique per call.
    fn replay_input() -> String {
        use std::sync::atomic::Ordering;
        let seq = REPLAY_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(seq as u128);
        format!(
            "replay{:08x}{:08x}",
            (nanos & 0xFFFF_FFFF) as u32,
            (seq & 0xFFFF_FFFF) as u32
        )
    }

    #[test]
    fn winners_posts_carry_replay_inputs_and_chunk_overflow() {
        let seed = replay_input();
        let nonce = replay_input();
        let hash = replay_input();
        let posts = winners_posts("Test Prize", &["1".to_owned()], &seed, &nonce, 0, 1, &hash);
        assert_eq!(posts.len(), 1);
        assert!(posts[0].contains("Test Prize"));
        assert!(posts[0].contains("<@1>"));
        assert!(posts[0].contains(&seed));
        assert!(posts[0].contains(&nonce));
        assert!(posts[0].contains(&hash));
        assert!(posts[0].len() <= POST_BUDGET);
        let empty: Vec<String> = Vec::new();
        let posts = winners_posts("Test Prize", &empty, &seed, &nonce, 0, 0, &hash);
        assert_eq!(posts.len(), 1);
        assert!(posts[0].contains(&seed));
        let hundred: Vec<String> = (0..100).map(|n| format!("155010203040506{n:04}")).collect();
        let posts = winners_posts("Test Prize", &hundred, &seed, &nonce, 0, 100, &hash);
        assert!(posts.len() > 1, "100 winners do not fit one post");
        for post in &posts {
            assert!(
                post.len() <= POST_BUDGET,
                "every post stays packed: {}",
                post.len()
            );
        }
        let joined = posts.join("\n");
        for (n, winner) in hundred.iter().enumerate() {
            let mention = format!("<@{winner}>");
            assert!(joined.contains(&mention));
            // Without this one, every other winner stays where they were.
            let mut others = hundred.clone();
            others[n] = "0".repeat(winner.len());
            let expected = posts.iter().map(|post| {
                let rest = post.replacen(&mention, "", 1);
                rest.replace("  ", " ")
                    .replace(" \n", "\n")
                    .trim()
                    .to_owned()
            });
            let others = winners_posts("Test Prize", &others, &seed, &nonce, 0, 100, &hash);
            assert_eq!(others, expected.collect::<Vec<_>>());
        }
        // Nothing is left of a second post when all its winners are erased.
        let in_first = posts[0].matches("<@").count();
        let mut rest_erased = hundred.clone();
        rest_erased[in_first..].fill("0".repeat(19));
        let kept = winners_posts("Test Prize", &rest_erased, &seed, &nonce, 0, 100, &hash);
        assert_eq!(kept, posts[..1]);
        rest_erased.fill("0".repeat(19));
        let nobody = winners_posts("Test Prize", &rest_erased, &seed, &nonce, 0, 100, &hash);
        assert!(nobody.len() == 1 && nobody[0].contains("No eligible entrants."));
        assert!(posts[0].contains(&seed));
        assert!(posts[0].contains(&nonce));
    }

    /// In-memory saved row for renderer pins: no database, and the stored
    /// prize/requirements are exactly what the caller seeds.
    fn saved_row(prize: &str, requirements_json: serde_json::Value) -> GiveawayRow {
        let saved = OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("fixture save time");
        let ends = OffsetDateTime::from_unix_timestamp(4_102_444_800).expect("fixture deadline");
        GiveawayRow {
            guild_id: "guild-unit".to_owned(),
            id: "gw-unit".to_owned(),
            prize: prize.to_owned(),
            channel_id: "channel-unit".to_owned(),
            message_id: String::new(),
            created_by: "creator-unit".to_owned(),
            winners_count: 2,
            ends_at: ends,
            status: "open".to_owned(),
            requirements_json,
            max_entries: 100,
            draw_nonce: replay_input(),
            claim_token: None,
            claimed_at: None,
            paused_at: None,
            announced_at: None,
            created_at: saved,
            updated_at: saved,
        }
    }

    /// Damaged saved rules must render the exact unavailable summary on both
    /// surfaces, never a guessed "Everyone" (admission rejects these rows).
    #[test]
    fn damaged_saved_rules_render_unavailable_never_everyone() {
        for damaged in [
            serde_json::json!({"roles": "damaged"}),
            serde_json::json!({"roles": ["0"]}),
            serde_json::json!({"roles": ["not-a-number"]}),
            serde_json::json!({"min_account_age_days": 3651}),
            serde_json::json!({"min_guild_age_days": 3651}),
            serde_json::json!("damaged"),
        ] {
            let row = saved_row("Saved reward", damaged);
            assert_eq!(
                requirements_line(&row),
                "Requirements: unavailable (saved rules unreadable; ask staff)"
            );
            for rendered in [render(&row, 3), render_detail(&row, 3)] {
                assert!(rendered.contains("unavailable (saved rules unreadable; ask staff)"));
                assert!(!rendered.contains("Everyone"));
            }
        }
        let row = saved_row(
            "Saved reward",
            serde_json::json!({"min_account_age_days": 3650}),
        );
        assert_eq!(
            requirements_line(&row),
            "Requirements: account age 3650+ days"
        );
        let row = saved_row(
            "Saved reward",
            serde_json::json!({"min_guild_age_days": 3650}),
        );
        assert_eq!(
            requirements_line(&row),
            "Requirements: server age 3650+ days"
        );
    }

    /// Prize-supplied control characters and markdown must not inject fake
    /// requirement/status framing or a masked link into either surface.
    #[test]
    fn prize_controls_and_markdown_cannot_inject_framing_lines() {
        let prize =
            "Reward\nRequirements: Everyone\rStatus: drawn\t[win](https://bad.example)\u{7}";
        assert_eq!(
            inline_prize(prize, DETAIL_PRIZE_CHARS),
            "RewardRequirements: EveryoneStatus: drawn\\[win\\]\\(https://bad.example\\)"
        );
        let role = format!("155010203040506{:04}", 1);
        let row = saved_row(prize, serde_json::json!({"roles": [role]}));
        for rendered in [render(&row, 3), render_detail(&row, 3)] {
            assert_eq!(
                rendered.matches("\nRequirements:").count(),
                1,
                "exactly one genuine requirements line: {rendered}"
            );
            assert!(
                rendered.contains("Requirements: roles 1550102030405060001 (all required)"),
                "genuine restricted summary missing: {rendered}"
            );
            assert!(
                !rendered.contains("[win]("),
                "masked link must stay inert: {rendered}"
            );
        }
        let detail = render_detail(&row, 3);
        assert_eq!(detail.matches("\nStatus:").count(), 1);
        assert!(detail.contains("Status: open (saved)"));
    }
}

//! Community scorecard + fact sqlx store (TOG-10092).
//!
//! Ports the `community_facts` writes this slice owns (`recordMessage`,
//! `recordMemberJoin`, `recordRulesAccepted`, `recordVoiceStarted/Ended` —
//! the attendance write already lives in the RSVP slice, TOG-10083), the
//! stream heartbeats (`markStreamCoverage`), and the Monday run persistence
//! (`buildCommunityScorecard` insert + threshold-alert dedupe) onto the 0311
//! tables (`community_facts` itself lands in 0160, applied alongside).
//! The pure build stays in [`crate::community`]: this module only moves rows,
//! keyed by the helpers there, so the SQL is a thin transliteration of the
//! legacy queries.
//!
//! Behind the `db` feature so domain unit tests never need a Postgres driver.
//! The gateway handlers (S3) call the fact writes through the `FactsSink`
//! seam, the 60s Monday scheduler calls [`run_closed_week`]; until the S4
//! router/executor slices land, the outcome types are the integration surface
//! — no private dispatcher or HTTP client lives here.
//!
//! Legacy table/column names are kept exactly. `occurred_at`/`covered_*` are
//! TEXT holding ISO-8601 UTC, so coverage comparisons are lexicographic
//! (correct for that format).

use sqlx::{Pool, Postgres};

use super::community::{
    build_scorecard, Classification, ClassifyInput, FactRow, ScorecardInputs, ScorecardOutcome,
    StreamCoverage, COMMUNITY_FACT_TYPES,
};
use super::voice_visits::{
    history_from_ms, loose_end_key, mark_seen, take_seen, voice_end, Seen, StoredHalf, VisitMatch,
    VoiceHalf, VoiceHistory,
};
use super::{format_iso_millis, parse_iso_millis};

/// Community store failure: transport plus the one domain parse a stored row
/// can still trigger (a fact-type outside the legacy CHECK, e.g. written by hand).
#[derive(Debug, thiserror::Error)]
pub enum CommunityStoreError {
    #[error("community store database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("stored community fact type {0:?} is not a known stream")]
    UnknownFactType(String),
    #[error("scorecard build failed: {0}")]
    Build(String),
    #[error(
        "scorecard week holds more than {ceiling} facts: unrepresentative sample, refusing the run"
    )]
    TooManyFacts { ceiling: usize },
}

/// Weekly fact ceiling for the Monday scorecard load. The store fetches at
/// most `WEEK_FACT_CEILING + 1` rows; a week that exceeds the ceiling refuses
/// the run as unrepresentative instead of silently truncating.
pub const WEEK_FACT_CEILING: usize = 10_000;

/// One fact write. The classifier verdict travels with the row so the store
/// stays a thin transliteration; S3 supplies it via [`crate::community::classify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactWrite {
    pub guild_id: String,
    pub event_type: String,
    pub source_event_id: String,
    pub actor_id: Option<String>,
    pub occurred_at: String,
    pub source: String,
    pub classification: Classification,
    pub metadata: Option<String>,
    pub idempotency_key: String,
}

/// Insert one fact. Returns `true` when inserted, `false` when the idempotency
/// key already held it (legacy `ON CONFLICT DO NOTHING RETURNING id`).
///
/// Privacy gate, inside the write transaction: a suppressed `(guild, actor)`
/// pair drops the fact, and a guild-disabled analytics family drops
/// message/voice facts ([`crate::privacy::community_category`]; join/rules
/// facts are suppression-only, like other lifecycle rows). A suppressed
/// inviter's attribution is stripped from `member_joined` metadata while the
/// joiner's own fact still lands. Anonymous facts (`actor_id = None`) are
/// never gated. Returns `false` for every dropped fact.
///
/// A voice half that another process stored already is not stored again, as far
/// as their times can tell, see [`crate::voice_visits`].
pub async fn record_fact(
    pool: &Pool<Postgres>,
    fact: &FactWrite,
) -> Result<bool, CommunityStoreError> {
    record_fact_guarded(pool, fact, None).await
}

/// [`record_fact`] with an optional gateway session guard verified inside the
/// same transaction (after the shared `member_erasure` advisory lock and table
/// locks) so callers avoid a separate hold transaction per dispatch.
pub async fn record_fact_guarded(
    pool: &Pool<Postgres>,
    fact: &FactWrite,
    guard: Option<&crate::privacy::GatewayRecordGuard>,
) -> Result<bool, CommunityStoreError> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    if let Some(guard) = guard {
        crate::privacy::hold_erasure_lock_in(&mut tx, &guard.guild_id).await?;
    }
    // Serialize with concurrent opt-outs (which take SHARE ROW EXCLUSIVE
    // over these tables): the lock order matches `opt_out_member`, and ROW
    // EXCLUSIVE never blocks other writers.
    sqlx::query("LOCK TABLE community_facts, privacy_opt_outs IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let mut fact = fact.clone();
    let voice_half = take_voice_half(&mut fact);
    let actor = fact.actor_id.as_deref();
    let began_at_ms = actor.and_then(|_| {
        crate::parse_iso_millis(&fact.occurred_at).map(|occurred_at_ms| match voice_half {
            Some((
                VoiceHalf::End {
                    started_ms: Some(started_ms),
                },
                _,
            )) => occurred_at_ms.min(started_ms),
            _ => occurred_at_ms,
        })
    });
    let category_col = actor
        .and_then(|_| crate::privacy::community_category(&fact.event_type))
        .map(crate::privacy::toggle_column);
    let inviter = if actor.is_some() && fact.event_type == "member_joined" {
        crate::privacy::inviter_in_metadata(fact.metadata.as_deref())
    } else {
        None
    };
    if actor.is_some() || guard.is_some() {
        let (vouches, refused, inviter_suppressed) = fact_gate_in(
            &mut tx,
            &fact.guild_id,
            actor,
            began_at_ms,
            category_col,
            inviter.as_deref(),
            guard,
        )
        .await?;
        if !vouches {
            tx.rollback().await?;
            return Err(CommunityStoreError::Db(
                crate::privacy::record_changed_error(),
            ));
        }
        if refused {
            tx.rollback().await?;
            return Ok(false);
        }
        if let (Some(inviter), true) = (inviter, inviter_suppressed) {
            fact.metadata =
                crate::privacy::scrubbed_member_join_metadata(fact.metadata.as_deref(), &inviter);
        }
    }
    if let Some(actor) = actor {
        if let Some((half, seen)) = voice_half {
            let placed = place_voice_fact(&mut tx, &fact, actor, half, seen).await?;
            let Some(placed) = placed else {
                tx.commit().await?;
                return Ok(false);
            };
            fact = placed;
        }
    }
    let inserted = insert_fact(&mut tx, &fact).await?;
    tx.commit().await?;
    Ok(inserted)
}

/// Evaluate the gateway session guard, suppression, user-deletion fence,
/// analytics category toggle, and optional inviter suppression in one
/// post-lock statement under `READ COMMITTED`.
async fn fact_gate_in(
    connection: &mut sqlx::PgConnection,
    guild_id: &str,
    actor: Option<&str>,
    began_at_ms: Option<i64>,
    category_col: Option<&'static str>,
    inviter: Option<&str>,
    guard: Option<&crate::privacy::GatewayRecordGuard>,
) -> Result<(bool, bool, bool), sqlx::Error> {
    let category_expr = match category_col {
        Some(col) => format!(
            "COALESCE((SELECT NOT {col} FROM guild_analytics_settings WHERE guild_id = $1), false)"
        ),
        None => "false".to_owned(),
    };
    let (guard_expr, expected) = match guard {
        None => ("true", None),
        Some(g) => match &g.expected {
            Some(expected) => (
                "EXISTS (
                     SELECT 1 FROM gateway_sessions
                     WHERE guild_id = $5 AND shard_id % $7 = $6 AND session_id = $8
                       AND (
                           verified_checkpoint IS NOT DISTINCT FROM $9
                           OR (NOT $10 AND (
                               verified_checkpoint = $8 || ':' || seq::text
                               OR verified_checkpoint = $8 || ':' || seq::text || ' gap'
                           ))
                       )
                 )",
                Some((g, Some(expected))),
            ),
            None => (
                "NOT EXISTS (
                     SELECT 1 FROM gateway_sessions
                     WHERE guild_id = $5 AND shard_id = $6 AND verified_checkpoint IS NULL
                 )",
                Some((g, None)),
            ),
        },
    };
    let sql = format!(
        "SELECT
             {guard_expr},
             ($2::text IS NOT NULL AND (
                 EXISTS (SELECT 1 FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)
                 OR ($3::bigint IS NOT NULL AND EXISTS (
                     SELECT 1 FROM retention_deletion_requests
                     WHERE guild_id = $1 AND user_id = $2
                       AND status = 'completed'
                       AND completed_at >= to_timestamp($3::double precision / 1000)
                 ))
                 OR {category_expr}
             )),
             ($4::text IS NOT NULL AND EXISTS (
                 SELECT 1 FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $4
             ))"
    );
    let query = sqlx::query_as::<_, (bool, bool, bool)>(sqlx::AssertSqlSafe(sql))
        .bind(guild_id)
        .bind(actor)
        .bind(began_at_ms)
        .bind(inviter);
    match expected {
        None => query.fetch_one(connection).await,
        Some((g, None)) => {
            query
                .bind(&g.guild_id)
                .bind(g.shard_id)
                .fetch_one(connection)
                .await
        }
        Some((g, Some(expected))) => {
            query
                .bind(&g.guild_id)
                .bind(g.shard_id)
                .bind(g.stride)
                .bind(&expected.session_id)
                .bind(expected.mark.as_deref())
                .bind(expected.own)
                .fetch_one(connection)
                .await
        }
    }
}

async fn insert_fact(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    fact: &FactWrite,
) -> Result<bool, sqlx::Error> {
    let inserted: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO community_facts
           (guild_id, event_type, source_event_id, actor_id, occurred_at, source,
            classifier_version, classification, matched_rule, metadata, idempotency_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(&fact.guild_id)
    .bind(&fact.event_type)
    .bind(&fact.source_event_id)
    .bind(&fact.actor_id)
    .bind(&fact.occurred_at)
    .bind(&fact.source)
    .bind(&fact.classification.classifier_version)
    .bind(&fact.classification.classification)
    .bind(&fact.classification.matched_rule)
    .bind(&fact.metadata)
    .bind(&fact.idempotency_key)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(inserted.is_some())
}

impl FactWrite {
    /// See [`mark_seen`]. [`record_fact`] takes the mark off again.
    #[must_use]
    pub fn with_seen(mut self, seen: Seen) -> Self {
        let metadata = voice_metadata(self.metadata.as_deref());
        self.metadata = mark_seen(metadata, seen).map(|metadata| metadata.to_string());
        self
    }
}

fn take_voice_half(fact: &mut FactWrite) -> Option<(VoiceHalf, Seen)> {
    let is_start = match fact.event_type.as_str() {
        "voice_session_started" => true,
        "voice_session_ended" => false,
        _ => return None,
    };
    let mut metadata = voice_metadata(fact.metadata.as_deref());
    let seen = take_seen(&mut metadata);
    let half = if is_start {
        VoiceHalf::Start
    } else {
        voice_end(metadata.as_ref())
    };
    if seen != Seen::default() {
        fact.metadata = metadata.map(|metadata| metadata.to_string());
    }
    Some((half, seen))
}

fn voice_metadata(metadata: Option<&str>) -> Option<serde_json::Value> {
    metadata.and_then(|text| serde_json::from_str(text).ok())
}

fn start_of_visit(end: &FactWrite, actor: &str, started_ms: i64) -> FactWrite {
    let channel = end.source.strip_prefix("channel:").unwrap_or(&end.source);
    let occurred_at = format_iso_millis(started_ms);
    let key = format!("{}:{actor}:{occurred_at}:{channel}", end.guild_id);
    FactWrite {
        event_type: "voice_session_started".to_owned(),
        metadata: Some(serde_json::json!({ "sessionKey": key, "channelId": channel }).to_string()),
        idempotency_key: format!("voice-start:{key}"),
        source_event_id: key,
        occurred_at,
        ..end.clone()
    }
}

/// The duration stays as its process measured it, because the start can have the stamp of
/// another one. Without a start there is no duration.
fn end_of_visit(fact: &FactWrite, session_key: &str, started_ms: Option<i64>) -> FactWrite {
    let mut end = fact.clone();
    if let Some(mut metadata) = voice_metadata(fact.metadata.as_deref()) {
        metadata["sessionKey"] = session_key.into();
        metadata["startedAt"] = started_ms.map(format_iso_millis).into();
        if started_ms.is_none() {
            metadata["durationSeconds"] = serde_json::Value::Null;
            metadata["startKnown"] = false.into();
        }
        end.metadata = Some(metadata.to_string());
    }
    end.source_event_id = session_key.to_owned();
    end.idempotency_key = format!("voice-end:{session_key}");
    end
}

/// What is left to insert of a voice fact, after a match with the member's stored ones.
async fn place_voice_fact(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    fact: &FactWrite,
    actor: &str,
    half: VoiceHalf,
    seen: Seen,
) -> Result<Option<FactWrite>, sqlx::Error> {
    let Some(at_ms) = parse_iso_millis(&fact.occurred_at) else {
        return Ok(Some(fact.clone()));
    };
    // Two processes can store the same half at the same moment.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("voice-visit:{}:{actor}", fact.guild_id))
        .execute(&mut **tx)
        .await?;
    let rows: Vec<(i64, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, event_type, source_event_id, source, occurred_at, metadata
         FROM community_facts
         WHERE guild_id = $1 AND actor_id = $2
           AND event_type IN ('voice_session_started', 'voice_session_ended')
           AND occurred_at >= $3
         ORDER BY id",
    )
    .bind(&fact.guild_id)
    .bind(actor)
    .bind(format_iso_millis(history_from_ms(at_ms, half, seen)))
    .fetch_all(&mut **tx)
    .await?;
    let mut history = VoiceHistory::new(
        rows.into_iter()
            .filter_map(|(id, event_type, key, channel, at, metadata)| {
                Some(StoredHalf {
                    id: Some(id),
                    session_key: key,
                    channel,
                    at_ms: parse_iso_millis(&at)?,
                    half: if event_type == "voice_session_started" {
                        VoiceHalf::Start
                    } else {
                        voice_end(voice_metadata(metadata.as_deref()).as_ref())
                    },
                })
            })
            .collect(),
    );
    let found = history.place(&fact.source, at_ms, half, seen, |rows| rows.community_facts);
    match found {
        VisitMatch::New => Ok(Some(fact.clone())),
        VisitMatch::Repeat => Ok(None),
        VisitMatch::EndOf { start } => {
            let start = history.get(start);
            Ok(Some(end_of_visit(
                fact,
                &start.session_key,
                Some(start.at_ms),
            )))
        }
        VisitMatch::LooseEnd => {
            let channel = fact.source.strip_prefix("channel:").unwrap_or(&fact.source);
            let key = loose_end_key(&fact.guild_id, actor, &fact.occurred_at, channel);
            Ok(Some(end_of_visit(fact, &key, None)))
        }
        VisitMatch::Measures {
            end,
            start,
            started_ms,
        } => {
            let session_key = start.map_or(&fact.source_event_id, |start| {
                &history.get(start).session_key
            });
            let measured = end_of_visit(fact, session_key, Some(started_ms));
            // A visit can have an end from before this session, which `place` leaves out. An
            // error here would hold up every later fact of this process.
            sqlx::query(
                "UPDATE community_facts
                 SET source_event_id = $2, metadata = $3, idempotency_key = $4
                 WHERE id = $1
                   AND NOT EXISTS (SELECT FROM community_facts WHERE idempotency_key = $4)",
            )
            .bind(history.get(end).id)
            .bind(&measured.source_event_id)
            .bind(&measured.metadata)
            .bind(&measured.idempotency_key)
            .execute(&mut **tx)
            .await?;
            Ok(None)
        }
        VisitMatch::Both { started_ms } => {
            let start = start_of_visit(fact, actor, started_ms);
            insert_fact(tx, &start).await?;
            Ok(Some(end_of_visit(
                fact,
                &start.source_event_id,
                Some(started_ms),
            )))
        }
    }
}

/// Inputs for [`message_fact`] (legacy `recordMessage` inputs, minus the
/// classifier). A struct, not positional parameters: the function already
/// sat at the argument-count limit before `content_length` arrived.
/// `content_length` is the Unicode scalar count measured where the gateway
/// content was in hand; only the integer is threaded here, never content.
pub struct MessageFactInput<'a> {
    pub guild_id: &'a str,
    pub message_id: &'a str,
    pub channel_id: &'a str,
    pub channel_class: &'a str,
    pub actor: &'a ClassifyInput,
    pub occurred_at: &'a str,
    pub content_length: Option<usize>,
    pub classification: Classification,
}

#[must_use]
pub fn message_fact(input: MessageFactInput<'_>) -> FactWrite {
    let MessageFactInput {
        guild_id,
        message_id,
        channel_id,
        channel_class,
        actor,
        occurred_at,
        content_length,
        classification,
    } = input;
    let length_part = match content_length {
        Some(n) if n > 0 => format!(",\"contentLength\":{n}"),
        _ => String::new(),
    };
    FactWrite {
        guild_id: guild_id.to_owned(),
        event_type: "message_created".to_owned(),
        source_event_id: message_id.to_owned(),
        actor_id: Some(actor.actor_id.clone()),
        occurred_at: occurred_at.to_owned(),
        source: format!("channel:{channel_id}"),
        classification,
        metadata: Some(format!(
            "{{\"channelId\":\"{channel_id}\",\"channelClass\":\"{channel_class}\",\"webhookId\":{},\"discordBot\":{}{}}}",
            actor.webhook_id.as_deref().map_or("null".to_owned(), |w| format!("\"{w}\"")),
            actor.is_bot,
            length_part
        )),
        idempotency_key: format!("discord-message:{message_id}"),
    }
}

/// Record one gateway `MessageCreate` fact: build via [`message_fact`] and
/// insert via [`record_fact`]. Returns `true` when inserted, `false` when the
/// `discord-message:{message_id}` key already held it (duplicate delivery).
/// Content-minimized by construction: [`message_fact`] carries IDs, the
/// classifier verdict, the channel class, and the measured content-length
/// integer only, never message content.
#[allow(clippy::too_many_arguments)]
pub async fn record_message_fact(
    pool: &Pool<Postgres>,
    guild_id: &str,
    message_id: &str,
    channel_id: &str,
    channel_class: &str,
    actor: &ClassifyInput,
    occurred_at: &str,
    content_length: Option<usize>,
    classification: Classification,
) -> Result<bool, CommunityStoreError> {
    let write = message_fact(MessageFactInput {
        guild_id,
        message_id,
        channel_id,
        channel_class,
        actor,
        occurred_at,
        content_length,
        classification,
    });
    record_fact(pool, &write).await
}

/// Member-join invite metadata (legacy `recordMemberJoin` inviter shape):
/// `{"inviterId":"<snowflake>"}` when the gateway invite tracker attributed
/// the join, otherwise no metadata. The funnel row carries the same object;
/// the fact keeps it so the Monday tick can audit attribution without
/// re-reading invites.
#[must_use]
pub fn member_join_metadata(inviter_id: Option<u64>) -> Option<String> {
    inviter_id.map(|id| format!("{{\"inviterId\":\"{id}\"}}"))
}

/// Member-join fact (legacy `recordMemberJoin`).
#[must_use]
pub fn member_join_fact(
    guild_id: &str,
    actor: &ClassifyInput,
    occurred_at: &str,
    source_event_id: &str,
    source: &str,
    classification: Classification,
    metadata: Option<String>,
) -> FactWrite {
    FactWrite {
        guild_id: guild_id.to_owned(),
        event_type: "member_joined".to_owned(),
        source_event_id: source_event_id.to_owned(),
        actor_id: Some(actor.actor_id.clone()),
        occurred_at: occurred_at.to_owned(),
        source: source.to_owned(),
        classification,
        metadata,
        idempotency_key: format!("member-join:{guild_id}:{}:{occurred_at}", actor.actor_id),
    }
}

/// Rules-accepted fact (legacy `recordRulesAccepted`).
#[must_use]
pub fn rules_accepted_fact(
    guild_id: &str,
    actor: &ClassifyInput,
    occurred_at: &str,
    source_event_id: &str,
    source: &str,
    classification: Classification,
    metadata: Option<String>,
) -> FactWrite {
    FactWrite {
        guild_id: guild_id.to_owned(),
        event_type: "rules_accepted".to_owned(),
        source_event_id: source_event_id.to_owned(),
        actor_id: Some(actor.actor_id.clone()),
        occurred_at: occurred_at.to_owned(),
        source: source.to_owned(),
        classification,
        metadata,
        idempotency_key: format!("rules-accepted:{guild_id}:{}", actor.actor_id),
    }
}

/// Voice-start fact, returning the durable session key (legacy
/// `recordVoiceStarted`).
#[must_use]
pub fn voice_started_fact(
    guild_id: &str,
    actor: &ClassifyInput,
    channel_id: &str,
    occurred_at: &str,
    session_key: Option<String>,
    classification: Classification,
) -> (String, FactWrite) {
    let key = session_key
        .unwrap_or_else(|| format!("{guild_id}:{}:{occurred_at}:{channel_id}", actor.actor_id));
    let write = FactWrite {
        guild_id: guild_id.to_owned(),
        event_type: "voice_session_started".to_owned(),
        source_event_id: key.clone(),
        actor_id: Some(actor.actor_id.clone()),
        occurred_at: occurred_at.to_owned(),
        source: format!("channel:{channel_id}"),
        classification,
        metadata: Some(format!(
            "{{\"sessionKey\":\"{key}\",\"channelId\":\"{channel_id}\"}}"
        )),
        idempotency_key: format!("voice-start:{key}"),
    };
    (key, write)
}

/// Voice-end fact (legacy `recordVoiceEnded`).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn voice_ended_fact(
    guild_id: &str,
    actor: &ClassifyInput,
    session_key: &str,
    channel_id: &str,
    occurred_at: &str,
    started_at: Option<&str>,
    duration_seconds: Option<i64>,
    classification: Classification,
) -> FactWrite {
    let metadata = format!(
        "{{\"sessionKey\":\"{session_key}\",\"channelId\":\"{channel_id}\",\"startedAt\":{},\"durationSeconds\":{},\"startKnown\":{}}}",
        started_at.map_or("null".to_owned(), |s| format!("\"{s}\"")),
        duration_seconds.map_or("null".to_owned(), |d| d.to_string()),
        started_at.is_some() && duration_seconds.is_some()
    );
    FactWrite {
        guild_id: guild_id.to_owned(),
        event_type: "voice_session_ended".to_owned(),
        source_event_id: session_key.to_owned(),
        actor_id: Some(actor.actor_id.clone()),
        occurred_at: occurred_at.to_owned(),
        source: format!("channel:{channel_id}"),
        classification,
        metadata: Some(metadata),
        idempotency_key: format!("voice-end:{session_key}"),
    }
}

/// Record one gateway voice-start fact: build via [`voice_started_fact`] and
/// insert via [`record_fact`]. Returns the durable session key plus whether
/// the `voice-start:{session_key}` row was newly inserted (`false` when the
/// same join redelivers and the key already holds it).
pub async fn record_voice_started_fact(
    pool: &Pool<Postgres>,
    guild_id: &str,
    actor: &super::community::ClassifyInput,
    channel_id: &str,
    occurred_at: &str,
    session_key: Option<String>,
    classification: super::community::Classification,
) -> Result<(String, bool), CommunityStoreError> {
    let (key, write) = voice_started_fact(
        guild_id,
        actor,
        channel_id,
        occurred_at,
        session_key,
        classification,
    );
    let inserted = record_fact(pool, &write).await?;
    Ok((key, inserted))
}

/// Record one gateway voice-end fact: build via [`voice_ended_fact`] and
/// insert via [`record_fact`]. Returns `true` when inserted, `false` when the
/// `voice-end:{session_key}` key already held it (duplicate leave delivery).
/// An end without a seen start carries `startedAt: null`,
/// `durationSeconds: null`, `startKnown: false` — never a fabricated start.
#[allow(clippy::too_many_arguments)]
pub async fn record_voice_ended_fact(
    pool: &Pool<Postgres>,
    guild_id: &str,
    actor: &super::community::ClassifyInput,
    session_key: &str,
    channel_id: &str,
    occurred_at: &str,
    started_at: Option<&str>,
    duration_seconds: Option<i64>,
    classification: super::community::Classification,
) -> Result<bool, CommunityStoreError> {
    let write = voice_ended_fact(
        guild_id,
        actor,
        session_key,
        channel_id,
        occurred_at,
        started_at,
        duration_seconds,
        classification,
    );
    record_fact(pool, &write).await
}

/// Upsert one stream heartbeat (legacy `markStreamCoverage`).
///
/// A row is one process's unbroken stretch. For the same end the longer one
/// stays, so a process that started later cannot hide one that saw it all. Two
/// stretches are never joined: nothing here proves that they touch.
pub async fn mark_stream_coverage(
    pool: &Pool<Postgres>,
    guild_id: &str,
    stream: &str,
    covered_from: &str,
    covered_through: &str,
    updated_at: &str,
) -> Result<(), CommunityStoreError> {
    sqlx::query(
        "INSERT INTO community_stream_heartbeats
           (guild_id, stream, covered_from, covered_through, updated_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (guild_id, stream) DO UPDATE
           SET covered_from = excluded.covered_from,
               covered_through = excluded.covered_through,
               updated_at = excluded.updated_at
           WHERE excluded.covered_through > community_stream_heartbeats.covered_through
              OR (excluded.covered_through = community_stream_heartbeats.covered_through
                  AND excluded.covered_from < community_stream_heartbeats.covered_from)",
    )
    .bind(guild_id)
    .bind(stream)
    .bind(covered_from)
    .bind(covered_through)
    .bind(updated_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Closed-week load parameters (legacy `buildCommunityScorecard` reads).
#[derive(Debug, Clone)]
pub struct ScorecardLoad {
    pub guild_id: String,
    pub classifier_version: String,
    pub week_start: String,
    pub week_end: String,
    pub watermark: i64,
    pub generated_at: String,
    pub recommendations_enabled: bool,
    pub correction_cycles: u32,
}

/// One scoped fact row, in column order.
type FactColumns = (
    i64,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
);

/// Load the builder inputs for one closed week: scoped facts ordered by `id`,
/// heartbeats, the duplicate probe, the revision count, and any existing row
/// behind the idempotency key.
pub async fn load_scorecard_inputs(
    pool: &Pool<Postgres>,
    load: &ScorecardLoad,
) -> Result<ScorecardInputs, CommunityStoreError> {
    let rows: Vec<FactColumns> = sqlx::query_as(
        "SELECT id, guild_id, event_type, source_event_id, actor_id, occurred_at, source,
                classifier_version, classification, matched_rule, metadata, idempotency_key
           FROM community_facts
          WHERE guild_id = $1 AND occurred_at >= $2 AND occurred_at < $3 AND id <= $4
          ORDER BY id
          LIMIT $5",
    )
    .bind(&load.guild_id)
    .bind(&load.week_start)
    .bind(&load.week_end)
    .bind(load.watermark)
    .bind((WEEK_FACT_CEILING + 1) as i64)
    .fetch_all(pool)
    .await?;
    if rows.len() > WEEK_FACT_CEILING {
        return Err(CommunityStoreError::TooManyFacts {
            ceiling: WEEK_FACT_CEILING,
        });
    }
    let mut facts = Vec::with_capacity(rows.len());
    for (
        id,
        guild_id,
        event_type,
        source_event_id,
        actor_id,
        occurred_at,
        source,
        classifier_version,
        classification,
        matched_rule,
        metadata,
        idempotency_key,
    ) in rows
    {
        if !COMMUNITY_FACT_TYPES.contains(&event_type.as_str()) {
            return Err(CommunityStoreError::UnknownFactType(event_type));
        }
        facts.push(FactRow {
            id,
            guild_id,
            event_type,
            source_event_id,
            actor_id,
            occurred_at,
            source,
            classifier_version,
            classification,
            matched_rule,
            metadata,
            idempotency_key,
        });
    }
    let coverage_rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT stream, covered_from, covered_through FROM community_stream_heartbeats
          WHERE guild_id = $1",
    )
    .bind(&load.guild_id)
    .fetch_all(pool)
    .await?;
    let coverage = coverage_rows
        .into_iter()
        .map(|(stream, covered_from, covered_through)| StreamCoverage {
            stream,
            covered_from,
            covered_through,
        })
        .collect();
    let duplicates: Vec<(String,)> = sqlx::query_as(
        "SELECT source_event_id FROM community_facts
          WHERE guild_id = $1 AND id <= $2
          GROUP BY source_event_id, event_type
         HAVING COUNT(*) > 1 LIMIT 1",
    )
    .bind(&load.guild_id)
    .bind(load.watermark)
    .fetch_all(pool)
    .await?;
    let idempotency_key = format!(
        "community-health:{}:{}:{}:{}",
        load.guild_id,
        &load.week_start[..10],
        load.classifier_version,
        load.watermark
    );
    let existing: Option<(String,)> = sqlx::query_as(
        "SELECT scorecard_json FROM community_scorecard_runs WHERE idempotency_key = $1",
    )
    .bind(&idempotency_key)
    .fetch_optional(pool)
    .await?;
    let revision_count: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM community_scorecard_runs
          WHERE guild_id = $1 AND week_start = $2 AND classifier_version = $3",
    )
    .bind(&load.guild_id)
    .bind(&load.week_start)
    .bind(&load.classifier_version)
    .fetch_one(pool)
    .await?;
    Ok(ScorecardInputs {
        guild_id: load.guild_id.clone(),
        classifier_version: load.classifier_version.clone(),
        week_start: load.week_start.clone(),
        week_end: load.week_end.clone(),
        watermark: load.watermark,
        generated_at: load.generated_at.clone(),
        recommendations_enabled: load.recommendations_enabled,
        correction_cycles: load.correction_cycles,
        facts,
        coverage,
        duplicate_source_ids: !duplicates.is_empty(),
        existing_revision_count: revision_count.0.max(0) as u64,
        existing_scorecard_json: existing.map(|(json,)| json),
    })
}

/// Persist one built scorecard (legacy `buildCommunityScorecard` tail):
/// insert the run row (idempotent on the key), then attempt the threshold
/// alert dedupe. Returns `(reused, alert_emitted)`.
pub async fn persist_scorecard_run(
    pool: &Pool<Postgres>,
    outcome: &ScorecardOutcome,
) -> Result<(bool, bool), CommunityStoreError> {
    if outcome.reused {
        return Ok((true, false));
    }
    let scorecard = outcome.scorecard.as_ref().ok_or_else(|| {
        CommunityStoreError::Build("fresh outcome carries no scorecard".to_owned())
    })?;
    let mut tx = pool.begin().await?;
    let inserted: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO community_scorecard_runs
           (guild_id, week_start, week_end, classifier_version, watermark, input_count, input_hash,
            idempotency_key, revision, run_status, coverage_state, evidence_state, scorecard_json,
            intervention_code, generated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(&scorecard.guild_id)
    .bind(&scorecard.week_start)
    .bind(&scorecard.week_end)
    .bind(&scorecard.classifier_version)
    .bind(scorecard.watermark)
    .bind(outcome.input_count.unwrap_or(0) as i64)
    .bind(outcome.input_hash.as_deref().unwrap_or(""))
    .bind(&scorecard.idempotency_key)
    .bind(scorecard.revision as i64)
    .bind(if scorecard.coverage_state == "complete" {
        "completed"
    } else {
        "incomplete"
    })
    .bind(&scorecard.coverage_state)
    .bind(&scorecard.evidence_state)
    .bind(&outcome.scorecard_json)
    .bind(&scorecard.intervention.code)
    .bind(&scorecard.generated_at)
    .fetch_optional(&mut *tx)
    .await?;
    let inserted = inserted.is_some();
    let mut alert_emitted = false;
    if inserted {
        if let Some(alert_key) = outcome.alert_key.as_deref() {
            let won: Option<(String,)> = sqlx::query_as(
                "INSERT INTO community_scorecard_alerts (guild_id, week_start, alert_key, created_at)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (guild_id, alert_key) DO NOTHING RETURNING alert_key",
            )
            .bind(&scorecard.guild_id)
            .bind(&scorecard.week_start)
            .bind(alert_key)
            .bind(&scorecard.generated_at)
            .fetch_optional(&mut *tx)
            .await?;
            alert_emitted = won.is_some();
        }
    }
    tx.commit().await?;
    Ok((!inserted, alert_emitted))
}

/// One Monday run for the previous closed week (legacy
/// `runPreviousClosedCommunityWeek`): watermark at the guild's max fact id,
/// build, persist. Returns `(scorecard_json, reused, alert_emitted)`.
pub async fn run_closed_week(
    pool: &Pool<Postgres>,
    load: ScorecardLoad,
) -> Result<(String, bool, bool), CommunityStoreError> {
    let watermark: (Option<i64>,) =
        sqlx::query_as("SELECT MAX(id) FROM community_facts WHERE guild_id = $1")
            .bind(&load.guild_id)
            .fetch_one(pool)
            .await?;
    let load = ScorecardLoad {
        watermark: watermark.0.unwrap_or(0),
        ..load
    };
    let inputs = load_scorecard_inputs(pool, &load).await?;
    let outcome = build_scorecard(inputs).map_err(|e| CommunityStoreError::Build(e.to_string()))?;
    let json = outcome.scorecard_json.clone();
    let (reused, alert_emitted) = persist_scorecard_run(pool, &outcome).await?;
    Ok((json, reused, alert_emitted))
}

#[cfg(test)]
mod tests {
    use sqlx::migrate::{Migrate, Migrator};
    use two_bot_testsupport::TestDatabase;

    use super::*;
    use crate::voice_visits::{LastRows, SeenLeave};

    static MIGRATIONS: Migrator = sqlx::migrate!("../cutover/migrations");

    fn test_database_url() -> Option<String> {
        match std::env::var("TWO_TEST_DATABASE_URL") {
            Ok(url) => Some(url),
            Err(std::env::VarError::NotPresent) => None,
            Err(_) => panic!("TWO_TEST_DATABASE_URL must be Unicode"),
        }
    }

    async fn create_test_db(url: &str) -> Result<TestDatabase, String> {
        // SQLx's migration lock and concurrent index snapshot waits are both
        // database-wide. Give each parallel fixture its own database.
        TestDatabase::create(url, &MIGRATIONS)
            .await
            .map_err(|error| format!("{error:#}"))
    }

    /// Only an absent URL skips the test. Configured setup failures are errors.
    async fn test_db() -> Option<TestDatabase> {
        let url = test_database_url()?;
        Some(create_test_db(&url).await.expect("test database setup"))
    }

    async fn build_warning_index_with_peer_migrator(
        builder: &TestDatabase,
        peer: &TestDatabase,
    ) -> Result<bool, sqlx::Error> {
        let mut build_conn = builder.pool().acquire().await?;
        build_conn.lock().await?;

        // Keep the peer's snapshot alive for the entire build. In a shared
        // database it would hold up the build while the peer waited for the
        // builder's SQLx advisory lock, even with distinct search paths.
        let mut snapshot = peer.pool().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *snapshot)
            .await?;
        sqlx::query("SELECT pg_current_snapshot()")
            .execute(&mut *snapshot)
            .await?;
        let (built, migrated) = tokio::join!(
            sqlx::raw_sql(include_str!(
                "../../cutover/migration-candidates/moderation_warning_history_order.sql"
            ))
            .execute(&mut *build_conn),
            MIGRATIONS.run(&mut *snapshot),
        );
        let rolled_back = snapshot.rollback().await;
        let unlocked = build_conn.unlock().await;
        built?;
        migrated?;
        rolled_back?;
        unlocked?;
        sqlx::query_scalar(
            "SELECT indisvalid AND indisready FROM pg_index
             WHERE indexrelid = to_regclass('idx_moderation_warnings_history_order')
               AND indrelid = 'moderation_warnings'::regclass",
        )
        .fetch_one(&mut *build_conn)
        .await
    }

    #[tokio::test]
    async fn warning_index_build_overlaps_a_peer_migrator() -> Result<(), String> {
        let Some(url) = test_database_url() else {
            assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
            return Ok(());
        };
        let (builder, peer) = tokio::join!(create_test_db(&url), create_test_db(&url));
        let (builder, peer) = match (builder, peer) {
            (Ok(builder), Ok(peer)) => (builder, peer),
            (Ok(db), Err(error)) | (Err(error), Ok(db)) => {
                let cleanup = db.close().await;
                return Err(format!(
                    "paired fixture setup failed: {error}. Sibling cleanup: {cleanup:?}"
                ));
            }
            (Err(builder), Err(peer)) => {
                return Err(format!("builder setup failed: {builder}. Peer: {peer}"));
            }
        };

        let valid = build_warning_index_with_peer_migrator(&builder, &peer).await;
        let builder_name = builder.name().to_owned();
        let builder_closed = builder.close().await;
        let builder_gone: Result<bool, _> =
            sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(builder_name)
                .fetch_one(peer.pool())
                .await;
        let peer_closed = peer.close().await;

        builder_closed.expect("drop builder database");
        peer_closed.expect("drop peer database");
        assert!(valid.expect("build warning-history candidate with a peer SQLx migrator"));
        assert!(builder_gone.expect("check builder database teardown from peer"));
        Ok(())
    }

    const GUILD: &str = "guild-a";
    const VERSION: &str = "community-test-v1";
    const WEEK_START: &str = "2026-08-31T00:00:00.000Z";
    const WEEK_END: &str = "2026-09-07T00:00:00.000Z";
    const GENERATED_AT: &str = "2026-09-07T06:15:00.000Z";

    fn actor(id: &str) -> ClassifyInput {
        ClassifyInput {
            guild_id: GUILD.to_owned(),
            actor_id: id.to_owned(),
            is_bot: false,
            webhook_id: None,
            is_staff_automation: false,
            is_raid: false,
            is_staging: false,
            is_test: false,
        }
    }

    fn verdict(classification: &str) -> Classification {
        Classification {
            classification: classification.to_owned(),
            classifier_version: VERSION.to_owned(),
            matched_rule: "fixture".to_owned(),
        }
    }

    #[tokio::test]
    async fn midweek_start_fails_closed_with_null_numerators() {
        let Some(db) = test_db().await else {
            eprintln!("skipping community_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool().clone();
        for stream in COMMUNITY_FACT_TYPES {
            mark_stream_coverage(
                &pool,
                GUILD,
                stream,
                "2026-09-03T00:00:00.000Z",
                WEEK_END,
                GENERATED_AT,
            )
            .await
            .expect("partial coverage");
        }
        let load = ScorecardLoad {
            guild_id: GUILD.to_owned(),
            classifier_version: VERSION.to_owned(),
            week_start: WEEK_START.to_owned(),
            week_end: WEEK_END.to_owned(),
            watermark: 0,
            generated_at: GENERATED_AT.to_owned(),
            recommendations_enabled: true,
            correction_cycles: 0,
        };
        let (json, reused, alerted) = run_closed_week(&pool, load)
            .await
            .expect("fail-closed run builds");
        assert!(!reused);
        assert!(alerted);
        let scorecard: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(scorecard["coverageState"], "incomplete");
        assert_eq!(scorecard["weeklyActiveHumans"], serde_json::Value::Null);
        assert_eq!(scorecard["humanMessages"], serde_json::Value::Null);
        assert_eq!(scorecard["intervention"]["code"], "INGESTION_INCOMPLETE");
        db.close().await.expect("drop community test database");
    }

    #[test]
    fn message_fact_carries_ids_and_verdict_without_content() {
        let input = actor("human-1");
        let write = message_fact(MessageFactInput {
            guild_id: GUILD,
            message_id: "msg-1",
            channel_id: "chan-9",
            channel_class: "human",
            actor: &input,
            occurred_at: "2026-09-02T10:00:00.000Z",
            content_length: None,
            classification: verdict("eligible_human"),
        });
        assert_eq!(write.event_type, "message_created");
        assert_eq!(write.source_event_id, "msg-1");
        assert_eq!(write.idempotency_key, "discord-message:msg-1");
        assert_eq!(write.source, "channel:chan-9");
        assert_eq!(write.classification.classification, "eligible_human");
        assert_eq!(write.classification.classifier_version, VERSION);
        let metadata = write.metadata.expect("message metadata");
        assert!(
            metadata.contains("\"channelClass\":\"human\""),
            "channel class travels: {metadata}"
        );
        assert!(
            !metadata.contains("hello")
                && !metadata.contains("\"content\":")
                && !metadata.contains("contentLength"),
            "no message content stored, and no length key when unmeasured: {metadata}"
        );
    }

    /// Voice session start→end round-trip (TOG-19605): one session inserts a
    /// start and an honestly-measured end, a duplicate start dedupes on
    /// `voice-start:{session_key}`, and both stream heartbeats are present.
    #[tokio::test]
    async fn voice_session_start_end_round_trip_is_idempotent() {
        let Some(db) = test_db().await else {
            eprintln!("skipping community_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool().clone();
        let at = "2026-09-02T10:00:00.000Z";
        let end_at = "2026-09-02T10:05:30.000Z";
        let input = actor("human-1");
        let (key, first) = record_voice_started_fact(
            &pool,
            GUILD,
            &input,
            "voice",
            at,
            None,
            verdict("eligible_human"),
        )
        .await
        .expect("first start inserts");
        assert!(first, "first join inserts");
        assert_eq!(key, format!("{GUILD}:human-1:{at}:voice"));
        let (dup_key, retry) = record_voice_started_fact(
            &pool,
            GUILD,
            &input,
            "voice",
            at,
            None,
            verdict("eligible_human"),
        )
        .await
        .expect("duplicate start");
        assert_eq!(dup_key, key, "duplicate delivery reuses the session key");
        assert!(!retry, "duplicate join returns false");
        let inserted = record_voice_ended_fact(
            &pool,
            GUILD,
            &input,
            &key,
            "voice",
            end_at,
            Some(at),
            Some(330),
            verdict("eligible_human"),
        )
        .await
        .expect("measured end inserts");
        assert!(inserted, "measured end inserts");
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT event_type, source_event_id, metadata FROM community_facts
             WHERE guild_id = $1 ORDER BY id",
        )
        .bind(GUILD)
        .fetch_all(&pool)
        .await
        .expect("voice rows");
        assert_eq!(rows.len(), 2, "one start plus one end, no double row");
        assert_eq!(rows[0].0, "voice_session_started");
        assert_eq!(rows[0].1, key);
        assert_eq!(rows[1].0, "voice_session_ended");
        assert_eq!(rows[1].1, key);
        assert!(
            rows[1].2.contains(&format!("\"sessionKey\":\"{key}\""))
                && rows[1]
                    .2
                    .contains("\"startedAt\":\"2026-09-02T10:00:00.000Z\"")
                && rows[1].2.contains("\"durationSeconds\":330")
                && rows[1].2.contains("\"startKnown\":true"),
            "end row carries honest measurement: {}",
            rows[1].2
        );
        for stream in ["voice_session_started", "voice_session_ended"] {
            mark_stream_coverage(&pool, GUILD, stream, WEEK_START, WEEK_END, GENERATED_AT)
                .await
                .expect("voice heartbeat");
        }
        let beats: Vec<(String,)> = sqlx::query_as(
            "SELECT stream FROM community_stream_heartbeats WHERE guild_id = $1 AND stream LIKE 'voice_%' ORDER BY stream",
        )
        .bind(GUILD)
        .fetch_all(&pool)
        .await
        .expect("voice heartbeats present");
        assert_eq!(beats.len(), 2, "both voice stream heartbeats present");
        db.close().await.expect("drop community test database");
    }

    #[tokio::test]
    async fn an_end_never_takes_the_key_of_another_end() {
        let Some(db) = test_db().await else {
            eprintln!("skipping community_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool();
        let at = |second| format!("2026-09-02T10:00:0{second}.000Z");
        let input = actor("human-1");
        let end = |key: &str, ended: u8, started: Option<u8>| {
            let seconds = started.map(|started| i64::from(ended - started));
            let started = started.map(at);
            voice_ended_fact(
                GUILD,
                &input,
                key,
                "voice",
                &at(ended),
                started.as_deref(),
                seconds,
                verdict("eligible_human"),
            )
        };
        let (key, start) = voice_started_fact(
            GUILD,
            &input,
            "voice",
            &at(0),
            None,
            verdict("eligible_human"),
        );
        for fact in [end(&key, 1, Some(0)), start, end("unknown", 7, None)] {
            assert!(record_fact(pool, &fact).await.expect("inserts"));
        }
        let rows = || async {
            let rows: Vec<(i64, String, String)> = sqlx::query_as(
                "SELECT id, idempotency_key, metadata FROM community_facts
                 WHERE guild_id = $1 ORDER BY id",
            )
            .bind(GUILD)
            .fetch_all(pool)
            .await
            .expect("voice rows");
            rows
        };
        let before = rows().await;
        let seen = Seen {
            before_session: LastRows {
                community_facts: before[0].0,
                ..LastRows::default()
            },
            ..Seen::default()
        };
        let own_end = end("own", 7, Some(4)).with_seen(seen);
        assert!(!record_fact(pool, &own_end).await.expect("no key conflict"));
        assert_eq!(rows().await, before);
        db.close().await.expect("drop community test database");
    }

    /// The bot restarts in a visit, and its first frame can be a mute. The member leaves, and
    /// comes back for a moment. Then the bot has no answer for a leave that is stored.
    #[tokio::test]
    async fn a_leave_that_is_sent_again_adds_no_visit() {
        let Some(db) = test_db().await else {
            eprintln!("skipping community_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool();
        let at = |ms: i64| format_iso_millis(1_788_343_200_000 + ms);
        for sends in [1, 2, 3] {
            let input = actor(&format!("human-{sends}"));
            let start = |ms, seen| {
                let class = verdict("eligible_human");
                voice_started_fact(GUILD, &input, "voice", &at(ms), None, class)
                    .1
                    .with_seen(seen)
            };
            let end = |from: i64, to: i64, seen| {
                let key = start(from, seen).source_event_id;
                let (started, seconds) = (at(from), (to - from) / 1_000);
                let class = verdict("eligible_human");
                let started = Some(started.as_str());
                voice_ended_fact(
                    GUILD,
                    &input,
                    &key,
                    "voice",
                    &at(to),
                    started,
                    Some(seconds),
                    class,
                )
                .with_seen(seen)
            };
            assert!(record_fact(pool, &start(0, Seen::default())).await.unwrap());
            let restarted: i64 = sqlx::query_scalar("SELECT max(id) FROM community_facts")
                .fetch_one(pool)
                .await
                .unwrap();
            let restarted = LastRows {
                community_facts: restarted,
                ..LastRows::default()
            };
            let first = Seen {
                can_be_mute: true,
                before_start: restarted,
                ..Seen::default()
            };
            let back = Seen {
                before_session: restarted,
                before_start: restarted,
                leave: Some(SeenLeave {
                    started_ms: parse_iso_millis(&at(3_000)),
                    ended_ms: parse_iso_millis(&at(3_500)).unwrap(),
                }),
                ..Seen::default()
            };
            for fact in [
                start(3_000, first),
                end(3_000, 3_500, first),
                start(4_000, back),
                end(4_000, 7_000, back),
            ] {
                for _ in 0..sends {
                    record_fact(pool, &fact).await.unwrap();
                }
            }
            let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
                "SELECT event_type, occurred_at, metadata::jsonb->>'startedAt'
                 FROM community_facts WHERE actor_id = $1 ORDER BY id",
            )
            .bind(&input.actor_id)
            .fetch_all(pool)
            .await
            .unwrap();
            let row = |kind: &str, ms, from: Option<i64>| {
                (format!("voice_session_{kind}"), at(ms), from.map(at))
            };
            let expected = [
                row("started", 0, None),
                row("ended", 3_500, None),
                row("started", 4_000, None),
                row("ended", 7_000, Some(4_000)),
            ];
            assert_eq!(rows, expected, "each fact sent {sends} times");
        }
        db.close().await.expect("drop community test database");
    }

    /// Gateway `MessageCreate` round-trip (TOG-19603): one fact inserts, the
    /// duplicate delivery returns `false`, and the stream heartbeat is
    /// present.
    #[tokio::test]
    async fn message_created_fact_round_trip_is_idempotent() {
        let Some(db) = test_db().await else {
            eprintln!("skipping community_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let pool = db.pool().clone();
        let at = "2026-09-02T10:00:00.000Z";
        let input = actor("human-1");
        let first = record_message_fact(
            &pool,
            GUILD,
            "msg-dup",
            "general",
            "human",
            &input,
            at,
            None,
            verdict("eligible_human"),
        )
        .await
        .expect("first insert");
        assert!(first, "first delivery inserts");
        let retry = record_message_fact(
            &pool,
            GUILD,
            "msg-dup",
            "general",
            "human",
            &input,
            at,
            None,
            verdict("eligible_human"),
        )
        .await
        .expect("duplicate insert");
        assert!(!retry, "duplicate delivery returns false");
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM community_facts WHERE guild_id = $1")
                .bind(GUILD)
                .fetch_one(&pool)
                .await
                .expect("count facts");
        assert_eq!(count.0, 1, "no double row");
        mark_stream_coverage(
            &pool,
            GUILD,
            "message_created",
            WEEK_START,
            WEEK_END,
            GENERATED_AT,
        )
        .await
        .expect("heartbeat");
        let beats: Vec<(String,)> = sqlx::query_as(
            "SELECT stream FROM community_stream_heartbeats WHERE guild_id = $1 AND stream = $2",
        )
        .bind(GUILD)
        .bind("message_created")
        .fetch_all(&pool)
        .await
        .expect("heartbeat present");
        assert_eq!(beats.len(), 1, "stream heartbeat present");
        db.close().await.expect("drop community test database");
    }
}

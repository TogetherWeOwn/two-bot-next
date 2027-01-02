//! Stores no voice start or end in `events` that the process before stored
//! already. The rule and its limits are in [`two_bot_core::voice_visits`].

use std::collections::HashMap;

use sqlx::PgConnection;
use two_bot_core::handlers::voice_end_metadata_json;
use two_bot_core::voice_visits::{
    history_from_ms, take_seen, voice_end, Seen, StoredHalf, VisitMatch, VoiceHalf, VoiceHistory,
};
use two_bot_core::{format_iso_millis, parse_iso_millis, EventType, FunnelEvent, Snowflake};

pub(super) fn is_voice_half(event: &FunnelEvent) -> bool {
    matches!(
        event.event_type,
        EventType::VoiceSessionStart | EventType::VoiceSessionEnd
    )
}

/// The commit itself refuses an event of another server, so leave those alone.
fn voice_half(guild: &str, event: &FunnelEvent) -> Option<(Snowflake, i64, VoiceHalf)> {
    let half = match event.event_type {
        EventType::VoiceSessionStart => VoiceHalf::Start,
        EventType::VoiceSessionEnd => voice_end(event.metadata.as_ref()),
        _ => return None,
    };
    let at_ms = parse_iso_millis(&event.occurred_at)?;
    (event.guild_id.to_string() == guild).then_some((event.member_id?, at_ms, half))
}

/// Drop every half that the rule takes for a stored one, and let each end name
/// the stored start of its visit. If another process stores something after this
/// read, the checkpoint has changed and the caller's commit fails.
pub(super) async fn keep_one_row_per_half(
    tx: &mut PgConnection,
    guild: &str,
    batches: &mut [&mut Vec<FunnelEvent>],
) -> Result<(), sqlx::Error> {
    let mut oldest: HashMap<Snowflake, i64> = HashMap::new();
    let mut halves = Vec::new();
    for event in batches.iter_mut().flat_map(|events| events.iter_mut()) {
        let seen = if is_voice_half(event) {
            take_seen(&mut event.metadata)
        } else {
            Seen::default()
        };
        let half = voice_half(guild, event);
        if let Some((member, at_ms, half)) = half {
            let from_ms = history_from_ms(at_ms, half, seen);
            let oldest = oldest.entry(member).or_insert(from_ms);
            *oldest = from_ms.min(*oldest);
        }
        halves.push(half.map(|half| (half, seen)));
    }
    let mut histories = HashMap::with_capacity(oldest.len());
    for (member, from_ms) in oldest {
        let history = stored_halves(tx, guild, member, from_ms).await?;
        histories.insert(member, history);
    }
    let mut halves = halves.into_iter();
    for events in batches {
        let mut kept = Vec::with_capacity(events.len());
        for event in std::mem::take(*events) {
            let Some(((member, at_ms, half), seen)) = halves.next().flatten() else {
                kept.push(event);
                continue;
            };
            let Some(history) = histories.get_mut(&member) else {
                kept.push(event);
                continue;
            };
            let found = history.place(&event.source, at_ms, half, seen, |rows| rows.events);
            for event in still_to_insert(history, event, found) {
                if let Some((_, at_ms, half)) = voice_half(guild, &event) {
                    history.push(StoredHalf {
                        id: None,
                        session_key: String::new(),
                        channel: event.source.clone(),
                        at_ms,
                        half,
                    });
                }
                kept.push(event);
            }
        }
        **events = kept;
    }
    Ok(())
}

/// Start first.
fn still_to_insert(
    history: &VoiceHistory,
    mut event: FunnelEvent,
    found: VisitMatch,
) -> Vec<FunnelEvent> {
    match found {
        VisitMatch::New => vec![event],
        // The end that `Measures` finds stays without a duration here. The visit can
        // have any length. Only `community_facts` gets it.
        VisitMatch::Repeat | VisitMatch::Measures { .. } => Vec::new(),
        VisitMatch::EndOf { start } => vec![end_of(event, history.get(start).at_ms)],
        VisitMatch::LooseEnd => {
            event.metadata = Some(voice_end_metadata_json(false, None, None));
            vec![event]
        }
        VisitMatch::Both { started_ms } => {
            let start = FunnelEvent {
                event_type: EventType::VoiceSessionStart,
                occurred_at: format_iso_millis(started_ms),
                metadata: None,
                ..event.clone()
            };
            vec![start, end_of(event, started_ms)]
        }
    }
}

/// The end of the visit with this start. The duration stays as its process
/// measured it, because the start can have the stamp of another one.
fn end_of(mut end: FunnelEvent, started_ms: i64) -> FunnelEvent {
    if let Some(metadata) = &mut end.metadata {
        metadata["startedAt"] = format_iso_millis(started_ms).into();
    }
    end
}

/// Nothing for a member who opted out or a server with voice history off. The commit
/// itself stores nothing for those.
async fn stored_halves(
    tx: &mut PgConnection,
    guild: &str,
    member: Snowflake,
    from_ms: i64,
) -> Result<VoiceHistory, sqlx::Error> {
    let rows: Vec<(i64, String, String, i64, Option<String>)> = sqlx::query_as(
        "SELECT id, event_type, source, floor(extract(epoch FROM occurred_at) * 1000)::bigint, metadata
         FROM events
         WHERE guild_id = $1 AND member_id = $2
           AND event_type IN ('voice_session_start', 'voice_session_end')
           AND occurred_at >= to_timestamp($3::double precision / 1000)
           AND NOT EXISTS (SELECT FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)
           AND NOT EXISTS (SELECT FROM guild_analytics_settings
                           WHERE guild_id = $1 AND NOT voice_enabled)
         ORDER BY id",
    )
    .bind(guild)
    .bind(member.to_string())
    .bind(from_ms)
    .fetch_all(tx)
    .await?;
    Ok(VoiceHistory::new(
        rows.into_iter()
            .map(|(id, kind, channel, at_ms, metadata)| StoredHalf {
                half: if kind == "voice_session_start" {
                    VoiceHalf::Start
                } else {
                    let parsed = metadata
                        .as_deref()
                        .and_then(|text| serde_json::from_str(text).ok());
                    voice_end(parsed.as_ref())
                },
                id: Some(id),
                session_key: String::new(),
                channel,
                at_ms,
            })
            .collect(),
    ))
}

//! RSVP and scorecard check-in execution over the shared router and REST executor.

use sqlx::{Pool, Postgres};
use twilight_model::{
    application::interaction::{
        application_command::CommandOptionValue, Interaction, InteractionData,
    },
    channel::message::{
        component::{ActionRow, Button, ButtonStyle},
        Component, MessageFlags,
    },
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
};
use two_bot_core::{
    attendance_totals_text, checkin_duplicate_text, checkin_idempotency_key,
    checkin_occurrence_full_text, checkin_recorded_text, classify, compensate_checkin_write,
    compensate_rsvp_write, list_rsvps, live_gate_announcements_slash, normalize_event_link,
    now_iso, parse_attendance_occurrence, partition_rsvps, put_rsvp_with_audit,
    record_checkin_with_audit, require_manage_events, rsvp_event_full_text, rsvp_rate_limited_text,
    rsvp_saved_text_for_transition, rsvp_saved_text_for_transition_with_event, validate_event_id,
    validate_occurrence_id, AttendanceProof, CheckinWrite, ClassifierConfig, ClassifyInput,
    HandlerId, InteractionRouter, RsvpAudit, RsvpRecord, RsvpStatus, RsvpStoreError, SlashOutcome,
};

use crate::{
    brand::rsvp_reply_embed,
    executor::{ActionExecutor, DiscordError},
    interactions::{response_for_slash, route_interaction, RoutedInteraction},
};

/// Resolves attendance classification immediately before the fact write, not
/// when an interaction is acknowledged. Static callers can pass their config.
pub trait ClassifierProvider: std::fmt::Debug + Send + Sync {
    fn config_for_guild(&self, guild_id: &str) -> ClassifierConfig;
}

impl ClassifierProvider for ClassifierConfig {
    fn config_for_guild(&self, _guild_id: &str) -> ClassifierConfig {
        self.clone()
    }
}

/// Acknowledgement is separate from ordered effects: the gateway prepares
/// queued commands immediately, then completes them in dispatch order. The
/// private deferred fields can only be constructed after a successful callback.
///
/// The held [`Interaction`] embeds its callback token, so [`PreparedRsvp`]
/// never derives [`std::fmt::Debug`]: diagnostics name the owning handler and
/// whether a deferred completion is pending, never the credential.
pub struct PreparedRsvp {
    handled: bool,
    deferred: Option<(HandlerId, Interaction)>,
}

impl std::fmt::Debug for PreparedRsvp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRsvp")
            .field("handled", &self.handled)
            .field(
                "deferred",
                &self.deferred.as_ref().map(|(handler, _)| handler),
            )
            .finish()
    }
}

impl PreparedRsvp {
    /// Fenced-out interaction: no callback, no store work, no completion.
    pub(crate) fn ignored() -> Self {
        Self {
            handled: false,
            deferred: None,
        }
    }
}

/// Slash commands owned by the RSVP path. A refusal for any other command must
/// be answered by the shared routed path: this path ignores those names, so
/// leaving the refusal here would drop the denial silently.
#[must_use]
pub fn is_rsvp_command(name: &str) -> bool {
    matches!(name, "rsvp" | "rsvp-attendance" | "attendance")
}

pub async fn prepare_rsvp_interaction(
    router: &InteractionRouter,
    executor: &ActionExecutor,
    interaction: Interaction,
    announcements_live: bool,
) -> Result<PreparedRsvp, DiscordError> {
    let RoutedInteraction::Slash { name, outcome } = route_interaction(router, &interaction, None)
    else {
        return Ok(PreparedRsvp::ignored());
    };
    if !is_rsvp_command(name.as_str()) {
        return Ok(PreparedRsvp::ignored());
    }
    // Per-invocation live overlay: the caller resolves the announcements bit
    // from the live snapshot store-first over boot (this crate cannot read
    // the bot's poller snapshot); a stored `0` refuses with the disabled
    // reply before any defer.
    let outcome = live_gate_announcements_slash(outcome, announcements_live);
    if let Some(response) = response_for_slash(&outcome) {
        // Receipt callbacks wait out brief governed-lane occupancy instead of
        // dropping the acknowledgement; exhaustion still fails the command.
        executor
            .answer_interaction_with_blocked_retry(
                interaction.id.get(),
                &interaction.token,
                &response,
            )
            .await?;
        return Ok(PreparedRsvp {
            handled: true,
            deferred: None,
        });
    }
    let SlashOutcome::Handled { handler } = outcome else {
        return Ok(PreparedRsvp::ignored());
    };
    if !matches!(
        handler,
        HandlerId::Rsvp | HandlerId::RsvpAttendance | HandlerId::ScorecardAttendance
    ) {
        return Ok(PreparedRsvp::ignored());
    }
    executor
        .answer_interaction_with_blocked_retry(
            interaction.id.get(),
            &interaction.token,
            &InteractionResponse {
                kind: InteractionResponseType::DeferredChannelMessageWithSource,
                data: Some(InteractionResponseData {
                    flags: Some(MessageFlags::EPHEMERAL),
                    ..Default::default()
                }),
            },
        )
        .await?;
    Ok(PreparedRsvp {
        handled: true,
        deferred: Some((handler, interaction)),
    })
}

pub async fn complete_rsvp_interaction(
    prepared: PreparedRsvp,
    pool: &Pool<Postgres>,
    executor: &ActionExecutor,
    classifier: &dyn ClassifierProvider,
) -> Result<bool, DiscordError> {
    let Some((handler, interaction)) = prepared.deferred else {
        return Ok(prepared.handled);
    };
    let (result, event_link) =
        match execute(handler, pool, executor, classifier, &interaction).await {
            Ok(RsvpReply::Saved {
                text,
                guild_id,
                event_id,
            }) => {
                let button = Component::Button(Button {
                    custom_id: None,
                    disabled: false,
                    emoji: None,
                    id: None,
                    label: Some("Open event".to_owned()),
                    sku_id: None,
                    style: ButtonStyle::Link,
                    url: Some(format!("https://discord.com/events/{guild_id}/{event_id}")),
                });
                let row = Component::ActionRow(ActionRow {
                    components: vec![button],
                    id: None,
                });
                (Ok(text), Some([row]))
            }
            Ok(RsvpReply::Text(text)) => (Ok(text), None),
            Err(refusal) => (Err(refusal), None),
        };
    let embed = rsvp_reply_embed(result);
    executor
        .edit_interaction_response_embed_and_components_with_blocked_retry(
            interaction.application_id.get(),
            &interaction.token,
            &embed,
            event_link.as_ref().map(|row| row.as_slice()),
        )
        .await?;
    Ok(true)
}

#[cfg(test)]
mod reply_embed_tests {
    use super::*;
    use crate::brand::EmbedKind;

    #[test]
    fn outcomes_keep_the_existing_bound_and_text_only_footer() {
        for (result, kind) in [
            (Ok("Saved <t:123:f>".to_owned()), EmbedKind::Ok),
            (Err("Unable to save RSVP.".to_owned()), EmbedKind::Danger),
        ] {
            let embed = rsvp_reply_embed(result);
            assert_eq!(embed.color, Some(kind.color()));
            let footer = embed.footer.expect("footer");
            assert_eq!(footer.text, "Together We Own · Events");
            assert!(footer.icon_url.is_none());
        }
        let embed = rsvp_reply_embed(Ok("x".repeat(3000)));
        assert!(embed.description.expect("description").chars().count() <= 2000);
        let embed = rsvp_reply_embed(Ok("Saved <t:123:f>".to_owned()));
        assert_eq!(embed.description.as_deref(), Some("Saved <t:123:f>"));
    }
}

/// Returns false for another feature; authorization and acknowledgement must
/// succeed before any store or paced Discord read.
///
/// This combined path resolves no live announcements state: it prepares
/// live-on, so the router's boot outcome decides exactly as before.
/// Production RSVP runs the ordered prepare/complete split, where the
/// gateway passes the resolved live bit into `prepare`.
pub async fn handle_rsvp_interaction(
    router: &InteractionRouter,
    pool: &Pool<Postgres>,
    executor: &ActionExecutor,
    classifier: &dyn ClassifierProvider,
    interaction: &Interaction,
) -> Result<bool, DiscordError> {
    let prepared = prepare_rsvp_interaction(router, executor, interaction.clone(), true).await?;
    complete_rsvp_interaction(prepared, pool, executor, classifier).await
}

/// RA-01 live-membership gate: the acting (and, for host check-in, target)
/// member must currently belong to the interaction's guild. Only 404 means
/// absent; transport, authorization, rate-limit and malformed evidence fail
/// closed with no mutation or audit write. The `user.id` echo check keeps a
/// proxy/cache returning another member from passing the gate.
enum Membership {
    Current,
    Absent,
    Unavailable,
}

async fn guild_membership(executor: &ActionExecutor, guild_id: &str, user_id: &str) -> Membership {
    // Mutation-free evidence: a pre-wire admission-Blocked attempt waits out
    // brief governed-lane occupancy (mixed RSVP/custom contention) instead of
    // refusing. Every other outcome keeps the RA-01 fail-closed mapping.
    match executor
        .get_json_strict_with_blocked_retry(&format!("/guilds/{guild_id}/members/{user_id}"))
        .await
    {
        Ok(Some(member))
            if member
                .get("user")
                .and_then(|user| user.get("id"))
                .and_then(|id| id.as_str())
                == Some(user_id) =>
        {
            Membership::Current
        }
        Ok(Some(_)) => Membership::Unavailable,
        Ok(None) => Membership::Absent,
        Err(_) => Membership::Unavailable,
    }
}

/// RA-03 consistency contract (TOG-19773): every mutation path observes live
/// evidence immediately before its write and re-reads the same evidence
/// immediately after. Any loss, removal, or lookup/store failure refuses the
/// attempt, never a success reply. Lookup errors fail closed before any write;
/// store errors fail closed without a success reply; a loss racing the write is
/// compensated (the attempt's exact rows are deleted) and refused. If that
/// compensating delete fails, the refusal stands, the attempt's rows may
/// remain, and a `compensation_failed` diagnostic names the write. The
/// check-in fence re-reads the RA-02 anchor event plus the target membership.
/// Historical totals reads (`list_rsvps`) perform no lookup and no write.
async fn check_live_event(
    executor: &ActionExecutor,
    guild_id: &str,
    event_id: &str,
) -> Result<(), String> {
    let event = executor
        .get_scheduled_event(guild_id, event_id)
        .await?
        .ok_or("No scheduled event with that id exists in this server.")?;
    // A malformed or mismatched response is not evidence of a live event.
    if event["id"].as_str() != Some(event_id) || event["guild_id"].as_str() != Some(guild_id) {
        return Err("Discord returned an invalid scheduled event status.".to_owned());
    }
    match event["status"].as_u64() {
        Some(4) => Err("That scheduled event is cancelled.".to_owned()),
        Some(1..=3) => Ok(()),
        _ => Err("Discord returned an invalid scheduled event status.".to_owned()),
    }
}

/// RA-03 post-write fence for RSVP: the actor must still belong to the
/// guild and the event must still be live after the commit.
async fn revalidate_rsvp(
    executor: &ActionExecutor,
    guild_id: &str,
    event_id: &str,
    actor_id: &str,
) -> Result<(), String> {
    match guild_membership(executor, guild_id, actor_id).await {
        Membership::Current => {}
        Membership::Absent => {
            return Err("You are no longer a member of this server.".to_owned());
        }
        Membership::Unavailable => {
            return Err("Unable to verify server membership.".to_owned());
        }
    }
    check_live_event(executor, guild_id, event_id).await
}

/// RA-03 post-write fence for host check-in: the RA-02 anchor event must
/// still be live and the target must still belong to the guild after the
/// commit. The acting host needs no membership re-read: authority on this
/// path is Manage Events, checked pre-write, not guild belonging.
async fn revalidate_attendance(
    executor: &ActionExecutor,
    guild_id: &str,
    anchor_event_id: &str,
    target_id: &str,
) -> Result<(), String> {
    check_live_event(executor, guild_id, anchor_event_id).await?;
    match guild_membership(executor, guild_id, target_id).await {
        Membership::Current => Ok(()),
        Membership::Absent => Err("That member is no longer in this server.".to_owned()),
        Membership::Unavailable => Err("Unable to verify attendance membership.".to_owned()),
    }
}

#[derive(Debug)]
enum RsvpReply {
    Text(String),
    Saved {
        text: String,
        guild_id: String,
        event_id: String,
    },
}

async fn execute(
    handler: HandlerId,
    pool: &Pool<Postgres>,
    executor: &ActionExecutor,
    classifier: &dyn ClassifierProvider,
    interaction: &Interaction,
) -> Result<RsvpReply, String> {
    // Fail closed: only the RSVP handlers execute here. A foreign handler id
    // (an unregistered or sibling-slice id reaching this dispatcher) refuses
    // with the existing invalid-payload string before any store or network
    // work, never a panic.
    if !matches!(
        handler,
        HandlerId::Rsvp | HandlerId::RsvpAttendance | HandlerId::ScorecardAttendance
    ) {
        return Err("Invalid command payload.".to_owned());
    }
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref() else {
        return Err("Invalid command payload.".to_owned());
    };
    let guild_id = interaction
        .guild_id
        .ok_or("This command requires a guild.")?
        .to_string();
    // Strict option decoding: exactly one option per name, at the expected
    // type. A duplicated or mistyped option refuses with the existing
    // missing/invalid text before any lookup or write — silently taking the
    // first string match would let a forged duplicate smuggle a value past
    // the member's visible picker state.
    let single_option = |name: &str| -> Result<&CommandOptionValue, String> {
        let mut found: Option<&CommandOptionValue> = None;
        for option in &data.options {
            if option.name == name {
                if found.is_some() {
                    return Err(format!("Missing or invalid {name} option."));
                }
                found = Some(&option.value);
            }
        }
        found.ok_or_else(|| format!("Missing or invalid {name} option."))
    };
    let string_option = |name: &str| -> Result<&str, String> {
        match single_option(name)? {
            CommandOptionValue::String(value) => Ok(value.as_str()),
            _ => Err(format!("Missing or invalid {name} option.")),
        }
    };
    match handler {
        HandlerId::Rsvp | HandlerId::RsvpAttendance => {
            // A pasted event link normalizes to its numeric id; anything else
            // falls through to the existing id validation, which refuses
            // malformed input with the legacy error before any lookup or write.
            let raw_reference = string_option("event-id")?;
            let (reference, pasted_link) = match normalize_event_link(raw_reference, &guild_id) {
                Some(event_id) => (event_id, true),
                None => (raw_reference.to_owned(), false),
            };
            let event_id = validate_event_id(&reference).map_err(|e| e.to_string())?;
            // Legacy totals read persisted responses even after cancellation or
            // deletion; only an RSVP mutation requires live-event validation.
            if handler == HandlerId::RsvpAttendance {
                let actor_id = interaction
                    .author_id()
                    .ok_or("Missing command member.")?
                    .to_string();
                let rows = list_rsvps(pool, &guild_id, &event_id)
                    .await
                    .map_err(|_| "Unable to read RSVP totals.")?;
                // Reuse the same guild/event snapshot as the totals: no extra
                // query, live lookup, write or write-budget admission.
                let personal = match rows.iter().find(|row| {
                    row.guild_id == guild_id && row.event_id == event_id && row.user_id == actor_id
                }) {
                    Some(row) => {
                        let saved_at = time::OffsetDateTime::parse(
                            &row.responded_at,
                            &time::format_description::well_known::Rfc3339,
                        )
                        .map_err(|_| "Unable to read RSVP totals.")?;
                        let status = match row.status {
                            RsvpStatus::Going => "Going",
                            RsvpStatus::Interested => "Interested",
                            RsvpStatus::Declined => "Declined",
                        };
                        format!(
                            "Your saved response: {status}\nSaved: <t:{}:f>",
                            saved_at.unix_timestamp()
                        )
                    }
                    None => "You have no saved response for this event.".to_owned(),
                };
                return Ok(RsvpReply::Text(format!(
                    "Stored RSVPs for event `{event_id}`\n{}\n{personal}\nHistorical saved responses; live event availability is not checked.",
                    attendance_totals_text(&partition_rsvps(&rows))
                )));
            }
            let status = RsvpStatus::parse(string_option("status")?).map_err(|e| e.to_string())?;
            let actor_id = interaction
                .author_id()
                .ok_or("Missing command member.")?
                .to_string();
            // Membership precedes the event lookup so a departed member or a
            // failed lookup learns nothing about the event and writes nothing.
            match guild_membership(executor, &guild_id, &actor_id).await {
                Membership::Current => {}
                Membership::Absent => {
                    return Err("You are no longer a member of this server.".to_owned());
                }
                Membership::Unavailable => {
                    return Err("Unable to verify server membership.".to_owned());
                }
            }
            check_live_event(executor, &guild_id, &event_id).await?;
            let record = RsvpRecord {
                guild_id,
                event_id,
                user_id: actor_id,
                status,
                responded_at: now_iso(),
            };
            // The response and its required audit row commit in one
            // transaction: a failed audit insert rolls the response back,
            // so no partial write can survive this path.
            let audit_id = format!("rsvp:{}", interaction.id);
            let transition =
                put_rsvp_with_audit(pool, &record, &RsvpAudit::for_rsvp(&audit_id, &record))
                    .await
                    .map_err(|err| match err {
                        RsvpStoreError::EventAtCapacity => rsvp_event_full_text(),
                        RsvpStoreError::RsvpRateLimited => rsvp_rate_limited_text(),
                        // A failed audit insert refuses with the pre-existing
                        // audit text; response-step failures keep the
                        // pre-existing save text.
                        RsvpStoreError::AuditDb(_) => "Unable to audit RSVP.".to_owned(),
                        // Occurrence capacity and retention floors cannot come
                        // out of an RSVP write; transport/parse failures stay
                        // generic. Every variant is mapped: a refused or failed
                        // write is never reported as saved.
                        RsvpStoreError::OccurrenceAtCapacity
                        | RsvpStoreError::CutoffTooRecent
                        | RsvpStoreError::Db(_)
                        | RsvpStoreError::UnknownStatus(_) => "Unable to save RSVP.".to_owned(),
                    })?;
            // RA-03 race fence: the event or membership may have vanished
            // between the pre-write lookups and the commit. Re-read the same
            // evidence; on loss or lookup failure compensate (a first
            // response is removed, a re-response restores the member's exact
            // prior row) and refuse.
            if let Err(refusal) = revalidate_rsvp(
                executor,
                &record.guild_id,
                &record.event_id,
                &record.user_id,
            )
            .await
            {
                if compensate_rsvp_write(
                    pool,
                    &record.guild_id,
                    &record.event_id,
                    &record.user_id,
                    &record.responded_at,
                    &audit_id,
                    transition.previous_response(),
                )
                .await
                .is_err()
                {
                    tracing::error!(
                        msg = "compensation_failed",
                        write = "rsvp",
                        "refusal kept; compensating RSVP write failed"
                    );
                }
                return Err(refusal);
            }
            if let Some(webhook) = &executor.rsvp_webhook {
                webhook.changed(&record, &transition, interaction.id.get());
            }
            // The copy comes from the committed transition alone (first,
            // changed or saved again). Pasted links confirm with the stable
            // numeric identity they normalized to; a first response with a raw
            // id keeps the legacy sentence byte-identical.
            let text = if pasted_link {
                rsvp_saved_text_for_transition_with_event(&transition, &record.event_id)
            } else {
                rsvp_saved_text_for_transition(&transition)
            };
            Ok(RsvpReply::Saved {
                text,
                guild_id: record.guild_id,
                event_id: record.event_id,
            })
        }
        HandlerId::ScorecardAttendance => {
            // RA-02: Manage Events first, for every host check-in including
            // self-select. Selecting oneself takes this same path — there is
            // no unprivileged self-check-in branch — and the proof below stays
            // `HostCheckin` on all of them.
            require_manage_events(
                interaction
                    .member
                    .as_ref()
                    .and_then(|m| m.permissions)
                    .map_or(0, |p| p.bits()),
            )
            .map_err(|e| e.to_string())?;
            // A pasted event link normalizes to its bare numeric id; anything
            // else falls through to the existing occurrence parsing, which
            // refuses bare slugs and malformed input before any network or
            // store work.
            let raw_occurrence = string_option("event-occurrence")?;
            let reference = normalize_event_link(raw_occurrence, &guild_id)
                .unwrap_or_else(|| raw_occurrence.to_owned());
            let occurrence = validate_occurrence_id(&reference).map_err(|e| e.to_string())?;
            // Trusted guild-scoped occurrence form (RA-02): a bare event id or
            // `{event_id}:{label}`. Bare slugs refuse here, before any network
            // or store work.
            let resolved = parse_attendance_occurrence(&occurrence).map_err(|e| e.to_string())?;
            let member_id = match single_option("member")? {
                CommandOptionValue::User(id) => *id,
                _ => return Err("Missing or invalid member option.".to_owned()),
            };
            // Discord resolves the selected User; fail closed before any
            // network rather than looking up a forged id.
            let user_known = data
                .resolved
                .as_ref()
                .is_some_and(|r| r.users.contains_key(&member_id));
            if !user_known {
                return Err("Unable to resolve attendance member.".to_owned());
            }
            // Trusted guild-scoped event binding (RA-02): the anchor must be a
            // live scheduled event in this guild. Unknown, foreign, cancelled
            // or unreadable events refuse with zero writes, mirroring the
            // `/rsvp` event-gate replies.
            let event = executor
                .get_scheduled_event(&guild_id, &resolved.anchor_event_id)
                .await?
                .ok_or("No scheduled event with that id exists in this server.")?;
            // A malformed or mismatched response is not evidence of a live event.
            if event["id"].as_str() != Some(resolved.anchor_event_id.as_str())
                || event["guild_id"].as_str() != Some(&guild_id)
            {
                return Err("Discord returned an invalid scheduled event status.".to_owned());
            }
            match event["status"].as_u64() {
                Some(4) => return Err("That scheduled event is cancelled.".to_owned()),
                Some(1..=3) => {}
                _ => return Err("Discord returned an invalid scheduled event status.".to_owned()),
            }
            // RA-01 acting-host gate: the invoker must currently belong to the
            // interaction's guild. It runs after the landed RA-02 event
            // binding so that block stays verbatim, and still precedes every
            // attendance write. A self check-in skips this lookup: the live
            // target read below verifies the same membership.
            let actor_id = interaction
                .author_id()
                .ok_or("Missing command member.")?
                .to_string();
            if member_id.to_string() != actor_id {
                match guild_membership(executor, &guild_id, &actor_id).await {
                    Membership::Current => {}
                    Membership::Absent => {
                        return Err(
                            "You must still be a member of this server to record attendance."
                                .to_owned(),
                        );
                    }
                    Membership::Unavailable => {
                        return Err("Unable to verify server membership.".to_owned());
                    }
                }
            }
            // Current guild membership, live (RA-02): the resolved User proves
            // identity, not membership. A 404 is a departed, never-joined or
            // cross-guild target; transport or shape failures fail closed. The
            // bot flag comes from the same live read so a stale resolved copy
            // can never smuggle a bot into human attendance.
            let member_id_str = member_id.to_string();
            let live_member = executor
                .get_json_strict(&format!("/guilds/{guild_id}/members/{member_id_str}"))
                .await
                .map_err(|_| "Unable to verify attendance member.")?
                .ok_or("That member is not in this server.")?;
            let live_user = live_member
                .get("user")
                .ok_or_else(|| "Unable to verify attendance member.".to_owned())?;
            if live_user.get("id").and_then(serde_json::Value::as_str)
                != Some(member_id_str.as_str())
            {
                return Err("Unable to verify attendance member.".to_owned());
            }
            let member_is_bot = match live_user.get("bot") {
                // Discord omits this optional field for humans, but a present
                // non-boolean value cannot establish a classification.
                None => false,
                Some(value) => value
                    .as_bool()
                    .ok_or("Unable to verify attendance member.")?,
            };
            let config = classifier.config_for_guild(&guild_id);
            let verdict = classify(
                &config,
                &ClassifyInput {
                    guild_id: guild_id.clone(),
                    actor_id: member_id_str.clone(),
                    is_bot: member_is_bot,
                    webhook_id: None,
                    is_staff_automation: false,
                    is_raid: false,
                    is_staging: false,
                    is_test: false,
                },
            );
            // The attendance fact and its required audit row commit in one
            // transaction: a failed audit insert rolls the fact back, so no
            // partial write can survive this path. The audit id carries the
            // interaction id (`checkin:<interaction id>`), reusing the RSVP
            // idempotency pattern.
            let occurred_at = now_iso();
            let audit_id = format!("checkin:{}", interaction.id);
            let (inserted, audit_inserted) = record_checkin_with_audit(
                pool,
                &CheckinWrite {
                    guild_id: guild_id.clone(),
                    event_occurrence_id: resolved.canonical_id.clone(),
                    member_id: member_id_str.clone(),
                    occurred_at: occurred_at.clone(),
                    proof: AttendanceProof::HostCheckin,
                    classifier_version: verdict.classifier_version,
                    classification: verdict.classification,
                    matched_rule: verdict.matched_rule,
                },
                &RsvpAudit::for_checkin(
                    &audit_id,
                    &guild_id,
                    &actor_id,
                    &resolved.canonical_id,
                    &member_id_str,
                    &occurred_at,
                ),
            )
            .await
            .map_err(|err| match err {
                RsvpStoreError::OccurrenceAtCapacity => checkin_occurrence_full_text(),
                // A failed audit insert refuses with the pre-existing
                // unattributed text; fact-step failures keep it too. Event
                // capacity, RSVP rate and retention floors cannot come out
                // of a check-in write; transport failures stay generic.
                // Every variant is mapped: a refused or failed write is never
                // reported as recorded.
                RsvpStoreError::EventAtCapacity
                | RsvpStoreError::RsvpRateLimited
                | RsvpStoreError::CutoffTooRecent
                | RsvpStoreError::Db(_)
                | RsvpStoreError::AuditDb(_)
                | RsvpStoreError::UnknownStatus(_) => "Attendance was not recorded.".to_owned(),
            })?;
            if !inserted {
                return Ok(RsvpReply::Text(checkin_duplicate_text(
                    &member_id_str,
                    &resolved.canonical_id,
                )));
            }
            // A retried audit id dedupes while the fact still records: name
            // the collision at DEBUG instead of discarding the boolean. The
            // fields carry only the audit id — never the interaction token.
            if !audit_inserted {
                tracing::debug!(
                    msg = "checkin_audit_duplicate",
                    audit_id = %audit_id,
                );
            }
            // RA-03 race fence: the anchor event or target membership may have
            // vanished between the pre-write RA-02 reads and the commit. The
            // `record_checkin_with_audit` transaction only bounds the
            // occurrence count — it cannot see Discord-side removal — so
            // re-read the same live evidence here; on loss or lookup failure
            // compensate (delete exactly this attempt's fact, plus its audit
            // row only when this attempt inserted it — a deduped audit id
            // belongs to the earlier attempt) and refuse. Duplicates return
            // above without revalidation: they wrote nothing.
            if let Err(refusal) = revalidate_attendance(
                executor,
                &guild_id,
                &resolved.anchor_event_id,
                &member_id_str,
            )
            .await
            {
                if compensate_checkin_write(
                    pool,
                    &checkin_idempotency_key(&resolved.canonical_id, &member_id_str),
                    audit_inserted.then_some(audit_id.as_str()),
                )
                .await
                .is_err()
                {
                    tracing::error!(
                        msg = "compensation_failed",
                        write = "checkin",
                        "refusal kept; compensating check-in write failed"
                    );
                }
                return Err(refusal);
            }
            Ok(RsvpReply::Text(checkin_recorded_text(
                &member_id_str,
                &resolved.canonical_id,
            )))
        }
        _ => Err("Invalid command payload.".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn foreign_handler_id_fails_closed_without_writes_or_panic() {
        // Real dispatcher (`execute`) with a foreign handler id: must refuse
        // with the existing invalid-payload string, never panic. The pool is
        // closed and the executor points at an unroutable loopback, so any
        // store or network touch would fail differently — the refusal proves
        // neither was reached.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("lazy pool");
        pool.close().await;
        let executor = ActionExecutor::with_proxy(
            "rsvp-foreign-handler-fixture".into(),
            Some("http://127.0.0.1:1".into()),
        )
        .expect("loopback executor");
        let classifier = ClassifierConfig::default();
        let interaction: Interaction = serde_json::from_value(serde_json::json!({
            "application_id": "1111", "authorizing_integration_owners": {"0": "2222"},
            "id": "100", "token": "synthetic-secret-token", "type": 2,
            "version": 1, "attachment_size_limit": 10485760, "guild_id": "2222",
            "member": {"permissions": "0", "roles": [], "deaf": false, "mute": false,
                "flags": 0, "user": {"id": "77", "username": "human", "discriminator": "0"}},
            "data": {"id": "4444", "name": "rsvp", "type": 1, "options": []}
        }))
        .expect("wire interaction");
        for handler in [HandlerId::Rank, HandlerId::Lfg] {
            let err = execute(handler, &pool, &executor, &classifier, &interaction)
                .await
                .expect_err("foreign handler must refuse");
            assert_eq!(
                err, "Invalid command payload.",
                "{handler:?} must fail closed"
            );
        }
    }

    #[test]
    fn prepared_debug_names_the_handler_never_the_callback_token() {
        let interaction: Interaction = serde_json::from_value(serde_json::json!({
            "application_id": "1111", "authorizing_integration_owners": {"0": "2222"},
            "id": "100", "token": "synthetic-secret-token", "type": 2,
            "version": 1, "attachment_size_limit": 10485760, "guild_id": "2222",
            "member": {"permissions": "0", "roles": [], "deaf": false, "mute": false,
                "flags": 0, "user": {"id": "77", "username": "human", "discriminator": "0"}},
            "data": {"id": "4444", "name": "rsvp", "type": 1, "options": []}
        }))
        .expect("wire interaction");
        for prepared in [
            PreparedRsvp::ignored(),
            PreparedRsvp {
                handled: true,
                deferred: Some((HandlerId::Rsvp, interaction)),
            },
        ] {
            let shown = format!("{prepared:?}");
            assert!(!shown.contains("synthetic-secret-token"), "{shown}");
            assert!(shown.contains("PreparedRsvp"), "{shown}");
        }
    }
}

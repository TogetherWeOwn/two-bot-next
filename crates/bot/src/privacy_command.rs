//! Member privacy self-serve (`/privacy opt-out` / `opt-in` / `status`;
//! parity §1 row 32).
//!
//! Thin wiring over the reviewed `two_bot_cutover::privacy` service: decode
//! the subcommand → confirm the guild plus the invoker identity → run the
//! service on the runtime pool → ephemeral completion. Routing (the `Always`
//! gate, the guild fence and the open-to-everyone permission row) happens in
//! the shared router before this runs, so the handler assumes an authorized
//! guild invocation and still refuses a guild-less interaction itself.
//!
//! The subject is always the invoker: the published definition carries no
//! target option, so one member can never purge another member's rows and no
//! caller-supplied ID ever reaches the service. The audit actor is the fixed
//! `member:self-serve` label — never a subject ID, count, content or secret
//! (the scope columns already name the pair, like every other receipt).
//!
//! Repeat taps never retake the purge's write-blocking table locks: under
//! the shared pair lock, an already-suppressed pair gets the already-opted-out
//! reply, and a pair with a purge receipt younger than the cooldown gets the
//! cooldown reply. Either early return writes no new receipt; only a fresh
//! purge takes the table locks and deletes.

use sqlx::{Pool, Postgres};
use twilight_model::application::interaction::{
    application_command::{CommandDataOption, CommandOptionValue},
    Interaction,
};
use two_bot_core::voice_seeding_store::{
    leaderboard_opted_out, set_leaderboard_opt_out, HideSource,
};
use two_bot_cutover::{
    db::CutoverDb,
    privacy::{
        analytics_settings, is_opted_out, opt_back_in, opt_out_member_with_cooldown, OptOutOutcome,
    },
};
use two_bot_discord::ActionExecutor;

use crate::command_runtime::actor_id;
use crate::db_log::{db_class, discord_class};

/// Fixed audit actor for member self-serve: role attribution, never a
/// subject ID (see `docs/privacy.md`: the subject lives only in the scope
/// columns, never in the actor label).
const MEMBER_SELF_SERVE_ACTOR: &str = "member:self-serve";

/// Safe reply when the store fails — never leak sqlx internals to Discord.
pub(crate) const STORE_FAILURE_REPLY: &str = "Privacy command failed; try again.";

const LEADERBOARD_FAILURE_REPLY: &str = "Your Discord leaderboard choice could not be confirmed, \
     so do not assume it changed. Wait a few minutes, then run the command again. \
     If it keeps failing, message a server moderator privately.";

const STATUS_FAILURE_REPLY: &str = "Your privacy settings could not be read, \
     so this does not tell you whether you are hidden. Wait a few minutes, then run \
     `/privacy status` again. If it keeps failing, message a server moderator privately.";

/// Four choices can hide a member and these replies read only one of them, so
/// they never say whether the member appears.
const OTHER_HIDES_NOTICE: &str = "This is only your Discord choice. You may still be hidden if \
     you hid yourself on the website, opted out of analytics, or a moderator hid you at your \
     request. Website changes normally reach Discord within about 10 minutes and can take longer.";

/// The agreed reply for a hidden member. True during a pause too: ranks are
/// then withheld from everyone, the member included.
macro_rules! own_rank {
    () => {
        "When ranks are available, only you can see your own rank with `/rank`."
    };
}

/// The analytics opt-out deletes stored activity and is one of the four hides.
macro_rules! opted_out_activity {
    () => {
        concat!(
            "Your stored activity here was deleted and future activity will not be stored. \
             While you are opted out, you are also hidden from leaderboards here and on the \
             website. ",
            own_rank!(),
            " "
        )
    };
}

const DISCORD_HIDE_REPLY: &str = concat!(
    "Your rank and leaderboard entries are hidden from everyone else in this server. ",
    own_rank!()
);

pub(crate) const GUILD_ONLY_REPLY: &str = "This command only works in a server.";

pub(crate) const UNKNOWN_MEMBER_REPLY: &str = "Could not identify you for this server; try again.";

const USAGE_REPLY: &str = "Use `/privacy opt-out`, `/privacy opt-in`, `/privacy status`, `/privacy leaderboard-opt-out`, `/privacy leaderboard-opt-in`, `/privacy delete`, `/privacy deletion-status`, or `/privacy deletion-receipt`.";

/// Purge cooldown for member self-serve: a pair with a purge receipt younger
/// than this window gets the cooldown reply instead of a fresh locking
/// purge, so alternating opt-in/opt-out cannot loop the write-blocking
/// locks. Assisted operator calls go through the service directly and are
/// unaffected.
const OPT_OUT_COOLDOWN_MINUTES: i32 = 10;

/// The scope notice every analytics reply carries verbatim: the choice is
/// per-member, per-server analytics only, the server's analytics switches
/// still gate collection, and moderation, safety and delivery records are
/// never touched by an opt-out, opt-in or status read (see
/// `docs/privacy.md`). Repeating it on fresh, repeat, cooldown, opt-in and
/// status replies keeps one reply from implying a broader erasure than
/// another.
const ANALYTICS_SCOPE_NOTICE: &str = "Analytics settings apply only to your analytics in this \
     server; server switches still apply, and moderation, safety and delivery records are unchanged.";

pub(crate) const ALREADY_OPTED_OUT_REPLY: &str = concat!(
    "You are already opted out of analytics for this server. ",
    opted_out_activity!(),
    "Analytics settings apply only to your analytics in this server; server switches still \
     apply, and moderation, safety and delivery records are unchanged. \
     Use `/privacy opt-in` to resume."
);

const OPT_OUT_COOLDOWN_REPLY: &str = "You recently changed your privacy setting; \
     try `/privacy opt-out` again in a few minutes. \
     Analytics settings apply only to your analytics in this server; server switches still \
     apply, and moderation, safety and delivery records are unchanged.";

fn opt_out_reply(outcome: &OptOutOutcome) -> &'static str {
    match outcome {
        OptOutOutcome::OptedOut(_) => concat!(
            "You are opted out of analytics for this server. ",
            opted_out_activity!(),
            "Analytics settings apply only to your analytics in this server; server switches \
             still apply, and moderation, safety and delivery records are unchanged. \
             Use `/privacy opt-in` to resume."
        ),
        OptOutOutcome::AlreadyOptedOut => ALREADY_OPTED_OUT_REPLY,
        OptOutOutcome::Cooldown => OPT_OUT_COOLDOWN_REPLY,
    }
}

/// The `/privacy` subcommand the interaction invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrivacyAction {
    OptOut,
    OptIn,
    LeaderboardOptOut,
    LeaderboardOptIn,
    Status,
    DeletionRequest,
    DeletionStatus,
    DeletionReceipt,
    Invalid,
}

/// Request-id byte bound enforced by the deletion service; mirrored here so
/// a malformed id is corrected at decode, before any database access.
const MAX_REQUEST_ID_LEN: usize = 128;

/// The deletion service treats the request id as opaque text with exactly
/// these bounds: nonblank, at most [`MAX_REQUEST_ID_LEN`] bytes, no control
/// characters (`two_bot_cutover::deletion_intake`). No prefix or hash grammar
/// is imposed and the value is never trimmed before it reaches the service.
fn valid_request_id(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_REQUEST_ID_LEN
        && !value.chars().any(|c| c.is_control())
}

/// The one accepted nested shape on the two lookup subcommands: exactly one
/// `request-id` option holding valid text. Absent, duplicated, additional or
/// wrong-typed options are all malformed.
fn nested_request_id(children: &[CommandDataOption]) -> Option<&str> {
    let [only] = children else { return None };
    if only.name != "request-id" {
        return None;
    }
    let CommandOptionValue::String(value) = &only.value else {
        return None;
    };
    valid_request_id(value).then_some(value.as_str())
}

/// Decode the invoked subcommand from the complete published shape: exactly
/// one recognized subcommand, no nested options on the optionless actions,
/// and exactly the required request-id option on the two lookups. Anything
/// missing, additional, duplicated or mistyped is ambiguous and refuses
/// before any database access.
pub(crate) fn privacy_action(interaction: &Interaction) -> PrivacyAction {
    let Interaction {
        data:
            Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)),
        ..
    } = interaction
    else {
        return PrivacyAction::Invalid;
    };
    let [only] = data.options.as_slice() else {
        return PrivacyAction::Invalid;
    };
    let CommandOptionValue::SubCommand(children) = &only.value else {
        return PrivacyAction::Invalid;
    };
    match only.name.as_str() {
        "opt-out" if children.is_empty() => PrivacyAction::OptOut,
        "opt-in" if children.is_empty() => PrivacyAction::OptIn,
        "leaderboard-opt-out" if children.is_empty() => PrivacyAction::LeaderboardOptOut,
        "leaderboard-opt-in" if children.is_empty() => PrivacyAction::LeaderboardOptIn,
        "status" if children.is_empty() => PrivacyAction::Status,
        "delete" if children.is_empty() => PrivacyAction::DeletionRequest,
        "deletion-status" if nested_request_id(children).is_some() => PrivacyAction::DeletionStatus,
        "deletion-receipt" if nested_request_id(children).is_some() => {
            PrivacyAction::DeletionReceipt
        }
        _ => PrivacyAction::Invalid,
    }
}

/// Read the nested request id from a deletion-status or deletion-receipt
/// interaction, under the same complete shape [`privacy_action`] requires.
pub(crate) fn deletion_request_id(interaction: &Interaction) -> Option<&str> {
    let Interaction {
        data:
            Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)),
        ..
    } = interaction
    else {
        return None;
    };
    let [only] = data.options.as_slice() else {
        return None;
    };
    if !matches!(only.name.as_str(), "deletion-status" | "deletion-receipt") {
        return None;
    }
    let CommandOptionValue::SubCommand(children) = &only.value else {
        return None;
    };
    nested_request_id(children)
}

/// Complete the original ephemeral defer with `content`.
pub(crate) async fn finish(
    executor: &ActionExecutor,
    interaction: &Interaction,
    content: impl AsRef<str>,
) {
    if let Err(err) = executor
        .edit_interaction_response(
            interaction.application_id.get(),
            &interaction.token,
            content.as_ref(),
            two_bot_discord::LanePolicy::Receipt,
        )
        .await
    {
        tracing::warn!(interaction_id = %interaction.id.get(), reason = discord_class(&err), "privacy reply edit failed");
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled {
        "on"
    } else {
        "off"
    }
}

/// `/privacy`: run the invoked subcommand for the invoker in this guild.
/// The caller defers first; every path below completes the defer with one
/// ephemeral edit and writes nothing for anyone but the invoker.
pub(crate) async fn privacy_command(
    pool: &Pool<Postgres>,
    executor: &ActionExecutor,
    interaction: &Interaction,
    dismiss: Option<&crate::command_runtime::DismissMemberBeacon>,
    forget_milestones: Option<&crate::command_runtime::ForgetMemberMilestones>,
) {
    let Some(guild) = interaction.guild_id.map(|id| id.get()) else {
        finish(executor, interaction, GUILD_ONLY_REPLY).await;
        return;
    };
    let Ok(member_id) = actor_id(interaction).parse::<u64>() else {
        finish(executor, interaction, UNKNOWN_MEMBER_REPLY).await;
        return;
    };
    let guild_id = guild.to_string();
    let member = member_id.to_string();
    let db = CutoverDb::from_pool(pool.clone());
    match privacy_action(interaction) {
        action @ (PrivacyAction::LeaderboardOptOut | PrivacyAction::LeaderboardOptIn) => {
            let hidden = action == PrivacyAction::LeaderboardOptOut;
            let written =
                set_leaderboard_opt_out(pool, guild, member_id, HideSource::Discord, hidden).await;
            let reply = match written {
                Ok(_) if hidden => DISCORD_HIDE_REPLY.to_owned(),
                Ok(_) => format!(
                    "Your Discord leaderboard hide is off for this server. {OTHER_HIDES_NOTICE}"
                ),
                Err(err) => {
                    two_bot_core::interaction_scope::record_failure("privacy_store");
                    tracing::warn!(reason = db_class(&err), "leaderboard privacy update failed");
                    LEADERBOARD_FAILURE_REPLY.to_owned()
                }
            };
            finish(executor, interaction, reply).await;
        }
        PrivacyAction::OptOut => {
            match opt_out_member_with_cooldown(
                &db,
                &guild_id,
                &member,
                MEMBER_SELF_SERVE_ACTOR,
                OPT_OUT_COOLDOWN_MINUTES,
            )
            .await
            {
                Ok(outcome) => {
                    if let (
                        OptOutOutcome::OptedOut(_) | OptOutOutcome::AlreadyOptedOut,
                        Some(forget),
                    ) = (&outcome, forget_milestones)
                    {
                        forget(guild, member_id);
                    }
                    finish(executor, interaction, opt_out_reply(&outcome)).await;
                }
                Err(err) => {
                    two_bot_core::interaction_scope::record_failure("privacy_store");
                    tracing::warn!(reason = db_class(&err), "privacy opt-out failed");
                    finish(executor, interaction, STORE_FAILURE_REPLY).await;
                }
            }
        }
        PrivacyAction::OptIn => match opt_back_in(&db, &guild_id, &member).await {
            Ok(true) => {
                if let Some(forget) = forget_milestones {
                    forget(guild, member_id);
                }
                finish(
                    executor,
                    interaction,
                    format!(
                        "Analytics persistence is back on for this server. \
                         Rows deleted while you were opted out are not restored. \
                         {ANALYTICS_SCOPE_NOTICE}"
                    ),
                )
                .await;
            }
            Ok(false) => {
                finish(
                    executor,
                    interaction,
                    format!(
                        "You were not opted out; analytics persistence was already on for this server. \
                         {ANALYTICS_SCOPE_NOTICE}"
                    ),
                )
                .await;
            }
            Err(err) => {
                two_bot_core::interaction_scope::record_failure("privacy_store");
                tracing::warn!(reason = db_class(&err), "privacy opt-in failed");
                finish(executor, interaction, STORE_FAILURE_REPLY).await;
            }
        },
        PrivacyAction::Status => {
            let (suppressed, switches, leaderboard_hidden) = tokio::join!(
                is_opted_out(&db, &guild_id, &member),
                analytics_settings(&db, &guild_id),
                leaderboard_opted_out(pool, guild, member_id, HideSource::Discord),
            );
            match (suppressed, switches, leaderboard_hidden) {
                (Ok(suppressed), Ok((presence, activity, voice)), Ok(leaderboard_hidden)) => {
                    finish(
                        executor,
                        interaction,
                        format!(
                            "Analytics for you in this server: {}. \
                             Server switches: presence {}, activity {}, voice {}. \
                             {ANALYTICS_SCOPE_NOTICE}\n\
                             Your Discord leaderboard hide is {} for this server. {OTHER_HIDES_NOTICE}",
                            if suppressed { "opted out" } else { "on" },
                            on_off(presence),
                            on_off(activity),
                            on_off(voice),
                            on_off(leaderboard_hidden),
                        ),
                    )
                    .await;
                }
                (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
                    two_bot_core::interaction_scope::record_failure("privacy_store");
                    tracing::warn!(reason = db_class(&err), "privacy status failed");
                    finish(executor, interaction, STATUS_FAILURE_REPLY).await;
                }
            }
        }
        PrivacyAction::DeletionRequest => {
            let interaction_id = interaction.id.get().to_string();
            match two_bot_cutover::deletion_intake::request_member_deletion(
                pool,
                &guild_id,
                &member,
                &interaction_id,
            )
            .await
            {
                Ok(ack) => {
                    if let ("pending", Some(dismiss)) = (ack.status.as_str(), dismiss) {
                        dismiss(guild, member_id);
                    }
                    let reply = match ack.status.as_str() {
                        "pending" => format!(
                            "Your deletion request was accepted and queued as pending. This is not a completion receipt; use `/privacy deletion-status` with request id `{}` to check progress.",
                            ack.request_id
                        ),
                        "completed" => format!(
                            "Your deletion request `{}` was already accepted. This is not a completion receipt; use `/privacy deletion-status` with this request id to check its current status.",
                            ack.request_id
                        ),
                        _ => STORE_FAILURE_REPLY.to_owned(),
                    };
                    finish(executor, interaction, reply).await;
                }
                Err(err) => {
                    if !matches!(err, sqlx::Error::InvalidArgument(_)) {
                        two_bot_core::interaction_scope::record_failure("privacy_store");
                    }
                    tracing::warn!(reason = db_class(&err), "privacy deletion request failed");
                    finish(executor, interaction, STORE_FAILURE_REPLY).await;
                }
            }
        }
        PrivacyAction::DeletionStatus => {
            let Some(request_id) = deletion_request_id(interaction) else {
                finish(executor, interaction, USAGE_REPLY).await;
                return;
            };
            match two_bot_cutover::deletion_intake::deletion_status_for_requester(
                pool, &guild_id, &member, request_id,
            )
            .await
            {
                Ok(status) => {
                    finish(
                        executor,
                        interaction,
                        format!(
                            "Deletion request `{}` is {}. Requested at {} (Unix seconds).{}",
                            status.request_id,
                            status.status,
                            status.requested_at_unix,
                            if status.overdue {
                                " It is past the 72-hour service objective."
                            } else {
                                ""
                            }
                        ),
                    )
                    .await;
                }
                Err(err) => {
                    if !matches!(err, sqlx::Error::InvalidArgument(_)) {
                        two_bot_core::interaction_scope::record_failure("privacy_store");
                    }
                    tracing::warn!(reason = db_class(&err), "privacy deletion status failed");
                    finish(executor, interaction, STORE_FAILURE_REPLY).await;
                }
            }
        }
        PrivacyAction::DeletionReceipt => {
            let Some(request_id) = deletion_request_id(interaction) else {
                finish(executor, interaction, USAGE_REPLY).await;
                return;
            };
            match two_bot_cutover::deletion_intake::deletion_receipt_for_requester(
                pool, &guild_id, &member, request_id,
            )
            .await
            {
                Ok(receipt) => {
                    finish(
                        executor,
                        interaction,
                        format!(
                            "Deletion receipt `{}` completed at {} (Unix seconds). Scope: {}. Retained limits: {}",
                            receipt.receipt_id,
                            receipt.completed_at_unix,
                            receipt.scope,
                            receipt.retained_limits
                        ),
                    )
                    .await;
                }
                Err(err) => {
                    if !matches!(err, sqlx::Error::InvalidArgument(_)) {
                        two_bot_core::interaction_scope::record_failure("privacy_store");
                    }
                    tracing::warn!(reason = db_class(&err), "privacy deletion receipt failed");
                    finish(executor, interaction, STORE_FAILURE_REPLY).await;
                }
            }
        }
        PrivacyAction::Invalid => {
            finish(executor, interaction, USAGE_REPLY).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use twilight_model::id::Id;

    #[tokio::test]
    async fn concurrent_opt_out_replies_once_then_already_and_preserves_cooldown() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            eprintln!("SKIP privacy reply race: TWO_TEST_DATABASE_URL not set");
            return;
        };
        let fixture = two_bot_testsupport::TestDatabase::create(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
        )
        .await
        .expect("disposable privacy reply database");
        let (base, _) = url.rsplit_once('/').expect("guarded bootstrap URL");
        let fixture_url = format!("{base}/{}", fixture.name());
        let db = two_bot_cutover::connect_with_tls(
            &fixture_url,
            16,
            true,
            two_bot_core::database_tls::TlsPolicy::LocalOnly,
        )
        .await
        .expect("connect to owned disposable database");
        const GUILD: u64 = 100000000000000431;
        const MEMBER: u64 = 100000000000000432;
        let guild = GUILD.to_string();
        let member = MEMBER.to_string();

        let replies = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&replies);
        let app = axum::Router::new().fallback(axum::routing::patch(
            move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorded = Arc::clone(&recorded);
                async move {
                    recorded
                        .lock()
                        .expect("record reply")
                        .push(body["content"].as_str().expect("reply text").to_owned());
                    axum::Json(serde_json::json!({}))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock REST listen");
        let origin = format!("http://{}", listener.local_addr().expect("mock address"));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock REST serve");
        });
        let executor = ActionExecutor::with_proxy("mock-only-token".into(), Some(origin))
            .expect("mock executor");
        let interaction = |tap: u64, action: &str| {
            let mut invocation = crate::command_runtime_tests::slash(
                "privacy",
                None,
                vec![twilight_model::application::interaction::application_command::CommandDataOption {
                    name: action.to_owned(),
                    value: CommandOptionValue::SubCommand(Vec::new()),
                }],
            );
            invocation.guild_id = Some(Id::new(GUILD));
            invocation.id = Id::new(tap + 1);
            invocation.token = format!("privacy-tap-{tap}");
            let invoker = invocation.member.as_mut().expect("member");
            invoker.user.as_mut().expect("member user").id = Id::new(MEMBER);
            invoker.permissions = Some(twilight_model::guild::Permissions::empty());
            invocation
        };
        let forgotten = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut taps = Vec::new();
        for tap in 0..8 {
            let db = db.clone();
            let executor = executor.clone();
            let barrier = Arc::clone(&barrier);
            let forgotten = Arc::clone(&forgotten);
            let invocation = interaction(tap, "opt-out");
            taps.push(tokio::spawn(async move {
                let forget = move |guild, member| {
                    forgotten.lock().expect("forgotten").push((guild, member));
                };
                barrier.wait().await;
                privacy_command(db.pool(), &executor, &invocation, None, Some(&forget)).await;
            }));
        }
        for tap in taps {
            tap.await.expect("privacy tap");
        }
        assert_eq!(
            *forgotten.lock().expect("forgotten"),
            vec![(GUILD, MEMBER); 8],
            "fresh and repeat opt-out both forget cached milestones"
        );
        {
            let replies = replies.lock().expect("read replies");
            assert_eq!(replies.len(), 8);
            assert_eq!(
                replies
                    .iter()
                    .filter(|text| text.starts_with("You are opted out"))
                    .count(),
                1
            );
            assert_eq!(
                replies
                    .iter()
                    .filter(|text| text.as_str() == ALREADY_OPTED_OUT_REPLY)
                    .count(),
                7
            );
        }
        let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM privacy_opt_out_audit")
            .fetch_one(db.pool())
            .await
            .expect("receipts");
        assert_eq!(receipts, 1);
        assert!(is_opted_out(&db, &guild, &member)
            .await
            .expect("suppressed"));

        let forget_log = Arc::clone(&forgotten);
        let forget = move |guild, member| {
            forget_log.lock().expect("forgotten").push((guild, member));
        };
        privacy_command(
            db.pool(),
            &executor,
            &interaction(8, "opt-in"),
            None,
            Some(&forget),
        )
        .await;
        privacy_command(
            db.pool(),
            &executor,
            &interaction(9, "opt-out"),
            None,
            Some(&forget),
        )
        .await;
        assert_eq!(
            forgotten.lock().expect("forgotten").len(),
            9,
            "opt-in forgets cached milestones; cooldown opt-out does not"
        );
        assert!(!is_opted_out(&db, &guild, &member)
            .await
            .expect("re-enabled"));
        {
            let replies = replies.lock().expect("read replies");
            assert!(replies[8].starts_with("Analytics persistence is back on"));
            assert_eq!(replies[9], OPT_OUT_COOLDOWN_REPLY);
        }
        let other_pairs = [(GUILD, MEMBER + 1), (GUILD + 10, MEMBER)];
        for (guild, member) in other_pairs {
            set_leaderboard_opt_out(db.pool(), guild, member, HideSource::Discord, true)
                .await
                .expect("other pair preference");
        }
        let other_hides = "This is only your Discord choice. You may still be hidden if you hid yourself on the website, opted out of analytics, or a moderator hid you at your request. Website changes normally reach Discord within about 10 minutes and can take longer.";
        let mut tap = 10;
        for suppressed in [false, true] {
            if suppressed {
                two_bot_cutover::privacy::opt_out_member(&db, &guild, &member, "operator:fixture")
                    .await
                    .expect("operator opt-out ignores member cooldown");
            }
            for (action, action_reply, hidden, saved) in [
                (
                    "leaderboard-opt-out",
                    "Your rank and leaderboard entries are hidden from everyone else in this server. When ranks are available, only you can see your own rank with `/rank`.".to_owned(),
                    true,
                    "on",
                ),
                (
                    "leaderboard-opt-in",
                    format!("Your Discord leaderboard hide is off for this server. {other_hides}"),
                    false,
                    "off",
                ),
            ] {
                privacy_command(
                    db.pool(),
                    &executor,
                    &interaction(tap, action),
                    None,
                    Some(&forget),
                )
                .await;
                privacy_command(
                    db.pool(),
                    &executor,
                    &interaction(tap + 1, "status"),
                    None,
                    Some(&forget),
                )
                .await;
                {
                    let replies = replies.lock().expect("leaderboard replies");
                    assert_eq!(replies[tap as usize], action_reply);
                    let status = &replies[tap as usize + 1];
                    assert!(
                        status.ends_with(&format!(
                            "Your Discord leaderboard hide is {saved} for this server. {other_hides}"
                        )),
                        "{status}"
                    );
                    assert!(status.contains(ANALYTICS_SCOPE_NOTICE));
                }
                assert_eq!(
                    leaderboard_opted_out(db.pool(), GUILD, MEMBER, HideSource::Discord)
                        .await
                        .expect("leaderboard preference"),
                    hidden,
                );
                assert_eq!(
                    is_opted_out(&db, &guild, &member)
                        .await
                        .expect("analytics preference"),
                    suppressed,
                );
                tap += 2;
            }
        }
        for (guild, member) in other_pairs {
            assert!(
                leaderboard_opted_out(db.pool(), guild, member, HideSource::Discord)
                    .await
                    .expect("other pair preference")
            );
        }
        let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM privacy_opt_out_audit")
            .fetch_one(db.pool())
            .await
            .expect("receipts");
        assert_eq!(receipts, 2);

        sqlx::query("ALTER TABLE leaderboard_hides RENAME TO unreachable_hides")
            .execute(db.pool())
            .await
            .expect("break the leaderboard store");
        let failed_change = "Your Discord leaderboard choice could not be confirmed, so do not assume it changed. Wait a few minutes, then run the command again. If it keeps failing, message a server moderator privately.";
        let failed_read = "Your privacy settings could not be read, so this does not tell you whether you are hidden. Wait a few minutes, then run `/privacy status` again. If it keeps failing, message a server moderator privately.";
        assert_eq!(
            forgotten.lock().expect("forgotten").len(),
            9,
            "leaderboard hides and status reads never forget analytics milestones"
        );
        for (action, reply) in [
            ("leaderboard-opt-out", failed_change),
            ("leaderboard-opt-in", failed_change),
            ("status", failed_read),
        ] {
            privacy_command(
                db.pool(),
                &executor,
                &interaction(tap, action),
                None,
                Some(&forget),
            )
            .await;
            assert_eq!(replies.lock().expect("failure reply")[tap as usize], reply);
            tap += 1;
        }
        server.abort();
        db.close().await;
        fixture.close().await.expect("drop disposable database");
    }

    fn lookup(subcommand: &str, children: Vec<(&str, &str)>) -> Interaction {
        let children = children
            .into_iter()
            .map(|(name, value)| CommandDataOption {
                name: name.to_owned(),
                value: CommandOptionValue::String(value.to_owned()),
            })
            .collect();
        crate::command_runtime_tests::slash(
            "privacy",
            None,
            vec![CommandDataOption {
                name: subcommand.to_owned(),
                value: CommandOptionValue::SubCommand(children),
            }],
        )
    }

    #[test]
    fn lookup_decode_rejects_wrong_named_and_spaces_only_request_ids() {
        for subcommand in ["deletion-status", "deletion-receipt"] {
            assert_ne!(
                privacy_action(&lookup(
                    subcommand,
                    vec![("request-id", "del-0123456789abcdef")]
                )),
                PrivacyAction::Invalid
            );
            for name in ["request", "request_id", "Request-Id", "member", "status"] {
                let interaction = lookup(subcommand, vec![(name, "del-0123456789abcdef")]);
                assert_eq!(privacy_action(&interaction), PrivacyAction::Invalid);
                assert_eq!(deletion_request_id(&interaction), None);
            }
            for blank in [" ", "   ", "\u{a0}", "\u{2003}"] {
                let interaction = lookup(subcommand, vec![("request-id", blank)]);
                assert_eq!(privacy_action(&interaction), PrivacyAction::Invalid);
                assert_eq!(deletion_request_id(&interaction), None);
            }
        }
    }
}

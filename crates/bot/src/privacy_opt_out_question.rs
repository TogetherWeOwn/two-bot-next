//! `/privacy opt-out` once the opt-out policy is in effect.
//!
//! The bot privately offers two choices: keep counting, or have the server owner review a
//! right to stop it. Neither writes anything to the database. Only a person can opt the
//! member out. If they are out already, asking again only renews the time of the opt-out.
//! The bot does not ask where the member lives or which right they mean.

use sqlx::{Pool, Postgres};
use time::OffsetDateTime;
use twilight_model::{
    application::interaction::{Interaction, InteractionData},
    channel::message::component::{ActionRow, Button, ButtonStyle, Component},
    http::interaction::{InteractionResponse, InteractionResponseType},
};
use two_bot_core::router::{PRIVACY_OPT_OUT_KEEP_ID, PRIVACY_OPT_OUT_REVIEW_ID};
use two_bot_cutover::{
    db::CutoverDb,
    parse::snowflake_to_date_ms,
    privacy::{confirm_opt_out, is_opted_out},
    retention::V12Cutover,
};
use two_bot_discord::ActionExecutor;

use crate::command_runtime::actor_id;
use crate::db_log::{db_class, discord_class};
use crate::privacy_command::{
    finish, privacy_action, PrivacyAction, ALREADY_OPTED_OUT_REPLY, GUILD_ONLY_REPLY,
    STORE_FAILURE_REPLY, UNKNOWN_MEMBER_REPLY,
};

const QUESTION: &str = "Activity counts are part of being a member of this server.\n\
     If you have a legal right to stop them, you can ask for a review. The server owner \
     decides it personally and will ask which right you mean. You don't have to say where you \
     live.\n\
     Until the owner decides, your activity still counts and nothing is deleted.";

const KEPT_REPLY: &str = "Nothing changed. Your activity in this server still counts, and \
     nothing was deleted.\n\
     `/privacy delete` asks us to delete your bot data in this server. You can ask for a \
     review later with `/privacy opt-out`.";

const REFERRED_REPLY: &str = "Your request is with the server owner, who will contact you.\n\
     Nothing has changed yet. Until the owner decides, your activity in this server still \
     counts and nothing is deleted. `/privacy delete` works at any time.";

const NOT_REFERRED_REPLY: &str = "We couldn't pass your request on, so nobody has it yet. \
     Nothing changed, and your activity in this server still counts.\n\
     Try `/privacy opt-out` again later, or contact staff and ask for the server owner.";

const EXPIRED_REPLY: &str = "This question is no longer open. Use `/privacy opt-out` again.";

/// When the opt-out policy starts. Missing or unusable configuration means never. It
/// decides which commands get the question and never which data is kept.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OptOutPolicy(V12Cutover);

impl OptOutPolicy {
    /// Accepts one RFC3339 UTC instant, by the same rules as `V12_EFFECTIVE_AT`.
    pub(crate) fn from_setting(value: Option<&str>) -> Self {
        Self(V12Cutover::from_setting(value))
    }

    pub(crate) fn from_env() -> Self {
        Self::from_setting(std::env::var("OPT_OUT_POLICY_EFFECTIVE_AT").ok().as_deref())
    }

    /// Whether Discord created this interaction at or after the start.
    fn covers(self, interaction: &Interaction) -> bool {
        snowflake_to_date_ms(&interaction.id.get().to_string())
            .and_then(|ms| {
                OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()
            })
            .is_some_and(|sent_at| self.0.active_at(sent_at).is_some())
    }

    /// Whether this command gets the question instead of the immediate opt-out.
    pub(crate) fn asks(self, interaction: &Interaction) -> bool {
        self.covers(interaction) && privacy_action(interaction) == PrivacyAction::OptOut
    }
}

fn owner_notice(member: &str) -> String {
    format!(
        "**A privacy request for the server owner**\n\
         <@{member}> (`{member}`) asked for a review of a right to stop activity counts. \
         Nothing has changed for them. Only the server owner decides this. Ask them privately \
         which right they mean, and keep the details out of this channel. The steps are in \
         the bot's runbook under \"Opt-out requests\"."
    )
}

fn buttons() -> Component {
    let button = |label: &str, custom_id: &str| {
        Component::Button(Button {
            id: None,
            custom_id: Some(custom_id.to_owned()),
            disabled: false,
            emoji: None,
            label: Some(label.to_owned()),
            style: ButtonStyle::Secondary,
            url: None,
            sku_id: None,
        })
    };
    Component::ActionRow(ActionRow {
        id: None,
        components: vec![
            button("Keep counting", PRIVACY_OPT_OUT_KEEP_ID),
            button("Ask for a review", PRIVACY_OPT_OUT_REVIEW_ID),
        ],
    })
}

/// Replace the private message, buttons included.
async fn show(
    executor: &ActionExecutor,
    interaction: &Interaction,
    content: &str,
    components: &[Component],
) {
    if let Err(err) = executor
        .edit_interaction_response_with_components(
            interaction.application_id.get(),
            &interaction.token,
            content,
            components,
            two_bot_discord::LanePolicy::ReceiptBounded,
        )
        .await
    {
        tracing::warn!(interaction_id = %interaction.id.get(), reason = discord_class(&err), "privacy reply edit failed");
    }
}

/// The member who can be asked, or the reply that ends the request here. If an
/// opted-out member `wants_out`, they hear that they are out, so that has to last.
async fn undecided_member(
    pool: &Pool<Postgres>,
    interaction: &Interaction,
    wants_out: bool,
) -> Result<String, &'static str> {
    let guild = interaction.guild_id.ok_or(GUILD_ONLY_REPLY)?;
    let member = actor_id(interaction)
        .parse::<u64>()
        .map_err(|_| UNKNOWN_MEMBER_REPLY)?
        .to_string();
    let db = CutoverDb::from_pool(pool.clone());
    let guild = guild.get().to_string();
    let opted_out = if wants_out {
        confirm_opt_out(&db, &guild, &member).await
    } else {
        is_opted_out(&db, &guild, &member).await
    };
    match opted_out {
        Ok(true) => Err(ALREADY_OPTED_OUT_REPLY),
        Ok(false) => Ok(member),
        Err(err) => {
            two_bot_core::interaction_scope::record_failure("privacy_store");
            tracing::warn!(reason = db_class(&err), "privacy opt-out question failed");
            Err(STORE_FAILURE_REPLY)
        }
    }
}

/// Ask, unless the member is opted out already. The caller has deferred.
pub(crate) async fn ask(
    pool: &Pool<Postgres>,
    executor: &ActionExecutor,
    interaction: &Interaction,
) {
    match undecided_member(pool, interaction, true).await {
        Ok(_) => show(executor, interaction, QUESTION, &[buttons()]).await,
        Err(reply) => finish(executor, interaction, reply).await,
    }
}

/// Act on the member's answer. The subject is whoever pressed, in the server they pressed
/// it in, so an answer can never act on anyone else.
pub(crate) async fn answer(
    pool: &Pool<Postgres>,
    executor: &ActionExecutor,
    interaction: &Interaction,
    policy: OptOutPolicy,
    staff_channel: Option<&str>,
) {
    let deferred = InteractionResponse {
        kind: InteractionResponseType::DeferredUpdateMessage,
        data: None,
    };
    if let Err(err) = executor
        .answer_interaction(
            interaction.id.get(),
            &interaction.token,
            &deferred,
            two_bot_discord::LanePolicy::InteractionCallback,
        )
        .await
    {
        tracing::warn!(interaction_id = %interaction.id.get(), reason = discord_class(&err), "privacy answer defer failed");
        return;
    }
    let reply = reply_to(pool, executor, interaction, policy, staff_channel).await;
    show(executor, interaction, reply, &[]).await;
}

async fn reply_to(
    pool: &Pool<Postgres>,
    executor: &ActionExecutor,
    interaction: &Interaction,
    policy: OptOutPolicy,
    staff_channel: Option<&str>,
) -> &'static str {
    // The policy can be switched off while a question is open.
    if !policy.covers(interaction) {
        return EXPIRED_REPLY;
    }
    let Some(InteractionData::MessageComponent(data)) = &interaction.data else {
        return EXPIRED_REPLY;
    };
    let wants_out = data.custom_id == PRIVACY_OPT_OUT_REVIEW_ID;
    let member = match undecided_member(pool, interaction, wants_out).await {
        Ok(member) => member,
        Err(reply) => return reply,
    };
    if data.custom_id == PRIVACY_OPT_OUT_KEEP_ID {
        return KEPT_REPLY;
    }
    let Some(channel) = staff_channel else {
        tracing::warn!("privacy request not passed on: no staff alert channel");
        return NOT_REFERRED_REPLY;
    };
    // The member ID as nonce makes Discord drop the copies when someone asks again at once.
    match executor
        .post_message_confirmed(channel, &owner_notice(&member), &member)
        .await
    {
        Ok(_) => REFERRED_REPLY,
        Err(err) => {
            tracing::warn!(
                reason = discord_class(&err),
                "privacy request not passed on"
            );
            NOT_REFERRED_REPLY
        }
    }
}

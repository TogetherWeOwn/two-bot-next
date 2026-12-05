use std::fmt::Write as _;

use sqlx::PgPool;
use twilight_model::application::interaction::{
    application_command::CommandOptionValue, Interaction, InteractionData,
};
use two_bot::home_stats::{self, Overview, Range, TopChannel};
use two_bot_core::InteractionRouter;

const CAPTURE_SETTINGS: [&str; 3] = [
    "TWO_EVENT_STORE_CHANNEL_ACTIVITY",
    "TWO_EVENT_STORE_LIFECYCLE",
    "TWO_VOICE_PRESENCE_CAPTURE",
];

pub(crate) fn enable(
    router: &InteractionRouter,
    application_id: Option<u64>,
    setting: impl Fn(&str) -> Option<String>,
) {
    if let Some(application_id) = application_id.filter(|_| capture_enabled(setting)) {
        router.enable_home_stats(application_id);
    }
}

pub(crate) fn capture_enabled(setting: impl Fn(&str) -> Option<String>) -> bool {
    let retention = setting(crate::retention_jobs::MODE_SETTING);
    CAPTURE_SETTINGS
        .iter()
        .all(|name| two_bot::event_capture::enabled(setting(name).as_deref(), retention.as_deref()))
}

fn range(interaction: &Interaction) -> Option<Range> {
    let Some(InteractionData::ApplicationCommand(data)) = &interaction.data else {
        return None;
    };
    match data.options.as_slice() {
        [] => Some(Range::Week),
        [option] if option.name == "range" => match &option.value {
            CommandOptionValue::String(value) => match value.as_str() {
                "day" => Some(Range::Day),
                "week" => Some(Range::Week),
                "month" => Some(Range::Month),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

pub(crate) async fn report(pool: &PgPool, guild: u64, interaction: &Interaction) -> String {
    let Some(range) = range(interaction) else {
        return "Choose Day, Week or Month for the range and run /stats again.".to_owned();
    };
    match home_stats::read(pool, guild, time::OffsetDateTime::now_utc(), range).await {
        Ok(report) => render(&report, range),
        Err(_) => {
            two_bot_core::interaction_scope::record_failure("stats_unavailable");
            "Server activity is unavailable for this range. Try a shorter range or check again later."
                .to_owned()
        }
    }
}

fn minutes(seconds: i64) -> String {
    format!("{} min {} sec", seconds / 60, seconds % 60)
}

fn render(report: &Overview, range: Range) -> String {
    let period = match range {
        Range::Day => "24 hours".to_owned(),
        Range::Week | Range::Month => format!("{} days", range.days()),
    };
    let mut reply = format!(
        "**Server activity · Last {period}**\nMessages: {}\nVoice time: {}\nActive members: {}\nJoins: {}\nLeaves: {}\n",
        report.messages,
        minutes(report.voice_seconds),
        report.active_members,
        report.joins,
        report.leaves,
    );
    channels(
        &mut reply,
        "Top channels by messages",
        &report.text_channels,
        |n| format!("{n} messages"),
    );
    channels(
        &mut reply,
        "Top channels by voice time",
        &report.voice_channels,
        minutes,
    );
    reply.push_str("\nActive members sent a message or had recorded voice time. Counts may include bots and webhooks. Voice totals use observed spans up to 12 hours.");
    reply
}

fn channels(
    reply: &mut String,
    heading: &str,
    channels: &[TopChannel],
    label: impl Fn(i64) -> String,
) {
    if channels.is_empty() {
        return;
    }
    let _ = writeln!(reply, "\n**{heading}**");
    for channel in channels {
        if let Ok(id @ 1..) = channel.channel_id.parse::<u64>() {
            let _ = writeln!(reply, "<#{id}> · {}", label(channel.total));
        }
    }
}

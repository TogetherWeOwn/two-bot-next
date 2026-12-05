use std::fmt::Write as _;

use sqlx::PgPool;
use twilight_model::application::interaction::{
    application_command::CommandOptionValue, Interaction, InteractionData,
};
use two_bot::home_stats::{self, History, Overview, Range, TopChannel};
use two_bot_core::InteractionRouter;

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
    [
        "TWO_EVENT_STORE_CHANNEL_ACTIVITY",
        "TWO_EVENT_STORE_LIFECYCLE",
        "TWO_VOICE_PRESENCE_CAPTURE",
    ]
    .into_iter()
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
        Ok(report) => {
            // The imported totals are extra context: a failed read leaves the
            // live report intact rather than failing the command.
            let history = home_stats::history(pool, guild).await.ok();
            render(&report, range, history.as_ref())
        }
        Err(_) => {
            two_bot_core::interaction_scope::record_failure("stats_unavailable");
            "Server activity is unavailable. Try a shorter range or check again later.".to_owned()
        }
    }
}

fn minutes(seconds: i64) -> String {
    format!("{} min {} sec", seconds / 60, seconds % 60)
}

fn render(report: &Overview, range: Range, history: Option<&History>) -> String {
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
    if let Some(history) = history {
        imported_history(&mut reply, history);
    }
    reply
}

/// Anonymous daily totals the history import stored for days older than the
/// raw window. They never overlap the live counts above.
fn imported_history(reply: &mut String, history: &History) {
    if let (true, Some(first), Some(last)) =
        (history.days > 0, &history.first_day, &history.last_day)
    {
        let _ = write!(
            reply,
            "\n\n**Imported history**\n{} messages over {} days ({first} to {last}) from the history import. Older than the live window, anonymous daily totals only.",
            history.messages, history.days,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_history_is_shown_only_when_days_exist() {
        let mut reply = String::new();
        imported_history(&mut reply, &History::default());
        assert!(reply.is_empty());
        let history = History {
            messages: 42,
            days: 3,
            first_day: Some("2026-01-02".to_owned()),
            last_day: Some("2026-02-03".to_owned()),
        };
        imported_history(&mut reply, &history);
        assert_eq!(
            reply,
            "\n\n**Imported history**\n42 messages over 3 days (2026-01-02 to 2026-02-03) from the history import. Older than the live window, anonymous daily totals only."
        );
    }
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

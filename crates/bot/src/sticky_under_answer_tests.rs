use super::sticky_under_message_tests::{fixture, Cleanup, Discord, FirstPost, BODY};
use super::{message, wait_for_timeout, ActivityOutcome, CommandRuntime, CHANNEL, GUILD, GUILD_S};
use crate::gateway_commands::GatewayCommandConfig;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use twilight_model::gateway::{event::Event, payload::incoming::MessageCreate};
use twilight_model::id::Id;
use two_bot_core::custom_commands::PutCommandInput;

struct World {
    pool: PgPool,
    discord: Discord,
    bot: Arc<CommandRuntime>,
    idle: usize,
}

impl World {
    async fn new(pool: &PgPool) -> Self {
        let command = PutCommandInput {
            name: "faq".to_owned(),
            description: "FAQ".to_owned(),
            template: "answer".to_owned(),
            text_trigger: Some("!faq".to_owned()),
        };
        let now = two_bot_core::now_iso();
        two_bot_core::custom_command_service::put(
            pool, true, GUILD_S, "77", &command, "seed", &now,
        )
        .await
        .unwrap();
        let discord = Discord::start(FirstPost::Confirm, Cleanup::Deleted).await;
        discord.set_latency(Duration::from_millis(60));
        let bot = discord.production_lane_runtime(pool);
        let vars = [
            ("TWO_AUTOMATIONS", "1"),
            ("TWO_TEXT_COMMANDS", "1"),
            ("TWO_AUTOMOD", "0"),
        ];
        let vars = vars.map(|(key, value)| (key.to_owned(), value.to_owned()));
        let config =
            GatewayCommandConfig::from_map_for_activation(GUILD, &HashMap::from(vars), false);
        bot.initialize_custom_commands_for_test(config.unwrap());
        let idle = Arc::strong_count(&bot);
        Self {
            pool: pool.clone(),
            discord,
            bot,
            idle,
        }
    }

    fn deliver(&self, id: u64, author: u64, text: &str, from_bot: bool) {
        let mut message = message(1, CHANNEL, from_bot, Some(GUILD));
        message.id = Id::new(id);
        message.author.id = Id::new(author);
        message.content = text.to_owned();
        let create = MessageCreate {
            channel_type: None,
            message,
        };
        let event = Event::MessageCreate(Box::new(create));
        assert!(self.bot.dispatch(&event), "dropped");
    }

    async fn quiet(&self) {
        let idle = || Arc::strong_count(&self.bot) == self.idle;
        wait_for_timeout(idle, "the bot to be idle", Duration::from_secs(30)).await;
    }

    async fn sticky_below_an_unanswered_command(&self) -> u64 {
        let command = self.discord.next_id();
        let mut chat = message(1, CHANNEL, false, Some(GUILD));
        chat.id = Id::new(self.discord.next_id());
        assert_eq!(self.bot.on_message(&chat).await, ActivityOutcome::Reposted);
        assert_eq!(self.texts(), [BODY]);
        command
    }

    fn texts(&self) -> Vec<String> {
        let live = self.discord.live().into_iter();
        live.map(|(_, text)| text).collect()
    }

    async fn cooldown_is_over(&self) {
        sqlx::query(
            "UPDATE sticky_messages SET last_posted_at = clock_timestamp() - interval '2 minutes'",
        )
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn an_answer_after_the_cooldown_gets_the_sticky_below_it() {
    fixture(|db| {
        Box::pin(async move {
            let world = World::new(db.pool()).await;
            let command = world.sticky_below_an_unanswered_command().await;
            world.cooldown_is_over().await;
            world.deliver(command, 500, "!faq", false);
            world.quiet().await;
            assert_eq!(world.texts(), ["answer", BODY]);
            assert_eq!(world.discord.posts().len(), 3, "one answer, two stickies");
        })
    })
    .await;
}

#[tokio::test]
async fn an_answer_in_the_cooldown_gets_the_sticky_below_it() {
    fixture(|db| {
        Box::pin(async move {
            let world = World::new(db.pool()).await;
            let command = world.sticky_below_an_unanswered_command().await;
            world.deliver(command, 500, "!faq", false);
            world.quiet().await;
            assert_eq!(world.texts(), ["answer", BODY]);
            assert_eq!(world.discord.posts().len(), 3, "one answer, two stickies");
        })
    })
    .await;
}

/// Discord sends the bot its own messages, and can send an old one again (#3506).
#[tokio::test]
async fn only_a_new_answer_moves_the_sticky() {
    fixture(|db| {
        Box::pin(async move {
            let world = World::new(db.pool()).await;
            let command = world.sticky_below_an_unanswered_command().await;
            world.cooldown_is_over().await;
            world.deliver(command, 500, "!faq", false);
            world.quiet().await;
            let live = world.discord.live();
            world.cooldown_is_over().await;
            for (id, text) in &live {
                world.deliver(*id, 1, text, true);
            }
            world.quiet().await;
            world.deliver(command, 500, "!faq", false);
            world.quiet().await;
            assert_eq!(world.discord.live(), live);
            assert_eq!(world.discord.posts().len(), 3);
        })
    })
    .await;
}

#[tokio::test]
async fn a_burst_of_commands_ends_with_the_sticky_below_all_answers() {
    fixture(|db| {
        Box::pin(async move {
            let world = World::new(db.pool()).await;
            for member in 500..508 {
                world.deliver(world.discord.next_id(), member, "!faq", false);
            }
            world.quiet().await;
            let texts = world.texts();
            assert_eq!(texts.last().map(String::as_str), Some(BODY), "{texts:?}");
            let answers = texts.iter().filter(|text| *text == "answer");
            assert_eq!(answers.count(), 8);
            assert!(world.discord.posts().len() <= 10, "at most two stickies");
        })
    })
    .await;
}

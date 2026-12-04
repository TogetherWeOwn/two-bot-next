use std::{collections::BTreeMap, future::Future, time::Duration};

use sqlx::PgPool;
use tokio::task::JoinSet;
use twilight_gateway::Event;
use twilight_model::{
    application::interaction::InteractionType,
    id::{marker::GuildMarker, Id},
};
use two_bot_core::activation::isolated_staging_automations_permitted;
use two_bot_discord::{
    command_identity::CommandIdentities, custom_commands::CustomCommandRuntime, ActionExecutor,
};

type GuildId = Id<GuildMarker>;

const FLAG: &str = "TWO_MULTI_GUILD";
const GUILDS: &str = "TWO_MULTI_GUILD_IDS";
const MAX_GUILDS: usize = 10;
const MAX_TASKS: usize = 3;
const DATABASE: &str = "ts-two-bot-next-multiguild-db";

pub(crate) struct MultiGuildConfig {
    home: GuildId,
    application: u64,
    guilds: Vec<GuildId>,
}

fn invalid_config() -> sqlx::Error {
    sqlx::Error::InvalidArgument("multi-guild staging configuration invalid".into())
}

impl MultiGuildConfig {
    pub(crate) fn parse(
        home: Option<u64>,
        token_application: Option<u64>,
        value: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, sqlx::Error> {
        if value(FLAG).as_deref() != Some("1") {
            return Ok(None);
        }
        let home = home.and_then(Id::new_checked).ok_or_else(invalid_config)?;
        let application = token_application
            .filter(|id| *id != 0)
            .ok_or_else(invalid_config)?;
        let staging = value("TWO_DEPLOY_ENV").as_deref() == Some("staging")
            && value("TWO_AUTOMATIONS").as_deref() == Some("1");
        let app = application.to_string();
        let allowed =
            |id: GuildId| isolated_staging_automations_permitted(staging, &id.to_string(), &app);
        let database = value("DATABASE_URL")
            .and_then(|url| two_bot_core::database_url::connect_options(&url).ok());
        if !allowed(home)
            || value("DISCORD_APPLICATION_ID").as_deref() != Some(app.as_str())
            || database.as_ref().and_then(|db| db.get_database()) != Some(DATABASE)
        {
            return Err(invalid_config());
        }
        let raw = value(GUILDS)
            .filter(|raw| raw.len() <= 512)
            .ok_or_else(invalid_config)?;
        let mut guilds: Vec<GuildId> = serde_json::from_str(&raw).map_err(|_| invalid_config())?;
        guilds.sort_unstable();
        if guilds.is_empty()
            || guilds.len() > MAX_GUILDS
            || guilds.windows(2).any(|pair| pair[0] == pair[1])
            || guilds.iter().any(|id| *id == home || !allowed(*id))
        {
            return Err(invalid_config());
        }
        Ok(Some(Self {
            home,
            application,
            guilds,
        }))
    }
}

pub(crate) struct MultiGuild {
    home: GuildId,
    application: u64,
    identities: CommandIdentities,
    guilds: BTreeMap<GuildId, GuildCommands>,
    tasks: JoinSet<()>,
}

struct GuildCommands {
    name: String,
    runtime: CustomCommandRuntime,
}

impl MultiGuild {
    pub(crate) async fn bootstrap(
        config: Option<MultiGuildConfig>,
        pool: &PgPool,
        executor: impl FnOnce() -> Option<ActionExecutor>,
    ) -> Result<Option<Self>, sqlx::Error> {
        let Some(config) = config else {
            return Ok(None);
        };
        let executor = executor().ok_or_else(invalid_config)?;
        tokio::time::timeout(Duration::from_secs(60), async {
            if executor.current_application_id().await.ok() != Some(config.application) {
                return Err(invalid_config());
            }
            let mut guilds = BTreeMap::new();
            for id in config.guilds {
                let name = executor
                    .guild_name(id.get())
                    .await
                    .map_err(|_| invalid_config())?;
                guilds.insert(
                    id,
                    GuildCommands::new(name, pool, &executor, config.application, id),
                );
            }
            for guild in guilds.values() {
                guild
                    .runtime
                    .sync_registry()
                    .await
                    .map_err(|_| invalid_config())?;
            }
            Ok(Some(Self {
                home: config.home,
                application: config.application,
                identities: executor.command_identities(),
                guilds,
                tasks: JoinSet::new(),
            }))
        })
        .await
        .map_err(|_| invalid_config())?
    }

    /// Return true when the home pipeline must skip this dispatch. Its
    /// transport sequence still goes through the shard's checkpoint writer.
    pub(crate) fn route(&mut self, event: &Event) -> bool {
        match event {
            Event::Ready(ready) if ready.application.id.get() == self.application => {
                self.sync_pending();
            }
            Event::Resumed => self.sync_pending(),
            _ => {}
        }
        let Some(id) = event.guild_id().filter(|id| *id != self.home) else {
            return false;
        };
        let interaction = match event {
            Event::InteractionCreate(event)
                if event.0.kind == InteractionType::ApplicationCommand
                    && self.identities.confirmed_name(&event.0).is_some() =>
            {
                self.identities.resolve_interaction(&event.0)
            }
            _ => None,
        };
        if let (Some(guild), Some(interaction)) = (self.guilds.get(&id), interaction) {
            let interaction = interaction.into_owned();
            let runtime = guild.runtime.clone();
            let name = guild.name.clone();
            self.spawn(false, async move {
                if runtime
                    .handle_interaction(&interaction, Some(&name))
                    .await
                    .is_err()
                {
                    tracing::warn!("additional guild command failed");
                }
            });
        }
        true
    }

    fn sync_pending(&mut self) {
        let runtimes: Vec<_> = self
            .guilds
            .values()
            .map(|guild| guild.runtime.clone())
            .collect();
        self.spawn(true, async move {
            for runtime in runtimes {
                if runtime.sync_registry_if_pending().await.is_err() {
                    tracing::warn!("additional guild registry resync failed");
                }
            }
        });
    }

    fn spawn(&mut self, registry_recovery: bool, work: impl Future<Output = ()> + Send + 'static) {
        while let Some(result) = self.tasks.try_join_next() {
            if result.is_err() {
                tracing::warn!("additional guild command task failed");
            }
        }
        // Keep one slot available for registry recovery even during a command burst.
        if self.tasks.len() < MAX_TASKS - usize::from(!registry_recovery) {
            self.tasks.spawn(work);
        } else {
            tracing::debug!("additional guild command capacity reached");
        }
    }
}

impl GuildCommands {
    fn new(name: String, pool: &PgPool, executor: &ActionExecutor, app: u64, id: GuildId) -> Self {
        let runtime = CustomCommandRuntime::for_guild_automations(
            pool.clone(),
            executor.clone(),
            app,
            id,
            false,
        );
        Self { name, runtime }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_model::application::interaction::{Interaction, InteractionData};
    use twilight_model::gateway::payload::incoming::InteractionCreate;
    use two_bot_core::backup::guild_config::{
        FORMER_STAGING_BOT_APPLICATION_ID, LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID,
        STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID,
    };

    fn parse(
        home: u64,
        app: u64,
        overrides: &[(&str, &str)],
    ) -> Result<Option<MultiGuildConfig>, sqlx::Error> {
        let app_binding = app.to_string();
        let url = format!("postgres://unused@127.0.0.1/{DATABASE}");
        let mut env = BTreeMap::from([
            (FLAG, "1"),
            ("TWO_AUTOMATIONS", "1"),
            (GUILDS, r#"["2222","7777"]"#),
            ("TWO_DEPLOY_ENV", "staging"),
            ("DISCORD_APPLICATION_ID", app_binding.as_str()),
            ("DATABASE_URL", url.as_str()),
        ]);
        env.extend(overrides.iter().copied());
        MultiGuildConfig::parse(Some(home), Some(app), |key| {
            env.get(key).map(|value| (*value).into())
        })
    }

    #[test]
    fn flag_off_ignores_invalid_inputs_and_opt_in_requires_staging_scope() {
        assert!(parse(0, 0, &[(FLAG, "0")]).unwrap().is_none());
        for (key, value) in [
            ("TWO_DEPLOY_ENV", "production"),
            ("TWO_AUTOMATIONS", "0"),
            ("DISCORD_APPLICATION_ID", "1234"),
            ("DATABASE_URL", "postgres://fixture@localhost/two_bot"),
        ] {
            assert!(parse(9999, 1111, &[(key, value)]).is_err(), "{key}");
        }
        for app in [
            LIVE_BOT_APPLICATION_ID,
            STAGING_BOT_APPLICATION_ID,
            FORMER_STAGING_BOT_APPLICATION_ID,
        ] {
            assert!(parse(9999, app.parse().unwrap(), &[]).is_err());
        }
        for guild in [LIVE_GUILD_ID, TWO_STAGING_GUILD_ID] {
            assert!(parse(guild.parse().unwrap(), 1111, &[]).is_err());
            assert!(parse(9999, 1111, &[(GUILDS, &format!(r#"["{guild}"]"#))]).is_err());
        }
        for ids in [r#"["2222","2222"]"#, r#"["9999"]"#, r#"["0"]"#, "[]"] {
            assert!(parse(9999, 1111, &[(GUILDS, ids)]).is_err(), "{ids}");
        }
    }

    #[tokio::test]
    async fn dispatch_selects_only_the_invocation_guild_and_its_confirmed_registration() {
        let config = parse(9999, 1111, &[]).unwrap().unwrap();
        let proxy = Some("http://127.0.0.1:9".into());
        let executor = ActionExecutor::with_proxy("multi-guild-fixture".into(), proxy).unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1/unused")
            .unwrap();
        let identities = executor.command_identities();
        let guilds = config
            .guilds
            .into_iter()
            .map(|id| {
                let definition = two_bot_core::CommandDefinition::new("faq", "Guild FAQ");
                let mut commands = two_bot_discord::publish_commands(&[definition]);
                commands[0].id = Some(Id::new(id.get() + 1));
                identities.replace_guild(1111, id.get(), &commands).unwrap();
                (
                    id,
                    GuildCommands::new(id.to_string(), &pool, &executor, 1111, id),
                )
            })
            .collect();
        let mut router = MultiGuild {
            home: config.home,
            application: config.application,
            identities,
            guilds,
            tasks: JoinSet::new(),
        };
        let interaction = |invocation, registration, command| {
            let mut interaction: Interaction =
                crate::command_runtime_tests::slash("faq", None, vec![]);
            interaction.guild_id = Some(Id::new(invocation));
            let Some(InteractionData::ApplicationCommand(data)) = &mut interaction.data else {
                panic!("slash data")
            };
            data.guild_id = Some(Id::new(registration));
            data.id = Id::new(command);
            Event::InteractionCreate(Box::new(InteractionCreate(interaction)))
        };
        assert!(!router.route(&interaction(9999, 9999, 10000)));
        assert!(router.route(&interaction(3333, 3333, 3334)));
        assert!(router.route(&interaction(7777, 2222, 2223)));
        assert!(router.route(&interaction(7777, 7777, 2223)));
        assert!(router.tasks.is_empty());
        for id in [2222, 7777] {
            assert!(router.route(&interaction(id, id, id + 1)));
        }
        assert_eq!(router.tasks.len(), 2);
    }
}

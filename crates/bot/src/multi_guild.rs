//! Additional guilds share the transport and REST executor. Their command
//! catalogs, template context and in-flight work are owned per guild.

use std::{collections::BTreeMap, future::Future, time::Duration};

use sqlx::PgPool;
use tokio::task::JoinSet;
use twilight_gateway::Event;
use twilight_model::{
    application::interaction::InteractionType,
    id::{marker::GuildMarker, Id},
};
use two_bot_core::backup::guild_config::{LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID};
use two_bot_discord::{
    command_identity::CommandIdentities, custom_commands::CustomCommandRuntime, ActionExecutor,
};

type GuildId = Id<GuildMarker>;

const FLAG: &str = "TWO_MULTI_GUILD";
const GUILDS: &str = "TWO_MULTI_GUILD_IDS";
const MAX_GUILDS: usize = 10;
const MAX_GUILD_TASKS: usize = 16;

#[derive(Debug)]
pub(crate) struct MultiGuildConfig {
    home: GuildId,
    application: u64,
    guilds: Vec<GuildId>,
}

fn invalid_config() -> sqlx::Error {
    sqlx::Error::InvalidArgument("multi-guild staging configuration invalid".into())
}

impl MultiGuildConfig {
    pub(crate) fn from_env(
        home: Option<u64>,
        token_application: Option<u64>,
    ) -> Result<Option<Self>, sqlx::Error> {
        Self::parse(home, token_application, |key| std::env::var(key).ok())
    }

    fn parse(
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
        let app_binding = value("DISCORD_APPLICATION_ID").and_then(|id| id.parse().ok());
        if value("TWO_DEPLOY_ENV").as_deref() != Some("staging")
            || home.to_string() == LIVE_GUILD_ID
            || application.to_string() == LIVE_BOT_APPLICATION_ID
            || app_binding != Some(application)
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
            || guilds
                .iter()
                .any(|id| *id == home || id.to_string() == LIVE_GUILD_ID)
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
}

struct GuildCommands {
    name: String,
    runtime: CustomCommandRuntime,
    tasks: JoinSet<()>,
}

impl MultiGuild {
    pub(crate) async fn bootstrap(
        config: MultiGuildConfig,
        pool: PgPool,
        executor: Option<ActionExecutor>,
    ) -> Result<Self, sqlx::Error> {
        let executor = executor.ok_or_else(invalid_config)?;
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
                    GuildCommands::new(name, &pool, &executor, config.application, id),
                );
            }
            for guild in guilds.values() {
                guild.runtime.sync_registry().await.map_err(|_| {
                    sqlx::Error::InvalidArgument(
                        "additional guild registry publication failed".into(),
                    )
                })?;
            }
            Ok(Self {
                home: config.home,
                application: config.application,
                identities: executor.command_identities(),
                guilds,
            })
        })
        .await
        .map_err(|_| sqlx::Error::InvalidArgument("multi-guild bootstrap timed out".into()))?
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
        if let Some(guild) = self.guilds.get_mut(&id) {
            guild.observe(event, &self.identities);
        }
        true
    }

    fn sync_pending(&mut self) {
        for guild in self.guilds.values_mut() {
            let runtime = guild.runtime.clone();
            guild.spawn(async move {
                if runtime.sync_registry_if_pending().await.is_err() {
                    tracing::warn!("additional guild registry resync failed");
                }
            });
        }
    }
}

impl GuildCommands {
    fn new(name: String, pool: &PgPool, executor: &ActionExecutor, app: u64, id: GuildId) -> Self {
        Self {
            name,
            runtime: CustomCommandRuntime::for_guild_automations(
                pool.clone(),
                executor.clone(),
                app,
                id,
                false,
            ),
            tasks: JoinSet::new(),
        }
    }

    fn spawn(&mut self, work: impl Future<Output = ()> + Send + 'static) {
        while let Some(result) = self.tasks.try_join_next() {
            if result.is_err() {
                tracing::warn!("additional guild command task failed");
            }
        }
        if self.tasks.len() < MAX_GUILD_TASKS {
            self.tasks.spawn(work);
        } else {
            tracing::debug!("additional guild command capacity reached");
        }
    }

    fn observe(&mut self, event: &Event, identities: &CommandIdentities) {
        use twilight_model::gateway::payload::incoming::GuildCreate;
        match event {
            Event::GuildCreate(created) => {
                if let GuildCreate::Available(guild) = created.as_ref() {
                    self.name.clone_from(&guild.name);
                }
            }
            Event::GuildUpdate(update) => self.name.clone_from(&update.0.name),
            Event::InteractionCreate(event) => {
                if event.0.kind != InteractionType::ApplicationCommand
                    || identities.confirmed_name(&event.0).is_none()
                {
                    return;
                }
                let Some(interaction) = identities.resolve_interaction(&event.0) else {
                    return;
                };
                let interaction = interaction.into_owned();
                let runtime = self.runtime.clone();
                let name = self.name.clone();
                self.spawn(async move {
                    if runtime
                        .handle_interaction(&interaction, Some(&name))
                        .await
                        .is_err()
                    {
                        tracing::warn!("additional guild command failed");
                    }
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_model::application::interaction::{Interaction, InteractionData};
    use twilight_model::gateway::payload::incoming::InteractionCreate;

    fn parse(
        flag: &str,
        deployment: &str,
        app: u64,
        ids: &str,
    ) -> Result<Option<MultiGuildConfig>, sqlx::Error> {
        MultiGuildConfig::parse(Some(9999), Some(app), |key| match key {
            FLAG => Some(flag.into()),
            GUILDS => Some(ids.into()),
            "TWO_DEPLOY_ENV" => Some(deployment.into()),
            "DISCORD_APPLICATION_ID" => Some("1111".into()),
            _ => None,
        })
    }

    #[test]
    fn flag_off_ignores_invalid_inputs_and_opt_in_requires_staging_scope() {
        for flag in ["", "0", "true"] {
            assert!(parse(flag, "production", 0, "invalid").unwrap().is_none());
        }
        assert!(parse("1", "production", 1111, r#"["2222"]"#).is_err());
        assert!(parse("1", "staging", 1234, r#"["2222"]"#).is_err());
        for ids in [r#"["2222","2222"]"#, r#"["9999"]"#, r#"["0"]"#, "[]"] {
            assert!(parse("1", "staging", 1111, ids).is_err(), "{ids}");
        }
        let live = format!(r#"["{LIVE_GUILD_ID}"]"#);
        assert!(parse("1", "staging", 1111, &live).is_err());
        let config = parse("1", "staging", 1111, r#"["7777","2222"]"#)
            .unwrap()
            .unwrap();
        assert_eq!(config.guilds, [Id::new(2222), Id::new(7777)]);
    }

    #[tokio::test]
    async fn dispatch_selects_only_the_invocation_guild_and_its_confirmed_registration() {
        let config = parse("1", "staging", 1111, r#"["2222","7777"]"#)
            .unwrap()
            .unwrap();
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
        assert!(router.guilds.values().all(|guild| guild.tasks.is_empty()));
        for id in [2222, 7777] {
            assert!(router.route(&interaction(id, id, id + 1)));
            assert_eq!(router.guilds[&Id::new(id)].tasks.len(), 1);
        }
    }
}

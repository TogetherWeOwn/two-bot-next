use two_bot_core::{database_tls::POLICY_SETTING, Config, Secret};

const GUILD: u64 = 123_456_789_012_345_678;

pub fn config() -> Config {
    // The pool stays lazy, so neither synthetic binding opens a socket.
    let database_url = if std::env::var(POLICY_SETTING).as_deref() == Ok("local-only") {
        "postgres://fixture:@127.0.0.1/bot?sslmode=disable"
    } else {
        "postgres://fixture:@bot-fixture.example.com/bot?sslmode=require"
    };
    Config {
        guild_id: Some(GUILD),
        database_url: Some(Secret::new(database_url.to_owned())),
        discord_token: None,
        listen_addr: "127.0.0.1:0".to_owned(),
    }
}

pub fn setting(key: &str) -> Option<String> {
    match key {
        "TWO_BOT_STEAM_IMPORT_ENABLED" => Some("true".to_owned()),
        "TWO_BOT_STEAM_IMPORT_HOUR_UTC" => Some("6".to_owned()),
        "TWO_BOT_STEAM_SOURCE_GUILD_ID" => Some(GUILD.to_string()),
        "TWO_BOT_STEAM_SOURCE_DATABASE_URL" => Some(
            "postgres://two_bot_reader:@steam-fixture.example.com/web?sslmode=require".to_owned(),
        ),
        _ => None,
    }
}

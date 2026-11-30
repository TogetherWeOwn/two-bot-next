{
    type Variables = &'static [(&'static str, &'static str)];
    const CASES: &[(&str, Variables, &str)] = &[
        ("unknown", &[], "two-bot steam-import run-once"),
        ("run-once", &[], "Steam import is disabled"),
        (
            "run-once",
            &[("TWO_BOT_STEAM_IMPORT_ENABLED", "true"), ("GUILD_ID", "invalid")],
            "Steam import requires valid bot bindings",
        ),
        (
            "run-once",
            &[("TWO_BOT_STEAM_IMPORT_ENABLED", "true"), ("GUILD_ID", "123456789012345678")],
            "Steam source guild must match GUILD_ID",
        ),
        (
            "run-once",
            &[
                ("TWO_BOT_STEAM_IMPORT_ENABLED", "true"),
                ("GUILD_ID", "123456789012345678"),
                ("TWO_BOT_STEAM_SOURCE_GUILD_ID", "123456789012345678"),
                ("DATABASE_URL", "postgres://fixture:@127.0.0.1/bot?sslmode=disable"),
                ("TWO_BOT_STEAM_SOURCE_DATABASE_URL", "postgres://private-fixture@127.0.0.1/web"),
            ],
            "Steam source database binding is invalid",
        ),
    ];
    CASES
}

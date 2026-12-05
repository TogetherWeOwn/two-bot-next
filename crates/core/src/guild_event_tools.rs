#[cfg(feature = "db")]
pub mod templates {
    use serde::{Deserialize, Serialize};
    use sqlx::{types::Json, PgPool};

    #[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
    pub struct Template {
        pub title: String,
        pub description: Option<String>,
    }

    pub async fn save(
        pool: &PgPool,
        guild: &str,
        slot: i64,
        template: Template,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO guild_event_tools (guild_id, templates)
                     VALUES ($1, jsonb_build_object($2::text, $3::jsonb))
                     ON CONFLICT (guild_id) DO UPDATE SET templates = guild_event_tools.templates || EXCLUDED.templates, updated_at = now()")
            .bind(guild).bind(slot.to_string()).bind(Json(template)).execute(pool).await?;
        Ok(())
    }

    pub async fn load(
        pool: &PgPool,
        guild: &str,
        slot: i64,
    ) -> Result<Option<Template>, sqlx::Error> {
        let template: Option<Json<Template>> = sqlx::query_scalar(
            "SELECT templates -> $2::text FROM guild_event_tools WHERE guild_id = $1 AND templates ? $2::text",
        )
        .bind(guild)
        .bind(slot.to_string())
        .fetch_optional(pool)
        .await?;
        Ok(template.map(|Json(template)| template))
    }

    pub async fn delete(pool: &PgPool, guild: &str, slot: i64) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE guild_event_tools SET templates = templates - $2::text, updated_at = now()
             WHERE guild_id = $1 AND templates ? $2::text",
        )
        .bind(guild)
        .bind(slot.to_string())
        .execute(pool)
        .await?;
        Ok(result.rows_affected() != 0)
    }
}

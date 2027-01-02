//! Run as a cutover example against the replay's disposable PostgreSQL socket.
use serde_json::json;
use sqlx::{postgres::PgConnectOptions, Connection, PgConnection};
use std::time::Instant;
use two_bot_cutover::guild_dispatch_capture::event_identity::{
    dedup_key, repeats, EventIdentity, Incoming,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = PgConnectOptions::new()
        .socket(std::env::args().nth(1).ok_or("missing replay socket")?)
        .username("bot")
        .database("base");
    let mut conn = PgConnection::connect_with(&options).await?;
    let guild = "1545644954272137297";
    let session = "b".repeat(64);
    let kind = "PRESENCE_UPDATE";
    let frames: Vec<_> = (0..50)
        .map(|i| {
            json!({"op":0,"s":1000001+i,"t":kind,"d":{
                "guild_id":guild,"user":{"id":(1600000000000000000_u64+i).to_string()},
                "status":"online","client_status":{"desktop":"online"},
                "activities":[{"name":"Fixture Game","type":0,"created_at":1700000000000_i64,
                "application_id":"1600000000000000011","timestamps":{"start":1699999999000_i64}}]
            }})
            .to_string()
        })
        .collect();

    // A million rows including 40,000 matching the incoming users in the last five minutes.
    // Use only temporary tables. Never populate the underlying session or history.
    sqlx::query("CREATE TEMP TABLE event_store (LIKE public.event_store INCLUDING DEFAULTS INCLUDING INDEXES)")
        .execute(&mut conn).await?;
    let now: i64 = sqlx::query_scalar("SELECT (extract(epoch from now())*1000000)::bigint")
        .fetch_one(&mut conn)
        .await?;
    let keys: Vec<_> = frames
        .iter()
        .map(|text| {
            let id = EventIdentity::of_dispatch(kind, text);
            dedup_key(String::new(), id.as_ref())
        })
        .collect();
    sqlx::query("INSERT INTO event_store (id,event_type,guild_id,user_id,event_time,dedup_key,presence_status)
        SELECT i, 'PRESENCE_UPDATE', $1, (1600000000000000000 + i % 50)::text,
        to_timestamp($2::bigint / 1000000.0) - (1000001-i)*interval '7.5 milliseconds',
        'voice-presence:' || $1 || ':' || $3 || ':' || i || ($4::text[])[1+i%50], 'online'
        FROM generate_series(1,1000000) i")
        .bind(guild).bind(now).bind(&session).bind(keys).execute(&mut conn).await?;
    sqlx::query("ANALYZE event_store")
        .execute(&mut conn)
        .await?;
    let mut parsing = Vec::new();
    let mut lookup = Vec::new();
    for round in 0..55 {
        let start = Instant::now();
        let ids = frames
            .iter()
            .map(|frame| EventIdentity::of_dispatch(kind, frame))
            .collect::<Option<Vec<_>>>()
            .ok_or("identity missing")?;
        let elapsed = start.elapsed();
        let rows: Vec<_> = (1_000_001..)
            .zip(&ids)
            .map(|(sequence, id)| Incoming {
                event_type: kind,
                identity: Some(id),
                at_us: now,
                session: &session,
                sequence,
                since: 1,
            })
            .collect();
        let start = Instant::now();
        let duplicates = repeats(&mut conn, guild, &rows).await?;
        let query = start.elapsed();
        assert_eq!(duplicates, vec![true; 50]);
        if round >= 5 {
            parsing.push(elapsed);
            lookup.push(query);
        }
    }
    for (name, mut samples) in [("raw parse and hash", parsing), ("prepared lookup", lookup)] {
        samples.sort_unstable();
        eprintln!(
            "{name} per 50, 50 batches: median {:?}, p95 {:?}",
            samples[24], samples[47]
        );
    }
    Ok(())
}

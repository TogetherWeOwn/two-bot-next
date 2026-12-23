//! Packed history: finished days leave the history tables and live on as blocks of bytes.
//!
//! Nothing here deletes a member's data or expires a row. Deletion and expiry stay with the bot's own code. This
//! module only puts the rows that code must see back into their tables first (`thaw`), and packs the rest again.

pub mod codec;

use codec::{Codec, Layout, Row};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use std::collections::BTreeMap;
use two_bot_cutover::retention::PRESENCE_RAW_RETENTION_DAYS;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Table {
    pub name: &'static str,
    /// When the row happened, as a timestamptz.
    pub time: &'static str,
    time_column: &'static str,
    /// Which rows may leave the table. A row stays when live code looks it up by a key that can come back
    /// (`rules-accepted:<member>`), or when work on it is unfinished.
    packable: &'static str,
}

/// In the order one dispatch fills them, so rows of one dispatch sit together in a block.
pub const TABLES: [Table; 6] = [
    Table { name: "event_store", time: "event_time", time_column: "event_time", packable: "t.guild_id = $1" },
    Table {
        name: "community_facts", time: "occurred_at::timestamptz", time_column: "occurred_at",
        packable: "t.guild_id = $1 AND t.event_type IN ('message_created', 'voice_session_started', 'voice_session_ended', 'member_joined')",
    },
    Table {
        name: "operational_audit_log", time: "occurred_at", time_column: "occurred_at",
        packable: "t.guild_id = $1 AND t.delivery_state = 'none'",
    },
    // The journal goes before the events it points at, because that link is how it finds its guild.
    Table {
        name: "rollback_journal", time: "recorded_at", time_column: "recorded_at",
        packable: "t.op = 'insert' AND t.pre_image IS NULL AND t.table_name = 'events' AND t.id < (SELECT max(id) FROM rollback_journal)
            AND EXISTS (SELECT FROM events e WHERE e.id::text = t.row_identity AND e.guild_id = $1)",
    },
    Table {
        name: "events", time: "occurred_at", time_column: "occurred_at",
        // The website's funnel_daily shows a line for every day with an event, so one row of each day stays.
        packable: "t.guild_id = $1 AND t.event_type IN ('voice_session_start', 'voice_session_end') AND t.id <> ALL (ARRAY(
            SELECT min(e.id) FROM events e LEFT JOIN members m ON m.guild_id = e.guild_id AND m.member_id = e.member_id
            WHERE e.guild_id = $1 AND NOT COALESCE(m.is_bot, FALSE) AND e.occurred_at >= $2::date AND e.occurred_at < $3::date
            GROUP BY (e.occurred_at AT TIME ZONE 'UTC')::date))",
    },
    Table { name: "xp_awards", time: "occurred_at", time_column: "occurred_at", packable: "t.guild_id = $1" },
];

/// Bytes of a block that fit one 8 kB page next to the row's own overhead.
const PAGE: usize = 8_096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Only rows no live reader needs to find with SQL.
    Live,
    /// The same without `event_store`, for the older policy that deletes its rows before they would be packed.
    ShortLived,
    /// Every row of the guild, also the ones live SQL must read. Only for the primer and to measure the ceiling.
    Ceiling,
}

pub struct Store {
    scope: Scope,
    codec: Codec,
    layouts: Vec<Layout>,
    types: Vec<Vec<String>>,
}

/// IDs and moments first. Keys and metadata repeat them, so they come last.
fn rank(column: &str, time: &str) -> usize {
    let order = [
        "id",
        "guild_id",
        "user_id",
        "member_id",
        "actor_id",
        "target_id",
        "channel_id",
        "source_channel_id",
        "destination_channel_id",
        "message_id",
    ];
    order
        .iter()
        .position(|&name| name == column)
        .unwrap_or(match column {
            _ if column == time => order.len(),
            "dedup_key" | "entry_id" | "idempotency_key" | "metadata" | "metadata_json" => {
                order.len() + 2
            }
            _ => order.len() + 1,
        })
}

async fn layouts(db: &mut PgConnection) -> Result<(Vec<Layout>, Vec<Vec<String>>)> {
    let (mut layouts, mut types) = (vec![], vec![]);
    for table in &TABLES {
        let mut columns: Vec<(String, String)> = sqlx::query_as(
            "SELECT attname::text, format_type(atttypid, atttypmod) FROM pg_attribute
             WHERE attrelid = $1::regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum",
        )
        .bind(table.name)
        .fetch_all(&mut *db)
        .await?;
        columns.sort_by_key(|(name, _)| rank(name, table.time_column));
        let time = columns
            .iter()
            .position(|(name, _)| name == table.time_column)
            .ok_or("no time column")?;
        let (names, kinds) = columns.into_iter().unzip();
        layouts.push(Layout {
            columns: names,
            time,
        });
        types.push(kinds);
    }
    Ok((layouts, types))
}

impl Store {
    /// `primer` is made-up history. It is stored once, as the block of guild ''.
    pub async fn install(pool: &PgPool, primer: Vec<Row>) -> Result<()> {
        let mut db = pool.acquire().await?;
        let (layouts, _) = layouts(&mut db).await?;
        let body = Codec::new(layouts, &[])?.pack(&primer)?;
        put(&mut db, "", "2015-01-01", "2015-01-01", &body).await
    }

    pub async fn open(pool: &PgPool, scope: Scope) -> Result<Self> {
        let mut db = pool.acquire().await?;
        let (layouts, types) = layouts(&mut db).await?;
        let body = body(&mut db, "", "2015-01-01").await?;
        let primer = if body.is_empty() {
            vec![]
        } else {
            Codec::new(layouts.clone(), &[])?.unpack(&body)?
        };
        Ok(Self {
            scope,
            codec: Codec::new(layouts.clone(), &primer)?,
            layouts,
            types,
        })
    }

    /// Text of every packable row of one guild in `[from, to)`, in time order.
    pub async fn read(
        &self,
        db: &mut PgConnection,
        guild: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<Row>> {
        let mut rows: Vec<(String, usize, Vec<Option<String>>)> = vec![];
        for (at, table) in TABLES.iter().enumerate() {
            let packable = match (self.scope, table.name) {
                (Scope::Ceiling, "events" | "community_facts") => "t.guild_id = $1",
                (Scope::ShortLived, "event_store") => continue,
                _ => table.packable,
            };
            let cells: Vec<_> = self.layouts[at]
                .columns
                .iter()
                .map(|name| format!("t.{name}::text"))
                .collect();
            let found: Vec<(String, Vec<Option<String>>)> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT to_char(t.{time}, 'YYYYMMDDHH24MISSUS'), ARRAY[{}] FROM {} t
                 WHERE {} AND t.{time} >= $2::date AND t.{time} < $3::date ORDER BY t.{time}, {} FOR UPDATE OF t",
                cells.join(", "), table.name, packable, self.layouts[at].columns[0], time = table.time,
            )))
            .bind(guild).bind(from).bind(to).fetch_all(&mut *db).await?;
            rows.extend(found.into_iter().map(|(time, cells)| (time, at, cells)));
        }
        rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        Ok(rows
            .into_iter()
            .map(|(_, table, cells)| Row { table, cells })
            .collect())
    }

    async fn delete(&self, db: &mut PgConnection, rows: &[Row]) -> Result<()> {
        for (at, table) in TABLES.iter().enumerate() {
            let key = if table.name == "operational_audit_log" {
                "entry_id"
            } else {
                "id"
            };
            let column = self.layouts[at]
                .columns
                .iter()
                .position(|name| name == key)
                .ok_or("no key")?;
            let keys: Vec<_> = rows
                .iter()
                .filter(|row| row.table == at)
                .map(|row| row.cells[column].clone())
                .collect();
            let sql = format!(
                "DELETE FROM {} WHERE {key} = ANY($1::text[]::{}[])",
                table.name, self.types[at][column]
            );
            let gone = sqlx::query(AssertSqlSafe(sql))
                .bind(&keys)
                .execute(&mut *db)
                .await?
                .rows_affected();
            if gone != keys.len() as u64 {
                return Err(format!(
                    "{} rows of {} vanished while packing",
                    keys.len() as u64 - gone,
                    table.name
                )
                .into());
            }
        }
        Ok(())
    }

    /// Put rows back exactly as they were, with their own IDs.
    async fn restore(&self, db: &mut PgConnection, rows: &[Row]) -> Result<()> {
        for (at, table) in TABLES.iter().enumerate() {
            let columns = &self.layouts[at].columns;
            for page in rows
                .iter()
                .filter(|row| row.table == at)
                .collect::<Vec<_>>()
                .chunks(5_000)
            {
                let json: Vec<_> = page
                    .iter()
                    .map(|row| {
                        serde_json::Value::Object(
                            columns
                                .iter()
                                .cloned()
                                .zip(row.cells.iter().map(|cell| cell.clone().into()))
                                .collect(),
                        )
                    })
                    .collect();
                let values: Vec<_> = columns
                    .iter()
                    .zip(&self.types[at])
                    .map(|(name, kind)| format!("r.{name}::{kind}"))
                    .collect();
                let given: Vec<_> = columns.iter().map(|name| format!("{name} text")).collect();
                let put = sqlx::query(AssertSqlSafe(format!(
                    "INSERT INTO {} ({}) SELECT {} FROM jsonb_to_recordset($1) AS r({})",
                    table.name,
                    columns.join(", "),
                    values.join(", "),
                    given.join(", "),
                )))
                .bind(serde_json::Value::Array(json))
                .execute(&mut *db)
                .await?
                .rows_affected();
                if put != page.len() as u64 {
                    return Err(format!("{} refused a row it held before", table.name).into());
                }
            }
        }
        Ok(())
    }

    /// Pack one guild's finished days in `[from, before)`, `days` to a block. Each block commits on its own.
    pub async fn pack(
        &self,
        pool: &PgPool,
        guild: &str,
        from: &str,
        before: &str,
        days: i32,
    ) -> Result<()> {
        let blocks: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT d::date::text, (d + $3 * interval '1 day')::date::text, (d + ($3 - 1) * interval '1 day')::date::text
             FROM generate_series($1::timestamp, $2::date - $3 * interval '1 day', $3 * interval '1 day') AS d",
        )
        .bind(from).bind(before).bind(days).fetch_all(pool).await?;
        for (from, to, last) in blocks {
            let mut tx = pool.begin().await?;
            sqlx::query("SET LOCAL TimeZone = 'UTC'")
                .execute(&mut *tx)
                .await?;
            let mut rows = self.read(&mut tx, guild, &from, &to).await?;
            if rows.is_empty() {
                continue;
            }
            let fresh = rows.clone();
            // Rows thawed earlier join the block they came from.
            let old = body(&mut tx, guild, &from).await?;
            if !old.is_empty() {
                rows.extend(self.codec.unpack(&old)?);
                self.sort(&mut rows);
            }
            self.replace(&mut tx, guild, (&from, &last), &rows).await?;
            self.delete(&mut tx, &fresh).await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Bits per row of every column, for the days that are not packed yet.
    pub async fn meter(&self, pool: &PgPool, guild: &str, from: &str, to: &str) -> Result<()> {
        let rows = self
            .read(&mut *pool.acquire().await?, guild, from, to)
            .await?;
        for ((table, column), bits) in self.codec.meter(&rows)? {
            let count = rows.iter().filter(|row| row.table == table).count();
            let column = self.layouts[table]
                .columns
                .get(column)
                .map_or("(shape)", String::as_str);
            println!(
                "{}\t{column}\t{count}\t{:.0}\t{:.2}",
                TABLES[table].name,
                bits / 8.0,
                bits / count as f64
            );
        }
        Ok(())
    }

    fn sort(&self, rows: &mut [Row]) {
        // Both text forms of a moment sort the same once the separator and zone are gone.
        rows.sort_by_cached_key(|row| {
            let text = row.cells[self.layouts[row.table].time]
                .clone()
                .unwrap_or_default();
            let text = text
                .replace('T', " ")
                .trim_end_matches("+00")
                .trim_end_matches('Z')
                .to_owned();
            let text = if text.contains('.') {
                text
            } else {
                format!("{text}.")
            };
            (format!("{text:0<26}"), row.table)
        });
    }

    async fn replace(
        &self,
        db: &mut PgConnection,
        guild: &str,
        days: (&str, &str),
        rows: &[Row],
    ) -> Result<()> {
        sqlx::query("DELETE FROM packed_history WHERE guild_id = $1 AND first_day = $2::date")
            .bind(guild)
            .bind(days.0)
            .execute(&mut *db)
            .await?;
        if rows.is_empty() {
            return Ok(());
        }
        let bytes = self.codec.pack(rows)?;
        if self.codec.unpack(&bytes)? != rows {
            return Err("a packed block did not unpack to the same rows".into());
        }
        put(db, guild, days.0, days.1, &bytes).await
    }

    /// Put every packed row that `wanted` picks back into its table, and keep the rest packed.
    async fn thaw(
        &self,
        pool: &PgPool,
        guild: &str,
        block: impl Fn(&[u8]) -> bool,
        wanted: impl Fn(&Row) -> bool,
    ) -> Result<u64> {
        let mut moved = 0;
        for (first, last) in blocks(pool, guild).await? {
            let mut tx = pool.begin().await?;
            sqlx::query("SET LOCAL TimeZone = 'UTC'")
                .execute(&mut *tx)
                .await?;
            let bytes = body(&mut tx, guild, &first).await?;
            if !block(&bytes) {
                continue;
            }
            let (out, keep): (Vec<_>, Vec<_>) =
                self.codec.unpack(&bytes)?.into_iter().partition(&wanted);
            if out.is_empty() {
                continue;
            }
            self.replace(&mut tx, guild, (&first, &last), &keep).await?;
            self.restore(&mut tx, &out).await?;
            tx.commit().await?;
            moved += out.len() as u64;
        }
        Ok(moved)
    }

    /// Before any deletion about a member: every row that mentions them, in any column.
    pub async fn thaw_member(&self, pool: &PgPool, guild: &str, member: &str) -> Result<u64> {
        let id: u64 = member.parse()?;
        self.thaw(
            pool,
            guild,
            |bytes| Codec::people(bytes).map_or(true, |people| people.contains(&id)),
            |row| {
                row.cells.iter().flatten().any(|cell| {
                    cell.match_indices(member).any(|(at, _)| {
                        let digit = |i: Option<usize>| {
                            i.and_then(|i| cell.as_bytes().get(i))
                                .is_some_and(u8::is_ascii_digit)
                        };
                        !digit(at.checked_sub(1)) && !digit(Some(at + member.len()))
                    })
                })
            },
        )
        .await
    }

    /// Before expiry: every row of the given tables at or before the cutoff (`2026-12-11 00:00:00`, UTC).
    async fn thaw_expired(
        &self,
        pool: &PgPool,
        guild: &str,
        tables: &[&str],
        cutoff: &str,
    ) -> Result<u64> {
        self.thaw(
            pool,
            guild,
            |_| true,
            |row| {
                let time = self.layouts[row.table].time;
                tables.contains(&TABLES[row.table].name)
                    && row.cells[time]
                        .as_deref()
                        .is_some_and(|text| text.trim_end_matches("+00") <= cutoff)
            },
        )
        .await
    }

    /// Before a retention run: every row old enough for its shortest limit. Retention still decides. A row it keeps
    /// stays in its table until the next pack.
    pub async fn thaw_for_retention(&self, pool: &PgPool, guild: &str) -> Result<u64> {
        let cutoff: String = sqlx::query_scalar(
            "SELECT to_char(now() AT TIME ZONE 'UTC' - make_interval(days => $1) + interval '1 hour', 'YYYY-MM-DD HH24:MI:SS')",
        )
        .bind(PRESENCE_RAW_RETENTION_DAYS).fetch_one(pool).await?;
        self.thaw_expired(
            pool,
            guild,
            &["event_store", "events", "operational_audit_log"],
            &cutoff,
        )
        .await
    }

    pub async fn thaw_all(&self, pool: &PgPool, guild: &str) -> Result<u64> {
        self.thaw(pool, guild, |_| true, |_| true).await
    }

    /// With a server's purge. The journal has no server column, so today its rows outlive the purge. They still do.
    pub async fn forget_guild(&self, pool: &PgPool, guild: &str) -> Result<()> {
        self.thaw(
            pool,
            guild,
            |_| true,
            |row| TABLES[row.table].name == "rollback_journal",
        )
        .await?;
        sqlx::query("DELETE FROM packed_history WHERE guild_id = $1")
            .bind(guild)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// One message's stored rows, by ID. Its day is inside the ID, so this opens one block.
    pub async fn message(
        &self,
        pool: &PgPool,
        guild: &str,
        message: &str,
    ) -> Result<Vec<BTreeMap<String, String>>> {
        let made = (message.parse::<u64>()? >> 22) as i64 + 1_420_070_400_000;
        let first: Option<String> = sqlx::query_scalar(
            "SELECT first_day::text FROM packed_history WHERE guild_id = $1 AND piece = 0
             AND (to_timestamp($2::double precision / 1000) AT TIME ZONE 'UTC')::date BETWEEN first_day AND last_day",
        )
        .bind(guild).bind(made).fetch_optional(pool).await?;
        let Some(first) = first else {
            return Ok(vec![]);
        };
        let bytes = body(&mut *pool.acquire().await?, guild, &first).await?;
        let rows = self.codec.unpack(&bytes)?;
        let column = self.layouts[0]
            .columns
            .iter()
            .position(|name| name == "message_id")
            .ok_or("no message_id")?;
        Ok(rows
            .into_iter()
            .filter(|row| row.table == 0 && row.cells[column].as_deref() == Some(message))
            .map(|row| {
                self.layouts[0]
                    .columns
                    .iter()
                    .cloned()
                    .zip(row.cells)
                    .filter_map(|(name, cell)| Some((name, cell?)))
                    .collect()
            })
            .collect())
    }
}

pub async fn blocks(pool: &PgPool, guild: &str) -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "SELECT first_day::text, last_day::text FROM packed_history WHERE guild_id = $1 AND piece = 0 ORDER BY first_day",
    )
    .bind(guild).fetch_all(pool).await?)
}

async fn body(db: &mut PgConnection, guild: &str, first: &str) -> Result<Vec<u8>> {
    let pieces: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT body FROM packed_history WHERE guild_id = $1 AND first_day = $2::date ORDER BY piece",
    )
    .bind(guild).bind(first).fetch_all(db).await?;
    Ok(pieces.concat())
}

async fn put(
    db: &mut PgConnection,
    guild: &str,
    first: &str,
    last: &str,
    bytes: &[u8],
) -> Result<()> {
    for (piece, body) in bytes.chunks(PAGE).enumerate() {
        sqlx::query("INSERT INTO packed_history (guild_id, first_day, piece, last_day, body) VALUES ($1, $2::date, $3, $4::date, $5)")
            .bind(guild).bind(first).bind(i16::try_from(piece)?).bind(last).bind(body).execute(&mut *db).await?;
    }
    Ok(())
}

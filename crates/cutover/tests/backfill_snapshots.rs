//! Discord history snapshots (`backfill-metadata --snapshot`), from the request to the stored row.
//!
//! Each test calls `Snapshot::run`, as the command does. Requests take the durable send
//! admission and go to a scripted Discord on loopback. Rows land in a disposable database with
//! the real migrations. Every ID is synthetic.
//!
//! Run: `cargo test -p two-bot-cutover --locked --test backfill_snapshots` with
//! `TWO_TEST_DATABASE_URL` set to the disposable test database.

#[path = "backfill_snapshots/audit_log.rs"]
mod audit_log;
#[path = "backfill_snapshots/bans_invites_onboarding.rs"]
mod bans_invites_onboarding;
#[path = "backfill_snapshots/event_users_reactions_pins.rs"]
mod event_users_reactions_pins;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, ClaimFuture, PgSendAdmission, SendAdmission,
    TokenKey,
};
use two_bot_cutover::backfill_snapshot::Snapshot;
use two_bot_cutover::cli::Args;
use two_bot_cutover::privacy::{opt_back_in, opt_out_member};
use two_bot_cutover::staging_migrate::MIGRATOR;
use two_bot_cutover::{CutoverDb, RestClient};
use two_bot_store::backfill_cursors::{get_backfill_cursor, put_backfill_cursor};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "444444444444444444";
const CHANNEL: &str = "555555555555555555";
const TOKEN: &str = "fixture-only-snapshot-token";
/// Discord's page size for every paged snapshot but pins.
const PAGE: usize = 100;
/// Lets `Backfill::set_clock` replace the clock that dates snapshot rows.
const SEARCH_PATH: &str = "public, pg_catalog";
/// Text that Discord sends beside the IDs. It must never be stored.
const SENTINEL: &str = "NEVER PERSIST hello world";

struct Reply {
    status: u16,
    headers: &'static str,
    body: Value,
}

fn page(body: Value) -> Reply {
    Reply {
        status: 200,
        headers: "",
        body,
    }
}

fn limited_for_one_second() -> Reply {
    Reply {
        status: 429,
        headers: "Retry-After: 1\r\n",
        body: json!({"message": "You are being rate limited.", "retry_after": 1.0, "global": false}),
    }
}

#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    at: Instant,
}

impl Request {
    fn query(&self, key: &str) -> Option<&str> {
        let mut values = self.query.iter().filter(|(name, _)| name == key);
        let value = values.next().map(|(_, value)| value.as_str());
        assert!(values.next().is_none(), "{key} is sent twice: {self:?}");
        value
    }
}

/// Serves the scripted pages in order. A request past the script gets a 404, which fails the
/// snapshot.
struct Discord {
    origin: String,
    seen: Arc<Mutex<Vec<Request>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Discord {
    async fn start(script: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn({
            let seen = seen.clone();
            let mut script = VecDeque::from(script);
            async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let request = read_request(&mut stream).await;
                    let reply = public_channel(&request.path)
                        .or_else(|| script.pop_front())
                        .unwrap_or(Reply {
                            status: 404,
                            headers: "",
                            body: json!({}),
                        });
                    seen.lock().unwrap().push(request);
                    let body = reply.body.to_string();
                    let head = format!(
                        "HTTP/1.1 {} Fixture\r\ncontent-type: application/json\r\n{}content-length: {}\r\nconnection: close\r\n\r\n",
                        reply.status,
                        reply.headers,
                        body.len()
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                    stream.write_all(body.as_bytes()).await.unwrap();
                }
            }
        });
        Self { origin, seen, task }
    }

    fn all(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }

    /// The snapshot reads, without the checks that the channel is public.
    fn reads(&self) -> Vec<Request> {
        let mut requests = self.all();
        requests.retain(|request| public_channel(&request.path).is_none());
        requests
    }
}

impl Drop for Discord {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(stream: &mut TcpStream) -> Request {
    let mut bytes = Vec::new();
    while !bytes.windows(4).any(|end| end == b"\r\n\r\n") {
        assert_ne!(stream.read_buf(&mut bytes).await.unwrap(), 0);
    }
    let head = String::from_utf8(bytes).unwrap();
    let mut words = head.split(' ');
    let method = words.next().unwrap().to_owned();
    let url = url::Url::parse(&format!("http://fixture{}", words.next().unwrap())).unwrap();
    Request {
        method,
        path: url.path().to_owned(),
        query: url.query_pairs().into_owned().collect(),
        at: Instant::now(),
    }
}

/// What Discord answers when the bot checks that everyone can read `CHANNEL`.
fn public_channel(path: &str) -> Option<Reply> {
    if path == format!("/api/v10/channels/{CHANNEL}") {
        return Some(page(json!({
            "id": CHANNEL, "guild_id": GUILD, "type": 0, "name": "general",
            "topic": SENTINEL, "permission_overwrites": [],
        })));
    }
    // View channel and read message history.
    let everyone = json!([{"id": GUILD, "name": SENTINEL, "permissions": "66560"}]);
    (path == format!("/api/v10/guilds/{GUILD}/roles")).then(|| page(everyone))
}

/// The durable admission, with a count of the requests it let through.
#[derive(Debug)]
struct Admission {
    durable: PgSendAdmission,
    admitted: AtomicUsize,
}

impl SendAdmission for Admission {
    fn token_key(&self) -> &TokenKey {
        self.durable.token_key()
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async {
            let permit = self.durable.admit().await?;
            self.admitted.fetch_add(1, Ordering::Relaxed);
            Ok(permit)
        })
    }

    fn admit_until(&self, at: tokio::time::Instant) -> ClaimFuture<'_> {
        Box::pin(async move {
            let permit = self.durable.admit_until(at).await?;
            self.admitted.fetch_add(1, Ordering::Relaxed);
            Ok(permit)
        })
    }
}

struct Backfill {
    db: TestDatabase,
    pool: PgPool,
    discord: Discord,
    admission: Arc<Admission>,
    rest: RestClient,
}

impl Backfill {
    async fn start(script: Vec<Reply>) -> Self {
        // An operator turns these on. They are set once, before any test reads the environment.
        static ACTIVATE: Once = Once::new();
        ACTIVATE.call_once(|| {
            let _ = two_bot_testsupport::rustls_provider().install_default();
            std::env::set_var("TWO_DISCORD_SNAPSHOT_BACKFILL", "1");
            std::env::set_var("TWO_DISCORD_SNAPSHOT_REACTION_USERS", "1");
            std::env::set_var("TWO_RETENTION_MODE", "execute");
        });
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("set TWO_TEST_DATABASE_URL");
        let db = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
        let pool = db.pool_with_search_path(SEARCH_PATH).await.unwrap();
        let discord = Discord::start(script).await;
        let (admission, rest) = client(&pool, &discord);
        Self {
            db,
            pool,
            discord,
            admission,
            rest,
        }
    }

    /// Start again as a new process would, with only what the database kept.
    async fn restart(&mut self) {
        self.pool.close().await;
        self.pool = self.db.pool_with_search_path(SEARCH_PATH).await.unwrap();
        let admitted = self.admission.admitted.load(Ordering::Relaxed);
        (self.admission, self.rest) = client(&self.pool, &self.discord);
        self.admission.admitted.store(admitted, Ordering::Relaxed);
    }

    /// Stop the clock that dates snapshot rows at `seconds`. Everything else keeps real time.
    async fn set_clock(&self, seconds: i64) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE OR REPLACE FUNCTION public.statement_timestamp() RETURNS timestamptz
             LANGUAGE sql STABLE AS 'SELECT to_timestamp({seconds})'"
        )))
        .execute(&self.pool)
        .await
        .unwrap();
        let clock: i64 =
            sqlx::query_scalar("SELECT extract(epoch FROM statement_timestamp())::bigint")
                .fetch_one(&self.pool)
                .await
                .unwrap();
        assert_eq!(clock, seconds, "the snapshot pool reads the stopped clock");
    }

    /// Run `backfill-metadata --snapshot` and return the cursor it prints when there is more.
    async fn snapshot(&self, args: &[&str]) -> Result<Option<String>, &'static str> {
        let args: Vec<_> = args.iter().map(ToString::to_string).collect();
        let snapshot = Snapshot::parse(GUILD.parse().unwrap(), &Args::parse(&args))?;
        tokio::time::timeout(
            Duration::from_secs(30),
            snapshot.run(&self.pool, &self.rest),
        )
        .await
        .expect("a snapshot ends")
    }

    async fn resume(&self, args: &[&str], cursor: &str) -> Result<Option<String>, &'static str> {
        let cursor = format!("--cursor={cursor}");
        self.snapshot(&[args, &[&cursor]].concat()).await
    }

    async fn checkpoint(&self, family: &str, cursor: &str) {
        put_backfill_cursor(&self.pool, family, cursor)
            .await
            .unwrap();
    }

    async fn cursor(&self, family: &str) -> Option<String> {
        get_backfill_cursor(&self.pool, family).await.unwrap()
    }

    async fn assert_no_zero_cursor(&self) {
        let zeros: i64 =
            sqlx::query_scalar("SELECT count(*) FROM backfill_cursors WHERE cursor IN ('', '0')")
                .fetch_one(&self.pool)
                .await
                .unwrap();
        assert_eq!(zeros, 0, "no zero or empty cursor may be stored");
    }

    async fn opt_out(&self, member: &str) {
        let db = CutoverDb::from_pool(self.pool.clone());
        opt_out_member(&db, GUILD, member, "fixture").await.unwrap();
    }

    /// Opt out and in again. History from before the member came back stays out.
    async fn opt_out_and_return(&self, member: &str) {
        self.opt_out(member).await;
        let db = CutoverDb::from_pool(self.pool.clone());
        assert!(opt_back_in(&db, GUILD, member).await.unwrap());
    }

    /// Every stored row of one kind, in the order the test names.
    async fn rows(&self, kind: &str, order: &str) -> Vec<Value> {
        let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb(e) FROM event_store e WHERE event_type = $1 AND guild_id = $2 ORDER BY {order}"
        )))
        .bind(kind)
        .bind(GUILD)
        .fetch_all(&self.pool)
        .await
        .unwrap();
        for row in &rows {
            assert!(row["event_time"].is_string(), "every row has its time");
        }
        rows
    }

    /// One column of every stored row of one kind, sorted.
    async fn column(&self, kind: &str, column: &str) -> Vec<String> {
        let rows = self.rows(kind, column).await;
        let text = |row: &Value| row[column].as_str().unwrap().to_owned();
        rows.iter().map(text).collect()
    }

    /// The columns that rows of one kind fill, with their types. The table is shared, so its
    /// other columns must stay empty.
    async fn filled_columns(&self, kind: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT DISTINCT c.column_name::text, c.data_type::text
             FROM event_store e CROSS JOIN LATERAL jsonb_each(to_jsonb(e)) AS v(name, value)
             JOIN information_schema.columns c ON c.table_schema = 'public'
                  AND c.table_name = 'event_store' AND c.column_name = v.name
             WHERE e.event_type = $1 AND v.value NOT IN ('null', '[]') ORDER BY 1",
        )
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// Check what holds after every backfill, then remove the database.
    async fn finish(self) {
        let requests = self.discord.all();
        assert!(requests.iter().all(|request| request.method == "GET"));
        assert_eq!(
            self.admission.admitted.load(Ordering::Relaxed),
            requests.len(),
            "every request takes the send admission"
        );
        let leaks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM event_store e WHERE to_jsonb(e)::text ~* 'never persist|hello world'",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(leaks, 0, "no text from Discord may be stored");
        self.pool.close().await;
        self.db.close().await.unwrap();
    }
}

fn client(pool: &PgPool, discord: &Discord) -> (Arc<Admission>, RestClient) {
    let admission = Arc::new(Admission {
        durable: PgSendAdmission::new(pool.clone(), TOKEN).unwrap(),
        admitted: AtomicUsize::new(0),
    });
    let origin = Some(discord.origin.clone());
    let rest = RestClient::with_admission(TOKEN.to_owned(), origin, admission.clone());
    (admission, rest)
}

fn columns(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(name, kind): &(&str, &str)| ((*name).to_owned(), (*kind).to_owned());
    expected.iter().map(owned).collect()
}

fn assert_limits(requests: &[Request], most: usize) {
    for request in requests {
        let limit: usize = request.query("limit").unwrap().parse().unwrap();
        assert!(
            (1..=most).contains(&limit),
            "limit outside 1-{most}: {request:?}"
        );
    }
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The smallest Discord ID for this second.
fn id_at(seconds: i64) -> String {
    two_bot_cutover::date_to_snowflake(u64::try_from(seconds).unwrap() * 1_000)
}

/// A page of member IDs in Discord's order, which is ascending.
fn members(first: u64) -> Vec<String> {
    (first..).take(PAGE).map(|id| id.to_string()).collect()
}

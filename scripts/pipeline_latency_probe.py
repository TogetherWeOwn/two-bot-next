"""Instrument a disposable source checkout for the hosted checkpoint comparison."""

from pathlib import Path
import sys


def edit(root, name, replacements):
    path = root / name
    source = path.read_text()
    for before, after in replacements:
        if source.count(before) != 1:
            raise SystemExit(f"{name}: expected one timing anchor for {before!r}")
        source = source.replace(before, after)
    path.write_text(source)


def instrument(root):
    writer = root / "crates/cutover/src/gateway_funnel_commit.rs"
    has_mutex = "let _turn = self.writer.lock().await;" in writer.read_text()
    before = ("        let _turn = self.writer.lock().await;\n" if has_mutex else "") + "        let Some(last)"
    after = """        let timing = std::env::var_os("TWO_TEST_CHECKPOINT_LATENCY").is_some();
        let clock = || timing.then(std::time::Instant::now);
        let elapsed = |start: Option<std::time::Instant>| {
            start.map_or(0, |time| time.elapsed().as_micros() as u64)
        };
        let started = clock();
"""
    if has_mutex:
        after += """        let lock_started = clock();
        let _turn = self.writer.lock().await;
        let writer_wait_us = elapsed(lock_started);
"""
    else:
        after += "        let writer_wait_us = 0u64;\n"
    after += "        let Some(last)"
    edit(root, "crates/cutover/src/gateway_funnel_commit.rs", [
        (before, after),
        ("    failures: Vec<(i64, String)>,", "    failures: Vec<(i64, String)>,\n    shard_lock_wait_us: u64,"),
        ("        let mut tx = self.pool.begin().await?;", """        let stage = clock();
        let mut lease = self.pool.acquire().await?;
        let pool_acquire_us = elapsed(stage);
        let stage = clock();
        let mut tx = sqlx::Acquire::begin(&mut *lease).await?;
        let begin_us = elapsed(stage);
        let stage = clock();"""),
        ("        let reply = sqlx::query_scalar", """        let table_lock_us = elapsed(stage);
        let stage = clock();
        let reply = sqlx::query_scalar"""),
        (".bind(sqlx::types::Json(json!({\"events\": events, \"touches\": touches})))",
         ".bind(sqlx::types::Json(json!({\"events\": events, \"touches\": touches, \"trace_timing\": timing})))"),
        ("        let Some(sqlx::types::Json(reply)) = reply else {", """        let write_us = elapsed(stage);
        let Some(sqlx::types::Json(reply)) = reply else {"""),
        ("        tx.commit().await?;", """        let stage = clock();
        tx.commit().await?;
        let commit_roundtrip_us = elapsed(stage);
        drop(lease);
        if timing {
            tracing::trace!(target: "checkpoint_latency_probe", sequence = cursor.sequence,
                writer_wait_us, pool_acquire_us, begin_us, table_lock_us, write_us,
                shard_lock_wait_us = reply.shard_lock_wait_us, commit_roundtrip_us,
                store_total_us = elapsed(started));
        }"""),
    ])
    edit(root, "crates/cutover/migrations/0503_gateway_funnel_commit.sql", [
        ("    payload jsonb;", """    payload jsonb;
    shard_started timestamptz;
    shard_lock_wait_us bigint := 0;"""),
        ("    PERFORM pg_advisory_xact_lock", """    IF request::jsonb->>'trace_timing' = 'true' THEN
        shard_started := clock_timestamp();
    END IF;
    PERFORM pg_advisory_xact_lock"""),
        ("    SELECT saved.session_id, saved.seq", """    IF shard_started IS NOT NULL THEN
        shard_lock_wait_us := EXTRACT(epoch FROM clock_timestamp() - shard_started) * 1000000;
    END IF;
    SELECT saved.session_id, saved.seq"""),
        ("jsonb_build_object('previous_sequence', previous_sequence, 'failures', failures)::text,",
         "jsonb_build_object('previous_sequence', previous_sequence, 'failures', failures,\n"
         "                           'shard_lock_wait_us', shard_lock_wait_us)::text,"),
    ])
    edit(root, "crates/testsupport/src/pipeline_integrity.rs", [
        ("#[derive(Default)]\nstruct CompletionWindow", """static COMMIT_SERVER_US: std::sync::Mutex<Vec<f64>> = std::sync::Mutex::new(Vec::new());

pub fn take_commit_server_us() -> Vec<f64> {
    std::mem::take(&mut *COMMIT_SERVER_US.lock().unwrap_or_else(|error| error.into_inner()))
}

#[derive(Default)]
struct CompletionWindow"""),
        ("            *self.statements.entry(statement.to_owned()).or_default() += 1;", """            if statement == "COMMIT" && std::env::var_os("TWO_TEST_CHECKPOINT_LATENCY").is_some() {
                COMMIT_SERVER_US.lock().unwrap_or_else(|error| error.into_inner())
                    .push(millis.parse::<f64>()? * 1000.0);
            }
            *self.statements.entry(statement.to_owned()).or_default() += 1;"""),
    ])
    edit(root, "crates/discord/examples/pipeline_bench.rs", [
        ("    commits: Arc<AtomicU64>,\n}", """    commits: Arc<AtomicU64>,
    stages: Arc<std::sync::Mutex<BTreeMap<u64, BTreeMap<String, u64>>>>,
}

#[derive(Default)]
struct ProbeFields(BTreeMap<String, u64>);

impl Visit for ProbeFields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_owned(), value);
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}"""),
        ('        if event.metadata().target() == "sqlx::query" {', """        if event.metadata().target() == "checkpoint_latency_probe" {
            let mut fields = ProbeFields::default();
            event.record(&mut fields);
            if let Some(sequence) = fields.0.remove("sequence") {
                self.stages.lock().unwrap_or_else(|error| error.into_inner())
                    .entry(sequence).or_default().extend(fields.0);
            }
        }
        if event.metadata().target() == "sqlx::query" {"""),
        ("        let (action, _) = store", """        let timing = std::env::var_os("TWO_TEST_CHECKPOINT_LATENCY").is_some();
        let storage_started = timing.then(Instant::now);
        let (action, _) = store"""),
        ("""        Ok(self
            .started
            .elapsed()
            .saturating_sub(self.oracle_elapsed)
            .as_secs_f64()
            * 1_000_000.0)""", """        let latency = self.started.elapsed().saturating_sub(self.oracle_elapsed);
        if let Some(storage_started) = storage_started {
            tracing::trace!(target: "checkpoint_latency_probe", sequence = self.checkpoint.sequence,
                handler_total_us = latency.as_micros() as u64,
                dispatch_queue_us = storage_started.duration_since(self.started)
                    .saturating_sub(self.oracle_elapsed).as_micros() as u64);
        }
        Ok(latency.as_secs_f64() * 1_000_000.0)"""),
        ("    let replay_started = Instant::now();", """    queries.stages.lock().unwrap_or_else(|error| error.into_inner()).clear();
    let replay_started = Instant::now();"""),
        ('    report["evidence"]["disposable_database_dropped"] = json!(true);', """    report["evidence"]["disposable_database_dropped"] = json!(true);
    if std::env::var_os("TWO_TEST_CHECKPOINT_LATENCY").is_some() {
        let timings = queries.stages.lock().unwrap_or_else(|error| error.into_inner());
        let commits = two_bot_testsupport::pipeline_integrity::take_commit_server_us();
        ensure!(timings.len() as u64 == config.events() && timings.len() == commits.len(),
            "timing and committed dispatcher identities disagree");
        report["checkpoint_latency_probe"] = json!(timings.iter().zip(commits).map(
            |((sequence, stages), server_commit_us)| {
                json!({"sequence": sequence, "stages": stages, "server_commit_us": server_commit_us})
            }).collect::<Vec<_>>());
    }"""),
    ])


if __name__ == "__main__":
    instrument(Path(sys.argv[1]))

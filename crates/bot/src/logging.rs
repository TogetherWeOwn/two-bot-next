//! Container log contract; see docs/logging.md.

use std::fmt;
use std::time::Instant;

use serde_json::{Map, Value};
use tracing::{Event, Subscriber};
use tracing_log::NormalizeEvent;
use tracing_subscriber::{
    filter::{filter_fn, FilterExt, LevelFilter},
    fmt::{
        format::{JsonFields, Writer},
        time::{FormatTime, SystemTime},
        FmtContext, FormatEvent, FormatFields, FormattedFields, MakeWriter,
    },
    layer::{Context, Filter, SubscriberExt},
    registry::LookupSpan,
    util::SubscriberInitExt,
    EnvFilter, Layer,
};

pub(crate) const GATEWAY_ENDPOINT_REFUSAL_EVENT: &str = "gateway_resume_endpoint_policy_refused";

pub(crate) async fn time_startup<T>(
    phase: &'static str,
    work: impl std::future::Future<Output = T>,
) -> T {
    let started = Instant::now();
    let output = work.await;
    startup_phase(phase, started);
    output
}

pub(crate) fn startup_phase(phase: &'static str, started: Instant) {
    tracing::info!(
        msg = "startup_phase_finished",
        startup_phase = phase,
        duration_ms = started.elapsed().as_millis() as u64,
        "startup phase finished"
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogFormat {
    Json,
    Pretty,
}

impl LogFormat {
    fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("pretty") => Self::Pretty,
            _ => Self::Json,
        }
    }
}

pub fn init() {
    let format = std::env::var("LOG_FORMAT").ok();
    let rust_log = std::env::var("RUST_LOG").ok();
    let log_level = std::env::var("LOG_LEVEL").ok();
    let (rust_log_invalid, log_level_invalid) =
        boot_warning_flags(rust_log.as_deref(), log_level.as_deref());
    subscriber(
        LogFormat::from_setting(format.as_deref()),
        filter(rust_log.as_deref(), log_level.as_deref()),
        std::io::stdout,
    )
    .init();
    emit_boot_warnings(rust_log_invalid, log_level_invalid);
    if format
        .as_deref()
        .is_some_and(|v| v != "json" && v != "pretty")
    {
        // Never echo configuration values: even a malformed setting can be a secret.
        tracing::warn!(msg = "log_format_invalid", "using JSON log format");
    }
}

pub fn with_http_context(router: axum::Router) -> axum::Router {
    use axum::{extract::Request, middleware::Next};
    use tracing::{instrument::WithSubscriber, Instrument};

    // Axum spawns connection tasks without the serving future's context. Capture
    // it at construction and restore it around the entire TraceLayer invocation.
    // https://docs.rs/axum/0.8.9/axum/middleware/fn.from_fn.html
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    router.layer(axum::middleware::from_fn(
        move |request: Request, next: Next| {
            next.run(request)
                .instrument(span.clone())
                .with_subscriber(dispatch.clone())
        },
    ))
}

pub fn run_span() -> tracing::Span {
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let run_id = format!("{started}-{}", std::process::id());
    tracing::info_span!("run", run_id)
}

pub fn gateway_span(guild_id: u64) -> tracing::Span {
    tracing::info_span!("gateway", guild_id = %guild_id).or_current()
}

pub fn shard_closed(message: &twilight_gateway::Message) {
    if let twilight_gateway::Message::Close(frame) = message {
        tracing::warn!(msg = "shard_closed", code = frame.as_ref().map(|f| f.code));
    }
}

/// Emit one warn-level line per present-but-unparsable log key, naming the
/// key without echoing its value. Call after the subscriber is installed so
/// the lines flow through the fallback filter (subject to it, like
/// `log_format_invalid`).
fn emit_boot_warnings(rust_log_invalid: bool, log_level_invalid: bool) {
    if rust_log_invalid {
        tracing::warn!(
            msg = "rust_log_invalid",
            "ignoring invalid RUST_LOG; using LOG_LEVEL fallback"
        );
    }
    if log_level_invalid {
        tracing::warn!(
            msg = "log_level_invalid",
            "ignoring invalid LOG_LEVEL; using INFO fallback"
        );
    }
}

/// Present-but-unparsable `RUST_LOG`: nonempty (after trim) yet rejected by
/// `EnvFilter::try_new`. Absent, empty and valid values stay quiet.
fn rust_log_unparsable(rust_log: Option<&str>) -> bool {
    matches!(
        rust_log.filter(|value| !value.trim().is_empty()),
        Some(value) if EnvFilter::try_new(value).is_err()
    )
}

/// Valid `RUST_LOG` that takes precedence over `LOG_LEVEL`: nonempty (after
/// trim) and accepted by `EnvFilter::try_new`, mirroring `filter()`.
fn rust_log_valid(rust_log: Option<&str>) -> bool {
    matches!(
        rust_log.filter(|value| !value.trim().is_empty()),
        Some(value) if EnvFilter::try_new(value).is_ok()
    )
}

/// Boot-warning flags as `init()` computes them: each present-but-unparsable
/// key warns, except an invalid `LOG_LEVEL` stays quiet when a valid
/// `RUST_LOG` takes precedence (then `LOG_LEVEL` is ignored entirely).
fn boot_warning_flags(rust_log: Option<&str>, log_level: Option<&str>) -> (bool, bool) {
    let rust_log_invalid = rust_log_unparsable(rust_log);
    let log_level_invalid = log_level_unparsable(log_level) && !rust_log_valid(rust_log);
    (rust_log_invalid, log_level_invalid)
}

/// Present-but-unparsable `LOG_LEVEL`: nonempty (after trim) yet rejected by
/// `LevelFilter` parsing. Absent, empty and valid values stay quiet. The parse
/// runs on the raw value so the fallback filter stays exactly as today.
fn log_level_unparsable(log_level: Option<&str>) -> bool {
    matches!(
        log_level.filter(|value| !value.trim().is_empty()),
        Some(value) if value.parse::<LevelFilter>().is_err()
    )
}

fn filter(rust_log: Option<&str>, log_level: Option<&str>) -> EnvFilter {
    // try_new rejects the entire malformed directive rather than writing a plain
    // text diagnostic to stderr. RUST_LOG takes precedence when valid/nonempty.
    // https://docs.rs/tracing-subscriber/0.3.23/tracing_subscriber/filter/struct.EnvFilter.html
    if let Some(value) = rust_log.filter(|v| !v.trim().is_empty()) {
        if let Ok(filter) = EnvFilter::try_new(value) {
            return filter;
        }
    }
    // Empty/blank levels count as missing: `LevelFilter` parses `""` as
    // ERROR, which would silently hide info/warn lines (including boot
    // warnings). Skip empties so absent, empty and whitespace-only all fall
    // back to INFO, matching the detectors and docs.
    let level = log_level
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::INFO);
    // Scope verbosity to our crates (`EnvFilter` matches target prefixes, so
    // one directive covers two_bot, two_bot_core, two_bot_discord and the rest).
    EnvFilter::new(format!("error,two_bot={level}"))
}

fn subscriber<W>(
    format: LogFormat,
    filter: EnvFilter,
    writer: W,
) -> Box<dyn Subscriber + Send + Sync>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let filter = filter.or(CorrelationSpans);
    let layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .log_internal_errors(false)
        .with_writer(writer);
    let failures = FlowFailures.with_filter(filter_fn(FlowFailures::marks));
    match format {
        LogFormat::Json => Box::new(
            tracing_subscriber::registry()
                .with(failures)
                .with(layer.json().event_format(JsonEvent).with_filter(filter)),
        ),
        LogFormat::Pretty => Box::new(tracing_subscriber::registry().with(failures).with(
            layer.pretty().with_filter(filter.and(filter_fn(|metadata| {
                // Pretty can attach the current span even to a root event.
                metadata.name() != GATEWAY_ENDPOINT_REFUSAL_EVENT
            }))),
        )),
    }
}

/// Build identity stamped on every JSON line (docs/logging.md): the image's
/// git SHA, `"unknown"` for local builds. `build_sha` names the built commit
/// and `release` the released commit; the single-image deploy makes them the
/// same value, so both keys carry it rather than inventing a second source.
const BUILD_REVISION: &str = match option_env!("BOT_BUILD_REVISION") {
    Some(revision) => revision,
    None => "unknown",
};

/// Marks the current member flow failed (see `two_bot_core::interaction_scope`):
/// its outcome becomes `failed` with the emitting module as `error_class`, and
/// later replies show the flow's `Ref:`. Only workspace (`two_bot*`) ERROR
/// events, or WARN events that opt in with a `failure` field, count. A
/// diagnostic WARN on a successful path (a rate-limit clock note) never does.
/// Its static per-callsite filter excludes every other callsite from this
/// layer only; the formatter still follows its own `EnvFilter`.
struct FlowFailures;

impl FlowFailures {
    fn marks(metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_event()
            && metadata.target().starts_with("two_bot")
            && (*metadata.level() == tracing::Level::ERROR
                || (*metadata.level() == tracing::Level::WARN
                    && metadata.fields().field("failure").is_some()))
    }
}

impl<S: Subscriber> Layer<S> for FlowFailures {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        two_bot_core::interaction_scope::record_failure(event.metadata().target());
    }
}

/// Span carrying the end-to-end correlation id (see
/// `two_bot_core::internal_actions::REQUEST_ID_HEADER`). Receivers enter one
/// per request and queued follow-up tasks inherit it, so every request-scoped
/// line joins across Worker, Durable Object, container and queued work.
pub fn request_span(request_id: &str) -> tracing::Span {
    tracing::info_span!("request", request_id = %request_id)
}

/// Correlation id for a request span: the inbound `x-request-id` when it has
/// a generated shape, else a fresh [`two_bot_core::internal_actions`]
/// id. Only the validated shape is ever honored or logged, so a
/// caller-supplied secret can never become a join key.
pub fn incoming_request_id(headers: &axum::http::HeaderMap) -> String {
    use two_bot_core::internal_actions::{is_request_id, new_request_id, REQUEST_ID_HEADER};
    headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_request_id(value))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    elapsed.as_millis().try_into().unwrap_or(u64::MAX)
                });
            new_request_id(now_ms, &rand::random())
        })
}

struct CorrelationSpans;

impl<S: Subscriber> Filter<S> for CorrelationSpans {
    fn enabled(&self, metadata: &tracing::Metadata<'_>, _: &Context<'_, S>) -> bool {
        metadata.is_span()
            && (metadata.fields().field("run_id").is_some()
                || metadata.fields().field("guild_id").is_some()
                || metadata.fields().field("interaction_id").is_some()
                || metadata.fields().field("ref").is_some()
                || metadata.fields().field("request_id").is_some()
                || metadata.fields().field("http.request.method").is_some())
    }

    // FilterFn's default event_enabled is true. Under OR that would bypass
    // EnvFilter's dynamic field/span directives; this branch never enables events.
    // https://docs.rs/tracing-subscriber/0.3.23/tracing_subscriber/layer/trait.Filter.html#method.event_enabled
    fn event_enabled(&self, _: &Event<'_>, _: &Context<'_, S>) -> bool {
        false
    }
}

struct JsonEvent;

impl<S> FormatEvent<S, JsonFields> for JsonEvent
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, JsonFields>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut encoded = String::new();
        ctx.field_format()
            .format_fields(Writer::new(&mut encoded), event)?;
        let mut fields: Map<String, Value> =
            serde_json::from_str(&encoded).map_err(|_| fmt::Error)?;
        // `.init()` bridges `log` records (sqlx, hyper, ...) through tracing-log,
        // which gives them the synthetic target `log` and carries the real
        // target/module/file/line in `log.*` fields. Report the real target, as
        // the stock formatters do, and keep the envelope free of `log.*` keys.
        // https://docs.rs/tracing-log/0.2.0/tracing_log/trait.NormalizeEvent.html
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        if event.is_log() {
            fields.retain(|key, _| !key.starts_with("log."));
        }
        let mut spans = Vec::new();
        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                let extensions = span.extensions();
                let mut values: Map<String, Value> =
                    match extensions.get::<FormattedFields<JsonFields>>() {
                        Some(fields) => serde_json::from_str(fields).map_err(|_| fmt::Error)?,
                        None => Map::new(),
                    };
                values.insert("name".into(), span.name().into());
                spans.push(Value::Object(values));
            }
        }
        let mut correlation = Map::new();
        for span in &spans {
            for key in [
                "interaction_id",
                "ref",
                "command",
                "version",
                "guild_id",
                "run_id",
                "request_id",
            ] {
                if let Some(value) = span.get(key) {
                    correlation.insert(key.to_owned(), value.clone());
                }
            }
        }
        for (key, value) in correlation {
            fields.entry(key).or_insert(value);
        }
        for key in ["interaction_id", "guild_id", "run_id"] {
            if fields.get(key).is_some_and(Value::is_number) {
                if let Some(value) = fields.remove(key) {
                    fields.insert(key.into(), value.to_string().into());
                }
            }
        }
        if !fields.contains_key("ref") {
            if let Some(reference) = fields
                .get("interaction_id")
                .and_then(Value::as_str)
                .and_then(|id| id.parse::<u64>().ok())
                .map(two_bot_core::reference::Reference::from_snowflake)
            {
                fields.insert("ref".into(), reference.to_string().into());
            }
        }
        if !spans.is_empty() {
            fields.insert("spans".into(), spans.into());
        } else {
            fields.remove("spans");
        }

        let msg = fields
            .get("msg")
            .and_then(Value::as_str)
            .filter(|name| is_event_name(name))
            .or_else(|| {
                fields
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|name| is_event_name(name))
            })
            .unwrap_or("tracing_event")
            .to_owned();
        let mut ts = String::new();
        SystemTime.format_time(&mut Writer::new(&mut ts))?;
        fields.insert("ts".into(), ts.into());
        fields.insert(
            "level".into(),
            metadata.level().as_str().to_lowercase().into(),
        );
        fields.insert("msg".into(), msg.into());
        fields.insert("target".into(), metadata.target().into());
        fields.insert("build_sha".into(), BUILD_REVISION.into());
        fields.insert("release".into(), BUILD_REVISION.into());
        let line = serde_json::to_string(&fields).map_err(|_| fmt::Error)?;
        writeln!(writer, "{line}")
    }
}

fn is_event_name(name: &str) -> bool {
    !name.is_empty()
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// In-memory JSON log capture for receiver redaction tests (see
/// `eventsub_http::tests`): drives the production formatter so the test
/// proves what staging would emit, not a fixture shape.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl std::io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl<'a> MakeWriter<'a> for Capture {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
impl Capture {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    pub(crate) fn lines(&self) -> Vec<Value> {
        self.text()
            .lines()
            .map(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                assert!(value.is_object());
                for key in ["ts", "level", "msg", "target"] {
                    assert!(value[key].is_string(), "missing string {key}: {line}");
                }
                assert!(!line.contains('\u{1b}'));
                value
            })
            .collect()
    }
}

/// Production JSON subscriber writing into a [`Capture`]: the redaction tests'
/// entry point to the real envelope (build identity, span promotion).
#[cfg(test)]
pub(crate) fn capture_subscriber(capture: Capture) -> Box<dyn Subscriber + Send + Sync> {
    subscriber(LogFormat::Json, filter(None, None), capture)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn incoming_request_id_honors_only_generated_shapes() {
        use two_bot_core::internal_actions::{is_request_id, REQUEST_ID_HEADER};
        let sent = two_bot_core::internal_actions::new_request_id(1_720_000_000_000, &[7u8; 16]);
        let honored = axum::http::HeaderMap::from_iter([(
            axum::http::header::HeaderName::from_static(REQUEST_ID_HEADER),
            axum::http::header::HeaderValue::from_str(&sent).unwrap(),
        )]);
        assert_eq!(incoming_request_id(&honored), sent);
        for bad in [
            "Bearer synthetic-id-secret",
            "https://user:synthetic-id-secret@example.invalid/",
            "short",
        ] {
            let headers = axum::http::HeaderMap::from_iter([(
                axum::http::header::HeaderName::from_static(REQUEST_ID_HEADER),
                axum::http::header::HeaderValue::from_str(bad).unwrap(),
            )]);
            let minted = incoming_request_id(&headers);
            assert!(is_request_id(&minted), "must mint a fresh id for {bad:?}");
            assert_ne!(minted, bad);
        }
        let minted = incoming_request_id(&axum::http::HeaderMap::new());
        assert!(is_request_id(&minted), "missing header must mint an id");
    }

    #[test]
    fn numeric_correlation_ids_are_logged_as_exact_decimal_strings() {
        let capture = Capture::default();
        tracing::subscriber::with_default(capture_subscriber(capture.clone()), || {
            let span = tracing::info_span!("run", run_id = 18_446_744_073_709_551_615u64);
            let _entered = span.enter();
            tracing::warn!(
                interaction_id = 1_234_567_890_123_456_789u64,
                guild_id = 9_007_199_254_740_993u64,
                msg = "fixture_event"
            );
        });
        let line = capture
            .lines()
            .into_iter()
            .find(|line| line["msg"] == "fixture_event")
            .expect("event captured");
        assert_eq!(line["interaction_id"], "1234567890123456789");
        assert_eq!(line["guild_id"], "9007199254740993");
        assert_eq!(line["run_id"], "18446744073709551615");
    }

    #[tokio::test]
    async fn unsupported_dsn_parameters_cannot_reach_json_logs() {
        use tracing::instrument::WithSubscriber;

        let capture = Capture::default();
        for key in ["sslpassword", "api%5Fkey"] {
            let result = two_bot_cutover::connect(
                &format!("postgres://agent_test@agent-testdb/db?{key}=synthetic-log-secret"),
                1,
                true,
            )
            .with_subscriber(subscriber(
                LogFormat::Json,
                filter(None, None),
                capture.clone(),
            ))
            .await;
            match result.unwrap_err() {
                sqlx::Error::InvalidArgument(message) => {
                    assert_eq!(message, "unsupported database URL parameter");
                }
                _ => panic!("DSN was not rejected before connection"),
            }
        }
        assert!(
            capture.text().is_empty(),
            "parser must not log rejected DSNs"
        );
    }

    #[tokio::test]
    async fn http_trace_omits_credential_bearing_uri() {
        use tower::ServiceExt;
        use tracing::instrument::WithSubscriber;

        let capture = Capture::default();
        let state = crate::server::SharedState::new(
            Arc::new(tokio::sync::RwLock::new(
                crate::gateway::GatewayState::Unconfigured,
            )),
            None,
        );
        let request = axum::http::Request::builder()
            .uri("/health?access_token=do-not-log-this-query")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = crate::server::router(state)
            .oneshot(request)
            .with_subscriber(subscriber(
                LogFormat::Json,
                filter(Some("debug"), None),
                capture.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(!capture.lines().is_empty());
        assert!(!capture.text().contains("do-not-log-this-query"));
        assert!(!capture.text().contains("access_token"));
    }

    /// Regression for #625: every line from a library named the target `log`.
    #[test]
    fn a_library_line_names_the_library_that_wrote_it() {
        use tracing_log::log::{Level, Record};

        let capture = Capture::default();
        tracing::subscriber::with_default(capture_subscriber(capture.clone()), || {
            for target in ["sqlx::query", "hyper::client"] {
                let record = Record::builder()
                    .target(target)
                    .level(Level::Error)
                    .module_path(Some(target))
                    .line(Some(7))
                    .args(format_args!("library line"))
                    .build();
                tracing_log::format_trace(&record).unwrap();
            }
            tracing::error!(target: "two_bot::jobs", "own line");
        });
        let lines = capture.lines();
        let targets: Vec<_> = lines.iter().map(|line| &line["target"]).collect();
        assert_eq!(targets, ["sqlx::query", "hyper::client", "two_bot::jobs"]);
        for line in &lines {
            let fields = line.as_object().unwrap();
            assert!(fields.keys().all(|key| !key.starts_with("log.")), "{line}");
        }
    }
}

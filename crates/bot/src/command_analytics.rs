//! Bounded command counters for the Cloudflare Container's private scrape.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
};

use axum::{http::HeaderMap, Json};
use serde::Serialize;
use two_bot_core::interaction_scope::{self, FlowKind, InteractionSummary};

const ACK_HEADER: &str = "x-two-command-analytics-ack";
const ROW_LIMIT: usize = 96;
const MAX_COUNT: u64 = (1 << 53) - 1;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize)]
struct Series {
    command: &'static str,
    kind: &'static str,
    outcome: &'static str,
    error_class: &'static str,
    latency_bucket: &'static str,
}

const OVERFLOW: Series = Series {
    command: "other",
    kind: "other",
    outcome: "overflow",
    error_class: "none",
    latency_bucket: "any",
};

impl Series {
    fn completed(event: &InteractionSummary<'_>) -> Self {
        Self {
            command: event.command_static.unwrap_or("other"),
            kind: event.kind.as_str(),
            outcome: event.outcome.as_str(),
            error_class: event.error_class.unwrap_or("none"),
            latency_bucket: match event.duration.as_millis() {
                0..=99 => "lt_100",
                100..=499 => "lt_500",
                500..=999 => "lt_1000",
                1000..=2999 => "lt_3000",
                _ => "gte_3000",
            },
        }
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct Batch {
    id: String,
    rows: Vec<(Series, u64)>,
}

#[derive(Default)]
struct Counters {
    pending: HashMap<Series, u64>,
    in_flight: Option<Batch>,
}

impl Counters {
    fn record(&mut self, series: Series) {
        let series = if self.pending.contains_key(&series) || self.pending.len() < ROW_LIMIT - 1 {
            series
        } else {
            OVERFLOW
        };
        let count = self.pending.entry(series).or_default();
        *count = (*count + 1).min(MAX_COUNT);
    }

    fn scrape(&mut self, ack: Option<&str>) -> Option<Batch> {
        let in_flight_id = self.in_flight.as_ref().map(|batch| batch.id.as_str());
        if ack.is_some() && ack == in_flight_id {
            self.in_flight = None;
        }
        if self.in_flight.is_none() && !self.pending.is_empty() {
            self.in_flight = Some(Batch {
                id: format!("{:032x}", rand::random::<u128>()),
                rows: self.pending.drain().collect(),
            });
        }
        self.in_flight.clone()
    }
}

fn counters() -> MutexGuard<'static, Counters> {
    static COUNTERS: LazyLock<Mutex<Counters>> = LazyLock::new(Mutex::default);
    COUNTERS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn install() {
    let installed = interaction_scope::set_completion_hook(|event| {
        if event.kind != FlowKind::Message {
            counters().record(Series::completed(event));
        }
    });
    if !installed {
        tracing::warn!(
            error_class = "command_analytics_hook_occupied",
            "command analytics completion hook already registered"
        );
    }
}

pub(crate) async fn scrape(headers: HeaderMap) -> Json<Option<Batch>> {
    let ack = headers
        .get(ACK_HEADER)
        .and_then(|value| value.to_str().ok());
    Json(counters().scrape(ack))
}

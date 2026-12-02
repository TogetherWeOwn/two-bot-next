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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use two_bot_core::interaction_scope::Outcome;

    #[test]
    fn caps_cardinality_and_counts_overflow() {
        let mut counters = Counters::default();
        for command in ["help", "rank", "lfg", "ticket", "voice"] {
            for outcome in [
                Outcome::Ok,
                Outcome::Failed,
                Outcome::Panicked,
                Outcome::Cancelled,
            ] {
                for ms in [0, 100, 500, 1000, 3000] {
                    counters.record(Series::completed(&InteractionSummary {
                        command,
                        command_static: Some(command),
                        kind: FlowKind::Slash,
                        outcome,
                        error_class: None,
                        duration: Duration::from_millis(ms),
                    }));
                }
            }
        }
        assert_eq!(counters.pending.len(), ROW_LIMIT);
        assert_eq!(counters.pending.values().sum::<u64>(), 100);
        assert_eq!(counters.pending.get(&OVERFLOW), Some(&5));
    }

    #[test]
    fn aggregates_commands_and_retries_until_the_batch_is_acknowledged() {
        let mut counters = Counters::default();
        let event = InteractionSummary {
            command: "help",
            command_static: Some("help"),
            kind: FlowKind::Slash,
            outcome: Outcome::Ok,
            error_class: None,
            duration: Duration::from_millis(99),
        };
        let ok = Series::completed(&event);
        let failed = Series::completed(&InteractionSummary {
            command: "synthetic custom name",
            command_static: None,
            outcome: Outcome::Failed,
            error_class: Some("handler_error"),
            duration: Duration::from_millis(100),
            ..event
        });
        assert_eq!(ok.latency_bucket, "lt_100");
        assert_eq!(failed.latency_bucket, "lt_500");
        assert_eq!(failed.command, "other");
        counters.record(ok);
        counters.record(ok);

        let first = counters.scrape(None).expect("first batch");
        assert_eq!(first.rows.len(), 1);
        assert_eq!(first.rows[0].1, 2);
        counters.record(failed);
        let pending = counters.scrape(Some("wrong")).expect("pending batch");
        assert_eq!(pending.id, first.id);

        let next = counters.scrape(Some(&first.id)).expect("next batch");
        assert_ne!(next.id, first.id);
        assert_eq!(next.rows.len(), 1);
        assert_eq!(next.rows[0].1, 1);
        assert_eq!(next.rows[0].0.error_class, "handler_error");
        assert!(counters.scrape(Some(&next.id)).is_none());
    }
}

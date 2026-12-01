//! Bounded command counters for the Cloudflare Container's private scrape.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

use axum::{http::HeaderMap, Json};
use serde::Serialize;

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
    fn new(
        command: Option<&'static str>,
        kind: &'static str,
        outcome: &'static str,
        error_class: Option<&'static str>,
        duration: Duration,
    ) -> Self {
        Self {
            command: command.unwrap_or("other"),
            kind,
            outcome,
            error_class: error_class.unwrap_or("none"),
            latency_bucket: match duration.as_millis() {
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
struct Count {
    #[serde(flatten)]
    series: Series,
    count: u64,
}

#[derive(Clone, Serialize)]
pub(crate) struct Batch {
    id: String,
    rows: Vec<Count>,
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
        if self
            .in_flight
            .as_ref()
            .is_some_and(|batch| ack == Some(&batch.id))
        {
            self.in_flight = None;
        }
        if self.in_flight.is_none() && !self.pending.is_empty() {
            self.in_flight = Some(Batch {
                id: format!("{:032x}", rand::random::<u128>()),
                rows: self
                    .pending
                    .drain()
                    .map(|(series, count)| Count { series, count })
                    .collect(),
            });
        }
        self.in_flight.clone()
    }
}

fn counters() -> &'static Mutex<Counters> {
    static COUNTERS: OnceLock<Mutex<Counters>> = OnceLock::new();
    COUNTERS.get_or_init(Mutex::default)
}

pub(crate) fn install() {
    let installed = two_bot_core::interaction_scope::set_completion_hook(|event| {
        let kind = event.kind.as_str();
        // MessageCreate also covers ordinary chat and is not a command counter.
        if kind == "message" {
            return;
        }
        let series = Series::new(
            event.command_static,
            kind,
            event.outcome.as_str(),
            event.error_class,
            event.duration,
        );
        counters()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(series);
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
    Json(
        counters()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .scrape(ack),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_cardinality_and_counts_overflow() {
        let mut counters = Counters::default();
        for command in ["help", "rank", "lfg", "ticket", "voice"] {
            for outcome in ["ok", "failed", "panicked", "cancelled"] {
                for ms in [0, 100, 500, 1000, 3000] {
                    counters.record(Series::new(
                        Some(command),
                        "slash",
                        outcome,
                        None,
                        Duration::from_millis(ms),
                    ));
                }
            }
        }
        let batch = counters.scrape(None).unwrap();
        assert_eq!(batch.rows.len(), ROW_LIMIT);
        assert_eq!(batch.rows.iter().map(|row| row.count).sum::<u64>(), 100);
        assert_eq!(
            batch
                .rows
                .iter()
                .find(|row| row.series == OVERFLOW)
                .unwrap()
                .count,
            5
        );
    }

    #[test]
    fn aggregates_commands_and_retries_until_the_batch_is_acknowledged() {
        let mut counters = Counters::default();
        let ok = Series::new(Some("help"), "slash", "ok", None, Duration::from_millis(99));
        let failed = Series::new(
            None,
            "slash",
            "failed",
            Some("handler_error"),
            Duration::from_millis(100),
        );
        assert_eq!(ok.latency_bucket, "lt_100");
        assert_eq!(failed.latency_bucket, "lt_500");
        assert_eq!(failed.command, "other");
        counters.record(ok);
        counters.record(ok);

        let first = counters.scrape(None).unwrap();
        assert_eq!(first.rows.len(), 1);
        assert_eq!(first.rows[0].count, 2);
        counters.record(failed);
        assert_eq!(counters.scrape(Some("wrong")).unwrap().id, first.id);

        let next = counters.scrape(Some(&first.id)).unwrap();
        assert_ne!(next.id, first.id);
        assert_eq!(next.rows.len(), 1);
        assert_eq!(next.rows[0].count, 1);
        assert_eq!(next.rows[0].series.error_class, "handler_error");
        assert!(counters.scrape(Some(&next.id)).is_none());
    }
}

//! Gateway observations are independent of durable dispatch/checkpoint decisions.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use twilight_gateway::Shard;
use two_bot_core::metrics;

#[derive(Default)]
pub(crate) struct Observer {
    saw_hello: bool,
}

impl Observer {
    pub(crate) fn observe_header(&mut self, op: u8, t: Option<&str>, shard: &Shard) {
        self.observe_fields(
            op,
            t,
            shard.latency().recent().first().copied(),
            metrics::global(),
        );
    }

    pub(crate) fn observe_close(&mut self) {
        metrics::global().gateway_event("GATEWAY_CLOSE");
    }

    fn observe_fields(
        &mut self,
        op: u8,
        t: Option<&str>,
        latency: Option<Duration>,
        metrics: &metrics::Metrics,
    ) {
        match op {
            0 => metrics.gateway_event(t.unwrap_or("other")),
            10 => {
                if self.saw_hello {
                    metrics.gateway_reconnect();
                }
                self.saw_hello = true;
            }
            11 => {
                metrics.gateway_event("HEARTBEAT_ACK");
                if let Some(latency) = latency {
                    metrics.gateway_latency(latency);
                }
            }
            _ => {}
        }
    }
}

/// Full dispatch handling (pipeline + durable checkpoint), including failures.
pub(crate) struct DispatchTimer(Instant);

impl DispatchTimer {
    pub(crate) fn start() -> Self {
        Self(Instant::now())
    }

    pub(crate) fn committed(&self) {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        metrics::global().job_success("session_checkpoint", seconds);
    }
}

impl Drop for DispatchTimer {
    fn drop(&mut self) {
        metrics::global().handler_duration(self.0.elapsed());
    }
}

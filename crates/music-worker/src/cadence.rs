//! Opus send cadence, runtime lag and CPU throttling for one container.
//! Process-wide on purpose: one container serves one guild and one bot slot.
//! Reported as the `music_cadence` log event and in the qualification receipt.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};

use serde_json::{json, Value};
use tokio::{task::JoinHandle, time::Instant};

pub static CADENCE: Cadence = Cadence::new();
/// Listener only: gaps between the player's media datagrams as they arrive.
pub static ARRIVALS: Hist = Hist::new(GAP_MS);

const FRAME: Duration = Duration::from_millis(20);
/// A send finishing later than this after its tick is late.
const LATE: Duration = Duration::from_millis(5);
const PROBE: Duration = Duration::from_millis(5);
const GAP_MS: &[u64] = &[21, 25, 30, 40, 60, 100, 250];

macro_rules! metrics {
    ($($metric:ident $name:literal,)*) => {
        #[derive(Clone, Copy)]
        pub enum Metric { $($metric),* }
        const NAMES: [&str; [$($name),*].len()] = [$($name),*];
    };
}

metrics! {
    FramesSent "frames_sent", FramesExpected "frames_expected", LateSends "late_sends",
    LateMaxUs "late_max_us", NextMaxUs "next_max_us", SealMaxUs "seal_max_us",
    Underruns "underruns", UnderrunUs "underrun_us", VoiceSessions "voice_sessions",
    VoiceResumes "voice_resumes", UdpDiscoveries "udp_discoveries",
    DaveTransitions "dave_transitions", DaveResets "dave_resets",
    IdleTicks "idle_ticks", ClockResets "clock_resets",
    IngressRtcp "ingress_rtcp", IngressFirst "ingress_first", IngressType "ingress_type",
    IngressLen "ingress_len", DaveRefusedAt "dave_refused_at", DaveHoldMaxUs "dave_hold_max_us",
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Counts samples by upper bound in milliseconds, with a final overflow bucket.
pub struct Hist {
    le_ms: &'static [u64],
    counts: [AtomicU64; 9],
    max_us: AtomicU64,
}

impl Hist {
    const fn new(le_ms: &'static [u64]) -> Self {
        let (counts, max_us) = ([const { AtomicU64::new(0) }; 9], AtomicU64::new(0));
        Self {
            le_ms,
            counts,
            max_us,
        }
    }

    pub fn record(&self, sample: Duration) {
        let us = micros(sample);
        let at = self.le_ms.iter().position(|le| us <= le * 1000);
        self.counts[at.unwrap_or(self.le_ms.len())].fetch_add(1, Relaxed);
        self.max_us.fetch_max(us, Relaxed);
    }

    pub fn json(&self) -> Value {
        let n: Vec<_> = self.counts[..=self.le_ms.len()]
            .iter()
            .map(|n| n.load(Relaxed))
            .collect();
        json!({"le_ms": self.le_ms, "n": n, "max_us": self.max_us.load(Relaxed)})
    }
}

pub struct Cadence {
    /// Gap between consecutive audio sends.
    pub gap: Hist,
    /// How late a 5 ms sleep on the voice runtime wakes.
    pub lag: Hist,
    values: [AtomicU64; NAMES.len()],
    /// Bumped when silence is deliberate (pause, new stream), so it is no dropout.
    breaks: AtomicU64,
}

impl Cadence {
    const fn new() -> Self {
        Self {
            gap: Hist::new(GAP_MS),
            lag: Hist::new(&[1, 2, 5, 10, 25, 50, 100]),
            values: [const { AtomicU64::new(0) }; NAMES.len()],
            breaks: AtomicU64::new(0),
        }
    }

    pub fn mark_break(&self) {
        self.breaks.fetch_add(1, Relaxed);
    }

    pub fn add(&self, metric: Metric, by: u64) {
        self.values[metric as usize].fetch_add(by, Relaxed);
    }

    pub fn set(&self, metric: Metric, value: u64) {
        self.values[metric as usize].store(value, Relaxed);
    }

    pub fn get(&self, metric: Metric) -> u64 {
        self.values[metric as usize].load(Relaxed)
    }

    pub fn max(&self, metric: Metric, sample: Duration) {
        self.values[metric as usize].fetch_max(micros(sample), Relaxed);
    }

    pub fn snapshot(&self) -> Value {
        let counters: BTreeMap<_, _> = NAMES
            .iter()
            .zip(&self.values)
            .map(|(k, n)| (k, n.load(Relaxed)))
            .collect();
        let env = |key| std::env::var(key).ok();
        json!({
            "guild": env("MUSIC_GUILD_ID"), "slot": env("MUSIC_IDENTITY"), "counters": counters,
            "gap": self.gap.json(), "lag": self.lag.json(), "cpu": cpu(),
        })
    }
}

/// Times the arrivals of one stream's datagrams; a new stream starts afresh.
#[derive(Default)]
pub struct Arrival(Option<Instant>);

impl Arrival {
    pub fn restart(&mut self) {
        self.0 = None;
    }

    pub fn datagram(&mut self, gaps: &Hist) {
        let now = Instant::now();
        if let Some(last) = self.0.replace(now) {
            gaps.record(now - last);
        }
    }
}

/// Paces the audio sends of the voice loop.
#[derive(Default)]
pub struct Pace {
    last: Option<Instant>,
    last_due: Option<Instant>,
    breaks: u64,
}

impl Pace {
    /// An audio send due at `due` has just finished.
    pub fn sent(&mut self, cadence: &Cadence, due: Instant) {
        let now = Instant::now();
        let late = now.saturating_duration_since(due);
        cadence.add(Metric::FramesSent, 1);
        cadence.add(Metric::LateSends, u64::from(late > LATE));
        cadence.max(Metric::LateMaxUs, late);
        let breaks = cadence.breaks.load(Relaxed);
        if breaks != self.breaks {
            self.breaks = breaks;
            self.last = None;
            self.last_due = None;
        }
        let gap = self.last.replace(now).map(|last| now - last);
        // Expected frames follow the schedule, so a catch-up burst counts each frame once.
        let frames = self.last_due.replace(due).map_or(1, |last| {
            ((due - last) + FRAME / 2).as_micros() / FRAME.as_micros()
        });
        cadence.add(
            Metric::FramesExpected,
            u64::try_from(frames).unwrap_or(1).max(1),
        );
        gap.inspect(|gap| cadence.gap.record(*gap));
    }
}

/// Tells an underrun from a pause or a track still loading: only a track that
/// has already delivered audio and then runs dry, unpaused, is one.
#[derive(Default)]
pub struct Dry {
    playing: bool,
    since: Option<Instant>,
}

impl Dry {
    pub fn packet(&mut self, cadence: &Cadence) {
        self.playing = true;
        if let Some(since) = self.since.take() {
            cadence.add(Metric::Underruns, 1);
            cadence.add(Metric::UnderrunUs, micros(since.elapsed()));
        }
    }

    pub fn empty(&mut self) {
        if self.playing {
            self.since.get_or_insert_with(Instant::now);
        }
    }

    /// Paused or stopped: the silence is deliberate.
    pub fn idle(&mut self, cadence: &Cadence) {
        self.since = None;
        cadence.mark_break();
    }
}

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
}

/// cgroup v2 throttling, this process's CPU time and the VM's steal time. Each is
/// cumulative and null when the kernel does not expose it.
fn cpu() -> Value {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    // USER_HZ is 100 on Linux: one tick is 10 ms.
    let ticks = |text: &str, skip, take| {
        let ticks: Option<Vec<u64>> = text
            .split_whitespace()
            .skip(skip)
            .take(take)
            .map(|n| n.parse().ok())
            .collect();
        ticks
            .filter(|ticks| ticks.len() == take)
            .map(|ticks| ticks.iter().sum::<u64>() * 10_000)
    };
    let (stat, process, system) = (
        read("/sys/fs/cgroup/cpu.stat"),
        read("/proc/self/stat"),
        read("/proc/stat"),
    );
    json!({
        "periods": field(&stat, "nr_periods"), "throttled": field(&stat, "nr_throttled"),
        "throttled_us": field(&stat, "throttled_usec"),
        "process_us": process.rsplit_once(')').and_then(|(_, rest)| ticks(rest, 11, 2)),
        "steal_us": system.lines().next().and_then(|line| ticks(line, 8, 1)),
    })
}

fn report(phase: &str) {
    tracing::info!(event = "music_cadence", phase, cadence = %CADENCE.snapshot());
}

/// Watches the voice runtime while it plays: wake-up lag, and a report every 30 s.
/// Dropping it reports once more.
pub struct Monitor(JoinHandle<()>);

pub fn monitor() -> Monitor {
    CADENCE.add(Metric::VoiceSessions, 1);
    Monitor(tokio::spawn(async {
        let (mut seen, mut due) = (0, Instant::now() + Duration::from_secs(30));
        loop {
            // Probe only while audio flows: an idle voice session should cost nothing.
            let sent = CADENCE.get(Metric::FramesSent);
            if sent == seen {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            seen = sent;
            for _ in 0..200 {
                let slept = Instant::now();
                tokio::time::sleep(PROBE).await;
                CADENCE.lag.record(slept.elapsed().saturating_sub(PROBE));
            }
            if Instant::now() >= due {
                due = Instant::now() + Duration::from_secs(30);
                report("playing");
            }
        }
    }))
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.0.abort();
        if CADENCE.get(Metric::FramesSent) > 0 {
            report("end");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The voice loop's cadence arm: a 20 ms tick, a pull that may run dry for 100 ms, one send.
    async fn run(cadence: &Cadence, stall_at: Option<usize>) {
        let (mut tick, mut pace, mut dry) =
            (crate::voice::frame_timer(), Pace::default(), Dry::default());
        for at in 0..100 {
            let due = tick.tick().await;
            if stall_at == Some(at) {
                dry.empty();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            dry.packet(cadence);
            pace.sent(cadence, due);
        }
    }

    fn over_40_ms(cadence: &Cadence) -> u64 {
        serde_json::from_value::<Vec<u64>>(cadence.gap.json()["n"].clone()).unwrap()[4..]
            .iter()
            .sum()
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_datagram_is_one_arrival_gap_and_a_new_stream_starts_afresh() {
        let (gaps, mut arrival) = (Hist::new(GAP_MS), Arrival::default());
        for wait in [0, 20, 20, 300, 20] {
            tokio::time::advance(Duration::from_millis(wait)).await;
            arrival.datagram(&gaps);
        }
        arrival.restart();
        tokio::time::advance(Duration::from_secs(5)).await;
        arrival.datagram(&gaps);
        let json = gaps.json();
        assert_eq!(json["n"], json!([3, 0, 0, 0, 0, 0, 0, 1]));
        assert_eq!(json["max_us"], 300_000);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_shows_as_a_gap_and_an_underrun_and_a_clean_cadence_does_not() {
        let clean = Cadence::new();
        run(&clean, None).await;
        assert_eq!(over_40_ms(&clean), 0);
        assert_eq!(
            clean.get(Metric::FramesSent),
            clean.get(Metric::FramesExpected)
        );
        assert_eq!(
            clean.get(Metric::LateSends) + clean.get(Metric::Underruns),
            0
        );

        let stalled = Cadence::new();
        run(&stalled, Some(50)).await;
        assert_eq!(over_40_ms(&stalled), 1);
        assert_eq!(stalled.gap.json()["max_us"], 120_000);
        assert_eq!(
            stalled.get(Metric::FramesExpected),
            stalled.get(Metric::FramesSent)
        );
        assert_eq!(stalled.get(Metric::LateSends), 5);
        assert_eq!(stalled.get(Metric::LateMaxUs), 100_000);
        assert_eq!(stalled.get(Metric::Underruns), 1);
        assert_eq!(stalled.get(Metric::UnderrunUs), 100_000);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deliberate_break_is_no_dropout() {
        let cadence = Cadence::new();
        let (mut tick, mut pace) = (crate::voice::frame_timer(), Pace::default());
        pace.sent(&cadence, tick.tick().await);
        Dry::default().idle(&cadence);
        tokio::time::sleep(Duration::from_secs(5)).await;
        pace.sent(&cadence, tick.tick().await);
        assert_eq!(over_40_ms(&cadence), 0);
        assert_eq!(cadence.get(Metric::FramesExpected), 2);
    }
}

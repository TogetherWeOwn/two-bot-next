//! The synthetic qualification playback: a fixture tone, encoded once and
//! played through the gateway in one voice channel.

use std::{
    io,
    time::{Duration, Instant},
};

use tokio::{
    signal::unix::{signal, SignalKind},
    sync::mpsc::error::TryRecvError,
};

use two_bot_core::Secret;
use two_bot_music_audio::{OpusEncoder, Playback, RangeReader, FRAME_SAMPLES, MAX_PACKET_BYTES};

use crate::{
    cadence::{Dry, CADENCE},
    gateway,
    voice::Frame,
    Failure, Stats,
};

struct Fixture;

const FLAC: &[u8] = include_bytes!("../../music-audio/tests/fixtures/tone-44100.flac");

impl RangeReader for Fixture {
    fn byte_len(&self) -> u64 {
        FLAC.len() as u64
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let source = FLAC.get(offset as usize..).unwrap_or_default();
        let len = source.len().min(buffer.len());
        buffer[..len].copy_from_slice(&source[..len]);
        Ok(len)
    }
}

/// `None` counters: the measurement was lost, so the receipt reports them as null.
pub type Played = (Result<usize, Failure>, Option<Stats>);

/// Play the fixture with the settings in `env`.
///
/// No outer timeout: `gateway::play` bounds every step itself, and dropping it
/// after the join would skip the leave.
pub async fn play_fixture(env: impl Fn(&str) -> Option<String>) -> Played {
    let soak = env("MUSIC_SOAK_SECONDS")
        .and_then(|seconds| seconds.parse().ok())
        .filter(|seconds| *seconds > 0);
    play_fixture_with(
        env,
        async move |token, guild, channel, opus, stats| match soak {
            Some(seconds) => soak_fixture(token, guild, channel, seconds, stats).await,
            None => gateway::play(token, guild, channel, opus, stats).await,
        },
    )
    .await
}

/// Play the fixture on a loop for `seconds` in real time, encoded while it plays
/// like a streamed track, so decode and encode load the container as they do live.
/// The clock starts when the voice loop first asks for audio, so the join is not in it.
async fn soak_fixture(
    token: &Secret<String>,
    guild: u64,
    channel: u64,
    seconds: u64,
    stats: &mut Stats,
) -> Result<usize, Failure> {
    let mut frames = None;
    let mut dry = Dry::default();
    let next = move |_| match frames
        .get_or_insert_with(|| {
            let (send, frames) = tokio::sync::mpsc::channel(16);
            let end = Instant::now() + Duration::from_secs(seconds);
            tokio::task::spawn_blocking(move || {
                encode_with_quality(
                    Fixture,
                    Duration::ZERO,
                    |_| {},
                    true,
                    |packet| Ok(send.blocking_send(packet).is_ok() && Instant::now() < end),
                )
            });
            frames
        })
        .try_recv()
    {
        Ok(packet) => {
            dry.packet(&CADENCE);
            Frame::Audio(packet)
        }
        Err(TryRecvError::Empty) => {
            dry.empty();
            Frame::Idle
        }
        Err(TryRecvError::Disconnected) => Frame::End,
    };
    gateway::run(
        gateway::config(token).build(),
        guild,
        channel,
        next,
        stats,
        false,
    )
    .await
}

/// `play` stands in for `gateway::play`; only tests pass anything else.
pub(crate) async fn play_fixture_with(
    env: impl Fn(&str) -> Option<String>,
    play: impl AsyncFnOnce(&Secret<String>, u64, u64, &[Vec<u8>], &mut Stats) -> Result<usize, Failure>
        + Send
        + 'static,
) -> Played {
    let snowflake = |key| {
        env(key)
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(Failure::Config)
    };
    let prepared = (|| {
        let guild = snowflake("MUSIC_GUILD_ID")?;
        let channel = snowflake("MUSIC_CHANNEL_ID")?;
        let token = Secret::new(env("MUSIC_DISCORD_TOKEN").ok_or(Failure::Config)?);
        Ok((guild, channel, token, synthetic_opus()?))
    })();
    let (guild, channel, token, opus) = match prepared {
        Ok(prepared) => prepared,
        // Nothing connected yet, so zero is a measurement.
        Err(failure) => return (Err(failure), Some(Stats::default())),
    };
    // libdave requires the MLS signaling calls to stay on one native thread.
    tokio::task::spawn_blocking(move || {
        let mut stats = Stats::default();
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(Failure::from)
            .and_then(|runtime| runtime.block_on(play(&token, guild, channel, &opus, &mut stats)));
        (
            result,
            (result.is_ok() && !stats.unobserved).then_some(stats),
        )
    })
    .await
    .unwrap_or((Err(Failure::Gateway), None))
}

/// The longest qualification listen: two hours, above the staging job's 115-minute listen window.
const MAX_LISTEN_SECONDS: u64 = 2 * 60 * 60;

/// The qualification listener: joins `MUSIC_CHANNEL_ID` as a silent DAVE
/// member so each player join has a group to key with. It leaves after
/// `MUSIC_LISTEN_SECONDS` or on SIGTERM, whichever comes first. Only media
/// from the `MUSIC_LISTEN_FOR` user's announced SSRC counts.
pub async fn listen(env: impl Fn(&str) -> Option<String>) -> Played {
    listen_with(env, async |token, guild, channel, stop, player, stats| {
        gateway::listen(token, guild, channel, stop, player, stats).await
    })
    .await
}

/// `listen` stands in for `gateway::listen`; only tests pass anything else.
pub(crate) async fn listen_with(
    env: impl Fn(&str) -> Option<String>,
    listen: impl AsyncFnOnce(
            &Secret<String>,
            u64,
            u64,
            tokio::sync::watch::Receiver<bool>,
            u64,
            &mut Stats,
        ) -> Result<usize, Failure>
        + Send
        + 'static,
) -> Played {
    let number = |key| {
        env(key)
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(Failure::Config)
    };
    let prepared = (|| {
        // A zero or runaway duration is not a qualification run.
        let seconds = number("MUSIC_LISTEN_SECONDS")?;
        if !(1..=MAX_LISTEN_SECONDS).contains(&seconds) {
            return Err(Failure::Config);
        }
        let token = Secret::new(env("MUSIC_DISCORD_TOKEN").ok_or(Failure::Config)?);
        // No user has ID 0, so it would count nothing and still pass for a listener.
        let player = number("MUSIC_LISTEN_FOR")?;
        if player == 0 {
            return Err(Failure::Config);
        }
        let target = (
            number("MUSIC_GUILD_ID")?,
            number("MUSIC_CHANNEL_ID")?,
            player,
        );
        Ok((target, token, seconds))
    })();
    let ((guild, channel, player), token, seconds) = match prepared {
        Ok(prepared) => prepared,
        Err(failure) => return (Err(failure), Some(Stats::default())),
    };
    // libdave requires the MLS signaling calls to stay on one native thread.
    tokio::task::spawn_blocking(move || {
        let mut stats = Stats::default();
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(Failure::from)
            .and_then(|runtime| {
                runtime.block_on(async {
                    let (stopper, stop) = tokio::sync::watch::channel(false);
                    let mut term = signal(SignalKind::terminate())?;
                    let _stopper = tokio::spawn(async move {
                        tokio::select! {
                            _ = term.recv() => {}
                            () = tokio::time::sleep(Duration::from_secs(seconds)) => {}
                        }
                        let _ = stopper.send(true);
                        // Keep the sender alive: a dropped one would also read as stop.
                        std::future::pending::<()>().await;
                    });
                    listen(&token, guild, channel, stop, player, &mut stats).await
                })
            });
        // An unconfirmed leave or cut-short count is no measurement: say so instead of reporting ok.
        let result = match result {
            Ok(_) if stats.unobserved => Err(Failure::Unobserved),
            other => other,
        };
        (result, result.is_ok().then_some(stats))
    })
    .await
    .unwrap_or((Err(Failure::Gateway), None))
}

pub fn synthetic_opus() -> Result<Vec<Vec<u8>>, Failure> {
    let mut opus = Vec::new();
    encode(Fixture, Duration::ZERO, |packet| {
        opus.push(packet);
        Ok(true)
    })?;
    Ok(opus)
}

#[test]
fn resumed_encode_skips_the_elapsed_frames() {
    let total = synthetic_opus().unwrap().len();
    let mut resumed = 0;
    encode(Fixture, Duration::from_millis(40), |_| {
        resumed += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(resumed, total - 2);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AudioQuality {
    pub bits: Option<u32>,
    pub sample_rate: u32,
    pub opus_bitrate: u32,
}

pub fn encode(
    reader: impl RangeReader + 'static,
    start: Duration,
    emit: impl FnMut(Vec<u8>) -> Result<bool, Failure>,
) -> Result<(), Failure> {
    encode_with_quality(reader, start, |_| {}, false, emit)
}

pub(crate) fn encode_with_quality(
    reader: impl RangeReader + 'static,
    start: Duration,
    opened: impl FnOnce(AudioQuality),
    // Seek back to the start at the end, so a soak never reopens the decoder.
    repeat: bool,
    mut emit: impl FnMut(Vec<u8>) -> Result<bool, Failure>,
) -> Result<(), Failure> {
    let opus_bitrate = 96_000;
    let mut playback = Playback::open(reader).map_err(|_| Failure::Audio)?;
    if !start.is_zero() {
        let frame = start.as_nanos() * u128::from(playback.source_rate()) / 1_000_000_000;
        let frame = u64::try_from(frame).map_err(|_| Failure::Audio)?;
        // Catalogue duration can exceed the length declared by the FLAC stream.
        if playback.source_frames().is_some_and(|end| frame >= end) {
            return Ok(());
        }
        playback.seek(frame).map_err(|_| Failure::Audio)?;
    }
    let mut encoder = OpusEncoder::new(opus_bitrate).map_err(|_| Failure::Audio)?;
    opened(AudioQuality {
        bits: playback.source_bits_per_sample(),
        sample_rate: playback.source_rate(),
        opus_bitrate,
    });
    let mut chunk = Vec::new();
    let mut frame = [0.0; FRAME_SAMPLES];
    let mut packet = [0; MAX_PACKET_BYTES];
    let mut used = 0;
    let mut send = |frame: &mut [f32; FRAME_SAMPLES]| {
        let len = encoder
            .encode(frame, &mut packet)
            .map_err(|_| Failure::Audio)?;
        emit(packet[..len].to_vec())
    };
    while playback.read(&mut chunk).map_err(|_| Failure::Audio)?
        || repeat
            && playback
                .seek(0)
                .and_then(|()| playback.read(&mut chunk))
                .map_err(|_| Failure::Audio)?
    {
        let mut samples = chunk.as_slice();
        while !samples.is_empty() {
            let count = samples.len().min(FRAME_SAMPLES - used);
            frame[used..used + count].copy_from_slice(&samples[..count]);
            used += count;
            samples = &samples[count..];
            if used == FRAME_SAMPLES {
                if !send(&mut frame)? {
                    return Ok(());
                }
                used = 0;
            }
        }
    }
    if used != 0 {
        frame[used..].fill(0.0);
        send(&mut frame)?;
    }
    Ok(())
}

#[test]
fn seek_encodes_only_the_remaining_frames() {
    let mut packets = 0;
    encode(Fixture, Duration::from_secs(1), |_| {
        packets += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(packets, 5);
}

#[test]
fn repeat_loops_the_fixture_until_emit_declines() {
    let once = synthetic_opus().unwrap().len();
    let mut packets = 0;
    encode_with_quality(
        Fixture,
        Duration::ZERO,
        |_| {},
        true,
        |_| {
            packets += 1;
            Ok(packets < once * 3)
        },
    )
    .unwrap();
    assert_eq!(packets, once * 3);
}

#[test]
fn seek_past_the_flac_end_finishes_without_packets() {
    let mut packets = 0;
    encode(Fixture, Duration::from_secs(2), |_| {
        packets += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(packets, 0);
}

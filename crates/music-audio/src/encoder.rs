use opusic_c::{Application, Bandwidth, Bitrate, Channels, Encoder, InbandFec, SampleRate, Signal};
use opusic_sys as _; // Pin the bundled native implementation.

pub use opusic_c::ErrorCode as EncodeError;

/// Interleaved float samples in 20 ms of 48 kHz stereo.
pub const FRAME_SAMPLES: usize = 960 * 2;
/// Byte ceiling for one 20 ms packet.
pub const MAX_PACKET_BYTES: usize = 1275;

/// The outgoing music encoder. Accepts one fixed stereo frame per call.
pub struct OpusEncoder(Encoder);

impl OpusEncoder {
    /// Configure libopus for music at the voice channel's bitrate.
    pub fn new(channel_bitrate: u32) -> Result<Self, EncodeError> {
        let mut encoder = Encoder::new(Channels::Stereo, SampleRate::Hz48000, Application::Audio)?;
        encoder.set_signal(Signal::Music)?;
        encoder.set_complexity(10)?;
        encoder.set_force_channels(Some(Channels::Stereo))?;
        encoder.set_max_bandwidth(Bandwidth::Full)?;
        encoder.set_bandwidth(Bandwidth::Full)?;
        encoder.set_vbr(true)?;
        encoder.set_vbr_constraint(true)?;
        encoder.set_dtx(false)?;
        encoder.set_inband_fec(InbandFec::Off)?;
        encoder.set_lsb_depth(24)?;
        let mut result = Self(encoder);
        result.set_bitrate(channel_bitrate)?;
        Ok(result)
    }

    /// Apply a new channel bitrate before encoding the next frame.
    pub fn set_bitrate(&mut self, channel_bitrate: u32) -> Result<(), EncodeError> {
        if !(8_000..=384_000).contains(&channel_bitrate) {
            return Err(EncodeError::BadArg);
        }
        self.0.set_bitrate(Bitrate::Value(channel_bitrate))
    }

    /// Bound PCM in place to full scale and write one packet to `output`.
    pub fn encode(
        &mut self,
        pcm: &mut [f32; FRAME_SAMPLES],
        output: &mut [u8; MAX_PACKET_BYTES],
    ) -> Result<usize, EncodeError> {
        if pcm.iter().any(|sample| !sample.is_finite()) {
            return Err(EncodeError::BadArg);
        }
        for sample in pcm.iter_mut() {
            *sample = sample.clamp(-1.0, 1.0);
        }
        self.0.encode_float_to_slice(pcm, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_one_fullband_stereo_packet() {
        let mut encoder = OpusEncoder::new(384_000).unwrap();
        assert_eq!(opusic_c::version(), "libopus 1.6.1");
        assert_eq!(encoder.0.get_bitrate().unwrap(), Bitrate::Value(384_000));
        assert!(encoder.set_bitrate(384_001).is_err());
        let mut pcm = [1.25; FRAME_SAMPLES];
        let mut packet = [0; MAX_PACKET_BYTES];
        let len = encoder.encode(&mut pcm, &mut packet).unwrap();
        assert!((1..=MAX_PACKET_BYTES).contains(&len));
        assert_eq!(pcm, [1.0; FRAME_SAMPLES]);
        assert!(matches!(packet[0], 0x7c | 0xfc)); // One 20 ms fullband stereo frame.
        pcm[0] = f32::NAN;
        assert!(encoder.encode(&mut pcm, &mut packet).is_err());
    }
}

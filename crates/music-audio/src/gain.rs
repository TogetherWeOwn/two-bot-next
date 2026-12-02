use std::io;

const DUCK_GAIN: f32 = 0.316_227_76; // -10 dB

/// Track-local gain and envelope. Controls accept scalar inputs only.
pub struct Gain {
    volume: f32,
    replay: f32,
    duck: f64,
    ducked: bool,
    hold: u32,
    hold_frames: u32,
    attack_step: f64,
    release_step: f64,
}

impl Gain {
    pub(crate) fn new(rate: u32) -> Self {
        Self {
            volume: 1.0,
            replay: 1.0,
            duck: 0.0,
            ducked: false,
            hold: 0,
            hold_frames: (rate * 3).div_ceil(2),
            attack_step: 1.0 / f64::from(rate.div_ceil(20)),
            release_step: 1.0 / f64::from((rate * 3).div_ceil(5)),
        }
    }

    /// Set linear volume on a zero-to-one scale.
    pub fn set_volume(&mut self, volume: f32) -> io::Result<()> {
        if !(0.0..=1.0).contains(&volume) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.volume = volume;
        Ok(())
    }

    /// Set the track's ReplayGain adjustment between -60 and +20 dB.
    pub fn set_replay_gain_db(&mut self, db: f32) -> io::Result<()> {
        if !(-60.0..=20.0).contains(&db) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.replay = 10.0_f32.powf(db / 20.0);
        Ok(())
    }

    /// Apply a ducking control signal. Releasing it starts the hold once.
    pub fn set_ducked(&mut self, ducked: bool) {
        if self.ducked && !ducked {
            self.hold = self.hold_frames;
        }
        self.ducked = ducked;
    }

    pub(crate) fn apply(&mut self, stereo: &mut [f32]) {
        let base = self.volume * self.replay;
        if base == 1.0 && !self.ducked && self.hold == 0 && self.duck == 0.0 {
            return;
        }
        let (frames, _) = stereo.as_chunks_mut::<2>();
        for frame in frames {
            if self.ducked || self.hold > 0 {
                self.hold = self.hold.saturating_sub(1);
                self.duck = (self.duck + self.attack_step).min(1.0);
            } else {
                self.duck = (self.duck - self.release_step).max(0.0);
            }
            let scale = base * (1.0 + (DUCK_GAIN - 1.0) * self.duck as f32);
            frame[0] *= scale;
            frame[1] *= scale;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Gain, DUCK_GAIN};

    #[test]
    fn duck_attack_hold_and_release_in_source_frames() {
        let mut gain = Gain::new(44_100);
        let segment = |frames: usize, expected: f32, gain: &mut Gain| {
            let mut pcm = vec![1.0; frames * 2];
            gain.apply(&mut pcm);
            assert!((pcm[pcm.len() - 1] - expected).abs() < 1e-5);
        };
        gain.set_ducked(true);
        segment(2205, DUCK_GAIN, &mut gain);
        gain.set_ducked(false);
        segment(33_075, DUCK_GAIN, &mut gain);
        gain.set_ducked(false);
        segment(33_075, DUCK_GAIN, &mut gain);
        segment(13_230, (DUCK_GAIN + 1.0) / 2.0, &mut gain);
        gain.set_ducked(true);
        segment(2205, DUCK_GAIN, &mut gain);
        gain.set_ducked(false);
        segment(66_150 + 26_460, 1.0, &mut gain);
    }
}

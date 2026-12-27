//! Measuring how loud a sound is, so that all of them can be played equally loud.

use ebur128::{Channel, EbuR128, Mode};

/// The loudness every sound is brought to, in LUFS.
const TARGET: f64 = -14.0;

/// The gain that brings a sound to the target. A sound too short to have a loudness, under
/// 0.4 seconds, goes by its RMS level. A silent one stays as it is.
pub fn auto_gain_db(loudness_lufs: f64, rms_db: f32) -> f32 {
    let level = if loudness_lufs.is_finite() {
        loudness_lufs
    } else if rms_db.is_finite() {
        f64::from(rms_db)
    } else {
        return 0.0;
    };
    (TARGET - level).clamp(-24.0, 18.0) as f32
}

/// Takes in a 48 kHz sound block by block.
pub(super) struct Meter {
    loudness: EbuR128,
    sum_of_squares: f64,
    samples: u64,
}

impl Meter {
    pub(super) fn new(channels: u16) -> Result<Self, ebur128::Error> {
        let mut loudness = EbuR128::new(channels.into(), 48_000, Mode::I)?;
        if channels == 1 {
            // A mono sound is played on both sides.
            loudness.set_channel(0, Channel::DualMono)?;
        }
        Ok(Self {
            loudness,
            sum_of_squares: 0.0,
            samples: 0,
        })
    }

    pub(super) fn add(&mut self, block: &[f32]) -> Result<(), ebur128::Error> {
        for &sample in block {
            self.sum_of_squares += f64::from(sample) * f64::from(sample);
        }
        self.samples += block.len() as u64;
        self.loudness.add_frames_f32(block)
    }

    pub(super) fn auto_gain_db(&self) -> f32 {
        let loudness = self.loudness.loudness_global().unwrap_or(f64::NEG_INFINITY);
        let mean = self.sum_of_squares / self.samples.max(1) as f64;
        auto_gain_db(loudness, (10.0 * mean.log10()) as f32)
    }
}

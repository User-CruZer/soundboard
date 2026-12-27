//! Keeping the sound under a ceiling, so that a loud clip can't hurt anyone's ears.

use super::{Frame, RATE};

/// How many frames the limiter looks at, and how many it smooths its gain over.
const WINDOW: usize = 96;
/// How much later a frame comes out than it went in.
const DELAY: usize = WINDOW - 1;
/// How fast the gain comes back after a loud sound, in seconds.
const RELEASE: f64 = 0.080;
/// A gain of 1 as a whole number. Whole numbers add up without ever drifting.
const ONE: u32 = 1 << 24;

/// A look-ahead limiter for both channels together. It never allocates.
///
/// Why nothing passes the ceiling: the frame coming out went in `DELAY` frames ago. The
/// output gain is the mean of the last `WINDOW` held gains. Each of those was at most the
/// lowest gain needed by any of the `WINDOW` frames before it, and the frame coming out
/// is one of them every time. So the mean is at most what that frame needs.
pub struct Limiter {
    ceiling: f32,
    /// What is left of the gain reduction after one more frame.
    release: f64,
    delayed: [Frame; DELAY],
    /// The gain each of the last frames needs.
    needed: [f64; WINDOW],
    /// How far the held gain is below 1.
    reduction: f64,
    /// The last held gains, in parts of `ONE`, and their sum.
    held: [u32; WINDOW],
    sum: u64,
    delayed_at: usize,
    window_at: usize,
}

impl Limiter {
    pub fn new(ceiling: f32) -> Limiter {
        Limiter {
            ceiling: ceiling.max(0.0),
            release: (-1.0 / (RELEASE * f64::from(RATE))).exp(),
            delayed: [[0.0; 2]; DELAY],
            needed: [1.0; WINDOW],
            reduction: 0.0,
            held: [ONE; WINDOW],
            sum: WINDOW as u64 * u64::from(ONE),
            delayed_at: 0,
            window_at: 0,
        }
    }

    pub fn process(&mut self, frames: &mut [Frame]) {
        for frame in frames {
            // One broken value must not spread and silence everything for good.
            let input = frame.map(|x| if x.is_finite() { x } else { 0.0 });
            let gain = self.gain_after(input);
            let leaving = std::mem::replace(&mut self.delayed[self.delayed_at], input);
            self.delayed_at = (self.delayed_at + 1) % DELAY;
            let ceiling = self.ceiling;
            // The clamp only catches rounding in the last digit.
            *frame = leaving.map(|x| (x * gain).clamp(-ceiling, ceiling));
        }
    }

    /// Takes in the newest frame and says the gain for the one that now leaves.
    fn gain_after(&mut self, [left, right]: Frame) -> f32 {
        let peak = left.abs().max(right.abs());
        self.needed[self.window_at] = if peak > self.ceiling {
            f64::from(self.ceiling) / f64::from(peak)
        } else {
            1.0
        };
        let lowest = self.needed.iter().copied().fold(1.0, f64::min);

        // Down at once, back up slowly. What is left at the end is dropped, so that
        // quiet sound passes exactly as it is again.
        let mut released = self.reduction * self.release;
        if released < 1e-5 {
            released = 0.0;
        }
        self.reduction = released.max(1.0 - lowest);

        // Rounded down, never up.
        let held = ((1.0 - self.reduction) * f64::from(ONE)) as u32;
        self.sum = self.sum + u64::from(held) - u64::from(self.held[self.window_at]);
        self.held[self.window_at] = held;
        self.window_at = (self.window_at + 1) % WINDOW;
        (self.sum as f64 / (WINDOW as f64 * f64::from(ONE))) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CEILING: f32 = 0.5;

    /// Random values from -1 to 1, the same ones every time.
    fn noise(count: usize) -> Vec<f32> {
        let mut state = 0x2545_f491_u32;
        let values = std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f32 / u32::MAX as f32) * 2.0 - 1.0
        });
        values.take(count).collect()
    }

    /// Single samples and short bursts of growing and shrinking height, in silence.
    fn impulses() -> Vec<f32> {
        let mut signal = vec![0.0; 20_000];
        for (i, spacing) in [1, 2, 47, 94, 95, 96, 97, 98, 191, 500].iter().enumerate() {
            let start = 200 + i * 1_500;
            for k in 0..5 {
                let height = if i % 2 == 0 { k + 1 } else { 5 - k };
                let sign = if k % 2 == 0 { 0.2 } else { -0.2 };
                signal[start + k * spacing] = height as f32 * sign;
            }
        }
        signal
    }

    /// The left side carries the signal. The right side is so quiet that it never counts, so
    /// what comes out of it shows the gain the limiter chose.
    fn assert_holds_the_ceiling(signal: &[f32], level: f32) {
        const PROBE: f32 = 0.001;
        let input: Vec<Frame> = signal.iter().map(|x| [x * level, PROBE]).collect();
        let mut output = input.clone();
        Limiter::new(CEILING).process(&mut output);
        // Silence comes out until the delay is filled, so there is no gain to see before.
        let mut previous = output[DELAY][1] / PROBE;
        for n in DELAY..input.len() {
            assert!(output[n][0].abs() <= CEILING, "frame {n} at level {level}");
            let gain = output[n][1] / PROBE;
            // The gain alone must be enough, without the last safety clamp.
            let limited = gain * input[n - DELAY][0].abs();
            assert!(
                limited <= CEILING * 1.000_01,
                "frame {n}: {limited} at {level}"
            );
            assert!((gain - previous).abs() <= 1.0 / 96.0 + 1e-5, "jump at {n}");
            previous = gain;
        }
    }

    #[test]
    fn quiet_sound_passes_the_limiter_unchanged() {
        let mut frames = vec![[0.25, -0.25]; 1_000];
        Limiter::new(0.5).process(&mut frames);
        assert!(frames[96..].iter().all(|f| *f == [0.25, -0.25])); // only 2 ms later
    }

    #[test]
    fn the_delay_is_at_most_96_frames() {
        const { assert!(DELAY <= 96) };
    }

    #[test]
    fn noise_and_impulses_stay_under_the_ceiling() {
        let noise = noise(20_000);
        let impulses = impulses();
        for level in [0.4, 0.6, 1.0, 4.0, 100.0] {
            assert_holds_the_ceiling(&noise, level);
            assert_holds_the_ceiling(&impulses, level);
        }
    }

    #[test]
    fn a_lone_peak_is_brought_to_the_ceiling_and_not_below() {
        let mut frames = vec![[0.0, 0.0]; 500];
        frames[100] = [-2.0, 1.0];
        Limiter::new(CEILING).process(&mut frames);
        let [left, right] = frames[100 + DELAY];
        assert!((left + 0.5).abs() < 1e-6 && (right - 0.25).abs() < 1e-6);
    }

    #[test]
    fn quiet_sound_is_bit_for_bit_again_after_a_loud_one() {
        let quiet: Vec<Frame> = noise(96_000).iter().map(|x| [x * 0.3, -x * 0.1]).collect();
        let mut input = vec![[8.0, -8.0]; 1_000];
        input.extend(&quiet);
        let mut output = input.clone();
        Limiter::new(CEILING).process(&mut output);
        for n in 60_000..output.len() {
            assert_eq!(
                output[n].map(f32::to_bits),
                input[n - DELAY].map(f32::to_bits),
                "frame {n}"
            );
        }
    }

    #[test]
    fn a_broken_sample_counts_as_silence_and_does_no_harm() {
        let mut frames = vec![[0.25, -0.25]; 1_000];
        frames[300] = [f32::NAN, 0.25];
        frames[500] = [f32::INFINITY, f32::NEG_INFINITY];
        Limiter::new(CEILING).process(&mut frames);
        assert_eq!(frames[300 + DELAY], [0.0, 0.25]);
        assert_eq!(frames[500 + DELAY], [0.0, 0.0]);
        assert_eq!(frames[999], [0.25, -0.25]);
    }
}

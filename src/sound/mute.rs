//! The two notes that tell the user's ear whether the mic went off or on again. They are made
//! here, like the sounds that come with the soundboard.

use super::starter::{add, dying, make};
use std::f64::consts::{FRAC_PI_2, TAU};

/// How long one note is, and when the second one starts, in seconds.
const LENGTH: f64 = 0.36;
const SECOND: f64 = 0.095;
/// The two pitches, in Hz.
const HIGH: f64 = 783.99;
const LOW: f64 = 523.25;
/// How loud both notes are, against one that is as loud as can be. It's a bit softer than the pads.
const LEVEL: f64 = 0.165;

/// The notes for a mic that is `muted` now, mono at 48 kHz: they go down for that, and up when
/// it's on again.
pub fn mute_sound(muted: bool) -> Vec<f32> {
    let (first, second) = if muted { (HIGH, LOW) } else { (LOW, HIGH) };
    let mut sound = note(first);
    add(&mut sound, &note(second), SECOND, 1.0);
    sound.iter().map(|x| (LEVEL * x) as f32).collect()
}

/// Something like a soft mallet: the pitch and two tones above it, which die sooner.
fn note(hz: f64) -> Vec<f64> {
    make(LENGTH, |t| {
        let tone = |times: f64, level: f64, seconds: f64| {
            level * (TAU * times * hz * t).sin() * dying(t, seconds)
        };
        let sum = tone(1.0, 1.0, 0.085) + tone(2.0, 0.30, 0.045) + tone(3.93, 0.14, 0.016);
        // It rises within a few ms, and it's gone when the note ends, so nothing clicks.
        sum * (1.0 - dying(t, 0.002)) * (FRAC_PI_2 * t / LENGTH).cos().powi(2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::RATE;

    /// How much of this pitch is in the samples.
    fn strength(samples: &[f32], hz: f64) -> f64 {
        let (mut across, mut up) = (0.0, 0.0);
        for (at, &sample) in samples.iter().enumerate() {
            let (sin, cos) = (TAU * hz * at as f64 / f64::from(RATE)).sin_cos();
            across += f64::from(sample) * cos;
            up += f64::from(sample) * sin;
        }
        across.hypot(up)
    }

    #[test]
    fn two_notes_go_down_for_muted_and_up_for_back_on() {
        // The second note starts here, so before it there is only the first.
        let second = 4_560;
        for (muted, first, then, peak) in [(true, HIGH, LOW, 0.2113), (false, LOW, HIGH, 0.2152)] {
            let sound = mute_sound(muted);
            assert_eq!(sound.len(), 21_840); // 0.455 s
            assert!(sound[0] == 0.0 && sound[sound.len() - 1].abs() < 1e-6);
            let loudest = sound.iter().fold(0.0, |most: f32, x| most.max(x.abs()));
            assert!((loudest - peak).abs() < 0.0001, "{muted}: {loudest}");
            let start = &sound[..second];
            assert!(
                strength(start, first) > 3.0 * strength(start, then),
                "{muted}"
            );
            // By the end of the first note only the second one is left.
            let end = &sound[17_280..];
            assert!(strength(end, then) > 3.0 * strength(end, first), "{muted}");
        }
    }
}

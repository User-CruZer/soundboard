//! The six sounds that come with the soundboard. They are made here, out of tones and noise, so
//! nobody else has a right to them when they play on a stream.
//!
//! First comes what several of them need: tones, noise, a filter, levels that rise and fall, and
//! putting one sound into another. Then there is one recipe for each.

use crate::audio;
use crate::library::PadColor;
use std::f64::consts::{FRAC_1_SQRT_2, PI, TAU};

const RATE: f64 = audio::RATE as f64;
/// No tone has anything above this, in Hz. What doesn't fit into 48,000 samples a second would
/// come out as a wrong tone.
const TOP: f64 = 16_000.0;

/// A sound that comes with the soundboard, and how its pad looks.
pub struct StarterSound {
    pub name: &'static str,
    pub color: PadColor,
    /// As a pad keeps it.
    pub hotkey: &'static str,
    /// Mono, at 48 kHz.
    pub samples: Vec<f32>,
}

/// Makes all six, in the order in which they go on a board.
pub fn starter_sounds() -> [StarterSound; 6] {
    use PadColor::{Amber, Lime, Rose, Sand, Sky, Tomato};
    [
        finished("Air horn", Tomato, "control+alt+Digit1", air_horn()),
        finished("Rimshot", Amber, "control+alt+Digit2", rimshot()),
        finished("Drum roll", Sand, "control+alt+Digit3", drum_roll()),
        finished("Wrong buzzer", Rose, "control+alt+Digit4", wrong_buzzer()),
        finished("Level up", Sky, "control+alt+Digit5", level_up()),
        finished("Boing", Lime, "control+alt+Digit6", boing()),
    ]
}

/// The sound almost as loud as can be.
fn finished(
    name: &'static str,
    color: PadColor,
    hotkey: &'static str,
    sound: Sound,
) -> StarterSound {
    let loudest = sound.iter().fold(0.0, |most: f64, x| most.max(x.abs()));
    let samples = sound.iter().map(|x| (0.9 / loudest * x) as f32);
    StarterSound {
        name,
        color,
        hotkey,
        samples: samples.collect(),
    }
}

// ---- the workshop ----

/// A sound that is being worked on.
type Sound = Vec<f64>;

/// So many seconds of sound. `sample` hears how much of it has gone by.
pub(super) fn make(seconds: f64, sample: impl FnMut(f64) -> f64) -> Sound {
    let samples = 0..(seconds * RATE).round() as u32;
    samples.map(|at| f64::from(at) / RATE).map(sample).collect()
}

/// Puts `part` into the sound, from this time on.
pub(super) fn add(sound: &mut Sound, part: &[f64], from: f64, level: f64) {
    let from = (from * RATE).round() as usize;
    sound.resize(sound.len().max(from + part.len()), 0.0);
    for (sample, more) in sound[from..].iter_mut().zip(part) {
        *sample += level * more;
    }
}

/// Two echoes, the second much quieter than the first.
fn echo(sound: &mut Sound, after: f64, level: f64) {
    let dry = sound.clone();
    add(sound, &dry, after, level);
    add(sound, &dry, 2.0 * after, 0.3 * level);
}

/// Falls from 1 and never quite ends: every so many seconds a bit more than a third of it is left.
pub(super) fn dying(t: f64, seconds: f64) -> f64 {
    (-t / seconds).exp()
}

/// Up to 1 within `rise`, and down again within `fall`, so that it's over at `length`. Without it a
/// sound would begin and end with a click.
fn held(t: f64, length: f64, rise: f64, fall: f64) -> f64 {
    (t / rise).min((length - t) / fall).clamp(0.0, 1.0)
}

/// The pitch that is so many semitones above this one.
fn shifted(hz: f64, semitones: f64) -> f64 {
    hz * (semitones / 12.0).exp2()
}

/// A tone whose pitch can change with every sample.
#[derive(Default)]
struct Tone {
    /// How far through its wave it is, from 0 to 1.
    at: f64,
}

impl Tone {
    /// Only the pitch itself.
    fn sine(&mut self, hz: f64) -> f64 {
        self.next(hz).sin()
    }

    /// The pitch and all its overtones up to `TOP`. `strength` knows how strong each is: 1 is the
    /// pitch itself, 2 is at twice its Hz and so on.
    fn wave(&mut self, hz: f64, strength: impl Fn(f64) -> f64) -> f64 {
        let (sine, cosine) = self.next(hz).sin_cos();
        let (mut before, mut this) = (0.0, sine);
        let mut sum = 0.0;
        let mut number = 1.0;
        while number * hz < TOP {
            // They fade out, because the last ones come and go when the pitch changes.
            let high = number * hz / TOP;
            sum += this * strength(number) * (1.0 - high * high);
            // Each sine follows from the two before it.
            (before, this) = (this, 2.0 * cosine * this - before);
            number += 1.0;
        }
        sum
    }

    fn next(&mut self, hz: f64) -> f64 {
        let angle = TAU * self.at;
        self.at = (self.at + hz / RATE).fract();
        angle
    }
}

/// Noise that is the same every time.
struct Noise(u32);

impl Noise {
    fn new() -> Noise {
        Noise(0x2545_f491) // any number but 0
    }

    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        2.0 * f64::from(self.0) / f64::from(u32::MAX) - 1.0
    }
}

/// Lets through what is below, above or around a pitch, which can change with every sample.
#[derive(Default)]
struct Filter {
    first: f64,
    second: f64,
}

impl Filter {
    fn below(&mut self, x: f64, hz: f64) -> f64 {
        let [below, _, _] = self.split(x, hz, FRAC_1_SQRT_2);
        below
    }

    fn above(&mut self, x: f64, hz: f64) -> f64 {
        let [_, _, above] = self.split(x, hz, FRAC_1_SQRT_2);
        above
    }

    /// The pitch itself stays as it is. The higher `sharp` is, the less there is beside it.
    fn around(&mut self, x: f64, hz: f64, sharp: f64) -> f64 {
        let [_, around, _] = self.split(x, hz, sharp);
        around / sharp
    }

    /// What is below, around and above.
    fn split(&mut self, x: f64, hz: f64, sharp: f64) -> [f64; 3] {
        let step = (PI * hz / RATE).tan();
        let damped = step + 1.0 / sharp;
        let above = (x - damped * self.first - self.second) / (1.0 + step * damped);
        let around = step * above + self.first;
        let below = step * around + self.second;
        self.first = step * above + around;
        self.second = step * around + below;
        [below, around, above]
    }
}

// ---- the recipes ----

/// The one that DJs use: three short blasts and a long one.
fn air_horn() -> Sound {
    let mut sound = Sound::new();
    for (from, length) in [(0.0, 0.11), (0.15, 0.11), (0.30, 0.11), (0.45, 0.92)] {
        add(&mut sound, &blast(length), from, 1.0);
    }
    let [mut thin, mut middle, mut edge, mut soft]: [Filter; 4] = Default::default();
    for x in &mut sound {
        let loud = thin.above((1.6 * *x).tanh(), 350.0);
        let bright = 1.4 * middle.around(loud, 1_100.0, 0.9) + edge.around(loud, 2_700.0, 1.2);
        *x = soft.below(loud + bright, 7_000.0);
    }
    echo(&mut sound, 0.27, 0.16);
    sound
}

/// Two horns at once and a little air. Each horn is three tones that aren't quite the same.
fn blast(length: f64) -> Sound {
    const DIES: f64 = 0.06;
    const HORNS: [f64; 2] = [440.0, 554.0];
    // In semitones, like the glide.
    const APART: [f64; 3] = [-0.09, 0.0, 0.08];
    let mut horns: [[Tone; 3]; 2] = Default::default();
    let mut air = Noise::new();
    make(length, |t| {
        let glide = 1.5 * (held(t, length, 0.025, DIES) - 1.0);
        let mut sum = 0.3 * air.next();
        for (horn, hz) in horns.iter_mut().zip(HORNS) {
            for (tone, apart) in horn.iter_mut().zip(APART) {
                sum += 0.3 * tone.wave(shifted(hz, glide + apart), |n| 1.0 / n);
            }
        }
        sum * held(t, length, 0.005, DIES)
    })
}

/// The "ba-dum-tss" after a joke.
fn rimshot() -> Sound {
    let mut noise = Noise::new();
    let mut sound = snare(&mut noise, 190.0, 0.07);
    add(&mut sound, &drum(&mut noise, 230.0, 130.0, 0.09), 0.14, 0.9);
    add(&mut sound, &crash(&mut noise, 1.35), 0.42, 1.3);
    sound
}

/// A snare that swells, and a crash at the end.
fn drum_roll() -> Sound {
    const LENGTH: f64 = 1.9;
    // How the right and the left hand sound, and how hard they hit.
    const HANDS: [(f64, f64); 2] = [(185.0, 1.0), (196.0, 0.88)];
    let mut noise = Noise::new();
    let mut sound = Sound::new();
    let mut from = 0.0;
    for (pitch, strength) in HANDS.into_iter().cycle() {
        if from > LENGTH {
            break;
        }
        let swell = 0.4 + 0.6 * from / LENGTH;
        let strength = strength * swell * (1.0 + 0.12 * noise.next());
        add(&mut sound, &snare(&mut noise, pitch, 0.03), from, strength);
        from += (1.0 + 0.08 * noise.next()) / 26.0;
    }
    add(&mut sound, &crash(&mut noise, 0.9), LENGTH, 1.6);
    sound
}

/// A skin that is hit. Its tone falls from the one pitch to the other and rings for so many
/// seconds, and the stick is heard as well.
fn drum(noise: &mut Noise, high: f64, low: f64, rings: f64) -> Sound {
    // The overtones of a round skin, and how strong they are.
    const SKIN: [(f64, f64); 4] = [(1.0, 1.0), (1.59, 0.7), (2.14, 0.6), (2.92, 0.5)];
    let mut tones: [Tone; 4] = Default::default();
    let mut stick = Filter::default();
    let length = 5.0 * rings;
    make(length, |t| {
        let hz = low + (high - low) * dying(t, 0.03);
        let mut sum = 3.0 * stick.around(noise.next(), 1_200.0, 0.7) * dying(t, 0.015);
        for (tone, (times, strength)) in tones.iter_mut().zip(SKIN) {
            sum += 1.5 * strength * tone.sine(times * hz) * dying(t, rings / times.sqrt());
        }
        sum.tanh() * held(t, length, 0.0005, 2.0 * rings)
    })
}

/// A small drum, and the wires under it, which rattle for so many seconds.
fn snare(noise: &mut Noise, pitch: f64, rattles: f64) -> Sound {
    let drum = drum(noise, 1.5 * pitch, pitch, 0.04);
    let [mut thin, mut soft]: [Filter; 2] = Default::default();
    let length = 5.0 * rattles;
    let mut sound = make(length, |t| {
        let wires = soft.below(thin.above(noise.next(), 1_000.0), 6_000.0);
        2.0 * wires * dying(t, rattles) * held(t, length, 0.001, rattles)
    });
    add(&mut sound, &drum, 0.0, 0.4);
    sound
}

/// A big drum and a cymbal, which rings for so many seconds. The cymbal is noise and a few tones
/// that don't fit together, without their lower part. It falls quickly at first and then slowly.
fn crash(noise: &mut Noise, seconds: f64) -> Sound {
    const METAL: [f64; 6] = [349.0, 517.0, 628.0, 889.0, 918.0, 1_360.0];
    let mut metal: [Tone; 6] = Default::default();
    let [mut soft, mut thin, mut thinner]: [Filter; 3] = Default::default();
    let mut sound = make(seconds, |t| {
        let mut sum = noise.next();
        for (tone, hz) in metal.iter_mut().zip(METAL) {
            // Every other overtone is missing.
            sum += 0.8 * tone.wave(hz, |n| n % 2.0 / n);
        }
        let body = thin.above(soft.below(sum, 11_000.0), 3_000.0);
        let shine = thinner.above(body, 5_500.0);
        let sum = 0.5 * body * dying(t, 0.1)
            + 0.4 * shine * dying(t, 0.07)
            + 0.6 * shine * dying(t, 0.45);
        sum * held(t, seconds, 0.001, 0.4)
    });
    add(&mut sound, &drum(noise, 150.0, 55.0, 0.07), 0.0, 0.4);
    sound
}

/// The harsh, low buzz of a quiz show: two tones a semitone apart, which beat against each other.
fn wrong_buzzer() -> Sound {
    const LENGTH: f64 = 0.9;
    let mut tones: [Tone; 2] = Default::default();
    let [mut thin, mut soft]: [Filter; 2] = Default::default();
    make(LENGTH, |t| {
        let [one, other] = &mut tones;
        let rough = |n: f64| 1.0 / n.powf(0.7);
        let sum = one.wave(138.0, rough) + other.wave(146.2, rough);
        let sum = thin.above((0.9 * sum).tanh(), 280.0);
        soft.below(sum, 3_500.0) * held(t, LENGTH, 0.005, 0.04)
    })
}

/// Quick rising notes, like on an old console.
fn level_up() -> Sound {
    // In semitones.
    const NOTES: [f64; 8] = [0.0, 4.0, 7.0, 9.0, 12.0, 16.0, 19.0, 24.0];
    const SHORT: f64 = 0.065;
    const LONG: f64 = 0.5;
    let mut tone = Tone::default();
    let mut soft = Filter::default();
    let last = NOTES.len() - 1;
    let mut sound = make(last as f64 * SHORT + LONG, |t| {
        let note = ((t / SHORT) as usize).min(last);
        let since = t - note as f64 * SHORT;
        let length = if note < last { SHORT } else { LONG };
        let vibrato = 0.3 * since / LONG * (TAU * 6.0 * since).sin();
        let hz = shifted(261.6, NOTES[note] + vibrato);
        // The overtones of a wave that is up for a quarter of the time and down for the rest.
        let x = tone.wave(hz, |n| (PI * n / 4.0).sin() / n);
        soft.below(x, 6_000.0) * held(since, length, 0.002, 0.012) * dying(since, 0.4)
    });
    echo(&mut sound, 0.13, 0.22);
    sound
}

/// A spring that wobbles. It is a buzz that goes through a mouth, as with a jaw harp.
fn boing() -> Sound {
    const LENGTH: f64 = 1.1;
    // It starts where it is lowest.
    let mut wobble = Tone { at: 0.75 };
    let mut spring = Tone::default();
    let [mut mouth, mut soft, mut thin]: [Filter; 3] = Default::default();
    make(LENGTH, |t| {
        let swing = wobble.sine(9.0 + 6.0 * t);
        let bend = 0.7 * swing * dying(t, 0.5) - 2.8 * dying(t, 0.03);
        let x = spring.wave(shifted(105.0, bend), |n| 1.0 / n.sqrt());
        let vowel = mouth.around(x, shifted(1_100.0, 10.2 * swing), 7.0);
        let x = soft.below((2.5 * vowel + 0.35 * x).tanh(), 5_000.0);
        // `tanh` pushes it a little to one side.
        thin.above(x, 25.0) * dying(t, 0.35) * held(t, LENGTH, 0.001, 0.1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{RATE, fader_gain};
    use crate::hotkeys::{is_allowed, label};
    use crate::library::{Pad, Settings};
    use crate::sound::loudness::Meter;
    use global_hotkey::hotkey::HotKey;
    use std::f64::consts::TAU;

    fn loudest(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0, |most, sample| most.max(sample.abs()))
    }

    #[test]
    fn six_starters_are_ready_to_play() {
        use PadColor::{Amber, Lime, Rose, Sand, Sky, Tomato};
        let wanted = [
            ("Air horn", Tomato, "Ctrl+Alt+1"),
            ("Rimshot", Amber, "Ctrl+Alt+2"),
            ("Drum roll", Sand, "Ctrl+Alt+3"),
            ("Wrong buzzer", Rose, "Ctrl+Alt+4"),
            ("Level up", Sky, "Ctrl+Alt+5"),
            ("Boing", Lime, "Ctrl+Alt+6"),
        ];
        for (starter, (name, color, key)) in starter_sounds().iter().zip(wanted) {
            assert_eq!((starter.name, starter.color), (name, color));
            assert_eq!(label(starter.hotkey), key);
            assert!(is_allowed(starter.hotkey), "{key}");
            // Two hotkeys are the same if their texts are, so it has to be the one that comes out
            // when the user picks this key.
            let picked: HotKey = starter.hotkey.parse().unwrap();
            assert_eq!(starter.hotkey, picked.into_string());

            let seconds = starter.samples.len() as f32 / RATE as f32;
            assert!((0.3..=3.0).contains(&seconds), "{name}: {seconds} s");
            let loudest = loudest(&starter.samples);
            assert!((0.5..=1.0).contains(&loudest), "{name}: {loudest}");
        }
    }

    #[test]
    fn they_start_at_once_and_end_softly() {
        for StarterSound { name, samples, .. } in starter_sounds() {
            assert!(samples.iter().all(|sample| sample.is_finite()), "{name}");
            let first_10_ms = &samples[..RATE as usize / 100];
            assert!(loudest(first_10_ms) > 0.05, "{name} starts late");
            let (first, last) = (samples[0], samples[samples.len() - 1]);
            assert!(first.abs() < 0.01 && last.abs() < 0.01, "{name} clicks");
        }
    }

    /// Laptop speakers and calls hardly pass on what is below 300 Hz.
    #[test]
    fn small_speakers_play_them_too() {
        for StarterSound { name, samples, .. } in starter_sounds() {
            let share = share_above_300_hz(&samples);
            assert!(share >= 1.0 / 3.0, "{name}: {share}");
        }
    }

    /// Looks at pieces of a tenth of a second, in which every multiple of 10 Hz fits evenly.
    fn share_above_300_hz(samples: &[f32]) -> f64 {
        let length = RATE as usize / 10;
        let energy = |samples: &[f32]| samples.iter().map(|s| f64::from(s * s)).sum::<f64>();
        let mut below = 0.0;
        for piece in samples.chunks(length) {
            for waves in 0..30 {
                let (mut across, mut up) = (0.0, 0.0);
                for (at, &sample) in piece.iter().enumerate() {
                    let (sin, cos) = (TAU * f64::from(waves) * at as f64 / length as f64).sin_cos();
                    across += f64::from(sample) * cos;
                    up += f64::from(sample) * sin;
                }
                // All but 0 Hz count twice, as in every spectrum.
                let twice = if waves == 0 { 1.0 } else { 2.0 };
                below += twice * (across * across + up * up) / length as f64;
            }
        }
        1.0 - below / energy(samples)
    }

    /// Else a sound with one high peak and a quiet rest would come out squashed.
    #[test]
    fn as_loud_as_they_come_nothing_has_to_be_held_down() {
        let volume = fader_gain(Pad::default().volume);
        let slider = fader_gain(Settings::default().soundboard_level);
        for StarterSound { name, samples, .. } in starter_sounds() {
            let mut meter = Meter::new(1).unwrap();
            meter.add(&samples).unwrap();
            let levelled = 10f32.powf(meter.auto_gain_db() / 20.0);
            let peak = loudest(&samples) * levelled * volume * slider;
            assert!(
                peak < 0.5,
                "{name}: {peak}, and from 0.5 on the limiter begins"
            );
        }
    }

    #[test]
    fn they_are_the_same_every_time() {
        for (one, other) in starter_sounds().iter().zip(&starter_sounds()) {
            assert!(one.samples == other.samples, "{}", one.name);
        }
    }
}

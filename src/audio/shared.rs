//! Values that the audio callbacks and the rest of the app both use. Only atomics, so that
//! neither side ever waits for the other.

use super::MAX_VOICES;
use crate::library::PadId;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

/// An `f32` that threads can share.
#[derive(Debug, Default)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    fn new(value: f32) -> Self {
        Self(AtomicU32::new(value.to_bits()))
    }

    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }

    pub fn set(&self, value: f32) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }
}

/// The highest level since it was last looked at, for a meter.
#[derive(Debug, Default)]
pub struct Peak(AtomicU32);

impl Peak {
    pub fn raise(&self, value: f32) {
        // Positive numbers are in the same order as their bits.
        if value > 0.0 {
            self.0.fetch_max(value.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Ordering::Relaxed))
    }
}

/// When something last happened.
#[derive(Debug)]
pub struct LastTime {
    start: Instant,
    /// In ms from `start`. The highest number means never.
    ms: AtomicU64,
}

impl Default for LastTime {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            ms: AtomicU64::new(u64::MAX),
        }
    }
}

impl LastTime {
    pub fn set(&self, now: Instant) {
        self.ms.store(self.ms_at(now), Ordering::Relaxed);
    }

    /// How many ms ago it was. The highest number means never.
    pub fn ms_ago(&self, now: Instant) -> u64 {
        match self.ms.load(Ordering::Relaxed) {
            u64::MAX => u64::MAX,
            ms => self.ms_at(now).saturating_sub(ms),
        }
    }

    fn ms_at(&self, now: Instant) -> u64 {
        now.duration_since(self.start).as_millis() as u64
    }
}

#[derive(Debug)]
pub struct Shared {
    /// The gains of the three sliders.
    pub soundboard: AtomicF32,
    pub friends: AtomicF32,
    pub mic: AtomicF32,
    pub muted: AtomicBool,
    pub cleanup: AtomicBool,
    /// Whether the user hears it when they mute or unmute.
    pub mute_sound: AtomicBool,
    pub mic_peak: Peak,
    pub soundboard_peak: Peak,
    /// Each goes up while its thread is alive.
    pub headphones_ticks: AtomicU64,
    pub cable_ticks: AtomicU64,
    pub mic_ticks: AtomicU64,
    pub voice_ticks: AtomicU64,
    /// Frames of voice waiting for the cable.
    pub voice_buffer: AtomicU32,
    /// When samples last came to the mic, to the voice thread and to the cable. Silence counts:
    /// some mics send nothing else while nobody talks.
    pub mic_heard: LastTime,
    pub voice_made: LastTime,
    pub cable_fed: LastTime,
    /// When the cable last took any sound, with or without a voice.
    pub cable_played: LastTime,
    /// The headphones have a stream. While they don't, the cable measures the sounds.
    pub headphones_open: AtomicBool,
    /// The app closes, so the voice fades out.
    pub closing: AtomicBool,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            soundboard: AtomicF32::new(1.0),
            friends: AtomicF32::new(1.0),
            mic: AtomicF32::new(1.0),
            muted: AtomicBool::new(false),
            cleanup: AtomicBool::new(true),
            mute_sound: AtomicBool::new(true),
            mic_peak: Peak::default(),
            soundboard_peak: Peak::default(),
            headphones_ticks: AtomicU64::new(0),
            cable_ticks: AtomicU64::new(0),
            mic_ticks: AtomicU64::new(0),
            voice_ticks: AtomicU64::new(0),
            voice_buffer: AtomicU32::new(0),
            mic_heard: LastTime::default(),
            voice_made: LastTime::default(),
            cable_fed: LastTime::default(),
            cable_played: LastTime::default(),
            headphones_open: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        }
    }
}

/// A pad that is playing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Playing {
    pub pad: PadId,
    /// From 0 to 1. For a loop this and `seconds_left` are about the current round.
    pub position: f32,
    pub seconds_left: f32,
}

/// What a mixer is playing right now, for the window to show.
#[derive(Debug, Default)]
pub struct PlayBoard {
    places: [Place; MAX_VOICES],
    /// The stream that has the mixer now has called it at least once. So all that was started
    /// before that is on here, or over by now.
    live: AtomicBool,
}

/// One of the mixer's places. Its pad is 0 while nothing plays there.
#[derive(Debug, Default)]
struct Place {
    pad: AtomicU64,
    /// Higher for a sound that started later.
    order: AtomicU64,
    position: AtomicF32,
    seconds_left: AtomicF32,
}

impl PlayBoard {
    /// One entry for each pad that is playing: that of its sound that started last.
    pub fn snapshot(&self) -> Vec<Playing> {
        let mut found: Vec<(u64, Playing)> = Vec::new();
        for place in &self.places {
            let pad = PadId(place.pad.load(Ordering::Acquire));
            if pad == PadId(0) {
                continue;
            }
            let order = place.order.load(Ordering::Relaxed);
            let playing = Playing {
                pad,
                position: place.position.get(),
                seconds_left: place.seconds_left.get(),
            };
            match found.iter_mut().find(|(_, other)| other.pad == pad) {
                Some(entry) if entry.0 < order => *entry = (order, playing),
                Some(_) => {}
                None => found.push((order, playing)),
            }
        }
        found.into_iter().map(|(_, playing)| playing).collect()
    }

    pub fn is_playing(&self, pad: PadId) -> bool {
        let mut places = self.places.iter();
        pad != PadId(0) && places.any(|place| place.pad.load(Ordering::Acquire) == pad.0)
    }

    pub(super) fn show(&self, place: usize, order: u64, playing: Playing) {
        let place = &self.places[place];
        place.order.store(order, Ordering::Relaxed);
        place.position.set(playing.position);
        place.seconds_left.set(playing.seconds_left);
        place.pad.store(playing.pad.0, Ordering::Release);
    }

    /// The mixer says so whenever it's called. False is for the supervisor, when a stream is new.
    pub(super) fn set_live(&self, live: bool) {
        self.live.store(live, Ordering::Release);
    }

    pub(super) fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(super) fn clear(&self, place: usize) {
        self.places[place].pad.store(0, Ordering::Release);
    }

    /// Takes off a pad, or all of them. Only for when no mixer is there to do it.
    pub(super) fn clear_pad(&self, pad: Option<PadId>) {
        for place in &self.places {
            if pad.is_none_or(|pad| place.pad.load(Ordering::Acquire) == pad.0) {
                place.pad.store(0, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    #[test]
    fn everything_starts_unchanged_and_not_muted() {
        let shared = Shared::default();
        let gains = [&shared.soundboard, &shared.friends, &shared.mic];
        assert!(gains.iter().all(|gain| gain.get() == 1.0));
        assert!(!shared.muted.load(Relaxed));
        assert!(shared.cleanup.load(Relaxed));
        shared.mic.set(0.5);
        assert_eq!(shared.mic.get(), 0.5);
    }

    #[test]
    fn a_peak_keeps_the_highest_value_until_it_is_taken() {
        let peak = Peak::default();
        for value in [0.25, 0.75, 0.5, -1.0, f32::NAN] {
            peak.raise(value);
        }
        assert_eq!(peak.take(), 0.75);
        assert_eq!(peak.take(), 0.0);
    }

    #[test]
    fn a_last_time_says_how_long_ago_it_was() {
        let time = LastTime::default();
        let now = Instant::now();
        assert_eq!(time.ms_ago(now), u64::MAX); // it never happened
        time.set(now);
        assert_eq!(time.ms_ago(now), 0);
        assert_eq!(time.ms_ago(now + Duration::from_millis(2_500)), 2_500);
        // Another thread may have looked at the clock a little earlier.
        assert_eq!(time.ms_ago(now - Duration::from_nanos(1)), 0);
        time.set(now + Duration::from_millis(2_000));
        assert_eq!(time.ms_ago(now + Duration::from_millis(2_500)), 500);
    }
}

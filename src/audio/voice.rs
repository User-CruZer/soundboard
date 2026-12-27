//! The voice on its way from the mic to the cable. The mic and the cable each have a clock of
//! their own, so a small buffer lies between them. The chain fills it on a thread of its own,
//! where it also cleans the voice up, and the reader empties it in the cable's callback. How
//! full the buffer is decides how the chain stretches the voice, by up to half a percent, so
//! that it stays that full for hours.

use super::{AtomicF32, RATE};
use nnnoiseless::DenoiseState;
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Adjustable, Async, FixedAsync, Resampler, SincInterpolationParameters, WindowFunction,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

/// The chain works in blocks of 10 ms, because the clean-up does.
const BLOCK: usize = 480;
/// The level at which the buffer is held: 20 ms.
const AIM: usize = 960;
/// Above this level, 45 ms, the reader skips ahead: the app may add 80 ms to the voice at most.
const TOO_FULL: i64 = 2_160;
/// The buffer has room for a second.
const ROOM: usize = RATE as usize;
/// A jump in the voice is smoothed over so many samples, about 5 ms.
const SEAM: usize = 240;
/// So many samples on both sides of a jump, about 1 ms, tell how far the sound usually moves.
/// Among more of them a loud moment would hide a hole, among fewer chance would look like one.
const NEARBY: usize = 48;
/// How many blocks of made-up noise prepare the clean-up: 100 ms.
const WARM_UP: usize = 10;
/// The clean-up wants samples in the range of whole numbers with 16 bits.
const FULL_SCALE: f32 = 32_768.0;
/// Four times full scale. No mic is louder, only a broken driver.
const LOUDEST: f32 = 4.0;

/// How friends get the voice. It may change with every packet, and never clicks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceParams {
    pub gain: f32,
    pub muted: bool,
    pub cleanup: bool,
}

/// The two ends of the voice's way, for a mic with this sample rate.
pub fn voice_pair(mic_rate: u32) -> (VoiceChain, VoiceReader) {
    let (voice_in, voice_out) = RingBuffer::new(ROOM);
    let link = Arc::new(Link {
        ahead: AtomicI64::new(i64::MIN / 2),
        level: AtomicF32::default(),
        lost: AtomicBool::new(false),
    });
    link.level.set(AIM as f32);
    let start = Instant::now();
    let step = f64::from(RATE) / f64::from(mic_rate);
    let converter = Async::new_sinc(
        step,
        1.01,
        &SincInterpolationParameters::new(128, WindowFunction::BlackmanHarris2),
        BLOCK,
        1,
        FixedAsync::Output,
    );
    // The first packet always fades in. After a sudden start, a hum isn't removed as well.
    let mut seam = Seam::default();
    seam.begin();
    let chain = VoiceChain {
        start,
        step,
        mic: Vec::new(),
        steps: Steps::default(),
        seam,
        converter: converter.expect("a mic has a sample rate"),
        cleaner: Cleaner::new(),
        delayed: [0.0; BLOCK],
        gains: [0.0; 2],
        voice: voice_in,
        made: 0,
        link: link.clone(),
    };
    let reader = VoiceReader {
        start,
        voice: voice_out,
        taken: 0,
        flowing: false,
        seam: Seam::default(),
        average: AIM as f32,
        link,
    };
    (chain, reader)
}

/// What the two ends tell each other. Only atomics, so that neither ever waits for the other.
struct Link {
    /// The chain's part of the level: the frames it has made, minus the time when the mic's
    /// last packet came. See `VoiceReader::level`.
    ahead: AtomicI64,
    /// The level, averaged over about a second.
    level: AtomicF32,
    /// The buffer was full, and newer voice has been lost.
    lost: AtomicBool,
}

/// The time from `start` to `at`, in frames.
fn frames_between(start: Instant, at: Instant) -> i64 {
    let frames = |time: Duration| (time.as_secs_f64() * f64::from(RATE)) as i64;
    frames(at.saturating_duration_since(start)) - frames(start.saturating_duration_since(at))
}

/// Smooths over a place where the voice stops, starts or jumps, because that would click: it
/// goes over from the last sample before it to whatever comes after it.
#[derive(Default)]
struct Seam {
    last: f32,
    from: f32,
    left: usize,
}

impl Seam {
    /// The next sample doesn't follow on from the last one.
    fn begin(&mut self) {
        self.from = self.last;
        self.left = SEAM;
    }

    fn smooth(&mut self, samples: &mut [f32]) {
        for sample in samples.iter_mut().take(self.left) {
            self.left -= 1;
            *sample += (self.from - *sample) * (self.left as f32 / SEAM as f32);
        }
        if let Some(last) = samples.last() {
            self.last = *last;
        }
    }
}

/// Finds the places where a piece of the mic's sound is missing: there it jumps more than twice
/// as far as it moves from one sample to the next in the millisecond before and after. When the
/// packets come doesn't tell: a late one may follow on, and one after a hole may be in time.
#[derive(Default)]
struct Steps {
    last: f32,
    /// The largest step at the end of the last packet.
    before: f32,
}

impl Steps {
    /// Whether the sound jumps between the last packet and this one.
    fn jump_before(&mut self, packet: &[f32]) -> bool {
        let (Some(first), Some(last)) = (packet.first(), packet.last()) else {
            return false;
        };
        let largest = |part: &[f32]| {
            let steps = part.windows(2).map(|pair| (pair[1] - pair[0]).abs());
            steps.fold(0.0, f32::max)
        };
        let after = largest(&packet[..packet.len().min(NEARBY)]);
        let jump = (first - self.last).abs() > 2.0 * after.max(self.before);
        self.last = *last;
        self.before = largest(&packet[packet.len().saturating_sub(NEARBY)..]);
        jump
    }
}

/// Removes noise. What it returns is the block that it got the time before.
struct Cleaner(Box<DenoiseState<'static>>);

impl Cleaner {
    /// What it takes for noise depends on what it heard before. From a cold start it lets hiss
    /// through for many seconds, so the first thing it hears is a quiet fan. The end of that
    /// comes out as the first block, at -70 dBFS, which nobody can hear.
    fn new() -> Cleaner {
        let mut cleaner = Cleaner(DenoiseState::new());
        let mut noise = quiet_fan();
        for _ in 0..WARM_UP {
            cleaner.clean(&std::array::from_fn(|_| noise()));
        }
        cleaner
    }

    fn clean(&mut self, block: &[f32; BLOCK]) -> [f32; BLOCK] {
        let mut cleaned = [0.0; BLOCK];
        let block = block.map(|sample| sample * FULL_SCALE);
        self.0.process_frame(&mut cleaned, &block);
        cleaned.map(|sample| sample / FULL_SCALE)
    }
}

/// Steady noise that is mostly low, at about -35 dBFS.
fn quiet_fan() -> impl FnMut() -> f32 {
    let (mut random, mut low) = (1_u32, 0.0);
    move || {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let white = random as f32 / u32::MAX as f32 * 2.0 - 1.0;
        low += (white - low) * 0.05;
        low * 0.19
    }
}

/// The mic's end. It allocates, so it belongs on a thread of its own and not in a callback.
pub struct VoiceChain {
    start: Instant,
    /// Frames at 48 kHz for every frame from the mic.
    step: f64,
    /// What the mic has brought and the converter has not taken yet.
    mic: Vec<f32>,
    steps: Steps,
    seam: Seam,
    converter: Async<f32>,
    cleaner: Cleaner,
    /// The untouched voice, held back for as long as the clean-up takes.
    delayed: [f32; BLOCK],
    /// How loud the untouched and the cleaned voice were at the end of the last block.
    gains: [f32; 2],
    voice: Producer<f32>,
    /// Frames that have ever gone into the buffer.
    made: i64,
    link: Arc<Link>,
}

impl VoiceChain {
    /// Takes a packet from the mic, in mono, and when it came. Returns the peak that friends
    /// get, after clean-up, gain and mute. Never waits, whatever the cable does.
    ///
    /// Two packets never go in as one: a hole is only looked for between them.
    pub fn push(&mut self, mic: &[f32], params: VoiceParams, at: Instant) -> f32 {
        let old = self.mic.len();
        self.mic.extend(mic.iter().map(|sample| {
            // The clean-up never recovers from a value that isn't a number or is far too big.
            if sample.is_finite() {
                sample.clamp(-LOUDEST, LOUDEST)
            } else {
                0.0
            }
        }));
        let packet = &mut self.mic[old..];
        if self.steps.jump_before(packet) {
            self.seam.begin();
        }
        self.seam.smooth(packet);

        let mut peak: f32 = 0.0;
        while let Some(block) = self.convert() {
            let block = self.finish(block, params);
            peak = block
                .iter()
                .fold(peak, |peak, sample| peak.max(sample.abs()));
            match self.voice.push_entire_slice(&block) {
                Ok(()) => self.made += BLOCK as i64,
                Err(_) => self.link.lost.store(true, Ordering::Relaxed),
            }
        }

        // The chain's part of the level. See `VoiceReader::level`.
        let unfinished = self.at_48_khz(self.mic.len()) - BLOCK as i64 / 2;
        let packet = self.at_48_khz(mic.len()) - BLOCK as i64;
        let ahead = self.made + unfinished - packet - frames_between(self.start, at);
        self.link.ahead.store(ahead, Ordering::Relaxed);
        peak
    }

    fn at_48_khz(&self, frames: usize) -> i64 {
        (frames as f64 * self.step) as i64
    }

    /// The next block at 48 kHz, once the mic has brought enough for it. Every millisecond too
    /// much in the buffer makes it 0.01% shorter.
    fn convert(&mut self) -> Option<[f32; BLOCK]> {
        let surplus = f64::from(self.link.level.get()) - AIM as f64;
        let ratio = (1.0 - 0.0001 * surplus / 48.0).clamp(0.995, 1.005);
        self.converter
            .set_resample_ratio_relative(ratio, true)
            .expect("the ratio stays within its limits");

        let needed = self.converter.input_frames_next();
        let input = InterleavedSlice::new(self.mic.get(..needed)?, 1, needed);
        let mut block = [0.0; BLOCK];
        let output = InterleavedSlice::new_mut(&mut block, 1, BLOCK);
        let (input, mut output) = (input.expect("it fits"), output.expect("it fits"));
        self.converter
            .process_into_buffer(&input, &mut output, None)
            .expect("the sizes are what the converter asked for");
        self.mic.drain(..needed);
        Some(block)
    }

    /// Turns a block into what friends hear: cleaned up or not, and as loud as they get it.
    /// What has changed since the last block fades over the whole length of this one.
    fn finish(&mut self, block: [f32; BLOCK], params: VoiceParams) -> [f32; BLOCK] {
        // The clean-up also runs while it's switched off. Then it knows the noise when it's
        // switched on, and doesn't start with an old block.
        let cleaned = self.cleaner.clean(&block);
        let untouched = std::mem::replace(&mut self.delayed, block);

        let gain = if params.muted { 0.0 } else { params.gain };
        let to = if params.cleanup {
            [0.0, gain]
        } else {
            [gain, 0.0]
        };
        let from = std::mem::replace(&mut self.gains, to);
        std::array::from_fn(|n| {
            let part = (n + 1) as f32 / BLOCK as f32;
            let gain = |voice: usize| from[voice] + (to[voice] - from[voice]) * part;
            untouched[n] * gain(0) + cleaned[n] * gain(1)
        })
    }
}

/// The cable's end. Reading never allocates, frees, locks or waits. Dropping one can free the
/// buffer, so that's not for a callback.
pub struct VoiceReader {
    start: Instant,
    voice: Consumer<f32>,
    /// Frames that have ever been taken out of the buffer.
    taken: i64,
    /// Whether voice comes out. If not, the buffer is filling up.
    flowing: bool,
    seam: Seam,
    /// The level, averaged over about a second.
    average: f32,
    link: Arc<Link>,
}

impl VoiceReader {
    /// Fills `out` with the voice, in mono at 48 kHz, or with silence while there is none.
    pub fn read(&mut self, out: &mut [f32], at: Instant) {
        if self.link.lost.swap(false, Ordering::Relaxed) {
            // The cable was away for so long that all that's left here is old.
            self.skip(self.waiting());
            self.flowing = false;
            self.seam.begin();
        }

        let level = self.level(out.len(), at);
        let lowest = (AIM - BLOCK / 2) as i64;
        let enough = self.waiting() >= AIM + out.len() && level >= lowest;
        if (!self.flowing && enough) || (self.flowing && level > TOO_FULL) {
            // Only whole blocks are skipped, so that the reads stay in step with the blocks:
            // half a block that stays behind would be delay without being of any help.
            let extra = (level - lowest) / BLOCK as i64;
            self.skip(extra as usize * BLOCK);
            self.flowing = self.waiting() >= out.len();
            self.seam.begin();
        }

        let ready = if self.flowing { self.waiting() } else { 0 };
        let (voice, silence) = out.split_at_mut(ready.min(out.len()));
        let _ = self.voice.pop_partial_slice(voice);
        self.taken += voice.len() as i64;
        self.seam.smooth(voice);
        silence.fill(0.0);
        if self.flowing && !silence.is_empty() {
            self.flowing = false;
            self.seam.begin();
        }
        self.seam.smooth(silence);

        if self.flowing {
            let level = self.level(0, at) as f32;
            let weight = (out.len() as f32 / RATE as f32).min(1.0);
            self.average += (level - self.average) * weight;
            self.link.level.set(self.average);
        }
    }

    /// Frames in the buffer.
    pub fn waiting(&self) -> usize {
        self.voice.slots()
    }

    /// How full the buffer is after `wanted` more frames are taken: the frames that are left,
    /// plus the time since the mic's last packet. Counting only the frames would not do,
    /// because the packets of the two sides slowly drift past each other.
    ///
    /// The chain's part also counts what it holds of an unfinished block, minus the usual half,
    /// or else the level would jump whenever a block gets finished one packet later. And it
    /// leaves out what a mic packet has beyond 10 ms: then the next one takes longer to come,
    /// and more has to be left until then.
    fn level(&self, wanted: usize, at: Instant) -> i64 {
        let ahead = self.link.ahead.load(Ordering::Relaxed);
        ahead + frames_between(self.start, at) - self.taken - wanted as i64
    }

    fn skip(&mut self, frames: usize) {
        if let Ok(old) = self.voice.read_chunk(frames.min(self.waiting())) {
            self.taken += old.len() as i64;
            old.commit_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    const PLAIN: VoiceParams = VoiceParams {
        gain: 1.0,
        muted: false,
        cleanup: false,
    };
    const CLEAN: VoiceParams = VoiceParams {
        cleanup: true,
        ..PLAIN
    };

    /// Pushes blocks of 10 ms through a pair, with times 10 ms apart, and returns what the
    /// reader gives.
    fn run(samples: &[f32], rate: u32, params: VoiceParams) -> Vec<f32> {
        run_with(samples, rate, |_| params)
    }

    /// The same, with other params for every block.
    fn run_with(samples: &[f32], rate: u32, params: impl Fn(usize) -> VoiceParams) -> Vec<f32> {
        let (mut chain, mut reader) = voice_pair(rate);
        let start = Instant::now();
        let mut out = Vec::new();
        for (n, packet) in samples.chunks(rate as usize / 100).enumerate() {
            let at = start + Duration::from_millis(10 * n as u64);
            chain.push(packet, params(n), at);
            out.extend(next_block(&mut reader, at));
        }
        out
    }

    /// The same with a mic whose packets come late or never. `comes` says for each of them
    /// at which packet's time that is, at most 50 ms after its own.
    fn run_with_holes(
        samples: &[f32],
        params: VoiceParams,
        comes: impl Fn(usize) -> Option<usize>,
    ) -> Vec<f32> {
        let (mut chain, mut reader) = voice_pair(48_000);
        let start = Instant::now();
        let packets: Vec<&[f32]> = samples.chunks(480).collect();
        let mut out = Vec::new();
        for now in 0..packets.len() {
            let at = start + Duration::from_millis(10 * now as u64);
            for n in (now.saturating_sub(5)..=now).filter(|n| comes(*n) == Some(now)) {
                chain.push(packets[n], params, at);
            }
            out.extend(next_block(&mut reader, at));
        }
        out
    }

    fn next_block(reader: &mut VoiceReader, at: Instant) -> [f32; 480] {
        let mut block = [9.0; 480];
        reader.read(&mut block, at);
        block
    }

    /// Mute and clean-up both flip every 200 ms.
    fn run_while_toggling(samples: &[f32]) -> Vec<f32> {
        run_with(samples, 48_000, |n| VoiceParams {
            muted: n / 20 % 2 == 1,
            cleanup: (n + 5) / 20 % 2 == 1,
            ..PLAIN
        })
    }

    fn sine(hz: f32, height: f32, rate: u32, seconds: f32) -> Vec<f32> {
        let frames = 0..(rate as f32 * seconds) as usize;
        let at = |n: usize| (n as f64 * f64::from(hz) / f64::from(rate)).fract() as f32;
        frames.map(|n| (at(n) * TAU).sin() * height).collect()
    }

    /// The same values from -1 to 1 for the same seed.
    fn random(seed: u32) -> impl FnMut() -> f32 {
        let mut state = seed;
        move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f32 / u32::MAX as f32) * 2.0 - 1.0
        }
    }

    fn at_level(db: f32, mut samples: Vec<f32>) -> Vec<f32> {
        let gain = 10f32.powf((db - rms_db(&samples)) / 20.0);
        samples.iter_mut().for_each(|sample| *sample *= gain);
        samples
    }

    fn white_noise(db: f32, seconds: f32) -> Vec<f32> {
        let count = (seconds * 48_000.0) as usize;
        at_level(db, std::iter::repeat_with(random(1)).take(count).collect())
    }

    /// Steady noise that gets quieter towards the high end, like a fan's.
    fn fan(db: f32, seconds: f32, seed: u32) -> Vec<f32> {
        let mut low = 0.0;
        let mut random = random(seed);
        let count = (seconds * 48_000.0) as usize;
        let samples = std::iter::repeat_with(|| {
            low += (random() - low) * 0.05;
            low
        });
        at_level(db, samples.take(count).collect())
    }

    /// Something like a voice: a buzz with a changing pitch, two syllables a second.
    fn talking(seconds: f32) -> Vec<f32> {
        let mut phase = 0.0;
        let frames = 0..(seconds * 48_000.0) as usize;
        let voice = frames.map(|n| {
            let time = n as f32 / 48_000.0;
            phase += (120.0 + 15.0 * (time * TAU * 0.7).sin()) / 48_000.0;
            let buzz: f32 = (1..=30)
                .map(|tone| (phase * TAU * tone as f32).sin() / tone as f32)
                .sum();
            buzz * ((time * TAU * 2.0).sin() * 3.0).clamp(0.0, 1.0)
        });
        at_level(-20.0, voice.collect())
    }

    fn rms_db(samples: &[f32]) -> f32 {
        let power: f32 = samples.iter().map(|sample| sample * sample).sum();
        10.0 * (power / samples.len() as f32 + 1e-20).log10()
    }

    fn largest_step(samples: &[f32]) -> f32 {
        let steps = samples.windows(2).map(|pair| (pair[1] - pair[0]).abs());
        steps.fold(0.0, f32::max)
    }

    /// From where the sound is loud. Before that, the filters ring very quietly.
    fn rising_crossings(samples: &[f32]) -> Vec<usize> {
        let loud = samples.iter().position(|sample| sample.abs() > 0.1);
        let rising = |n: &usize| samples[n - 1] < 0.0 && samples[*n] >= 0.0;
        (loud.unwrap() + 1..samples.len()).filter(rising).collect()
    }

    fn rising_crossings_per_second(samples: &[f32]) -> f32 {
        let crossings = rising_crossings(samples);
        let (first, last) = (crossings[0], crossings[crossings.len() - 1]);
        (crossings.len() - 1) as f32 * 48_000.0 / (last - first) as f32
    }

    /// By how many frames `late` has to move forward to fit onto `samples` best.
    fn best_shift(samples: &[f32], late: &[f32]) -> isize {
        let fit = |shift: isize| -> f64 {
            let frames = 96_000..120_000_isize;
            frames
                .map(|n| f64::from(samples[n as usize] * late[(n + shift) as usize]))
                .sum()
        };
        (-600..=600)
            .max_by(|a, b| fit(*a).total_cmp(&fit(*b)))
            .unwrap()
    }

    /// A mic whose samples say when they were recorded. They only ever rise, and stay between
    /// 0.2 and 1 for `frames` frames.
    struct Stamps {
        step: f64,
    }

    impl Stamps {
        fn new(frames: usize) -> Stamps {
            Stamps {
                step: 0.8 / frames as f64,
            }
        }

        fn packet(&self, from: usize, frames: usize) -> Vec<f32> {
            let stamp = |n: usize| (0.2 + n as f64 * self.step) as f32;
            (from..from + frames).map(stamp).collect()
        }

        /// The frame that this sample was, or nothing if it's silence.
        fn frame(&self, sample: f32) -> Option<f64> {
            (sample != 0.0).then(|| (f64::from(sample) - 0.2) / self.step)
        }
    }

    /// Lets both sides run at their own pace, the mic with packets of `packet` frames and
    /// the cable with reads of `wanted`, and shows every read to `look`.
    fn simulate(
        (rate, packet, wanted): (u32, usize, usize),
        drift: f64,
        seconds: f64,
        mut look: impl FnMut(&[f32], &VoiceReader, Instant),
    ) {
        let (mut chain, mut reader) = voice_pair(rate);
        let start = Instant::now();
        let at = |seconds: f64| start + Duration::from_secs_f64(seconds);
        let voice = vec![0.1; packet];
        let mut out = vec![0.0; wanted];
        let (mut mic, mut cable) = (0.0, 0.003);
        while cable < seconds {
            if mic <= cable {
                chain.push(&voice, PLAIN, at(mic));
                mic += packet as f64 / f64::from(rate) / drift;
            } else {
                reader.read(&mut out, at(cable));
                look(&out, &reader, at(cable));
                cable += wanted as f64 / 48_000.0;
            }
        }
    }

    /// How much later a click comes out of the reader than it went into the chain.
    fn frames_until_a_click_comes_out(params: VoiceParams) -> usize {
        const CLICK: usize = 24_000;
        let mut mic = vec![0.0; 48_000];
        mic[CLICK] = 1.0;
        let out = run(&mic, 48_000, params);
        let height = |n: &usize| out[*n].abs();
        let loudest = (0..out.len()).max_by(|a, b| height(a).total_cmp(&height(b)));
        let loudest = loudest.unwrap();
        assert!(height(&loudest) > 0.5);
        loudest - CLICK
    }

    /// The clocks are 300 ppm apart, so their packets drift past each other every 33 seconds.
    fn ten_minutes(drift: f64) {
        let (mut chain, mut reader) = voice_pair(48_000);
        let start = Instant::now();
        let at = |seconds: f64| start + Duration::from_secs_f64(seconds);
        let (mut mic, mut cable) = (0.0, 0.003); // when the next packet is due, in seconds
        let (mut low, mut high) = (usize::MAX, 0);
        while cable < 600.0 {
            if mic <= cable {
                chain.push(&[0.1; 480], PLAIN, at(mic));
                mic += 0.010 / drift;
            } else {
                let before = reader.waiting();
                reader.read(&mut [0.0; 480], at(cable));
                if cable > 5.0 {
                    high = high.max(before);
                    low = low.min(reader.waiting());
                }
                cable += 0.010;
            }
        }
        // 5 ms left after a read, 45 ms at most before one.
        assert!(low >= 240 && high <= 2_160, "{low} to {high}");
    }

    #[test]
    fn a_fast_mic_clock_never_fills_the_buffer() {
        ten_minutes(1.0003);
    }

    #[test]
    fn a_slow_mic_clock_never_empties_the_buffer() {
        ten_minutes(0.9997);
    }

    #[test]
    fn adds_at_most_50_ms_before_the_devices() {
        assert!(frames_until_a_click_comes_out(PLAIN) <= 2_400);
    }

    #[test]
    fn a_44_1_khz_mic_keeps_its_pitch() {
        let out = run(&sine(1_000.0, 0.3, 44_100, 2.0), 44_100, PLAIN);
        let hz = rising_crossings_per_second(&out);
        assert!((990.0..=1_010.0).contains(&hz), "{hz}");
        // Every single wave has its 48 frames, so nothing is cut out or filled in either.
        let crossings = rising_crossings(&out);
        let mut waves = crossings.windows(2).map(|pair| pair[1] - pair[0]);
        assert!(crossings.len() > 1_900 && waves.all(|frames| (47..=49).contains(&frames)));
    }

    #[test]
    fn clean_up_removes_steady_noise() {
        let noise = white_noise(-30.0, 3.0);
        let plain = rms_db(&run(&noise, 48_000, PLAIN)[96_000..]);
        let clean = rms_db(&run(&noise, 48_000, CLEAN)[96_000..]);
        assert!(plain - clean >= 15.0, "{plain} to {clean}");
    }

    #[test]
    fn muting_and_switching_clean_up_never_click() {
        let out = run_while_toggling(&sine(100.0, 0.5, 48_000, 2.0));
        assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() < 0.02));
    }

    #[test]
    fn a_stall_leaves_no_lasting_delay() {
        let (mut chain, mut reader) = voice_pair(48_000);
        let start = Instant::now();
        let at = |n: u64| start + Duration::from_millis(10 * n);
        for n in 0..50 {
            chain.push(&[0.1; 480], PLAIN, at(n)); // the cable reads nothing for half a second
        }
        reader.read(&mut [0.0; 480], at(50));
        assert!(reader.waiting() <= 960);
    }

    #[test]
    fn the_cleaned_voice_keeps_its_timing_and_its_loudness() {
        let voice = talking(3.0);
        let plain = run(&voice, 48_000, PLAIN);
        let clean = run(&voice, 48_000, CLEAN);
        assert!(plain != clean);
        let shift = best_shift(&plain, &clean);
        assert!(shift.abs() <= 2, "{shift} frames");
        let change = rms_db(&clean[96_000..]) - rms_db(&plain[96_000..]);
        assert!(change.abs() < 2.0, "{change} dB");
    }

    #[test]
    fn clean_up_removes_noise_from_its_first_moment() {
        let fans = (1..=5).map(|seed| fan(-35.0, 4.0, seed));
        for noise in fans.chain([white_noise(-50.0, 4.0)]) {
            // On from the start, off for a second, and on again.
            let out = run_with(&noise, 48_000, |n| VoiceParams {
                cleanup: !(100..200).contains(&n),
                ..PLAIN
            });
            let plain = run(&noise, 48_000, PLAIN);
            let removed = |blocks: std::ops::Range<usize>| {
                let frames = blocks.start * 480..blocks.end * 480;
                rms_db(&plain[frames.clone()]) - rms_db(&out[frames])
            };
            let first = plain.iter().position(|sample| *sample != 0.0).unwrap() / 480;
            assert!(rms_db(&out[..first * 480]) < -70.0);
            assert!(removed(first..first + 5) > 10.0);
            assert!(removed(first + 5..100) > 15.0);
            // Off is the untouched voice, exactly.
            assert_eq!(out[105 * 480..200 * 480], plain[105 * 480..200 * 480]);
            // On again: still the same, then one block that fades over, then no noise.
            let same = std::iter::zip(&plain[96_000..], &out[96_000..]);
            let fade = 200 + same.take_while(|(plain, out)| plain == out).count() / 480;
            assert!((200..206).contains(&fade), "{fade}");
            assert!(removed(fade..fade + 1) > 0.0);
            assert!(removed(fade + 1..399) > 15.0);
        }
    }

    #[test]
    fn switching_clean_up_leaves_no_hole_in_the_voice() {
        // Unlike a steady tone, a voice gets through the clean-up, so nothing may change much.
        let voice = talking(4.0);
        let plain = run(&voice, 48_000, PLAIN);
        for every in [1, 2, 7, 30] {
            let out = run_with(&voice, 48_000, |n| VoiceParams {
                cleanup: n / every % 2 == 1,
                ..PLAIN
            });
            for (plain, out) in std::iter::zip(plain.chunks(480), out.chunks(480)) {
                let change: Vec<f32> = std::iter::zip(plain, out).map(|(a, b)| a - b).collect();
                let (voice, change) = (rms_db(plain), rms_db(&change));
                // A block that fades out and is gone at its end would be at -4.8 dB.
                assert!(
                    voice < -22.0 || change - voice < -6.0,
                    "{change} of {voice}"
                );
            }
        }
    }

    #[test]
    fn every_way_of_switching_is_free_of_clicks() {
        let voice = sine(97.0, 0.5, 48_000, 2.0); // not at zero wherever a block ends
        for (muted, cleanup) in [(0, 20), (0, 11), (0, 3), (20, 0), (1, 1), (7, 20)] {
            let flips = |n: usize, every: usize| every > 0 && n / every % 2 == 1;
            let out = run_with(&voice, 48_000, |n| VoiceParams {
                muted: flips(n, muted),
                cleanup: flips(n, cleanup),
                ..PLAIN
            });
            let step = largest_step(&out);
            assert!(step < 0.02, "{step} with {muted} and {cleanup}");
            assert!(out.iter().any(|sample| *sample > 0.1));
        }
    }

    #[test]
    fn a_new_gain_and_muting_take_one_block() {
        // 1.0, then 0.2, then muted, then 2.0, for half a second each.
        let out = run_with(&[0.25; 96_000], 48_000, |n| VoiceParams {
            gain: [1.0, 0.2, 2.0, 2.0][n / 50],
            muted: n / 50 == 2,
            ..PLAIN
        });
        assert!(largest_step(&out[10 * 480..]) < 0.5 / 470.0);
        for (block, gain) in [(45, 1.0), (95, 0.2), (145, 0.0), (195, 2.0)] {
            let level = 0.25 * gain;
            let steady = &out[block * 480..(block + 5) * 480];
            assert!(steady.iter().all(|sample| (sample - level).abs() < 1e-4));
        }
        // All that lies between two levels is one block long.
        let between = |low: f32, high: f32| {
            let inside = |sample: &&f32| **sample > low + 1e-3 && **sample < high - 1e-3;
            out[45 * 480..145 * 480].iter().filter(inside).count()
        };
        assert!((460..=480).contains(&between(0.05, 0.25)));
        assert!((460..=480).contains(&between(0.0, 0.05)));
    }

    #[test]
    fn push_returns_the_peak_that_friends_get() {
        let peak = |mic: &[f32], params: VoiceParams| {
            let (mut chain, _reader) = voice_pair(48_000);
            let start = Instant::now();
            let packets = mic.chunks(480).zip(0..);
            let peaks = packets.map(|(packet, n)| {
                chain.push(packet, params, start + Duration::from_millis(10 * n))
            });
            peaks.skip(50).fold(0.0, f32::max)
        };
        let loud = |gain: f32, muted: bool| VoiceParams {
            gain,
            muted,
            cleanup: false,
        };
        let voice = sine(200.0, 0.5, 48_000, 1.0);
        assert!((peak(&voice, loud(1.0, false)) - 0.5).abs() < 0.01);
        assert!((peak(&voice, loud(3.0, false)) - 1.5).abs() < 0.03);
        assert_eq!(peak(&voice, loud(3.0, true)), 0.0);
        let noise = fan(-30.0, 1.0, 1);
        assert!(peak(&noise, CLEAN) < 0.2 * peak(&noise, PLAIN));
    }

    #[test]
    fn one_broken_sample_does_no_harm() {
        let voice = talking(4.0);
        for params in [PLAIN, CLEAN] {
            let run_with_sample = |sample: f32| {
                let mut mic = voice.clone();
                mic[60_000] = sample;
                run(&mic, 48_000, params)
            };
            let healthy = run_with_sample(0.0);
            for broken in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                assert!(run_with_sample(broken) == healthy, "{broken}");
            }
            // These are numbers, but the clean-up would never recover from them either.
            for broken in [f32::MAX, f32::MIN, 1e20] {
                let out = run_with_sample(broken);
                assert!(out.iter().all(|sample| sample.abs() < 10.0), "{broken}");
                let change = rms_db(&out[96_000..]) - rms_db(&healthy[96_000..]);
                assert!(change.abs() < 1.0, "{broken}: {change} dB");
            }
        }
    }

    #[test]
    fn it_is_silent_until_20_ms_are_waiting() {
        for wanted in [1, 480, 1_000, 2_048] {
            let (mut chain, mut reader) = voice_pair(48_000);
            let start = Instant::now();
            let mut reads = 0;
            for n in 0..100 {
                let at = start + Duration::from_millis(10 * n);
                chain.push(&[0.1; 480], PLAIN, at);
                let before = reader.waiting();
                let mut out = vec![9.0; wanted];
                reader.read(&mut out, at);
                if before < 960 + wanted {
                    assert!(out.iter().all(|sample| *sample == 0.0));
                    assert_eq!(reader.waiting(), before);
                    reads += 1;
                } else {
                    assert!((480..=960).contains(&reader.waiting()));
                    break;
                }
            }
            assert!((3..=8).contains(&reads), "{reads} reads of {wanted}");
        }
    }

    #[test]
    fn it_settles_at_the_same_level_with_every_mic() {
        let devices = [
            (48_000, 480, 480),
            (44_100, 441, 480),
            (16_000, 160, 480),
            (48_000, 1_056, 480),
            (44_100, 441, 1_056),
        ];
        for sizes in devices {
            for drift in [0.9997, 1.0, 1.0003] {
                let mut level = 0.0;
                simulate(sizes, drift, 90.0, |_, reader, _| level = reader.average);
                // 48 frames too many make the voice 100 ppm shorter.
                let wanted = 960.0 + ((drift - 1.0) * 480_000.0) as f32;
                assert!(
                    (level - wanted).abs() < 24.0,
                    "{level} at {sizes:?}, {drift}"
                );
            }
        }
    }

    #[test]
    fn packets_at_uneven_times_barely_change_the_speed() {
        // Every packet and every read is up to 8 ms late, as with a busy PC.
        let mut random = random(1);
        let mut late = move || random().abs() * 0.008;
        let (mut chain, mut reader) = voice_pair(48_000);
        let start = Instant::now();
        let at = |n: usize, late: f32| start + Duration::from_secs_f32(n as f32 * 0.01 + late);
        let (mut pushes, mut reads) = (0, 0);
        let (mut mic, mut cable) = (at(0, late()), at(0, 0.003 + late()));
        while reads < 6_000 {
            if mic <= cable {
                chain.push(&[0.1; 480], PLAIN, mic);
                pushes += 1;
                mic = at(pushes, late());
            } else {
                reader.read(&mut [0.0; 480], cable);
                reads += 1;
                cable = at(reads, 0.003 + late());
                // 48 frames are worth 0.01% of the speed.
                let average = reader.average;
                assert!(reads < 3_000 || (average - 960.0).abs() < 96.0, "{average}");
            }
        }
    }

    #[test]
    fn devices_with_other_sizes_never_run_it_dry() {
        let devices = [
            (48_000, 480, 960),
            (48_000, 1_056, 480),
            (48_000, 480, 1_056),
            (44_100, 441, 2_048),
            (44_100, 970, 448),
            (16_000, 160, 480),
            (48_000, 128, 128),
            (48_000, 2_048, 480),
            (48_000, 2_048, 2_048),
        ];
        for sizes in devices {
            for drift in [0.9998, 1.0002] {
                let mut started = false;
                simulate(sizes, drift, 60.0, |out, reader, at| {
                    if reader.flowing && !started {
                        // At a start there is enough until the mic's next packet, and 10 ms more.
                        let level = reader.level(0, at);
                        assert!((715..1_250).contains(&level), "{level} with {sizes:?}");
                    }
                    let heard = out.iter().all(|sample| (sample - 0.1).abs() < 1e-3);
                    assert!(heard || !started, "{sizes:?} at {drift}");
                    started |= heard;
                    assert!(!started || reader.waiting() < 3_000);
                });
                assert!(started);
            }
        }
    }

    #[test]
    fn sizes_that_change_all_the_time_lose_nothing() {
        const FRAMES: usize = 480_000;
        for seed in 1..=3 {
            let mut random = random(seed);
            let mut size = || 1 + (random().abs() * 2_047.99) as usize;
            let stamps = Stamps::new(FRAMES + 4_096);
            let (mut chain, mut reader) = voice_pair(48_000);
            let start = Instant::now();
            let mut pushed = 0;
            let mut heard = Vec::new();
            while pushed < FRAMES {
                let wanted = size();
                let at = |frame: usize| start + Duration::from_secs_f64(frame as f64 / 48_000.0);
                while reader.waiting() < 960 + wanted {
                    let packet = stamps.packet(pushed, size());
                    pushed += packet.len();
                    chain.push(&packet, PLAIN, at(pushed));
                }
                let mut out = vec![9.0; wanted];
                reader.read(&mut out, at(pushed));
                heard.extend(out);
            }
            // Silence at the start, and then every frame once and in its order.
            let from = heard.iter().position(|sample| *sample > 0.19).unwrap();
            assert!(from < 10_000);
            let frames: Vec<f64> = heard[from..]
                .iter()
                .map(|sample| stamps.frame(*sample).unwrap())
                .collect();
            assert!(frames[0] < 480.0, "starts with frame {}", frames[0]);
            for pair in frames[480..].windows(2) {
                let step = pair[1] - pair[0];
                assert!((0.5..1.5).contains(&step), "{pair:?} with seed {seed}");
            }
            assert!(frames[frames.len() - 1] > (pushed - 8_192) as f64);
        }
    }

    /// The cable reads `after` milliseconds after each of the mic's 10 ms packets, but for `away`
    /// packets it doesn't read at all. Returns how much time lies between the mic and the cable
    /// before that, and then for every frame that comes out in the next `packets`, in frames.
    fn delays_around_a_stall(away: usize, after: usize, packets: usize) -> (f64, Vec<f64>) {
        let packets = 100 + away + packets;
        let stamps = Stamps::new(packets * 480);
        let (mut chain, mut reader) = voice_pair(48_000);
        let start = Instant::now();
        let mut delays = Vec::new();
        for n in 0..packets {
            let at = start + Duration::from_millis(10 * n as u64);
            chain.push(&stamps.packet(n * 480, 480), PLAIN, at);
            assert!(chain.mic.len() < 1_000);
            if !(100..100 + away).contains(&n) {
                let out = next_block(&mut reader, at + Duration::from_millis(after as u64));
                // The mic heard the first frame of a packet 10 ms before the packet came.
                let frames = out.iter().zip((n + 1) * 480 + after * 48..);
                delays.extend(frames.filter_map(|(sample, now)| {
                    let frame = stamps.frame(*sample)?;
                    Some((n, now as f64 - frame))
                }));
            }
        }
        let usual = delays.iter().rfind(|(n, _)| *n < 100).unwrap().1;
        let later = delays.iter().filter(|(n, _)| *n >= 100 + away);
        (usual, later.map(|(_, delay)| *delay).collect())
    }

    #[test]
    fn no_old_voice_comes_out_after_the_cable_was_away() {
        for away in [3, 4, 5, 20, 90, 110, 1_000, 6_000] {
            let (usual, delays) = delays_around_a_stall(away, 0, 300);
            let old = delays.iter().filter(|delay| **delay - usual > 480.0);
            let old = old.count();
            assert!(old <= 960, "{old} old frames after {away} packets");
            let last = delays[delays.len() - 1] - usual;
            assert!(delays.len() > 100_000 && last.abs() < 480.0, "{last}");
        }
    }

    #[test]
    fn the_voice_is_never_more_than_80_ms_late() {
        for away in 0..=6 {
            for after in 0..10 {
                let (_, delays) = delays_around_a_stall(away, after, 5);
                // In the seam after a skip, the samples don't say when they were recorded.
                let latest = delays[SEAM..].iter().fold(0.0, |a: f64, b| a.max(*b)) / 48.0;
                let when = format!("after {away} packets, {after} ms after each");
                assert!((40.0..80.0).contains(&latest), "{latest} ms {when}");
            }
        }
    }

    #[test]
    fn a_short_stall_loses_nothing() {
        // Less than what makes the reader skip: the voice is a bit late, and then catches up.
        let (usual, delays) = delays_around_a_stall(2, 0, 1_500);
        assert!((900.0..1_020.0).contains(&(delays[480] - usual)));
        let steps = delays[480..].windows(2).map(|pair| pair[1] - pair[0]);
        assert!(steps.fold(0.0, |most: f64, step| most.max(step.abs())) < 0.5);
        assert!((delays[delays.len() - 1] - usual).abs() < 300.0);
    }

    #[test]
    fn a_mic_that_stops_and_comes_back_never_clicks() {
        for away in [1, 2, 3, 4, 5, 20, 1_000] {
            // The sound goes on while the mic is away, so what comes next doesn't follow on.
            let sound = sine(97.0, 0.5, 48_000, (400 + away) as f32 / 100.0);
            for params in [PLAIN, CLEAN] {
                let there = |n: usize| !(200..200 + away).contains(&n);
                let out = run_with_holes(&sound, params, |n| there(n).then_some(n));
                let step = largest_step(&out);
                assert!(step < 0.02, "{step} after {away} packets");
                if away >= 5 {
                    let quiet = &out[204 * 480..(200 + away) * 480];
                    assert!(quiet.iter().all(|sample| *sample == 0.0));
                }
                let back = &out[(250 + away) * 480..];
                assert!(params.cleanup || rms_db(back) > -10.0);
            }
        }
    }

    #[test]
    fn a_hole_never_clicks_wherever_it_is() {
        // One to three packets are lost every 300 ms, each time at another point of the wave.
        for late in [0, 2] {
            // So many packets before the hole only come when it begins, all together.
            let comes = |n: usize| {
                let (hole, place) = (n / 30, n % 30);
                if (20..=20 + hole % 3).contains(&place) {
                    None
                } else if (20 - late..20).contains(&place) {
                    Some(hole * 30 + 20)
                } else {
                    Some(n)
                }
            };
            // The wave's own steps are 0.015.
            let tone = run_with_holes(&sine(223.0, 0.5, 48_000, 30.0), PLAIN, comes);
            let step = largest_step(&tone);
            assert!(step < 0.02, "{step} with {late} late packets");
            assert!(rms_db(&tone[48_000..]) > -12.0);

            // A voice hides steps like its own. Hardly any of the 100 holes leaves a larger one.
            let voice = talking(30.0);
            let own = largest_step(&voice);
            let out = run_with_holes(&voice, PLAIN, comes);
            let steps = out.windows(2).map(|pair| (pair[1] - pair[0]).abs());
            let larger = steps.filter(|step| *step > 1.1 * own).count();
            assert!(larger <= 3, "{larger} with {late} late packets");
        }
    }

    /// What the chain makes of a sound that comes in packets of this size, every fifth one
    /// 20 ms late.
    fn chain_alone(sound: &[f32], size: usize) -> Vec<f32> {
        let (mut chain, mut reader) = voice_pair(48_000);
        let start = Instant::now();
        let mut out = Vec::new();
        for (n, packet) in sound.chunks(size).enumerate() {
            let late = if n % 5 == 4 { 960 } else { 0 };
            let at = Duration::from_secs_f64((n * size + late) as f64 / 48_000.0);
            chain.push(packet, PLAIN, start + at);
            out.extend(reader.voice.read_chunk(reader.waiting()).unwrap());
        }
        out
    }

    #[test]
    fn a_packet_that_is_only_late_stays_as_it_is() {
        // Some mics send nothing but zeros in a pause. Here every packet of 480 begins with 5 ms
        // of noise, and in the second half every one ends with it.
        let noise = white_noise(-30.0, 0.9).into_iter().enumerate();
        let there = |n: usize| (n / 240 + n / 21_600).is_multiple_of(2);
        let with_pauses = noise.map(|(n, sample)| if there(n) { sample } else { 0.0 });
        let sounds = [
            talking(0.9),
            sine(220.0, 0.5, 48_000, 0.9),
            fan(-30.0, 0.9, 1),
            white_noise(-30.0, 0.9),
            with_pauses.collect(),
        ];
        for (n, sound) in sounds.iter().enumerate() {
            let in_one_piece = chain_alone(sound, sound.len());
            assert!(in_one_piece.len() > 40_000);
            for size in [128, 441, 480, 1_056] {
                let same = chain_alone(sound, size) == in_one_piece;
                assert!(same, "sound {n} in packets of {size}");
            }
        }
    }

    #[test]
    fn after_a_hole_only_5_ms_are_changed() {
        let sound = sine(223.0, 0.5, 48_000, 0.9);
        let with_a_hole = [&sound[..19_200], &sound[19_680..]].concat();
        // In one piece, the jump stays as it is.
        let in_one_piece = chain_alone(&with_a_hole, with_a_hole.len());
        // Short packets end while the seam still goes on.
        for size in [48, 128, 480] {
            let out = chain_alone(&with_a_hole, size);
            let changed = |n: &usize| out[*n] != in_one_piece[*n];
            let first = (0..out.len()).find(changed).unwrap();
            let last = (0..out.len()).rfind(changed).unwrap();
            // The converter spreads it by its 128 samples.
            assert!(last - first < SEAM + 128, "{first} to {last} with {size}");
        }
    }

    #[test]
    fn the_first_packet_fades_in() {
        // Noise hides its own start, but the clean-up removes a hum better if it isn't sudden.
        let out = chain_alone(&white_noise(-30.0, 0.1), 480);
        let start = out.iter().position(|sample| *sample != 0.0).unwrap();
        // The converter's filter begins 64 samples before the sound.
        let first = rms_db(&out[start..start + 120]);
        assert!(first < -45.0, "{first}");
    }

    #[test]
    fn both_sides_may_stop_in_any_order() {
        // Stretches of 10 ms to 1.2 s, often short ones, in which the mic, the cable, both or
        // none is there. In the last five seconds both are.
        let sound = sine(97.0, 0.5, 48_000, 120.0);
        for seed in 1..=4 {
            let mut random = random(seed);
            let mut below = |limit: f32| (random().abs() * limit) as usize;
            let (mut chain, mut reader) = voice_pair(48_000);
            let start = Instant::now();
            let (mut mic, mut cable, mut left) = (true, true, 0);
            let mut out = Vec::new();
            for (n, packet) in sound.chunks(480).enumerate() {
                if left == 0 {
                    left = 1 + below(12.0).pow(2);
                    (mic, cable) = (below(3.0) > 0, below(3.0) > 0);
                }
                left -= 1;
                let at = start + Duration::from_millis(10 * n as u64);
                if mic || n >= 11_500 {
                    chain.push(packet, PLAIN, at);
                }
                if cable || n >= 11_500 {
                    out.extend(next_block(&mut reader, at));
                }
            }
            let step = largest_step(&out);
            assert!(step < 0.02, "{step} with seed {seed}");
            assert!(rms_db(&out[out.len() - 48_000..]) > -10.0);
            // Whatever came before, too much is on its way out by now.
            assert!(reader.waiting() <= 1_920);
        }
    }

    #[test]
    fn both_sides_work_at_the_same_time_on_two_threads() {
        let (mut chain, mut reader) = voice_pair(48_000);
        std::thread::scope(|threads| {
            threads.spawn(move || {
                for _ in 0..5_000 {
                    chain.push(&[0.1; 480], PLAIN, Instant::now());
                }
            });
            let mut out = [9.0; 700];
            for n in 0..20_000 {
                let out = &mut out[..1 + n % 700];
                reader.read(out, Instant::now());
                assert!(out.iter().all(|sample| (-0.01..0.11).contains(sample)));
            }
        });
    }
}

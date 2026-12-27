//! The long test of what friends hear: do voice and sounds get through the cable without a click,
//! and does the voice's buffer stay steady? `cargo run --release --example soak -- --minutes 60`.
//!
//! It runs the real engine. The mic opens as usual but is only a clock: a tone takes the place of
//! what it hears. A pad loops the same tone. What comes out of the cable is only looked at, and
//! nothing is kept. The headphones stay closed. Each minute also says how long the cable's
//! callback was away at the most, to tell a call that came late from a fault of the cable.
//!
//! No other program may use CABLE Output meanwhile, or its listeners get to hear the tone.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{DeviceId, ErrorKind, HostId, SampleFormat, Stream};
use hound::{WavSpec, WavWriter};
use rtrb::{Consumer, RingBuffer};
use soundboard::audio::{Engine, EngineOptions, Frame, RATE, list};
use soundboard::library::{Pad, PadId};
use soundboard::log;
use std::env;
use std::error::Error;
use std::f64::consts::TAU;
use std::ops::RangeInclusive;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The tone that the engine puts in the mic's place. The pad has the same one.
const TONE_HZ: f64 = 1_009.0;
const TONE_LEVEL: f64 = 0.25;
/// How loud both are together, left and right added up. It depends on how their waves meet.
const LEVELS: RangeInclusive<f32> = 0.18..=0.48;
/// -50 dBFS. A sample further than this from where the tone would go on is a click.
const LIMIT: f32 = 0.003_162_278;
/// Bad samples closer together than this are one click, in seconds.
const ONE_CLICK: f64 = 0.005;
/// What the buffer may have, in ms.
const BUFFER: RangeInclusive<f32> = 10.0..=45.0;

/// Nothing counts before this is over. By itself, the cable sometimes drops out once soon after
/// a recording starts.
const SETTLING: Duration = Duration::from_secs(10);
/// How long the voice may take to begin, and the recording to go on.
const PATIENCE: Duration = Duration::from_secs(10);
/// Much shorter than the time between two calls of the cable's callback, so that hardly any level
/// of the buffer is missed, and a late call shows within about 2 ms.
const PAUSE: Duration = Duration::from_millis(1);

fn main() -> ExitCode {
    let faults = soak().unwrap_or_else(|error| vec![error.to_string()]);
    for fault in &faults {
        println!("FAIL: {fault}");
    }
    if !faults.is_empty() {
        return ExitCode::FAILURE;
    }
    println!("PASS");
    ExitCode::SUCCESS
}

/// Returns every reason why it isn't a pass.
fn soak() -> Result<Vec<String>, Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let minutes: Option<u32> = match &args[..] {
        [flag, minutes] if flag == "--minutes" => minutes.parse().ok(),
        _ => None,
    };
    let Some(minutes) = minutes.filter(|minutes| *minutes > 0) else {
        return Err("Usage: cargo run --release --example soak -- --minutes <number>".into());
    };

    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/soak");
    log::start(&folder);
    let pad = tone_pad(&folder)?;
    let cable = list().cable.ok_or("The cable isn't there")?;
    let (_recording, ear) = record(&cable.recording)?;
    let engine = Engine::start(EngineOptions {
        sounds_dir: folder.clone(),
        mic: None,
        headphones: None,
        last_real_mic: None,
        tone_instead_of_mic: true,
        no_headphones: true,
        window: true,
    });
    engine.shared().cleanup.store(false, Ordering::Relaxed); // it would take the tone for noise
    let loaded = engine.put_pad(&pad);
    loaded.map_err(|error| format!("The pad's sound is {error:?}"))?;
    println!("The log is in {}", folder.display());

    let mut test = Test {
        engine,
        ear,
        buffer: NOTHING,
        longest_wait: 0,
        is_whole: true,
    };
    test.run(minutes, pad.id)
}

/// The pad with the tone. One second of it fits together with the next one. The right channel is
/// a quarter of a wave ahead, so one of the two is always steep, and a lost sample can't hide at
/// the top of the wave.
fn tone_pad(folder: &Path) -> Result<Pad, hound::Error> {
    let file = "tone.wav";
    let spec = WavSpec {
        channels: 2,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = WavWriter::create(folder.join(file), spec)?;
    for frame in 0..RATE {
        let turns = f64::from(frame) * TONE_HZ / f64::from(RATE);
        for turns in [turns, turns + 0.25] {
            let sample = TONE_LEVEL * (turns.fract() * TAU).sin();
            writer.write_sample((sample * 32_768.0).round() as i16)?;
        }
    }
    writer.finalize()?;
    Ok(Pad {
        id: PadId(1),
        volume: 100,
        end: RATE,
        frames: RATE,
        looped: true,
        file: file.into(),
        ..Pad::default()
    })
}

/// Records from the end of the cable that other apps would use.
fn record(id: &str) -> Result<(Stream, Ear), Box<dyn Error>> {
    let device = cpal::default_host().device_by_id(&DeviceId::new(HostId::Wasapi, id));
    let device = device.ok_or("CABLE Output isn't there")?;
    let format = device.default_input_config()?;
    let channels = usize::from(format.channels());
    if channels < 2 || format.sample_format() != SampleFormat::F32 {
        return Err("The test needs CABLE Output in stereo and as f32".into());
    }

    let rate = f64::from(format.sample_rate());
    // The callback only passes the frames on. There's room for 10 seconds.
    let (mut heard, frames) = RingBuffer::new(10 * rate as usize);
    let (report, errors) = mpsc::channel();
    let hear = move |samples: &[f32], _: &_| {
        for frame in samples.chunks_exact(channels) {
            let _ = heard.push([frame[0], frame[1]]);
        }
    };
    let on_error = move |error| {
        let _ = report.send(error);
    };
    let stream = device.build_input_stream(format.config(), hear, on_error, None)?;
    stream.play()?;
    let ear = Ear {
        frames,
        errors,
        rate,
        predict: (2.0 * (TAU * TONE_HZ / rate).cos()) as f32,
        before: [[0.0; 2]; 2],
        count: 0,
        last: Instant::now(),
        power: 0.0,
        levels: NOTHING,
        clicks: Vec::new(),
        holes: 0,
    };
    Ok((stream, ear))
}

/// The lowest and the highest of no numbers.
const NOTHING: (f32, f32) = (f32::INFINITY, 0.0);

fn take_in((lowest, highest): &mut (f32, f32), number: f32) {
    *lowest = lowest.min(number);
    *highest = highest.max(number);
}

/// Checks the tone that comes out of the cable.
struct Ear {
    frames: Consumer<Frame>,
    errors: mpsc::Receiver<cpal::Error>,
    rate: f64,
    /// A sine goes on with this times the last sample, minus the one before that.
    predict: f32,
    before: [Frame; 2],
    /// The frames heard so far, and when the last ones came.
    count: u64,
    last: Instant,
    /// Smoothed over about 20 ms.
    power: f32,
    levels: (f32, f32),
    /// When there was one, in seconds of the recording.
    clicks: Vec<f64>,
    /// What Windows itself says it lost of the recording. That's no fault of the engine.
    holes: usize,
}

impl Ear {
    /// Takes in what has come since the last time. Fails if the recording is over.
    fn listen(&mut self) -> Result<(), String> {
        for error in self.errors.try_iter() {
            match error.kind() {
                ErrorKind::Xrun => self.holes += 1,
                ErrorKind::RealtimeDenied => {}
                _ => return Err(format!("The recording broke off: {error}")),
            }
        }
        if self.frames.slots() == self.frames.buffer().capacity() {
            return Err("This test was too slow to look at all of the tone".into());
        }
        while let Ok(frame) = self.frames.pop() {
            self.hear(frame);
            self.last = Instant::now();
        }
        if self.last.elapsed() > PATIENCE {
            return Err("Nothing comes out of the cable any more".into());
        }
        Ok(())
    }

    fn hear(&mut self, frame: Frame) {
        let at = self.count as f64 / self.rate;
        self.count += 1;
        let [one, two] = self.before;
        let error = |side: usize| (frame[side] - (self.predict * one[side] - two[side])).abs();
        let is_bad = error(0).max(error(1)) > LIMIT;
        if is_bad && self.clicks.last().is_none_or(|last| at - last > ONE_CLICK) {
            self.clicks.push(at);
        }
        self.before = [frame, one];

        let power = frame[0] * frame[0] + frame[1] * frame[1];
        self.power += (power - self.power) * 0.001;
        take_in(&mut self.levels, self.power.sqrt());
    }
}

struct Test {
    engine: Engine,
    ear: Ear,
    /// The lowest and the highest level of the voice's buffer, in ms.
    buffer: (f32, f32),
    /// The longest time seen since the last call of the cable's callback, in ms.
    longest_wait: u64,
    /// Every look has found the voice flowing and the pad playing.
    is_whole: bool,
}

impl Test {
    fn run(&mut self, minutes: u32, pad: PadId) -> Result<Vec<String>, Box<dyn Error>> {
        let start = Instant::now();
        while !self.engine.status().voice_flowing {
            if start.elapsed() > PATIENCE {
                return Err(format!("No voice gets through: {:?}", self.engine.status()).into());
            }
            self.ear.listen()?;
            thread::sleep(PAUSE);
        }
        self.engine.press(pad);
        let mic = self.engine.status().mic.ok_or("The mic is gone")?;
        println!("The mic, only as a clock: {}", mic.name);

        let start = Instant::now() + SETTLING;
        self.watch(start)?;
        let (clicks, holes) = (self.ear.clicks.len(), self.ear.holes);
        println!("Before the test, not counted: {clicks} clicks");
        self.ear.clicks.clear();
        self.ear.levels = NOTHING;
        self.is_whole = true;

        let begin = self.ear.count as f64 / self.ear.rate;
        let mut buffer = NOTHING;
        for minute in 1..=minutes {
            let before = self.ear.clicks.len();
            self.buffer = NOTHING;
            self.longest_wait = 0;
            self.watch(start + minute * Duration::from_secs(60))?;
            let clicks = self.ear.clicks.len() - before;
            let (lowest, highest) = self.buffer;
            let wait = self.longest_wait;
            println!(
                "Minute {minute}: {clicks} clicks, buffer {lowest:.1} to {highest:.1} ms, \
                 at most {wait} ms without a call of the cable"
            );
            take_in(&mut buffer, lowest);
            take_in(&mut buffer, highest);
        }

        let (quietest, loudest) = self.ear.levels;
        println!("Level: {quietest:.3} to {loudest:.3}");
        println!("Holes in the recording: {}", self.ear.holes - holes);
        for at in self.ear.clicks.iter().take(20) {
            println!("A click after {:.3} s", at - begin);
        }
        let mut faults = Vec::new();
        if !self.ear.clicks.is_empty() {
            faults.push(format!("{} clicks", self.ear.clicks.len()));
        }
        if !BUFFER.contains(&buffer.0) || !BUFFER.contains(&buffer.1) {
            faults.push(format!(
                "The buffer had {:.1} to {:.1} ms",
                buffer.0, buffer.1
            ));
        }
        if !self.is_whole {
            faults.push("The voice or the pad was gone for a while".into());
        }
        if !LEVELS.contains(&quietest) || !LEVELS.contains(&loudest) {
            faults.push("The tone was too quiet, too loud or gone".into());
        }
        Ok(faults)
    }

    fn watch(&mut self, until: Instant) -> Result<(), String> {
        while Instant::now() < until {
            self.ear.listen()?;
            let shared = self.engine.shared();
            let frames = shared.voice_buffer.load(Ordering::Relaxed);
            take_in(&mut self.buffer, frames as f32 * 1_000.0 / RATE as f32);
            let wait = shared.cable_played.ms_ago(Instant::now());
            self.longest_wait = self.longest_wait.max(wait);
            self.is_whole &= self.engine.status().voice_flowing;
            self.is_whole &= !self.engine.playing().is_empty();
            thread::sleep(PAUSE);
        }
        Ok(())
    }
}

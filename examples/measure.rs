//! How fast a hotkey is heard, and how much memory the sounds take. Nothing can be heard, and
//! the mic stays closed. It has two uses:
//!
//! `cargo run --release --example measure` gives a silent click the hotkey F24 and sends that key
//! itself. It takes the time until the pad plays: 100 times at random moments, then 10 times
//! with everything closed before the press. The outputs open for this.
//!
//! `cargo run --release --example measure -- pads <number>` loads that many pads of 5 seconds and
//! prints the private memory of the process before and after. Nothing opens for this.

use hound::{WavSpec, WavWriter};
use soundboard::audio::{Engine, EngineOptions, RATE};
use soundboard::hotkeys::{HotkeyAction, Hotkeys};
use soundboard::library::{Pad, PadId};
use std::env;
use std::error::Error;
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, SendInput, VK_CONTROL, VK_F24, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

const PRESSES: usize = 100;
const AFTER_SILENCE: usize = 10;
/// What the 95th of 100 presses has to stay under.
const GOAL: Duration = Duration::from_millis(50);
/// A press that isn't seen for this long is lost.
const LOST: Duration = Duration::from_secs(1);
const LOOK_EVERY: Duration = Duration::from_micros(200);
/// A new engine needs a moment until it takes presses, with everything closed.
const SETTLING: Duration = Duration::from_secs(1);

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let done = match &args[..] {
        [] => speed(),
        [word, number] if word == "pads" => match number.parse() {
            Ok(number) => memory(number).map(|()| true),
            Err(error) => Err(error.into()),
        },
        _ => Err("Usage: cargo run --release --example measure [-- pads <number>]".into()),
    };
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Whether it's a pass.
fn speed() -> Result<bool, Box<dyn Error>> {
    let folder = tempfile::tempdir()?;
    // A tenth of a second of silence, at volume 0 too.
    let click = pad(folder.path(), RATE / 10)?;
    let mut random = Random(0x5EED);

    let (engine, hotkeys) = start(folder.path(), &click)?;
    press(&engine, click.id)?; // opens the outputs, and doesn't count
    let mut times = Vec::new();
    for _ in 0..PRESSES {
        thread::sleep(Duration::from_millis(300 + random.below(401)));
        times.push(press(&engine, click.id)?);
    }
    stop(engine, hotkeys)?;
    let (seen, lost) = sorted(times);
    let pass = lost == 0 && seen[94] < GOAL; // with none lost there are 100
    println!("{PRESSES} presses of the hotkey, {lost} lost");
    if let (Some(middle), Some(slowest)) = (seen.get(seen.len() / 2), seen.last()) {
        println!("Middle: {}", ms(*middle));
        if let Some(most) = seen.get(94) {
            println!("95th of 100: {}", ms(*most));
        }
        println!("Slowest: {}", ms(*slowest));
    }
    println!("{} against {}", verdict(pass), ms(GOAL));

    let mut times = Vec::new();
    for _ in 0..AFTER_SILENCE {
        let (engine, hotkeys) = start(folder.path(), &click)?;
        times.push(press(&engine, click.id)?);
        stop(engine, hotkeys)?;
    }
    let first = times[0].map_or("lost".into(), ms);
    let (seen, lost_after_silence) = sorted(times);
    println!("{AFTER_SILENCE} presses with everything closed, {lost_after_silence} lost");
    println!("The first: {first}");
    if let Some(slowest) = seen.last() {
        println!("The slowest: {}", ms(*slowest));
    }
    Ok(pass && lost_after_silence == 0)
}

/// The times that were seen, the fastest first, and how many presses were lost.
fn sorted(times: Vec<Option<Duration>>) -> (Vec<Duration>, usize) {
    let all = times.len();
    let mut seen: Vec<_> = times.into_iter().flatten().collect();
    seen.sort();
    let lost = all - seen.len();
    (seen, lost)
}

fn ms(time: Duration) -> String {
    format!("{:.1} ms", time.as_secs_f64() * 1_000.0)
}

fn verdict(pass: bool) -> &'static str {
    if pass { "PASS" } else { "FAIL" }
}

/// An engine without a window: nothing opens before a press, and a press never opens the mic.
fn engine(folder: &Path) -> Engine {
    Engine::start(EngineOptions {
        sounds_dir: folder.into(),
        mic: None,
        headphones: None,
        last_real_mic: None,
        tone_instead_of_mic: false,
        no_headphones: false,
        window: false,
    })
}

/// An engine with the click on the hotkey F24.
fn start(folder: &Path, click: &Pad) -> Result<(Engine, Hotkeys), Box<dyn Error>> {
    let engine = engine(folder);
    engine.shared().soundboard.set(0.0);
    let loaded = engine.put_pad(click);
    loaded.map_err(|error| format!("The click is {error:?}"))?;
    let pressed = engine.clone();
    let hotkeys = Hotkeys::start(move |action| {
        if let HotkeyAction::Pad(id) = action {
            pressed.press(id);
        }
    });
    let problems = hotkeys.set(vec![(HotkeyAction::Pad(click.id), "F24".into())]);
    if !problems.is_empty() {
        return Err(format!("F24 can't be the hotkey: {problems:?}").into());
    }
    thread::sleep(SETTLING);
    Ok((engine, hotkeys))
}

fn stop(engine: Engine, hotkeys: Hotkeys) -> Result<(), Box<dyn Error>> {
    let mic = engine.status().mic;
    drop(hotkeys);
    engine.shutdown();
    match mic {
        Some(mic) => Err(format!("The mic was opened, which must not happen: {}", mic.name).into()),
        None => Ok(()),
    }
}

/// Sends F24 and takes the time until the pad plays. `None` if the press was lost.
fn press(engine: &Engine, pad: PadId) -> Result<Option<Duration>, Box<dyn Error>> {
    // With Alt or Win held down it would be another key, which isn't ours. Shift or Ctrl would
    // leave it ours, but every press that is timed should be F24 by itself.
    let held = [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN];
    while held
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(key.0.into()) } < 0)
    {
        thread::sleep(Duration::from_millis(10));
    }

    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_F24,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let down_and_up = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    let started = Instant::now();
    let sent = unsafe { SendInput(&down_and_up, size_of::<INPUT>() as i32) };
    if sent != 2 {
        return Err("Windows didn't take the key".into());
    }
    loop {
        if engine.playing().iter().any(|playing| playing.pad == pad) {
            return Ok(Some(started.elapsed()));
        }
        if started.elapsed() > LOST {
            return Ok(None);
        }
        thread::sleep(LOOK_EVERY);
    }
}

/// A silent pad of so many frames, in stereo like most sounds that get imported.
fn pad(folder: &Path, frames: u32) -> Result<Pad, hound::Error> {
    let file = "silence.wav";
    let spec = WavSpec {
        channels: 2,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = WavWriter::create(folder.join(file), spec)?;
    for _ in 0..frames * 2 {
        writer.write_sample(0_i16)?;
    }
    writer.finalize()?;
    Ok(Pad {
        id: PadId(1),
        volume: 0,
        end: frames,
        frames,
        file: file.into(),
        ..Pad::default()
    })
}

/// Loads that many pads. They share one file, but each has its sound in memory for itself, as
/// pads with files of their own would.
fn memory(number: u64) -> Result<(), Box<dyn Error>> {
    let folder = tempfile::tempdir()?;
    let sound = pad(folder.path(), 5 * RATE)?;
    let engine = engine(folder.path());
    thread::sleep(SETTLING);
    let before = private_memory()?;
    for id in 1..=number {
        let pad = Pad {
            id: PadId(id),
            ..sound.clone()
        };
        let loaded = engine.put_pad(&pad);
        loaded.map_err(|error| format!("A pad's sound is {error:?}"))?;
    }
    let after = private_memory()?;
    engine.shutdown();
    println!("Private memory before the pads: {before:.1} MB");
    println!("With {number} pads of 5 seconds: {after:.1} MB");
    Ok(())
}

/// In MB of 1024 * 1024 bytes.
fn private_memory() -> windows::core::Result<f64> {
    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let memory_of = (&raw mut memory).cast::<PROCESS_MEMORY_COUNTERS>();
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), memory_of, size) }?;
    Ok(memory.PrivateUsage as f64 / (1024.0 * 1024.0))
}

/// Xorshift. The pauses only have to be uneven, and the same in every run.
struct Random(u64);

impl Random {
    /// From 0 to one less than `limit`.
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

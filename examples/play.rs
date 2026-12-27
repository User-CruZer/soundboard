//! Loops a sound for 20 seconds through the real engine, and prints the output in use now and
//! whenever that changes: `cargo run --example play -- <file> [--silent]`. The sound also goes
//! into the cable. The engine opens the mic as well, but it stays muted.

use soundboard::audio::{Engine, EngineOptions};
use soundboard::library::{Pad, PadColor, PadId};
use soundboard::sound::import;
use std::env;
use std::error::Error;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

const LENGTH: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    match play() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn play() -> Result<(), Box<dyn Error>> {
    let args = env::args_os().skip(1);
    let (silent, files): (Vec<_>, Vec<_>) = args.partition(|arg| arg == "--silent");
    let [file] = &files[..] else {
        return Err("Usage: cargo run --example play -- <file> [--silent]".into());
    };
    let folder = tempfile::tempdir()?;
    let id = PadId::new();
    let sound = import(Path::new(file), folder.path(), id)?;
    let mut pad = Pad {
        looped: true,
        ..sound.into_pad(id, PadColor::default())
    };

    let started = Instant::now();
    let engine = Engine::start(EngineOptions {
        sounds_dir: folder.path().into(),
        mic: None,
        headphones: None,
        last_real_mic: None,
        tone_instead_of_mic: false,
        no_headphones: false,
        window: true,
    });
    engine.shared().muted.store(true, Ordering::Relaxed);
    if !silent.is_empty() {
        pad.volume = 0;
        engine.shared().soundboard.set(0.0);
    }
    engine
        .put_pad(&pad)
        .map_err(|error| format!("The copy is {error:?}"))?;

    let mut pressed = false;
    let mut shown = None;
    while started.elapsed() < LENGTH {
        let output = engine.status().headphones;
        // A press only counts once an output is open.
        if output.is_some() && !pressed {
            engine.press(id);
            pressed = true;
        }
        let name = output.map_or("no output".into(), |output| output.name);
        if shown.as_ref() != Some(&name) {
            println!("{:6.2} s  {name}", started.elapsed().as_secs_f32());
            shown = Some(name);
        }
        thread::sleep(Duration::from_millis(10));
    }
    engine.shutdown();
    Ok(())
}

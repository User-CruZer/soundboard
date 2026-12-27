//! Writes the sounds that come with the soundboard as WAV files, each as loud as its pad plays it
//! at full volume: `cargo run --example starters -- <folder>`. If its peaks don't fit into the
//! file like that, all of the sound is quieter.

use hound::{WavReader, WavWriter};
use soundboard::audio::pad_gain;
use soundboard::library::{Pad, PadId};
use soundboard::sound::{import_samples, starter_sounds};
use std::env;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    match write_starters() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn write_starters() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [folder] = &args[..] else {
        return Err("Usage: cargo run --example starters -- <folder>".into());
    };
    let folder = Path::new(folder);
    fs::create_dir_all(folder)?;
    let copies = tempfile::tempdir()?;
    for starter in starter_sounds() {
        let id = PadId::new();
        let sound = import_samples(starter.name, &starter.samples, copies.path(), id)?;
        let pad = Pad {
            volume: 100,
            ..sound.into_pad(id, starter.color)
        };

        let mut copy = WavReader::open(copies.path().join(&pad.file))?;
        let samples: Vec<i16> = copy.samples().collect::<Result<_, _>>()?;
        let peak = samples.iter().map(|sample| sample.unsigned_abs()).max();
        let most = f32::from(i16::MAX) / f32::from(peak.unwrap_or(1));
        let gain = pad_gain(&pad).min(most);

        let file = folder.join(format!("{}.wav", starter.name));
        let mut wav = WavWriter::create(file, copy.spec())?;
        for sample in samples {
            wav.write_sample((gain * f32::from(sample)).round() as i16)?;
        }
        wav.finalize()?;
    }
    Ok(())
}

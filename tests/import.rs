//! Adding sound files, from the file on disk to the app's own copy.

use soundboard::library::{PadColor, PadId, PressAgain};
use soundboard::sound::{ImportedSound, Reader, auto_gain_db, import, import_samples, readers_for};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// An imported sound and the folder its copy is in.
struct Added {
    dir: TempDir,
    sound: ImportedSound,
}

fn add(path: &Path) -> Added {
    let dir = tempfile::tempdir().unwrap();
    let sound = import(path, dir.path(), PadId(7)).unwrap_or_else(|e| panic!("{e}"));
    Added { dir, sound }
}

/// The samples of the copy, between -1 and 1.
fn samples(added: &Added) -> (u16, Vec<f32>) {
    let mut reader = hound::WavReader::open(added.dir.path().join(&added.sound.file)).unwrap();
    let channels = reader.spec().channels;
    let samples = reader
        .samples::<i16>()
        .map(|s| f32::from(s.unwrap()) / 32768.0)
        .collect();
    (channels, samples)
}

/// The level of one output channel after `auto_gain_db`, in dB.
fn heard(added: &Added) -> f32 {
    let (channels, samples) = samples(added);
    let left: Vec<f32> = samples.iter().step_by(channels.into()).copied().collect();
    let mean = left.iter().map(|s| s * s).sum::<f32>() / left.len() as f32;
    10.0 * mean.log10() + added.sound.auto_gain_db
}

/// A WAV made of the given mono samples, the same in every channel.
fn write_wav(path: &Path, rate: u32, channels: u16, mono: &[f32]) {
    let spec = hound::WavSpec {
        channels,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for sample in mono {
        for _ in 0..channels {
            writer.write_sample((sample * 32767.0) as i16).unwrap();
        }
    }
    writer.finalize().unwrap();
}

fn sine(rate: u32, frames: usize, dbfs: f32) -> Vec<f32> {
    let peak = 10f32.powf(dbfs / 20.0);
    (0..frames)
        .map(|i| peak * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin())
        .collect()
}

/// Imports a WAV with the given name, made on the spot.
fn add_wav(name: &str, rate: u32, channels: u16, mono: &[f32]) -> Added {
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join(name);
    write_wav(&path, rate, channels, mono);
    add(&path)
}

fn import_tone(dbfs: f32) -> Added {
    add_wav("tone.wav", 48_000, 2, &sine(48_000, 48_000, dbfs))
}

#[test]
fn every_promised_format_becomes_a_48k_copy() {
    for name in [
        "tone.wav",
        "tone.mp3",
        "tone.ogg",
        "tone.flac",
        "tone.m4a",
        "tone.mp4",
        "phone.wav",
        "surround.wav",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let sound =
            import(&fixture(name), dir.path(), PadId(7)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            (47_000..=52_000).contains(&sound.frames),
            "{name}: {}",
            sound.frames
        );
        assert_eq!(sound.wave.len(), 28);
        let reader = hound::WavReader::open(dir.path().join(&sound.file)).unwrap();
        let spec = reader.spec();
        assert_eq!(
            (spec.sample_rate, spec.bits_per_sample),
            (48_000, 16),
            "{name}"
        );
        assert!(spec.channels <= 2, "{name}");
        assert_eq!(reader.duration(), sound.frames, "{name}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{name}");
    }
}

#[test]
fn opus_imports_or_explains() {
    let dir = tempfile::tempdir().unwrap();
    match import(&fixture("tone.opus"), dir.path(), PadId(7)) {
        Ok(sound) => {
            println!("tone.opus imports: {} frames", sound.frames);
            assert!(
                (47_000..=52_000).contains(&sound.frames),
                "{}",
                sound.frames
            );
        }
        Err(e) => {
            println!("tone.opus: {e}");
            assert_eq!(
                e.to_string(),
                "\"tone.opus\" is in a format the soundboard can't read. Saving it as MP3 first usually helps."
            );
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }
}

#[test]
fn phone_videos_go_to_windows_first() {
    for name in ["a.mp4", "a.M4A", "a.m4v", "a.aac", "a.mov", "a.3gp"] {
        assert_eq!(
            readers_for(name.as_ref()),
            [Reader::Windows, Reader::Symphonia]
        );
    }
    for name in ["a.mp3", "a.wav", "a.ogg", "a.flac", "a.opus", "a"] {
        assert_eq!(
            readers_for(name.as_ref()),
            [Reader::Symphonia, Reader::Windows]
        );
    }
}

#[test]
fn a_file_that_cannot_be_read_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let broken = source.path().join("broken.mp3");
    std::fs::write(&broken, b"this is not music").unwrap();
    assert_eq!(
        import(&broken, dir.path(), PadId(7))
            .unwrap_err()
            .to_string(),
        "\"broken.mp3\" is in a format the soundboard can't read. Saving it as MP3 first usually helps."
    );
    assert_eq!(
        import(&fixture("no-sound.mp4"), dir.path(), PadId(8))
            .unwrap_err()
            .to_string(),
        "\"no-sound.mp4\" has no sound in it."
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn empty_and_missing_files_add_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let error = |path: &Path| import(path, dir.path(), PadId(7)).unwrap_err().to_string();

    let empty = source.path().join("empty.mp4");
    std::fs::write(&empty, b"").unwrap();
    assert!(
        error(&empty).starts_with("\"empty.mp4\" "),
        "{}",
        error(&empty)
    );

    let header_only = source.path().join("header.wav");
    write_wav(&header_only, 44_100, 2, &[]);
    assert_eq!(error(&header_only), "\"header.wav\" has no sound in it.");

    assert_eq!(
        error(&source.path().join("gone.mp3")),
        "\"gone.mp3\" can't be opened."
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_copy_that_cannot_be_written_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    // A folder where the part file should go.
    std::fs::create_dir(dir.path().join("tone-7.wav.part")).unwrap();
    assert_eq!(
        import(&fixture("tone.wav"), dir.path(), PadId(7))
            .unwrap_err()
            .to_string(),
        "\"tone.wav\" couldn't be saved. Is the disk full?"
    );
    assert!(!dir.path().join("tone-7.wav").exists());
}

#[test]
fn a_copy_that_cannot_take_its_name_leaves_no_part_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("tone-7.wav/in the way")).unwrap();
    assert!(import(&fixture("tone.wav"), dir.path(), PadId(7)).is_err());
    assert!(!dir.path().join("tone-7.wav.part").exists());
}

#[test]
fn start_and_end_are_complete() {
    let mut mono = vec![0.0; 22_050]; // 0.5 seconds at 44.1 kHz
    let burst = sine(44_100, 441, -3.0);
    mono[..441].copy_from_slice(&burst);
    mono[22_050 - 441..].copy_from_slice(&burst);
    let added = add_wav("bursts.wav", 44_100, 1, &mono);

    assert_eq!(added.sound.frames, 24_000);
    let (_, out) = samples(&added);
    let first = out.iter().position(|s| s.abs() > 0.2).unwrap();
    let last = out.iter().rposition(|s| s.abs() > 0.2).unwrap();
    assert!(first < 240, "first loud frame: {first}");
    assert!(last >= 24_000 - 240, "last loud frame: {last}");
    // Each burst is still 10 ms long, so nothing was cut off it.
    assert!(out[336..480].iter().any(|s| s.abs() > 0.5));
    assert!(out[23_520..23_664].iter().any(|s| s.abs() > 0.5));
    assert!(out[960..23_040].iter().all(|s| s.abs() < 0.01));
}

#[test]
fn an_mp3_loses_its_filler_silence() {
    assert_eq!(add(&fixture("tone.mp3")).sound.frames, 48_000);
}

#[test]
fn a_few_samples_are_enough() {
    let added = add_wav("tick.wav", 44_100, 1, &[0.5, -0.5, 0.5]);
    assert_eq!(added.sound.frames, 3);
    assert_eq!(added.sound.wave.len(), 28);
    assert_eq!(added.sound.wave.iter().max(), Some(&255));
}

#[test]
fn the_waveform_follows_the_loudness() {
    let mut mono = sine(48_000, 48_000, -20.0);
    mono.extend(sine(48_000, 48_000, -6.0));
    let wave = add_wav("steps.wav", 48_000, 1, &mono).sound.wave;
    assert!(
        wave[..14].iter().all(|&bar| (45..=55).contains(&bar)),
        "{wave:?}"
    );
    assert!(wave[14..].iter().all(|&bar| bar >= 250), "{wave:?}");
}

#[test]
fn names_are_short_and_never_empty() {
    let tone = sine(48_000, 4_800, -12.0);

    let emoji = add_wav(&format!("{}.wav", "🎉".repeat(30)), 48_000, 1, &tone);
    assert_eq!(emoji.sound.name, "🎉".repeat(24));
    assert_eq!(emoji.sound.file, format!("{}-7.wav", "🎉".repeat(24)));

    let spaced = add_wav("  spaced out  .wav", 48_000, 1, &tone);
    assert_eq!(spaced.sound.name, "spaced out");

    let blank = add_wav("   .wav", 48_000, 1, &tone);
    assert_eq!(
        (blank.sound.name.as_str(), blank.sound.file.as_str()),
        ("Sound", "Sound-7.wav")
    );
}

#[test]
fn windows_reads_names_with_odd_characters() {
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join("100% #1 🎉 naïve.m4a");
    std::fs::copy(fixture("tone.m4a"), &path).unwrap();
    assert!(add(&path).sound.frames > 47_000);
}

#[test]
fn several_files_can_be_added_at_the_same_time() {
    std::thread::scope(|scope| {
        for name in ["tone.m4a", "tone.mp4", "tone.m4a", "tone.mp4", "tone.mp3"] {
            scope.spawn(move || add(&fixture(name)));
        }
    });
}

#[test]
fn a_new_pad_plays_the_whole_sound() {
    let sound = add(&fixture("tone.wav")).sound;
    let (frames, wave) = (sound.frames, sound.wave.clone());
    let pad = sound.into_pad(PadId(7), PadColor::Sky);
    assert_eq!(
        (pad.id, pad.color, pad.name.as_str(), pad.file.as_str()),
        (PadId(7), PadColor::Sky, "tone", "tone-7.wav")
    );
    assert_eq!((pad.start, pad.end, pad.frames), (0, frames, frames));
    assert_eq!(pad.wave, wave);
    assert_eq!(
        (pad.press_again, pad.looped),
        (PressAgain::StartOver, false)
    );
}

#[test]
fn a_sound_made_in_code_is_copied_like_a_file() {
    let dir = tempfile::tempdir().unwrap();
    // Not a whole number of anything.
    let tone = sine(48_000, 30_001, -20.0);
    let sound = import_samples("Air horn", &tone, dir.path(), PadId(7)).unwrap();
    assert_eq!(
        (sound.name.as_str(), sound.file.as_str()),
        ("Air horn", "Air horn-7.wav")
    );
    assert_eq!((sound.frames, sound.wave.len()), (30_001, 28));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    let mut reader = hound::WavReader::open(dir.path().join(&sound.file)).unwrap();
    let spec = reader.spec();
    assert_eq!(
        (spec.channels, spec.sample_rate, spec.bits_per_sample),
        (1, 48_000, 16)
    );
    let copy: Vec<i16> = reader.samples().map(Result::unwrap).collect();
    let exact = tone.iter().map(|sample| (sample * 32_768.0).round() as i16);
    assert!(copy.iter().copied().eq(exact), "the frames are others");

    // On both sides, as a pad plays it.
    let gain = 10f32.powf(sound.auto_gain_db / 20.0);
    let both: Vec<f32> = copy
        .iter()
        .flat_map(|&sample| [f32::from(sample) / 32_768.0 * gain; 2])
        .collect();
    let mut meter = ebur128::EbuR128::new(2, 48_000, ebur128::Mode::I).unwrap();
    meter.add_frames_f32(&both).unwrap();
    let loudness = meter.loudness_global().unwrap();
    assert!((loudness + 14.0).abs() < 0.1, "{loudness} LUFS");

    let gone = dir.path().join("no such folder");
    let error = import_samples("Air horn", &tone, &gone, PadId(8)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "\"Air horn\" couldn't be saved. Is the disk full?"
    );
}

#[test]
fn everything_ends_up_equally_loud() {
    assert!((heard(&import_tone(-3.0)) - heard(&import_tone(-24.0))).abs() < 1.0);
    assert!((heard(&add(&fixture("phone.wav"))) - heard(&add(&fixture("tone.wav")))).abs() < 1.0);
}

#[test]
fn odd_sounds_get_a_sane_level() {
    assert_eq!(auto_gain_db(f64::NEG_INFINITY, f32::NEG_INFINITY), 0.0); // silent file
    assert_eq!(auto_gain_db(f64::NEG_INFINITY, -20.0), 6.0); // shorter than 0.4 s, so only RMS exists
    assert_eq!(
        (auto_gain_db(-60.0, -60.0), auto_gain_db(12.0, 0.0)),
        (18.0, -24.0)
    );
    assert_eq!(
        add_wav("quiet.wav", 48_000, 2, &[0.0; 48_000])
            .sound
            .auto_gain_db,
        0.0
    );
}

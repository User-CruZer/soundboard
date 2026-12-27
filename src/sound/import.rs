//! Adding a file, or a sound that was made in code: it is copied into the sounds folder as a
//! 48 kHz, 16-bit WAV with at most two channels. A file is copied block by block, so a long one
//! never sits in memory.

use super::decode::{DecodeError, Sink, SourceFormat, decode};
use super::loudness::Meter;
use crate::library::{Pad, PadColor, PadId};
use hound::{SampleFormat, WavSpec, WavWriter};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;
/// Frames in 10 ms.
const SLICE: u32 = RATE / 100;
const BARS: usize = 28;
const NAME_LENGTH: usize = 24;
/// Frames given to the resampler at a time.
const CHUNK: usize = 1024;
/// The sizes in a WAV file are 32-bit, and its header takes some of that.
const MOST_DATA_BYTES: u64 = u32::MAX as u64 - 36;

#[derive(Debug)]
pub struct ImportedSound {
    pub name: String,
    /// File name in the sounds folder.
    pub file: String,
    /// At 48 kHz.
    pub frames: u32,
    /// 28 bars.
    pub wave: Vec<u8>,
    pub auto_gain_db: f32,
}

impl ImportedSound {
    /// A pad that plays the whole sound.
    pub fn into_pad(self, id: PadId, color: PadColor) -> Pad {
        Pad {
            id,
            name: self.name,
            color,
            end: self.frames,
            frames: self.frames,
            file: self.file,
            wave: self.wave,
            auto_gain_db: self.auto_gain_db,
            ..Pad::default()
        }
    }
}

/// Why a sound wasn't added. Each holds its name, or its file's, and reads as a text for the user.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("\"{0}\" can't be opened.")]
    CantOpen(String),
    #[error("\"{0}\" has no sound in it.")]
    NoSound(String),
    #[error(
        "\"{0}\" is in a format the soundboard can't read. Saving it as MP3 first usually helps."
    )]
    Unsupported(String),
    #[error("\"{0}\" is damaged and can't be read.")]
    Damaged(String),
    #[error("\"{0}\" couldn't be saved. Is the disk full?")]
    CantSave(String),
    #[error("\"{0}\" is too long to add.")]
    TooLong(String),
}

/// Why the copy couldn't be made, as opposed to the original not being readable.
enum CopyError {
    Write,
    TooLong,
}

/// Turns any failure while writing the copy into `CopyError::Write`.
fn write<T, E>(result: Result<T, E>) -> Result<T, CopyError> {
    result.map_err(|_| CopyError::Write)
}

/// Deletes the unfinished copy, however the import ends.
struct PartFile(PathBuf);

impl Drop for PartFile {
    fn drop(&mut self) {
        // After a finished import it has been renamed and there is nothing here.
        let _ = fs::remove_file(&self.0);
    }
}

/// Copies the sound of `path` into `sounds_dir`.
pub fn import(path: &Path, sounds_dir: &Path, id: PadId) -> Result<ImportedSound, ImportError> {
    let source = path.file_name().unwrap_or_default().to_string_lossy();
    copy_into(sounds_dir, id, pad_name(path), &source, |sink| {
        decode(path, sink)
    })
}

/// Copies a sound that was made in code, mono and at 48 kHz.
pub fn import_samples(
    name: &str,
    samples: &[f32],
    sounds_dir: &Path,
    id: PadId,
) -> Result<ImportedSound, ImportError> {
    let format = SourceFormat {
        rate: RATE,
        channels: 1,
    };
    copy_into(sounds_dir, id, name.to_string(), name, |sink| {
        sink(format, samples).map_err(DecodeError::Io)
    })
}

/// Copies what `read` hands to its sink. `source` is what an error calls it.
fn copy_into(
    sounds_dir: &Path,
    id: PadId,
    name: String,
    source: &str,
    read: impl FnOnce(&mut Sink) -> Result<(), DecodeError>,
) -> Result<ImportedSound, ImportError> {
    let source = || source.to_string();
    let file = format!("{name}-{:x}.wav", id.0);
    let part = PartFile(sounds_dir.join(format!("{file}.part")));
    // Declared after `part`, so that the file is closed before it is deleted.
    let mut copy: Option<NewCopy> = None;
    let mut copy_error = None;

    let all_read = read(&mut |format, samples| {
        let added = match &mut copy {
            Some(copy) => copy.add(format, samples),
            None => NewCopy::create(&part.0, format)
                .and_then(|new| copy.insert(new).add(format, samples)),
        };
        added.map_err(|error| {
            copy_error = Some(error);
            io::Error::other("the copy couldn't be written")
        })
    });

    let copy_failed = |error| match error {
        CopyError::Write => ImportError::CantSave(source()),
        CopyError::TooLong => ImportError::TooLong(source()),
    };
    if let Some(error) = copy_error {
        return Err(copy_failed(error));
    }
    all_read.map_err(|error| match error {
        DecodeError::NoSound => ImportError::NoSound(source()),
        DecodeError::Unsupported => ImportError::Unsupported(source()),
        DecodeError::Damaged => ImportError::Damaged(source()),
        DecodeError::Io(_) => ImportError::CantOpen(source()),
    })?;
    let Some(copy) = copy else {
        return Err(ImportError::NoSound(source()));
    };

    let (frames, wave, auto_gain_db) = copy.finish().map_err(copy_failed)?;
    keep(&part.0, &sounds_dir.join(&file)).map_err(|_| ImportError::CantSave(source()))?;
    Ok(ImportedSound {
        name,
        file,
        frames,
        wave,
        auto_gain_db,
    })
}

/// Gives the finished copy its name. It's all on the disk before that. Otherwise the library
/// could be there after a power cut, and the sound be nothing but zeros.
fn keep(part: &Path, name: &Path) -> io::Result<()> {
    // Windows only does this for someone who may write.
    OpenOptions::new().write(true).open(part)?.sync_all()?;
    fs::rename(part, name)
}

/// The file's name without its ending, cut short.
fn pad_name(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let short: String = stem.trim().chars().take(NAME_LENGTH).collect();
    match short.trim_end() {
        "" => "Sound".to_string(),
        name => name.to_string(),
    }
}

/// The copy while it is being made.
struct NewCopy {
    out: Output,
    /// Missing while the source is at 48 kHz already.
    resampler: Option<Resample>,
    rate: u32,
    /// The latest block with the copy's channels.
    mixed: Vec<f32>,
}

impl NewCopy {
    fn create(part: &Path, format: SourceFormat) -> Result<Self, CopyError> {
        Ok(Self {
            out: Output::create(part, format.channels.min(2))?,
            resampler: None,
            rate: RATE,
            mixed: Vec::new(),
        })
    }

    fn add(&mut self, format: SourceFormat, samples: &[f32]) -> Result<(), CopyError> {
        // The rate can change in the middle of a file.
        if format.rate != self.rate {
            self.flush()?;
            if format.rate != RATE {
                self.resampler = Some(Resample::new(format.rate, self.out.channels)?);
            }
            self.rate = format.rate;
        }
        mix_down(
            samples,
            format.channels.into(),
            self.out.channels.into(),
            &mut self.mixed,
        );
        match &mut self.resampler {
            Some(resampler) => resampler.add(&self.mixed, &mut self.out),
            None => self.out.add(&mut self.mixed),
        }
    }

    /// Gets out what the resampler still holds.
    fn flush(&mut self) -> Result<(), CopyError> {
        match self.resampler.take() {
            Some(resampler) => resampler.finish(&mut self.out),
            None => Ok(()),
        }
    }

    /// The length in frames, the waveform and the gain.
    fn finish(mut self) -> Result<(u32, Vec<u8>, f32), CopyError> {
        self.flush()?;
        self.out.finish()
    }
}

/// Puts the block into `to` channels. Sources with more than two are in the usual order:
/// left, right, centre, bass, then the ones at the sides and back.
fn mix_down(samples: &[f32], from: usize, to: usize, mixed: &mut Vec<f32>) {
    mixed.clear();
    for frame in samples.chunks_exact(from) {
        match (from, to) {
            (1, _) => mixed.extend(std::iter::repeat_n(frame[0], to)),
            (_, 1) => mixed.push(frame.iter().sum::<f32>() / from as f32),
            (2, _) => mixed.extend_from_slice(frame),
            _ => {
                // With three or five channels, and from six on, the third is the centre.
                let centre = if from == 4 { 0.0 } else { 0.707 * frame[2] };
                // From six on, the fourth is the bass, which is left out.
                let rest = match from {
                    3 => &[][..],
                    4 => &frame[2..],
                    5 => &frame[3..],
                    _ => &frame[4..],
                };
                let mut sides = [frame[0] + centre, frame[1] + centre];
                for (number, sample) in rest.iter().enumerate() {
                    sides[number % 2] += 0.707 * sample;
                }
                // As much as each side can have added up, so nothing clips.
                let most = 1.0
                    + if from == 4 { 0.0 } else { 0.707 }
                    + 0.707 * rest.len().div_ceil(2) as f32;
                mixed.extend(sides.map(|side| side / most));
            }
        }
    }
}

/// Changes a sound to 48 kHz, keeping its start and end where they are.
struct Resample {
    inner: Async<f32>,
    rate: u32,
    channels: usize,
    waiting: Vec<f32>,
    block: Vec<f32>,
    /// Frames of the resampler's own delay still to be left out.
    delay: usize,
    taken: u64,
    given: u64,
}

impl Resample {
    fn new(rate: u32, channels: u16) -> Result<Self, CopyError> {
        let parameters = SincInterpolationParameters::new(128, WindowFunction::BlackmanHarris2)
            .oversampling_factor(256)
            .interpolation(SincInterpolationType::Linear);
        let channels = usize::from(channels);
        let inner = write(Async::<f32>::new_sinc(
            f64::from(RATE) / f64::from(rate),
            1.0,
            &parameters,
            CHUNK,
            channels,
            FixedAsync::Input,
        ))?;
        Ok(Self {
            delay: inner.output_delay(),
            block: vec![0.0; inner.output_frames_max() * channels],
            inner,
            rate,
            channels,
            waiting: Vec::new(),
            taken: 0,
            given: 0,
        })
    }

    fn add(&mut self, samples: &[f32], out: &mut Output) -> Result<(), CopyError> {
        self.taken += (samples.len() / self.channels) as u64;
        self.waiting.extend_from_slice(samples);
        let mut used = 0;
        loop {
            let need = self.inner.input_frames_next() * self.channels;
            if self.waiting.len() - used < need {
                break;
            }
            self.step(used, u64::MAX, out)?;
            used += need;
        }
        self.waiting.drain(..used);
        Ok(())
    }

    /// Feeds silence until everything that was put in has come out.
    fn finish(mut self, out: &mut Output) -> Result<(), CopyError> {
        let rate = u64::from(self.rate);
        let expected = (self.taken * u64::from(RATE) + rate / 2) / rate;
        while self.given < expected {
            let need = self.inner.input_frames_next() * self.channels;
            self.waiting.resize(need, 0.0);
            self.step(0, expected, out)?;
            self.waiting.clear();
        }
        Ok(())
    }

    /// Resamples one chunk that starts at `from`, giving out no more than `most` frames in all.
    fn step(&mut self, from: usize, most: u64, out: &mut Output) -> Result<(), CopyError> {
        let frames = self.inner.input_frames_next();
        let input = &self.waiting[from..from + frames * self.channels];
        let input = write(InterleavedSlice::new(input, self.channels, frames))?;
        let room = self.block.len() / self.channels;
        let mut output = write(InterleavedSlice::new_mut(
            &mut self.block,
            self.channels,
            room,
        ))?;
        let (_, made) = write(self.inner.process_into_buffer(&input, &mut output, None))?;

        let skip = self.delay.min(made);
        self.delay -= skip;
        let keep = ((made - skip) as u64).min(most - self.given);
        self.given += keep;
        let start = skip * self.channels;
        out.add(&mut self.block[start..start + keep as usize * self.channels])
    }
}

/// The WAV file, and what is measured about the sound on its way there.
struct Output {
    wav: WavWriter<BufWriter<File>>,
    channels: u16,
    meter: Meter,
    frames: u32,
    /// The loudest sample of each full 10 ms.
    peaks: Vec<f32>,
    peak: f32,
}

impl Output {
    fn create(part: &Path, channels: u16) -> Result<Self, CopyError> {
        let spec = WavSpec {
            channels,
            sample_rate: RATE,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        Ok(Self {
            wav: write(WavWriter::create(part, spec))?,
            channels,
            meter: write(Meter::new(channels))?,
            frames: 0,
            peaks: Vec::new(),
            peak: 0.0,
        })
    }

    /// Takes a 48 kHz block with the copy's channels.
    fn add(&mut self, block: &mut [f32]) -> Result<(), CopyError> {
        let channels = usize::from(self.channels);
        let frames = (block.len() / channels) as u64;
        check_room(u64::from(self.frames) + frames, self.channels)?;
        for sample in block.iter_mut() {
            // A float file can hold anything.
            *sample = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        write(self.meter.add(block))?;
        for frame in block.chunks_exact(channels) {
            for &sample in frame {
                self.peak = self.peak.max(sample.abs());
                // `as` stops at the largest value, so 1.0 doesn't wrap around.
                write(self.wav.write_sample((sample * 32768.0).round() as i16))?;
            }
            self.frames += 1;
            if self.frames.is_multiple_of(SLICE) {
                self.peaks.push(std::mem::take(&mut self.peak));
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(u32, Vec<u8>, f32), CopyError> {
        if !self.frames.is_multiple_of(SLICE) {
            self.peaks.push(self.peak);
        }
        let gain = self.meter.auto_gain_db();
        write(self.wav.finalize())?;
        Ok((self.frames, bars(&self.peaks), gain))
    }
}

/// Refuses a copy that would be too big for a WAV file.
fn check_room(frames: u64, channels: u16) -> Result<(), CopyError> {
    if frames * u64::from(channels) * 2 > MOST_DATA_BYTES {
        return Err(CopyError::TooLong);
    }
    Ok(())
}

/// Each bar is the loudest peak in its 28th of the sound. The highest bar is 255.
fn bars(peaks: &[f32]) -> Vec<u8> {
    let loudest = peaks.iter().copied().fold(0.0, f32::max);
    if loudest == 0.0 {
        return vec![0; BARS];
    }
    (0..BARS)
        .map(|bar| {
            // A sound shorter than 28 peaks shows some of them more than once.
            let from = bar * peaks.len() / BARS;
            let to = ((bar + 1) * peaks.len() / BARS).max(from + 1);
            let peak = peaks[from..to].iter().copied().fold(0.0, f32::max);
            (peak / loudest * 255.0).round() as u8
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_stops_where_a_wav_file_is_full() {
        let most = MOST_DATA_BYTES / 4;
        assert!(check_room(most, 2).is_ok());
        assert!(matches!(check_room(most + 1, 2), Err(CopyError::TooLong)));
    }
}

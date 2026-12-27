//! Reading the sound out of a sound or video file.

use super::windows_decoder;
use std::fs::File;
use std::io::{self, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    Symphonia,
    Windows,
}

/// The second is tried when the first fails before any sound came out. If both fail, the first
/// one's error counts.
pub fn readers_for(path: &Path) -> [Reader; 2] {
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    match extension.to_str() {
        Some("mp4" | "m4a" | "m4v" | "aac" | "mov" | "3gp") => [Reader::Windows, Reader::Symphonia],
        _ => [Reader::Symphonia, Reader::Windows],
    }
}

/// What the samples that come with it are like. It can change in the middle of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceFormat {
    pub rate: u32,
    pub channels: u16,
}

#[derive(Debug)]
pub enum DecodeError {
    NoSound,
    Unsupported,
    Damaged,
    Io(io::Error),
}

pub(super) type Sink<'a> = dyn FnMut(SourceFormat, &[f32]) -> io::Result<()> + 'a;

/// Reads the whole file and hands its sound to `sink` block by block, channels interleaved.
/// An error from `sink` comes back as `DecodeError::Io`.
pub fn decode(path: &Path, sink: &mut Sink) -> Result<(), DecodeError> {
    // Windows doesn't say clearly that a file can't be opened, so that is found out here.
    File::open(path)
        .and_then(|mut file| file.read(&mut [0]))
        .map_err(DecodeError::Io)?;

    let mut came_out = false;
    let mut first_error = None;
    for reader in readers_for(path) {
        let mut checked = |format: SourceFormat, samples: &[f32]| {
            if samples.is_empty() {
                return Ok(());
            }
            came_out = true;
            sink(format, samples)
        };
        let result = guarded(|| match reader {
            Reader::Symphonia => read_with_symphonia(path, &mut checked),
            Reader::Windows => windows_decoder::read(path, &mut checked),
        });
        match result {
            Ok(()) if came_out => return Ok(()),
            Err(error) if came_out => return Err(error),
            result => {
                first_error.get_or_insert(result.err().unwrap_or(DecodeError::NoSound));
            }
        }
    }
    Err(first_error.unwrap_or(DecodeError::NoSound))
}

/// The decoders may panic on a strange file. That only means the file is damaged.
fn guarded(read: impl FnOnce() -> Result<(), DecodeError>) -> Result<(), DecodeError> {
    catch_unwind(AssertUnwindSafe(read)).unwrap_or(Err(DecodeError::Damaged))
}

/// Refuses formats no real file has, before they can do harm further on.
pub(super) fn emit(
    sink: &mut Sink,
    format: SourceFormat,
    samples: &[f32],
) -> Result<(), DecodeError> {
    if !(1_000..=768_000).contains(&format.rate) || !(1..=64).contains(&format.channels) {
        return Err(DecodeError::Damaged);
    }
    sink(format, samples).map_err(DecodeError::Io)
}

fn symphonia_error(error: Error) -> DecodeError {
    match error {
        // A file that ends too soon, not a disk that fails.
        Error::IoError(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            DecodeError::Damaged
        }
        Error::IoError(error) => DecodeError::Io(error),
        Error::Unsupported(_) => DecodeError::Unsupported,
        _ => DecodeError::Damaged,
    }
}

fn read_with_symphonia(path: &Path, sink: &mut Sink) -> Result<(), DecodeError> {
    let file = File::open(path).map_err(DecodeError::Io)?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        hint.with_extension(extension);
    }
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|error| match symphonia_error(error) {
            // So short or so strange that no format was recognised.
            DecodeError::Damaged => DecodeError::Unsupported,
            other => other,
        })?;

    let mut samples = Vec::new();
    let mut came_out = false;
    let mut skipped = false;
    // Some files are several streams one after the other. Each needs its own decoder.
    'streams: loop {
        let track = format
            .default_track(TrackType::Audio)
            .ok_or(DecodeError::NoSound)?;
        let track_id = track.id;
        let parameters = track
            .codec_params
            .as_ref()
            .and_then(|parameters| parameters.audio())
            .ok_or(DecodeError::Unsupported)?;
        // The default options cut off the filler silence that MP3 and others add.
        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(parameters, &AudioDecoderOptions::default())
            .map_err(symphonia_error)?;

        loop {
            let packet = match format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => break 'streams,
                Err(Error::ResetRequired) => continue 'streams,
                // A file that was cut short plays as far as it goes.
                Err(Error::IoError(error))
                    if came_out && error.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    break 'streams;
                }
                Err(error) => return Err(symphonia_error(error)),
            };
            if packet.track_id != track_id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(audio) => {
                    let source = SourceFormat {
                        rate: audio.spec().rate(),
                        channels: u16::try_from(audio.spec().channels().count()).unwrap_or(0),
                    };
                    samples.resize(audio.samples_interleaved(), 0.0f32);
                    audio.copy_to_slice_interleaved(&mut samples);
                    if !samples.is_empty() {
                        came_out = true;
                        emit(sink, source, &samples)?;
                    }
                }
                // One bad packet is left out.
                Err(Error::DecodeError(_) | Error::IoError(_)) => skipped = true,
                Err(Error::ResetRequired) => decoder.reset(),
                Err(error) => return Err(symphonia_error(error)),
            }
        }
    }
    if skipped && !came_out {
        return Err(DecodeError::Damaged);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crash_inside_a_decoder_is_only_a_bad_file() {
        assert!(matches!(
            guarded(|| panic!("bad frame")),
            Err(DecodeError::Damaged)
        ));
    }
}

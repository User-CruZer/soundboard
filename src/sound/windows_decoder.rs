//! Reading a file with Windows' own decoders, through a Media Foundation source reader.

use super::decode::{DecodeError, Sink, SourceFormat, emit};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::slice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::PCWSTR;

/// COM on this thread, for as long as this lives.
struct Com {
    started: bool,
}

impl Com {
    fn start() -> Self {
        // It only fails when the thread already uses COM another way. Media Foundation works
        // with that too, and then there is nothing of ours to stop.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            started: result.is_ok(),
        }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.started {
            unsafe { CoUninitialize() };
        }
    }
}

/// Media Foundation, for as long as this lives. Windows counts the starts, so several threads
/// can each have their own.
struct MediaFoundation;

impl MediaFoundation {
    fn start() -> Result<Self, DecodeError> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|_| DecodeError::Unsupported)?;
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

const FIRST_SOUND: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

fn failed(error: windows::core::Error) -> DecodeError {
    match error.code() {
        MF_E_INVALIDSTREAMNUMBER => DecodeError::NoSound,
        MF_E_UNSUPPORTED_BYTESTREAM_TYPE | MF_E_TOPO_CODEC_NOT_FOUND => DecodeError::Unsupported,
        _ => DecodeError::Damaged,
    }
}

/// Asks for the sound as `f32` samples, whatever is in the file.
fn ask_for_floats(reader: &IMFSourceReader) -> windows::core::Result<()> {
    unsafe {
        let wanted = MFCreateMediaType()?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        reader.SetCurrentMediaType(FIRST_SOUND, None, &wanted)
    }
}

/// What the samples are like that the reader hands out now.
fn current_format(reader: &IMFSourceReader) -> Result<SourceFormat, DecodeError> {
    unsafe {
        let current = reader.GetCurrentMediaType(FIRST_SOUND).map_err(failed)?;
        if current.GetGUID(&MF_MT_SUBTYPE).map_err(failed)? != MFAudioFormat_Float {
            return Err(DecodeError::Unsupported);
        }
        let rate = current
            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .map_err(failed)?;
        let channels = current
            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
            .map_err(failed)?;
        Ok(SourceFormat {
            rate,
            channels: u16::try_from(channels).unwrap_or(0),
        })
    }
}

/// Puts the sample's `f32` values into `samples`.
fn copy_out(sample: &IMFSample, samples: &mut Vec<f32>) -> windows::core::Result<()> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut start = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut start, None, Some(&mut length))?;
        samples.clear();
        if length > 0 {
            // SAFETY: the locked buffer holds `length` bytes until it is unlocked.
            let bytes = slice::from_raw_parts(start, length as usize);
            let (values, _) = bytes.as_chunks::<4>();
            samples.extend(values.iter().map(|value| f32::from_le_bytes(*value)));
        }
        buffer.Unlock()
    }
}

/// Reads the first sound track of the file.
pub(super) fn read(path: &Path, sink: &mut Sink) -> Result<(), DecodeError> {
    // Dropped in reverse order: the reader first, then Media Foundation, then COM.
    let _com = Com::start();
    let _media_foundation = MediaFoundation::start()?;

    let full = std::path::absolute(path).map_err(DecodeError::Io)?;
    let wide: Vec<u16> = full.as_os_str().encode_wide().chain([0]).collect();
    let reader =
        unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None) }.map_err(failed)?;
    unsafe {
        reader
            .SetStreamSelection(ALL_STREAMS, false)
            .map_err(failed)?;
        reader
            .SetStreamSelection(FIRST_SOUND, true)
            .map_err(failed)?;
    }
    // A sound Windows has no decoder for is refused here.
    ask_for_floats(&reader).map_err(|error| match failed(error) {
        DecodeError::NoSound => DecodeError::NoSound,
        _ => DecodeError::Unsupported,
    })?;
    let mut format = current_format(&reader)?;

    let mut samples = Vec::new();
    loop {
        let mut flags = 0;
        let mut sample = None;
        unsafe {
            reader.ReadSample(
                FIRST_SOUND,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            )
        }
        .map_err(failed)?;
        let has = |flag: MF_SOURCE_READER_FLAG| flags & flag.0 as u32 != 0;
        if has(MF_SOURCE_READERF_ERROR) {
            return Err(DecodeError::Damaged);
        }
        // HE-AAC, for one, only says its real rate once it is being read.
        if has(MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED) {
            ask_for_floats(&reader).map_err(failed)?;
        }
        if has(MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED)
            || has(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED)
        {
            format = current_format(&reader)?;
        }
        if let Some(sample) = sample {
            copy_out(&sample, &mut samples).map_err(failed)?;
            emit(sink, format, &samples)?;
        }
        if has(MF_SOURCE_READERF_ENDOFSTREAM) {
            return Ok(());
        }
    }
}

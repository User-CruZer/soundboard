//! Making the sound: the engine, the devices, what the audio callbacks run and the values they
//! share with the rest.

mod clips;
mod devices;
mod disk;
mod engine;
mod limiter;
mod mixer;
mod needs;
mod shared;
mod supervisor;
mod voice;

pub use clips::ClipError;
pub use devices::{
    Cable, Choice, DeviceInfo, DeviceList, DeviceWatcher, choose, list, pick_mic, watch,
};
pub(crate) use engine::BOUNCE;
#[cfg(test)]
pub(crate) use engine::tests::{
    Ears, engine_with_ears, engine_without_a_window, engine_without_devices,
};
pub use engine::{
    AudioStatus, CableCallback, Engine, EngineOptions, HeadphonesCallback, InUse, VoicePlug,
    VoiceSocket, voice_socket,
};
pub use limiter::Limiter;
pub use mixer::{MixCommand, Mixer, PressAction, Source, press_action};
pub use shared::{AtomicF32, LastTime, Peak, PlayBoard, Playing, Shared};
pub(crate) use supervisor::FIRST_PACKET;
pub use supervisor::{Format, MicCallback, Samples, flowing, start_voice};
pub use voice::{VoiceChain, VoiceParams, VoiceReader, voice_pair};

use crate::library::Pad;

/// Everything is mixed at this many frames a second.
pub const RATE: u32 = 48_000;
/// How many sounds can play at once. The oldest one makes room for one more.
pub const MAX_VOICES: usize = 32;
/// The left and right sample of one instant.
pub type Frame = [f32; 2];

/// The gain of a volume slider. It is squared, which sounds even, and 100 is unchanged.
pub fn fader_gain(percent: u8) -> f32 {
    let part = f32::from(percent.min(100)) / 100.0;
    part * part
}

/// The gain of a slider that can also boost: 0 is silent, 50 is unchanged, 100 is
/// `range_db` louder, and in between it goes evenly in dB.
pub fn boost_gain(percent: u8, range_db: f32) -> f32 {
    if percent == 0 {
        return 0.0;
    }
    let part = (f32::from(percent.min(100)) - 50.0) / 50.0;
    db_gain(part * range_db)
}

/// The gain of a pad: its volume and the levelling found when it was imported.
pub fn pad_gain(pad: &Pad) -> f32 {
    fader_gain(pad.volume) * db_gain(pad.auto_gain_db)
}

fn db_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Sounds for the tests of this module's parts.
#[cfg(test)]
pub(crate) mod testing {
    use super::RATE;
    use crate::library::{Pad, PadId};
    use hound::{SampleFormat, WavSpec, WavWriter};
    use std::path::Path;
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    };

    /// From now on this thread is as important as the audio threads that it stands in for.
    /// Otherwise tests that go on as if live would fail on a busy PC.
    pub fn play_an_audio_thread() {
        let priority = THREAD_PRIORITY_TIME_CRITICAL;
        unsafe { SetThreadPriority(GetCurrentThread(), priority) }.unwrap();
    }

    /// Samples that are different everywhere, so that a frame from the wrong place shows.
    pub fn noise(count: usize) -> Vec<i16> {
        let mut state = 1u32;
        let next = || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as i16 / 4
        };
        std::iter::repeat_with(next).take(count).collect()
    }

    /// Saves the samples in the folder, and returns a pad that plays all of them.
    pub fn pad_with_wav(folder: &Path, id: u64, channels: u16, samples: &[i16]) -> Pad {
        let spec = WavSpec {
            channels,
            sample_rate: RATE,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let file = format!("{id}.wav");
        let mut writer = WavWriter::create(folder.join(&file), spec).unwrap();
        let mut block = writer.get_i16_writer(samples.len() as u32);
        samples
            .iter()
            .for_each(|sample| block.write_sample(*sample));
        block.flush().unwrap();
        writer.finalize().unwrap();
        let frames = samples.len() as u32 / u32::from(channels);
        Pad {
            id: PadId(id),
            end: frames,
            frames,
            file,
            ..Pad::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Pad;

    #[test]
    fn sliders_mean_what_they_say() {
        assert_eq!((fader_gain(0), fader_gain(100)), (0.0, 1.0));
        assert_eq!((boost_gain(0, 20.0), boost_gain(50, 20.0)), (0.0, 1.0));
        assert!((boost_gain(100, 20.0) - 10.0).abs() < 0.01); // 20 dB is ten times as much
        assert!((boost_gain(75, 20.0) - 10f32.powf(0.5)).abs() < 0.001); // straight in dB
        assert!((fader_gain(50) - 0.25).abs() < 1e-6);
        assert_eq!(fader_gain(255), 1.0);
        assert_eq!(boost_gain(255, 20.0), boost_gain(100, 20.0));
    }

    #[test]
    fn a_pads_gain_is_its_volume_and_its_levelling_together() {
        let pad = Pad {
            volume: 50,
            auto_gain_db: 20.0,
            ..Pad::default()
        };
        assert!((pad_gain(&pad) - 2.5).abs() < 0.001);
    }
}

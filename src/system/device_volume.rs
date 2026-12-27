//! Windows' own volume and meter for one device, as its volume slider and its mixer show them.
//! Every call asks Windows right then. Asking is all that happens without one: nothing runs in
//! the background.

use crate::system::allow_com;
use std::ptr;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{HSTRING, Result};

/// How long until a device that refused is asked again.
const ASK_AGAIN: Duration = Duration::from_secs(1);

pub struct DeviceVolume {
    meter: IAudioMeterInformation,
    volume: IAudioEndpointVolume,
}

// SAFETY: The two objects are Windows' own for an audio device. Like the device itself, which
// cpal hands between threads as well, they can be called and released from any thread. The app
// only calls each of them from one thread at a time: those of the headphones from the window's,
// behind the backend's lock, and those of the mic from the one that looks at who is listening.
// COM stays up for them until the process ends, see `open`.
unsafe impl Send for DeviceVolume {}

impl DeviceVolume {
    /// `None` if Windows has no such device or refuses.
    pub fn open(device_id: &str) -> Option<DeviceVolume> {
        DeviceVolume::activate(device_id).ok()
    }

    fn activate(device_id: &str) -> Result<DeviceVolume> {
        allow_com();
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = devices.GetDevice(&HSTRING::from(device_id))?;
            Ok(DeviceVolume {
                meter: device.Activate(CLSCTX_ALL, None)?,
                volume: device.Activate(CLSCTX_ALL, None)?,
            })
        }
    }

    /// The loudest sample that just went through the device, for any program, from 0 to 1.
    pub fn peak(&self) -> f32 {
        unsafe { self.meter.GetPeakValue() }.unwrap_or(0.0)
    }

    /// In percent, as Windows' own slider shows it. 0 while Windows is muted.
    pub fn volume(&self) -> u8 {
        let muted = unsafe { self.volume.GetMute() };
        let level = unsafe { self.volume.GetMasterVolumeLevelScalar() };
        match (muted, level) {
            (Ok(muted), Ok(level)) => percent(level, muted.as_bool()),
            _ => 0,
        }
    }

    /// Above 0 also unmutes.
    pub fn set_volume(&self, percent: u8) {
        let level = f32::from(percent.min(100)) / 100.0;
        // There is nothing to do if Windows refuses: the slider then stays where it was.
        unsafe {
            let _ = self.volume.SetMasterVolumeLevelScalar(level, ptr::null());
            if percent > 0 {
                let _ = self.volume.SetMute(false, ptr::null());
            }
        }
    }

    /// Whether Windows has muted the device. A mic then goes on, but there's only silence in it.
    pub fn is_muted(&self) -> bool {
        unsafe { self.volume.GetMute() }.is_ok_and(|muted| muted.as_bool())
    }

    /// Whether the device still answers. It stops for good when the device goes away or
    /// Windows' sound service starts again.
    fn answers(&self) -> bool {
        unsafe { self.volume.GetMute() }.is_ok()
    }
}

/// The volume of the device that is in use, whichever that is. It stays open from one question to
/// the next.
#[derive(Default)]
pub struct VolumeInUse(Option<Held>);

struct Held {
    id: String,
    /// `None` if Windows refused.
    volume: Option<DeviceVolume>,
    opened: Instant,
}

impl VolumeInUse {
    /// Asks Windows about the device with this id. `None` without any, or if Windows refuses.
    pub fn ask<T>(
        &mut self,
        id: Option<String>,
        ask: impl FnOnce(&DeviceVolume) -> T,
    ) -> Option<T> {
        let Some(id) = id else {
            self.0 = None;
            return None;
        };
        let good = self.0.as_ref().is_some_and(|held| {
            let answers = held.volume.as_ref().is_some_and(DeviceVolume::answers);
            is_still_good(&held.id, &id, answers, held.opened.elapsed())
        });
        if !good {
            self.0 = Some(Held {
                volume: DeviceVolume::open(&id),
                id,
                opened: Instant::now(),
            });
        }
        self.0.as_ref()?.volume.as_ref().map(ask)
    }
}

/// Whether the device that was opened as `held` can still be asked, when `in_use` is the one in
/// use now. One that refuses or doesn't answer is opened again, but not every time.
fn is_still_good(held: &str, in_use: &str, answers: bool, opened_ago: Duration) -> bool {
    held == in_use && (answers || opened_ago < ASK_AGAIN)
}

/// What the slider shows for Windows' level from 0 to 1.
fn percent(level: f32, muted: bool) -> u8 {
    if muted {
        0
    } else {
        (level * 100.0).round().clamp(0.0, 100.0) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait};

    #[test]
    fn windows_volume_reads_as_its_own_slider_shows_it() {
        assert_eq!(percent(0.0, false), 0);
        assert_eq!(percent(0.579_999_9, false), 58);
        assert_eq!(percent(1.0, false), 100);
        assert_eq!(percent(0.8, true), 0);
    }

    #[test]
    fn a_device_that_windows_does_not_have_opens_nothing() {
        assert!(DeviceVolume::open("no such device").is_none());
        assert!(DeviceVolume::open("").is_none());
        let mut in_use = VolumeInUse::default();
        for id in [None, Some("no such device")] {
            assert!(in_use.ask(id.map(Into::into), |_| ()).is_none());
        }
    }

    #[test]
    fn a_device_is_opened_again_when_it_is_another_or_doesnt_answer() {
        let (soon, late) = (Duration::from_millis(999), Duration::from_secs(1));
        assert!(is_still_good("a", "a", true, late));
        assert!(!is_still_good("a", "b", true, soon)); // the sound goes elsewhere now
        // Windows has refused, or it opened and doesn't answer: a second goes by first.
        assert!(is_still_good("a", "a", false, soon));
        assert!(!is_still_good("a", "a", false, late));
        // One that has answered for an hour and stops is opened again at once.
        assert!(!is_still_good("a", "a", false, Duration::from_secs(3_600)));
    }

    /// Only reads: the volume of the PC is never changed by a test.
    #[test]
    #[ignore = "asks the real default output and mic"]
    fn the_real_devices_tell_their_volume_and_peak() {
        let host = cpal::default_host();
        let output = host.default_output_device().expect("no output");
        let mic = host.default_input_device().expect("no mic");
        for device in [output, mic] {
            let device = DeviceVolume::open(device.id().unwrap().id()).expect("refused");
            assert!(device.answers());
            let (volume, peak, muted) = (device.volume(), device.peak(), device.is_muted());
            println!("volume {volume}%, peak {peak}, muted {muted}");
            assert!(volume <= 100);
            assert!((0.0..=1.0).contains(&peak));
        }
    }
}

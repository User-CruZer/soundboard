//! The sound devices that Windows has: finding them, picking one, and hearing when they change.

use crate::log::note;
use crate::system::allow_com;
use cpal::DeviceType;
use cpal::traits::{DeviceTrait, HostTrait};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;
use windows::Win32::Foundation::{E_NOINTERFACE, PROPERTYKEY, S_OK};
use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IAudioSessionControl2, IAudioSessionManager,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Vtbl, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, Result};

/// The interface name of every device that VB-CABLE adds, even if the user renames them.
/// Windows puts a number in front of it when the cable was installed again.
const CABLE: &str = "VB-Audio Virtual Cable";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Windows' id for it.
    pub id: String,
    pub name: String,
    pub is_speakers: bool,
}

/// The virtual cable that carries the sound to other apps. All of these are Windows device ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cable {
    /// The end that the app plays into.
    pub playback: String,
    /// The end that apps record from.
    pub recording: String,
    /// Every device that came with it.
    pub all: Vec<String>,
}

/// What Windows has right now. The cable is never among the mics and headphones, because it
/// would loop the sound back to the friends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceList {
    pub mics: Vec<DeviceInfo>,
    /// Speakers too.
    pub headphones: Vec<DeviceInfo>,
    /// `None` unless both ends are there.
    pub cable: Option<Cable>,
    /// What Windows calls the end of the cable that apps record from.
    pub cable_name: Option<String>,
    /// The ids of the ones that Windows itself uses. They can belong to the cable.
    pub windows_mic: Option<String>,
    pub windows_output: Option<String>,
    /// The last mic that Windows itself used, leaving out the cable. It may be gone.
    pub last_real_mic: Option<String>,
}

impl DeviceList {
    /// Whether Windows' own mic is the cable. Games without a mic setting need that.
    pub fn windows_mic_is_cable(&self) -> bool {
        self.is_cable(self.windows_mic.as_ref())
    }

    /// Whether everything that this PC plays goes into the cable, and so to the friends.
    pub fn windows_plays_into_cable(&self) -> bool {
        self.is_cable(self.windows_output.as_ref())
    }

    fn is_cable(&self, device: Option<&String>) -> bool {
        let parts = self.cable.as_ref().map(|cable| &cable.all);
        parts
            .zip(device)
            .is_some_and(|(parts, id)| parts.contains(id))
    }

    /// Whether this device is one of them, also as a part of the cable.
    pub(super) fn has(&self, id: &str) -> bool {
        let others = self.mics.iter().chain(&self.headphones);
        let cable = self.cable.iter().flat_map(|cable| &cable.all);
        cable
            .chain(others.map(|device| &device.id))
            .any(|other| other == id)
    }
}

/// A device to use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    /// It stands in for the one that the user picked, which isn't there.
    pub fallback: bool,
}

/// The device that the user picked, or else the one that Windows uses, or else the first one.
pub fn choose(
    wanted: Option<&str>,
    windows: Option<&str>,
    available: &[DeviceInfo],
) -> Option<Choice> {
    let is_there = |id: &&str| available.iter().any(|device| device.id == *id);
    let picked = wanted.filter(is_there);
    let first = || available.first().map(|device| device.id.as_str());
    let id = picked.or(windows.filter(is_there)).or_else(first)?;
    Some(Choice {
        id: id.into(),
        fallback: wanted.is_some() && picked.is_none(),
    })
}

/// The mic to listen to: the one that the user picked, or else the one that Windows uses, or
/// else the last real one that it used, or else the first one.
/// Never a device of the cable, whoever asks for it. The sound would go round in circles and get
/// louder and louder.
pub fn pick_mic(list: &DeviceList, chosen: Option<&str>) -> Option<Choice> {
    let is_cable = |mic: &&DeviceInfo| {
        let cable = list.cable.as_ref();
        cable.is_some_and(|cable| cable.all.contains(&mic.id))
    };
    let mics = list.mics.iter().filter(|mic| !is_cable(mic));
    let mics: Vec<DeviceInfo> = mics.cloned().collect();
    let is_there = |id: &&str| mics.iter().any(|mic| mic.id == *id);
    let windows = list.windows_mic.as_deref().filter(is_there);
    choose(chosen, windows.or(list.last_real_mic.as_deref()), &mics)
}

/// The devices that are ready to use.
pub fn list() -> DeviceList {
    allow_com();
    let host = cpal::default_host();
    let (mut outputs, mut inputs) = (Vec::new(), Vec::new());
    for device in host.devices().into_iter().flatten() {
        let Some(raw) = describe(&device) else {
            continue; // It has just gone.
        };
        if device.supports_output() {
            outputs.push(raw);
        } else {
            inputs.push(raw);
        }
    }
    DeviceList {
        windows_mic: host.default_input_device().and_then(|mic| id(&mic)),
        windows_output: host.default_output_device().and_then(|output| id(&output)),
        ..sort_devices(&outputs, &inputs)
    }
}

/// A device as Windows describes it.
struct Raw {
    id: String,
    name: String,
    interface: String,
    is_speakers: bool,
}

fn id(device: &cpal::Device) -> Option<String> {
    Some(device.id().ok()?.id().into())
}

fn describe(device: &cpal::Device) -> Option<Raw> {
    let description = device.description().ok()?;
    let name = description.name();
    Some(Raw {
        id: id(device)?,
        name: name.into(),
        // The name normally ends with it too.
        interface: description.driver().unwrap_or(name).into(),
        is_speakers: description.device_type() == DeviceType::Speaker,
    })
}

/// Tells the cable's devices from all others.
fn sort_devices(outputs: &[Raw], inputs: &[Raw]) -> DeviceList {
    let is_cable = |device: &&Raw| device.interface.contains(CABLE);
    let others = |devices: &[Raw]| {
        let others = devices.iter().filter(|device| !is_cable(device));
        let infos = others.map(|device| DeviceInfo {
            id: device.id.clone(),
            name: device.name.clone(),
            is_speakers: device.is_speakers,
        });
        infos.collect()
    };
    // The one with the name it came with, or if the user has renamed it, the first one that fits.
    let end = |devices: &[Raw], came_as: &str, fits: fn(&&Raw) -> bool| {
        let mut ends = devices.iter().filter(is_cable);
        let named = ends.clone().find(|device| device.name.starts_with(came_as));
        named.or_else(|| ends.find(fits)).map(|end| end.id.clone())
    };
    // The cable also has a playback end with 16 channels, which is another way in.
    let two_channels = |device: &&Raw| !["16ch", "16 Ch"].iter().any(|x| device.name.contains(x));
    let playback = end(outputs, "CABLE Input", two_channels);
    let recording = end(inputs, "CABLE Output", |_| true);
    let cable_name = inputs
        .iter()
        .find(|end| Some(&end.id) == recording.as_ref());
    let cable_name = cable_name.map(|end| end.name.clone());
    let all = outputs.iter().chain(inputs).filter(is_cable);
    let all = all.map(|device| device.id.clone()).collect();
    DeviceList {
        mics: others(inputs),
        headphones: others(outputs),
        cable_name,
        cable: playback.zip(recording).map(|(playback, recording)| Cable {
            playback,
            recording,
            all,
        }),
        windows_mic: None,
        windows_output: None,
        last_real_mic: None,
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    allow_com();
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// Windows turns other programs down while a call is open, which would make our sounds quiet for
/// the user and the stream. This keeps it from doing that to us on this device. Our stream on it
/// has to be open already.
pub(super) fn stay_loud_in_calls(id: &str) -> Result<()> {
    unsafe {
        let device = enumerator()?.GetDevice(&HSTRING::from(id))?;
        let sessions: IAudioSessionManager = device.Activate(CLSCTX_ALL, None)?;
        // Without a session id it's the one that all of cpal's streams belong to.
        let session = sessions.GetAudioSessionControl(None, 0)?;
        session
            .cast::<IAudioSessionControl2>()?
            .SetDuckingPreference(true)
    }
}

/// Reports changes until it is dropped.
pub struct DeviceWatcher(Option<(IMMDeviceEnumerator, IMMNotificationClient)>);

/// Calls `on_change` whenever a device comes or goes, or Windows uses another one. That happens
/// on Windows' own threads and several times for each change, so it should only pass the news on.
pub fn watch(on_change: impl Fn() + Send + Sync + 'static) -> DeviceWatcher {
    let listener = listener(on_change);
    let watching = enumerator().and_then(|devices| {
        unsafe { devices.RegisterEndpointNotificationCallback(&listener) }?;
        Ok(devices)
    });
    DeviceWatcher(match watching {
        Ok(devices) => Some((devices, listener)),
        Err(error) => {
            note(format_args!(
                "Windows doesn't report device changes: {error}"
            ));
            None
        }
    })
}

impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        if let Some((devices, listener)) = &self.0 {
            // Waits for a call that is still running, and no other one comes after it.
            let _ = unsafe { devices.UnregisterEndpointNotificationCallback(listener) };
        }
    }
}

/// The COM object that Windows calls. The `windows` crate can write these itself, but its code
/// needs one more crate. Each reference that Windows or we hold is one of its `Arc`.
#[repr(C)]
struct Listener {
    /// COM finds the functions through this, so it has to come first.
    calls: &'static IMMNotificationClient_Vtbl,
    on_change: Box<dyn Fn() + Send + Sync>,
}

static CALLS: IMMNotificationClient_Vtbl = IMMNotificationClient_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: Listener::query_interface,
        AddRef: Listener::add_ref,
        Release: Listener::release,
    },
    OnDeviceStateChanged: Listener::state_changed,
    OnDeviceAdded: Listener::added_or_removed,
    OnDeviceRemoved: Listener::added_or_removed,
    OnDefaultDeviceChanged: Listener::default_changed,
    OnPropertyValueChanged: Listener::property_changed,
};

fn listener(on_change: impl Fn() + Send + Sync + 'static) -> IMMNotificationClient {
    let listener = Arc::new(Listener {
        calls: &CALLS,
        on_change: Box::new(on_change),
    });
    // The interface takes over this first reference.
    unsafe { IMMNotificationClient::from_raw(Arc::into_raw(listener) as *mut c_void) }
}

/// `this` always comes from `listener`, and whoever calls holds a reference.
impl Listener {
    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        wanted: *const GUID,
        found: *mut *mut c_void,
    ) -> HRESULT {
        let known = [IUnknown::IID, IMMNotificationClient::IID];
        unsafe {
            if known.contains(&*wanted) {
                Self::add_ref(this);
                *found = this;
                S_OK
            } else {
                *found = ptr::null_mut();
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        let held = ManuallyDrop::new(unsafe { Arc::from_raw(this as *const Self) });
        let _another = ManuallyDrop::new(Arc::clone(&held));
        Arc::strong_count(&held) as u32
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let held = unsafe { Arc::from_raw(this as *const Self) };
        Arc::strong_count(&held) as u32 - 1
    }

    unsafe fn tell(this: *mut c_void) -> HRESULT {
        let listener = unsafe { &*(this as *const Self) };
        (listener.on_change)();
        S_OK
    }

    unsafe extern "system" fn state_changed(
        this: *mut c_void,
        _: PCWSTR,
        _: DEVICE_STATE,
    ) -> HRESULT {
        unsafe { Self::tell(this) }
    }

    unsafe extern "system" fn added_or_removed(this: *mut c_void, _: PCWSTR) -> HRESULT {
        unsafe { Self::tell(this) }
    }

    unsafe extern "system" fn default_changed(
        this: *mut c_void,
        _: EDataFlow,
        _: ERole,
        _: PCWSTR,
    ) -> HRESULT {
        unsafe { Self::tell(this) }
    }

    /// Volumes and the like. They change all the time and make no difference here.
    unsafe extern "system" fn property_changed(
        _: *mut c_void,
        _: PCWSTR,
        _: PROPERTYKEY,
    ) -> HRESULT {
        S_OK
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::Media::Audio::{DEVICE_STATE_ACTIVE, eConsole, eRender};
    use windows::core::w;

    const SIXTEEN_CHANNEL_NAME: &str = "CABLE In 16ch (VB-Audio Virtual Cable)";
    const VB_AUDIO: &str = "VB-Audio Virtual Cable";

    fn raw(id: &str, name: &str, interface: &str) -> Raw {
        Raw {
            id: id.into(),
            name: name.into(),
            interface: interface.into(),
            is_speakers: false,
        }
    }

    fn ids(devices: &[DeviceInfo]) -> Vec<&str> {
        devices.iter().map(|device| device.id.as_str()).collect()
    }

    fn device(id: &str) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            name: format!("Device {id}"),
            is_speakers: false,
        }
    }

    fn pick(id: &str, fallback: bool) -> Option<Choice> {
        let id = id.into();
        Some(Choice { id, fallback })
    }

    #[test]
    fn the_cable_is_never_our_mic() {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect();
        let mut list = DeviceList {
            // As if the cable had got in among the mics.
            mics: ["out", "a", "b", "c"].map(device).into(),
            cable: Some(Cable {
                playback: "in".into(),
                recording: "out".into(),
                all: ids(&["in", "in 16", "out"]),
            }),
            windows_mic: Some("b".into()),
            ..DeviceList::default()
        };
        let pick_mic = |list: &DeviceList, chosen: Option<&str>, before: Option<&str>| {
            let mut list = list.clone();
            list.last_real_mic = before.map(Into::into);
            super::pick_mic(&list, chosen)
        };
        // The one that the user picked, the one that Windows uses, the one that it used before,
        // the first one.
        assert_eq!(pick_mic(&list, Some("c"), Some("a")), pick("c", false));
        assert_eq!(pick_mic(&list, None, Some("a")), pick("b", false));
        assert_eq!(pick_mic(&list, Some("gone"), Some("a")), pick("b", true));

        // Windows uses the cable, like for games without a mic setting.
        list.windows_mic = Some("out".into());
        assert_eq!(pick_mic(&list, None, Some("c")), pick("c", false));
        assert_eq!(pick_mic(&list, Some("b"), Some("c")), pick("b", false));
        assert_eq!(pick_mic(&list, None, Some("gone")), pick("a", false));
        assert_eq!(pick_mic(&list, None, None), pick("a", false));

        // It isn't taken either because the user picked it or Windows used it before.
        assert_eq!(pick_mic(&list, Some("out"), Some("c")), pick("c", true));
        assert_eq!(pick_mic(&list, Some("out"), Some("out")), pick("a", true));
        list.mics.truncate(1);
        assert_eq!(pick_mic(&list, Some("out"), Some("out")), None);
        assert_eq!(pick_mic(&list, None, None), None);

        // Without a cable there's nothing to skip.
        list.mics = vec![device("a")];
        list.cable = None;
        assert_eq!(pick_mic(&list, Some("gone"), None), pick("a", true));
        assert_eq!(pick_mic(&DeviceList::default(), None, None), None);
    }

    #[test]
    fn finds_the_right_end_of_the_cable_and_hides_it() {
        let outputs = [
            raw("a", "Headphones (Senary Audio)", "Senary Audio"),
            raw("b", SIXTEEN_CHANNEL_NAME, "VB-Audio Virtual Cable"),
            raw(
                "c",
                "CABLE Input (VB-Audio Virtual Cable)",
                "VB-Audio Virtual Cable",
            ),
        ];
        let inputs = [
            raw("d", "Microphone Array (Senary Audio)", "Senary Audio"),
            raw(
                "e",
                "CABLE Output (VB-Audio Virtual Cable)",
                "VB-Audio Virtual Cable",
            ),
        ];
        let list = sort_devices(&outputs, &inputs);
        assert_eq!(
            list.cable,
            Some(Cable {
                playback: "c".into(),
                recording: "e".into(),
                all: vec!["b".into(), "c".into(), "e".into()]
            })
        );
        assert_eq!(
            (ids(&list.headphones), ids(&list.mics)),
            (vec!["a"], vec!["d"])
        );
        let name = "CABLE Output (VB-Audio Virtual Cable)";
        assert_eq!(list.cable_name.as_deref(), Some(name));
    }

    /// The cable's playback end among outputs with these names, and its recording end among
    /// inputs with these. The ids are the places in the lists.
    fn ends(outputs: &[&str], inputs: &[&str]) -> Option<(String, String)> {
        let cable = |names: &[&str]| -> Vec<Raw> {
            let named = names.iter().enumerate();
            let raws = named.map(|(place, name)| raw(&place.to_string(), name, VB_AUDIO));
            raws.collect()
        };
        let list = sort_devices(&cable(outputs), &cable(inputs));
        assert_eq!((list.headphones, list.mics), (vec![], vec![])); // never offered
        list.cable.map(|cable| (cable.playback, cable.recording))
    }

    #[test]
    fn the_cable_is_found_under_other_names_and_in_any_order() {
        let found = |playback: &str, recording: &str| Some((playback.into(), recording.into()));
        let sixteen = SIXTEEN_CHANNEL_NAME;
        // The names the cable comes with win over the order.
        assert_eq!(
            ends(
                &["Renamed", sixteen, "CABLE Input (VB)"],
                &["Renamed", "CABLE Output (VB)"]
            ),
            found("2", "1")
        );
        assert_eq!(
            ends(
                &["CABLE Input (VB)", sixteen],
                &["CABLE Output (VB)", "Renamed"]
            ),
            found("0", "0")
        );
        // Renamed: the first one that isn't the 16-channel one.
        for other in [sixteen, "CABLE In 16 Ch (VB)"] {
            assert_eq!(
                ends(&[other, "To friends", "Third"], &["From here", "Second"]),
                found("1", "0")
            );
        }
        // One end alone is no cable.
        assert_eq!(ends(&[sixteen], &["CABLE Output (VB)"]), None);
        assert_eq!(ends(&["CABLE Input (VB)"], &[]), None);
        assert_eq!(ends(&[], &[]), None);
    }

    #[test]
    fn a_second_copy_of_the_cable_is_still_the_cable() {
        let numbered = "2- VB-Audio Virtual Cable"; // Windows counts what was installed again
        let outputs = [raw(
            "a",
            "CABLE Input (2- VB-Audio Virtual Cable)",
            numbered,
        )];
        let list = sort_devices(&outputs, &[]);
        assert!(list.headphones.is_empty());
    }

    #[test]
    fn follows_windows_unless_picked_by_hand() {
        let have = [device("a"), device("b")];
        assert_eq!(choose(None, Some("a"), &have), pick("a", false));
        assert_eq!(choose(Some("b"), Some("a"), &have), pick("b", false));
        assert_eq!(choose(Some("unplugged"), Some("a"), &have), pick("a", true));
        assert_eq!(choose(None, Some("the cable"), &have), pick("a", false)); // Windows itself points at the cable
        assert_eq!(choose(None, None, &[]), None);
        // Also when the picked one is gone and Windows has none to offer.
        assert_eq!(choose(Some("unplugged"), None, &have), pick("a", true));
        assert_eq!(choose(None, Some("b"), &have), pick("b", false));
    }

    #[test]
    fn windows_can_call_the_listener() {
        let counted = Arc::new(AtomicU32::new(0));
        let count = counted.clone();
        let listener = listener(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let calls = || counted.load(Ordering::Relaxed);

        // The way Windows does it: by the interface, with references of its own.
        let same: IMMNotificationClient = listener.cast::<IUnknown>().unwrap().cast().unwrap();
        assert!(listener.cast::<IMMDeviceEnumerator>().is_err());
        drop(listener);
        unsafe {
            same.OnDeviceStateChanged(w!("id"), DEVICE_STATE_ACTIVE)
                .unwrap();
            same.OnDeviceAdded(w!("id")).unwrap();
            same.OnDeviceRemoved(w!("id")).unwrap();
            same.OnDefaultDeviceChanged(eRender, eConsole, w!("id"))
                .unwrap();
        }
        assert_eq!(calls(), 4);
        // Volumes and the like change all the time and don't matter here.
        unsafe { same.OnPropertyValueChanged(w!("id"), PROPERTYKEY::default()) }.unwrap();
        assert_eq!(calls(), 4);

        assert_eq!(Arc::strong_count(&counted), 2);
        drop(same);
        assert_eq!(Arc::strong_count(&counted), 1); // all of it is freed
    }

    #[test]
    fn watching_starts_and_stops() {
        let alive = Arc::new(());
        let held = alive.clone();
        let watcher = watch(move || {
            let _ = &held;
        });
        assert!(watcher.0.is_some());
        drop(watcher);
        assert_eq!(Arc::strong_count(&alive), 1);
    }
}

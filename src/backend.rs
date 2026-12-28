//! What the window needs from the rest of the app, and the real thing behind it.

use crate::audio::{
    AudioStatus, BOUNCE, ClipError, DeviceList, Engine, FIRST_PACKET, LastTime, Playing, Shared,
    boost_gain, fader_gain,
};
use crate::hotkeys::{
    Captured, HotkeyAction, HotkeyProblem, Hotkeys, num_lock_on, numpad_keys_dead,
};
use crate::library::{Pad, PadId, Settings};
use crate::log::note;
use crate::status::{Facts, Listening, MicFact};
use crate::system::autostart::Autostart;
use crate::system::device_volume::{DeviceVolume, VolumeInUse};
use crate::system::listeners::Listeners;
use crate::system::memory;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

/// How much louder than unchanged the Mic slider and the Friends slider can make it, in dB.
const MIC_BOOST: f32 = 20.0;
const FRIENDS_BOOST: f32 = 12.0;

/// Only then the window says that there's no mic. One that has just gone may come back, another
/// one takes over, and a slow one may still be opening.
const MIC_IS_MISSING: Duration = FIRST_PACKET.saturating_add(Duration::from_secs(1));

/// The peaks since the last call, from 0 to 1. Only `speaker` is Windows' own, which is the peak
/// of the last few milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Levels {
    pub speaker: f32,
    pub mic: f32,
    pub soundboard: f32,
}

/// The volume sliders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slider {
    Speaker,
    Mic,
    Soundboard,
    Friends,
}

/// A page or a folder that the window can have opened. Only these, so that nothing from outside
/// ever gets to Windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Open {
    CablePage,
    SoundSettings,
    SoundsFolder,
}

/// The address of what is to be opened. `folder` is the app's own.
fn address(what: Open, folder: &Path) -> OsString {
    match what {
        Open::CablePage => "https://vb-audio.com/Cable/".into(),
        Open::SoundSettings => "ms-settings:sound".into(),
        Open::SoundsFolder => folder.join("sounds").into(),
    }
}

/// Everything the window asks of the rest of the app, so that tests can have a made-up one.
/// Clones are the same backend: other threads use one to load sounds.
pub trait Backend: Clone + Send + 'static {
    /// May read the pad's file.
    fn put_pad(&self, pad: &Pad) -> Result<(), ClipError>;
    fn remove_pad(&self, id: PadId);
    fn press(&self, id: PadId);
    /// Plays the pad from the start, and only for the user.
    fn preview(&self, id: PadId);
    /// Ends only this pad's preview, with the usual fade.
    fn stop_preview(&self, id: PadId);
    /// The pad whose preview is playing right now.
    fn previewing(&self) -> Option<PadId>;
    fn stop_all(&self);
    fn playing(&self) -> Vec<Playing>;
    fn levels(&self) -> Levels;
    fn slider(&self, which: Slider) -> u8;
    fn set_slider(&self, which: Slider, percent: u8);
    /// Whether the voice is off for the friends. They still hear sounds.
    fn muted(&self) -> bool;
    fn set_muted(&self, muted: bool);
    /// The devices as last seen. It never asks Windows itself.
    fn devices(&self) -> DeviceList;
    /// Uses these from now on, by Windows' ids. `None` follows Windows.
    fn set_devices(&self, mic: Option<String>, headphones: Option<String>);
    fn set_hotkeys(
        &self,
        wanted: Vec<(HotkeyAction, String)>,
    ) -> Vec<(HotkeyAction, HotkeyProblem)>;
    /// Catches the next key. Hotkeys are off until the next `set_hotkeys`.
    fn capture_hotkey(&self) -> mpsc::Receiver<Captured>;
    fn facts(&self) -> Facts;
    /// Calls this from another thread when there is something new that the next run should know:
    /// that an app has listened, which real mic was the last one, or whether the mic is muted.
    fn on_news(&self, call: impl Fn() + Send + Sync + 'static);
    fn running_as_admin(&self) -> bool;
    fn set_voice_cleanup(&self, on: bool);
    /// Whether two notes in the headphones say that the user has muted or unmuted.
    fn set_mute_sound(&self, on: bool);
    /// Whether the user can see the window. As long as they can, all devices are open. This may
    /// come with every frame.
    fn window_shows(&self, shows: bool);
    /// Whether Windows starts the soundboard after signing in. It asks Windows every time.
    fn starts_with_windows(&self) -> bool;
    /// Whether that worked.
    fn start_with_windows(&self, on: bool) -> bool;
    /// If Windows can't open it, the address or the folder that it was.
    fn open(&self, what: Open) -> Result<(), String>;
    /// Gives Windows the memory that isn't in use. The sounds are in memory again right after.
    fn give_back_memory(&self);
    /// Ends the hotkeys and the sound. Nothing works after this.
    fn close(&self);
}

/// The engine, the hotkeys and the look at who is listening.
#[derive(Clone)]
pub struct RealBackend {
    engine: Engine,
    /// `None` after `close`.
    hotkeys: Arc<Mutex<Option<Hotkeys>>>,
    /// `None` after `close`.
    listeners: Arc<Mutex<Option<Listeners>>>,
    news: Arc<Mutex<Option<Told>>>,
    /// What the sliders are at, in percent.
    sliders: Arc<[AtomicU8; 4]>,
    /// Windows' volume and meter for the headphones in use. Only the window's thread asks for
    /// it, and only while it draws.
    speaker: Arc<Mutex<VolumeInUse>>,
    /// Windows itself has muted the mic in use, as of the last look.
    muted_in_windows: Arc<AtomicBool>,
    /// The texts of the hotkeys that were last asked for.
    keys: Arc<Mutex<Vec<String>>>,
    /// It can't change while the app runs.
    admin: bool,
    /// The app's own.
    folder: Arc<Path>,
    /// `None` if Windows doesn't say where the exe is.
    autostart: Option<Arc<Autostart>>,
}

/// Whom to call when there is something new that the next run should know.
struct Told {
    call: Box<dyn Fn() + Send + Sync>,
    /// What there was at the last look.
    known: Option<Lasting>,
}

/// What the next run should know.
#[derive(PartialEq)]
struct Lasting {
    /// An app has listened at least once.
    listened: bool,
    /// The last real mic.
    mic: Option<String>,
    muted: bool,
}

impl Told {
    fn hear(&mut self, now: Lasting) {
        if self.known.as_ref() != Some(&now) {
            self.known = Some(now);
            (self.call)();
        }
    }
}

/// A panic ends the whole app, so it doesn't matter if one happened under a lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes what the settings say about sound count, before there is any window. After a crash the
/// mute goes on, or friends would hear what the user has kept from them. Any other start is
/// unmuted. This has to come before the mic can open.
pub fn apply_settings(shared: &Shared, settings: &Settings, after_crash: bool) {
    apply_slider(shared, Slider::Mic, settings.mic_level);
    apply_slider(shared, Slider::Soundboard, settings.soundboard_level);
    apply_slider(shared, Slider::Friends, settings.friends_level);
    let cleanup = settings.voice_cleanup;
    shared.cleanup.store(cleanup, Ordering::Relaxed);
    let mute_sound = settings.mute_sound;
    shared.mute_sound.store(mute_sound, Ordering::Relaxed);
    let muted = after_crash && settings.muted;
    shared.muted.store(muted, Ordering::Relaxed);
}

fn apply_slider(shared: &Shared, which: Slider, percent: u8) {
    match which {
        Slider::Speaker => {} // Windows' own volume, not the engine's
        Slider::Mic => shared.mic.set(boost_gain(percent, MIC_BOOST)),
        Slider::Soundboard => shared.soundboard.set(fader_gain(percent)),
        Slider::Friends => shared.friends.set(boost_gain(percent, FRIENDS_BOOST)),
    }
}

/// What the mute key does: the voice goes off, or on again. `last` is when it last did that. If
/// a key that bounces counted twice, the user would believe to be muted and not be. True if the
/// press counted.
fn press_mute(shared: &Shared, last: &LastTime, now: Instant) -> bool {
    let counts = Duration::from_millis(last.ms_ago(now)) >= BOUNCE;
    if counts {
        last.set(now);
        shared.muted.fetch_xor(true, Ordering::Relaxed);
    }
    counts
}

/// Tells the user by ear that they have muted or unmuted. The notes go down if the soundboard's
/// own switch is off, or if Windows had the mic muted at the last look, which only happens while
/// the mic is open. Else they go up, which doesn't promise that friends hear the user.
fn sound_mute(engine: &Engine, muted_in_windows: &AtomicBool) {
    let shared = engine.shared();
    if shared.mute_sound.load(Ordering::Relaxed) {
        let here = shared.muted.load(Ordering::Relaxed);
        engine.mute_sound(here || muted_in_windows.load(Ordering::Relaxed));
    }
}

/// What a hotkey does. `muted_at` and `muted_in_windows` are for the mute key alone.
fn act(engine: &Engine, action: HotkeyAction, muted_at: &LastTime, muted_in_windows: &AtomicBool) {
    match action {
        HotkeyAction::Pad(id) => engine.press(id),
        HotkeyAction::StopAll => engine.stop_all(),
        HotkeyAction::MuteMic => {
            if press_mute(engine.shared(), muted_at, Instant::now()) {
                sound_mute(engine, muted_in_windows);
            }
        }
    }
}

/// What the line at the bottom says about the mic, when for so long nothing has come from any.
fn mic_fact(audio: &AudioStatus, without_mic: Duration) -> MicFact {
    match &audio.mic {
        _ if audio.mic_blocked => MicFact::Blocked,
        _ if without_mic >= MIC_IS_MISSING => MicFact::Missing,
        Some(mic) if mic.fallback => MicFact::FellBackTo(mic.name.clone()),
        _ => MicFact::Fine,
    }
}

impl RealBackend {
    /// Starts the hotkeys, which work without waiting for the window, and the look at who is
    /// listening. `folder` is the app's own. `ever` is whether an app has listened in an earlier
    /// run.
    pub fn new(engine: Engine, folder: PathBuf, ever: bool) -> RealBackend {
        let mut volume = VolumeInUse::default();
        let is_muted = move |mic| volume.ask(mic, DeviceVolume::is_muted).unwrap_or(false);
        RealBackend::with(engine, folder, ever, is_muted)
    }

    /// `is_muted` says whether Windows has muted the mic with this id. It's asked a few times a
    /// second, always on the same thread.
    fn with(
        engine: Engine,
        folder: PathBuf,
        ever: bool,
        mut is_muted: impl FnMut(Option<String>) -> bool + Send + 'static,
    ) -> RealBackend {
        let seen = engine.clone();
        let cable = move || seen.devices().cable.map(|cable| cable.recording);
        let news = Arc::<Mutex<Option<Told>>>::default();
        let muted_in_windows = Arc::<AtomicBool>::default();
        let (seen, told, muted) = (engine.clone(), news.clone(), muted_in_windows.clone());
        // It looks a few times a second anyway, so the mic goes along with that.
        let after = move |listening: &Listening, anyone: bool| {
            seen.someone_listens(anyone);
            let mic = seen.status().mic.map(|in_use| in_use.id);
            muted.store(is_muted(mic), Ordering::Relaxed);
            if let Some(told) = &mut *lock(&told) {
                told.hear(Lasting {
                    listened: *listening != Listening::NotYet,
                    mic: seen.devices().last_real_mic,
                    muted: seen.shared().muted.load(Ordering::Relaxed),
                });
            }
        };
        let listeners = Listeners::start(cable, ever, after);
        let pressed = engine.clone();
        let muted = muted_in_windows.clone();
        let muted_at = LastTime::default();
        let hotkeys = Hotkeys::start(move |action| act(&pressed, action, &muted_at, &muted));
        RealBackend {
            folder: folder.into(),
            engine,
            hotkeys: Arc::new(Mutex::new(Some(hotkeys))),
            listeners: Arc::new(Mutex::new(Some(listeners))),
            news,
            sliders: Arc::default(),
            speaker: Arc::default(),
            muted_in_windows,
            keys: Arc::default(),
            admin: elevated(),
            autostart: env::current_exe()
                .ok()
                .map(|exe| Arc::new(Autostart::new(&exe))),
        }
    }

    /// Asks Windows about the headphones that the engine uses now. `None` without any, or if
    /// Windows refuses.
    fn ask_speaker<T>(&self, ask: impl FnOnce(&DeviceVolume) -> T) -> Option<T> {
        let id = self.engine.status().headphones.map(|in_use| in_use.id);
        lock(&self.speaker).ask(id, ask)
    }
}

impl Backend for RealBackend {
    fn put_pad(&self, pad: &Pad) -> Result<(), ClipError> {
        self.engine.put_pad(pad)
    }

    fn remove_pad(&self, id: PadId) {
        self.engine.remove_pad(id);
    }

    fn press(&self, id: PadId) {
        self.engine.press(id);
    }

    fn preview(&self, id: PadId) {
        self.engine.preview(id);
    }

    fn stop_preview(&self, id: PadId) {
        self.engine.stop_preview(id);
    }

    fn previewing(&self) -> Option<PadId> {
        self.engine.previewing()
    }

    fn stop_all(&self) {
        self.engine.stop_all();
    }

    fn playing(&self) -> Vec<Playing> {
        self.engine.playing()
    }

    fn levels(&self) -> Levels {
        let speaker = self.ask_speaker(DeviceVolume::peak).unwrap_or_default();
        let shared = self.engine.shared();
        Levels {
            speaker,
            mic: shared.mic_peak.take(),
            soundboard: shared.soundboard_peak.take(),
        }
    }

    fn slider(&self, which: Slider) -> u8 {
        match which {
            Slider::Speaker => self.ask_speaker(DeviceVolume::volume).unwrap_or_default(),
            _ => self.sliders[which as usize].load(Ordering::Relaxed),
        }
    }

    fn set_slider(&self, which: Slider, percent: u8) {
        if which == Slider::Speaker {
            self.ask_speaker(|speaker| speaker.set_volume(percent));
            return;
        }
        self.sliders[which as usize].store(percent, Ordering::Relaxed);
        apply_slider(self.engine.shared(), which, percent);
    }

    fn muted(&self) -> bool {
        self.engine.shared().muted.load(Ordering::Relaxed)
    }

    fn set_muted(&self, muted: bool) {
        let shared = self.engine.shared();
        if shared.muted.swap(muted, Ordering::Relaxed) != muted {
            sound_mute(&self.engine, &self.muted_in_windows);
        }
    }

    fn devices(&self) -> DeviceList {
        self.engine.devices()
    }

    fn set_devices(&self, mic: Option<String>, headphones: Option<String>) {
        self.engine.set_devices(mic, headphones);
    }

    fn set_hotkeys(
        &self,
        wanted: Vec<(HotkeyAction, String)>,
    ) -> Vec<(HotkeyAction, HotkeyProblem)> {
        *lock(&self.keys) = wanted.iter().map(|(_, key)| key.clone()).collect();
        let hotkeys = lock(&self.hotkeys);
        hotkeys
            .as_ref()
            .map(|hotkeys| hotkeys.set(wanted))
            .unwrap_or_default()
    }

    fn capture_hotkey(&self) -> mpsc::Receiver<Captured> {
        match lock(&self.hotkeys).as_ref() {
            Some(hotkeys) => hotkeys.capture(),
            // They are gone, and with them the answer: it reads as cancelled.
            None => mpsc::channel().1,
        }
    }

    fn facts(&self) -> Facts {
        let status = self.engine.status();
        let devices = self.engine.devices();
        let mic = mic_fact(&status, self.engine.without_mic());
        let other_output = status
            .headphones
            .filter(|output| !output.is_windows_default)
            .map(|output| output.name);
        Facts {
            voice_flowing: status.voice_flowing,
            cable: status.cable,
            cable_stuck: status.cable_stuck,
            windows_plays_into_cable: devices.windows_plays_into_cable(),
            cable_name: devices.cable_name,
            mic,
            listening: lock(&self.listeners)
                .as_ref()
                .map(Listeners::listening)
                .unwrap_or_default(),
            muted_here: self.muted(),
            muted_in_windows: self.muted_in_windows.load(Ordering::Relaxed),
            mic_slider_at_0: self.engine.shared().mic.get() == 0.0,
            other_output,
            numpad_keys_dead: numpad_keys_dead(&lock(&self.keys), num_lock_on()),
        }
    }

    fn on_news(&self, call: impl Fn() + Send + Sync + 'static) {
        let call = Box::new(call);
        *lock(&self.news) = Some(Told { call, known: None });
    }

    fn running_as_admin(&self) -> bool {
        self.admin
    }

    fn set_voice_cleanup(&self, on: bool) {
        let cleanup = &self.engine.shared().cleanup;
        cleanup.store(on, Ordering::Relaxed);
    }

    fn set_mute_sound(&self, on: bool) {
        let mute_sound = &self.engine.shared().mute_sound;
        mute_sound.store(on, Ordering::Relaxed);
    }

    fn give_back_memory(&self) {
        memory::give_back();
        // Or Windows might put them on the disk, and a press would have to wait for its sound.
        for sound in self.engine.sounds() {
            memory::keep_ready(&sound);
        }
    }

    fn window_shows(&self, shows: bool) {
        self.engine.window_shows(shows);
    }

    fn starts_with_windows(&self) -> bool {
        self.autostart.as_deref().is_some_and(Autostart::is_on)
    }

    fn start_with_windows(&self, on: bool) -> bool {
        let Some(autostart) = &self.autostart else {
            return false;
        };
        let done = autostart.set(on);
        if let Err(error) = &done {
            note(format_args!(
                "Can't change whether Windows starts it: {error}"
            ));
        }
        done.is_ok()
    }

    fn open(&self, what: Open) -> Result<(), String> {
        let address = address(what, &self.folder);
        if shell_open(&address) {
            Ok(())
        } else {
            Err(address.to_string_lossy().into_owned())
        }
    }

    fn close(&self) {
        drop(lock(&self.listeners).take());
        drop(lock(&self.hotkeys).take());
        self.engine.stop_all();
        self.engine.shutdown();
        *lock(&self.speaker) = VolumeInUse::default();
    }
}

/// Opens it as a double click would. False if Windows couldn't.
fn shell_open(address: &OsStr) -> bool {
    let address = HSTRING::from(address);
    let done = unsafe { ShellExecuteW(None, w!("open"), &address, None, None, SW_SHOWNORMAL) };
    // Above 32 it has worked. The type is a leftover from long ago.
    done.0 as usize > 32
}

/// Whether this program runs as administrator.
fn elevated() -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let size = size_of::<TOKEN_ELEVATION>() as u32;
    let mut written = 0;
    let asked = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size,
            &mut written,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    asked.is_ok() && elevation.TokenIsElevated != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::testing::{noise, pad_with_wav};
    use crate::audio::{
        Ears, InUse, engine_with_ears, engine_without_a_window, engine_without_devices,
    };
    use crate::sound::mute_sound;
    use crate::status::status_line;
    use crate::support::wait_for;
    use crate::system::autostart::test_key::TestKey;
    use crate::system::memory::testing::{alone, in_memory};
    use std::sync::mpsc::RecvTimeoutError;
    use std::thread;

    #[test]
    fn the_saved_levels_and_the_clean_up_reach_the_sound() {
        let shared = Shared::default();
        let settings = Settings {
            mic_level: 100,
            soundboard_level: 50,
            friends_level: 100,
            voice_cleanup: false,
            mute_sound: false,
            ..Settings::default()
        };
        apply_settings(&shared, &settings, false);
        assert!((shared.mic.get() - 10.0).abs() < 0.001); // 20 dB
        assert!((shared.friends.get() - 3.981).abs() < 0.001); // 12 dB
        assert_eq!(shared.soundboard.get(), 0.25);
        assert!(!shared.cleanup.load(Ordering::Relaxed));
        assert!(!shared.mute_sound.load(Ordering::Relaxed));

        apply_settings(&shared, &Settings::default(), false);
        assert_eq!((shared.mic.get(), shared.friends.get()), (1.0, 1.0)); // at 50
        assert!(shared.cleanup.load(Ordering::Relaxed));
        assert!(shared.mute_sound.load(Ordering::Relaxed));
    }

    #[test]
    fn a_mic_that_was_muted_is_still_muted_after_a_crash_and_only_then() {
        for (muted, after_crash) in [(true, true), (true, false), (false, true)] {
            let folder = tempfile::tempdir().unwrap();
            // The mic opens with the first look at who is listening.
            let engine = engine_without_a_window(folder.path(), true);
            let settings = Settings {
                muted,
                ..Settings::default()
            };
            apply_settings(engine.shared(), &settings, after_crash);
            let backend = RealBackend::new(engine, folder.path().into(), true);
            let stays = muted && after_crash;
            assert_eq!(backend.muted(), stays, "before the mic opens");
            wait_for("mic", || backend.engine.status().mic.is_some());
            let line = status_line(&backend.facts()).text;
            assert_eq!(line == "Your mic is muted for friends.", stays, "{line}");
            backend.close();
        }
    }

    #[test]
    fn a_mute_key_that_bounces_is_one_press() {
        let (shared, last) = (Shared::default(), LastTime::default());
        let start = Instant::now();
        let muted_after = |ms| {
            press_mute(&shared, &last, start + Duration::from_millis(ms));
            shared.muted.load(Ordering::Relaxed)
        };
        assert!(muted_after(0));
        assert!(muted_after(29)); // the same press
        assert!(!muted_after(30));
        assert!(!muted_after(59));
        assert!(muted_after(60));
    }

    #[test]
    fn the_mute_key_reaches_the_voice_and_the_window() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        let backend = RealBackend::new(engine, folder.path().into(), false);
        let muted = || {
            let shared = backend.engine.shared().muted.load(Ordering::Relaxed);
            assert_eq!(
                (backend.muted(), backend.facts().muted_here),
                (shared, shared)
            );
            shared
        };
        assert!(!muted());
        act(
            &backend.engine,
            HotkeyAction::MuteMic,
            &LastTime::default(),
            &backend.muted_in_windows,
        );
        assert!(muted());
        act(
            &backend.engine,
            HotkeyAction::MuteMic,
            &LastTime::default(),
            &backend.muted_in_windows,
        );
        assert!(!muted());
        backend.set_muted(true); // the button in the window
        assert!(muted());
        backend.close();
    }

    /// What the headphones have played since the last look, and whether that was the notes that
    /// go down or up. The friends never get any of it.
    fn heard(ears: &Ears) -> Option<&'static str> {
        let friends = ears.friends(48_000);
        assert!(friends.iter().flatten().all(|sample| *sample == 0.0));
        let out = ears.headphones(48_000);
        if out.iter().flatten().all(|sample| *sample == 0.0) {
            return None;
        }
        let is = |muted| {
            // The limiter holds every frame back by 95.
            let mut notes = vec![0.0; 95];
            notes.extend(mute_sound(muted));
            notes.resize(out.len(), 0.0);
            let near = |(frame, note): (&[f32; 2], f32)| {
                frame.iter().all(|sample| (sample - note).abs() < 0.001)
            };
            out.iter().zip(notes).all(near)
        };
        match (is(true), is(false)) {
            (true, false) => Some("down"),
            (false, true) => Some("up"),
            _ => panic!("that's not the notes"),
        }
    }

    #[test]
    fn the_mute_key_and_the_button_are_heard() {
        let folder = tempfile::tempdir().unwrap();
        let (engine, ears) = engine_with_ears(folder.path());
        let backend = RealBackend::with(engine, folder.path().into(), true, |_| false);
        assert_eq!(heard(&ears), None, "nothing at the start");
        let key = |muted_at: &LastTime| {
            let in_windows = &backend.muted_in_windows;
            act(&backend.engine, HotkeyAction::MuteMic, muted_at, in_windows);
        };
        key(&LastTime::default());
        assert_eq!(heard(&ears), Some("down"));
        key(&LastTime::default());
        assert_eq!(heard(&ears), Some("up"));
        backend.set_muted(true); // the button in the window
        assert_eq!(heard(&ears), Some("down"));
        backend.set_muted(true);
        assert_eq!(heard(&ears), None, "it was muted already");
        backend.set_muted(false);
        assert_eq!(heard(&ears), Some("up"));

        // A press that is only the key bouncing.
        let muted_at = LastTime::default();
        muted_at.set(Instant::now() + Duration::from_secs(60));
        key(&muted_at);
        assert!(!backend.muted());
        assert_eq!(heard(&ears), None);

        // Without the tick there is no sound, and with it there is again.
        backend.set_mute_sound(false);
        key(&LastTime::default());
        backend.set_muted(false);
        assert_eq!(heard(&ears), None);
        backend.set_mute_sound(true);
        backend.set_muted(true);
        assert_eq!(heard(&ears), Some("down"));
        backend.close();
    }

    #[test]
    fn while_windows_has_the_mic_muted_the_notes_go_down_both_times() {
        let folder = tempfile::tempdir().unwrap();
        let (engine, ears) = engine_with_ears(folder.path());
        let backend = RealBackend::with(engine, folder.path().into(), true, |mic| mic.is_some());
        wait_for("mute", || backend.facts().muted_in_windows);
        assert_eq!(heard(&ears), None, "not for what Windows does by itself");
        // The button, on and off.
        for muted in [true, false] {
            backend.set_muted(muted);
            assert_eq!(heard(&ears), Some("down"), "{muted}");
        }
        // And the same with the key.
        for muted in [true, false] {
            act(
                &backend.engine,
                HotkeyAction::MuteMic,
                &LastTime::default(),
                &backend.muted_in_windows,
            );
            assert_eq!(backend.muted(), muted);
            assert_eq!(heard(&ears), Some("down"), "{muted}");
        }
        backend.close();
    }

    #[test]
    fn a_start_after_a_crash_is_muted_without_a_sound() {
        let folder = tempfile::tempdir().unwrap();
        let (engine, ears) = engine_with_ears(folder.path());
        let settings = Settings {
            muted: true,
            ..Settings::default()
        };
        apply_settings(engine.shared(), &settings, true);
        let backend = RealBackend::with(engine, folder.path().into(), true, |_| false);
        assert!(backend.muted());
        assert_eq!(heard(&ears), None);
        backend.close();
    }

    #[test]
    fn a_mic_that_windows_has_muted_is_a_fact_while_it_is_open() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_a_window(folder.path(), false);
        let muted = Arc::new(AtomicBool::new(true));
        let (in_windows, asked) = (muted.clone(), Arc::<Mutex<Vec<_>>>::default());
        let ids = asked.clone();
        let is_muted = move |mic: Option<String>| {
            lock(&ids).push(mic.clone());
            mic.is_some() && in_windows.load(Ordering::Relaxed)
        };
        let backend = RealBackend::with(engine, folder.path().into(), true, is_muted);
        let fact = || backend.facts().muted_in_windows;
        wait_for("look", || !lock(&asked).is_empty());
        assert!(!fact(), "no mic is open");
        backend.window_shows(true);
        wait_for("mute", fact);
        muted.store(false, Ordering::Relaxed);
        wait_for("end of the mute", || !fact());
        muted.store(true, Ordering::Relaxed);
        wait_for("mute", fact);
        backend.window_shows(false);
        wait_for("end of the mic", || !fact());
        let mic = backend.engine.devices().mics[0].id.clone();
        assert!(
            lock(&asked)
                .iter()
                .flatten()
                .all(|asked_about| *asked_about == mic)
        );
        backend.close();
    }

    #[test]
    fn it_notices_when_windows_plays_into_the_cable() {
        for cabled in [true, false] {
            let folder = tempfile::tempdir().unwrap();
            let engine = engine_without_a_window(folder.path(), cabled);
            let backend = RealBackend::new(engine, folder.path().into(), true);
            wait_for("list of devices", || {
                !backend.devices().headphones.is_empty()
            });
            assert_eq!(backend.facts().windows_plays_into_cable, cabled);
            backend.close();
        }
    }

    #[test]
    fn only_a_mic_slider_at_0_is_silence() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        let settings = Settings {
            mic_level: 0,
            ..Settings::default()
        };
        apply_settings(engine.shared(), &settings, false);
        let backend = RealBackend::new(engine, folder.path().into(), false);
        assert!(backend.facts().mic_slider_at_0);
        for (percent, silent) in [(1, false), (50, false), (0, true), (100, false)] {
            backend.set_slider(Slider::Mic, percent);
            assert_eq!(backend.facts().mic_slider_at_0, silent, "{percent}");
        }
        backend.close();
    }

    #[test]
    fn it_only_calls_for_what_is_new_for_the_next_run() {
        let calls = Arc::<AtomicU8>::default();
        let count = calls.clone();
        let call = move || {
            count.fetch_add(1, Ordering::Relaxed);
        };
        let (call, known) = (Box::new(call), None);
        let mut told = Told { call, known };
        let mut calls_after = |listened, mic: Option<&str>, muted| {
            let mic = mic.map(str::to_string);
            told.hear(Lasting {
                listened,
                mic,
                muted,
            });
            calls.load(Ordering::Relaxed)
        };
        // Something could have been new before anybody wanted to hear of it.
        assert_eq!(calls_after(false, None, false), 1);
        assert_eq!(calls_after(false, None, false), 1);
        assert_eq!(calls_after(true, None, false), 2);
        assert_eq!(calls_after(true, None, false), 2);
        assert_eq!(calls_after(true, Some("headset"), false), 3);
        assert_eq!(calls_after(true, Some("webcam"), false), 4);
        assert_eq!(calls_after(true, Some("webcam"), false), 4);
        assert_eq!(calls_after(true, Some("webcam"), true), 5);
        assert_eq!(calls_after(true, Some("webcam"), true), 5);
        assert_eq!(calls_after(true, Some("webcam"), false), 6);
    }

    #[test]
    fn it_calls_by_itself_once_and_then_only_for_news() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        let backend = RealBackend::new(engine, folder.path().into(), false);
        let (call, calls) = mpsc::channel();
        backend.on_news(move || call.send(()).unwrap());
        assert_eq!(calls.recv_timeout(Duration::from_secs(10)), Ok(()));
        // It has looked a few times more by then.
        let no_more = calls.recv_timeout(Duration::from_secs(1));
        assert_eq!(no_more, Err(RecvTimeoutError::Timeout));
        // A mute is news, also one by its hotkey.
        act(
            &backend.engine,
            HotkeyAction::MuteMic,
            &LastTime::default(),
            &backend.muted_in_windows,
        );
        assert_eq!(calls.recv_timeout(Duration::from_secs(10)), Ok(()));
        backend.close();
    }

    #[test]
    fn an_app_that_listened_in_an_earlier_run_counts() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        let backend = RealBackend::new(engine, folder.path().into(), true);
        assert_eq!(backend.facts().listening, Listening::Nobody);
        backend.close();
    }

    #[test]
    fn the_devices_are_open_while_the_window_shows() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_a_window(folder.path(), false);
        let backend = RealBackend::new(engine, folder.path().into(), false);
        let is_open = || backend.engine.status().mic.is_some();
        // There is no cable, so every look finds nobody.
        thread::sleep(Duration::from_millis(600));
        assert!(!is_open());
        assert_eq!(backend.facts().mic, MicFact::Fine, "nobody misses it");
        backend.window_shows(true);
        wait_for("mic", is_open);
        backend.window_shows(false);
        wait_for("end of it", || !is_open());
        backend.close();
    }

    /// Windows doesn't know this cable, so every look fails.
    #[test]
    fn the_devices_are_open_when_nobody_can_tell_who_listens() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_a_window(folder.path(), true);
        let backend = RealBackend::new(engine, folder.path().into(), false);
        wait_for("mic", || backend.engine.status().mic.is_some());
        backend.close();
    }

    /// The entry is in keys of the test's own.
    #[test]
    fn starting_with_windows_reaches_the_entry() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        let mut backend = RealBackend::new(engine, folder.path().into(), false);
        let key = TestKey::new();
        backend.autostart = Some(Arc::new(key.autostart(r"C:\a\Soundboard.exe")));
        assert!(!backend.starts_with_windows());
        assert!(backend.start_with_windows(true));
        assert!(backend.starts_with_windows());
        let command = r#""C:\a\Soundboard.exe" --hidden"#;
        assert_eq!(key.entry().as_deref(), Some(command));
        // It asks Windows every time.
        key.task_manager_says(3);
        assert!(!backend.starts_with_windows());
        assert!(backend.start_with_windows(false));
        assert_eq!(key.entry(), None);
        // Too long for Windows, so it doesn't work.
        let long = format!(r"C:\{}", "x".repeat(300));
        backend.autostart = Some(Arc::new(key.autostart(long)));
        assert!(!backend.start_with_windows(true));
        // Without knowing where the exe is, it's never on.
        backend.autostart = None;
        assert!(!backend.starts_with_windows());
        assert!(!backend.start_with_windows(true));
        backend.close();
    }

    #[test]
    fn without_headphones_the_speaker_says_0_and_does_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        let backend = RealBackend::new(engine, folder.path().into(), false);
        backend.set_slider(Slider::Speaker, 80);
        assert_eq!(backend.slider(Slider::Speaker), 0);
        assert_eq!(backend.levels().speaker, 0.0);
        backend.close();
    }

    #[test]
    fn giving_memory_back_leaves_the_sounds_in_it() {
        let _alone = alone();
        let folder = tempfile::tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        // One that is in memory as a whole, and one that is longer than 30 seconds.
        for (id, seconds) in [(1, 2), (2, 31)] {
            let samples = noise(seconds * crate::audio::RATE as usize);
            let pad = pad_with_wav(folder.path(), id, 1, &samples);
            engine.put_pad(&pad).unwrap();
        }
        let backend = RealBackend::new(engine, folder.path().into(), false);
        let unused = vec![1i16; 2 * 1024 * 1024]; // 4 MB
        // Windows sometimes leaves what was written just before, so once isn't always enough.
        wait_for("memory given back", || {
            backend.give_back_memory();
            in_memory(&unused).0 <= 4
        });
        let sounds = backend.engine.sounds();
        assert_eq!(sounds.len(), 4, "two pads and two notes");
        for sound in sounds {
            let (there, pages) = in_memory(&sound);
            assert_eq!(there, pages, "{} samples", sound.len());
        }
        backend.close();
    }

    /// Nothing is opened here: only the addresses are looked at.
    #[test]
    fn only_these_three_places_are_ever_opened() {
        let folder = Path::new("made-up");
        for (what, expected) in [
            (Open::CablePage, "https://vb-audio.com/Cable/"),
            (Open::SoundSettings, "ms-settings:sound"),
            (Open::SoundsFolder, "made-up\\sounds"),
        ] {
            assert_eq!(address(what, folder), expected);
        }
    }

    #[test]
    fn a_mic_is_only_missing_once_a_slow_one_would_be_there() {
        let status = |mic: Option<bool>, mic_blocked| AudioStatus {
            mic: mic.map(|fallback| InUse {
                id: "a".into(),
                name: "Headset".into(),
                fallback,
                is_windows_default: true,
                is_speakers: false,
            }),
            mic_blocked,
            ..AudioStatus::default()
        };
        // The first packet of a Bluetooth headset may take 5 seconds.
        let (soon, late) = (Duration::from_millis(5_999), Duration::from_secs(6));
        assert_eq!(mic_fact(&status(Some(false), false), soon), MicFact::Fine);
        assert_eq!(mic_fact(&status(None, false), soon), MicFact::Fine);
        assert_eq!(mic_fact(&status(None, false), late), MicFact::Missing);
        let other = MicFact::FellBackTo("Headset".into());
        assert_eq!(mic_fact(&status(Some(true), false), soon), other);
        // One that is open but dead helps nobody.
        assert_eq!(mic_fact(&status(Some(true), false), late), MicFact::Missing);
        // Waiting makes no difference to one that Windows blocks.
        assert_eq!(mic_fact(&status(None, true), soon), MicFact::Blocked);
        assert_eq!(mic_fact(&status(None, true), late), MicFact::Blocked);
    }
}

//! Who records from the cable right now, as Windows' sound sessions tell it. It looks a few times
//! a second instead of having Windows report changes: that costs next to nothing, and nothing can
//! be missed after sleep or when Windows' sound starts again. Looking opens no stream.

use crate::log::note;
use crate::status::Listening;
use crate::system::allow_com;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::ptr;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    AudioSessionState, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2,
    IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR, Result, w};

/// From one look to the next.
const EVERY: Duration = Duration::from_millis(250);

/// How long the end of `Listeners` waits for a look that goes on. When Windows' sound hangs, that
/// can take for ever.
const PATIENCE: Duration = Duration::from_millis(800);

/// The most characters of an app's name, so that the bottom line has room for it.
const NAME: usize = 40;

/// For an app that has no name to show.
const UNNAMED: &str = "An app";

/// Windows' sound settings, the new ones and the old ones. They record to show how loud a mic is,
/// but only while the user looks at them.
const SOUND_SETTINGS: [&str; 2] = ["SystemSettings.exe", "rundll32.exe"];

/// Parts of Windows that run without the user looking at anything, or never record.
const OF_WINDOWS: [&str; 3] = ["svchost.exe", "audiodg.exe", "SndVol.exe"];

/// Only the inside of another app.
const INSIDE_ANOTHER: &str = "msedgewebview2.exe";

/// Looks who records from the cable, until it is dropped.
pub struct Listeners {
    listening: Arc<Mutex<Listening>>,
    /// Dropping this ends the thread.
    stop: Option<mpsc::Sender<()>>,
    /// The thread holds the other end until everything else of it is gone.
    ended: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

/// A panic ends the whole app, so it doesn't matter if one happened under a lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Listeners {
    /// `cable` gives Windows' id of the end that apps record from, at every look. `ever` is
    /// whether an app has listened in an earlier run. `after` runs after every look, once
    /// `listening` says what it has found. It also hears whether anyone may be listening. That's
    /// true for Windows' sound settings as well, and when the look has failed.
    pub fn start(
        cable: impl Fn() -> Option<String> + Send + 'static,
        ever: bool,
        after: impl FnMut(&Listening, bool) + Send + 'static,
    ) -> Listeners {
        let make = move || {
            let mut windows = Sessions::default();
            move || windows.look(cable().as_deref())
        };
        Listeners::start_with(make, ever, after)
    }

    /// `make` is called on the new thread, for what does the looking. It may hold what can't go
    /// from one thread to another.
    fn start_with<L: FnMut() -> Result<Found>>(
        make: impl FnOnce() -> L + Send + 'static,
        ever: bool,
        after: impl FnMut(&Listening, bool) + Send + 'static,
    ) -> Listeners {
        let mut heard = Heard::new(ever);
        let listening = Arc::new(Mutex::new(heard.listening.clone()));
        let (stop, stopped) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        let shared = listening.clone();
        let thread = thread::Builder::new()
            .name("listeners".into())
            .spawn(move || {
                let _end = end;
                let (mut look, mut after) = (make(), after);
                loop {
                    if let Some(trouble) = heard.take(look()) {
                        note(trouble);
                    }
                    lock(&shared).clone_from(&heard.listening);
                    after(&heard.listening, heard.anyone());
                    if stopped.recv_timeout(EVERY) != Err(RecvTimeoutError::Timeout) {
                        break;
                    }
                }
            })
            .expect("can't start the thread that looks who is listening");
        Listeners {
            listening,
            stop: Some(stop),
            ended,
            thread: Some(thread),
        }
    }

    /// As of the last look.
    pub fn listening(&self) -> Listening {
        lock(&self.listening).clone()
    }
}

impl Drop for Listeners {
    fn drop(&mut self) {
        drop(self.stop.take());
        // It takes one look at most. A thread that hangs in one is left behind.
        let ended = self.ended.recv_timeout(PATIENCE) == Err(RecvTimeoutError::Disconnected);
        if ended && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Who a program is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Who {
    /// An app, and what it's called.
    App(String),
    /// Windows' sound settings. They are someone who listens, but not an app, so nothing names
    /// them.
    SoundSettings,
    /// Another part of Windows, which doesn't count.
    Nobody,
}

/// Who records right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Found {
    /// The names of the apps, each once, from A to Z.
    apps: Vec<String>,
    sound_settings: bool,
}

/// What the looks have found so far.
struct Heard {
    listening: Listening,
    /// An app has listened, in this run or an earlier one.
    ever: bool,
    /// In the last look, Windows' sound settings did.
    sound_settings: bool,
    /// The last look failed.
    in_trouble: bool,
}

impl Heard {
    fn new(ever: bool) -> Heard {
        let listening = match ever {
            true => Listening::Nobody,
            false => Listening::NotYet,
        };
        Heard {
            listening,
            ever,
            sound_settings: false,
            in_trouble: false,
        }
    }

    /// Takes in what a look has found. Gives back what the log should hear of it, which is only
    /// the first failure of a row.
    fn take(&mut self, found: Result<Found>) -> Option<String> {
        let (found, trouble) = match found {
            Ok(found) => (found, None),
            Err(error) => {
                let text = format!("Can't see which app is listening: {error}");
                (Found::default(), Some(text))
            }
        };
        let apps = found.apps;
        self.sound_settings = found.sound_settings;
        self.ever |= !apps.is_empty();
        self.listening = match apps.is_empty() {
            false => Listening::By(apps),
            true if self.ever => Listening::Nobody,
            true => Listening::NotYet,
        };
        let was_in_trouble = std::mem::replace(&mut self.in_trouble, trouble.is_some());
        trouble.filter(|_| !was_in_trouble)
    }

    /// Whether anyone may be listening, as of the last look. Windows' sound settings are where
    /// the user looks to see whether it works, and without the mic their meter would stay flat.
    fn anyone(&self) -> bool {
        self.in_trouble || self.sound_settings || matches!(self.listening, Listening::By(_))
    }
}

/// One program's sound on a device.
struct Session {
    state: AudioSessionState,
    process: u32,
}

/// Who among these records right now. `own` is the soundboard's process, and `who` says who
/// another one is.
fn recording(sessions: &[Session], own: u32, who: impl FnMut(u32) -> Who) -> Found {
    let recording = sessions
        .iter()
        .filter(|session| session.state == AudioSessionStateActive)
        .map(|session| session.process)
        // 0 is Windows' own for its sounds.
        .filter(|process| *process != 0 && *process != own);
    let mut found = Found::default();
    for who in recording.map(who) {
        match who {
            Who::App(name) => found.apps.push(name),
            Who::SoundSettings => found.sound_settings = true,
            Who::Nobody => {}
        }
    }
    let names = &mut found.apps;
    names.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));
    names.dedup();
    found
}

/// Who runs this file. `path` may be only its name, or nothing if Windows doesn't say. An app is
/// called what the file says about itself, and that's `description`.
fn who_runs(path: Option<&str>, description: impl FnOnce() -> Option<String>) -> Who {
    let Some(file) = path.and_then(|path| Path::new(path).file_name()?.to_str()) else {
        return Who::App(UNNAMED.into());
    };
    let is = |name: &str| file.eq_ignore_ascii_case(name);
    if SOUND_SETTINGS.into_iter().any(is) {
        return Who::SoundSettings;
    }
    if OF_WINDOWS.into_iter().any(is) {
        return Who::Nobody;
    }
    if is(INSIDE_ANOTHER) {
        return Who::App(UNNAMED.into());
    }
    let stem = match Path::new(file).extension() {
        Some(end) if end.eq_ignore_ascii_case("exe") => &file[..file.len() - 4],
        _ => file,
    };
    let described = description().and_then(|text| tidy(&text));
    Who::App(described.or_else(|| tidy(stem)).unwrap_or(UNNAMED.into()))
}

/// A text from outside, made fit to show. `None` if nothing is left of it.
fn tidy(text: &str) -> Option<String> {
    let plain: String = text.chars().filter(|c| !c.is_control()).collect();
    let plain = plain.trim();
    let mut short: String = plain.chars().take(NAME).collect();
    if short.len() < plain.len() {
        short.pop();
        short.push('…');
    }
    (!short.is_empty()).then_some(short)
}

/// The real looking. It keeps what would be a waste to ask for again.
#[derive(Default)]
struct Sessions {
    /// The device's id, and Windows' list of the sound on it.
    open: Option<(String, IAudioSessionManager2)>,
    /// By process, for as long as it's on that list.
    known: HashMap<u32, Who>,
}

impl Sessions {
    /// Who records from this device right now. Without a device that's nobody.
    fn look(&mut self, device: Option<&str>) -> Result<Found> {
        let Some(device) = device else {
            self.open = None;
            return Ok(Found::default());
        };
        let sessions = self.sessions(device).inspect_err(|_| self.open = None)?;
        let listed = |process: &u32| sessions.iter().any(|session| session.process == *process);
        self.known.retain(|process, _| listed(process));
        Ok(recording(&sessions, std::process::id(), |process| {
            let who = self.known.entry(process);
            who.or_insert_with(|| who_is(process)).clone()
        }))
    }

    /// The sound on the device, one for each program.
    fn sessions(&mut self, device: &str) -> Result<Vec<Session>> {
        if self.open.as_ref().is_none_or(|(id, _)| id != device) {
            self.open = Some((device.into(), manager(device)?));
        }
        let Some((_, manager)) = &self.open else {
            return Ok(Vec::new());
        };
        // Each of these is only what there is right now.
        let list = unsafe { manager.GetSessionEnumerator() }?;
        let count = unsafe { list.GetCount() }?;
        // One that ends while it is being asked about is left out.
        let one = |number| -> Result<Session> {
            unsafe {
                let session: IAudioSessionControl2 = list.GetSession(number)?.cast()?;
                Ok(Session {
                    state: session.GetState()?,
                    process: session.GetProcessId()?,
                })
            }
        };
        Ok((0..count).filter_map(|number| one(number).ok()).collect())
    }
}

fn manager(device: &str) -> Result<IAudioSessionManager2> {
    allow_com();
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDevice(&HSTRING::from(device))?;
        device.Activate(CLSCTX_ALL, None)
    }
}

/// Who the process is, by the file that it runs.
fn who_is(process: u32) -> Who {
    if let Some(path) = path_of(process) {
        return who_runs(Some(&path), || description(&path));
    }
    let mut programs = programs().into_iter();
    let file = programs.find_map(|(other, file)| (other == process).then_some(file));
    who_runs(file.as_deref(), || None)
}

/// The file that the process runs, if Windows says.
fn path_of(process: u32) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) }.ok()?;
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    let found = unsafe {
        let path = PWSTR(path.as_mut_ptr());
        QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path, &mut length)
    };
    let _ = unsafe { CloseHandle(process) };
    found.ok()?;
    Some(String::from_utf16_lossy(path.get(..length as usize)?))
}

/// Every process and the name of the file that it runs, without the folder. Windows lists those
/// that can't be asked as well.
fn programs() -> Vec<(u32, String)> {
    let mut programs = Vec::new();
    let Ok(list) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return programs;
    };
    let mut program = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..PROCESSENTRY32W::default()
    };
    let mut found = unsafe { Process32FirstW(list, &mut program) };
    while found.is_ok() {
        let file = &program.szExeFile;
        let end = file.iter().position(|c| *c == 0).unwrap_or(file.len());
        let file = String::from_utf16_lossy(&file[..end]);
        programs.push((program.th32ProcessID, file));
        found = unsafe { Process32NextW(list, &mut program) };
    }
    let _ = unsafe { CloseHandle(list) };
    programs
}

/// What the file's version information calls it, in the first language that it lists.
fn description(path: &str) -> Option<String> {
    let file = HSTRING::from(path);
    let size = unsafe { GetFileVersionInfoSizeW(&file, None) };
    if size == 0 {
        return None;
    }
    // In units of 4 bytes, so that what is found inside is where it may be read.
    let mut info = vec![0u32; (size as usize).div_ceil(4)];
    unsafe { GetFileVersionInfoW(&file, None, size, info.as_mut_ptr().cast()) }.ok()?;

    // Each language is two numbers: the language and its code page.
    let (languages, bytes) = value(&info, w!("\\VarFileInfo\\Translation"), 1)?;
    if bytes < 4 {
        return None;
    }
    let [language, page] = unsafe { *languages.cast::<[u16; 2]>() };
    let name = format!("\\StringFileInfo\\{language:04x}{page:04x}\\FileDescription");
    let (text, length) = value(&info, PCWSTR(HSTRING::from(name).as_ptr()), 2)?;
    let text = unsafe { std::slice::from_raw_parts(text.cast::<u16>(), length) };
    let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    Some(String::from_utf16_lossy(&text[..end]))
}

/// One part of a file's version information, and its length, which is in bytes for numbers and in
/// characters for texts, so `unit` says how many bytes one of those takes. It points into `info`.
/// The length comes from the file, so it's cut to what is left of `info` from there.
fn value(info: &[u32], part: PCWSTR, unit: usize) -> Option<(*const c_void, usize)> {
    let mut found = ptr::null_mut();
    let mut length = 0;
    let there = unsafe { VerQueryValueW(info.as_ptr().cast(), part, &mut found, &mut length) };
    if !there.as_bool() {
        return None;
    }
    let at = (found as usize).checked_sub(info.as_ptr() as usize)?;
    let length = (length as usize).min(size_of_val(info).saturating_sub(at) / unit);
    (length > 0).then_some((found.cast_const(), length))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Cable, list};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{DeviceId, HostId};
    use std::io::{BufRead, BufReader, Write as _};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;
    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::Media::Audio::{AudioSessionStateExpired, AudioSessionStateInactive};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    use windows::core::Error;

    fn session(process: u32) -> Session {
        Session {
            state: AudioSessionStateActive,
            process,
        }
    }

    fn named(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// What a look finds when only these apps record.
    fn only(names: &[&str]) -> Found {
        Found {
            apps: named(names),
            sound_settings: false,
        }
    }

    #[test]
    fn names_every_app_once_from_a_to_z() {
        let sessions = [1, 2, 3, 4].map(session);
        let names = ["PUBG", "Discord", "Audacity", "Discord"];
        let found = recording(&sessions, 99, |process| {
            Who::App(names[process as usize - 1].into())
        });
        assert_eq!(found, only(&["Audacity", "Discord", "PUBG"]));
        // Small letters don't come after all the big ones.
        let names = ["obs", "Zoom", "Discord", "Discord"];
        let found = recording(&sessions, 99, |process| {
            Who::App(names[process as usize - 1].into())
        });
        assert_eq!(found, only(&["Discord", "obs", "Zoom"]));
    }

    #[test]
    fn only_those_that_record_right_now_count() {
        let sessions = [
            (AudioSessionStateInactive, 1),
            (AudioSessionStateActive, 2),
            (AudioSessionStateExpired, 3),
        ]
        .map(|(state, process)| Session { state, process });
        let found = recording(&sessions, 99, |process| Who::App(format!("App {process}")));
        assert_eq!(found, only(&["App 2"]));
    }

    #[test]
    fn the_soundboard_and_windows_sounds_dont_count() {
        let sessions = [0, 7, 8].map(session);
        let found = recording(&sessions, 7, |process| Who::App(format!("App {process}")));
        assert_eq!(found, only(&["App 8"]));
    }

    /// What the listeners make of it when these programs record, one look after the other.
    fn after_looks<const N: usize>(looks: [&[&str]; N]) -> [(Listening, bool); N] {
        let mut heard = Heard::new(false);
        looks.map(|files| {
            let sessions: Vec<_> = (0..files.len() as u32).map(|n| session(n + 1)).collect();
            let found = recording(&sessions, 99, |process| {
                let path = format!("C:\\Windows\\{}", files[process as usize - 1]);
                who_runs(Some(&path), || None)
            });
            assert_eq!(heard.take(Ok(found)), None);
            (heard.listening.clone(), heard.anyone())
        })
    }

    #[test]
    fn windows_sound_settings_are_someone_who_listens_but_no_app() {
        let expected = [
            (Listening::NotYet, true),
            (Listening::NotYet, false),
            (Listening::By(named(&["Discord"])), true), // they go without a name
            (Listening::Nobody, true),
            (Listening::Nobody, false),
        ];
        for file in ["SystemSettings.exe", "rundll32.exe", "RUNDLL32.EXE"] {
            let looks: [&[&str]; 5] = [&[file], &[], &[file, "Discord.exe"], &[file], &[]];
            assert_eq!(after_looks(looks), expected, "{file}");
        }
    }

    #[test]
    fn parts_of_windows_that_nobody_looks_at_are_nobody() {
        for file in ["svchost.exe", "audiodg.exe", "SndVol.exe", "sndvol.exe"] {
            let expected = [(Listening::NotYet, false)];
            assert_eq!(after_looks([&[file]]), expected, "{file}");
        }
    }

    #[test]
    fn an_app_is_called_what_its_file_says() {
        let called = |path: &str, description: Option<&str>| {
            let who = who_runs(Some(path), || description.map(String::from));
            let Who::App(name) = who else {
                panic!("{path} is {who:?}");
            };
            name
        };
        assert_eq!(called("C:\\a\\app-1.exe", Some("Discord")), "Discord");
        assert_eq!(called("C:\\a\\TslGame.exe", None), "TslGame");
        assert_eq!(called("C:\\a\\Voice.EXE", Some("  ")), "Voice");
        // What a file says about itself is a text from outside.
        assert_eq!(called("a.exe", Some(" \tOB\r\nS\u{7} \0")), "OBS");
        let long = "é".repeat(40);
        assert_eq!(called("a.exe", Some(&long)), long);
        let cut = format!("{}…", "é".repeat(39));
        assert_eq!(called("a.exe", Some(&"é".repeat(41))), cut);
        assert_eq!(called(&format!("C:\\{}.exe", "é".repeat(41)), None), cut);

        let unknown = || panic!("there is no file to ask");
        assert_eq!(who_runs(None, unknown), Who::App("An app".into()));
        // Only the inside of another app.
        for file in ["msedgewebview2.exe", "MSEdgeWebView2.exe"] {
            let path = format!("C:\\a\\{file}");
            assert_eq!(called(&path, Some("Microsoft Edge WebView2")), "An app");
        }
    }

    /// Most of Windows' own programs can't be asked which file they run.
    #[test]
    fn a_part_of_windows_that_cant_be_asked_doesnt_count() {
        let own = |(_, file): &(u32, String)| file.eq_ignore_ascii_case("svchost.exe");
        let own: Vec<_> = programs().into_iter().filter(own).collect();
        assert!(!own.is_empty(), "Windows runs without its own programs");
        for (process, _) in own {
            let who = who_is(process);
            // One that has ended meanwhile is nobody's any more.
            let there = programs().iter().any(|(other, _)| *other == process);
            assert!(who == Who::Nobody || !there, "{process} is {who:?}");
        }
    }

    #[test]
    fn an_app_that_cant_be_asked_goes_by_its_files_name() {
        // This one is always there, and Windows says nothing else about it.
        assert_eq!(who_is(4), Who::App("System".into()));
        assert_eq!(who_is(u32::MAX), Who::App("An app".into()), "nobody's");
    }

    #[test]
    fn a_files_description_is_read_from_the_file() {
        let windows = std::env::var("SystemRoot").unwrap();
        let found = description(&format!("{windows}\\System32\\kernel32.dll"));
        assert!(found.is_some_and(|text| !text.is_empty()));
        assert_eq!(description(&format!("{windows}\\no such file.exe")), None);
    }

    fn wait_for(listeners: &Listeners, wanted: &Listening) {
        let start = Instant::now();
        while listeners.listening() != *wanted {
            let now = listeners.listening();
            assert!(start.elapsed() < Duration::from_secs(10), "still {now:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Listeners whose looks find what was last put here, and how many looks there were.
    fn made_up(ever: bool) -> (Listeners, Arc<Mutex<Vec<String>>>, Arc<AtomicU32>) {
        let found = Arc::<Mutex<Vec<String>>>::default();
        let looks = Arc::<AtomicU32>::default();
        let (there, counted) = (found.clone(), looks.clone());
        let look = move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(Found {
                apps: there.lock().unwrap().clone(),
                ..Found::default()
            })
        };
        let listeners = Listeners::start_with(move || look, ever, |_, _| {});
        (listeners, found, looks)
    }

    #[test]
    fn first_nobody_yet_then_an_app_then_nobody() {
        let (listeners, found, looks) = made_up(false);
        assert_eq!(listeners.listening(), Listening::NotYet);
        *found.lock().unwrap() = named(&["Discord"]);
        wait_for(&listeners, &Listening::By(named(&["Discord"])));
        found.lock().unwrap().clear();
        wait_for(&listeners, &Listening::Nobody);

        // Dropping them ends the thread, and what it held goes with it.
        let start = Instant::now();
        drop(listeners);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(Arc::strong_count(&looks), 1);

        // An app has listened in an earlier run.
        let (listeners, _, looks) = made_up(true);
        assert_eq!(listeners.listening(), Listening::Nobody);
        let start = Instant::now();
        while looks.load(Ordering::SeqCst) < 2 {
            assert!(start.elapsed() < Duration::from_secs(10), "no second look");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(listeners.listening(), Listening::Nobody);
    }

    #[test]
    fn what_a_look_has_found_is_there_before_anybody_hears_of_it() {
        let look = || Ok(only(&["Discord"]));
        let (tell, told) = mpsc::channel();
        let (go_on, wait) = mpsc::channel::<()>();
        let after = move |now: &Listening, _: bool| {
            let _ = tell.send(now.clone());
            let _ = wait.recv();
        };
        let listeners = Listeners::start_with(move || look, false, after);
        // Goes before them if this fails. They wait for their thread, and that waits for this.
        let go_on = go_on;
        let now = told.recv().unwrap();
        assert_eq!(now, Listening::By(named(&["Discord"])));
        assert_eq!(listeners.listening(), now);
        // It comes after every look.
        drop(go_on);
        assert_eq!(told.recv(), Ok(now));
    }

    /// As when Windows' sound hangs. Turning the soundboard off doesn't wait for that.
    #[test]
    fn a_look_that_never_comes_back_is_left_behind() {
        let (tell, looking) = mpsc::channel();
        let look = move || -> Result<Found> {
            let _ = tell.send(());
            loop {
                thread::park();
            }
        };
        let listeners = Listeners::start_with(move || look, false, |_, _| {});
        looking.recv().unwrap();
        let (tell, dropped) = mpsc::channel();
        thread::spawn(move || {
            drop(listeners);
            let _ = tell.send(());
        });
        assert_eq!(dropped.recv_timeout(Duration::from_secs(3)), Ok(()));
    }

    #[test]
    fn a_look_that_failed_counts_as_someone() {
        let mut looks = 0;
        let look = move || {
            looks += 1;
            match looks {
                2 | 4 => Err(Error::from(E_FAIL)),
                3 => Ok(only(&["Discord"])),
                _ => Ok(Found::default()),
            }
        };
        let (tell, told) = mpsc::channel();
        let after = move |now: &Listening, anyone: bool| {
            let _ = tell.send((now.clone(), anyone));
        };
        let _listeners = Listeners::start_with(move || look, false, after);
        for expected in [
            (Listening::NotYet, false),
            (Listening::NotYet, true), // nobody can tell
            (Listening::By(named(&["Discord"])), true),
            (Listening::Nobody, true), // it may still be there
            (Listening::Nobody, false),
        ] {
            let next = told.recv_timeout(Duration::from_secs(10));
            assert_eq!(next, Ok(expected));
        }
    }

    #[test]
    fn trouble_is_noted_once() {
        let mut heard = Heard::new(false);
        let refused = || Err(Error::from(E_FAIL));
        let discord = || Ok(only(&["Discord"]));
        assert!(heard.take(refused()).is_some());
        assert_eq!(heard.listening, Listening::NotYet);
        assert_eq!(heard.take(refused()), None);
        assert_eq!(heard.take(discord()), None);
        assert_eq!(heard.listening, Listening::By(named(&["Discord"])));
        // It has answered in between, so this is new trouble. No names meanwhile.
        assert!(heard.take(refused()).is_some());
        assert_eq!(heard.listening, Listening::Nobody);
        assert_eq!(heard.take(refused()), None);
    }

    // What follows asks the real cable.

    fn the_cable() -> Cable {
        list().cable.expect("the cable isn't installed")
    }

    /// Only reads: no stream is opened.
    #[test]
    #[ignore = "asks the real cable"]
    fn a_look_at_the_real_cable_takes_little() {
        for end in &the_cable().all {
            let mut windows = Sessions::default();
            let start = Instant::now();
            let found = windows.look(Some(end)).expect("refused");
            let first = start.elapsed();
            let start = Instant::now();
            for _ in 0..100 {
                windows.look(Some(end)).expect("refused");
            }
            let each = start.elapsed() / 100;
            assert!(each < Duration::from_millis(5), "{each:?} for each look");
            let sessions = windows.sessions(end).expect("refused");
            let count = sessions.len();
            println!("{count} sessions: first look {first:?}, then {each:?} each, {found:?}");
            // Who all of them are, though only those that are active count.
            for session in sessions {
                let start = Instant::now();
                let who = who_is(session.process);
                let state = session.state.0;
                println!("    state {state}: {who:?} in {:?}", start.elapsed());
            }
        }
    }

    /// The user's voice is in the cable while their soundboard runs, and a test mustn't record it.
    fn nothing_plays_into(cable: &Cable) {
        let mut windows = Sessions::default();
        for end in cable.all.iter().filter(|end| **end != cable.recording) {
            let sessions = windows.sessions(end).expect("can't look at the cable");
            let playing = |session: &Session| session.state == AudioSessionStateActive;
            assert!(
                !sessions.iter().any(playing),
                "a program plays into the cable, try again when it's closed"
            );
        }
    }

    const SECOND_PROGRAM: &str = "system::listeners::tests::records_from_the_cable";
    /// Set for the second program only, so that it records for nobody else.
    const ASKED_FOR: &str = "SOUNDBOARD_RECORDS_FROM_THE_CABLE";
    const BEGUN: &str = "recording has begun";
    const ENDED: &str = "recording has ended";

    /// Records for 2 seconds and throws everything away.
    #[test]
    #[ignore = "only notices_a_program_that_records_from_the_cable starts it"]
    fn records_from_the_cable() {
        if std::env::var_os(ASKED_FOR).is_none() {
            return;
        }
        let cable = the_cable();
        nothing_plays_into(&cable);
        let id = DeviceId::new(HostId::Wasapi, &cable.recording);
        let device = cpal::default_host().device_by_id(&id).expect("gone");
        let format = device.default_input_config().expect("refused");
        let stream = device
            .build_input_stream_raw(
                format.config(),
                format.sample_format(),
                |_, _| {},
                |error| println!("{error}"),
                None,
            )
            .expect("refused");
        stream.play().expect("refused");
        let say = |word: &str| {
            println!("\n{word}");
            std::io::stdout().flush().unwrap();
        };
        say(BEGUN);
        thread::sleep(Duration::from_secs(2));
        drop(stream);
        say(ENDED);
        // It's still there for a while, so that only the end of the recording counts.
        thread::sleep(Duration::from_secs(2));
    }

    #[test]
    #[ignore = "records from the real cable, only while nothing plays into it"]
    fn notices_a_program_that_records_from_the_cable() {
        let cable = the_cable();
        nothing_plays_into(&cable);
        let recording = cable.recording.clone();
        let listeners = Listeners::start(move || Some(recording.clone()), false, |_, _| {});
        thread::sleep(Duration::from_millis(600));
        println!("before: {:?}", listeners.listening());

        let program = std::env::current_exe().unwrap();
        // It has no description, so it goes by its file's name.
        let name = tidy(program.file_stem().unwrap().to_str().unwrap()).unwrap();
        let mut second = Command::new(&program)
            .args(["--ignored", "--exact", SECOND_PROGRAM, "--nocapture"])
            .env(ASKED_FOR, "1")
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(second.stdout.take().unwrap()).lines();
        let mut until = |word: &str| lines.any(|line| line.unwrap().contains(word));
        let soon = |what: &str, done: &dyn Fn(Listening) -> bool| {
            let start = Instant::now();
            while !done(listeners.listening()) {
                let now = listeners.listening();
                assert!(
                    start.elapsed() < Duration::from_millis(600),
                    "{what}: {now:?}"
                );
                thread::sleep(Duration::from_millis(5));
            }
            println!(
                "{what} after {:?}: {:?}",
                start.elapsed(),
                listeners.listening()
            );
        };

        assert!(until(BEGUN), "the second program didn't record");
        soon(
            "its name",
            &|now| matches!(now, Listening::By(apps) if apps.contains(&name)),
        );
        assert!(until(ENDED), "the second program didn't get to the end");
        soon("nobody", &|now| now == Listening::Nobody);
        assert!(second.wait().unwrap().success());
    }
}

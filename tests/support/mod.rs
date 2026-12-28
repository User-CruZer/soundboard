//! A made-up backend and libraries for the window's tests. No sound device, no hotkey and
//! nothing of the user's: all files are in temporary folders.
#![allow(dead_code)] // each test file uses its own part of this

use eframe::egui;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use soundboard::app::App;
use soundboard::audio::{Cable, ClipError, DeviceInfo, DeviceList, Playing};
use soundboard::backend::{Backend, Levels, Open, Slider};
use soundboard::hotkeys::{Captured, HotkeyAction, HotkeyProblem};
use soundboard::library::{Library, LoadNote, Pad, PadId, Store};
use soundboard::status::{Facts, Listening};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// What the window has asked for, and what the backend answers.
#[derive(Default)]
pub struct Record {
    /// The pads of every `put_pad`, in order.
    pub put: Vec<PadId>,
    pub removed: Vec<PadId>,
    pub pressed: Vec<PadId>,
    pub stopped: usize,
    pub hotkeys: Vec<Vec<(HotkeyAction, String)>>,
    pub sliders: [u8; 4],
    pub playing: Vec<Playing>,
    /// The Soundboard meter's peak.
    pub level: f32,
    pub speaker_level: f32,
    pub mic_level: f32,
    /// How often `levels` was asked.
    pub level_calls: usize,
    /// Then the Speaker slider stays at 0, whatever is asked.
    pub no_headphones: bool,
    pub facts: Facts,
    pub admin: bool,
    /// Pads that `put_pad` refuses.
    pub broken: HashMap<PadId, ClipError>,
    /// Then `put_pad` panics.
    pub panics: bool,
    /// Hotkey texts that don't work.
    pub refused: HashMap<String, HotkeyProblem>,
    /// What every `put_pad` was given, in order.
    pub forms: Vec<Pad>,
    pub previewed: Vec<PadId>,
    /// The pad whose preview is playing.
    pub preview: Option<PadId>,
    /// The pads of every `stop_preview`.
    pub silenced: Vec<PadId>,
    pub muted: bool,
    pub devices: DeviceList,
    /// The mic and the headphones of every `set_devices`.
    pub picked: Vec<(Option<String>, Option<String>)>,
    /// How often a key was asked for.
    pub captures: usize,
    /// Where the capture that is going on wants its answer.
    pub capture: Option<mpsc::Sender<Captured>>,
    /// While set, only this many calls of `put_pad` come back. The others wait.
    pub let_through: Option<usize>,
    pub closed: usize,
    /// How often memory was given back.
    pub memory_given_back: usize,
    /// Then `close` hangs until this has a message or its sender is gone.
    pub close_hangs: Option<mpsc::Receiver<()>>,
    /// What the window wanted opened.
    pub opened: Vec<Open>,
    /// Then nothing can be opened, and this is what it was.
    pub cant_open: Option<String>,
    /// What the clean-up was last set to.
    pub cleanup: Option<bool>,
    /// The same for the sound at Mute mic.
    pub mute_sound: Option<bool>,
    /// What Windows does after signing in.
    pub starts_with_windows: bool,
    /// Then that can't be changed.
    pub cant_change_start: bool,
    /// How often the devices were asked for. Without a window only `App::tick` does that, once
    /// each time.
    pub device_calls: usize,
    /// What `window_shows` has said, without what it only said again.
    pub shows: Vec<bool>,
}

type Call = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct FakeBackend {
    record: Arc<Mutex<Record>>,
    /// What `on_news` was given last.
    call: Arc<Mutex<Option<Call>>>,
    folder: Arc<TempDir>,
    /// One for each app, held by it and its threads. It comes after `folder`, because fields are
    /// dropped in order: once nobody holds this, they have let go of the folder too.
    held: Arc<()>,
}

impl FakeBackend {
    pub fn new() -> FakeBackend {
        let facts = Facts {
            cable: true,
            voice_flowing: true,
            listening: Listening::By(vec!["Discord".into()]),
            ..Facts::default()
        };
        let record = Record {
            facts,
            ..Record::default()
        };
        FakeBackend {
            record: Arc::new(Mutex::new(record)),
            call: Arc::default(),
            folder: Arc::new(tempfile::tempdir().unwrap()),
            held: Arc::default(),
        }
    }

    pub fn record(&self) -> MutexGuard<'_, Record> {
        self.record.lock().unwrap()
    }

    pub fn pressed(&self) -> Vec<PadId> {
        self.record().pressed.clone()
    }

    /// The capture that is going on catches this.
    pub fn answer(&self, captured: Captured) {
        let answer = self.record().capture.take().expect("no capture");
        answer.send(captured).expect("nobody waits for the key");
    }

    /// Tells the app that there's something new to remember, as the real one does by itself.
    pub fn tell_news(&self) {
        let call = self.call.lock().unwrap().clone();
        call.expect("nobody wants to know")();
    }

    /// Another program has this key.
    pub fn taken_elsewhere(&self, key: &str) {
        let problem = HotkeyProblem::TakenByAnotherProgram;
        self.record().refused.insert(key.into(), problem);
    }

    /// The temporary folder that stands for `%APPDATA%\Soundboard`.
    pub fn folder(&self) -> &Path {
        self.folder.path()
    }

    pub fn store(&self) -> Store {
        Store::open(self.folder().join("data")).unwrap()
    }
}

impl Backend for FakeBackend {
    fn put_pad(&self, pad: &Pad) -> Result<(), ClipError> {
        let panics = self.record().panics;
        assert!(!panics, "made up");
        let mut record = self.record();
        record.put.push(pad.id);
        record.forms.push(pad.clone());
        let call = record.put.len();
        let start = Instant::now();
        while record.let_through.is_some_and(|allowed| call > allowed) {
            assert!(start.elapsed() < Duration::from_secs(20), "held for ever");
            drop(record);
            thread::sleep(Duration::from_millis(2));
            record = self.record();
        }
        match record.broken.get(&pad.id) {
            Some(error) => Err(*error),
            None => Ok(()),
        }
    }

    fn remove_pad(&self, id: PadId) {
        self.record().removed.push(id);
    }

    fn press(&self, id: PadId) {
        self.record().pressed.push(id);
    }

    fn preview(&self, id: PadId) {
        let mut record = self.record();
        record.previewed.push(id);
        record.preview = Some(id);
    }

    fn stop_preview(&self, id: PadId) {
        let mut record = self.record();
        record.silenced.push(id);
        record.preview = record.preview.filter(|preview| *preview != id);
    }

    fn previewing(&self) -> Option<PadId> {
        self.record().preview
    }

    fn capture_hotkey(&self) -> mpsc::Receiver<Captured> {
        let (answer, receiver) = mpsc::channel();
        let mut record = self.record();
        record.captures += 1;
        record.capture = Some(answer);
        receiver
    }

    fn stop_all(&self) {
        self.record().stopped += 1;
    }

    fn playing(&self) -> Vec<Playing> {
        self.record().playing.clone()
    }

    fn levels(&self) -> Levels {
        let mut record = self.record();
        record.level_calls += 1;
        Levels {
            speaker: record.speaker_level,
            mic: record.mic_level,
            soundboard: record.level,
        }
    }

    fn slider(&self, which: Slider) -> u8 {
        self.record().sliders[which as usize]
    }

    fn set_slider(&self, which: Slider, percent: u8) {
        let mut record = self.record();
        if which != Slider::Speaker || !record.no_headphones {
            record.sliders[which as usize] = percent;
        }
    }

    fn set_hotkeys(
        &self,
        wanted: Vec<(HotkeyAction, String)>,
    ) -> Vec<(HotkeyAction, HotkeyProblem)> {
        let mut record = self.record();
        let problems = wanted
            .iter()
            .filter_map(|(action, key)| Some((*action, *record.refused.get(key)?)))
            .collect();
        record.hotkeys.push(wanted);
        problems
    }

    fn muted(&self) -> bool {
        self.record().muted
    }

    fn set_muted(&self, muted: bool) {
        self.record().muted = muted;
    }

    fn devices(&self) -> DeviceList {
        let mut record = self.record();
        record.device_calls += 1;
        record.devices.clone()
    }

    fn set_devices(&self, mic: Option<String>, headphones: Option<String>) {
        self.record().picked.push((mic, headphones));
    }

    fn facts(&self) -> Facts {
        let record = self.record();
        Facts {
            muted_here: record.muted,
            mic_slider_at_0: record.sliders[Slider::Mic as usize] == 0,
            ..record.facts.clone()
        }
    }

    fn on_news(&self, call: impl Fn() + Send + Sync + 'static) {
        *self.call.lock().unwrap() = Some(Arc::new(call));
    }

    fn running_as_admin(&self) -> bool {
        self.record().admin
    }

    fn set_voice_cleanup(&self, on: bool) {
        self.record().cleanup = Some(on);
    }

    fn set_mute_sound(&self, on: bool) {
        self.record().mute_sound = Some(on);
    }

    fn open(&self, what: Open) -> Result<(), String> {
        let mut record = self.record();
        record.opened.push(what);
        record.cant_open.clone().map_or(Ok(()), Err)
    }

    fn starts_with_windows(&self) -> bool {
        self.record().starts_with_windows
    }

    fn start_with_windows(&self, on: bool) -> bool {
        let mut record = self.record();
        if record.cant_change_start {
            return false;
        }
        record.starts_with_windows = on;
        true
    }

    fn window_shows(&self, shows: bool) {
        let mut record = self.record();
        if record.shows.last() != Some(&shows) {
            record.shows.push(shows);
        }
    }

    fn give_back_memory(&self) {
        self.record().memory_given_back += 1;
    }

    fn close(&self) {
        let mut record = self.record();
        record.closed += 1;
        let hangs = record.close_hangs.take();
        drop(record);
        if let Some(hangs) = hangs {
            // Not for ever, so that a test that fails comes to an end.
            let _ = hangs.recv_timeout(Duration::from_secs(10));
        }
    }
}

/// The window in its harness. When it goes, it waits for the app's threads to end, or one of them
/// could still hold the temporary folder when the tests are over, and the folder would stay.
pub struct Window {
    /// `None` only while it is being dropped.
    harness: Option<Harness<'static, App<FakeBackend>>>,
    held: Weak<()>,
}

impl Deref for Window {
    type Target = Harness<'static, App<FakeBackend>>;

    fn deref(&self) -> &Self::Target {
        self.harness.as_ref().expect("the window is gone")
    }
}

impl DerefMut for Window {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.harness.as_mut().expect("the window is gone")
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.harness = None;
        let start = Instant::now();
        // Not for ever: a test that has failed may have left a thread held.
        while self.held.strong_count() > 0 && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(2));
        }
    }
}

pub const SIZE: [f32; 2] = [960.0, 528.0];
/// The harness draws inside a margin of its own, which the real window doesn't have.
pub const MARGIN: f32 = 8.0;

pub fn app(library: Library, note: LoadNote, backend: FakeBackend) -> App<FakeBackend> {
    let store = backend.store();
    let backend = FakeBackend {
        held: Arc::default(),
        ..backend
    };
    App::new(library, note, store, backend)
}

pub fn window_of(app: App<FakeBackend>, size: [f32; 2]) -> Window {
    let held = Arc::downgrade(&app.backend.held);
    let mut harness = Harness::builder()
        .with_size(size.map(|side| side + 2.0 * MARGIN))
        .build_ui_state(|ui, app: &mut App<FakeBackend>| app.draw(ui), app);
    harness.run_steps(2);
    Window {
        harness: Some(harness),
        held,
    }
}

/// Closes the window as eframe does, and gives back the app, which goes on without it.
pub fn close(mut window: Window) -> App<FakeBackend> {
    window.held = Weak::new(); // the app's threads go on as well
    let harness = window.harness.take().expect("the window is gone");
    let mut app = harness.into_state();
    app.leave_window();
    app
}

pub fn window_with(library: Library, backend: FakeBackend) -> Window {
    window_of(app(library, LoadNote::Fine, backend), SIZE)
}

pub fn window(library: Library) -> Window {
    window_with(library, FakeBackend::new())
}

pub fn window_as_admin(library: Library) -> Window {
    let backend = FakeBackend::new();
    backend.record().admin = true;
    window_with(library, backend)
}

/// A pad of one and a half seconds.
pub fn pad(id: u64, name: &str) -> Pad {
    Pad {
        id: PadId(id),
        name: name.to_string(),
        end: 72_000,
        frames: 72_000,
        file: format!("{id}.wav"),
        wave: vec![200; 28],
        ..Pad::default()
    }
}

/// One board, "My sounds", with pads 1, 2, 3 and so on.
pub fn library(names: &[&str]) -> Library {
    let mut library = Library::default();
    // So that the window opens with the pads.
    library.settings.setup_done = true;
    library.boards[0].pads = (1..).zip(names).map(|(id, name)| pad(id, name)).collect();
    library
}

pub fn empty() -> Library {
    library(&[])
}

/// "Memes" with "Air horn" and "Rimshot", and "Music" with nothing.
pub fn two_boards() -> Library {
    let mut library = library(&["Air horn", "Rimshot"]);
    library.boards[0].name = "Memes".into();
    library.add_board("Music");
    library
}

/// Steps the window until it is so, for what other threads do.
pub fn wait_until(window: &mut Window, what: &str, done: impl Fn(&mut Window) -> bool) {
    let start = Instant::now();
    loop {
        window.run_steps(1);
        if done(window) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until it is so, for when there's no window to step.
pub fn wait_for(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// The node with exactly this label is there.
pub fn shows(window: &Window, label: &str) -> bool {
    window.query_by_label(label).is_some()
}

#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        Err("the window only needs the path".into())
    }
}

/// Drops the files on the window, as Explorer would.
pub fn drop_files(window: &mut Window, paths: &[PathBuf]) {
    for path in paths {
        let file = Arc::new(Dropped(path.clone()));
        window.input_mut().dropped_files.push(file);
    }
    window.run_steps(1);
}

/// A file of the tests' own sounds, copied into the temporary folder.
pub fn fixture(backend: &FakeBackend, name: &str) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav");
    let to = backend.folder().join(name);
    std::fs::copy(from, &to).unwrap();
    to
}

pub const MIC: &str = "Microphone Array (Senary Audio)";
pub const HEADSET: &str = "Headset (WH-1000XM5 Hands-Free)";
pub const PHONES: &str = "Headphones (Senary Audio)";
pub const SPEAKERS: &str = "Speakers (Realtek High Definition Audio)";
pub const CABLE_NAME: &str = "CABLE Output (VB-Audio Virtual Cable)";
/// A PC with the cable, two mics, headphones and speakers. Windows uses the first of each.
pub fn devices() -> DeviceList {
    let device = |id: &str, name: &str, is_speakers| DeviceInfo {
        id: id.into(),
        name: name.into(),
        is_speakers,
    };
    DeviceList {
        mics: vec![device("mic", MIC, false), device("headset", HEADSET, false)],
        headphones: vec![
            device("phones", PHONES, false),
            device("speakers", SPEAKERS, true),
        ],
        cable: Some(Cable {
            playback: "cable in".into(),
            recording: "cable out".into(),
            all: vec!["cable in".into(), "cable out".into()],
        }),
        cable_name: Some(CABLE_NAME.into()),
        windows_mic: Some("mic".into()),
        windows_output: Some("phones".into()),
        last_real_mic: None,
    }
}

pub fn a_pc() -> FakeBackend {
    let backend = FakeBackend::new();
    backend.record().devices = devices();
    backend
}

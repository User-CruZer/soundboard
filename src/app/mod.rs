//! The app and its window, which can close and open again while the app goes on. Their thread is
//! the only one that changes and saves the library. Sounds are read, imported and picked on other
//! threads, which report back through a channel. In place of the pads there can be a page: the
//! settings or the setup guide.

mod boards;
mod closing;
mod controls;
pub mod icon;
mod importing;
mod levels;
mod loader;
mod pad_settings;
mod pads;
mod settings;
mod setup;
mod status_bar;
mod theme;

pub use closing::STILL_RUNNING;
pub use setup::{CableStep, cable_step, talk_hint};

use crate::audio::ClipError;
use crate::backend::{Backend, Slider};
use crate::hotkeys::{self, Captured, HotkeyAction, HotkeyProblem};
use crate::library::{
    BoardId, Library, LoadNote, OnClose, Pad, PadColor, PadId, Store, Trash, hotkey_owner,
};
use crate::log::note;
use crate::status::Listening;
use eframe::egui::{self, Key};
use importing::{Job, News, Reporter};
use loader::Loader;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// About 30 redraws a second while the window shows.
const REDRAW: Duration = Duration::from_millis(33);
const SAVE_AFTER: Duration = Duration::from_millis(500);
const SAVE_AGAIN_AFTER: Duration = Duration::from_secs(5);
const NOTICE_TIME: Duration = Duration::from_secs(5);
const COLORS: [PadColor; 8] = [
    PadColor::Tomato,
    PadColor::Amber,
    PadColor::Lime,
    PadColor::Mint,
    PadColor::Sky,
    PadColor::Iris,
    PadColor::Rose,
    PadColor::Sand,
];

/// What an administrator has to know, because the window doesn't even notice such a file.
const NO_DRAGGING: &str = "Windows blocks dragging files into programs that run as \
     administrator. Press Add sounds instead.";

/// What takes the place of the pads and of what is in the top bar.
enum Page {
    Settings,
    Setup(setup::Setup),
}

/// Texts that take the status line's place, 5 seconds each, one after the other.
#[derive(Default)]
struct Notices {
    waiting: VecDeque<String>,
    /// Since when the first one has been shown.
    since: Option<Instant>,
}

impl Notices {
    fn push(&mut self, text: String) {
        if !self.waiting.contains(&text) {
            self.waiting.push_back(text);
        }
    }

    /// Takes out a text that isn't true any more. If it showed, the next one gets its full time.
    fn take_back(&mut self, text: &str) {
        if self.waiting.front().is_some_and(|first| first == text) {
            self.since = None;
        }
        self.waiting.retain(|waiting| waiting != text);
    }

    /// Something else is shown for a while, and the first one gets its full time after that.
    fn hold(&mut self) {
        self.since = None;
    }

    /// What to show now.
    fn current(&mut self, now: Instant) -> Option<&str> {
        if self
            .since
            .is_some_and(|since| now.duration_since(since) >= NOTICE_TIME)
        {
            self.waiting.pop_front();
            self.since = None;
        }
        if !self.waiting.is_empty() {
            self.since.get_or_insert(now);
        }
        self.waiting.front().map(String::as_str)
    }
}

/// What the user wants from outside of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wish {
    /// To see the window. One that is there already comes to the front.
    Open,
    /// If an app would lose its mic, the user is asked first.
    TurnOff,
    /// Windows wants it to end, and nobody is asked.
    End,
}

/// Wishes from any thread. They reach the app with and without a window.
#[derive(Clone)]
pub struct Wishes {
    wishes: mpsc::Sender<Wish>,
    here: Here,
}

impl Wishes {
    pub fn send(&self, wish: Wish) {
        // Only fails when the app is gone.
        let _ = self.wishes.send(wish);
        self.here.wake();
    }
}

/// The context that the app runs in right now: each window has its own, and so has the time
/// without one. It's how any other thread wakes the app, after it has put what is new where
/// `tick` finds it.
#[derive(Clone, Default)]
struct Here(Arc<Mutex<Option<egui::Context>>>);

impl Here {
    fn lock(&self) -> MutexGuard<'_, Option<egui::Context>> {
        // A panic ends the whole app, so it doesn't matter if one happened under the lock.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(&self) {
        let ctx = self.lock().clone();
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }

    /// `false` if the app is there already.
    fn move_to(&self, ctx: &egui::Context) -> bool {
        let mut here = self.lock();
        if here.as_ref() == Some(ctx) {
            return false;
        }
        *here = Some(ctx.clone());
        true
    }
}

pub struct App<B: Backend> {
    pub library: Library,
    pub backend: B,
    store: Store,
    /// The library as it was last looked at, to notice changes.
    seen: Library,
    save_at: Option<Instant>,
    /// Copies of deleted sounds, which go once the library without them is saved.
    doomed: Vec<String>,
    /// The hotkeys as they were last registered. `None` to register them again.
    registered: Option<Vec<(HotkeyAction, String)>>,
    /// The ones that didn't work then, each with what was said about it, so that it's only said
    /// once, and no longer once it works.
    not_working: Vec<(HotkeyAction, String, String)>,
    notices: Notices,
    /// Pads whose sound can't be played.
    broken: HashMap<PadId, ClipError>,
    received: mpsc::Receiver<News>,
    news: mpsc::Sender<News>,
    wished: mpsc::Receiver<Wish>,
    wishes: mpsc::Sender<Wish>,
    closing: Arc<AtomicBool>,
    here: Here,
    /// The context of now has the fonts and colours.
    themed: bool,
    jobs: Option<mpsc::Sender<Job>>,
    /// Sounds that the import thread hasn't finished.
    importing: usize,
    /// Sounds since it last had nothing to do.
    batch: usize,
    /// The file dialog is open.
    choosing: bool,
    /// The file dialog as it starts out: it belongs to the window, once that is known.
    dialog: rfd::FileDialog,
    /// New pads take the colours in turn.
    next_color: usize,
    // What is on the screen.
    open: BoardId,
    renaming: Option<boards::Rename>,
    /// The open board, its place and the tabs' room when its tab was last brought into view.
    /// `None` to do that again.
    shown_tab: Option<(BoardId, usize, f32)>,
    deleting: Option<BoardId>,
    /// The question about closing that shows, and its answer until somebody asks for it.
    question: Option<closing::Question>,
    answered: Option<OnClose>,
    search: String,
    dragged: Option<PadId>,
    /// Where the Speaker, Mic and Soundboard meters are, from 0 to 1.
    meters: [f32; 3],
    /// The pad settings that are open, in place of the levels.
    editor: Option<pad_settings::Editor>,
    /// Where the key that is being caught will arrive.
    capture: Option<mpsc::Receiver<Captured>>,
    /// What the hotkey fields that show have to say.
    keys: controls::Keys,
    /// When a capture ended, while the keyboard is still being ignored.
    captured_at: Option<Instant>,
    trash: Trash,
    /// Until when the trash may hold something.
    trash_until: Option<Instant>,
    /// The name of the pad that was deleted last, and when, while the notice offers Undo.
    deleted: Option<(String, Instant)>,
    /// The thread that hands pads to the backend, from the first `tick` or `draw` on.
    loader: Option<Loader>,
    page: Option<Page>,
    /// The mic that is in use, to notice when it changes.
    mic_in_use: Option<String>,
    /// The guide has heard that mic. And its step about the stream has been open.
    heard_mic: bool,
    seen_stream: bool,
}

impl<B: Backend> App<B> {
    pub fn new(library: Library, note: LoadNote, store: Store, backend: B) -> App<B> {
        let (news, received) = mpsc::channel();
        let (wishes, wished) = mpsc::channel();
        let here = Here::default();
        backend.on_news({
            let here = here.clone();
            move || here.wake()
        });
        let mut notices = Notices::default();
        match note {
            LoadNote::UsedBackup => notices
                .push("Your settings file was damaged, so the last good copy was loaded.".into()),
            LoadNote::StartedFresh => notices.push(
                "Your settings files were damaged, so this is a fresh start. The old files are \
                 still in the Soundboard folder."
                    .into(),
            ),
            LoadNote::Fine | LoadNote::FirstRun => {}
        }
        let settings = &library.settings;
        backend.set_slider(Slider::Mic, settings.mic_level);
        backend.set_slider(Slider::Soundboard, settings.soundboard_level);
        backend.set_slider(Slider::Friends, settings.friends_level);
        let pads = library.boards.iter().map(|board| board.pads.len()).sum();
        let first_run = !library.settings.setup_done;
        let mut app = App {
            seen: library.clone(),
            open: library.boards.first().map(|b| b.id).unwrap_or_default(),
            library,
            backend,
            store,
            save_at: None,
            doomed: Vec::new(),
            registered: None,
            not_working: Vec::new(),
            notices,
            broken: HashMap::new(),
            received,
            news,
            wished,
            wishes,
            closing: Arc::default(),
            here,
            themed: false,
            jobs: None,
            importing: 0,
            batch: 0,
            choosing: false,
            dialog: rfd::FileDialog::new(),
            next_color: pads,
            renaming: None,
            shown_tab: None,
            deleting: None,
            question: None,
            answered: None,
            search: String::new(),
            dragged: None,
            meters: [0.0; 3],
            editor: None,
            capture: None,
            keys: controls::Keys::default(),
            captured_at: None,
            trash: Trash::default(),
            trash_until: None,
            deleted: None,
            loader: None,
            page: first_run.then(|| Page::Setup(setup::Setup::at(setup::Step::Cable))),
            mic_in_use: None,
            heard_mic: false,
            seen_stream: false,
        };
        if note == LoadNote::FirstRun {
            app.add_starters();
        }
        // An empty board says it as well, but not behind the guide.
        let board = app.library.boards.first();
        let is_empty = board.is_none_or(|board| board.pads.is_empty());
        if app.backend.running_as_admin() && (first_run || !is_empty) {
            app.notices.push(NO_DRAGGING.into());
        }
        app
    }

    pub fn wishes(&self) -> Wishes {
        Wishes {
            wishes: self.wishes.clone(),
            here: self.here.clone(),
        }
    }

    /// The oldest wish that nobody has seen to yet.
    pub(crate) fn next_wish(&self) -> Option<Wish> {
        self.wished.try_recv().ok()
    }

    /// Goes on in this window, which is new. Nothing has been drawn there yet.
    pub fn set_window(&mut self, window: &eframe::CreationContext) {
        self.backend.window_shows(true);
        self.meet(&window.egui_ctx);
        // Its first frame has the right fonts already.
        theme::install(&window.egui_ctx);
        self.themed = true;
        // The file dialog belongs to it, so that it can't get lost behind it.
        self.dialog = std::mem::take(&mut self.dialog).set_parent(window);
        // What was loud since the last window is over.
        self.backend.levels();
        self.meters = [0.0; 3];
        // A program that had one of the hotkeys may have ended since the last time.
        if !self.not_working.is_empty() {
            self.registered = None;
        }
    }

    /// The window closes, and the app goes on without it. What the user was in the middle of is
    /// over. What is open stays open, for the next window.
    pub fn leave_window(&mut self) {
        // A name that is still being typed is kept, as when clicking elsewhere.
        self.finish_renaming(true);
        self.leave_keys();
        // The next window has its own keyboard, where no caught key can still arrive.
        self.captured_at = None;
        self.deleting = None;
        self.question = None;
        self.answered = None;
        self.shown_tab = None;
        // A file dialog that is still open stays, and the next window can open its own.
        self.choosing = false;
        // Without the window nobody could stop a preview.
        if let Some(editor) = &self.editor {
            self.backend.stop_preview(editor.pad);
        }
        self.take_changes();
        if self.save_at.is_some() {
            self.save();
        }
        self.backend.window_shows(false);
    }

    /// The app goes on in this context. Has to come before anything is taken in: what another
    /// thread had for the app until now is found then, and whatever it has later wakes this one.
    fn meet(&mut self, ctx: &egui::Context) {
        if self.here.move_to(ctx) {
            self.themed = false;
        }
        if self.loader.is_none() {
            self.load_sounds();
        }
    }

    /// Called from `eframe::App::ui`.
    pub fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.meet(&ctx);
        // Not in `meet`, because eframe calls `logic` before the first `ui`.
        if !self.themed {
            theme::install(&ctx);
            ui.set_style(ctx.global_style());
            self.themed = true;
        }
        self.tick(&ctx);
        self.leave_capture_by_mouse(&ctx);
        self.ignore_caught_keys(&ctx);
        self.take_dropped(&ctx);
        if self.renaming.is_none()
            && self.deleting.is_none()
            && self.question.is_none()
            && ctx.input(|input| input.key_pressed(Key::Escape))
        {
            self.escape(&ctx);
        }

        if self.page.is_some() {
            self.page_bar(ui);
        } else {
            self.top_bar(ui);
        }
        self.status_bar(ui);
        if self.editor.is_some() {
            self.settings_panel(ui);
        } else {
            self.side_panel(ui);
        }
        match self.page {
            Some(Page::Settings) => self.settings_page(ui),
            Some(Page::Setup(_)) => self.setup_page(ui),
            None => self.board_panel(ui),
        }
        self.delete_question(&ctx);
        self.closing_question(&ctx);

        self.tick(&ctx);
        ctx.request_repaint_after(REDRAW);
    }

    /// Escape closes what is open: a pad's settings, the settings, or else it empties the search.
    /// The guide is only left by its buttons. A key that is being caught never gets here.
    fn escape(&mut self, ctx: &egui::Context) {
        // Otherwise Escape is for the list that is open.
        let is_for_a_list = egui::Popup::is_any_open(ctx);
        match self.page {
            Some(Page::Setup(_)) => {}
            Some(Page::Settings) => {
                if !is_for_a_list && !ctx.text_edit_focused() {
                    self.close_page();
                }
            }
            None if self.editor.is_none() => self.search.clear(),
            None if !is_for_a_list => self.close_editor(),
            None => {}
        }
    }

    /// Puts away what belongs to the pads, which a page takes the place of.
    fn leave_for_a_page(&mut self) {
        self.close_editor();
        self.finish_renaming(true);
        self.leave_keys();
        self.dragged = None;
        self.shown_tab = None;
    }

    fn close_page(&mut self) {
        self.leave_keys();
        self.page = None;
    }

    /// Takes in what the other threads report, and saves and registers what has changed.
    /// `draw` does this. While the window is minimized nothing draws it, so
    /// `eframe::App::logic` has to call this then, and `running::run` does while there is none.
    /// What has to be done later is asked for as a repaint.
    pub fn tick(&mut self, ctx: &egui::Context) {
        self.meet(ctx);
        self.take_news();
        self.take_capture();
        self.leave_capture_without_focus(ctx);
        self.remember();
        self.take_changes();
        self.watch_editor();
        // Not during a capture, which registering would end.
        if self.capture.is_none() {
            self.register_hotkeys();
        } else {
            ctx.request_repaint_after(REDRAW);
        }
        let now = Instant::now();
        if self.save_at.is_some_and(|at| at <= now) {
            self.save();
        }
        if let Some(at) = self.save_at {
            ctx.request_repaint_after(at.saturating_duration_since(now));
        }
        self.empty_trash(ctx, now);
    }

    /// Takes into the settings what the next run should know.
    fn remember(&mut self) {
        let settings = &mut self.library.settings;
        settings.muted = self.backend.muted();
        if !settings.app_has_listened && self.backend.facts().listening != Listening::NotYet {
            settings.app_has_listened = true;
        }
        let mic = self.backend.devices().last_real_mic;
        if mic.is_some() && mic != settings.last_real_mic {
            settings.last_real_mic = mic;
        }
    }

    /// Notices what has changed in the library, to save it and to tell the backend.
    fn take_changes(&mut self) {
        if self.library == self.seen {
            return;
        }
        if let Some(loader) = &self.loader {
            let pads = self.seen.boards.iter().flat_map(|board| &board.pads);
            let before: HashMap<PadId, &Pad> = pads.map(|pad| (pad.id, pad)).collect();
            for pad in self.library.boards.iter().flat_map(|board| &board.pads) {
                if before.get(&pad.id).is_some_and(|old| *old != pad) {
                    loader.changed(pad.clone());
                }
            }
        }
        self.seen = self.library.clone();
        self.save_at = Some(Instant::now() + SAVE_AFTER);
    }

    /// Takes a deleted pad from the backend, and out of what waits to go there.
    fn forget(&mut self, id: PadId) {
        if let Some(loader) = &self.loader {
            loader.remove(id);
        }
        self.backend.remove_pad(id);
        self.broken.remove(&id);
    }

    /// Takes in what is already there and saves it. Nothing new is started after this.
    pub fn close(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        self.take_news();
        // A name that is still being typed is kept, as when clicking elsewhere.
        self.finish_renaming(true);
        self.remember();
        if self.save_at.is_some() || self.library != self.seen {
            self.seen = self.library.clone();
            self.save();
        }
    }

    fn save(&mut self) {
        match self.store.save(&self.library) {
            Ok(()) => {
                self.save_at = None;
                self.delete_copies();
            }
            Err(error) => {
                note(format_args!("Saving failed: {error}"));
                self.notices
                    .push("Your changes couldn't be saved. Is the disk full?".into());
                self.save_at = Some(Instant::now() + SAVE_AGAIN_AFTER);
            }
        }
    }

    /// Deletes the app's copies of deleted sounds, and never anything outside its folder.
    fn delete_copies(&mut self) {
        for file in self.doomed.drain(..) {
            let in_use = self
                .library
                .boards
                .iter()
                .flat_map(|board| &board.pads)
                .any(|pad| pad.file == file);
            let bare = Path::new(&file)
                .file_name()
                .is_some_and(|name| name == file.as_str());
            if bare
                && !in_use
                && let Err(error) = fs::remove_file(self.store.sounds_dir().join(&file))
                && error.kind() != ErrorKind::NotFound
            {
                note(format_args!("Couldn't delete {file}: {error}"));
            }
        }
    }

    /// The hotkeys that the library asks for.
    fn wanted_hotkeys(&self) -> Vec<(HotkeyAction, String)> {
        let settings = &self.library.settings;
        let stop = settings.stop_hotkey.clone();
        let stop = stop.map(|key| (HotkeyAction::StopAll, key));
        let mute = settings.mute_hotkey.clone();
        let mute = mute.map(|key| (HotkeyAction::MuteMic, key));
        let pads = self.library.boards.iter().flat_map(|board| &board.pads);
        let pads = pads.filter_map(|pad| Some((HotkeyAction::Pad(pad.id), pad.hotkey.clone()?)));
        stop.into_iter().chain(mute).chain(pads).collect()
    }

    /// This action's hotkey, as it shows on its pad or button.
    fn shown_key(&self, action: HotkeyAction, hotkey: Option<&String>) -> theme::Key {
        let Some(hotkey) = hotkey else {
            return theme::Key::default();
        };
        let mut not_working = self.not_working.iter();
        theme::Key {
            label: hotkeys::label(hotkey),
            is_dead: not_working.any(|(other, key, _)| *other == action && key == hotkey),
        }
    }

    fn register_hotkeys(&mut self) {
        let wanted = self.wanted_hotkeys();
        if self.registered.as_ref() == Some(&wanted) {
            return;
        }
        let mut not_working = Vec::new();
        for (action, problem) in self.backend.set_hotkeys(wanted.clone()) {
            let Some((_, key)) = wanted.iter().find(|(other, _)| *other == action) else {
                continue;
            };
            let mut before = self.not_working.iter();
            let before = before.find(|(other, its, _)| *other == action && its == key);
            let said = before.map(|(_, _, said)| said.clone());
            let said = said.unwrap_or_else(|| {
                let name = match action {
                    HotkeyAction::Pad(id) => {
                        self.library.pad(id).map_or("", |pad| pad.name.as_str())
                    }
                    HotkeyAction::StopAll => "Stop all",
                    HotkeyAction::MuteMic => "Mute mic",
                };
                let key = hotkeys::label(key);
                let said = match problem {
                    HotkeyProblem::TakenByAnotherProgram => {
                        format!(
                            "Another program is using {key}, so {name} has no hotkey right now."
                        )
                    }
                    HotkeyProblem::NotAllowed => {
                        format!("{key} can't be a hotkey, so {name} has none right now.")
                    }
                };
                self.notices.push(said.clone());
                said
            });
            not_working.push((action, key.clone(), said));
        }
        for (_, _, said) in &self.not_working {
            if !not_working.iter().any(|(_, _, still)| still == said) {
                self.notices.take_back(said);
            }
        }
        self.not_working = not_working;
        self.registered = Some(wanted);
    }

    fn take_news(&mut self) {
        while let Ok(news) = self.received.try_recv() {
            match news {
                News::Loaded(id, loaded) => {
                    // Its board may have been deleted while it was being read.
                    if self.library.pad(id).is_none() {
                        self.backend.remove_pad(id);
                    } else {
                        self.mark(id, loaded);
                    }
                }
                News::Added {
                    board,
                    mut pad,
                    loaded,
                    has_color,
                } => {
                    if !has_color {
                        pad.color = COLORS[self.next_color % COLORS.len()];
                    }
                    self.next_color += 1;
                    // A starter sound keeps its hotkey if nothing else has it by now, not even
                    // a deleted pad that Undo can bring back.
                    let is_free = |key: &String| {
                        hotkey_owner(&self.library, key).is_none()
                            && !self.trash.has_hotkey(key, Instant::now())
                    };
                    pad.hotkey = pad.hotkey.take().filter(is_free);
                    self.mark(pad.id, loaded);
                    let added = format!("Added {}.", pad.name);
                    self.library.add_pad(board, *pad);
                    // With more than one file, the count going down says it.
                    if self.batch == 1 {
                        self.notices.push(added);
                    }
                    self.one_done();
                }
                News::Replaced { pad, sound } => {
                    self.replace_sound(pad, *sound);
                    self.one_done();
                }
                News::Failed(why) => {
                    note(format_args!("Not added: {why}"));
                    self.notices.push(why);
                    self.one_done();
                }
                News::Picked(pad, paths) => {
                    self.choosing = false;
                    match (pad, paths.into_iter()) {
                        (None, paths) => self.add_files(paths.collect()),
                        (Some(pad), mut paths) => {
                            if let Some(path) = paths.next() {
                                self.replace_file(pad, path);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Gives the pad the sound of the new file. All else stays as it was.
    fn replace_sound(&mut self, id: PadId, sound: Pad) {
        let Some(pad) = self.library.pad_mut(id) else {
            // Deleted meanwhile, so the new copy has no use. It goes with the next save.
            self.doomed.push(sound.file);
            self.save_at = Some(Instant::now());
            return;
        };
        self.doomed
            .push(std::mem::replace(&mut pad.file, sound.file));
        pad.frames = sound.frames;
        // The old start and end could lie behind the new end.
        (pad.start, pad.end) = (0, sound.frames);
        pad.wave = sound.wave;
        pad.auto_gain_db = sound.auto_gain_db;
    }

    fn one_done(&mut self) {
        self.importing = self.importing.saturating_sub(1);
        if self.importing == 0 {
            self.batch = 0;
        }
    }

    fn mark(&mut self, id: PadId, loaded: Result<(), ClipError>) {
        match loaded {
            Ok(()) => {
                self.broken.remove(&id);
            }
            Err(error) => {
                if self.broken.insert(id, error) != Some(error) {
                    note(format_args!("A pad's sound can't be played: {error:?}"));
                }
            }
        }
    }

    /// Plays the pad, or says why it can't.
    fn press(&mut self, id: PadId) {
        if !self.cant_play(id) {
            self.backend.press(id);
        }
    }

    /// Whether the pad's sound can't be played, which then is said.
    fn cant_play(&mut self, id: PadId) -> bool {
        let Some(error) = self.broken.get(&id) else {
            return false;
        };
        let name = self.library.pad(id).map_or("", |pad| pad.name.as_str());
        self.notices.push(match error {
            ClipError::Missing => format!("The sound file of {name} is missing."),
            ClipError::Damaged => format!("The sound file of {name} can't be read."),
        });
        true
    }

    fn reporter(&self) -> Reporter {
        Reporter {
            news: self.news.clone(),
            here: self.here.clone(),
            closing: self.closing.clone(),
        }
    }

    /// Reads the pads' sounds on a thread of its own, the first board first.
    fn load_sounds(&mut self) {
        let pads = self.library.boards.iter().flat_map(|board| &board.pads);
        let pads = pads.cloned().collect();
        let loader = Loader::start(pads, self.backend.clone(), self.reporter());
        self.loader = Some(loader);
    }
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) {
    thread::Builder::new()
        .name(name.into())
        .spawn(work)
        .expect("can't start a thread");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::{FakeBackend, app, empty};

    /// A real one would open on the user's screen, so this only does what its thread does.
    #[test]
    fn a_file_dialog_that_outlives_its_window_still_counts_and_isnt_in_the_way() {
        let mut app = app(empty(), LoadNote::Fine, FakeBackend::new());
        app.choosing = true;
        let dialog = app.reporter();
        app.leave_window();
        assert!(!app.choosing, "the next window can't open one");
        dialog.send(News::Picked(None, vec!["one.wav".into()]));
        app.tick(&egui::Context::default());
        assert_eq!(app.importing, 1);
    }

    #[test]
    fn notices_wait_in_line_for_5_seconds_each_and_none_is_queued_twice() {
        let mut notices = Notices::default();
        let start = Instant::now();
        let at = |seconds: f32| start + Duration::from_secs_f32(seconds);
        assert_eq!(notices.current(start), None);
        for text in ["one", "two", "one"] {
            notices.push(text.into());
        }
        // The time counts from when it is first shown.
        assert_eq!(notices.current(at(2.0)), Some("one"));
        assert_eq!(notices.current(at(6.9)), Some("one"));
        assert_eq!(notices.current(at(7.0)), Some("two"));
        assert_eq!(notices.current(at(11.9)), Some("two"));
        assert_eq!(notices.current(at(12.0)), None);
        notices.push("one".into());
        assert_eq!(notices.current(at(13.0)), Some("one"));
        // What comes after one that is taken back while it shows gets its full time.
        notices.push("two".into());
        notices.take_back("one");
        assert_eq!(notices.current(at(17.0)), Some("two"));
        assert_eq!(notices.current(at(21.9)), Some("two"));
        assert_eq!(notices.current(at(22.0)), None);
    }

    #[test]
    fn a_hotkey_that_works_again_is_no_longer_said_to_have_none() {
        let backend = FakeBackend::new();
        backend.taken_elsewhere("F8");
        backend.taken_elsewhere("F7");
        let mut app = app(empty(), LoadNote::Fine, backend.clone());
        let ctx = egui::Context::default();
        app.tick(&ctx);
        assert_eq!(app.notices.waiting.len(), 2);
        // The program that had F8 has ended, and the hotkeys are tried again.
        backend.record().refused.remove("F8");
        app.registered = None;
        app.tick(&ctx);
        assert_eq!(
            app.notices.waiting,
            ["Another program is using F7, so Mute mic has no hotkey right now."]
        );
    }
}

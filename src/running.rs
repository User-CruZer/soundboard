//! Runs the app: with its window while that shows, and without one in between. Without a window
//! the thread sleeps until there is something to take in or something is due.

use crate::app::{App, STILL_RUNNING, Wish};
use crate::backend::Backend;
use crate::library::OnClose;
use crate::log::note;
use crate::system::{Icon, tell};
use eframe::egui::{self, RawInput, ViewportBuilder, ViewportCommand};
use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, RECT, WAIT_FAILED, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentThreadId, INFINITE, SetEvent};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_REMOVE, RegisterRawInputDevices};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowPlacement, GetWindowRect, ICON_BIG, ICON_SMALL, MSG,
    MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostThreadMessageW,
    QS_ALLINPUT, SHOW_WINDOW_CMD, SM_CXICON, SM_CXSMICON, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED,
    SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetWindowPos, TranslateMessage, WINDOWPLACEMENT,
    WM_NULL, WM_SETICON, WPF_RESTORETOMAXIMIZED,
};
use windows::core::{BOOL, Error};

/// What the user is told when there is no window, before the reason.
pub const CANT_OPEN: &str = "The soundboard couldn't open its window.";
const BROKE: &str = "The window had to close, but the soundboard is still running. Click its icon \
     next to the clock to open it again.";
/// How long Windows waits for the app to end.
const PATIENCE: Duration = Duration::from_secs(2);

/// Runs the app until it's turned off: with its window while it shows, and without one in between.
/// Has to be called on the main thread. `hidden` starts without a window.
///
/// `look` is asked for every window. The place, the size and whether it's maximized only count
/// for the first one, unless the last one was where there is no screen any more.
///
/// `say` shows a note beside the clock.
///
/// `ending` is called as soon as the user or Windows ends it, while the window, if there is one,
/// is still there.
///
/// It only fails if the first window can't be opened at the start.
pub fn run<B: Backend>(
    app: &mut App<B>,
    hidden: bool,
    look: impl Fn() -> ViewportBuilder,
    say: impl Fn(&str),
    ending: impl Fn(),
) -> eframe::Result {
    let mut last = Last::default();
    let show = |app: &mut App<B>, wished| show(app, &mut last, wished, look(), &ending);
    keep_running(app, hidden, show, tell_later, say, &ending)
}

/// What `on_session_end` has to run: the app ends without a question, and so does the sound. The
/// sound alone wouldn't be enough, because after an installer the session goes on. The app hears of
/// it first, so that a sound driver that hangs can't keep a change from being saved. This comes back
/// when the sound has closed and `saved` hears that everything is saved, or after two seconds, so
/// that it's never in the way of Windows.
///
/// `ending` is called first of all, so that no crash can bring the soundboard back.
pub fn end_with_windows<B: Backend>(
    app: &App<B>,
    ending: impl Fn() + Send + 'static,
    saved: mpsc::Receiver<()>,
) -> impl FnMut() + Send + 'static {
    let (backend, wishes) = (app.backend.clone(), app.wishes());
    move || {
        let until = Instant::now() + PATIENCE;
        let left = || until.saturating_duration_since(Instant::now());
        ending();
        wishes.send(Wish::End);
        // On a thread of its own, so that it can't make Windows wait for longer than that.
        let (closing, closed) = mpsc::channel::<()>();
        let backend = backend.clone();
        thread::spawn(move || {
            backend.close();
            drop(closing);
        });
        let _ = closed.recv_timeout(left());
        let _ = saved.recv_timeout(left());
    }
}

/// `show` shows one window until it's closed. It hears whether the user has just wished for it.
/// `tell` hears what the user should know when there is no window later on, and `say` shows the
/// note about the icon. `ending` is only for being turned off without a window: with one, `show`
/// sees to that.
fn keep_running<B: Backend>(
    app: &mut App<B>,
    hidden: bool,
    mut show: impl FnMut(&mut App<B>, bool) -> eframe::Result<End>,
    mut tell: impl FnMut(String),
    mut say: impl FnMut(&str),
    ending: impl Fn(),
) -> eframe::Result {
    // The window that there was last, if one has been there since the app went on without.
    let mut window = match hidden {
        true => None,
        false => Some(show(app, false)?),
    };
    loop {
        if let Some(end) = window.take() {
            match end {
                End::TurnedOff => return Ok(()),
                End::Broke { error, .. } => tell(format!("{BROKE}\n{error}")),
                End::Closed => {}
            }
            if app.tells_about_icon() {
                say(STILL_RUNNING);
            }
            // The last window has left much behind that nobody uses now.
            app.backend.give_back_memory();
        }
        window = match without_a_window(app) {
            Wish::Open => match show(app, true) {
                Ok(end) => Some(end),
                Err(error) => {
                    tell(format!("{CANT_OPEN}\n{error}"));
                    None
                }
            },
            Wish::End => {
                ending();
                return Ok(());
            }
            Wish::TurnOff => {
                if app.wants_to_turn_off().is_some() {
                    ending();
                    return Ok(());
                }
                // There is something to ask first, which takes a window.
                match show(app, true) {
                    // There's nothing to tell. It turns off, or else nobody could turn it off.
                    Err(error)
                    | Ok(End::Broke {
                        error,
                        asking: true,
                    }) => {
                        note(format_args!("Couldn't ask before turning off: {error}"));
                        ending();
                        return Ok(());
                    }
                    Ok(end) => Some(end),
                }
            }
        };
    }
}

/// Tells the user on a thread of its own, because the app goes on meanwhile. One message box at a
/// time is enough: while one is open, the next message only goes into the log.
fn tell_later(what: String) {
    static TELLING: AtomicBool = AtomicBool::new(false);
    if !TELLING.swap(true, Ordering::SeqCst) {
        thread::spawn(move || {
            tell(&what);
            TELLING.store(false, Ordering::SeqCst);
        });
    } else {
        note(&what);
    }
}

// ---- without a window ----

/// Until the user wishes for something.
fn without_a_window<B: Backend>(app: &mut App<B>) -> Wish {
    leave_mouse_and_keyboard();
    let alarm = Arc::new(Alarm::new());
    let ctx = egui::Context::default();
    ctx.set_request_repaint_callback({
        let alarm = alarm.clone();
        move |wanted| alarm.ring_in(wanted.delay)
    });
    let input = RawInput {
        focused: false,
        ..RawInput::default()
    };
    loop {
        // Before the tick, so that nothing it asks for gets lost.
        alarm.start_over();
        // There is no window for what is in here.
        let _ = ctx.run_logic(&input, |ctx| app.tick(ctx));
        if let Some(wish) = app.next_wish() {
            return wish;
        }
        alarm.wait();
    }
}

/// winit asks Windows for everything that mouse and keyboard do, for an invisible window that
/// stays after the last real one. There it would pile up until the next one. egui uses it for
/// nothing that the app has.
fn leave_mouse_and_keyboard() {
    // Windows' numbers for what is on a desk, and for the mouse and the keyboard there.
    let leave = [2, 6].map(|usage| RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: usage,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    });
    // Fails if nobody has asked for it yet, which is just as good.
    let _ = unsafe { RegisterRawInputDevices(&leave, size_of::<RAWINPUTDEVICE>() as u32) };
}

/// What the thread sleeps on while there is no window.
struct Alarm {
    /// `None` is never.
    at: Mutex<Option<Instant>>,
    /// Set when that has become earlier. It is Windows' own kind of event, because Windows'
    /// messages have to wake the thread as well.
    earlier: OwnedHandle,
}

impl Alarm {
    fn new() -> Alarm {
        // One that is unset again as soon as it has woken the thread.
        let event = unsafe { CreateEventW(None, false, false, None) };
        let event = event.expect("Windows makes an event").0;
        Alarm {
            at: Mutex::default(),
            earlier: unsafe { OwnedHandle::from_raw_handle(event) },
        }
    }

    fn at(&self) -> MutexGuard<'_, Option<Instant>> {
        // A panic ends the whole app, so it doesn't matter if one happened under the lock.
        self.at.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn event(&self) -> HANDLE {
        HANDLE(self.earlier.as_raw_handle())
    }

    /// From any thread. The earliest time counts.
    fn ring_in(&self, delay: Duration) {
        // Some delays are as good as never.
        let Some(new) = Instant::now().checked_add(delay) else {
            return;
        };
        let mut at = self.at();
        if at.is_none_or(|old| new < old) {
            *at = Some(new);
            unsafe { SetEvent(self.event()) }.expect("the event is there as long as this");
        }
    }

    fn start_over(&self) {
        *self.at() = None;
    }

    /// Sleeps until it rings. Windows gets its answers meanwhile.
    fn wait(&self) {
        loop {
            answer_windows();
            let left = self
                .at()
                .map(|at| at.saturating_duration_since(Instant::now()));
            let milliseconds = match left {
                Some(Duration::ZERO) => return,
                // Rounded up, or it would wake too early and go round once more.
                Some(left) => u32::try_from(left.as_millis() + 1).unwrap_or(INFINITE - 1),
                None => INFINITE,
            };
            let (events, any) = ([self.event()], QS_ALLINPUT);
            let woken = unsafe {
                MsgWaitForMultipleObjectsEx(Some(&events), milliseconds, any, MWMO_INPUTAVAILABLE)
            };
            assert_ne!(woken, WAIT_FAILED, "{}", Error::from_thread());
        }
    }
}

/// Sees to Windows' messages for this thread. Every one that is only sent gets its answer here,
/// too, and whoever sends it waits for that.
fn answer_windows() {
    let mut message = MSG::default();
    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

// ---- with a window ----

/// How a window ended.
#[derive(Debug)]
enum End {
    /// The app goes on.
    Closed,
    /// By itself, for example because the graphics driver was renewed. The app goes on.
    /// `asking`: a question was still to be answered in it.
    Broke {
        error: eframe::Error,
        asking: bool,
    },
    TurnedOff,
}

/// What is left of the last window.
#[derive(Default)]
struct Last {
    /// It was there at all.
    opened: bool,
    turned_off: bool,
    /// A question showed in it when it was looked at last.
    asking: bool,
    place: Option<Place>,
}

impl Last {
    /// `ended` is what eframe says of it. What comes back is only an error if it never opened.
    fn end(&self, ended: eframe::Result) -> eframe::Result<End> {
        match ended {
            _ if self.turned_off => Ok(End::TurnedOff),
            Ok(()) => Ok(End::Closed),
            Err(error) if self.opened => Ok(End::Broke {
                error,
                asking: self.asking,
            }),
            Err(error) => Err(error),
        }
    }
}

/// Shows a window until it's closed. `wished` says that the user has asked for it just now.
fn show<B: Backend>(
    app: &mut App<B>,
    last: &mut Last,
    wished: bool,
    mut look: ViewportBuilder,
    ending: &dyn Fn(),
) -> eframe::Result<End> {
    *last = Last {
        place: last.place,
        ..Last::default()
    };
    let may_focus = look.active != Some(false);
    // It gets the exe's below. Without this it would have eframe's.
    look.icon.get_or_insert_default();
    let title = look.title.clone().unwrap_or_default();
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport: look,
        ..Default::default()
    };
    // Windows only borrows them, so they stay until the window is gone.
    let mut icons = Vec::new();
    let make: eframe::AppCreator = Box::new(|context| {
        app.set_window(context);
        let place = last.place;
        let mut shown = Shown::new(app, last, wished, may_focus, ending);
        if let Some(window) = context.winit_window() {
            // On Windows this number is its handle.
            let handle = HWND(u64::from(window.id()) as *mut c_void);
            icons = give_icons(handle);
            if let Some(place) = place.filter(|place| place.is_in_sight(&screens())) {
                place.put(handle);
                if place.maximized {
                    unseen(handle, || window.set_maximized(true));
                }
            }
            shown.window = Some(handle);
        }
        Ok(Box::new(shown))
    });
    // If Windows refuses to make the window, winit first waits for a message, and nobody would
    // send one: the thread would sleep in there for ever. So there is one already.
    let _ = unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_NULL, WPARAM(0), LPARAM(0)) };
    let ended = eframe::run_native(&title, options, make);
    // winit only leaves a message to itself that the window has to go. Without this it could
    // stay on the screen for as long as the app takes to end.
    answer_windows();
    drop(icons);
    last.end(ended)
}

/// The app in its window.
struct Shown<'a, B: Backend> {
    app: &'a mut App<B>,
    last: &'a mut Last,
    window: Option<HWND>,
    /// The user has asked for the window, and it hasn't come to the front for that yet.
    to_the_front: bool,
    /// The window of a test never comes to the front.
    may_focus: bool,
    /// Hears that the user has turned it off.
    ending: &'a dyn Fn(),
    /// The app has sent its own `Close`, which eframe reports like an X.
    closing: bool,
}

impl<'a, B: Backend> Shown<'a, B> {
    fn new(
        app: &'a mut App<B>,
        last: &'a mut Last,
        wished: bool,
        may_focus: bool,
        ending: &'a dyn Fn(),
    ) -> Shown<'a, B> {
        last.opened = true;
        last.asking = app.is_asking();
        Shown {
            app,
            last,
            window: None,
            to_the_front: wished,
            may_focus,
            ending,
            closing: false,
        }
    }

    /// The window is going. With `TurnOff` the app goes as well.
    fn goes(&mut self, how: OnClose) {
        if how == OnClose::TurnOff {
            self.last.turned_off = true;
            (self.ending)();
        }
    }

    /// Closes it for an answer or a "Turn off", which the user's X does by itself.
    fn close(&mut self, ctx: &egui::Context, how: OnClose) {
        self.closing = true;
        self.goes(how);
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
}

impl<B: Backend> eframe::App for Shown<'_, B> {
    /// Also called while the window is minimized, when there is something to take in.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // If it isn't known whether it's minimized, the user may be looking at it.
        let minimized = ctx.input(|input| input.viewport().minimized) == Some(true);
        self.app.backend.window_shows(!minimized);
        self.app.tick(ctx);
        // This window has no next frame. What is wished for now is for what comes after it.
        // After a `Close` of its own eframe says here as well that it closes.
        if self.closing {
            return;
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            match self.app.wants_to_close() {
                Some(how) => return self.goes(how),
                None => {
                    ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                    self.to_the_front = true;
                }
            }
        }
        while let Some(wish) = self.app.next_wish() {
            match wish {
                Wish::Open => self.to_the_front = true,
                Wish::End => return self.close(ctx, OnClose::TurnOff),
                Wish::TurnOff => match self.app.wants_to_turn_off() {
                    Some(how) => return self.close(ctx, how),
                    None => self.to_the_front = true,
                },
            }
        }
        self.last.asking = self.app.is_asking();
        if std::mem::take(&mut self.to_the_front) && self.may_focus {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.app.draw(ui);
        if !self.closing
            && let Some(how) = self.app.answer()
        {
            self.close(ui.ctx(), how);
        }
        self.last.asking = self.app.is_asking();
    }

    /// The window is still there, but this is the last that happens in it.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(place) = self.window.and_then(Place::of) {
            self.last.place = Some(place);
        }
        self.app.leave_window();
    }
}

/// Gives the window the app's icon: the small one is in its title, the big one in the taskbar.
fn give_icons(window: HWND) -> Vec<Icon> {
    let scaling = unsafe { GetDpiForWindow(window) };
    let kinds = [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)];
    let give = |(kind, size)| {
        let icon = Icon::of_the_app(unsafe { GetSystemMetricsForDpi(size, scaling) })?;
        let (kind, handle) = (WPARAM(kind as usize), LPARAM(icon.handle().0 as isize));
        unsafe { SendMessageW(window, WM_SETICON, Some(kind), Some(handle)) };
        Some(icon)
    };
    kinds.into_iter().filter_map(give).collect()
}

/// Runs this while Windows doesn't show the window, whatever is done to it. winit can only
/// maximize one that is hidden by showing it for a moment, and nothing is drawn in it yet.
fn unseen(window: HWND, run: impl FnOnce()) {
    let cloak = |on: bool| {
        let (on, size) = (BOOL::from(on), size_of::<BOOL>() as u32);
        unsafe { DwmSetWindowAttribute(window, DWMWA_CLOAK, (&raw const on).cast(), size) }
    };
    let cloaked = cloak(true);
    run();
    if cloaked.is_ok() {
        let _ = cloak(false);
    }
}

/// Where a window is, in the screens' pixels. egui's points would be others on another screen.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    /// With the frame, and when it isn't maximized.
    normal: RECT,
    maximized: bool,
}

impl Place {
    /// `None` if there is no such window.
    fn of(window: HWND) -> Option<Place> {
        let mut known = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..WINDOWPLACEMENT::default()
        };
        let mut now = RECT::default();
        unsafe {
            GetWindowPlacement(window, &mut known).ok()?;
            GetWindowRect(window, &mut now).ok()?;
        }
        let goes_back_to = known.rcNormalPosition;
        let (normal, maximized) = match SHOW_WINDOW_CMD(known.showCmd as i32) {
            SW_SHOWMAXIMIZED => (moved_into(goes_back_to, now), true),
            // It is nowhere now.
            SW_SHOWMINIMIZED => {
                let maximized = known.flags.contains(WPF_RESTORETOMAXIMIZED);
                (goes_back_to, maximized)
            }
            // One that fills half of the screen would go back to another place.
            _ => (now, false),
        };
        Some(Place { normal, maximized })
    }

    /// Whether the user could take hold of the window by its title.
    fn is_in_sight(&self, screens: &[RECT]) -> bool {
        const TITLE: i32 = 32;
        const ENOUGH: (i32, i32) = (100, 16);
        let RECT {
            left, top, right, ..
        } = self.normal;
        screens.iter().any(|screen| {
            let width = right.min(screen.right) - left.max(screen.left);
            let height = (top + TITLE).min(screen.bottom) - top.max(screen.top);
            width >= ENOUGH.0 && height >= ENOUGH.1
        })
    }

    /// Puts a window there that doesn't show yet. Maximizing it is up to winit, which has to know.
    fn put(&self, window: HWND) {
        let RECT {
            left,
            top,
            right,
            bottom,
        } = self.normal;
        let (width, height) = (right - left, bottom - top);
        // On a screen with another scaling winit gives it another size. The second time it's
        // there already, and keeps this one.
        for _ in 0..2 {
            let how = SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = unsafe { SetWindowPos(window, None, left, top, width, height, how) };
        }
    }
}

/// Where a window goes back to that fills this screen. If it was dragged there, Windows still has
/// the place on the screen that it came from.
fn moved_into(normal: RECT, screen: RECT) -> RECT {
    let middle = |of: RECT| ((of.left + of.right) / 2, (of.top + of.bottom) / 2);
    let ((x, y), (new_x, new_y)) = (middle(normal), middle(screen));
    if (screen.left..screen.right).contains(&x) && (screen.top..screen.bottom).contains(&y) {
        return normal;
    }
    let right = new_x - x;
    let down = (new_y - y).max(screen.top - normal.top);
    RECT {
        left: normal.left + right,
        top: normal.top + down,
        right: normal.right + right,
        bottom: normal.bottom + down,
    }
}

fn screens() -> Vec<RECT> {
    extern "system" fn add(_: HMONITOR, _: HDC, screen: *mut RECT, all: LPARAM) -> BOOL {
        let all = all.0 as *mut Vec<RECT>;
        unsafe { (*all).push(*screen) };
        true.into()
    }
    let mut all = Vec::new();
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut all as isize)) };
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{LoadNote, OnClose};
    use crate::status::Listening;
    use crate::support::{FakeBackend, app, empty, library, wait_for};
    use eframe::App as _;
    use eframe::egui::{ViewportEvent, ViewportId, ViewportInfo};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::JoinHandle;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, IsWindow, PostMessageW, SMTO_NORMAL, SendMessageTimeoutW,
        WM_CLOSE, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::w;

    /// What eframe does with a window in one frame, but nothing is drawn. Gives back what the app
    /// asks of the window.
    fn frame(
        shown: &mut Shown<FakeBackend>,
        ctx: &egui::Context,
        closes: bool,
    ) -> Vec<ViewportCommand> {
        frame_of(shown, ctx, |window| {
            if closes {
                window.events.push(ViewportEvent::Close);
            }
        })
    }

    /// The same after this change to what eframe says about the window.
    fn frame_of(
        shown: &mut Shown<FakeBackend>,
        ctx: &egui::Context,
        change: impl FnOnce(&mut ViewportInfo),
    ) -> Vec<ViewportCommand> {
        let mut input = egui::RawInput::default();
        change(input.viewports.get_mut(&ViewportId::ROOT).unwrap());
        let mut nothing = eframe::Frame::_new_kittest();
        let mut output = ctx.run_logic(&input, |ctx| shown.logic(ctx, &mut nothing));
        let commands = output.viewport_commands.remove(&ViewportId::ROOT);
        commands.unwrap_or_default()
    }

    /// For a window whose test doesn't care.
    fn nothing() {}

    /// For where no note is due.
    fn silent(_: &str) {}

    /// Nobody listens, and closing the window keeps it running. So neither an X nor "Turn off"
    /// has a question first.
    fn without_questions() -> (App<FakeBackend>, FakeBackend) {
        let backend = FakeBackend::new();
        backend.record().facts.listening = Listening::Nobody;
        let mut library = empty();
        library.settings.on_close = Some(OnClose::KeepRunning);
        let app = app(library, LoadNote::Fine, backend.clone());
        (app, backend)
    }

    /// What sleeps if something is wrong gets a thread of its own, or the test would sleep as well.
    fn sleeper(run: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
        thread::spawn(run)
    }

    fn wakes_up(sleeper: JoinHandle<()>) {
        wait_for("end of its sleep", || sleeper.is_finished());
        sleeper.join().unwrap();
    }

    #[test]
    fn a_wish_opens_the_window_and_another_turns_it_off() {
        let (mut app, backend) = without_questions();
        let (wishes, windows) = (app.wishes(), Arc::new(AtomicUsize::new(0)));
        let ended = Arc::new(AtomicUsize::new(0));
        let ending = {
            let ended = ended.clone();
            move || {
                ended.fetch_add(1, Ordering::SeqCst);
            }
        };
        let show = {
            let (wishes, windows, ending) = (wishes.clone(), windows.clone(), ending.clone());
            move |app: &mut App<FakeBackend>, wished: bool| {
                assert!(wished);
                let (ctx, mut last) = (egui::Context::default(), Last::default());
                let mut shown = Shown::new(app, &mut last, wished, true, &ending);
                if windows.fetch_add(1, Ordering::SeqCst) == 0 {
                    // The user closes the first one.
                    assert!(!frame(&mut shown, &ctx, true).contains(&ViewportCommand::Close));
                } else {
                    wishes.send(Wish::TurnOff);
                    assert!(frame(&mut shown, &ctx, false).contains(&ViewportCommand::Close));
                    frame(&mut shown, &ctx, true);
                }
                shown.on_exit(None);
                last.end(Ok(()))
            }
        };
        let running = sleeper(move || {
            keep_running(&mut app, true, show, |_| unreachable!(), silent, ending).unwrap();
        });
        for window in 0..2 {
            // It goes on without a window before each of them.
            wait_for("window", || windows.load(Ordering::SeqCst) == window);
            let ticks = || backend.record().device_calls;
            let before = ticks();
            backend.tell_news();
            wait_for("tick", || ticks() > before);
            assert_eq!(windows.load(Ordering::SeqCst), window);
            assert_eq!(ended.load(Ordering::SeqCst), 0, "a window only closed");
            wishes.send(Wish::Open);
        }
        wakes_up(running);
        assert_eq!(windows.load(Ordering::SeqCst), 2);
        assert_eq!(ended.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn it_turns_off_without_ever_having_a_window() {
        let (mut app, _) = without_questions();
        // Also when that was wished for before it runs.
        app.wishes().send(Wish::TurnOff);
        let never = |_: &mut App<FakeBackend>, _| unreachable!();
        let ended = Arc::new(AtomicUsize::new(0));
        let count = ended.clone();
        let ending = move || {
            count.fetch_add(1, Ordering::SeqCst);
        };
        wakes_up(sleeper(move || {
            let say = |_: &str| unreachable!("there was no window");
            keep_running(&mut app, true, never, |_| unreachable!(), say, ending).unwrap();
        }));
        assert_eq!(ended.load(Ordering::SeqCst), 1);
    }

    /// "Turn off" would ask first, because Discord would lose its mic.
    #[test]
    fn windows_ends_it_without_a_question() {
        let (mut app, backend) = without_questions();
        backend.record().facts.listening = Listening::By(vec!["Discord".into()]);
        let (wishes, ctx) = (app.wishes(), egui::Context::default());
        let mut last = Last::default();
        let mut shown = Shown::new(&mut app, &mut last, false, false, &nothing);
        wishes.send(Wish::TurnOff);
        assert_eq!(frame(&mut shown, &ctx, false), []);
        assert!(shown.app.is_asking());
        wishes.send(Wish::End);
        assert_eq!(frame(&mut shown, &ctx, false), [ViewportCommand::Close]);
        shown.on_exit(None);
        assert!(matches!(last.end(Ok(())), Ok(End::TurnedOff)));

        // And without a window.
        wishes.send(Wish::End);
        let ended = Arc::new(AtomicUsize::new(0));
        let count = ended.clone();
        let ending = move || {
            count.fetch_add(1, Ordering::SeqCst);
        };
        wakes_up(sleeper(move || {
            let never = |_: &mut App<FakeBackend>, _| unreachable!();
            keep_running(&mut app, true, never, |_| unreachable!(), silent, ending).unwrap();
        }));
        assert_eq!(ended.load(Ordering::SeqCst), 1);
    }

    /// From then on a crash mustn't bring it back, also one while the window goes away.
    #[test]
    fn it_says_that_it_ends_before_the_window_is_told_to_close() {
        let (mut app, _) = without_questions();
        let (wishes, ctx) = (app.wishes(), egui::Context::default());
        // It leaves a mark among what the window is asked, so that the order shows.
        let mark = ViewportCommand::Title("ending".into());
        let ending = {
            let (ctx, mark) = (ctx.clone(), mark.clone());
            move || ctx.send_viewport_cmd(mark.clone())
        };
        let mut last = Last::default();
        let mut shown = Shown::new(&mut app, &mut last, false, true, &ending);
        assert_eq!(frame(&mut shown, &ctx, false), []);
        // Only the window closes.
        assert_eq!(frame(&mut shown, &ctx, true), []);
        wishes.send(Wish::TurnOff);
        let asked = frame(&mut shown, &ctx, false);
        assert_eq!(asked, [mark, ViewportCommand::Close]);
        assert_eq!(frame(&mut shown, &ctx, true), []);
    }

    #[test]
    fn a_window_that_was_wished_for_comes_to_the_front_and_stays_open() {
        use ViewportCommand::{Focus, Minimized};
        // The first window at the start is Windows' business, and a test's never comes to the
        // front.
        for (wished, may_focus) in [(true, true), (false, true), (true, false), (false, false)] {
            let (mut app, _) = without_questions();
            let (wishes, ctx) = (app.wishes(), egui::Context::default());
            let mut last = Last::default();
            let mut shown = Shown::new(&mut app, &mut last, wished, may_focus, &nothing);
            let to_the_front = |is_it: bool| match is_it {
                true => vec![Minimized(false), Focus],
                false => vec![],
            };
            let first = frame(&mut shown, &ctx, false);
            assert_eq!(first, to_the_front(wished && may_focus));
            assert_eq!(frame(&mut shown, &ctx, false), [], "only once");

            // It's there already.
            wishes.send(Wish::Open);
            wishes.send(Wish::Open);
            let again = frame(&mut shown, &ctx, false);
            assert_eq!(again, to_the_front(may_focus));
            assert_eq!(frame(&mut shown, &ctx, false), []);
        }
    }

    #[test]
    fn a_wish_while_the_window_closes_is_for_the_next_one() {
        let (mut app, _) = without_questions();
        let (wishes, ctx) = (app.wishes(), egui::Context::default());
        let mut last = Last::default();
        let mut shown = Shown::new(&mut app, &mut last, false, true, &nothing);
        wishes.send(Wish::Open);
        assert_eq!(frame(&mut shown, &ctx, true), []);
        // What comes after "Turn off" doesn't bring it back.
        assert_eq!(app.next_wish(), Some(Wish::Open));
        let mut shown = Shown::new(&mut app, &mut last, false, true, &nothing);
        wishes.send(Wish::TurnOff);
        wishes.send(Wish::Open);
        assert_eq!(frame(&mut shown, &ctx, false), [ViewportCommand::Close]);
        // Also if something breaks while it closes.
        assert!(matches!(last.end(Ok(())), Ok(End::TurnedOff)));
        assert!(matches!(last.end(Err(made_up())), Ok(End::TurnedOff)));
    }

    #[test]
    fn a_minimized_window_doesnt_show() {
        let (mut app, backend) = without_questions();
        let (ctx, mut last) = (egui::Context::default(), Last::default());
        let mut shown = Shown::new(&mut app, &mut last, false, true, &nothing);
        let mut shows = |minimized: Option<bool>| {
            frame_of(&mut shown, &ctx, |window| window.minimized = minimized);
            backend.record().shows.last().copied()
        };
        for _ in 0..2 {
            assert_eq!(shows(Some(false)), Some(true));
            assert_eq!(shows(Some(true)), Some(false));
        }
        // If it isn't known, the user may be looking at it.
        assert_eq!(shows(None), Some(true));
    }

    fn made_up() -> eframe::Error {
        eframe::Error::AppCreation("made up".into())
    }

    /// The graphics driver can be renewed at any time, and then the window can't show anything.
    #[test]
    fn a_window_that_breaks_is_told_about_and_it_goes_on_without() {
        for hidden in [false, true] {
            let (mut app, _) = without_questions();
            let (wishes, mut told) = (app.wishes(), Vec::new());
            if hidden {
                wishes.send(Wish::Open);
            }
            let show = |app: &mut App<FakeBackend>, _| {
                wishes.send(Wish::TurnOff);
                let mut last = Last::default();
                Shown::new(app, &mut last, false, true, &nothing).on_exit(None);
                last.end(Err(made_up()))
            };
            keep_running(
                &mut app,
                hidden,
                show,
                |what| told.push(what),
                silent,
                nothing,
            )
            .unwrap();
            assert_eq!(told, [format!("{BROKE}\n{}", made_up())]);
        }
    }

    #[test]
    fn memory_is_given_back_once_a_window_has_gone_and_it_goes_on() {
        let (mut app, backend) = without_questions();
        let wishes = app.wishes();
        let given = || backend.record().memory_given_back;
        // How each window ends, and how often memory has been given back while it's there.
        let mut windows = [
            // It closes, it breaks, it can't open, and it's turned off.
            (Ok(End::Closed), 0),
            (
                Ok(End::Broke {
                    error: made_up(),
                    asking: false,
                }),
                1,
            ),
            (Err(made_up()), 2),
            (Ok(End::TurnedOff), 2),
        ]
        .into_iter();
        let show = |app: &mut App<FakeBackend>, _| {
            let (end, so_far) = windows.next().expect("one window too many");
            assert_eq!(given(), so_far, "before the window");
            let mut last = Last::default();
            Shown::new(app, &mut last, false, true, &nothing).on_exit(None);
            assert_eq!(given(), so_far, "while the window is there");
            wishes.send(Wish::Open);
            end
        };
        keep_running(&mut app, false, show, |_| {}, silent, nothing).unwrap();
        assert!(windows.next().is_none(), "a window never came");
        assert_eq!(given(), 2, "not for turning off");

        // A start without a window, and "Turn off" without one. What the windows above have
        // wished for is used up first.
        while app.next_wish().is_some() {}
        app.wishes().send(Wish::TurnOff);
        let never = |_: &mut App<FakeBackend>, _| unreachable!();
        keep_running(&mut app, true, never, |_| unreachable!(), silent, nothing).unwrap();
        assert_eq!(given(), 2, "there was no window");
    }

    #[test]
    fn a_window_that_cant_open_is_told_about_and_it_goes_on_without() {
        let (mut app, _) = without_questions();
        let wishes = app.wishes();
        wishes.send(Wish::Open);
        wishes.send(Wish::Open);
        let (mut tried, mut told) = (0, Vec::new());
        let show = |_: &mut App<FakeBackend>, _| {
            tried += 1;
            if tried == 2 {
                wishes.send(Wish::TurnOff);
            }
            Last::default().end(Err(made_up()))
        };
        let say = |_: &str| unreachable!("no window was there");
        keep_running(&mut app, true, show, |what| told.push(what), say, nothing).unwrap();
        let what = format!("{CANT_OPEN}\n{}", made_up());
        assert_eq!(told, [what.clone(), what]);

        // At the start there is nothing to go on with, as far as the user knows.
        let show = |_: &mut App<FakeBackend>, _| Last::default().end(Err(made_up()));
        let told = |_| unreachable!();
        assert!(keep_running(&mut app, false, show, told, say, nothing).is_err());
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_place_without_a_screen_is_forgotten() {
        let (laptop, second) = (rect(0, 0, 1920, 1080), rect(1920, -200, 3840, 880));
        let there = |normal, screens: &[RECT]| {
            let maximized = false;
            Place { normal, maximized }.is_in_sight(screens)
        };
        let window = rect(2200, 100, 3160, 660);
        assert!(there(window, &[laptop, second]));
        assert!(!there(window, &[laptop]));
        assert!(!there(window, &[]));
        // It filled the left half of a screen beside this one. Its frame, which nobody sees, is
        // 7 px wide and still here.
        assert!(!there(rect(1913, 0, 2887, 1087), &[laptop]));
        // Half outside is still good, as long as it can be dragged back.
        assert!(there(rect(1500, 900, 2460, 1460), &[laptop]));
        assert!(!there(rect(100, -400, 1060, 160), &[laptop]));
        assert!(!there(rect(100, 1078, 1060, 1638), &[laptop]));
    }

    #[test]
    fn a_maximized_window_comes_back_on_its_own_screen() {
        // It was dragged to the second screen's upper edge. Without that it's still on the first.
        let second = rect(1913, -7, 3847, 1047);
        let normal = rect(100, 100, 1060, 660);
        assert_eq!(moved_into(normal, second), rect(2400, 240, 3360, 800));
        let there_already = rect(2000, 100, 2960, 660);
        assert_eq!(moved_into(there_already, second), there_already);
    }

    /// A window that never shows.
    fn unseen() -> HWND {
        let nothing = Default::default();
        let (class, style) = (w!("STATIC"), WS_OVERLAPPEDWINDOW);
        unsafe {
            CreateWindowExW(
                nothing, class, None, style, 0, 0, 200, 100, None, None, None, None,
            )
        }
        .unwrap()
    }

    #[test]
    fn a_new_window_goes_where_the_last_one_was() {
        let (last, new) = (unseen(), unseen());
        let place = Place {
            normal: rect(40, 60, 840, 560),
            maximized: false,
        };
        place.put(last);
        assert_eq!(Place::of(last), Some(place));
        Place::of(last).unwrap().put(new);
        assert_eq!(Place::of(new), Some(place));
        for window in [last, new] {
            unsafe { DestroyWindow(window) }.unwrap();
        }
        assert_eq!(Place::of(new), None);
    }

    #[test]
    fn the_alarm_rings_at_the_earliest_time_and_can_be_brought_forward() {
        let alarm = Arc::new(Alarm::new());
        let wait = || {
            let alarm = alarm.clone();
            sleeper(move || alarm.wait())
        };
        let start = Instant::now();
        alarm.ring_in(Duration::MAX);
        alarm.ring_in(Duration::from_secs(3_600));
        alarm.ring_in(Duration::from_millis(50));
        alarm.ring_in(Duration::from_secs(20));
        wakes_up(wait());
        assert!((50..5_000).contains(&start.elapsed().as_millis()));

        alarm.start_over();
        let asleep = wait();
        for delay in [Duration::MAX, Duration::from_secs(3_600)] {
            alarm.ring_in(delay);
            thread::sleep(Duration::from_millis(100));
            assert!(!asleep.is_finished());
        }
        alarm.ring_in(Duration::ZERO);
        wakes_up(asleep);
        // It goes on ringing until it's asked to start over.
        wakes_up(wait());
    }

    /// Windows asks every window now and then, also the invisible one that winit keeps.
    #[test]
    fn it_answers_windows_while_it_waits() {
        let alarm = Alarm::new();
        let window = unseen().0 as usize;
        thread::scope(|scope| {
            scope.spawn(|| {
                let window = HWND(window as *mut c_void);
                let (nothing, more) = (WPARAM(0), LPARAM(0));
                let sent = unsafe {
                    let quick = SMTO_NORMAL;
                    SendMessageTimeoutW(window, WM_NULL, nothing, more, quick, 10_000, None)
                };
                let posted = unsafe { PostMessageW(Some(window), WM_CLOSE, nothing, more) };
                let start = Instant::now();
                let is_there = || unsafe { IsWindow(Some(window)) }.as_bool();
                while is_there() && start.elapsed() < Duration::from_secs(10) {
                    thread::sleep(Duration::from_millis(5));
                }
                let closed = !is_there();
                alarm.ring_in(Duration::ZERO);
                assert!(sent.0 != 0 && posted.is_ok() && closed);
            });
            alarm.wait();
        });
    }

    /// Draws the window as eframe does, so that the question can be answered with a click.
    fn drawn(mut shown: Shown<'_, FakeBackend>) -> Harness<'_> {
        let mut nothing = eframe::Frame::_new_kittest();
        Harness::builder()
            .with_size([960.0, 560.0])
            .build_ui(move |ui| {
                let ctx = ui.ctx().clone();
                shown.logic(&ctx, &mut nothing);
                shown.ui(ui, &mut nothing);
            })
    }

    /// Draws so many frames, and gives back what the app asks of the window in them.
    fn steps(window: &mut Harness, frames: usize) -> Vec<ViewportCommand> {
        let mut said = Vec::new();
        for _ in 0..frames {
            window.step();
            let output = &window.output().viewport_output[&ViewportId::ROOT];
            said.extend(output.commands.clone());
        }
        said
    }

    /// X or Alt+F4.
    fn press_x(window: &mut Harness) -> Vec<ViewportCommand> {
        let viewport = window.input_mut().viewports.get_mut(&ViewportId::ROOT);
        let events = &mut viewport.expect("no viewport").events;
        events.push(ViewportEvent::Close);
        steps(window, 1)
    }

    #[test]
    fn a_window_with_a_question_stays_and_comes_to_the_front() {
        use ViewportCommand::{CancelClose, Close, Focus, Minimized};
        let front = [Minimized(false), Focus];
        for (button, turns_off) in [("Keep running", false), ("Turn off", true)] {
            let mut app = app(library(&[]), LoadNote::Fine, FakeBackend::new());
            app.library.settings.on_close = Some(OnClose::TurnOff);
            let wishes = app.wishes();
            let ended = AtomicUsize::new(0);
            let ending = || {
                ended.fetch_add(1, Ordering::SeqCst);
            };
            let mut last = Last::default();
            let mut window = drawn(Shown::new(&mut app, &mut last, false, true, &ending));
            assert_eq!(steps(&mut window, 2), []);

            let asked = press_x(&mut window);
            assert_eq!(asked, [CancelClose, front[0].clone(), front[1].clone()]);
            assert_eq!(steps(&mut window, 3), [], "it waits for the answer");
            // Also "Turn off" in the menu only brings it to the front now.
            wishes.send(Wish::TurnOff);
            assert_eq!(steps(&mut window, 1), front);
            assert_eq!(ended.load(Ordering::SeqCst), 0);

            window.get_by_label(button).click();
            assert_eq!(steps(&mut window, 4), [Close]);
            assert_eq!(ended.load(Ordering::SeqCst), usize::from(turns_off));
            // What eframe says after that `Close` mustn't bring the question back.
            assert_eq!(press_x(&mut window), []);
            assert_eq!(steps(&mut window, 2), []);
            drop(window);
            assert_eq!(last.turned_off, turns_off);
        }
    }

    /// Closing can turn it off at once: then it ends like "Turn off".
    #[test]
    fn closing_turns_it_off_if_that_is_chosen_and_nobody_listens() {
        let (mut app, _) = without_questions();
        app.library.settings.on_close = Some(OnClose::TurnOff);
        let (ctx, ended) = (egui::Context::default(), AtomicUsize::new(0));
        let ending = || {
            ended.fetch_add(1, Ordering::SeqCst);
        };
        let mut last = Last::default();
        let mut shown = Shown::new(&mut app, &mut last, false, true, &ending);
        assert_eq!(frame(&mut shown, &ctx, true), []);
        assert!(last.turned_off);
        assert_eq!(ended.load(Ordering::SeqCst), 1);
    }

    /// The first window of this app that is asked for by "Turn off".
    #[test]
    fn turn_off_opens_a_window_to_ask_in() {
        for keeps in [false, true] {
            let mut app = app(empty(), LoadNote::Fine, FakeBackend::new());
            let (wishes, mut windows, mut notes) = (app.wishes(), 0, Vec::new());
            wishes.send(Wish::TurnOff);
            let ended = AtomicUsize::new(0);
            let ending = || {
                ended.fetch_add(1, Ordering::SeqCst);
            };
            let show = |app: &mut App<FakeBackend>, wished| {
                windows += 1;
                if windows == 1 {
                    assert!(wished, "it comes to the front");
                    assert!(app.is_asking(), "with the question");
                    // As the answer "Keep running" or "Turn off" ends it.
                    app.leave_window();
                    let last = Last {
                        turned_off: !keeps,
                        ..Last::default()
                    };
                    if !keeps {
                        ending();
                    } else {
                        // It can be turned off later, when nobody listens.
                        app.backend.record().facts.listening = Listening::Nobody;
                        wishes.send(Wish::TurnOff);
                    }
                    return last.end(Ok(()));
                }
                unreachable!("nothing to ask")
            };
            let say = |text: &str| notes.push(text.to_string());
            keep_running(&mut app, true, show, |_| unreachable!(), say, ending).unwrap();
            assert_eq!(windows, 1);
            assert_eq!(ended.load(Ordering::SeqCst), 1);
            assert_eq!(notes.len(), usize::from(keeps));
        }
    }

    /// It would wait for ever for another "Turn off", so it gets a thread of its own.
    #[test]
    fn without_a_window_to_ask_in_it_just_turns_off() {
        for breaks in [false, true] {
            let mut app = app(empty(), LoadNote::Fine, FakeBackend::new());
            app.wishes().send(Wish::TurnOff);
            wakes_up(sleeper(move || {
                let ended = AtomicUsize::new(0);
                let ending = || {
                    ended.fetch_add(1, Ordering::SeqCst);
                };
                let mut windows = 0;
                let show = |app: &mut App<FakeBackend>, _| {
                    windows += 1;
                    let mut last = Last::default();
                    if breaks {
                        // Its question never gets an answer.
                        Shown::new(app, &mut last, true, true, &nothing).on_exit(None);
                    }
                    last.end(Err(made_up()))
                };
                let told = |what| unreachable!("{what}");
                let say = |_: &str| unreachable!("it doesn't go on");
                keep_running(&mut app, true, show, told, say, ending).unwrap();
                assert_eq!(windows, 1);
                assert_eq!(ended.load(Ordering::SeqCst), 1);
            }));
        }
    }

    /// The question is gone by then, so the window was more than a place to ask in.
    #[test]
    fn a_window_that_breaks_after_the_question_is_told_about() {
        let mut app = app(empty(), LoadNote::Fine, FakeBackend::new());
        let (wishes, mut told) = (app.wishes(), Vec::new());
        wishes.send(Wish::TurnOff);
        let mut windows = 0;
        let show = |app: &mut App<FakeBackend>, _| {
            windows += 1;
            let (mut last, ctx) = (Last::default(), egui::Context::default());
            let mut shown = Shown::new(app, &mut last, true, false, &nothing);
            // Escape, as far as the app is concerned.
            shown.app.leave_window();
            frame(&mut shown, &ctx, false);
            // It can be turned off later, when nobody listens.
            shown.app.backend.record().facts.listening = Listening::Nobody;
            wishes.send(Wish::TurnOff);
            last.end(Err(made_up()))
        };
        keep_running(
            &mut app,
            true,
            show,
            |what| told.push(what),
            silent,
            nothing,
        )
        .unwrap();
        assert_eq!(windows, 1);
        assert_eq!(told, [format!("{BROKE}\n{}", made_up())]);
    }

    #[test]
    fn the_note_comes_after_the_first_window_that_closes() {
        for (breaks, hidden) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut app, _) = without_questions();
            let wishes = app.wishes();
            if hidden {
                wishes.send(Wish::Open);
            }
            // How many windows had been there at each note.
            let windows = AtomicUsize::new(0);
            let mut notes = Vec::new();
            let show = |_: &mut App<FakeBackend>, _| {
                let so_far = windows.fetch_add(1, Ordering::SeqCst);
                wishes.send(if so_far < 2 {
                    Wish::Open
                } else {
                    Wish::TurnOff
                });
                let last = Last {
                    opened: true,
                    ..Last::default()
                };
                last.end(if breaks { Err(made_up()) } else { Ok(()) })
            };
            let say = |text: &str| notes.push((windows.load(Ordering::SeqCst), text.to_string()));
            keep_running(&mut app, hidden, show, |_| {}, say, nothing).unwrap();
            assert_eq!(windows.load(Ordering::SeqCst), 3);
            assert_eq!(notes, [(1, STILL_RUNNING.to_string())]);
            assert!(app.library.settings.told_about_icon);
        }
    }
}

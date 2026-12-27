//! The icon beside the clock and its menu. It has a thread and a hidden window of its own, so that
//! it's there with and without the app's window, and also while the app is busy.

use super::single::{ANSWER, Names};
use super::{Icon, hidden_window};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, GetSystemMetricsForDpi,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME,
    NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK,
    NIN_POPUPOPEN, NIN_SELECT, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, EndMenu, GetMessageW, GetSystemMetrics, HMENU, KillTimer,
    MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage,
    RegisterWindowMessageW, SM_CXSMICON, SM_MENUDROPALIGNMENT, SetForegroundWindow,
    SetMenuDefaultItem, SetTimer, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
    WM_DESTROY, WM_MOUSEMOVE, WM_NULL, WM_TIMER,
};
use windows::core::{HSTRING, PCWSTR, Result, w};

/// The window's own messages. The first one closes it, and only `drop` sends that.
const ENOUGH: u32 = WM_APP;
const SAY: u32 = WM_APP + 1;
/// Windows tells with this one what the user does to the icon.
const ICON: u32 = WM_APP + 2;

/// Windows knows the icon by the window and this number.
const ID: u32 = 1;
/// The timer that runs while the icon can't be added.
const AGAIN: usize = 1;
const AGAIN_AFTER: Duration = Duration::from_secs(2);

/// The key for a click on the icon. The `windows` crate has only the one for the mouse.
const NIN_KEYSELECT: u32 = NIN_SELECT + 1;

/// What the user has picked: from the menu, or `Open` by a click on the icon or on a note.
/// Another copy of the app asks for `Open` too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Open,
    /// What the mic should be from now on, as the menu showed it.
    MuteMic(bool),
    StopAll,
    TurnOff,
}

/// A part of the menu.
enum Entry {
    Does {
        text: &'static str,
        ticked: bool,
        pick: Pick,
    },
    Line,
}

fn entries(muted: bool) -> [Entry; 6] {
    let does = |text, pick| {
        let ticked = false;
        Entry::Does { text, ticked, pick }
    };
    [
        does("Open", Pick::Open),
        Entry::Line,
        Entry::Does {
            text: "Mute mic",
            ticked: muted,
            pick: Pick::MuteMic(!muted),
        },
        does("Stop all sounds", Pick::StopAll),
        Entry::Line,
        does("Turn off", Pick::TurnOff),
    ]
}

/// What belongs to the number that Windows gives back for an entry. They count from 1, because 0
/// says that the user has picked nothing.
fn picked(entries: &[Entry], number: i32) -> Option<Pick> {
    let at = usize::try_from(number).ok()?.checked_sub(1)?;
    match entries.get(at)? {
        Entry::Does { pick, .. } => Some(*pick),
        Entry::Line => None,
    }
}

/// Windows' menu.
struct Menu(HMENU);

impl Menu {
    fn of(entries: &[Entry]) -> Result<Menu> {
        let menu = Menu(unsafe { CreatePopupMenu() }?);
        for (entry, number) in entries.iter().zip(1..) {
            match entry {
                Entry::Does { text, ticked, .. } => {
                    let tick = if *ticked { MF_CHECKED } else { MF_STRING };
                    let text = HSTRING::from(*text);
                    unsafe { AppendMenuW(menu.0, MF_STRING | tick, number, &text) }?;
                }
                Entry::Line => unsafe { AppendMenuW(menu.0, MF_SEPARATOR, 0, None) }?,
            }
        }
        // The first one is bold: a click on the icon does the same.
        unsafe { SetMenuDefaultItem(menu.0, 0, 1) }?;
        Ok(menu)
    }

    /// Shows it at this point of the screen until the user has picked something, or nothing.
    fn ask(&self, window: HWND, x: i32, y: i32) -> i32 {
        let side = match unsafe { GetSystemMetrics(SM_MENUDROPALIGNMENT) } {
            0 => TPM_LEFTALIGN,
            _ => TPM_RIGHTALIGN,
        };
        let how = side | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD;
        unsafe {
            // Without this it would stay open when the user clicks elsewhere, and without the
            // message after it, it wouldn't open well the next time.
            let _ = SetForegroundWindow(window);
            let number = TrackPopupMenuEx(self.0, how.0, x, y, window, None);
            let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
            number.0
        }
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

/// What the user does to the icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deed {
    Open,
    Menu,
    /// Only points at it.
    Look,
}

/// `None` for the parts of a click, which Windows tells as well.
fn meaning(lparam: LPARAM) -> Option<Deed> {
    // The upper half is the icon's number.
    match lparam.0 as u32 & 0xFFFF {
        NIN_SELECT | NIN_KEYSELECT | NIN_BALLOONUSERCLICK => Some(Deed::Open),
        WM_CONTEXTMENU => Some(Deed::Menu),
        WM_MOUSEMOVE | NIN_POPUPOPEN => Some(Deed::Look),
        _ => None,
    }
}

/// The text as Windows wants it, with a 0 at its end. What has no room is cut off.
fn units<const N: usize>(text: &str) -> [u16; N] {
    let mut units = [0; N];
    let mut end = 0;
    for letter in text.chars() {
        let next = end + letter.len_utf16();
        if next >= N {
            break;
        }
        letter.encode_utf16(&mut units[end..next]);
        end = next;
    }
    units
}

/// The icon beside the clock. It goes when this is dropped.
pub struct Tray {
    /// An `HWND`, which can't go from one thread to another by itself.
    window: usize,
    notes: mpsc::Sender<String>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    /// `tip` and `muted` are asked when the user points at the icon or opens its menu. All three
    /// run on the icon's own thread.
    pub fn start(
        tip: impl Fn() -> String + Send + 'static,
        muted: impl Fn() -> bool + Send + 'static,
        on_pick: impl Fn(Pick) + Send + 'static,
    ) -> Tray {
        Tray::start_as(Names::of_the_app(), true, tip, muted, on_pick)
    }

    /// Only a test leaves the icon away, and then there is just the window.
    pub(super) fn start_as(
        names: Names,
        beside_the_clock: bool,
        tip: impl Fn() -> String + Send + 'static,
        muted: impl Fn() -> bool + Send + 'static,
        on_pick: impl Fn(Pick) + Send + 'static,
    ) -> Tray {
        let (notes, to_say) = mpsc::channel();
        let (ready, made) = mpsc::channel();
        let run = move || {
            // Or Windows would treat this window as if the screen had no scaling, and the icon
            // would be blurred.
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            let window = hidden_window(PCWSTR(names.class.as_ptr()), Some(on_message));
            let ours = Rc::new(Ours {
                beside_the_clock,
                new_taskbar: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
                open: names.message(),
                tip: Box::new(tip),
                muted: Box::new(muted),
                on_pick: Box::new(on_pick),
                to_say,
                is_there: Cell::default(),
                picture: RefCell::default(),
                tip_now: RefCell::default(),
            });
            // Windows doesn't let these through by itself if only this copy runs as
            // administrator.
            for message in [ICON, ours.new_taskbar, ours.open] {
                let _ = unsafe { ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, None) };
            }
            OURS.set(Some(ours.clone()));
            // The app doesn't wait for the taskbar, which can take a while.
            let _ = ready.send(window.0 as usize);
            ours.show(window);
            let mut message = MSG::default();
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                unsafe { DispatchMessageW(&message) };
            }
        };
        let thread = thread::Builder::new()
            .name("icon".into())
            .spawn(run)
            .expect("can't start the icon's thread");
        Tray {
            window: made.recv().expect("the icon's thread is gone"),
            notes,
            thread: Some(thread),
        }
    }

    /// A short note from Windows beside the icon, without a sound.
    pub fn say(&self, text: &str) {
        let _ = self.notes.send(text.into());
        self.post(SAY);
    }

    /// `false` if the window is gone.
    fn post(&self, message: u32) -> bool {
        unsafe { PostMessageW(Some(self.hwnd()), message, WPARAM(0), LPARAM(0)) }.is_ok()
    }

    fn hwnd(&self) -> HWND {
        HWND(self.window as *mut c_void)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let sent = self.post(ENOUGH);
        if let Some(thread) = self.thread.take()
            && sent
        {
            let _ = thread.join();
        }
    }
}

thread_local! {
    /// What the icon's window needs, on its own thread. It's shared out and never borrowed for
    /// long, because Windows calls the window again in the middle of a call, as while the menu is
    /// open.
    static OURS: RefCell<Option<Rc<Ours>>> = const { RefCell::new(None) };
}

struct Ours {
    beside_the_clock: bool,
    /// Windows' message that there is a new taskbar, which has no icons yet.
    new_taskbar: u32,
    /// Another copy's message.
    open: u32,
    tip: Box<dyn Fn() -> String>,
    muted: Box<dyn Fn() -> bool>,
    on_pick: Box<dyn Fn(Pick)>,
    to_say: mpsc::Receiver<String>,
    is_there: Cell<bool>,
    picture: RefCell<Option<Icon>>,
    tip_now: RefCell<String>,
}

impl Ours {
    /// Adds the icon. If the taskbar isn't ready, this is tried again until it is.
    fn show(&self, window: HWND) {
        if !self.beside_the_clock {
            return;
        }
        let width = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(window)) };
        let picture = Icon::of_the_app(width).or_else(Icon::of_any_program);
        let tip = (self.tip)();
        let mut icon = NOTIFYICONDATAW {
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: ICON,
            hIcon: picture.as_ref().map(Icon::handle).unwrap_or_default(),
            szTip: units(&tip),
            ..icon_of(window)
        };
        icon.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // It can be there already: Windows also speaks of a new taskbar when only the scaling is
        // another one, and it says that adding has failed when that just took long.
        let is_there = tell(NIM_ADD, &icon) || tell(NIM_MODIFY, &icon);
        if is_there {
            tell(NIM_SETVERSION, &icon);
            let _ = unsafe { KillTimer(Some(window), AGAIN) };
        } else {
            unsafe { SetTimer(Some(window), AGAIN, AGAIN_AFTER.as_millis() as u32, None) };
        }
        self.picture.replace(picture);
        self.tip_now.replace(tip);
        self.is_there.set(is_there);
        self.say_all(window);
    }

    fn does(&self, window: HWND, deed: Deed, at: WPARAM) {
        match deed {
            Deed::Open => self.pick(window, Pick::Open),
            Deed::Look => self.renew_tip(window),
            Deed::Menu => {
                let entries = entries((self.muted)());
                let Ok(menu) = Menu::of(&entries) else {
                    return;
                };
                // Left of or above the main screen they are negative.
                let (x, y) = (at.0 as u16 as i16, (at.0 >> 16) as u16 as i16);
                let number = menu.ask(window, x.into(), y.into());
                if let Some(pick) = picked(&entries, number) {
                    self.pick(window, pick);
                }
            }
        }
    }

    fn pick(&self, window: HWND, pick: Pick) {
        // Windows only lets the program that the user is busy with bring a window to the front.
        // That is this one right now, but the window can take a moment.
        if pick == Pick::Open && self.beside_the_clock {
            let _ = unsafe { SetForegroundWindow(window) };
        }
        (self.on_pick)(pick);
    }

    fn renew_tip(&self, window: HWND) {
        let tip = (self.tip)();
        if tip != *self.tip_now.borrow() {
            let icon = NOTIFYICONDATAW {
                uFlags: NIF_TIP | NIF_SHOWTIP,
                szTip: units(&tip),
                ..icon_of(window)
            };
            tell(NIM_MODIFY, &icon);
            self.tip_now.replace(tip);
        }
    }

    /// Without the icon the notes wait until it's there.
    fn say_all(&self, window: HWND) {
        while self.is_there.get()
            && let Ok(text) = self.to_say.try_recv()
        {
            let picture = self.picture.borrow();
            let note = NOTIFYICONDATAW {
                uFlags: NIF_INFO,
                szInfoTitle: units("Soundboard"),
                szInfo: units(&text),
                dwInfoFlags: NIIF_USER | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME,
                hBalloonIcon: picture.as_ref().map(Icon::handle).unwrap_or_default(),
                ..icon_of(window)
            };
            tell(NIM_MODIFY, &note);
        }
    }
}

/// What Windows knows the icon by, and nothing else yet.
fn icon_of(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: ID,
        ..NOTIFYICONDATAW::default()
    }
}

/// `false` if it didn't work.
fn tell(what: NOTIFY_ICON_MESSAGE, icon: &NOTIFYICONDATAW) -> bool {
    unsafe { Shell_NotifyIconW(what, icon) }.as_bool()
}

extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(ours) = OURS.with_borrow(Option::clone) else {
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    };
    match message {
        // Nothing, but it's also what a message is that Windows couldn't register.
        WM_NULL => {}
        // Anybody can send this one, and then the icon would be gone.
        WM_CLOSE => {}
        ICON => {
            if let Some(deed) = meaning(lparam) {
                ours.does(window, deed, wparam);
            }
        }
        SAY => ours.say_all(window),
        WM_TIMER => ours.show(window),
        ENOUGH => unsafe {
            // It can be open.
            let _ = EndMenu();
            let _ = DestroyWindow(window);
        },
        WM_DESTROY => {
            tell(NIM_DELETE, &icon_of(window));
            unsafe { PostQuitMessage(0) };
        }
        _ if message == ours.new_taskbar => ours.show(window),
        _ if message == ours.open => {
            ours.pick(window, Pick::Open);
            return LRESULT(ANSWER);
        }
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::sleep;
    use std::time::Instant;
    use windows::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_PARENT, GMDI_USEDISABLED, GetAncestor, GetDesktopWindow, GetMenuDefaultItem,
        GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, IsWindow, IsWindowVisible,
        MF_BYPOSITION, MF_CHECKED, MF_SEPARATOR, SendMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_RBUTTONUP,
    };

    /// Windows' menu made from this one: every line's text, whether it has a tick, and what it
    /// does. Nobody ever sees it.
    fn as_windows_has_it(muted: bool) -> Vec<(String, bool, Option<Pick>)> {
        let entries = entries(muted);
        let menu = Menu::of(&entries).unwrap();
        let count = unsafe { GetMenuItemCount(Some(menu.0)) };
        let line = |at: i32| {
            let state = unsafe { GetMenuState(menu.0, at as u32, MF_BYPOSITION) };
            if state & MF_SEPARATOR.0 != 0 {
                return ("-".into(), false, None);
            }
            let mut text = [0; 64];
            let length =
                unsafe { GetMenuStringW(menu.0, at as u32, Some(&mut text), MF_BYPOSITION) };
            let text = String::from_utf16(&text[..length as usize]).unwrap();
            let id = unsafe { GetMenuItemID(menu.0, at) };
            (text, state & MF_CHECKED.0 != 0, picked(&entries, id as i32))
        };
        // The bold one is what a click on the icon does.
        let bold = unsafe { GetMenuDefaultItem(menu.0, 1, GMDI_USEDISABLED) };
        assert_eq!(bold, 0);
        (0..count).map(line).collect()
    }

    #[test]
    fn every_entry_of_the_menu_is_there_in_order() {
        let line = || ("-".to_string(), false, None);
        let entry = |text: &str, pick| (text.to_string(), false, Some(pick));
        assert_eq!(
            as_windows_has_it(false),
            [
                entry("Open", Pick::Open),
                line(),
                entry("Mute mic", Pick::MuteMic(true)),
                entry("Stop all sounds", Pick::StopAll),
                line(),
                entry("Turn off", Pick::TurnOff),
            ]
        );
        // 0 is what Windows says when the user has picked nothing.
        assert_eq!(picked(&entries(false), 0), None);
    }

    /// Also when the mute key was pressed while the menu was open: it does what the menu showed.
    #[test]
    fn mute_mic_does_what_it_shows() {
        for muted in [false, true] {
            let menu = as_windows_has_it(muted);
            let (_, ticked, pick) = &menu[2];
            assert_eq!((*ticked, *pick), (muted, Some(Pick::MuteMic(!muted))));
            let ticked: Vec<&str> = menu
                .iter()
                .filter(|(_, ticked, _)| *ticked)
                .map(|(text, ..)| text.as_str())
                .collect();
            assert_eq!(ticked, if muted { vec!["Mute mic"] } else { vec![] });
        }
    }

    #[test]
    fn a_click_and_enter_open_it() {
        // The upper half says which icon it is about.
        let meaning = |event: u32| meaning(LPARAM((ID << 16 | event) as isize));
        assert_eq!(meaning(NIN_SELECT), Some(Deed::Open));
        assert_eq!(meaning(NIN_KEYSELECT), Some(Deed::Open));
        assert_eq!(meaning(NIN_BALLOONUSERCLICK), Some(Deed::Open));
        assert_eq!(meaning(WM_CONTEXTMENU), Some(Deed::Menu));
        assert_eq!(meaning(WM_MOUSEMOVE), Some(Deed::Look));
        assert_eq!(meaning(NIN_POPUPOPEN), Some(Deed::Look));
        // Windows sends these as well, and they would only count twice.
        for event in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONUP] {
            assert_eq!(meaning(event), None);
        }
    }

    #[test]
    fn a_long_tip_is_cut_at_a_whole_character() {
        let tip = |text: &str| {
            let units = units::<128>(text);
            let end = units.iter().position(|unit| *unit == 0).expect("no end");
            assert!(units[end..].iter().all(|unit| *unit == 0));
            String::from_utf16(&units[..end]).expect("half a character")
        };
        assert_eq!(tip(""), "");
        assert_eq!(tip("Soundboard\nReady. ä€😀"), "Soundboard\nReady. ä€😀");
        let long = "x".repeat(127);
        assert_eq!(tip(&long), long);
        assert_eq!(tip(&"x".repeat(500)), long);
        // This one takes two units.
        let fits = "x".repeat(125) + "😀";
        assert_eq!(tip(&fits), fits);
        assert_eq!(tip(&("x".repeat(126) + "😀!")), "x".repeat(126));
    }

    /// An icon that isn't beside the clock, and the picks from it.
    fn unseen(names: Names) -> (Tray, mpsc::Receiver<Pick>) {
        let (pick, picks) = mpsc::channel();
        let on_pick = move |picked| pick.send(picked).unwrap();
        let tray = Tray::start_as(names, false, || "tip".into(), || false, on_pick);
        (tray, picks)
    }

    #[test]
    fn what_the_user_does_to_the_icon_reaches_the_app() {
        let (ask, asked) = mpsc::channel();
        let (pick, picks) = mpsc::channel();
        let tip = move || {
            ask.send(()).unwrap();
            "tip".into()
        };
        let on_pick = move |picked| pick.send(picked).unwrap();
        let tray = Tray::start_as(Names::of_a_test(), false, tip, || false, on_pick);
        let tells = |event: u32| {
            let about = LPARAM((ID << 16 | event) as isize);
            unsafe { SendMessageW(tray.hwnd(), ICON, None, Some(about)) };
        };
        tells(WM_MOUSEMOVE);
        assert_eq!((asked.try_iter().count(), picks.try_iter().count()), (1, 0));
        tells(WM_LBUTTONDOWN);
        tells(NIN_SELECT);
        assert_eq!(asked.try_iter().count(), 0);
        assert_eq!(picks.try_iter().collect::<Vec<_>>(), [Pick::Open]);
    }

    #[test]
    fn a_second_copy_gets_an_answer_and_nobody_else_can_close_the_window() {
        let names = Names::of_a_test();
        let (tray, picks) = unseen(names.clone());
        let window = tray.hwnd();
        let send = |message| unsafe { SendMessageW(window, message, None, None) };
        assert_eq!(send(names.message()).0, ANSWER);
        assert_eq!(picks.try_recv(), Ok(Pick::Open));
        // Any program can send this one.
        send(WM_CLOSE);
        assert_eq!(send(names.message()).0, ANSWER);

        // One that's only there for messages has another parent, and never hears that Explorer
        // has started again.
        assert_eq!(unsafe { GetAncestor(window, GA_PARENT) }, unsafe {
            GetDesktopWindow()
        });
        assert!(!unsafe { IsWindowVisible(window) }.as_bool());
        drop(tray);
        assert!(!unsafe { IsWindow(Some(window)) }.as_bool());
    }

    /// Adds the real icon for a moment. It shows no menu and no note.
    #[test]
    #[ignore = "puts an icon beside the clock"]
    fn windows_knows_the_icon() {
        let muted = Arc::<AtomicBool>::default();
        let asked = muted.clone();
        let tray = Tray::start_as(
            Names::of_a_test(),
            true,
            || "Soundboard\nA test, gone in a moment.".into(),
            move || asked.load(Ordering::SeqCst),
            |_| {},
        );
        let which = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: tray.hwnd(),
            uID: ID,
            ..Default::default()
        };
        let place = || unsafe { Shell_NotifyIconGetRect(&which) };
        let start = Instant::now();
        while place().is_err() {
            assert!(start.elapsed() < Duration::from_secs(10), "{:?}", place());
            sleep(Duration::from_millis(20));
        }
        println!("after {:?} at {:?}", start.elapsed(), place());
        drop(tray);
        println!("then {:?}", place());
        assert!(place().is_err());
    }
}

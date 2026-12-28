//! Global hotkeys, and catching a new key when the user wants to change one.
//!
//! Windows ties a hotkey to the thread that registered it, so one thread does all of it.
//! Which keys are pressed is never printed or logged.

use crate::library::PadId;
use crate::log::note;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyState, VK_NUMLOCK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW,
    WM_APP,
};

/// How often a capture looks at the keyboard.
const POLL: Duration = Duration::from_millis(5);
/// A capture that gets no key gives up.
const CAPTURE_FOR: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Pad(PadId),
    StopAll,
    MuteMic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyProblem {
    TakenByAnotherProgram,
    NotAllowed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Captured {
    Key(String),
    NotAllowed,
    /// Escape or 10 seconds cancels.
    Cancelled,
}

type Problems = Vec<(HotkeyAction, HotkeyProblem)>;

enum Request {
    Set(Vec<(HotkeyAction, String)>, mpsc::Sender<Problems>),
    Capture {
        answer: mpsc::Sender<Captured>,
        started: mpsc::Sender<()>,
    },
    Quit,
}

/// Dropping it ends its thread and gives the keys back.
pub struct Hotkeys {
    requests: mpsc::Sender<Request>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Hotkeys {
    /// `on_press` runs on the hotkey thread and must not call back into `Hotkeys`.
    pub fn start(on_press: impl Fn(HotkeyAction) + Send + Sync + 'static) -> Hotkeys {
        Self::start_with(on_press, key_is_down)
    }

    /// `is_down` says whether the key with this virtual key code is down. A capture asks, and so
    /// does `report_presses`, about Shift.
    fn start_with(
        on_press: impl Fn(HotkeyAction) + Send + Sync + 'static,
        is_down: impl Fn(u16) -> bool + Send + 'static,
    ) -> Hotkeys {
        let (requests, received) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("hotkeys".into())
            .spawn(move || {
                let mut message = MSG::default();
                // This gives the thread its message queue, so that nothing posted to it from
                // now on gets lost.
                let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
                let _ = ready.send(unsafe { GetCurrentThreadId() });
                Worker::new(on_press, is_down).run(&received);
            })
            .expect("can't start the hotkey thread");
        Hotkeys {
            requests,
            thread_id: started.recv().expect("the hotkey thread is gone"),
            thread: Some(thread),
        }
    }

    /// Replaces the whole set, and says which keys don't work. Ends a capture. Each hotkey also
    /// works while Shift, Ctrl or both are held, and those of Stop all and Mute mic with Alt too.
    pub fn set(&self, wanted: Vec<(HotkeyAction, String)>) -> Vec<(HotkeyAction, HotkeyProblem)> {
        let (reply, problems) = mpsc::channel();
        self.send(Request::Set(wanted, reply));
        problems.recv().expect("the hotkey thread is gone")
    }

    /// Catches the next key, and answers once it is up again. Hotkeys pause until then.
    pub fn capture(&self) -> mpsc::Receiver<Captured> {
        let (answer, receiver) = mpsc::channel();
        let (started, paused) = mpsc::channel();
        self.send(Request::Capture { answer, started });
        // From here on the hotkeys are off, and every key that goes down counts.
        let _ = paused.recv();
        receiver
    }

    fn send(&self, request: Request) {
        // Both only fail when the thread has ended, and then the reply channel says so.
        let _ = self.requests.send(request);
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        self.send(Request::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

thread_local! {
    /// What has happened to the hotkeys of this thread and isn't handled yet.
    static EVENTS: RefCell<Vec<GlobalHotKeyEvent>> = const { RefCell::new(Vec::new()) };
}

/// The library takes one handler for the whole process and calls it on the thread that
/// registered the key. So each thread collects its own events.
fn collect_events() {
    GlobalHotKeyEvent::set_event_handler(Some(|event: GlobalHotKeyEvent| {
        EVENTS.with_borrow_mut(|events| events.push(event));
    }));
}

/// What the hotkey thread owns.
struct Worker<P, K> {
    on_press: P,
    is_down: K,
    /// `None` if Windows refused to make one. Then no hotkey works.
    manager: Option<GlobalHotKeyManager>,
    /// Everything that should set something off since the last `set`.
    wanted: Combinations,
    /// The ones Windows has given us, by id.
    registered: HashMap<u32, HotKey>,
    /// The keys that are down, with the id of the combination that came last from each.
    held: HashMap<Code, u32>,
    capture: Option<(Listening, mpsc::Sender<Captured>)>,
}

impl<P: Fn(HotkeyAction), K: Fn(u16) -> bool> Worker<P, K> {
    fn new(on_press: P, is_down: K) -> Self {
        collect_events();
        Self {
            on_press,
            is_down,
            manager: GlobalHotKeyManager::new()
                .inspect_err(|error| note(format_args!("Hotkeys can't work: {error}")))
                .ok(),
            wanted: Combinations::new(),
            registered: HashMap::new(),
            held: HashMap::new(),
            capture: None,
        }
    }

    fn run(mut self, requests: &mpsc::Receiver<Request>) {
        let mut message = MSG::default();
        loop {
            // The library's window gets the presses as messages, so they have to be passed on.
            if self.capture.is_some() {
                thread::sleep(POLL);
                while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe { DispatchMessageW(&message) };
                }
            } else {
                if unsafe { GetMessageW(&mut message, None, 0, 0) }.0 <= 0 {
                    break;
                }
                unsafe { DispatchMessageW(&message) };
            }
            self.report_presses();
            while let Ok(request) = requests.try_recv() {
                match request {
                    Request::Set(wanted, reply) => {
                        let capture = self.capture.take();
                        let problems = self.set(wanted);
                        if let Some((_, answer)) = capture {
                            let _ = answer.send(Captured::Cancelled);
                        }
                        let _ = reply.send(problems);
                    }
                    Request::Capture { answer, started } => {
                        self.unregister_all();
                        let listening = Listening::new(&self.is_down, Instant::now());
                        if let Some((_, first)) = self.capture.replace((listening, answer)) {
                            let _ = first.send(Captured::Cancelled);
                        }
                        let _ = started.send(());
                    }
                    Request::Quit => return self.quit(),
                }
            }
            self.listen();
        }
        self.quit();
    }

    /// One press counts once. When Shift is let go while the key stays down, the key goes on
    /// without it, and Windows sends that as another combination.
    fn report_presses(&mut self) {
        for event in EVENTS.take() {
            // An event can still be on its way when its key has just been given back.
            let Some(hotkey) = self.registered.get(&event.id) else {
                continue;
            };
            if event.state == HotKeyState::Released {
                self.held.remove(&hotkey.key);
                continue;
            }
            let last = self.held.insert(hotkey.key, event.id);
            // Windows holds back the repeats of the same combination, so that is a new press.
            let is_new = last.is_none_or(|last| last == event.id);
            if is_new && let Some((_, action)) = self.wanted.get(&event.id) {
                (self.on_press)(*action);
            }
        }
        // With Shift down, Windows takes the numbers and the point of the numpad for other keys.
        // Their "up" is then that of another key, so nothing would ever say that they went up.
        if (self.is_down)(VK_SHIFT) {
            self.held.retain(|&key, _| !needs_num_lock(key));
        }
    }

    fn set(&mut self, asked: Vec<(HotkeyAction, String)>) -> Problems {
        let asked: Vec<_> = asked
            .into_iter()
            .map(|(action, text)| (action, allowed(&text)))
            .collect();
        self.wanted = combinations(&asked);
        // The ones that go on being wanted stay registered all along.
        let unwanted = |id: &u32, _: &mut HotKey| !self.wanted.contains_key(id);
        let gone = self.registered.extract_if(unwanted);
        let gone = gone.map(|(_, hotkey)| hotkey).collect();
        self.give_back(gone);
        self.register_wanted();
        let problem = |(action, key): (HotkeyAction, Option<HotKey>)| {
            let Some(key) = key else {
                return Some((action, HotkeyProblem::NotAllowed));
            };
            let id = key.id();
            let works = self.registered.contains_key(&id) && self.wanted[&id].1 == action;
            // Whatever else can go wrong looks the same to the user: the key doesn't work.
            (!works).then_some((action, HotkeyProblem::TakenByAnotherProgram))
        };
        asked.into_iter().filter_map(problem).collect()
    }

    fn register_wanted(&mut self) {
        let Some(manager) = &self.manager else {
            return;
        };
        for (id, (key, _)) in &self.wanted {
            if !self.registered.contains_key(id) && manager.register(*key).is_ok() {
                self.registered.insert(*id, *key);
            }
        }
    }

    fn unregister_all(&mut self) {
        let all = self.registered.drain();
        let all = all.map(|(_, hotkey)| hotkey).collect();
        self.give_back(all);
    }

    fn give_back(&mut self, hotkeys: Vec<HotKey>) {
        for hotkey in hotkeys {
            if let Some(manager) = &self.manager {
                let _ = manager.unregister(hotkey);
            }
            // Nobody says any more when it goes up.
            self.held.remove(&hotkey.key);
        }
    }

    /// Looks at the keyboard if a capture is going on.
    fn listen(&mut self) {
        let Some((listening, _)) = &mut self.capture else {
            return;
        };
        let Some(captured) = listening.poll(&self.is_down, Instant::now()) else {
            return;
        };
        let Some((_, answer)) = self.capture.take() else {
            return;
        };
        self.register_wanted();
        let _ = answer.send(captured);
    }

    fn quit(mut self) {
        self.unregister_all();
        if let Some((_, answer)) = self.capture.take() {
            let _ = answer.send(Captured::Cancelled);
        }
    }
}

fn key_is_down(key: u16) -> bool {
    // The high bit is set while the key is down.
    unsafe { GetAsyncKeyState(key.into()) < 0 }
}

// Windows' virtual key codes that a capture looks at.
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_ALT: u16 = 0x12;
const VK_ESCAPE: u16 = 0x1B;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;

/// Mouse buttons and modifiers: they are never the key of a hotkey.
fn never_the_key(key: u16) -> bool {
    matches!(
        key,
        0x01 | 0x02
            | 0x04..=0x06
            | VK_SHIFT..=VK_ALT
            | VK_LWIN
            | VK_RWIN
            // Left and right Shift, Ctrl and Alt.
            | 0xA0..=0xA5
    )
}

/// One capture: waits for the first key that goes down, and then until it is up again. A
/// hotkey that is registered while its key is still held would fire at once.
struct Listening {
    /// Keys that were down at the start and haven't been released yet.
    held: [bool; 256],
    ends: Instant,
    /// The key that went down first, and what it answers.
    caught: Option<(u16, Captured)>,
}

impl Listening {
    fn new(is_down: impl Fn(u16) -> bool, now: Instant) -> Self {
        Self {
            held: std::array::from_fn(|key| is_down(key as u16)),
            ends: now + CAPTURE_FOR,
            caught: None,
        }
    }

    /// The answer, once there is one.
    fn poll(&mut self, is_down: impl Fn(u16) -> bool, now: Instant) -> Option<Captured> {
        if let Some((key, answer)) = &self.caught {
            if !is_down(*key) {
                return Some(answer.clone());
            }
            return (now >= self.ends).then_some(Captured::Cancelled);
        }
        if now >= self.ends {
            return Some(Captured::Cancelled);
        }
        let mut first = None;
        for (key, held) in (0..).zip(&mut self.held) {
            if !is_down(key) {
                *held = false;
            } else if !*held && first.is_none() && !never_the_key(key) {
                first = Some(key);
            }
        }
        let key = first?;
        self.caught = Some((key, answer(key, is_down)));
        None
    }
}

/// What this key answers, with the modifiers that are down now.
fn answer(key: u16, is_down: impl Fn(u16) -> bool) -> Captured {
    if key == VK_ESCAPE {
        return Captured::Cancelled;
    }
    let mut modifiers = Modifiers::empty();
    for (modifier, down) in [
        (Modifiers::SHIFT, is_down(VK_SHIFT)),
        (Modifiers::CONTROL, is_down(VK_CONTROL)),
        (Modifiers::ALT, is_down(VK_ALT)),
        (Modifiers::META, is_down(VK_LWIN) || is_down(VK_RWIN)),
    ] {
        modifiers.set(modifier, down);
    }
    let text = code(key).map(|code| HotKey::new(Some(modifiers), code).into_string());
    match text {
        Some(text) if is_allowed(&text) => Captured::Key(text),
        _ => Captured::NotAllowed,
    }
}

/// F1 to F24, from virtual key 0x70 on.
#[rustfmt::skip]
const FUNCTION_KEYS: [Code; 24] = [
    Code::F1, Code::F2, Code::F3, Code::F4, Code::F5, Code::F6, Code::F7, Code::F8,
    Code::F9, Code::F10, Code::F11, Code::F12, Code::F13, Code::F14, Code::F15, Code::F16,
    Code::F17, Code::F18, Code::F19, Code::F20, Code::F21, Code::F22, Code::F23, Code::F24,
];

/// The numpad keys that can be hotkeys, with their virtual key codes.
#[rustfmt::skip]
const NUMPAD_KEYS: [(u16, Code); 15] = [
    (0x60, Code::Numpad0), (0x61, Code::Numpad1), (0x62, Code::Numpad2),
    (0x63, Code::Numpad3), (0x64, Code::Numpad4), (0x65, Code::Numpad5),
    (0x66, Code::Numpad6), (0x67, Code::Numpad7), (0x68, Code::Numpad8),
    (0x69, Code::Numpad9), (0x6A, Code::NumpadMultiply), (0x6B, Code::NumpadAdd),
    (0x6D, Code::NumpadSubtract), (0x6E, Code::NumpadDecimal), (0x6F, Code::NumpadDivide),
];

/// Letters, digits and punctuation: the keys that type something.
#[rustfmt::skip]
const TYPING_KEYS: [(u16, Code); 48] = [
    (0x30, Code::Digit0), (0x31, Code::Digit1), (0x32, Code::Digit2), (0x33, Code::Digit3),
    (0x34, Code::Digit4), (0x35, Code::Digit5), (0x36, Code::Digit6), (0x37, Code::Digit7),
    (0x38, Code::Digit8), (0x39, Code::Digit9),
    (0x41, Code::KeyA), (0x42, Code::KeyB), (0x43, Code::KeyC), (0x44, Code::KeyD),
    (0x45, Code::KeyE), (0x46, Code::KeyF), (0x47, Code::KeyG), (0x48, Code::KeyH),
    (0x49, Code::KeyI), (0x4A, Code::KeyJ), (0x4B, Code::KeyK), (0x4C, Code::KeyL),
    (0x4D, Code::KeyM), (0x4E, Code::KeyN), (0x4F, Code::KeyO), (0x50, Code::KeyP),
    (0x51, Code::KeyQ), (0x52, Code::KeyR), (0x53, Code::KeyS), (0x54, Code::KeyT),
    (0x55, Code::KeyU), (0x56, Code::KeyV), (0x57, Code::KeyW), (0x58, Code::KeyX),
    (0x59, Code::KeyY), (0x5A, Code::KeyZ),
    (0xBA, Code::Semicolon), (0xBB, Code::Equal), (0xBC, Code::Comma), (0xBD, Code::Minus),
    (0xBE, Code::Period), (0xBF, Code::Slash), (0xC0, Code::Backquote),
    (0xDB, Code::BracketLeft), (0xDC, Code::Backslash), (0xDD, Code::BracketRight),
    (0xDE, Code::Quote), (0xE2, Code::IntlBackslash),
];

/// Ctrl plus one of these does something in most programs.
#[rustfmt::skip]
const SHORTCUTS: [Code; 14] = [
    Code::KeyA, Code::KeyC, Code::KeyF, Code::KeyN, Code::KeyO, Code::KeyP, Code::KeyR,
    Code::KeyS, Code::KeyT, Code::KeyV, Code::KeyW, Code::KeyX, Code::KeyY, Code::KeyZ,
];

/// The key behind a virtual key code, if it is one that can be a hotkey.
fn code(key: u16) -> Option<Code> {
    if let Some(&code) = key
        .checked_sub(0x70)
        .and_then(|index| FUNCTION_KEYS.get(usize::from(index)))
    {
        return Some(code);
    }
    let mut keys = NUMPAD_KEYS.iter().chain(&TYPING_KEYS);
    keys.find(|(other, _)| *other == key).map(|&(_, code)| code)
}

/// Whether this can set something off: it arrives, and neither typing nor a common shortcut nor
/// Windows itself uses it.
fn is_usable(hotkey: HotKey) -> bool {
    let (modifiers, key) = (hotkey.mods, hotkey.key);
    if modifiers.contains(Modifiers::META) {
        return false;
    }
    let shift = modifiers.contains(Modifiers::SHIFT);
    let control = modifiers.contains(Modifiers::CONTROL);
    let alt = modifiers.contains(Modifiers::ALT);
    if FUNCTION_KEYS.contains(&key) {
        // Windows keeps F12 for itself, and Alt+F4 closes programs.
        key != Code::F12 && !(key == Code::F4 && modifiers == Modifiers::ALT)
    } else if on_numpad(key) {
        // Windows turns Shift+Num 1 into End.
        !(shift && needs_num_lock(key))
    } else if TYPING_KEYS.iter().any(|&(_, code)| code == key) {
        alt || control && (shift || !SHORTCUTS.contains(&key))
    } else {
        false
    }
}

/// The hotkey behind a text, if it may be one. No key of the numpad may be with Shift, so that
/// they all follow the same rule.
fn allowed(text: &str) -> Option<HotKey> {
    let hotkey: HotKey = text.parse().ok()?;
    let shift_on_numpad = hotkey.mods.contains(Modifiers::SHIFT) && on_numpad(hotkey.key);
    (is_usable(hotkey) && !shift_on_numpad).then_some(hotkey)
}

fn on_numpad(key: Code) -> bool {
    NUMPAD_KEYS.iter().any(|&(_, code)| code == key)
}

/// The numpad's digits and point. Without Num Lock they are other keys, such as End and Delete.
fn needs_num_lock(key: Code) -> bool {
    // The first 10 are the digits.
    key == Code::NumpadDecimal || NUMPAD_KEYS[..10].iter().any(|&(_, code)| code == key)
}

/// What may be held along with a hotkey, the fewest first. Windows sets off a hotkey only while
/// exactly its own modifiers are down, but games use Shift, Ctrl and Alt all the time.
const ALSO_HELD: [Modifiers; 8] = {
    let (shift, control, alt) = (Modifiers::SHIFT, Modifiers::CONTROL, Modifiers::ALT);
    [
        Modifiers::empty(),
        shift,
        control,
        alt,
        shift.union(control),
        shift.union(alt),
        control.union(alt),
        shift.union(control).union(alt),
    ]
};

/// What each combination of keys sets off, by its id.
type Combinations = HashMap<u32, (HotKey, HotkeyAction)>;

/// Everything that sets off these actions. Each combination belongs to the first who asked for
/// it, or else to the one whose own hotkey is nearest to it, and of two that are as near, to the
/// one that was asked for first.
fn combinations(asked: &[(HotkeyAction, Option<HotKey>)]) -> Combinations {
    let mut all = Combinations::new();
    // How many modifiers come on top of one's own.
    for added in 0..=3 {
        for &(action, own) in asked {
            let Some(own) = own else {
                continue;
            };
            for held in ALSO_HELD {
                // Many programs do something with Alt, so only what matters most takes it.
                let too_much =
                    held.contains(Modifiers::ALT) && matches!(action, HotkeyAction::Pad(_));
                if held.bits().count_ones() != added || too_much || own.mods.intersects(held) {
                    continue;
                }
                let hotkey = HotKey::new(Some(own.mods | held), own.key);
                if is_usable(hotkey) {
                    all.entry(hotkey.id()).or_insert((hotkey, action));
                }
            }
        }
    }
    all
}

/// Whether this may be a hotkey. Nothing that typing or common shortcuts use is.
pub fn is_allowed(hotkey: &str) -> bool {
    allowed(hotkey).is_some()
}

/// A saved hotkey as the keyboard shows it, such as `Ctrl+Num 1`.
pub fn label(hotkey: &str) -> String {
    let Ok(parsed) = hotkey.parse::<HotKey>() else {
        return hotkey.into();
    };
    let mut label = String::new();
    for (modifier, name) in [
        (Modifiers::CONTROL, "Ctrl+"),
        (Modifiers::ALT, "Alt+"),
        (Modifiers::SHIFT, "Shift+"),
        (Modifiers::META, "Win+"),
    ] {
        if parsed.mods.contains(modifier) {
            label.push_str(name);
        }
    }
    let code = parsed.key.to_string();
    let key = match parsed.key {
        Code::NumpadAdd => "Num +",
        Code::NumpadSubtract => "Num -",
        Code::NumpadMultiply => "Num *",
        Code::NumpadDivide => "Num /",
        Code::NumpadDecimal => "Num .",
        Code::Semicolon => ";",
        Code::Equal => "=",
        Code::Comma => ",",
        Code::Minus => "-",
        Code::Period => ".",
        Code::Slash => "/",
        Code::Backquote => "`",
        Code::BracketLeft => "[",
        Code::Backslash | Code::IntlBackslash => "\\",
        Code::BracketRight => "]",
        Code::Quote => "'",
        _ => {
            if let Some(digit) = code.strip_prefix("Numpad") {
                label.push_str("Num ");
                digit
            } else {
                let letter = code.strip_prefix("Key");
                letter.or(code.strip_prefix("Digit")).unwrap_or(&code)
            }
        }
    };
    label.push_str(key);
    label
}

pub fn num_lock_on() -> bool {
    // The low bit is set while the lock is on.
    unsafe { GetKeyState(VK_NUMLOCK.0.into()) & 1 != 0 }
}

/// Whether one of these hotkeys can't fire because Num Lock is off.
pub fn numpad_keys_dead(hotkeys: &[String], num_lock_on: bool) -> bool {
    !num_lock_on
        && hotkeys.iter().any(|text| {
            text.parse::<HotKey>()
                .is_ok_and(|hotkey| needs_num_lock(hotkey.key))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        VIRTUAL_KEY, VK_1, VK_A, VK_CONTROL, VK_ESCAPE, VK_F9, VK_F24, VK_LBUTTON, VK_LCONTROL,
        VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MBUTTON, VK_MENU, VK_NUMPAD1, VK_RBUTTON, VK_RCONTROL,
        VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_VOLUME_UP, VK_XBUTTON1, VK_XBUTTON2,
    };

    /// A made-up keyboard, so that no test reads the real one.
    #[derive(Clone, Default)]
    struct Keyboard(Arc<Mutex<HashSet<u16>>>);

    impl Keyboard {
        fn press(&self, key: VIRTUAL_KEY) {
            self.0.lock().unwrap().insert(key.0);
        }

        fn release(&self, key: VIRTUAL_KEY) {
            self.0.lock().unwrap().remove(&key.0);
        }

        fn tap(&self, key: VIRTUAL_KEY) {
            self.press(key);
            thread::sleep(Duration::from_millis(50));
            self.release(key);
        }

        fn state(&self) -> impl Fn(u16) -> bool + Send + 'static {
            let keys = self.0.clone();
            move |key| keys.lock().unwrap().contains(&key)
        }
    }

    fn hotkeys(keyboard: &Keyboard) -> Hotkeys {
        Hotkeys::start_with(|_| {}, keyboard.state())
    }

    /// Whether nothing on this PC holds exactly this combination at the moment.
    fn free(hotkey: &str) -> bool {
        let manager = GlobalHotKeyManager::new().unwrap();
        let hotkey = hotkey.parse().unwrap();
        let free = manager.register(hotkey).is_ok();
        let _ = manager.unregister(hotkey);
        free
    }

    const PAD: HotkeyAction = HotkeyAction::Pad(PadId(1));
    const OTHER_PAD: HotkeyAction = HotkeyAction::Pad(PadId(2));

    const SOON: Duration = Duration::from_secs(2);

    #[test]
    fn typing_can_never_set_off_a_sound() {
        for ok in [
            "F9",
            "shift+F5",
            "Numpad1",
            "NumpadAdd",
            "control+Numpad1",
            "control+alt+Digit1",
            "alt+KeyQ",
            "shift+control+KeyK",
        ] {
            assert!(is_allowed(ok), "{ok}");
        }
        for no in [
            "KeyA",
            "Digit1",
            "Space",
            "End",
            "shift+KeyA",
            "shift+Digit1",
            "shift+Numpad1",
            "F12",
            "alt+F4",
            "alt+Tab",
            "control+KeyA",
            "control+KeyC",
            "control+KeyS",
            "control+KeyV",
            "control+KeyX",
            "control+KeyY",
            "control+KeyZ",
        ] {
            assert!(!is_allowed(no), "{no}");
        }
    }

    #[test]
    fn every_kind_of_key_follows_its_rule() {
        for ok in [
            "F1",
            "F11",
            "F13",
            "F24",
            "shift+control+alt+F4",
            "control+F4",
            "NumpadSubtract",
            "NumpadMultiply",
            "NumpadDivide",
            "NumpadDecimal",
            "alt+Numpad0",
            "control+alt+Numpad9",
            "control+KeyB",
            "control+KeyQ",
            "control+Digit1",
            "control+Comma",
            "alt+KeyC",
            "shift+alt+Period",
            "shift+control+KeyC",
        ] {
            assert!(is_allowed(ok), "{ok}");
        }
        for no in [
            "shift+F12",
            "control+alt+F12",
            "F25",
            "shift+control+NumpadAdd",
            "shift+alt+Numpad1",
            "NumpadEnter",
            "Comma",
            "shift+Slash",
            "control+KeyF",
            "control+KeyN",
            "control+KeyO",
            "control+KeyP",
            "control+KeyR",
            "control+KeyT",
            "control+KeyW",
            "control+Space",
            "alt+Escape",
            "alt+Enter",
            "control+Backspace",
            "alt+ArrowUp",
            "control+Home",
            "shift+control+Delete",
            "MediaPlayPause",
            "meta+F9",
            "super+alt+KeyQ",
            "",
            "shift",
            "control+",
            "not a key",
        ] {
            assert!(!is_allowed(no), "{no}");
        }
    }

    #[test]
    fn labels_read_like_the_keyboard() {
        for (saved, shown) in [
            ("Numpad1", "Num 1"),
            ("NumpadAdd", "Num +"),
            ("control+alt+Digit1", "Ctrl+Alt+1"),
            ("shift+F5", "Shift+F5"),
            ("shift+control+alt+KeyK", "Ctrl+Alt+Shift+K"),
            ("NumpadSubtract", "Num -"),
            ("NumpadMultiply", "Num *"),
            ("NumpadDivide", "Num /"),
            ("NumpadDecimal", "Num ."),
            ("alt+Comma", "Alt+,"),
            ("not a key", "not a key"),
        ] {
            assert_eq!(label(saved), shown);
        }
    }

    #[test]
    fn num_lock_only_matters_for_numpad_digits() {
        assert!(numpad_keys_dead(&["Numpad1".into()], false));
        assert!(!numpad_keys_dead(&["Numpad1".into()], true));
        assert!(!numpad_keys_dead(&["NumpadAdd".into(), "F9".into()], false));
        // The numpad's point turns into Delete, like the digits turn into End and so on.
        assert!(numpad_keys_dead(&["control+NumpadDecimal".into()], false));
    }

    #[test]
    fn a_key_press_arrives_within_50_ms() {
        let (sender, receiver) = mpsc::channel();
        let keys = Hotkeys::start(move |action| {
            sender.send(action).unwrap();
        });
        assert!(
            keys.set(vec![(HotkeyAction::StopAll, "F24".into())])
                .is_empty()
        );
        press_with_send_input(VK_F24);
        assert_eq!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Ok(HotkeyAction::StopAll)
        );
    }

    fn press_with_send_input(key: VIRTUAL_KEY) {
        let input = |flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let inputs = [input(KEYBD_EVENT_FLAGS(0)), input(KEYEVENTF_KEYUP)];
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        assert_eq!(sent, 2);
    }

    #[test]
    fn a_taken_key_is_reported() {
        let first = hotkeys(&Keyboard::default());
        let second = hotkeys(&Keyboard::default());
        first.set(vec![(HotkeyAction::StopAll, "control+alt+F23".into())]);
        assert_eq!(
            second.set(vec![(HotkeyAction::MuteMic, "control+alt+F23".into())]),
            [(HotkeyAction::MuteMic, HotkeyProblem::TakenByAnotherProgram)]
        );
    }

    #[test]
    fn the_first_of_two_gets_a_key_and_a_refused_key_stays_free() {
        let keys = hotkeys(&Keyboard::default());
        let pad = HotkeyAction::Pad(PadId(1));
        assert_eq!(
            keys.set(vec![
                (HotkeyAction::StopAll, "shift+control+alt+F13".into()),
                (pad, "shift+control+alt+F13".into()),
                (HotkeyAction::MuteMic, "shift+control+alt+Numpad1".into()),
            ]),
            [
                (pad, HotkeyProblem::TakenByAnotherProgram),
                (HotkeyAction::MuteMic, HotkeyProblem::NotAllowed),
            ]
        );
        assert!(free("shift+control+alt+Numpad1"));
    }

    /// What these hotkeys set off, by the text of each combination.
    fn all_of(asked: &[(HotkeyAction, &str)]) -> HashMap<String, HotkeyAction> {
        let asked = asked.iter().map(|(action, text)| (*action, allowed(text)));
        let all = combinations(&asked.collect::<Vec<_>>());
        let all = all.into_values();
        all.map(|(key, action)| (key.into_string(), action))
            .collect()
    }

    #[test]
    fn a_hotkey_works_while_shift_or_ctrl_is_held() {
        let (stop, mute) = (HotkeyAction::StopAll, HotkeyAction::MuteMic);
        for (action, hotkey, extras) in [
            (PAD, "F10", "shift+F10 control+F10 shift+control+F10"),
            (PAD, "control+alt+Digit1", "shift+control+alt+Digit1"),
            (PAD, "shift+F5", "shift+control+F5"),
            (PAD, "control+KeyB", "shift+control+KeyB"),
            (
                PAD,
                "alt+Comma",
                "shift+alt+Comma control+alt+Comma shift+control+alt+Comma",
            ),
            (PAD, "shift+control+alt+F9", ""),
            // Shift turns the numbers and the point into other keys, but not + and the like.
            (PAD, "Numpad1", "control+Numpad1"),
            (PAD, "NumpadDecimal", "control+NumpadDecimal"),
            (
                PAD,
                "NumpadAdd",
                "shift+NumpadAdd control+NumpadAdd shift+control+NumpadAdd",
            ),
            // These two matter most, so they work with Alt too. Alt+F4 closes programs.
            (
                mute,
                "F7",
                "shift+F7 control+F7 shift+control+F7 \
                 alt+F7 shift+alt+F7 control+alt+F7 shift+control+alt+F7",
            ),
            (
                stop,
                "F4",
                "shift+F4 control+F4 shift+control+F4 \
                 shift+alt+F4 control+alt+F4 shift+control+alt+F4",
            ),
            (
                stop,
                "Numpad0",
                "control+Numpad0 alt+Numpad0 control+alt+Numpad0",
            ),
        ] {
            let all = all_of(&[(action, hotkey)]);
            let found: HashSet<_> = all.keys().map(String::as_str).collect();
            let own = std::iter::once(hotkey);
            let expected: HashSet<_> = own.chain(extras.split_whitespace()).collect();
            assert_eq!(found, expected, "{hotkey}");
            assert!(all.values().all(|other| *other == action), "{hotkey}");
        }
        assert!(all_of(&[(mute, "F12")]).is_empty());
    }

    #[test]
    fn what_was_asked_for_beats_what_only_comes_along() {
        let pads = [(PAD, "F10"), (OTHER_PAD, "shift+F10")];
        let turned = [pads[1], pads[0]];
        for asked in [pads, turned] {
            let all = all_of(&asked);
            assert_eq!(all["F10"], PAD);
            assert_eq!(all["shift+F10"], OTHER_PAD);
            assert_eq!(all["control+F10"], PAD);
            // Of two that could come along, the one that is nearer.
            assert_eq!(all["shift+control+F10"], OTHER_PAD);
        }
        let mute = HotkeyAction::MuteMic;
        let all = all_of(&[(mute, "F9"), (PAD, "alt+F9"), (OTHER_PAD, "control+F9")]);
        assert_eq!((all["alt+F9"], all["control+F9"]), (PAD, OTHER_PAD));
        assert_eq!((all["F9"], all["shift+F9"]), (mute, mute));
        // Of two that are as near, the one that was asked for first, whichever modifier it has.
        for (first, second) in [("shift+F9", "control+F9"), ("control+F9", "shift+F9")] {
            let all = all_of(&[(mute, first), (PAD, second)]);
            assert_eq!(all["shift+control+F9"], mute, "{first}");
        }
    }

    #[test]
    fn the_same_key_is_taken_with_shift_and_ctrl_too() {
        let keyboard = Keyboard::default();
        let keys = hotkeys(&keyboard);
        let with_others = ["F20", "shift+F20", "control+F20", "shift+control+F20"];
        assert!(keys.set(vec![(PAD, "F20".into())]).is_empty());
        assert!(!with_others.into_iter().any(free));
        assert!(free("alt+F20"));
        // They pause for a capture like the hotkey itself, and are back before its answer.
        let answer = keys.capture();
        assert!(with_others.into_iter().all(free));
        keyboard.tap(VK_F9);
        assert!(answer.recv_timeout(SOON).is_ok());
        assert!(!with_others.into_iter().any(free));

        assert!(
            keys.set(vec![(HotkeyAction::MuteMic, "F20".into())])
                .is_empty()
        );
        assert!(!free("shift+F20") && !free("alt+F20"));
        assert!(keys.set(vec![]).is_empty());
        assert!(with_others.into_iter().all(free) && free("alt+F20"));
    }

    #[test]
    fn a_combination_that_another_program_has_is_no_problem() {
        let other = GlobalHotKeyManager::new().unwrap();
        let taken: HotKey = "shift+F21".parse().unwrap();
        other.register(taken).unwrap();
        let keys = hotkeys(&Keyboard::default());
        assert!(keys.set(vec![(PAD, "F21".into())]).is_empty());
        assert!(!free("F21") && !free("control+F21"));
        // Asked for by itself it is one.
        assert_eq!(
            keys.set(vec![(PAD, "F21".into()), (OTHER_PAD, "shift+F21".into())]),
            [(OTHER_PAD, HotkeyProblem::TakenByAnotherProgram)]
        );
    }

    /// Tells the worker of this thread what Windows would, and returns what that sets off.
    fn after(
        worker: &mut Worker<impl Fn(HotkeyAction), impl Fn(u16) -> bool>,
        pressed: &RefCell<Vec<HotkeyAction>>,
        events: &[(&str, HotKeyState)],
    ) -> Vec<HotkeyAction> {
        for &(hotkey, state) in events {
            let id = hotkey.parse::<HotKey>().unwrap().id();
            EVENTS.with_borrow_mut(|all| all.push(GlobalHotKeyEvent { id, state }));
        }
        worker.report_presses();
        pressed.take()
    }

    #[test]
    fn a_press_counts_once_even_if_shift_comes_or_goes_meanwhile() {
        use HotKeyState::{Pressed, Released};
        let pressed = RefCell::new(Vec::new());
        let on_press = |action| pressed.borrow_mut().push(action);
        let mut worker = Worker::new(on_press, |_| false);
        let asked = [(PAD, "F22"), (HotkeyAction::MuteMic, "control+F22")];
        let asked = asked.map(|(action, key)| (action, key.to_string()));
        assert!(worker.set(asked.to_vec()).is_empty());
        let (with, without) = ("shift+F22", "F22");

        // The key goes on after Shift is let go, and Windows sends that as another combination.
        let events = [
            (with, Pressed),
            (without, Pressed),
            (with, Released),
            (without, Released),
        ];
        assert_eq!(after(&mut worker, &pressed, &events), [PAD]);
        // Shift is pressed while the key is down, and let go again.
        let events = [
            (without, Pressed),
            (with, Pressed),
            (without, Pressed),
            (with, Released),
            (without, Released),
        ];
        assert_eq!(after(&mut worker, &pressed, &events), [PAD]);
        // It's the same press for what another action has asked for.
        let events = [
            ("control+F22", Pressed),
            (without, Pressed),
            ("control+F22", Released),
            (without, Released),
        ];
        assert_eq!(
            after(&mut worker, &pressed, &events),
            [HotkeyAction::MuteMic]
        );
        // Every press after the key has been up is one more, and so is a very fast second tap.
        let events = [
            (with, Pressed),
            (with, Released),
            (without, Pressed),
            (without, Released),
            (without, Pressed),
            (without, Pressed),
        ];
        assert_eq!(after(&mut worker, &pressed, &events), [PAD; 4]);
        // Nobody says when a key goes up that was given back while it was down.
        worker.unregister_all();
        worker.register_wanted();
        assert_eq!(after(&mut worker, &pressed, &[(with, Pressed)]), [PAD]);
        worker.quit();
    }

    #[test]
    fn a_numpad_key_whose_up_shift_hides_is_not_held_for_ever() {
        use HotKeyState::Pressed;
        let pressed = RefCell::new(Vec::new());
        let on_press = |action| pressed.borrow_mut().push(action);
        let keyboard = Keyboard::default();
        let mut worker = Worker::new(on_press, keyboard.state());
        let mute = HotkeyAction::MuteMic;
        let asked = [(mute, "alt+Numpad9"), (PAD, "F18")];
        let asked = asked.map(|(action, key)| (action, key.to_string()));
        assert!(worker.set(asked.to_vec()).is_empty());

        // Shift comes while the key is down, and from then on Windows says nothing about its up.
        let events = [("alt+Numpad9", Pressed), ("F18", Pressed)];
        keyboard.press(VK_SHIFT);
        assert_eq!(after(&mut worker, &pressed, &events), [mute, PAD]);
        assert_eq!(after(&mut worker, &pressed, &[]), []);
        keyboard.release(VK_SHIFT);
        // Any other key goes on being held under Shift, so this is still the same press.
        assert_eq!(after(&mut worker, &pressed, &[("shift+F18", Pressed)]), []);
        let events = [("control+alt+Numpad9", Pressed)];
        assert_eq!(after(&mut worker, &pressed, &events), [mute]);
        worker.quit();
    }

    #[test]
    fn a_key_that_changes_hands_sets_off_what_asked_for_it() {
        let pressed = RefCell::new(Vec::new());
        let on_press = |action| pressed.borrow_mut().push(action);
        let mut worker = Worker::new(on_press, |_| false);
        let press_and_let_go = [
            ("shift+F19", HotKeyState::Pressed),
            ("shift+F19", HotKeyState::Released),
        ];
        let (first, second) = ((PAD, "F19"), (OTHER_PAD, "shift+F19"));
        for (asked, sets_off) in [
            (vec![first], PAD),
            (vec![first, second], OTHER_PAD),
            (vec![first], PAD),
            (vec![second, first], OTHER_PAD),
        ] {
            let asked = asked.into_iter().map(|(action, key)| (action, key.into()));
            assert!(worker.set(asked.collect()).is_empty());
            let set_off = after(&mut worker, &pressed, &press_and_let_go);
            assert_eq!(set_off, [sets_off]);
        }
        worker.quit();
    }

    #[test]
    fn set_replaces_the_whole_set() {
        let keys = hotkeys(&Keyboard::default());
        let stop = |key: &str| (HotkeyAction::StopAll, key.to_string());
        let mute = |key: &str| (HotkeyAction::MuteMic, key.to_string());
        let (kept, dropped, added) = (
            "shift+control+alt+F14",
            "shift+control+alt+F15",
            "shift+control+alt+F16",
        );
        assert!(keys.set(vec![stop(kept), mute(dropped)]).is_empty());
        assert!(keys.set(vec![mute(kept), stop(added)]).is_empty());
        assert!(!free(kept));
        assert!(free(dropped));
        assert!(!free(added));
    }

    #[test]
    fn dropping_gives_the_keys_back() {
        let keys = hotkeys(&Keyboard::default());
        let key = "shift+control+alt+F17";
        assert!(
            keys.set(vec![(HotkeyAction::StopAll, key.into())])
                .is_empty()
        );
        assert!(!free(key));
        drop(keys);
        assert!(free(key));
    }

    #[test]
    fn hotkeys_pause_for_a_capture_and_are_back_before_the_answer() {
        let keyboard = Keyboard::default();
        let keys = hotkeys(&keyboard);
        let key = "shift+control+alt+F18";
        keys.set(vec![(HotkeyAction::StopAll, key.into())]);
        let answer = keys.capture();
        assert!(free(key));
        assert!(answer.try_recv().is_err());
        keyboard.tap(VK_F9);
        assert_eq!(answer.recv_timeout(SOON), Ok(Captured::Key("F9".into())));
        assert!(!free(key));
    }

    #[test]
    fn set_ends_a_capture() {
        let keys = hotkeys(&Keyboard::default());
        let key = "shift+control+alt+F19";
        let answer = keys.capture();
        assert!(
            keys.set(vec![(HotkeyAction::StopAll, key.into())])
                .is_empty()
        );
        assert_eq!(answer.recv_timeout(SOON), Ok(Captured::Cancelled));
        assert!(!free(key));
    }

    #[test]
    fn a_second_capture_ends_the_first() {
        let keyboard = Keyboard::default();
        let keys = hotkeys(&keyboard);
        let first = keys.capture();
        let second = keys.capture();
        assert_eq!(first.recv_timeout(SOON), Ok(Captured::Cancelled));
        keyboard.tap(VK_F9);
        assert_eq!(second.recv_timeout(SOON), Ok(Captured::Key("F9".into())));
    }

    #[test]
    fn dropping_ends_a_capture() {
        let keys = hotkeys(&Keyboard::default());
        let answer = keys.capture();
        drop(keys);
        assert_eq!(answer.try_recv(), Ok(Captured::Cancelled));
    }

    fn listen(keyboard: &Keyboard) -> (Listening, Instant) {
        let now = Instant::now();
        (Listening::new(keyboard.state(), now), now)
    }

    /// Looks while the keys are down, which is too early for an answer, and again once they
    /// are up.
    fn let_go(listening: &mut Listening, keyboard: &Keyboard, now: Instant) -> Option<Captured> {
        assert_eq!(listening.poll(keyboard.state(), now), None);
        keyboard.0.lock().unwrap().clear();
        listening.poll(keyboard.state(), now)
    }

    #[test]
    fn the_answer_waits_until_the_key_is_up_again() {
        // A key that is still held would set off its sound as soon as it is the hotkey.
        let keyboard = Keyboard::default();
        let (mut listening, start) = listen(&keyboard);
        keyboard.press(VK_CONTROL);
        keyboard.press(VK_F9);
        assert_eq!(listening.poll(keyboard.state(), start), None);
        // The modifiers that count are those from when the key went down.
        keyboard.release(VK_CONTROL);
        keyboard.press(VK_MENU);
        keyboard.press(VK_1);
        assert_eq!(listening.poll(keyboard.state(), start), None);
        keyboard.release(VK_F9);
        assert_eq!(
            listening.poll(keyboard.state(), start),
            Some(Captured::Key("control+F9".into()))
        );
    }

    #[test]
    fn a_key_that_is_still_down_after_ten_seconds_cancels() {
        for key in [VK_F9, VK_A, VK_ESCAPE] {
            let keyboard = Keyboard::default();
            let (mut listening, start) = listen(&keyboard);
            keyboard.press(key);
            let almost = start + Duration::from_millis(9_999);
            assert_eq!(listening.poll(keyboard.state(), almost), None);
            let over = start + Duration::from_secs(10);
            assert_eq!(
                listening.poll(keyboard.state(), over),
                Some(Captured::Cancelled)
            );
        }
    }

    #[test]
    fn the_first_key_down_is_captured_with_the_modifiers_held() {
        let keyboard = Keyboard::default();
        keyboard.press(VK_CONTROL); // held from the start, and still part of the answer
        let (mut listening, now) = listen(&keyboard);
        assert_eq!(listening.poll(keyboard.state(), now), None);
        keyboard.press(VK_MENU);
        assert_eq!(listening.poll(keyboard.state(), now), None);
        keyboard.press(VK_1);
        assert_eq!(
            let_go(&mut listening, &keyboard, now),
            Some(Captured::Key("control+alt+Digit1".into()))
        );
    }

    #[test]
    fn keys_held_at_the_start_count_only_after_a_release() {
        let keyboard = Keyboard::default();
        keyboard.press(VK_F9);
        let (mut listening, now) = listen(&keyboard);
        assert_eq!(listening.poll(keyboard.state(), now), None);
        keyboard.release(VK_F9);
        assert_eq!(listening.poll(keyboard.state(), now), None);
        keyboard.press(VK_F9);
        assert_eq!(
            let_go(&mut listening, &keyboard, now),
            Some(Captured::Key("F9".into()))
        );
    }

    #[test]
    fn mouse_buttons_and_modifiers_alone_do_not_count() {
        let keyboard = Keyboard::default();
        let (mut listening, now) = listen(&keyboard);
        for key in [
            VK_LBUTTON,
            VK_RBUTTON,
            VK_MBUTTON,
            VK_XBUTTON1,
            VK_XBUTTON2,
            VK_SHIFT,
            VK_CONTROL,
            VK_MENU,
            VK_LSHIFT,
            VK_RSHIFT,
            VK_LCONTROL,
            VK_RCONTROL,
            VK_LMENU,
            VK_RMENU,
            VK_LWIN,
            VK_RWIN,
        ] {
            keyboard.press(key);
        }
        assert_eq!(listening.poll(keyboard.state(), now), None);
    }

    #[test]
    fn a_key_that_is_not_allowed_ends_the_capture() {
        for held in [
            vec![VK_A],
            vec![VK_SPACE],
            vec![VK_SHIFT, VK_NUMPAD1],
            vec![VK_LWIN, VK_F9],
            vec![VK_VOLUME_UP],
        ] {
            let keyboard = Keyboard::default();
            let (mut listening, now) = listen(&keyboard);
            for &key in &held {
                keyboard.press(key);
            }
            assert_eq!(
                let_go(&mut listening, &keyboard, now),
                Some(Captured::NotAllowed),
                "{held:?}"
            );
        }
    }

    #[test]
    fn escape_or_ten_seconds_cancels() {
        let keyboard = Keyboard::default();
        let (mut listening, start) = listen(&keyboard);
        let almost = start + Duration::from_millis(9_999);
        assert_eq!(listening.poll(keyboard.state(), almost), None);
        let over = start + Duration::from_secs(10);
        assert_eq!(
            listening.poll(keyboard.state(), over),
            Some(Captured::Cancelled)
        );
        let (mut listening, now) = listen(&keyboard);
        keyboard.press(VK_ESCAPE);
        assert_eq!(
            let_go(&mut listening, &keyboard, now),
            Some(Captured::Cancelled)
        );
    }

    #[test]
    fn every_key_that_can_be_captured_reads_back() {
        let mut answers = 0;
        for key in 0..=255 {
            let keyboard = Keyboard::default();
            let (mut listening, now) = listen(&keyboard);
            keyboard.press(VK_CONTROL);
            keyboard.press(VK_MENU);
            keyboard.press(VIRTUAL_KEY(key));
            listening.poll(keyboard.state(), now);
            keyboard.release(VIRTUAL_KEY(key));
            if let Some(Captured::Key(text)) = listening.poll(keyboard.state(), now) {
                assert!(is_allowed(&text), "{text}");
                answers += 1;
            }
        }
        // 23 function keys, 15 on the numpad, 26 letters, 10 digits, 12 punctuation marks.
        assert_eq!(answers, 86);
    }
}

//! Real windows that come and go, one after the other, while the app goes on. winit wants the main
//! thread for them, as in the app itself, so this has a `main` of its own. They are far outside of
//! the screen, are never activated and have no button in the taskbar: nobody notices them.

mod support;

use eframe::egui::ViewportBuilder;
use soundboard::app::STILL_RUNNING;
use soundboard::app::{Wish, Wishes};
use soundboard::library::{LoadNote, OnClose};
use soundboard::running::run;
use soundboard::status::Listening;
use std::cell::{Cell, RefCell};
use std::fmt::{self, Display};
use std::time::{Duration, Instant};
use std::{env, iter, panic, process, thread};
use support::*;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources, GetProcessHandleCount,
};
use windows::Win32::UI::Input::{GetRegisteredRawInputDevices, RAWINPUTDEVICE};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    WM_CLOSE,
};
use windows::core::w;

const ROUNDS: usize = 10;

fn look() -> ViewportBuilder {
    ViewportBuilder::default()
        .with_title("Soundboard background test")
        .with_inner_size([960.0, 560.0])
        .with_min_inner_size([720.0, 420.0])
        .with_position([-4_000.0, -4_000.0])
        .with_active(false)
        .with_taskbar(false)
}

fn main() {
    // This program gets the same arguments as the other tests.
    let wants_others = |argument: String| match argument.strip_prefix("--") {
        Some(option) => ["list", "ignored"].contains(&option),
        None => !"background".contains(&argument),
    };
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--test-threads" {
            arguments.next(); // its number, which is nobody's name
        } else if wants_others(argument) {
            println!("background: nothing to run for these arguments");
            return;
        }
    }
    // On whatever thread something is wrong, the others would wait for ever.
    let tell = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        tell(info);
        process::exit(101);
    }));

    // Nobody listens, so "Turn off" has nothing to ask.
    let backend = FakeBackend::new();
    backend.record().facts.listening = Listening::Nobody;
    let mut chosen = two_boards();
    chosen.settings.on_close = Some(OnClose::KeepRunning);
    let mut app = app(chosen, LoadNote::Fine, backend.clone());
    let notes = RefCell::new(Vec::new());
    let say = |text: &str| notes.borrow_mut().push(text.to_string());
    let mut use_it = |hidden, user: fn(&Wishes, &FakeBackend)| {
        let (wishes, backend) = (app.wishes(), backend.clone());
        let user = thread::spawn(move || user(&wishes, &backend));
        let ended = Cell::new(0);
        run(&mut app, hidden, look, say, || ended.set(ended.get() + 1)).unwrap();
        user.join().unwrap();
        assert_eq!(ended.get(), 1, "once, when it's turned off");
        assert!(windows().is_empty(), "the window is still there");
    };

    // It's turned off before the first window is there, and it still has to go.
    use_it(false, |wishes, _| wishes.send(Wish::TurnOff));
    use_it(false, |wishes, backend| {
        window_opens(backend);
        wishes.send(Wish::TurnOff);
    });
    use_it(true, |wishes, backend| {
        goes_on_without_a_window(backend);
        wishes.send(Wish::TurnOff);
    });
    let mut after = Vec::new();
    for round in 1..=ROUNDS {
        let (start, before) = (Instant::now(), backend.record().shows.len());
        let given_back = backend.record().memory_given_back;
        use_it(true, open_and_close);
        let took = start.elapsed();
        // The devices are only open for a window that is there.
        let heard = backend.record().shows[before..].to_vec();
        assert_eq!(heard, [true, false, true, false], "in round {round}");
        // Once for the window that was closed, not for the one that went with "Turn off".
        let given_back = backend.record().memory_given_back - given_back;
        assert_eq!(given_back, 1, "in round {round}");
        after.push(Usage::now());
        if [1, ROUNDS].contains(&round) {
            println!(
                "after round {round:2}, which took {took:.0?}: {}",
                after[round - 1]
            );
        }
    }

    for (what, count, allowed) in Usage::ALL {
        let counts: Vec<usize> = after.iter().map(count).collect();
        let rounds = counts.windows(2);
        // Now and then Windows or the graphics driver takes something for a while, so it has to
        // be most of them.
        let growing = rounds.filter(|pair| pair[1] > pair[0] + allowed).count();
        assert!(growing <= ROUNDS / 2, "ever more {what}: {counts:?}");
    }
    assert_eq!(*notes.borrow(), [STILL_RUNNING], "only the first time");
    println!("{ROUNDS} rounds, all well");
    the_first_closing_asks();
}

/// With nothing chosen the first X brings the question, and the window stays. The second one
/// closes it, and the app goes on.
fn the_first_closing_asks() {
    let backend = FakeBackend::new();
    backend.record().facts.listening = Listening::Nobody;
    let mut app = app(two_boards(), LoadNote::Fine, backend.clone());
    let wishes = app.wishes();
    let user = thread::spawn(move || {
        let window = window_opens(&backend);
        let x = || unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) }.unwrap();
        x();
        let (_, frames) = so_far(&backend);
        wait_for("frames after the X", || so_far(&backend).1 > frames + 10);
        assert_eq!(windows(), [window], "it closed without asking");
        assert_ne!(
            window,
            unsafe { GetForegroundWindow() },
            "it took the focus"
        );
        x();
        wait_for("end of the window", || windows().is_empty());
        goes_on_without_a_window(&backend);
        wishes.send(Wish::TurnOff);
    });
    let (ended, notes) = (Cell::new(0), RefCell::new(Vec::new()));
    let say = |text: &str| notes.borrow_mut().push(text.to_string());
    run(&mut app, false, look, say, || ended.set(ended.get() + 1)).unwrap();
    user.join().unwrap();
    assert_eq!(ended.get(), 1);
    assert_eq!(*notes.borrow(), [STILL_RUNNING]);
    assert_eq!(app.library.settings.on_close, None, "nothing is remembered");
    println!("asked at the first closing, all well");
}

/// The app starts hidden, and its window opens, closes, opens again and is there when the app is
/// turned off.
fn open_and_close(wishes: &Wishes, backend: &FakeBackend) {
    goes_on_without_a_window(backend);
    wishes.send(Wish::Open);
    let window = window_opens(backend);
    // As the X does.
    unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) }.unwrap();
    wait_for("end of the window", || windows().is_empty());
    goes_on_without_a_window(backend);
    wishes.send(Wish::Open);
    window_opens(backend);
    wishes.send(Wish::TurnOff);
}

/// The app takes in news. Nothing else happens then.
fn goes_on_without_a_window(backend: &FakeBackend) {
    let (ticks, frames) = so_far(backend);
    backend.tell_news();
    wait_for("tick without a window", || so_far(backend).0 > ticks);
    thread::sleep(Duration::from_millis(100));
    assert!(windows().is_empty());
    assert_eq!(so_far(backend).1, frames, "nothing is drawn");
    assert_ne!(backend.record().shows.last(), Some(&true));
    // Or everything that the mouse does would pile up at a window of winit's that stays.
    let (mut count, size) = (0, size_of::<RAWINPUTDEVICE>() as u32);
    unsafe { GetRegisteredRawInputDevices(None, &mut count, size) };
    assert_eq!(count, 0, "the mouse and the keyboard are still watched");
}

/// There is one window now, and the app draws it.
fn window_opens(backend: &FakeBackend) -> HWND {
    let is_seen = |window: &HWND| unsafe { IsWindowVisible(*window) }.as_bool();
    wait_for("window", || windows().iter().any(is_seen));
    let (_, frames) = so_far(backend);
    wait_for("frames", || so_far(backend).1 > frames + 3);
    assert_eq!(backend.record().shows.last(), Some(&true));
    let windows = windows();
    assert_eq!(windows.len(), 1);
    assert_ne!(
        windows[0],
        unsafe { GetForegroundWindow() },
        "it took the focus"
    );
    windows[0]
}

/// How often the app has ticked, and how often it has drawn the levels.
fn so_far(backend: &FakeBackend) -> (usize, usize) {
    let record = backend.record();
    (record.device_calls, record.level_calls)
}

/// The app's own windows, without the ones that are only there for winit and for Windows.
fn windows() -> Vec<HWND> {
    let next = |last: &HWND| {
        let title = w!("Soundboard background test");
        unsafe { FindWindowExW(None, Some(*last), None, title) }.ok()
    };
    let is_ours = |window: &HWND| {
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(*window, Some(&mut process)) };
        process == process::id()
    };
    let all = iter::successors(next(&HWND::default()), next);
    all.filter(is_ours).collect()
}

/// What this process holds.
struct Usage {
    memory: usize,
    handles: u32,
    threads: usize,
    windows: u32,
    pictures: u32,
}

type Count = fn(&Usage) -> usize;

/// AMD's graphics driver keeps a handle and something that counts as a window for every window
/// that has shown a picture, in any program. There are two windows in a round.
const OF_THE_DRIVER: usize = 2;

impl Usage {
    /// What is counted, and by how much each may grow in a round.
    const ALL: [(&str, Count, usize); 5] = [
        // It goes up and down by a few MB all the time.
        ("memory", |usage| usage.memory, 2_000_000),
        ("handles", |usage| usage.handles as usize, OF_THE_DRIVER),
        ("threads", |usage| usage.threads, 0),
        ("windows", |usage| usage.windows as usize, OF_THE_DRIVER),
        ("pictures", |usage| usage.pictures as usize, 0),
    ];

    fn now() -> Usage {
        let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
        let counters = (&raw mut memory).cast::<PROCESS_MEMORY_COUNTERS>();
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let mut handles = 0;
        unsafe {
            GetProcessMemoryInfo(GetCurrentProcess(), counters, size).unwrap();
            GetProcessHandleCount(GetCurrentProcess(), &mut handles).unwrap();
        }
        Usage {
            memory: memory.PrivateUsage,
            handles,
            threads: threads(),
            windows: unsafe { GetGuiResources(GetCurrentProcess(), GR_USEROBJECTS) },
            pictures: unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) },
        }
    }
}

impl Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{:.1} MB of private memory, {} handles, {} threads, {} windows and icons, {} pictures",
            self.memory as f64 / 1e6,
            self.handles,
            self.threads,
            self.windows,
            self.pictures
        )
    }
}

fn threads() -> usize {
    let list = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }.unwrap();
    let mut thread = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut count = 0;
    let mut found = unsafe { Thread32First(list, &mut thread) };
    while found.is_ok() {
        count += usize::from(thread.th32OwnerProcessID == process::id());
        found = unsafe { Thread32Next(list, &mut thread) };
    }
    unsafe { CloseHandle(list) }.unwrap();
    count
}

//! Only one soundboard runs at a time. Two would fight for the mic, the hotkeys and the settings.
//! Another copy asks the first one to open its window, and ends.

use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, RegisterWindowMessageW,
    SMTO_ABORTIFHUNG, SendMessageTimeoutW,
};
use windows::core::HSTRING;

/// The first one can be just starting or ending, and both take a while.
const PATIENCE: Duration = Duration::from_secs(10);
const BETWEEN_TRIES: Duration = Duration::from_millis(50);
/// Far more than it takes to answer.
const ANSWERS_WITHIN: Duration = Duration::from_secs(1);

const NO_ANSWER: &str = "The soundboard is already open, but it doesn't answer. End it in Task \
     Manager, then open it again.";

/// What the first one says when it's asked for its window. Any other window would say 0.
pub(super) const ANSWER: isize = 0x50BD;

/// What the copies know each other by.
#[derive(Clone)]
pub(super) struct Names {
    /// Of the mutex that only one can have.
    place: HSTRING,
    /// The class of the window that belongs to the icon beside the clock.
    pub(super) class: HSTRING,
    /// Of the message that asks for the app's window.
    open: HSTRING,
}

impl Names {
    pub(super) fn of_the_app() -> Names {
        // Other programs are called Soundboard as well, so this one has a number.
        let own = "Soundboard 01f39810";
        Names {
            // Everybody who is signed in to this PC can have one.
            place: format!("Local\\{own}").into(),
            class: own.into(),
            open: format!("{own} open").into(),
        }
    }

    /// Others each time, so that a test never meets the user's soundboard or another test.
    #[cfg(test)]
    pub(super) fn of_a_test() -> Names {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let own = format!("Soundboard test {} {count}", std::process::id());
        Names {
            place: format!("Local\\{own}").into(),
            class: own.into(),
            // Windows keeps these until the user signs out, so there are only a few. They are
            // only ever sent to a window of the class above.
            open: format!("Soundboard test {count}").into(),
        }
    }

    /// The number that Windows has for the message. It's the same in every program.
    pub(super) fn message(&self) -> u32 {
        unsafe { RegisterWindowMessageW(&self.open) }
    }
}

/// The one soundboard of this Windows session. When it's dropped, another one can start.
pub struct TheOne {
    /// The mutex, which belongs to the thread that has taken it. That's also why this can't go to
    /// another one.
    place: HANDLE,
}

impl Drop for TheOne {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.place);
            let _ = CloseHandle(self.place);
        }
    }
}

/// `None` if there's one already. That one has been asked to open its window then, unless
/// `hidden`. An error is what to tell the user.
pub fn claim(hidden: bool) -> Result<Option<TheOne>, String> {
    claim_as(&Names::of_the_app(), hidden, PATIENCE)
}

fn claim_as(names: &Names, hidden: bool, patience: Duration) -> Result<Option<TheOne>, String> {
    let start = Instant::now();
    loop {
        if let Some(one) = take(&names.place) {
            return Ok(Some(one));
        }
        // Without its window the first one is just starting or ending. In the end it either has
        // one or leaves its place.
        if let Ok(window) = unsafe { FindWindowW(&names.class, None) }
            && (hidden || opens(window, names.message()))
        {
            return Ok(None);
        }
        if start.elapsed() >= patience {
            return Err(NO_ANSWER.into());
        }
        thread::sleep(BETWEEN_TRIES);
    }
}

/// `None` if somebody has it.
fn take(place: &HSTRING) -> Option<TheOne> {
    // Refused if the first one runs as administrator and this one doesn't. It is there then.
    let mutex = unsafe { CreateMutexW(None, false, place) }.ok()?;
    match unsafe { WaitForSingleObject(mutex, 0) } {
        // Abandoned means that the last one has crashed.
        WAIT_OBJECT_0 | WAIT_ABANDONED => Some(TheOne { place: mutex }),
        _ => {
            let _ = unsafe { CloseHandle(mutex) };
            None
        }
    }
}

/// Asks the first one for its window. `false` if it doesn't answer.
fn opens(window: HWND, message: u32) -> bool {
    let mut answer = 0;
    unsafe {
        // The user has just started this copy, so it may be in front. It hands that on.
        let mut process = 0;
        GetWindowThreadProcessId(window, Some(&mut process));
        let _ = AllowSetForegroundWindow(process);
        SendMessageTimeoutW(
            window,
            message,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            ANSWERS_WITHIN.as_millis() as u32,
            Some(&mut answer),
        );
    }
    answer == ANSWER as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::tray::{Pick, Tray};
    use std::sync::mpsc;
    use std::sync::mpsc::TryRecvError;
    use windows::Win32::Security::{
        ACL, ACL_REVISION, InitializeAcl, InitializeSecurityDescriptor, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl,
    };

    const LONG: Duration = Duration::from_secs(10);
    const SHORT: Duration = Duration::from_millis(300);

    /// What another copy finds. The place belongs to the thread that takes it, so that is one of
    /// its own, as in another process. If it gets the place, it gives it back.
    fn another(names: &Names, hidden: bool, patience: Duration) -> Result<bool, String> {
        let names = names.clone();
        let copy = move || claim_as(&names, hidden, patience).map(|one| one.is_some());
        thread::spawn(copy).join().unwrap()
    }

    /// What the first copy has as long as it runs, without an icon, and what it was asked for.
    fn running(names: &Names) -> (Tray, mpsc::Receiver<Pick>) {
        let (pick, picks) = mpsc::channel();
        let on_pick = move |picked| pick.send(picked).unwrap();
        let tip = || String::new();
        let tray = Tray::start_as(names.clone(), false, tip, || false, on_pick);
        (tray, picks)
    }

    #[test]
    fn the_second_one_asks_the_first_to_open() {
        let names = Names::of_a_test();
        let first = claim_as(&names, false, SHORT).unwrap().unwrap();
        let (icon, picks) = running(&names);
        assert_eq!(another(&names, false, LONG), Ok(false));
        assert_eq!(picks.try_recv(), Ok(Pick::Open));
        assert_eq!(picks.try_recv(), Err(TryRecvError::Empty), "once is enough");

        // Its icon goes a while before the place is free, because the devices take time to close.
        drop(icon);
        let waiting = {
            let names = names.clone();
            thread::spawn(move || another(&names, false, LONG))
        };
        thread::sleep(SHORT);
        assert!(!waiting.is_finished());
        drop(first);
        assert_eq!(waiting.join().unwrap(), Ok(true));
    }

    #[test]
    fn it_waits_for_a_first_one_that_is_just_starting() {
        let names = Names::of_a_test();
        let _first = claim_as(&names, false, SHORT).unwrap().unwrap();
        let waiting = {
            let names = names.clone();
            thread::spawn(move || another(&names, false, LONG))
        };
        thread::sleep(SHORT);
        assert!(!waiting.is_finished());
        let (_icon, picks) = running(&names);
        assert_eq!(waiting.join().unwrap(), Ok(false));
        assert_eq!(picks.try_recv(), Ok(Pick::Open));
    }

    #[test]
    fn one_that_starts_hidden_asks_for_nothing() {
        let names = Names::of_a_test();
        let _first = claim_as(&names, true, SHORT).unwrap().unwrap();
        let (_icon, picks) = running(&names);
        assert_eq!(another(&names, true, LONG), Ok(false));
        assert_eq!(picks.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn the_place_is_free_after_a_crash() {
        let names = Names::of_a_test();
        let crashing = names.clone();
        // Its thread ends without giving the place back.
        thread::spawn(move || std::mem::forget(claim_as(&crashing, false, SHORT).unwrap()))
            .join()
            .unwrap();
        assert!(claim_as(&names, false, SHORT).unwrap().is_some());
        // And after an ordinary end.
        assert_eq!(another(&names, false, SHORT), Ok(true));
        assert_eq!(another(&names, false, SHORT), Ok(true));
    }

    #[test]
    fn one_that_doesnt_answer_is_told_about() {
        let names = Names::of_a_test();
        let _first = claim_as(&names, false, SHORT).unwrap().unwrap();
        let start = Instant::now();
        let text = "The soundboard is already open, but it doesn't answer. End it in Task Manager, \
                    then open it again.";
        assert_eq!(another(&names, false, SHORT), Err(text.into()));
        assert!(start.elapsed() >= SHORT);
        // A window that is somebody else's doesn't know what to answer.
        let others = Names {
            open: Names::of_a_test().open,
            ..names.clone()
        };
        let (_icon, picks) = running(&others);
        assert_eq!(another(&names, false, SHORT), Err(text.into()));
        assert_eq!(picks.try_recv(), Err(TryRecvError::Empty));
    }

    /// As when the first one runs as administrator: the second one may not even look at the
    /// mutex.
    #[test]
    fn a_place_that_nobody_may_touch_is_taken() {
        let names = Names::of_a_test();
        let mut nobody = ACL::default();
        let mut description = SECURITY_DESCRIPTOR::default();
        let pointer = PSECURITY_DESCRIPTOR((&raw mut description).cast());
        unsafe {
            InitializeAcl(&mut nobody, size_of::<ACL>() as u32, ACL_REVISION).unwrap();
            InitializeSecurityDescriptor(pointer, 1).unwrap();
            SetSecurityDescriptorDacl(pointer, true, Some(&nobody), false).unwrap();
        }
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: pointer.0,
            bInheritHandle: false.into(),
        };
        let mutex = unsafe { CreateMutexW(Some(&security), true, &names.place) }.unwrap();
        let (icon, picks) = running(&names);
        assert_eq!(another(&names, false, LONG), Ok(false));
        assert_eq!(picks.try_recv(), Ok(Pick::Open));

        // It has ended.
        drop(icon);
        unsafe { CloseHandle(mutex) }.unwrap();
        assert_eq!(another(&names, false, LONG), Ok(true));
    }
}

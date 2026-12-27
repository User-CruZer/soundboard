//! Windows shutting down, restarting or signing the user out, or an installer that needs a file
//! which this process has open. Programs are told, and get a few seconds for what can't wait.

use super::hidden_window;
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PostMessageW,
    PostQuitMessage, SendMessageW, WM_APP, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION,
};
use windows::core::{PCWSTR, w};

const CLASS: PCWSTR = w!("Soundboard session end");
/// Closes the window. Only `drop` sends it.
const ENOUGH: u32 = WM_APP;

thread_local! {
    /// What the window's thread has to run, until it has done so.
    static RUN: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

/// Listens for the end of the session as long as it exists.
pub struct SessionEnd {
    /// An `HWND`, which can't go from one thread to another by itself.
    window: usize,
    thread: Option<JoinHandle<()>>,
}

/// Runs this once when Windows ends the session, on a thread of its own. Windows waits for it,
/// but only for about five seconds.
pub fn on_session_end(run: impl FnMut() + Send + 'static) -> SessionEnd {
    let (ready, made) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("session end".into())
        .spawn(move || {
            RUN.set(Some(Box::new(run)));
            let window = hidden_window(CLASS, Some(on_message));
            let _ = ready.send(window.0 as usize);
            let mut message = MSG::default();
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                unsafe { DispatchMessageW(&message) };
            }
        })
        .expect("can't start the thread for the session's end");
    SessionEnd {
        window: made.recv().expect("the session end's thread is gone"),
        thread: Some(thread),
    }
}

impl SessionEnd {
    /// For tests: sends what Windows sends when it shuts down, only to this window, and returns
    /// when both messages are dealt with.
    #[doc(hidden)]
    pub fn pretend_windows_is_closing(&self) {
        self.send(WM_QUERYENDSESSION, 0);
        self.send(WM_ENDSESSION, 1);
    }

    fn send(&self, message: u32, wparam: usize) -> isize {
        unsafe { SendMessageW(self.hwnd(), message, Some(WPARAM(wparam)), None) }.0
    }

    fn hwnd(&self) -> HWND {
        HWND(self.window as *mut c_void)
    }
}

impl Drop for SessionEnd {
    fn drop(&mut self) {
        let sent = unsafe { PostMessageW(Some(self.hwnd()), ENOUGH, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take()
            && sent.is_ok()
        {
            let _ = thread.join();
        }
    }
}

extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // The soundboard is never in the way of a shutdown. Whether it really comes is said next.
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            // Otherwise another program has stopped it.
            let is_real = wparam.0 != 0;
            if is_real && let Some(mut run) = RUN.take() {
                run();
            }
            LRESULT(0)
        }
        // Anybody can send this one, and then nobody would listen any more.
        WM_CLOSE => LRESULT(0),
        ENOUGH => {
            let _ = unsafe { DestroyWindow(window) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_PARENT, GetAncestor, GetDesktopWindow, IsWindow, IsWindowVisible,
    };

    fn counting() -> (SessionEnd, Arc<AtomicUsize>) {
        let count = Arc::<AtomicUsize>::default();
        let end = on_session_end({
            let count = count.clone();
            move || {
                count.fetch_add(1, Ordering::SeqCst);
            }
        });
        (end, count)
    }

    #[test]
    fn it_runs_once_and_only_when_the_session_really_ends() {
        let (end, count) = counting();
        assert_eq!(end.send(WM_QUERYENDSESSION, 0), 1); // nothing stands in the way
        assert_eq!(count.load(Ordering::SeqCst), 0);
        end.send(WM_ENDSESSION, 0); // another program has stopped it
        assert_eq!(count.load(Ordering::SeqCst), 0);
        end.pretend_windows_is_closing();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        end.pretend_windows_is_closing();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_window_is_an_ordinary_one_that_nobody_sees_or_closes() {
        let (end, count) = counting();
        // One that's only there for messages has another parent, and never hears of a shutdown.
        let parent = unsafe { GetAncestor(end.hwnd(), GA_PARENT) };
        assert_eq!(parent, unsafe { GetDesktopWindow() });
        assert!(!unsafe { IsWindowVisible(end.hwnd()) }.as_bool());
        end.send(WM_CLOSE, 0);
        end.pretend_windows_is_closing();
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let hwnd = end.window;
        drop(end);
        assert!(!unsafe { IsWindow(Some(HWND(hwnd as *mut c_void))) }.as_bool());
    }

    /// The app lets go of it as soon as it's through, and Windows may still be waiting.
    #[test]
    fn it_can_go_while_windows_waits_for_it() {
        let (tell, runs) = mpsc::channel();
        let (go_on, wait) = mpsc::channel::<()>();
        let end = on_session_end(move || {
            let _ = tell.send(());
            let _ = wait.recv();
        });
        let window = end.window;
        let windows = thread::spawn(move || {
            let window = HWND(window as *mut c_void);
            unsafe { SendMessageW(window, WM_ENDSESSION, Some(WPARAM(1)), None) };
        });
        runs.recv().unwrap();
        let _ = go_on.send(());
        drop(end);
        windows.join().unwrap();
    }

    #[test]
    fn two_in_one_process_dont_get_in_each_others_way() {
        let ((first, one), (second, two)) = (counting(), counting());
        first.pretend_windows_is_closing();
        assert_eq!(
            (one.load(Ordering::SeqCst), two.load(Ordering::SeqCst)),
            (1, 0)
        );
        drop(first);
        second.pretend_windows_is_closing();
        assert_eq!(
            (one.load(Ordering::SeqCst), two.load(Ordering::SeqCst)),
            (1, 1)
        );
    }
}

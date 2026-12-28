//! Starting again after a crash. The program that the user opens only runs the real one, as a
//! second process of the same exe, and waits for it. Until that is over it has no window and
//! touches no file, so there is next to nothing in it that could crash.

use super::crash;
use std::ffi::OsString;
use std::io;
use std::iter;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, GetMessageW, GetSystemMetrics, MSG, PostThreadMessageW,
    SM_SHUTTINGDOWN, WM_NULL,
};

/// This one is the soundboard itself, not what only looks after it.
pub const APP: &str = "--app";
/// It starts without its window.
pub const HIDDEN: &str = "--hidden";
/// The one before has crashed, and the user should know. A `=` and its exit code come after this.
pub const AFTER_CRASH: &str = "--after-crash";

/// The third crash within this long is the last one.
const WITHIN: Duration = Duration::from_secs(10 * 60);
const TOO_MANY: usize = 3;

/// The exit code of the one before, as it goes into the log, if that has crashed.
pub fn last_crash(arguments: &[OsString]) -> Option<&str> {
    arguments.iter().find_map(|argument| {
        let after = argument.to_str()?.strip_prefix(AFTER_CRASH)?;
        after.strip_prefix('=')
    })
}

/// What the user hears about a start after a crash.
pub fn started_again(muted: bool) -> &'static str {
    match muted {
        true => {
            "The soundboard had a problem and started again. Your mic is still muted for friends."
        }
        false => "The soundboard had a problem and started again.",
    }
}

/// Why the soundboard isn't running any more.
#[derive(Debug)]
pub enum Over {
    /// It has ended on purpose, or something else has ended it.
    Ended,
    /// The last time with this exit code.
    CrashedTooOften(u32),
    DidntStart(io::Error),
}

/// What the program that the user opens does: it runs the real one as a second process of the
/// same exe, and again when that has crashed. Comes back when the soundboard is over.
pub fn look_after(exe: &Path, arguments: &[OsString]) -> Over {
    // Only the process that the user has opened may let another one's window come to the front.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let app = iter::once(APP.into());
    let mut arguments: Vec<OsString> = app.chain(arguments.iter().cloned()).collect();
    let mut crashes = Crashes::default();
    let mut first = true;
    loop {
        let ended = Command::new(exe)
            .args(&arguments)
            .spawn()
            .and_then(|mut child| {
                if std::mem::take(&mut first) {
                    end_the_busy_cursor();
                }
                child.wait()
            });
        let code = match ended {
            // Windows always has one.
            Ok(status) => status.code().unwrap_or_default() as u32,
            Err(error) => return Over::DidntStart(error),
        };
        if !is_crash(code) || windows_is_shutting_down() {
            return Over::Ended;
        }
        if crashes.one_more(Instant::now()) {
            return Over::CrashedTooOften(code);
        }
        arguments = after_a_crash(code);
    }
}

fn after_a_crash(code: u32) -> Vec<OsString> {
    let after = format!("{AFTER_CRASH}={code:#X}");
    vec![APP.into(), HIDDEN.into(), after.into()]
}

/// After the user has opened a program, Windows shows the busy cursor until that one asks for
/// its first message, which a program without a window never does. So this asks once, for a
/// message of its own.
fn end_the_busy_cursor() {
    let mut message = MSG::default();
    unsafe {
        // Only if it's there, or this would wait for ever.
        if PostThreadMessageW(GetCurrentThreadId(), WM_NULL, WPARAM(0), LPARAM(0)).is_ok() {
            let _ = GetMessageW(&mut message, None, 0, 0);
        }
    }
}

/// A panic, or one of Windows' codes for errors. Anything else is an end on purpose, also the 1
/// of Task Manager.
fn is_crash(code: u32) -> bool {
    code == crash::EXIT_CODE || code >= 0xC000_0000
}

/// Then whatever ends now is meant to.
fn windows_is_shutting_down() -> bool {
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

/// The crashes of the last ten minutes.
#[derive(Default)]
struct Crashes(Vec<Instant>);

impl Crashes {
    /// Takes in a crash at this time. True if it was one too many.
    fn one_more(&mut self, now: Instant) -> bool {
        self.0.retain(|crash| now.duration_since(*crash) <= WITHIN);
        self.0.push(now);
        self.0.len() >= TOO_MANY
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Whether a crash at each of these minutes was one too many.
    fn too_many(minutes: &[u64]) -> Vec<bool> {
        let start = Instant::now();
        let mut crashes = Crashes::default();
        let at = |minute: &u64| start + Duration::from_secs(minute * 60);
        minutes
            .iter()
            .map(|minute| crashes.one_more(at(minute)))
            .collect()
    }

    #[test]
    fn three_crashes_within_ten_minutes_are_too_many() {
        assert_eq!(too_many(&[0, 1, 9]), [false, false, true]);
        assert_eq!(too_many(&[0, 1, 10]), [false, false, true]);
        assert_eq!(too_many(&[0, 1, 11]), [false, false, false]);
        // It's any ten minutes, not only those after the first crash.
        assert_eq!(too_many(&[0, 11, 12, 13]), [false, false, false, true]);
        assert_eq!(too_many(&[0, 6, 12, 18]), [false; 4]);
    }

    #[test]
    fn a_mute_that_goes_on_after_a_crash_is_said() {
        let again = "The soundboard had a problem and started again.";
        assert_eq!(started_again(false), again);
        let still_muted = format!("{again} Your mic is still muted for friends.");
        assert_eq!(started_again(true), still_muted);
    }

    #[test]
    fn the_next_one_knows_how_the_last_one_ended() {
        let arguments = after_a_crash(0xC000_0005);
        assert_eq!(last_crash(&arguments), Some("0xC0000005"));
        assert_eq!(last_crash(&[APP.into(), HIDDEN.into()]), None);
    }

    #[test]
    fn only_crashes_count() {
        for code in [101, 0xC000_0005, 0xC000_0409, 0xCFFF_FFFF] {
            assert!(is_crash(code), "{code:#x}");
        }
        for code in [0, 1, 2, 0x4001_0004] {
            assert!(!is_crash(code), "{code:#x}");
        }
    }
}

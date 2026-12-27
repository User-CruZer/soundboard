//! What a crash does to this process.

use crate::log;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{panic, process, thread};
use windows::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
    SetUnhandledExceptionFilter,
};
use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

/// The same as for a panic that nobody has caught. `again` knows a crash by it.
pub(super) const EXIT_CODE: u32 = 101;

/// Set once the soundboard is ending on purpose.
static ON_PURPOSE: AtomicBool = AtomicBool::new(false);

/// From now on every crash ends the process, and at once. Half a soundboard is worse than none:
/// friends could hear nothing while the user believes all is well. And only once the process is
/// gone does the one that has started it start it again. So a panic on any thread ends all of it.
/// Only the import thread may panic: that just means that a file is damaged.
pub fn prepare() {
    // For crashes inside system libraries. Otherwise Windows first writes an error report, which
    // can take seconds, or shows a window and waits for the user.
    // SAFETY: it only changes what Windows does then.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    panic::set_hook(Box::new(|info| {
        log::note(format_args!("Panic: {info}"));
        if thread::current().name() != Some("import") {
            end_now();
        }
    }));
}

/// The soundboard is ending on purpose. What breaks from here on mustn't bring it back, so the
/// process ends with 0, as after any other end: after a panic, which is still logged, and after a
/// crash inside a system library or a driver. Two kinds of crash still get past this, and it
/// starts again after them: a fail-fast, for which Windows ends the process without asking
/// anybody, and one that goes to a filter of a driver's own, set after this one.
///
/// Only the app calls this, never the library by itself: in a test program a real crash would
/// then end it with 0, and `cargo test` would count that as passed.
pub fn ending_on_purpose() {
    ON_PURPOSE.store(true, Ordering::SeqCst);
    // SAFETY: the filter only ends the process.
    unsafe { SetUnhandledExceptionFilter(Some(end_after_a_crash)) };
}

/// Windows asks this about a crash that nothing else has caught.
unsafe extern "system" fn end_after_a_crash(_: *const EXCEPTION_POINTERS) -> i32 {
    end_now()
}

/// Ends the process: as a crash, or with 0 after `ending_on_purpose`. `abort` would take longer:
/// Windows writes an error report about it first.
pub fn end_now() -> ! {
    let code = match ON_PURPOSE.load(Ordering::SeqCst) {
        true => 0,
        false => EXIT_CODE,
    };
    // SAFETY: nothing of this process is needed any more.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), code) };
    // It never gets here. If it did, a report would still be better than going on.
    process::abort()
}

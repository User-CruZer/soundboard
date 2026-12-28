//! What the app asks of Windows itself, apart from playing and recording.

pub mod again;
pub mod autostart;
pub mod crash;
pub mod device_volume;
pub mod listeners;
pub mod memory;
pub mod session_end;
pub mod single;
pub mod tray;

use crate::log::note;
use std::ptr;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CopyIcon, CreateWindowExW, DestroyIcon, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
    LoadIconW, LoadImageW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW, RegisterClassW,
    WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW, WNDPROC,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Lets every thread use COM, from the first call until the process ends. cpal keeps a COM
/// object for just as long.
pub(crate) fn allow_com() {
    static ALLOWED: std::sync::Once = std::sync::Once::new();
    // If this fails, whatever needs COM next says so.
    ALLOWED.call_once(|| {
        let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() };
    });
}

/// Says what went wrong when there is no window to say it in, and waits until the user has seen
/// it.
pub fn tell(what: &str) {
    note(what);
    let how = MB_OK | MB_ICONERROR | MB_SETFOREGROUND;
    unsafe { MessageBoxW(None, &HSTRING::from(what), w!("Soundboard"), how) };
}

/// An ordinary window that nobody ever sees, for what Windows and other programs tell it. Windows
/// doesn't tell windows that are only there for messages of a new taskbar, or that the session
/// ends. Its thread has to take its messages in.
pub(crate) fn hidden_window(class: PCWSTR, on_message: WNDPROC) -> HWND {
    unsafe {
        let program = GetModuleHandleW(None).unwrap_or_default().into();
        let kind = WNDCLASSW {
            lpfnWndProc: on_message,
            hInstance: program,
            lpszClassName: class,
            ..WNDCLASSW::default()
        };
        // The second time in one process it's there already, and that's just as good.
        RegisterClassW(&kind);
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("Soundboard"), // Windows shows this if closing takes long
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(program),
            None,
        )
    }
    .expect("Windows makes a hidden window")
}

/// A picture of Windows' own kind. It goes when this is dropped.
pub(crate) struct Icon(HICON);

impl Icon {
    /// The app's own, so many pixels wide. `None` in a program that isn't the app.
    pub(crate) fn of_the_app(width: i32) -> Option<Icon> {
        // `build.rs` has put it into the exe as number 1. Windows takes such a number in place
        // of a name.
        let number = PCWSTR(ptr::without_provenance(1));
        let how = LR_DEFAULTCOLOR;
        let found = unsafe {
            let program = GetModuleHandleW(None).ok()?;
            LoadImageW(Some(program.into()), number, IMAGE_ICON, width, width, how)
        };
        Some(Icon(HICON(found.ok()?.0)))
    }

    /// Windows' own for programs that have none.
    fn of_any_program() -> Option<Icon> {
        let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }.ok()?;
        // That one is everybody's, so this gets a copy.
        Some(Icon(unsafe { CopyIcon(icon) }.ok()?))
    }

    pub(crate) fn handle(&self) -> HICON {
        self.0
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

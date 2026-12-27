//! Starting with Windows: the usual entry in the registry for the signed-in user, so that Task
//! Manager shows it under Startup apps and can switch it off.

use super::again::HIDDEN;
use crate::log::note;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_ANY, RRF_RT_REG_BINARY, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

/// What Windows runs after signing in.
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// What Task Manager has to say about that.
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// The entry is under this name in both.
const NAME: PCWSTR = w!("Soundboard");
/// Windows runs no longer command, counted in UTF-16 units.
const LONGEST: usize = 260;

/// The entry with which Windows starts the soundboard after signing in.
pub struct Autostart {
    /// Both below `HKEY_CURRENT_USER`.
    run: HSTRING,
    approved: HSTRING,
    command: OsString,
}

impl Autostart {
    pub fn new(exe: &Path) -> Autostart {
        Autostart::in_keys(RUN, APPROVED, exe)
    }

    /// For tests: other keys below `HKEY_CURRENT_USER`, where nothing ever gets started.
    #[doc(hidden)]
    pub fn in_keys(run: &str, approved: &str, exe: &Path) -> Autostart {
        let mut command = OsString::from("\"");
        command.push(exe);
        command.push("\" ");
        command.push(HIDDEN);
        Autostart {
            run: run.into(),
            approved: approved.into(),
            command,
        }
    }

    /// There, and not switched off in Task Manager.
    pub fn is_on(&self) -> bool {
        self.is_there() && !self.is_switched_off()
    }

    /// On also takes back what Task Manager has switched off.
    pub fn set(&self, on: bool) -> io::Result<()> {
        if !on {
            return delete(&self.run);
        }
        self.write()?;
        // Without a value there it's on.
        delete(&self.approved)
    }

    /// The exe was moved: an entry that is there gets its new path.
    pub fn keep_up(&self) {
        if self.is_there()
            && let Err(error) = self.write()
        {
            note(format_args!("Can't start with Windows from here: {error}"));
        }
    }

    fn write(&self) -> io::Result<()> {
        let mut units: Vec<u16> = self.command.encode_wide().collect();
        if units.len() > LONGEST {
            let text = "The path to the soundboard is too long for Windows to start it.";
            return Err(io::Error::new(io::ErrorKind::InvalidInput, text));
        }
        units.push(0);
        done(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &self.run,
                NAME,
                REG_SZ.0,
                Some(units.as_ptr().cast()),
                size_of_val(units.as_slice()) as u32,
            )
        })
    }

    fn is_there(&self) -> bool {
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &self.run,
                NAME,
                RRF_RT_ANY,
                None,
                None,
                None,
            )
        };
        read == ERROR_SUCCESS
    }

    /// An odd first byte says so.
    fn is_switched_off(&self) -> bool {
        // Task Manager writes 12 bytes.
        let mut bytes = [0_u8; 64];
        let mut length = bytes.len() as u32;
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &self.approved,
                NAME,
                RRF_RT_REG_BINARY,
                None,
                Some(bytes.as_mut_ptr().cast()),
                Some(&mut length),
            )
        };
        read == ERROR_SUCCESS && length > 0 && bytes[0] % 2 == 1
    }
}

/// Takes the entry's value out of this key, if it's there.
fn delete(key: &HSTRING) -> io::Result<()> {
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, NAME) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        other => done(other),
    }
}

fn done(result: WIN32_ERROR) -> io::Result<()> {
    match result {
        ERROR_SUCCESS => Ok(()),
        error => Err(io::Error::from_raw_os_error(error.0 as i32)),
    }
}

#[cfg(test)]
pub(crate) mod test_key {
    //! A key in the user's registry that belongs to one test. Nothing in it ever gets started,
    //! and no test writes to the keys that Windows reads.

    use super::Autostart;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, REG_BINARY, REG_VALUE_TYPE, RRF_RT_ANY, RegCloseKey,
        RegCreateKeyW, RegDeleteKeyW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
    };
    use windows::core::{HSTRING, w};

    const PARENT: &str = r"Software\Soundboard tests";

    /// Goes at the end, also when the test fails.
    pub struct TestKey(String);

    impl TestKey {
        pub fn new() -> TestKey {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let count = COUNT.fetch_add(1, Ordering::Relaxed);
            let key = TestKey(format!(r"{PARENT}\{} {count}", std::process::id()));
            // Another test may be deleting the empty parent at this very moment.
            for _ in 0..50 {
                let mut handle = HKEY::default();
                let path = HSTRING::from(&key.0);
                let made = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, &path, &mut handle) };
                if made == ERROR_SUCCESS {
                    let _ = unsafe { RegCloseKey(handle) };
                    return key;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("no key for this test");
        }

        fn run(&self) -> String {
            format!(r"{}\Run", self.0)
        }

        fn approved(&self) -> String {
            format!(r"{}\Approved", self.0)
        }

        /// The entry for this exe, in keys of the test's own.
        pub fn autostart(&self, exe: impl AsRef<Path>) -> Autostart {
            Autostart::in_keys(&self.run(), &self.approved(), exe.as_ref())
        }

        /// The command that Windows would run after signing in, with the kind of value it is.
        pub fn entry(&self) -> Option<String> {
            let (kind, bytes) = value(&self.run())?;
            assert_eq!(kind.0, 1, "Windows only runs a plain text");
            let (pairs, _) = bytes.as_chunks::<2>();
            let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
            let (end, text) = units.split_last().expect("not even the zero at the end");
            assert_eq!(*end, 0);
            Some(String::from_utf16(text).unwrap())
        }

        /// What Task Manager remembers about the entry.
        pub fn task_manager(&self) -> Option<Vec<u8>> {
            value(&self.approved()).map(|(_, bytes)| bytes)
        }

        /// As Task Manager does when the user switches the entry off or on there.
        pub fn task_manager_says(&self, first: u8) {
            let mut bytes = [0_u8; 12];
            bytes[0] = first;
            let key = HSTRING::from(self.approved());
            let done = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    &key,
                    w!("Soundboard"),
                    REG_BINARY.0,
                    Some(bytes.as_ptr().cast()),
                    bytes.len() as u32,
                )
            };
            assert_eq!(done, ERROR_SUCCESS);
        }
    }

    fn value(key: &str) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
        let mut bytes = [0_u8; 2048];
        let (mut kind, mut length) = (REG_VALUE_TYPE::default(), bytes.len() as u32);
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                w!("Soundboard"),
                RRF_RT_ANY,
                Some(&mut kind),
                Some(bytes.as_mut_ptr().cast()),
                Some(&mut length),
            )
        };
        (read == ERROR_SUCCESS).then(|| (kind, bytes[..length as usize].to_vec()))
    }

    impl Drop for TestKey {
        fn drop(&mut self) {
            let key = HSTRING::from(&self.0);
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &key) };
            // The parent only goes with the last of its keys. Until then Windows refuses.
            for key in [&self.0, PARENT] {
                let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_key::TestKey;
    use super::*;
    use std::io::ErrorKind;
    use std::path::Path;

    const EXE: &str = r"C:\Some folder\Soundboard.exe";
    const COMMAND: &str = r#""C:\Some folder\Soundboard.exe" --hidden"#;

    /// Only looks at where it would write.
    #[test]
    fn it_uses_windows_own_keys() {
        let entry = Autostart::new(Path::new(EXE));
        let version = r"Software\Microsoft\Windows\CurrentVersion";
        assert_eq!(entry.run, HSTRING::from(format!(r"{version}\Run")));
        let approved = format!(r"{version}\Explorer\StartupApproved\Run");
        assert_eq!(entry.approved, HSTRING::from(approved));
    }

    #[test]
    fn off_until_it_is_switched_on() {
        let key = TestKey::new();
        let entry = key.autostart(EXE);
        assert!(!entry.is_on());
        // Switching off what isn't there is fine.
        entry.set(false).unwrap();
        assert!(!entry.is_on());
        entry.set(true).unwrap();
        assert!(entry.is_on());
        assert_eq!(key.entry().as_deref(), Some(COMMAND));
        entry.set(false).unwrap();
        assert!(!entry.is_on());
        assert_eq!(key.entry(), None);
    }

    #[test]
    fn the_command_has_quotes_and_starts_hidden() {
        let key = TestKey::new();
        key.autostart(EXE).set(true).unwrap();
        assert_eq!(key.entry().as_deref(), Some(COMMAND));
        // Also a name that isn't only plain letters.
        key.autostart("D:\\Töne 😀\\a.exe").set(true).unwrap();
        let command = "\"D:\\Töne 😀\\a.exe\" --hidden";
        assert_eq!(key.entry().as_deref(), Some(command));
    }

    #[test]
    fn task_manager_can_switch_it_off() {
        let key = TestKey::new();
        let entry = key.autostart(EXE);
        entry.set(true).unwrap();
        // What it writes for an entry that is on.
        for first in [2, 6] {
            key.task_manager_says(first);
            assert!(entry.is_on(), "{first}");
        }
        for first in [3, 7] {
            key.task_manager_says(first);
            assert!(!entry.is_on(), "{first}");
        }
        // Neither a moved exe nor switching off takes that back.
        entry.keep_up();
        assert!(!entry.is_on());
        entry.set(false).unwrap();
        assert_eq!(key.task_manager().map(|bytes| bytes[0]), Some(7));
        entry.set(true).unwrap();
        assert!(entry.is_on());
        assert_eq!(key.task_manager(), None);
    }

    #[test]
    fn a_moved_exe_gets_its_new_path() {
        let key = TestKey::new();
        key.autostart(r"C:\Old\Soundboard.exe").set(true).unwrap();
        let moved = key.autostart(EXE);
        assert!(moved.is_on());
        moved.keep_up();
        assert_eq!(key.entry().as_deref(), Some(COMMAND));
    }

    #[test]
    fn keep_up_never_makes_an_entry() {
        let key = TestKey::new();
        let entry = key.autostart(EXE);
        entry.keep_up();
        assert_eq!(key.entry(), None);
        entry.set(true).unwrap();
        entry.set(false).unwrap();
        entry.keep_up();
        assert_eq!(key.entry(), None);
    }

    #[test]
    fn too_long_a_path_is_refused() {
        let key = TestKey::new();
        // The quotes, the space and `--hidden` take 11 of the 260 characters.
        let path = |length: usize| format!(r"C:\{}", "x".repeat(length - 3));
        let fits = key.autostart(path(249));
        fits.set(true).unwrap();
        let command = key.entry().unwrap();
        assert_eq!(command.len(), 260);
        let long = key.autostart(path(250));
        assert_eq!(long.set(true).unwrap_err().kind(), ErrorKind::InvalidInput);
        long.keep_up();
        assert_eq!(key.entry(), Some(command));
    }
}

//! The log file, for finding out later what went wrong and which devices were in use.

use std::fmt::{Display, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use windows::Win32::System::SystemInformation::GetLocalTime;

/// The file starts over instead of getting bigger than this: 1 MB.
const MOST_BYTES: u64 = 1024 * 1024;

/// The file that the notes go to. Nowhere until `start`.
static LOG: Mutex<Option<PathBuf>> = Mutex::new(None);

/// From now on `note` writes to `log.txt` in this folder, which is made if it isn't there yet.
pub fn start(folder: &Path) {
    let _ = fs::create_dir_all(folder);
    let file = folder.join("log.txt");
    *LOG.lock().unwrap_or_else(PoisonError::into_inner) = Some(file);
}

/// Adds a line with the time to the log. It never fails: what can't be written is left out.
/// It waits for the disk, so it has no place in an audio callback.
pub fn note(text: impl Display) {
    // Made before taking the lock, because making the text could run anything.
    let mut words = String::new();
    // Unlike `to_string` this doesn't panic if the text can't be made.
    let _ = write!(words, "{text}");
    let log = LOG.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(file) = &*log {
        let _ = append(file, &line(&words));
    }
}

fn line(words: &str) -> String {
    let now = unsafe { GetLocalTime() };
    let mut line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}  ",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
    );
    line.push_str(&words.replace(['\r', '\n'], " "));
    line.push('\n');
    line
}

fn append(path: &Path, line: &str) -> io::Result<()> {
    let size = fs::metadata(path).map_or(0, |file| file.len());
    let full = size + line.len() as u64 > MOST_BYTES;
    let mut options = OpenOptions::new();
    options
        .create(true)
        .write(true)
        .append(!full)
        .truncate(full);
    options.open(path)?.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;

    #[test]
    fn nothing_is_written_until_the_log_is_started() {
        let temporary = tempfile::tempdir().unwrap();
        let folder = temporary.path().join("Soundboard");
        note("too early");

        // The log belongs to the whole process, so no other test may start it.
        start(&folder);
        note("two\r\nlines");
        *LOG.lock().unwrap() = None;

        let text = fs::read_to_string(folder.join("log.txt")).unwrap();
        assert!(!text.contains("too early"));
        // Other tests can have noted something meanwhile.
        let line = text.lines().find(|line| line.ends_with("  two  lines"));
        let digits_as_0 = |c: char| if c.is_ascii_digit() { '0' } else { c };
        let shape: String = line.unwrap().chars().take(23).map(digits_as_0).collect();
        assert_eq!(shape, "0000-00-00 00:00:00.000");
    }

    #[test]
    fn it_starts_over_at_1_mb() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("log.txt");
        append(&path, "first\n").unwrap();
        append(&path, "second\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first\nsecond\n");

        fs::write(&path, vec![b'x'; 1024 * 1024 - 5]).unwrap();
        append(&path, "full\n").unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 1024 * 1024);
        append(&path, "new\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
    }

    #[test]
    fn a_text_that_cant_be_made_leaves_an_empty_line() {
        struct Broken;
        impl Display for Broken {
            fn fmt(&self, _: &mut fmt::Formatter) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        assert_eq!(line("").trim_end().len(), 23); // only the time
        note(Broken);
    }
}

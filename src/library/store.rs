//! Loading and saving, so that a crash or a damaged file never loses the user's sounds.

use super::{BoardId, Library, PadId};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const FILE: &str = "library.json";
const BACKUP: &str = "library.json.bak";
const TEMPORARY: &str = "library.json.tmp";
const DAMAGED: &str = "library.damaged.json";
const DAMAGED_BACKUP: &str = "library.damaged.bak.json";
/// Another program can hold a file for a moment, so reading is tried for about half a second.
const RETRIES: u32 = 10;
const RETRY_AFTER: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadNote {
    Fine,
    FirstRun,
    UsedBackup,
    StartedFresh,
}

#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
    /// Shared by all clones.
    unused: Arc<Unused>,
}

/// What `load` left behind because it couldn't use it. The next `save` has to move it aside, or
/// the file would become the backup, and the backup would be replaced.
#[derive(Debug, Default)]
struct Unused {
    file: AtomicBool,
    backup: AtomicBool,
}

impl PartialEq for Store {
    fn eq(&self, other: &Self) -> bool {
        self.dir == other.dir
    }
}

impl Store {
    /// `%APPDATA%\Soundboard`
    pub fn default_dir() -> PathBuf {
        PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Soundboard")
    }

    /// Makes the folders and deletes what a broken-off import left behind.
    pub fn open(dir: PathBuf) -> io::Result<Store> {
        let store = Store {
            dir,
            unused: Arc::default(),
        };
        fs::create_dir_all(store.sounds_dir())?;
        delete_parts(&store.dir)?;
        delete_parts(&store.sounds_dir())?;
        Ok(store)
    }

    pub fn sounds_dir(&self) -> PathBuf {
        self.dir.join("sounds")
    }

    /// Never fails: the backup is used for a file that is damaged or can't be read.
    pub fn load(&self) -> (Library, LoadNote) {
        let file = self.dir.join(FILE);
        let backup = self.dir.join(BACKUP);
        let mut unused = false;
        let (mut library, note) = match read(&file) {
            Ok(library) => (library, LoadNote::Fine),
            Err(error) => {
                let missing = error.kind() == io::ErrorKind::NotFound;
                // A damaged file is moved out of the way at once. One that can't be read may
                // be fine, so it stays until there is something newer to save.
                unused = match error.kind() {
                    io::ErrorKind::NotFound => false,
                    io::ErrorKind::InvalidData => self.rename(FILE, DAMAGED).is_err(),
                    _ => true,
                };
                match read(&backup) {
                    Ok(library) => (library, LoadNote::UsedBackup),
                    Err(error) if missing && error.kind() == io::ErrorKind::NotFound => {
                        (Library::default(), LoadNote::FirstRun)
                    }
                    Err(_) => (Library::default(), LoadNote::StartedFresh),
                }
            }
        };
        self.unused.file.store(unused, Ordering::SeqCst);
        let unused = note == LoadNote::StartedFresh;
        self.unused.backup.store(unused, Ordering::SeqCst);
        repair(&mut library);
        (library, note)
    }

    /// Nothing happens if there is no `from`.
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        ignore_missing(fs::rename(self.dir.join(from), self.dir.join(to)))
    }

    /// Writes a new file next to the old one and only then swaps them.
    /// The old file becomes the backup.
    pub fn save(&self, library: &Library) -> io::Result<()> {
        let file = self.dir.join(FILE);
        let temporary = self.dir.join(TEMPORARY);
        let json = serde_json::to_vec_pretty(library)?;
        let mut new = File::create(&temporary)?;
        new.write_all(&json)?;
        new.sync_all()?;
        drop(new);
        for (unused, from, to) in [
            (&self.unused.backup, BACKUP, DAMAGED_BACKUP),
            (&self.unused.file, FILE, DAMAGED),
        ] {
            if unused.load(Ordering::SeqCst) {
                self.rename(from, to)?;
                unused.store(false, Ordering::SeqCst);
            }
        }
        self.rename(FILE, BACKUP)?;
        fs::rename(&temporary, &file)
    }
}

/// A file that was read but makes no sense gives `InvalidData`.
fn read(path: &Path) -> io::Result<Library> {
    let mut tries = 0;
    let bytes = loop {
        match fs::read(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound && tries < RETRIES => {
                tries += 1;
                thread::sleep(RETRY_AFTER);
            }
            result => break result?,
        }
    };
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn delete_parts(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "part")
        {
            // One that can't be deleted now is no reason not to start.
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

/// Makes sure there is a board, and that every board and every pad has an ID of its own.
fn repair(library: &mut Library) {
    if library.boards.is_empty() {
        library.boards = Library::default().boards;
    }
    let mut boards = HashSet::from([BoardId(0)]);
    let mut pads = HashSet::from([PadId(0)]);
    for board in &mut library.boards {
        while !boards.insert(board.id) {
            board.id = BoardId::new();
        }
        for pad in &mut board.pads {
            while !pads.insert(pad.id) {
                pad.id = PadId::new();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::library::testing::library;
    use crate::library::*;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    use tempfile::TempDir;

    fn temp_store() -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().to_path_buf()).unwrap();
        (dir, store)
    }

    /// A default library whose board is called `name`.
    fn named(name: &str) -> Library {
        let mut library = Library::default();
        library.boards[0].name = name.to_string();
        library
    }

    /// Holds the file open the way another program might. `share` 0 lets nobody else in,
    /// 1 lets others read it but not rename it.
    fn hold(path: &Path, share: u32) -> fs::File {
        let mut options = fs::OpenOptions::new();
        options.read(true).share_mode(share).open(path).unwrap()
    }

    fn board_in(path: &Path) -> String {
        let library: Library = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        library.boards[0].name.clone()
    }

    #[test]
    fn a_library_that_cannot_be_read_is_not_lost_by_saving() {
        let (dir, store) = temp_store();
        store.save(&named("old")).unwrap();
        store.save(&named("new")).unwrap();
        let file = dir.path().join("library.json");
        let lock = hold(&file, 0);
        assert_eq!(store.load(), (named("old"), LoadNote::UsedBackup));
        drop(lock);

        store.save(&named("first")).unwrap();
        store.save(&named("second")).unwrap();
        assert_eq!(board_in(&dir.path().join("library.damaged.json")), "new");
        assert_eq!(board_in(&dir.path().join("library.json.bak")), "first");
        assert_eq!(board_in(&file), "second");
    }

    #[test]
    fn saving_changes_nothing_while_the_unread_file_cannot_be_moved() {
        for (content, share) in [(None, 0), (Some(&b"{ half"[..]), 1)] {
            let (dir, store) = temp_store();
            store.save(&named("old")).unwrap();
            store.save(&named("new")).unwrap();
            let file = dir.path().join("library.json");
            if let Some(content) = content {
                fs::write(&file, content).unwrap(); // damaged, and load can't move it
            }
            let before = fs::read(&file).unwrap();
            let lock = hold(&file, share);
            assert_eq!(store.load(), (named("old"), LoadNote::UsedBackup));
            assert!(store.clone().save(&named("newer")).is_err());
            drop(lock);
            assert_eq!(fs::read(&file).unwrap(), before);
            assert_eq!(board_in(&dir.path().join("library.json.bak")), "old");

            store.save(&named("first")).unwrap();
            assert_eq!(
                fs::read(dir.path().join("library.damaged.json")).unwrap(),
                before
            );
            assert_eq!(board_in(&dir.path().join("library.json.bak")), "old");
        }
    }

    #[test]
    fn a_file_that_is_free_again_in_a_moment_is_read() {
        let (dir, store) = temp_store();
        store.save(&named("old")).unwrap();
        store.save(&named("new")).unwrap();
        let lock = hold(&dir.path().join("library.json"), 0);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(lock);
        });
        assert_eq!(store.load(), (named("new"), LoadNote::Fine));
        release.join().unwrap();
    }

    #[test]
    fn what_is_saved_comes_back() {
        let (_dir, store) = temp_store();
        let mut saved = library(&["Air horn", "Rimshot"]);
        let pad = saved.pad_mut(PadId(2)).unwrap();
        pad.color = PadColor::Iris;
        pad.hotkey = Some("F9".into());
        pad.press_again = PressAgain::Overlap;
        pad.wave = vec![3; 28];
        pad.auto_gain_db = -4.5;
        saved.settings.mic = Some("device".into());
        saved.settings.mute_hotkey = None;
        store.save(&saved).unwrap();
        assert_eq!(store.load(), (saved, LoadNote::Fine));
    }

    #[test]
    fn the_first_run_starts_with_the_default_library() {
        let (_dir, store) = temp_store();
        assert_eq!(store.load(), (Library::default(), LoadNote::FirstRun));
        let library = Library::default();
        assert_eq!(library.version, 1);
        assert_eq!(library.boards[0].id, BoardId(1));
        assert_eq!(library.boards[0].name, "My sounds");
        assert!(library.boards[0].pads.is_empty());
    }

    #[test]
    fn damaged_file_falls_back_to_the_backup_and_keeps_it() {
        let (dir, store) = temp_store();
        store.save(&named("old")).unwrap();
        store.save(&named("new")).unwrap();
        fs::write(dir.path().join("library.json"), b"{ half a fi").unwrap();
        let (library, note) = store.load();
        assert_eq!(
            (library.boards[0].name.as_str(), note),
            ("old", LoadNote::UsedBackup)
        );
        assert!(dir.path().join("library.damaged.json").exists());

        store.save(&named("newer")).unwrap(); // must not push the damaged file over the backup
        fs::remove_file(dir.path().join("library.json")).unwrap();
        assert_eq!(store.load().0.boards[0].name, "old");
    }

    #[test]
    fn a_missing_file_with_a_backup_uses_the_backup() {
        let (dir, store) = temp_store();
        store.save(&named("old")).unwrap();
        store.save(&named("new")).unwrap();
        fs::remove_file(dir.path().join("library.json")).unwrap();
        assert_eq!(store.load(), (named("old"), LoadNote::UsedBackup));
    }

    #[test]
    fn two_damaged_files_start_fresh_and_delete_nothing() {
        let (dir, store) = temp_store();
        fs::write(dir.path().join("library.json"), b"{ half").unwrap();
        fs::write(dir.path().join("library.json.bak"), b"also half").unwrap();
        assert_eq!(store.load(), (Library::default(), LoadNote::StartedFresh));
        let kept = |name: &str| fs::read(dir.path().join(name)).unwrap();
        assert_eq!(kept("library.damaged.json"), b"{ half");
        assert_eq!(kept("library.json.bak"), b"also half");
    }

    #[test]
    fn a_fresh_start_keeps_the_backup_that_it_couldnt_read() {
        let (dir, store) = temp_store();
        store.save(&named("old")).unwrap();
        store.save(&named("new")).unwrap();
        fs::write(dir.path().join("library.json"), b"{ half").unwrap();
        let backup = dir.path().join("library.json.bak");
        let lock = hold(&backup, 0);
        assert_eq!(store.load(), (Library::default(), LoadNote::StartedFresh));
        assert!(store.save(&named("first")).is_err()); // it's still held
        drop(lock);

        store.save(&named("first")).unwrap();
        store.save(&named("second")).unwrap();
        assert_eq!(
            board_in(&dir.path().join("library.damaged.bak.json")),
            "old"
        );
        let damaged = fs::read(dir.path().join("library.damaged.json")).unwrap();
        assert_eq!(damaged, b"{ half");
        assert_eq!(board_in(&backup), "first");
    }

    #[test]
    fn a_failed_save_returns_the_error_and_keeps_the_old_library() {
        let (dir, store) = temp_store();
        store.save(&named("old")).unwrap();
        fs::create_dir(dir.path().join("library.json.tmp")).unwrap(); // the new file can't be written
        assert!(store.save(&named("new")).is_err());
        assert_eq!(store.load(), (named("old"), LoadNote::Fine));
    }

    #[test]
    fn an_older_file_gets_the_defaults() {
        let (dir, store) = temp_store();
        fs::write(
            dir.path().join("library.json"),
            br#"{"version":1,"boards":[]}"#,
        )
        .unwrap();
        let (library, _) = store.load();
        let s = &library.settings;
        assert_eq!(
            (
                s.mic_level,
                s.soundboard_level,
                s.friends_level,
                s.voice_cleanup,
                s.mute_sound
            ),
            (50, 80, 50, true, true)
        );
        assert_eq!(
            (s.mute_hotkey.as_deref(), s.stop_hotkey.as_deref()),
            (Some("F7"), Some("F8"))
        );
        assert_eq!(library.boards.len(), 1); // never zero boards
    }

    #[test]
    fn an_old_library_has_nothing_chosen() {
        let (dir, store) = temp_store();
        let file = dir.path().join("library.json");
        fs::write(
            &file,
            br#"{"version":1,"settings":{"setup_done":true,"app_has_listened":true}}"#,
        )
        .unwrap();
        let (mut library, note) = store.load();
        assert_eq!(note, LoadNote::Fine);
        assert_eq!(library.settings.on_close, None);
        assert!(!library.settings.told_about_icon && !library.settings.muted);
        for chosen in [OnClose::KeepRunning, OnClose::TurnOff] {
            library.settings.on_close = Some(chosen);
            library.settings.told_about_icon = true;
            store.save(&library).unwrap();
            assert_eq!(store.load(), (library.clone(), LoadNote::Fine));
        }
    }

    #[test]
    fn a_library_with_a_discord_setting_still_loads() {
        let (dir, store) = temp_store();
        let json = br#"{"version":1,"boards":[{"id":1,"name":"Mine","pads":[]}],"settings":{
            "mic":"device","headphones":null,"mic_level":76,"soundboard_level":64,
            "friends_level":40,"voice_cleanup":false,"discord":"Linked","setup_done":true,
            "mute_hotkey":"F7","stop_hotkey":null}}"#;
        let file = dir.path().join("library.json");
        fs::write(&file, json).unwrap();
        let (library, note) = store.load();
        assert_eq!(note, LoadNote::Fine);
        assert_eq!(library.version, 1);
        assert_eq!(library.boards[0].name, "Mine");
        let settings = &library.settings;
        assert_eq!(settings.mic.as_deref(), Some("device"));
        assert_eq!((settings.mic_level, settings.friends_level), (76, 40));
        assert_eq!(
            (settings.setup_done, settings.stop_hotkey.clone()),
            (true, None)
        );
        // What an older file doesn't have.
        assert!(!settings.app_has_listened);
        assert_eq!(settings.last_real_mic, None);
        store.save(&library).unwrap();
        assert!(!fs::read_to_string(&file).unwrap().contains("discord"));
    }

    #[test]
    fn a_pad_with_only_a_name_gets_the_defaults() {
        let (dir, store) = temp_store();
        let json = br#"{"boards":[{"id":1,"pads":[{"id":5,"name":"Boing"}]}]}"#;
        fs::write(dir.path().join("library.json"), json).unwrap();
        let (library, note) = store.load();
        let pad = library.pad(PadId(5)).unwrap();
        assert_eq!(note, LoadNote::Fine);
        assert_eq!((pad.volume, pad.press_again), (80, PressAgain::StartOver));
    }

    #[test]
    fn pads_without_an_id_of_their_own_get_a_new_one() {
        let (dir, store) = temp_store();
        let json = br#"{"boards":[
            {"id":1,"pads":[{"id":7,"name":"a"},{"name":"b"},{"id":0,"name":"c"}]},
            {"id":2,"pads":[{"id":7,"name":"d"}]}]}"#;
        fs::write(dir.path().join("library.json"), json).unwrap();
        let (library, _) = store.load();
        let ids: Vec<PadId> = library
            .boards
            .iter()
            .flat_map(|board| &board.pads)
            .map(|pad| pad.id)
            .collect();
        assert_eq!(ids[0], PadId(7)); // the first one keeps it
        assert!(!ids.contains(&PadId(0)));
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            4
        );
    }

    #[test]
    fn boards_without_an_id_of_their_own_get_a_new_one() {
        let (dir, store) = temp_store();
        let json = br#"{"boards":[{"id":1,"name":"a"},{"id":1,"name":"b"},{"name":"c"}]}"#;
        fs::write(dir.path().join("library.json"), json).unwrap();
        let (mut library, _) = store.load();
        assert_eq!(library.boards[0].id, BoardId(1)); // the first one keeps it
        assert_ne!(library.boards[2].id, BoardId(0));
        // So deleting one deletes that one.
        library.remove_board(library.boards[1].id);
        let left: Vec<&str> = library.boards.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(left, ["a", "c"]);
    }

    #[test]
    fn opening_makes_the_folders_and_deletes_half_imported_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Soundboard");
        let store = Store::open(root.clone()).unwrap();
        assert_eq!(store.sounds_dir(), root.join("sounds"));
        assert!(store.sounds_dir().is_dir());

        fs::write(store.sounds_dir().join("a.wav.part"), b"half").unwrap();
        fs::write(root.join("b.part"), b"half").unwrap();
        fs::write(store.sounds_dir().join("c.wav"), b"whole").unwrap();
        Store::open(root.clone()).unwrap();
        assert!(!store.sounds_dir().join("a.wav.part").exists());
        assert!(!root.join("b.part").exists());
        assert!(store.sounds_dir().join("c.wav").exists());
    }

    #[test]
    fn the_default_folder_is_in_appdata() {
        let appdata = std::env::var_os("APPDATA").unwrap();
        assert_eq!(
            Store::default_dir(),
            std::path::Path::new(&appdata).join("Soundboard")
        );
    }
}

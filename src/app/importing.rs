//! Adding sounds: the file dialog and the import thread, and what the other threads report.

use super::{App, Here, spawn};
use crate::audio::ClipError;
use crate::backend::Backend;
use crate::library::{BoardId, Pad, PadColor, PadId};
use crate::log::note;
use crate::sound::{StarterSound, import, import_samples, starter_sounds};
use crate::system::crash;
use eframe::egui;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

/// How many sounds come with the soundboard.
const STARTERS: usize = 6;

/// What the other threads report.
pub(super) enum News {
    /// A pad's sound was read at the start, or couldn't be.
    Loaded(PadId, Result<(), ClipError>),
    Added {
        board: BoardId,
        pad: Box<Pad>,
        loaded: Result<(), ClipError>,
        /// A starter sound has a colour of its own. The others take one in turn.
        has_color: bool,
    },
    /// A file for a pad that there already is: `sound` is what a new pad of it would be.
    Replaced { pad: PadId, sound: Box<Pad> },
    /// Why a file wasn't added.
    Failed(String),
    /// What the user chose in the file dialog, which is closed now, and for which pad.
    Picked(Option<PadId>, Vec<PathBuf>),
}

/// What the import thread is to do.
#[derive(Clone)]
pub(super) enum Job {
    File {
        path: PathBuf,
        board: BoardId,
        /// The pad that gets this sound in place of its own.
        replaces: Option<PadId>,
    },
    /// All the sounds that come with the soundboard.
    Starters { board: BoardId },
}

/// What the other threads need to report back.
#[derive(Clone)]
pub(super) struct Reporter {
    pub(super) news: mpsc::Sender<News>,
    pub(super) here: Here,
    /// The app is closing: nothing new is to be started.
    pub(super) closing: Arc<AtomicBool>,
}

impl Reporter {
    pub(super) fn send(&self, news: News) {
        // Only fails when the app is gone.
        let _ = self.news.send(news);
        self.here.wake();
    }

    pub(super) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }
}

impl<B: Backend> App<B> {
    pub(super) fn take_dropped(&mut self, ctx: &egui::Context) {
        let paths: Vec<PathBuf> = ctx.input(|input| {
            let files = input.raw.dropped_files.iter();
            files.map(|file| file.path().to_path_buf()).collect()
        });
        self.add_files(paths);
    }

    /// Gives the pad the sound of another file.
    pub fn replace_file(&mut self, pad: PadId, path: PathBuf) {
        self.import_files(vec![path], Some(pad));
    }

    /// Puts the files in line for the import thread. They go to the board that is open now.
    pub(super) fn add_files(&mut self, paths: Vec<PathBuf>) {
        self.import_files(paths, None);
    }

    /// The same for the sounds that come with the soundboard.
    pub(super) fn add_starters(&mut self) {
        self.import(&[Job::Starters { board: self.open }]);
    }

    fn import_files(&mut self, paths: Vec<PathBuf>, replaces: Option<PadId>) {
        let board = self.open;
        let jobs = paths.into_iter().map(|path| Job::File {
            path,
            board,
            replaces,
        });
        self.import(&jobs.collect::<Vec<_>>());
    }

    fn import(&mut self, new: &[Job]) {
        if new.is_empty() || self.closing.load(Ordering::SeqCst) {
            return;
        }
        if !self.queue(new) {
            // It died, and whatever it still had in line is gone with it.
            note("The import thread is gone. Starting a new one.");
            self.jobs = None;
            self.importing = 0;
            self.batch = 0;
            self.queue(new);
        }
    }

    /// Hands the jobs to the import thread, which this starts if there is none. `false` if
    /// that thread is gone.
    fn queue(&mut self, new: &[Job]) -> bool {
        if self.jobs.is_none() {
            let reporter = self.reporter();
            let (jobs, waiting) = mpsc::channel();
            let sounds = self.store.sounds_dir();
            let backend = self.backend.clone();
            spawn("import", move || {
                do_jobs(&waiting, &sounds, &backend, &reporter);
            });
            self.jobs = Some(jobs);
        }
        let Some(jobs) = &self.jobs else {
            return true;
        };
        for job in new {
            if jobs.send(job.clone()).is_err() {
                return false;
            }
            let sounds = match job {
                Job::File { .. } => 1,
                Job::Starters { .. } => STARTERS,
            };
            self.importing += sounds;
            self.batch += sounds;
        }
        true
    }

    /// Opens Windows' file dialog on a thread of its own, for new sounds or for this pad's.
    pub(super) fn choose_files(&mut self, pad: Option<PadId>) {
        if std::mem::replace(&mut self.choosing, true) {
            return;
        }
        let reporter = self.reporter();
        let dialog = self.dialog.clone();
        spawn("files", move || {
            let kinds = [
                "mp3", "wav", "ogg", "opus", "flac", "m4a", "mp4", "mov", "aac", "wma",
            ];
            let dialog = dialog
                .add_filter("Sounds and videos", &kinds)
                .add_filter("All files", &["*"]);
            let files = match pad {
                None => dialog.set_title("Add sounds").pick_files(),
                Some(_) => {
                    let file = dialog.set_title("Choose a file").pick_file();
                    file.map(|file| vec![file])
                }
            };
            reporter.send(News::Picked(pad, files.unwrap_or_default()));
        });
    }
}

/// The import thread: one sound after the other.
fn do_jobs<B: Backend>(
    waiting: &mpsc::Receiver<Job>,
    sounds: &Path,
    backend: &B,
    reporter: &Reporter,
) {
    for job in waiting {
        if reporter.is_closing() {
            break;
        }
        match job {
            Job::File {
                path,
                board,
                replaces,
            } => reporter.send(import_file(&path, board, replaces, sounds, backend)),
            Job::Starters { board } => {
                let starters: [StarterSound; STARTERS] = starter_sounds();
                for starter in &starters {
                    if reporter.is_closing() {
                        return;
                    }
                    reporter.send(import_starter(starter, board, sounds, backend));
                }
            }
        }
    }
}

/// A panic of a decoder only means that the file is damaged, and `crash::prepare` lets this
/// thread live through one.
fn import_file<B: Backend>(
    path: &Path,
    board: BoardId,
    replaces: Option<PadId>,
    sounds: &Path,
    backend: &B,
) -> News {
    let id = PadId::new();
    match catch_unwind(AssertUnwindSafe(|| import(path, sounds, id))) {
        Ok(Ok(sound)) => {
            let pad = Box::new(sound.into_pad(id, PadColor::default()));
            match replaces {
                Some(old) => News::Replaced {
                    pad: old,
                    sound: pad,
                },
                None => added(board, pad, false, backend),
            }
        }
        Ok(Err(error)) => News::Failed(error.to_string()),
        Err(_) => {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            News::Failed(format!("\"{file}\" is damaged and can't be read."))
        }
    }
}

fn import_starter<B: Backend>(
    starter: &StarterSound,
    board: BoardId,
    sounds: &Path,
    backend: &B,
) -> News {
    let id = PadId::new();
    match import_samples(starter.name, &starter.samples, sounds, id) {
        Ok(sound) => {
            let mut pad = Box::new(sound.into_pad(id, starter.color));
            pad.hotkey = Some(starter.hotkey.to_string());
            added(board, pad, true, backend)
        }
        Err(error) => News::Failed(error.to_string()),
    }
}

/// Hands the new pad to the backend.
fn added<B: Backend>(board: BoardId, pad: Box<Pad>, has_color: bool, backend: &B) -> News {
    // A panic here is not the file's fault, so it ends the app as anywhere else.
    let loaded = catch_unwind(AssertUnwindSafe(|| backend.put_pad(&pad)))
        .unwrap_or_else(|_| crash::end_now());
    News::Added {
        board,
        pad,
        loaded,
        has_color,
    }
}

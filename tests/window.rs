//! The window, driven without a window on the screen.

mod support;

use eframe::egui;
use egui_kittest::kittest::{NodeT, Queryable};
use soundboard::app::icon::SIZES;
use soundboard::app::{App, STILL_RUNNING, Wish, Wishes};
use soundboard::audio::{ClipError, Playing};
use soundboard::backend::{Backend, Open, Slider};
use soundboard::hotkeys::{Captured, HotkeyAction, HotkeyProblem};
use soundboard::library::{Library, LoadNote, OnClose, Pad, PadColor, PadId, PressAgain};
use soundboard::running::{end_with_windows, run};
use soundboard::status::{Listening, MicFact};
use soundboard::system::session_end::on_session_end;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{env, fs, ptr, slice, thread};
use support::*;
use windows::Win32::Foundation::{FreeLibrary, HANDLE};
use windows::Win32::System::LibraryLoader::{
    FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LoadLibraryExW, LoadResource, LockResource,
    SizeofResource,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::System::WindowsProgramming::QueryThreadCycleTime;
use windows::Win32::UI::WindowsAndMessaging::{RT_GROUP_ICON, RT_VERSION};
use windows::core::{HSTRING, PCWSTR};

/// The names of the boards, in order.
fn boards(window: &Window) -> Vec<String> {
    let boards = &window.state().library.boards;
    boards.iter().map(|board| board.name.clone()).collect()
}

/// The names of a board's pads, in order.
fn names(window: &Window, board: usize) -> Vec<String> {
    let pads = &window.state().library.boards[board].pads;
    pads.iter().map(|pad| pad.name.clone()).collect()
}

/// What the pad says where its time is.
fn time_of(window: &Window, pad: &str) -> String {
    window
        .get_by_label(pad)
        .accesskit_node()
        .value()
        .unwrap_or_default()
}

fn click(window: &mut Window, label: &str) {
    // A page may have scrolled it out of sight, where the mouse can't reach it.
    window.get_by_label(label).scroll_to_me();
    window.run_steps(4);
    window.get_by_label(label).click();
    window.run_steps(2);
}

fn right_click(window: &mut Window, label: &str) {
    window.get_by_label(label).click_secondary();
    window.run_steps(2);
}

fn ask_to_delete(window: &mut Window, board: &str) {
    right_click(window, board);
    click(window, "Delete board");
}

fn type_search(window: &mut Window, text: &str) {
    window.get_by_label("Search sounds").focus();
    window.run_steps(1);
    window.get_by_label("Search sounds").type_text(text);
    window.run_steps(2);
}

fn press_key(window: &mut Window, key: egui::Key) {
    window.key_press(key);
    window.run_steps(2);
}

/// Drags from one widget to a place and lets go there.
fn drag(window: &mut Window, from: &str, to: egui::Pos2) {
    let start = window.get_by_label(from).rect().center();
    window.drag_at(start);
    window.run_steps(1);
    window.hover_at(start + (to - start) * 0.5);
    window.run_steps(1);
    window.hover_at(to);
    window.run_steps(1);
    window.drop_at(to);
    window.run_steps(2);
}

fn saved(backend: &FakeBackend) -> Library {
    backend.store().load().0
}

fn click_at(window: &mut Window, at: egui::Pos2) {
    window.hover_at(at);
    window.drag_at(at);
    window.run_steps(1);
    window.drop_at(at);
    window.run_steps(2);
}

#[test]
fn clicking_plays_and_enter_plays_the_first_match() {
    let mut w = window(library(&["Air horn", "Drum roll"]));
    w.get_by_label("Air horn").click();
    w.run_steps(2);
    w.get_by_label("Search sounds").focus();
    w.get_by_label("Search sounds").type_text("DRUM");
    w.run_steps(2);
    assert!(w.query_by_label("Air horn").is_none());
    w.key_press(egui::Key::Enter);
    w.run_steps(2);
    assert_eq!(w.state().backend.pressed(), [PadId(1), PadId(2)]);
    w.check_accessibility();
}

#[test]
fn holding_a_pad_without_moving_still_plays_it() {
    let mut w = window(library(&["Air horn"]));
    let at = w.get_by_label("Air horn").rect().center();
    w.drag_at(at);
    w.run_steps(1);
    assert_eq!(w.state().backend.pressed(), [], "not before it is let go");
    w.run_steps(8); // two seconds
    w.drop_at(at);
    w.run_steps(2);
    assert_eq!(w.state().backend.pressed(), [PadId(1)]);
}

#[test]
fn search_covers_every_board_and_escape_empties_it() {
    let mut library = two_boards();
    library.boards[1].pads.push(pad(3, "Horn section"));
    let mut w = window(library);
    type_search(&mut w, "horn");
    assert!(shows(&w, "Air horn") && shows(&w, "Horn section"));
    assert!(!shows(&w, "Rimshot"));
    type_search(&mut w, "zzz");
    assert!(shows(&w, "No sound with that name."));
    press_key(&mut w, egui::Key::Escape);
    assert!(shows(&w, "Rimshot") && !shows(&w, "Horn section"));
    type_search(&mut w, "horn");
    click(&mut w, "Music");
    assert!(shows(&w, "Horn section") && !shows(&w, "Air horn"));
}

const NO_DRAGGING: &str = "Windows blocks dragging files into programs that run as \
     administrator. Press Add sounds instead.";

#[test]
fn an_empty_board_says_how_to_add_sounds() {
    assert!(
        window(empty())
            .query_by_label("Drag sound files here, or press Add sounds.")
            .is_some()
    );
    assert!(shows(&window_as_admin(empty()), NO_DRAGGING));
}

/// With pads on the board only the line at the bottom can say it.
#[test]
fn an_administrator_is_told_once_that_files_cant_be_dragged_in() {
    let library = library(&["Air horn"]);
    assert!(!shows(&window(library.clone()), NO_DRAGGING));
    assert!(shows(&window_as_admin(first_run()), NO_DRAGGING));
    let mut w = window_as_admin(library);
    assert!(shows(&w, NO_DRAGGING));
    thread::sleep(Duration::from_millis(5_100));
    w.run_steps(2);
    assert!(!shows(&w, NO_DRAGGING));
    assert!(!shows(&window_of(close(w), SIZE), NO_DRAGGING));
}

#[test]
fn deleting_a_board_with_pads_asks_first() {
    let mut w = window(two_boards()); // "Memes" with 2 sounds, and "Music"
    for (answer, boards_left) in [("Keep", 2), ("Delete", 1)] {
        ask_to_delete(&mut w, "Memes");
        assert!(w.query_by_label("Delete Memes and its 2 sounds?").is_some());
        w.get_by_label(answer).click();
        w.run_steps(2);
        assert_eq!(w.state().library.boards.len(), boards_left);
    }
    assert_eq!(w.state().backend.record().removed, [PadId(1), PadId(2)]);
}

#[test]
fn a_deleted_board_takes_the_apps_copies_with_it_and_nothing_else() {
    let backend = FakeBackend::new();
    let sounds = backend.store().sounds_dir();
    let outside = backend.folder().join("original.wav");
    fs::write(&outside, "the user's").unwrap();
    let mut library = two_boards();
    library.boards[0].pads[1].file = outside.display().to_string();
    library.boards[1].pads.push(pad(3, "Stays"));
    for file in ["1.wav", "3.wav"] {
        fs::write(sounds.join(file), "a copy").unwrap();
    }
    let mut w = window_with(library, backend.clone());
    ask_to_delete(&mut w, "Memes");
    click(&mut w, "Delete");
    assert!(!sounds.join("1.wav").exists());
    assert!(sounds.join("3.wav").exists());
    assert!(outside.exists());
    assert_eq!(saved(&backend).boards.len(), 1);
}

#[test]
fn an_empty_board_is_deleted_without_asking_and_the_last_one_stays() {
    let mut w = window(two_boards());
    ask_to_delete(&mut w, "Music");
    assert_eq!(boards(&w), ["Memes"]);
    right_click(&mut w, "Memes");
    assert!(shows(&w, "Rename"));
    assert!(!shows(&w, "Delete board"));
}

#[test]
fn a_new_board_can_be_renamed_and_moved() {
    let mut w = window(library(&["Air horn"]));
    click(&mut w, "+");
    w.get_by_label("Board name").type_text("Games");
    w.run_steps(2);
    press_key(&mut w, egui::Key::Enter);
    assert_eq!(boards(&w), ["My sounds", "Games"]);
    assert!(shows(&w, "Drag sound files here, or press Add sounds."));
    right_click(&mut w, "Games");
    click(&mut w, "Move left");
    assert_eq!(boards(&w), ["Games", "My sounds"]);
    right_click(&mut w, "Games");
    click(&mut w, "Move right");
    assert_eq!(boards(&w), ["My sounds", "Games"]);
    w.check_accessibility();
}

#[test]
fn a_name_is_dropped_by_escape_kept_when_empty_and_never_long() {
    let mut w = window(two_boards());
    let rename = |w: &mut Window, board: &str, text: &str| {
        right_click(w, board);
        click(w, "Rename");
        w.get_by_label("Board name").type_text(text);
        w.run_steps(2);
    };
    rename(&mut w, "Memes", "Other");
    press_key(&mut w, egui::Key::Escape);
    assert_eq!(boards(&w), ["Memes", "Music"]);
    rename(&mut w, "Memes", "   ");
    press_key(&mut w, egui::Key::Enter);
    assert_eq!(boards(&w), ["Memes", "Music"]);
    rename(&mut w, "Memes", "abcdefghijklmnopqrstuvwxyz0123456789");
    click(&mut w, "Music"); // clicking elsewhere keeps the name
    assert_eq!(boards(&w), ["abcdefghijklmnopqrstuvwx", "Music"]);
}

#[test]
fn a_new_sound_appears_on_the_open_board() {
    let backend = FakeBackend::new();
    let file = fixture(&backend, "tone.wav");
    let mut w = window_with(two_boards(), backend.clone());
    click(&mut w, "Music");
    drop_files(&mut w, std::slice::from_ref(&file));
    click(&mut w, "Memes"); // switching meanwhile doesn't change where it goes
    wait_until(&mut w, "the new pad", |w| names(w, 1) == ["tone"]);
    w.run_steps(2);
    assert!(shows(&w, "Added tone."));
    click(&mut w, "Music");
    assert!(shows(&w, "tone"));

    let pad = w.state().library.boards[1].pads[0].clone();
    assert!(backend.store().sounds_dir().join(&pad.file).is_file());
    assert!(backend.record().put.contains(&pad.id));
    assert_eq!(pad.color, PadColor::Lime, "the third pad, the third colour");
    assert!(file.is_file(), "the original stays");
}

#[test]
fn several_files_are_counted_down_and_take_the_colours_in_turn() {
    let backend = FakeBackend::new();
    let files: Vec<_> = (0..9)
        .map(|number| fixture(&backend, &format!("tone{number}.wav")))
        .collect();
    backend.record().let_through = Some(0);
    let mut w = window_with(empty(), backend.clone());
    drop_files(&mut w, &files);
    w.run_steps(2);
    assert!(shows(&w, "Adding 9 sounds."));
    backend.record().let_through = Some(3);
    wait_until(&mut w, "three pads", |w| names(w, 0).len() == 3);
    w.run_steps(2);
    assert!(shows(&w, "Adding 6 sounds."));
    backend.record().let_through = None;
    wait_until(&mut w, "nine pads", |w| names(w, 0).len() == 9);
    w.run_steps(2);
    assert!(w.query_by_label_contains("Adding").is_none());
    let pads = w.state().library.boards[0].pads.clone();
    assert_eq!(pads[0].color, PadColor::Tomato);
    assert_eq!(pads[7].color, PadColor::Sand);
    assert_eq!(pads[8].color, PadColor::Tomato);
    assert_eq!(pads[8].name, "tone8", "one after the other, in order");
}

#[test]
fn files_for_a_board_that_is_deleted_meanwhile_go_to_the_first_one() {
    let backend = FakeBackend::new();
    let files = [fixture(&backend, "one.wav"), fixture(&backend, "two.wav")];
    backend.record().let_through = Some(2); // the board's own two pads
    let mut w = window_with(two_boards(), backend.clone());
    click(&mut w, "Music");
    drop_files(&mut w, &files);
    ask_to_delete(&mut w, "Music");
    assert_eq!(boards(&w), ["Memes"]);
    backend.record().let_through = None;
    wait_until(&mut w, "both sounds", |w| names(w, 0).len() == 4);
    assert_eq!(names(&w, 0), ["Air horn", "Rimshot", "one", "two"]);
}

#[test]
fn an_import_thread_that_died_is_started_again() {
    let backend = FakeBackend::new();
    let files = [fixture(&backend, "one.wav"), fixture(&backend, "two.wav")];
    backend.record().let_through = Some(0);
    let mut w = window_with(empty(), backend.clone());
    // It dies while it reports the first file, and takes the second one with it.
    w.ctx.set_request_repaint_callback(|_| {
        assert_ne!(thread::current().name(), Some("import"), "made to die");
    });
    drop_files(&mut w, &files);
    // egui doesn't call this while a repaint is due already. So the thread is held with the first
    // sound until the window has drawn what was due.
    wait_until(&mut w, "the first sound", |w| {
        w.state().backend.record().put.len() == 1
    });
    w.run_steps(3);
    backend.record().let_through = None;
    wait_until(&mut w, "the first pad", |w| names(w, 0).len() == 1);
    thread::sleep(Duration::from_millis(200));
    w.ctx.set_request_repaint_callback(|_| {});
    w.run_steps(2);
    assert!(shows(&w, "Adding 1 sound."), "the second one is lost");

    drop_files(&mut w, &files[1..]);
    wait_until(&mut w, "the second pad", |w| names(w, 0) == ["one", "two"]);
    w.run_steps(2);
    assert!(w.query_by_label_contains("Adding").is_none());
}

/// When a new sound can't be loaded because of a panic, it isn't the file's fault. Then the app ends,
/// and in no time, so that nothing goes on half dead. So this runs in a program of its own.
#[test]
fn a_panic_that_isnt_the_files_fault_ends_the_app() {
    const THIS: &str = "a_panic_that_isnt_the_files_fault_ends_the_app";
    if env::var_os(THIS).is_none() {
        let mut program = Command::new(env::current_exe().unwrap());
        // It can't delete its files any more, so they are in here.
        let folder = tempfile::tempdir().unwrap();
        // If the last one didn't get through, this would start itself without end. So it isn't empty.
        let program = program.env("TMP", folder.path()).env(THIS, "1");
        let program = program.creation_flags(CREATE_NO_WINDOW.0);
        let output = program.args(["--exact", THIS]).output().unwrap();
        // `abort` has another one.
        assert_eq!(output.status.code(), Some(101));
        // So has a test that fails, but it says so.
        let words = String::from_utf8_lossy(&output.stdout);
        assert!(!words.contains("test result"), "{words}");
        return;
    }
    let backend = FakeBackend::new();
    let file = fixture(&backend, "tone.wav");
    let mut w = window_with(empty(), backend.clone());
    backend.record().panics = true;
    drop_files(&mut w, &[file]);
    thread::sleep(Duration::from_secs(20));
}

#[test]
fn a_bad_file_is_named_and_adds_nothing() {
    let backend = FakeBackend::new();
    let file = backend.folder().join("broken.wav");
    fs::write(&file, "this is no sound").unwrap();
    let mut w = window_with(empty(), backend.clone());
    drop_files(&mut w, &[file]);
    wait_until(&mut w, "a word about the file", |w| {
        w.query_by_label_contains("\"broken.wav\"").is_some()
    });
    assert!(names(&w, 0).is_empty());
    assert!(backend.record().put.is_empty());
}

#[test]
fn what_is_added_just_before_closing_is_saved() {
    let backend = FakeBackend::new();
    let file = fixture(&backend, "tone.wav");
    let mut w = window_with(empty(), backend.clone());
    drop_files(&mut w, std::slice::from_ref(&file));
    wait_until(&mut w, "the sound at the backend", |w| {
        !w.state().backend.record().put.is_empty()
    });
    thread::sleep(Duration::from_millis(100)); // for the answer to be on its way
    w.state_mut().close();
    assert_eq!(saved(&backend).boards[0].pads.len(), 1);
    drop_files(&mut w, &[file]);
    thread::sleep(Duration::from_millis(300));
    w.run_steps(2);
    assert_eq!(names(&w, 0).len(), 1, "nothing more once it is closing");
}

#[test]
fn hotkeys_cover_every_board() {
    let mut library = two_boards();
    library.boards[0].pads[0].hotkey = Some("F9".into());
    library.boards[1].pads.push(pad(3, "Chill"));
    library.boards[1].pads[0].hotkey = Some("control+Digit1".into());
    let w = window(library);
    let wanted = w.state().backend.record().hotkeys.clone();
    assert_eq!(wanted.len(), 1, "registered once, not at every frame");
    assert_eq!(
        wanted[0],
        [
            (HotkeyAction::StopAll, "F8".to_string()),
            (HotkeyAction::MuteMic, "F7".to_string()),
            (HotkeyAction::Pad(PadId(1)), "F9".to_string()),
            (HotkeyAction::Pad(PadId(3)), "control+Digit1".to_string()),
        ]
    );
}

#[test]
fn keys_that_dont_work_are_named() {
    for (key, problem, text) in [
        (
            "F9",
            HotkeyProblem::TakenByAnotherProgram,
            "Another program is using F9, so Air horn has no hotkey right now.",
        ),
        (
            "F12",
            HotkeyProblem::NotAllowed,
            "F12 can't be a hotkey, so Air horn has none right now.",
        ),
    ] {
        let backend = FakeBackend::new();
        backend.record().refused.insert(key.into(), problem);
        let mut library = library(&["Air horn"]);
        library.boards[0].pads[0].hotkey = Some(key.into());
        let w = window_with(library, backend);
        assert!(shows(&w, text), "{text}");
    }
    for (key, name) in [("F8", "Stop all"), ("F7", "Mute mic")] {
        let backend = FakeBackend::new();
        backend.taken_elsewhere(key);
        let w = window_with(empty(), backend);
        let text = format!("Another program is using {key}, so {name} has no hotkey right now.");
        assert!(shows(&w, &text), "{text}");
    }
}

#[test]
fn the_saved_levels_count_from_the_start() {
    let mut library = empty();
    let settings = &mut library.settings;
    (
        settings.mic_level,
        settings.soundboard_level,
        settings.friends_level,
    ) = (12, 34, 56);
    let w = window(library);
    let sliders = w.state().backend.record().sliders;
    assert_eq!(sliders[Slider::Mic as usize], 12);
    assert_eq!(sliders[Slider::Soundboard as usize], 34);
    assert_eq!(sliders[Slider::Friends as usize], 56);
}

#[test]
fn dragging_a_pad_changes_the_order() {
    let mut w = window(library(&["Air horn", "Rimshot", "Boing"]));
    let last = w.get_by_label("Boing").rect();
    drag(&mut w, "Air horn", last.center() + egui::vec2(30.0, 0.0));
    assert_eq!(names(&w, 0), ["Rimshot", "Boing", "Air horn"]);
    let first = w.get_by_label("Rimshot").rect();
    drag(&mut w, "Air horn", first.center() - egui::vec2(30.0, 0.0));
    assert_eq!(names(&w, 0), ["Air horn", "Rimshot", "Boing"]);
    // Outside the board nothing changes, and nothing plays.
    drag(&mut w, "Boing", egui::pos2(900.0, 300.0));
    assert_eq!(names(&w, 0), ["Air horn", "Rimshot", "Boing"]);
    assert_eq!(w.state().backend.pressed(), []);
}

#[test]
fn a_playing_pad_counts_down() {
    let mut w = window(library(&["Air horn"]));
    assert_eq!(time_of(&w, "Air horn"), "1.5 s");
    w.state().backend.record().playing = vec![Playing {
        pad: PadId(1),
        position: 0.5,
        seconds_left: 0.74,
    }];
    w.run_steps(2);
    assert_eq!(time_of(&w, "Air horn"), "0.7 s");
    w.state().backend.record().playing.clear();
    w.run_steps(2);
    assert_eq!(time_of(&w, "Air horn"), "1.5 s");
}

#[test]
fn a_damaged_settings_file_is_mentioned() {
    for (note, text) in [
        (
            LoadNote::UsedBackup,
            "Your settings file was damaged, so the last good copy was loaded.",
        ),
        (
            LoadNote::StartedFresh,
            "Your settings files were damaged, so this is a fresh start. The old files are \
             still in the Soundboard folder.",
        ),
    ] {
        let w = window_of(app(empty(), note, FakeBackend::new()), SIZE);
        assert!(shows(&w, text), "{text}");
    }
}

#[test]
fn a_pad_without_its_sound_says_so() {
    let backend = FakeBackend::new();
    backend.record().broken.insert(PadId(1), ClipError::Missing);
    backend.record().broken.insert(PadId(2), ClipError::Damaged);
    let mut w = window_with(library(&["Air horn", "Rimshot"]), backend.clone());
    wait_until(&mut w, "both sounds tried", |w| {
        time_of(w, "Rimshot") == "Can't be read"
    });
    assert_eq!(time_of(&w, "Air horn"), "File missing");
    click(&mut w, "Air horn");
    assert!(shows(&w, "The sound file of Air horn is missing."));
    assert_eq!(backend.pressed(), []);
}

#[test]
fn the_sounds_are_loaded_at_the_start_the_first_board_first() {
    let mut library = two_boards();
    library.boards[1].pads.push(pad(3, "Chill"));
    let mut w = window(library);
    wait_until(&mut w, "three sounds", |w| {
        w.state().backend.record().put.len() == 3
    });
    let put = w.state().backend.record().put.clone();
    assert_eq!(put, [PadId(1), PadId(2), PadId(3)]);
}

#[test]
fn the_slider_changes_the_volume_and_is_saved() {
    let backend = FakeBackend::new();
    let mut library = empty();
    library.settings.soundboard_level = 64;
    let mut w = window_with(library, backend.clone());
    assert_eq!(backend.record().sliders[Slider::Soundboard as usize], 64);
    assert!(shows(&w, "64%"));
    w.get_by_label("Soundboard volume").focus();
    w.run_steps(1);
    press_key(&mut w, egui::Key::ArrowUp);
    assert_eq!(backend.record().sliders[Slider::Soundboard as usize], 65);
    assert_eq!(w.state().library.settings.soundboard_level, 65);

    let top = w.get_by_label("Soundboard volume").rect().center_top();
    drag(&mut w, "Soundboard volume", top);
    assert_eq!(backend.record().sliders[Slider::Soundboard as usize], 100);
    thread::sleep(Duration::from_millis(600));
    w.run_steps(1);
    assert_eq!(saved(&backend).settings.soundboard_level, 100);
}

#[test]
fn a_change_is_saved_half_a_second_later() {
    let backend = FakeBackend::new();
    let mut w = window_with(two_boards(), backend.clone());
    ask_to_delete(&mut w, "Music");
    click(&mut w, "+");
    press_key(&mut w, egui::Key::Enter);
    thread::sleep(Duration::from_millis(600));
    w.run_steps(1);
    let names: Vec<_> = saved(&backend)
        .boards
        .iter()
        .map(|b| b.name.clone())
        .collect();
    assert_eq!(names, ["Memes", "New board"]);
}

#[test]
fn a_save_that_fails_is_said_and_tried_again_on_closing() {
    let backend = FakeBackend::new();
    // A folder where the new file should go.
    let in_the_way = backend.folder().join("data/library.json.tmp");
    let mut w = window_with(empty(), backend.clone());
    fs::create_dir_all(&in_the_way).unwrap();
    click(&mut w, "+");
    press_key(&mut w, egui::Key::Enter);
    thread::sleep(Duration::from_millis(600));
    w.run_steps(2);
    assert!(shows(
        &w,
        "Your changes couldn't be saved. Is the disk full?"
    ));
    fs::remove_dir(&in_the_way).unwrap();
    w.state_mut().close();
    assert_eq!(saved(&backend).boards.len(), 2);
}

#[test]
fn stop_all_stops_and_the_status_line_is_shown() {
    let backend = FakeBackend::new();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Stop all");
    assert_eq!(backend.record().stopped, 1);
    assert!(shows(&w, "Discord hears your voice and sounds."));
    let mut record = backend.record();
    record.facts.listening = Listening::NotYet;
    record.facts.numpad_keys_dead = true;
    drop(record);
    w.run_steps(2);
    assert!(shows(&w, NOT_YET));
    assert!(shows(
        &w,
        "Num Lock is off, so your numpad hotkeys won't work."
    ));
}

// ---- who is listening ----

#[test]
fn the_first_app_that_listens_is_remembered() {
    let backend = a_pc();
    backend.record().facts.listening = Listening::NotYet;
    let mut w = window_with(empty(), backend.clone());
    w.state_mut().close();
    assert!(!saved(&backend).settings.app_has_listened);

    let mut w = window_with(empty(), backend.clone());
    backend.record().facts.listening = by(&["Discord"]);
    w.run_steps(2);
    // It stays so.
    backend.record().facts.listening = Listening::NotYet;
    w.run_steps(2);
    w.state_mut().close();
    assert!(saved(&backend).settings.app_has_listened);

    // Also when the window has drawn nothing since, as while it's minimized.
    let backend = a_pc();
    backend.record().facts.listening = Listening::NotYet;
    let mut w = window_with(empty(), backend.clone());
    backend.record().facts.listening = Listening::Nobody;
    w.state_mut().close();
    assert!(saved(&backend).settings.app_has_listened);
}

#[test]
fn the_last_real_mic_is_remembered() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    backend.record().devices.last_real_mic = Some("headset".into());
    w.run_steps(2);
    // None never takes its place.
    backend.record().devices.last_real_mic = None;
    w.run_steps(2);
    w.state_mut().close();
    let settings = saved(&backend).settings;
    assert_eq!(settings.last_real_mic.as_deref(), Some("headset"));

    let mut w = window_with(saved(&backend), backend.clone());
    backend.record().devices.last_real_mic = Some("mic".into());
    w.state_mut().close();
    let settings = saved(&backend).settings;
    assert_eq!(settings.last_real_mic.as_deref(), Some("mic"));
}

#[test]
fn a_mute_is_remembered_until_an_ordinary_start() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    backend.record().muted = true; // by its hotkey
    w.run_steps(2);
    w.state_mut().close();
    assert!(saved(&backend).settings.muted);

    // That one is unmuted, and what is saved follows.
    backend.record().muted = false;
    let mut w = window_with(saved(&backend), backend.clone());
    assert!(!backend.record().muted);
    w.state_mut().close();
    assert!(!saved(&backend).settings.muted);
}

/// As long as an app's name can be.
const LONG_APP: &str = "Some Very Long Voice Chat Application 40";

#[test]
fn a_long_app_name_stays_clear_of_the_warning() {
    assert_eq!(LONG_APP.chars().count(), 40);
    let device = "Headphones (WH-1000XM5 Stereo)";
    let other_output = format!(
        "Your stream may be recording a different device than {device}, so viewers could miss \
         the sounds."
    );
    let into_cable = "Windows plays into the cable, so friends hear everything on this PC. Pick \
                      your headphones in Windows' sound settings.";
    let hears = format!("{LONG_APP} hears your voice and sounds.");
    let still_hears = format!("Your mic is muted for friends. {LONG_APP} still hears your sounds.");
    for (muted, windows_plays_into_cable) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let backend = FakeBackend::new();
        backend.record().facts.listening = by(&[LONG_APP]);
        backend.record().facts.other_output = Some(device.into());
        backend.record().facts.windows_plays_into_cable = windows_plays_into_cable;
        backend.record().muted = muted;
        let app = app(empty(), LoadNote::Fine, backend);
        let w = window_of(app, [720.0, 420.0]);
        let line = if muted { &still_hears } else { &hears };
        let warning = match windows_plays_into_cable {
            true => into_cable,
            false => &other_output,
        };
        let [line, warning] = [line, warning].map(|label| w.get_by_label(label).rect());
        assert!(line.right() < warning.left(), "{line:?} {warning:?}");
        assert!(warning.right() <= MARGIN + 720.0);
        assert!(line.bottom().max(warning.bottom()) <= MARGIN + 420.0);
    }
}

const NOT_YET: &str = "Pick CABLE Output as the mic in Discord or your game.";

#[test]
fn the_lines_button_stays_clear_of_a_long_warning() {
    let backend = FakeBackend::new();
    // The longest that can be in the line with a button, in the smallest window.
    let device = "Headphones (WH-1000XM5 Stereo)";
    backend.record().facts.listening = Listening::NotYet;
    backend.record().facts.other_output = Some(device.into());
    let app = app(empty(), LoadNote::Fine, backend.clone());
    let mut w = window_of(app, [720.0, 420.0]);
    let warning = format!(
        "Your stream may be recording a different device than {device}, so viewers could miss \
         the sounds."
    );
    let in_order = [NOT_YET, "Set up", &warning].map(|label| w.get_by_label(label).rect());
    for pair in in_order.windows(2) {
        assert!(pair[0].right() < pair[1].left(), "{pair:?}");
    }
    assert!(in_order[2].right() <= MARGIN + 720.0);
    assert!(in_order.iter().all(|rect| rect.bottom() <= MARGIN + 420.0));
    w.check_accessibility();

    click(&mut w, "Set up");
    assert!(shows(&w, APPS_HEADING));
}

#[test]
fn the_line_follows_who_is_listening() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    let mut says = |listening: Listening, text: &str| {
        backend.record().facts.listening = listening;
        w.run_steps(2);
        assert!(shows(&w, text), "{text}");
        assert!(line_button(&w, "Set up").is_some() == (text == NOT_YET));
    };
    says(Listening::NotYet, NOT_YET);
    says(Listening::Nobody, "Ready. No app is listening right now.");
    says(
        by(&["Discord", "PUBG"]),
        "Discord and PUBG hear your voice and sounds.",
    );
}

#[test]
fn a_mute_from_a_game_shows_by_itself() {
    let backend = FakeBackend::new();
    let mut w = window_with(two_boards(), backend.clone());
    w.run_steps(10); // so that nothing moves any more
    let window = &w.output().viewport_output[&egui::ViewportId::ROOT];
    assert!(window.repaint_delay < Duration::from_secs(1));
    backend.record().muted = true; // by its hotkey, so the window gets no input
    w.run_steps(1);
    let muted = "Your mic is muted for friends. Discord still hears your sounds.";
    assert!(shows(&w, muted));
}

#[test]
fn it_still_fits_at_the_smallest_size() {
    let many: Vec<String> = (1..=30).map(|number| format!("Sound {number}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let app = app(library(&many), LoadNote::Fine, FakeBackend::new());
    let w = window_of(app, [720.0, 420.0]);
    for label in ["Add sounds", "Search sounds", "Stop all", "Sound 1"] {
        let rect = w.get_by_label(label).rect();
        assert!(
            rect.right() <= MARGIN + 720.0 && rect.bottom() <= MARGIN + 420.0,
            "{label}: {rect}"
        );
    }
    // A pad is never narrower than this.
    assert!(w.get_by_label("Sound 1").rect().width() >= 142.0);
    w.check_accessibility();
}

#[test]
fn the_look_is_there_also_when_eframe_calls_logic_first() {
    // `eframe::App::logic`, which ticks, comes before `ui` at every frame.
    let app = app(empty(), LoadNote::Fine, FakeBackend::new());
    let mut w = egui_kittest::Harness::builder().build_ui_state(
        |ui, app: &mut soundboard::app::App<FakeBackend>| {
            app.tick(ui.ctx());
            app.draw(ui);
        },
        app,
    );
    w.run_steps(2);
    let case = egui::Color32::from_rgb(0x1C, 0x1F, 0x1E);
    assert_eq!(w.ctx.global_style().visuals.panel_fill, case);
}

#[test]
fn a_name_being_typed_is_kept_when_the_window_closes() {
    let backend = FakeBackend::new();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "+");
    w.get_by_label("Board name").type_text("Games");
    w.run_steps(2);
    w.state_mut().close();
    assert_eq!(saved(&backend).boards[1].name, "Games");
}

/// Boards called "Board number 1", "Board number 2" and so on.
fn many_boards(count: usize) -> Library {
    let mut library = empty();
    library.boards[0].name = "Board number 1".into();
    for number in 2..=count {
        library.add_board(&format!("Board number {number}"));
    }
    library
}

/// One notch of the wheel towards the user, with the mouse at this place.
fn wheel_at(window: &mut Window, at: egui::Pos2) {
    window.hover_at(at);
    window.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta: egui::vec2(0.0, -1.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    window.run_steps(1);
}

/// All of the widget is where the tabs are: left of the search box, and left of `+`.
fn in_sight(window: &Window, label: &str) -> bool {
    let rect = window.get_by_label(label).rect();
    // The box begins 31 px before its text.
    let search = window.get_by_label("Search sounds").rect().left() - 31.0;
    let plus = window.get_by_label("+").rect();
    let edge = if label == "+" {
        search
    } else {
        plus.left().min(search)
    };
    rect.left() >= MARGIN && rect.right() <= edge
}

fn smallest(library: Library) -> Window {
    let app = app(library, LoadNote::Fine, FakeBackend::new());
    window_of(app, [720.0, 420.0])
}

#[test]
fn the_wheel_over_the_tabs_reaches_the_last_board() {
    let mut library = many_boards(20);
    library.boards[19].pads.push(pad(1, "In the last"));
    let mut w = window(library);
    assert!(!in_sight(&w, "Board number 20"));
    let over_the_tabs = w.get_by_label("Board number 2").rect().center();
    for _ in 0..60 {
        wheel_at(&mut w, over_the_tabs);
    }
    w.run_steps(4);
    assert!(in_sight(&w, "Board number 20"));
    click(&mut w, "Board number 20");
    assert!(shows(&w, "In the last"));
}

#[test]
fn a_new_board_is_in_reach_with_many_boards_and_its_tab_shows_at_once() {
    let mut w = smallest(many_boards(20));
    assert!(in_sight(&w, "+"), "{}", w.get_by_label("+").rect());
    click(&mut w, "+");
    assert_eq!(boards(&w).len(), 21);
    w.run_steps(2);
    assert!(in_sight(&w, "Board name"));
    press_key(&mut w, egui::Key::Enter);
    w.run_steps(2);
    assert!(in_sight(&w, "New board"));
    assert!(in_sight(&w, "+"));
}

#[test]
fn the_open_boards_tab_is_brought_into_view() {
    let mut w = smallest(many_boards(20));
    // The first one that is cut off, and a click on the half of it that shows.
    let cut = (1..=20)
        .map(|number| format!("Board number {number}"))
        .find(|name| !in_sight(&w, name))
        .unwrap();
    let rect = w.get_by_label(&cut).rect();
    // Where the tabs end: `+` comes right after them.
    let edge = w.get_by_label("+").rect().left() - 2.0;
    assert!(rect.left() < edge, "no tab is half in sight: {rect}");
    let at = egui::pos2((rect.left() + edge) / 2.0, rect.center().y);
    w.drag_at(at);
    w.run_steps(1);
    w.drop_at(at);
    w.run_steps(3);
    assert!(in_sight(&w, &cut), "{cut}");
    // Moving the open board takes the view with it.
    for _ in 0..3 {
        right_click(&mut w, &cut);
        click(&mut w, "Move right");
        w.run_steps(2);
        assert!(in_sight(&w, &cut), "{cut} after moving");
    }
    // A new window starts at the first tab again.
    let w = window_of(close(w), [720.0, 420.0]);
    assert!(in_sight(&w, &cut), "{cut} in a new window");
}

// Pad settings.

/// High enough for all of a pad's settings, so that nothing has to be scrolled.
const TALL: [f32; 2] = [960.0, 1_000.0];

fn tall(library: Library, backend: &FakeBackend) -> Window {
    window_of(app(library, LoadNote::Fine, backend.clone()), TALL)
}

/// "Air horn" on Num 4, "Boing" on F9 and "Rimshot" without a hotkey.
fn with_hotkeys() -> Library {
    let mut library = library(&["Air horn", "Boing", "Rimshot"]);
    library.boards[0].pads[0].hotkey = Some("Numpad4".into());
    library.boards[0].pads[1].hotkey = Some("F9".into());
    library
}

fn open_settings(window: &mut Window, pad: &str) {
    right_click(window, pad);
}

fn panel_is_open(window: &Window) -> bool {
    shows(window, "Done")
}

fn the_pad(window: &Window, id: u64) -> Pad {
    window.state().library.pad(PadId(id)).unwrap().clone()
}

fn hotkey_of<'a>(window: &'a Window, name: &str) -> Option<&'a str> {
    let boards = &window.state().library.boards;
    let mut pads = boards.iter().flat_map(|board| &board.pads);
    pads.find(|pad| pad.name == name).unwrap().hotkey.as_deref()
}

/// What a field shows.
fn value_of(window: &Window, label: &str) -> String {
    window
        .get_by_label(label)
        .accesskit_node()
        .value()
        .unwrap_or_default()
}

/// Opens Boing's settings, asks for a key and lets the fake catch one.
fn pick_hotkey(window: &mut Window, captured: Captured) {
    open_settings(window, "Boing");
    click(window, "Hotkey");
    window.state().backend.answer(captured);
    window.run_steps(2);
}

fn last_hotkeys(backend: &FakeBackend) -> Vec<(HotkeyAction, String)> {
    backend.record().hotkeys.last().unwrap().clone()
}

/// The last of the widgets with this label: in an open list, that is the one in the list.
fn click_in_list(window: &mut Window, label: &str) {
    let lowest = window
        .get_all_by_label(label)
        .max_by(|a, b| a.rect().top().total_cmp(&b.rect().top()))
        .unwrap();
    lowest.click();
    window.run_steps(2);
}

/// Past the moment after a capture in which the keyboard is still ignored.
fn wait_for_the_keyboard(window: &mut Window) {
    thread::sleep(Duration::from_millis(300));
    window.run_steps(2);
}

#[test]
fn the_pencil_and_a_right_click_open_the_settings_and_done_and_escape_close_them() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    assert!(!panel_is_open(&w));
    w.get_by_label("Air horn").hover();
    w.run_steps(2);
    click(&mut w, "Edit Air horn");
    assert!(panel_is_open(&w));
    assert_eq!(value_of(&w, "Name"), "Air horn");
    assert!(!shows(&w, "Stop all"), "they replace the levels");
    assert_eq!(backend.pressed(), []);
    assert!(shows(
        &w,
        "Friends don't hear a preview. Viewers do if you're live."
    ));
    assert!(!shows(&w, GAME_HINT));
    w.check_accessibility();

    // Another pad's pencil switches to that pad.
    click(&mut w, "Edit Boing");
    assert_eq!(value_of(&w, "Name"), "Boing");
    assert_eq!(value_of(&w, "Hotkey"), "F9");
    click(&mut w, "Done");
    assert!(!panel_is_open(&w) && shows(&w, "Stop all"));

    open_settings(&mut w, "Rimshot");
    assert_eq!(value_of(&w, "Hotkey"), "None");
    press_key(&mut w, egui::Key::Escape);
    assert!(!panel_is_open(&w));
    assert_eq!(backend.pressed(), []);
}

#[test]
fn escape_closes_an_open_list_before_the_settings() {
    let backend = FakeBackend::new();
    let mut w = tall(library(&["Air horn"]), &backend);
    open_settings(&mut w, "Air horn");
    click(&mut w, "Press again");
    assert!(shows(&w, "Overlap"));
    press_key(&mut w, egui::Key::Escape);
    assert!(!shows(&w, "Overlap") && panel_is_open(&w));
    press_key(&mut w, egui::Key::Escape);
    assert!(!panel_is_open(&w));
}

#[test]
fn every_change_counts_at_once_and_is_saved() {
    let backend = FakeBackend::new();
    let mut library = two_boards();
    library.boards[1].pads.push(pad(3, "Chill"));
    let mut w = tall(library, &backend);
    open_settings(&mut w, "Air horn");

    for color in [
        "Tomato", "Amber", "Lime", "Mint", "Sky", "Iris", "Rose", "Sand",
    ] {
        assert!(shows(&w, color), "{color}");
    }
    click(&mut w, "Iris");
    assert_eq!(the_pad(&w, 1).color, PadColor::Iris);

    w.get_by_label("Volume").focus();
    w.run_steps(1);
    press_key(&mut w, egui::Key::ArrowRight);
    assert_eq!(the_pad(&w, 1).volume, 81);
    let left = w.get_by_label("Volume").rect().left_center();
    drag(&mut w, "Volume", left - egui::vec2(50.0, 0.0));
    assert_eq!(the_pad(&w, 1).volume, 10);

    click(&mut w, "Press again");
    click_in_list(&mut w, "Overlap");
    assert_eq!(the_pad(&w, 1).press_again, PressAgain::Overlap);
    click(&mut w, "Loop");
    assert!(the_pad(&w, 1).looped);

    click(&mut w, "Board");
    click_in_list(&mut w, "Music");
    assert_eq!(names(&w, 0), ["Rimshot"]);
    assert_eq!(names(&w, 1), ["Chill", "Air horn"]);
    assert!(panel_is_open(&w));

    // The last form that the backend got is the pad as it is now.
    let now = the_pad(&w, 1);
    wait_until(&mut w, "the new form at the backend", |w| {
        w.state().backend.record().forms.last() == Some(&now)
    });
    w.state_mut().close();
    assert_eq!(saved(&backend).pad(PadId(1)), Some(&now));
}

#[test]
fn an_empty_name_keeps_the_old_one() {
    let backend = FakeBackend::new();
    let mut w = tall(library(&["Air horn", "Boing"]), &backend);
    open_settings(&mut w, "Air horn");
    w.get_by_label("Name").focus();
    w.run_steps(1);
    let select_all = |w: &mut Window| {
        w.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        w.run_steps(1);
    };
    select_all(&mut w);
    press_key(&mut w, egui::Key::Backspace);
    assert_eq!(the_pad(&w, 1).name, "Air horn");
    assert_eq!(value_of(&w, "Name"), "");
    // Also when it is emptied letter by letter.
    w.get_by_label("Name").type_text("Hi");
    w.run_steps(2);
    assert_eq!(the_pad(&w, 1).name, "Hi", "at once");
    press_key(&mut w, egui::Key::Backspace);
    press_key(&mut w, egui::Key::Backspace);
    assert_eq!(the_pad(&w, 1).name, "Air horn");

    w.get_by_label("Name")
        .type_text("abcdefghijklmnopqrstuvwxyz0123456789");
    w.run_steps(2);
    assert_eq!(the_pad(&w, 1).name, "abcdefghijklmnopqrstuvwx");
    click(&mut w, "Edit Boing");
    assert_eq!(value_of(&w, "Name"), "Boing");
    assert_eq!(the_pad(&w, 2).name, "Boing");
}

#[test]
fn a_taken_hotkey_keeps_the_old_one() {
    // Air horn has Numpad4, Boing has F9
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    pick_hotkey(&mut w, Captured::Key("Numpad4".into()));
    assert!(
        w.query_by_label("Num 4 already belongs to Air horn.")
            .is_some()
    );
    w.state().backend.taken_elsewhere("F10");
    pick_hotkey(&mut w, Captured::Key("F10".into()));
    assert!(
        w.query_by_label("Another program is using F10. The hotkey is still F9.")
            .is_some()
    );
    pick_hotkey(&mut w, Captured::NotAllowed);
    assert!(w.query_by_label("Use an F-key, a numpad key with Num Lock on, or a combination with Ctrl or Alt. Then typing never sets off a sound.").is_some());
    assert_eq!(hotkey_of(&w, "Boing"), Some("F9"));
    // The old list is back.
    assert!(last_hotkeys(&backend).contains(&(HotkeyAction::Pad(PadId(2)), "F9".into())));

    open_settings(&mut w, "Rimshot");
    assert!(
        w.query_by_label_contains("Then typing never").is_none(),
        "gone with the pad it was about"
    );
    click(&mut w, "Hotkey");
    backend.answer(Captured::Key("F10".into()));
    w.run_steps(2);
    assert!(shows(
        &w,
        "Another program is using F10. This sound has no hotkey yet."
    ));
    assert_eq!(hotkey_of(&w, "Rimshot"), None);
    for (key, text) in [
        ("F7", "F7 already belongs to Mute mic."),
        ("F8", "F8 already belongs to Stop all."),
    ] {
        click(&mut w, "Hotkey");
        backend.answer(Captured::Key(key.into()));
        w.run_steps(2);
        assert!(shows(&w, text), "{text}");
    }
    // The next try takes the text away.
    click(&mut w, "Hotkey");
    assert!(!shows(&w, "F8 already belongs to Stop all."));
}

#[test]
fn a_free_key_becomes_the_hotkey_and_clear_takes_it_away() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    open_settings(&mut w, "Boing");
    click(&mut w, "Hotkey");
    assert_eq!(value_of(&w, "Hotkey"), "Press a key");
    let before = backend.record().hotkeys.len();
    w.run_steps(3);
    assert_eq!(
        backend.record().hotkeys.len(),
        before,
        "registering would end the capture"
    );
    backend.answer(Captured::Key("control+Digit1".into()));
    w.run_steps(2);
    assert_eq!(hotkey_of(&w, "Boing"), Some("control+Digit1"));
    assert_eq!(value_of(&w, "Hotkey"), "Ctrl+1");
    assert!(
        last_hotkeys(&backend).contains(&(HotkeyAction::Pad(PadId(2)), "control+Digit1".into()))
    );

    // The hotkeys paused, so every answer registers them again, the same ones too.
    for captured in [
        Captured::Cancelled,
        Captured::NotAllowed,
        Captured::Key("control+Digit1".into()),
    ] {
        let before = backend.record().hotkeys.len();
        pick_hotkey(&mut w, captured.clone());
        assert!(backend.record().hotkeys.len() > before, "{captured:?}");
        assert_eq!(hotkey_of(&w, "Boing"), Some("control+Digit1"));
        assert!(w.query_by_label_contains("already belongs").is_none());
    }

    click(&mut w, "Clear");
    assert_eq!(hotkey_of(&w, "Boing"), None);
    assert_eq!(value_of(&w, "Hotkey"), "None");
    assert_eq!(
        last_hotkeys(&backend).len(),
        3,
        "Stop all, Mute mic and Air horn"
    );
    w.state_mut().close();
    assert_eq!(saved(&backend).pad(PadId(2)).unwrap().hotkey, None);
}

#[test]
fn the_keyboard_is_ignored_during_a_capture_and_until_the_key_is_let_go() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    open_settings(&mut w, "Boing");
    w.get_by_label("Hotkey").focus();
    w.run_steps(1);
    press_key(&mut w, egui::Key::Enter);
    assert_eq!(backend.record().captures, 1);
    // The window sees the key before the answer.
    press_key(&mut w, egui::Key::Escape);
    press_key(&mut w, egui::Key::Enter);
    press_key(&mut w, egui::Key::Space);
    assert!(panel_is_open(&w));
    assert_eq!(backend.record().captures, 1);
    backend.answer(Captured::Cancelled);
    w.run_steps(1);
    // And after it.
    press_key(&mut w, egui::Key::Escape);
    assert!(panel_is_open(&w));

    // Held for longer, it stays ignored until it is let go.
    wait_for_the_keyboard(&mut w);
    click(&mut w, "Hotkey");
    w.key_down(egui::Key::Escape);
    w.run_steps(1);
    backend.answer(Captured::Cancelled);
    wait_for_the_keyboard(&mut w);
    assert!(panel_is_open(&w));
    w.key_up(egui::Key::Escape);
    wait_for_the_keyboard(&mut w);
    press_key(&mut w, egui::Key::Escape);
    assert!(!panel_is_open(&w));
}

#[test]
fn a_capture_that_is_left_behind_gives_the_hotkeys_back() {
    for way in ["Done", "Edit Air horn", "Delete"] {
        let backend = FakeBackend::new();
        let mut w = tall(with_hotkeys(), &backend);
        open_settings(&mut w, "Boing");
        click(&mut w, "Hotkey");
        let before = backend.record().hotkeys.len();
        click(&mut w, way);
        assert!(backend.record().hotkeys.len() > before, "{way}");
    }
    // Deleting its board is one more way.
    let backend = FakeBackend::new();
    let mut library = two_boards();
    library.boards[1].pads.push(pad(3, "Chill"));
    let mut w = tall(library, &backend);
    click(&mut w, "Music");
    open_settings(&mut w, "Chill");
    click(&mut w, "Hotkey");
    let before = backend.record().hotkeys.len();
    ask_to_delete(&mut w, "Music");
    // The question's button: the settings have one of the same name, further right.
    w.get_all_by_label("Delete")
        .min_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
        .unwrap()
        .click();
    w.run_steps(2);
    assert!(!panel_is_open(&w));
    assert!(backend.record().hotkeys.len() > before);
}

#[test]
fn a_deleted_pad_stops_and_can_come_back() {
    let backend = FakeBackend::new();
    let file = backend.store().sounds_dir().join("1.wav");
    fs::write(&file, "a copy").unwrap();
    let mut w = tall(library(&["Air horn", "Rimshot"]), &backend);
    open_settings(&mut w, "Air horn");
    click(&mut w, "Delete");
    assert!(!panel_is_open(&w));
    assert_eq!(names(&w, 0), ["Rimshot"]);
    assert_eq!(backend.record().removed, [PadId(1)]);
    assert!(shows(&w, "Deleted Air horn."));
    assert!(file.exists());

    let before = backend.record().put.len();
    click(&mut w, "Undo");
    assert_eq!(names(&w, 0), ["Air horn", "Rimshot"]);
    assert!(!shows(&w, "Deleted Air horn."));
    wait_until(&mut w, "the pad at the backend again", |w| {
        w.state().backend.record().put[before..].contains(&PadId(1))
    });
    assert!(file.exists());
}

#[test]
fn a_deleted_pads_file_goes_after_ten_seconds_and_not_before() {
    let backend = FakeBackend::new();
    let sounds = backend.store().sounds_dir();
    for name in ["1.wav", "2.wav"] {
        fs::write(sounds.join(name), "a copy").unwrap();
    }
    let mut w = tall(library(&["Air horn", "Rimshot"]), &backend);
    for pad in ["Air horn", "Rimshot"] {
        open_settings(&mut w, pad);
        click(&mut w, "Delete");
    }
    // The newer one takes the notice's place.
    assert!(shows(&w, "Deleted Rimshot.") && !shows(&w, "Deleted Air horn."));
    thread::sleep(Duration::from_millis(9_000));
    w.run_steps(2);
    assert!(shows(&w, "Deleted Rimshot.") && shows(&w, "Undo"));
    assert!(sounds.join("1.wav").exists() && sounds.join("2.wav").exists());
    thread::sleep(Duration::from_millis(1_500));
    w.run_steps(2);
    assert!(!shows(&w, "Deleted Rimshot.") && !shows(&w, "Undo"));
    assert!(!sounds.join("1.wav").exists() && !sounds.join("2.wav").exists());
}

#[test]
fn a_deleted_pads_file_goes_when_the_app_closes_after_the_engine() {
    let backend = FakeBackend::new();
    let sounds = backend.store().sounds_dir();
    let outside = backend.folder().join("original.wav");
    fs::write(&outside, "the user's").unwrap();
    fs::write(sounds.join("1.wav"), "a copy").unwrap();
    let mut library = library(&["Air horn", "Rimshot"]);
    library.boards[0].pads[1].file = outside.display().to_string();
    let mut w = tall(library, &backend);
    for pad in ["Air horn", "Rimshot"] {
        open_settings(&mut w, pad);
        click(&mut w, "Delete");
    }
    w.state_mut().close();
    assert!(
        sounds.join("1.wav").exists(),
        "the engine may still read it"
    );
    assert!(saved(&backend).boards[0].pads.is_empty());
    w.state_mut().delete_leftovers();
    assert!(!sounds.join("1.wav").exists());
    assert!(outside.exists(), "nothing outside its folder");
}

#[test]
fn trims_stay_at_least_50_ms_apart() {
    let backend = FakeBackend::new();
    let mut w = tall(library(&["Air horn"]), &backend);
    open_settings(&mut w, "Air horn");
    let trim = |w: &Window| {
        let pad = the_pad(w, 1);
        (pad.start, pad.end)
    };
    let left = w.get_by_label("Start").rect().center();
    let right = w.get_by_label("End").rect().center();
    drag(&mut w, "End", left - egui::vec2(40.0, 0.0));
    assert_eq!(trim(&w), (0, 2_400));
    drag(&mut w, "End", right);
    assert_eq!(trim(&w), (0, 72_000));
    drag(&mut w, "Start", right + egui::vec2(40.0, 0.0));
    assert_eq!(trim(&w), (69_600, 72_000));
    drag(&mut w, "Start", left);
    assert_eq!(trim(&w), (0, 72_000));

    // The arrow keys move the handle that has the focus by 10 ms.
    w.get_by_label("Start").focus();
    w.run_steps(1);
    press_key(&mut w, egui::Key::ArrowRight);
    press_key(&mut w, egui::Key::ArrowRight);
    assert_eq!(trim(&w), (960, 72_000));
    press_key(&mut w, egui::Key::ArrowLeft);
    w.get_by_label("End").focus();
    w.run_steps(1);
    press_key(&mut w, egui::Key::ArrowLeft);
    assert_eq!(trim(&w), (480, 71_520));
    assert_eq!(time_of(&w, "Air horn"), "1.5 s");
    drag(&mut w, "End", left);
    assert_eq!(time_of(&w, "Air horn"), "0.1 s", "the trimmed length");
}

#[test]
fn a_preview_can_be_stopped_and_ends_with_the_panel() {
    let backend = FakeBackend::new();
    let mut library = library(&["Air horn", "Boing"]);
    library.boards[0].pads[0].looped = true;
    let mut w = tall(library, &backend);
    open_settings(&mut w, "Air horn");
    click(&mut w, "Preview");
    assert_eq!(backend.record().previewed, [PadId(1)]);
    assert_eq!(backend.pressed(), []);
    click(&mut w, "Stop preview");
    assert_eq!(backend.record().silenced, [PadId(1)]);
    assert!(shows(&w, "Preview"));

    for leave in ["Done", "Edit Boing", "Delete"] {
        open_settings(&mut w, "Air horn");
        click(&mut w, "Preview");
        let stops = |backend: &FakeBackend| {
            let record = backend.record();
            record.silenced.len() + record.removed.len()
        };
        let before = stops(&backend);
        click(&mut w, leave);
        let after = stops(&backend);
        assert!(after > before, "{leave}");
        backend.record().preview = None;
    }

    // One that is over by itself leaves the button as it was.
    open_settings(&mut w, "Boing");
    click(&mut w, "Preview");
    w.run_steps(2);
    assert!(shows(&w, "Stop preview"));
    backend.record().preview = None;
    w.run_steps(2);
    assert!(shows(&w, "Preview"));
    click(&mut w, "Done");
}

#[test]
fn the_panel_follows_its_preview_and_not_a_press() {
    let backend = FakeBackend::new();
    let mut w = tall(library(&["Air horn", "Boing"]), &backend);
    let plays = |id| Playing {
        pad: PadId(id),
        position: 0.5,
        seconds_left: 1.0,
    };
    open_settings(&mut w, "Air horn");
    backend.record().playing = vec![plays(1)];
    w.run_steps(2);
    assert!(shows(&w, "Preview"), "a press isn't one");
    click(&mut w, "Preview");
    assert!(shows(&w, "Stop preview"));
    // A press ends the preview, and its sound goes on.
    backend.record().preview = None;
    w.run_steps(2);
    assert!(shows(&w, "Preview") && !shows(&w, "Stop preview"));
    // And the end of the press doesn't end the preview.
    click(&mut w, "Preview");
    backend.record().playing.clear();
    w.run_steps(2);
    assert!(shows(&w, "Stop preview"));
    // Nor is it another pad's.
    backend.record().preview = Some(PadId(2));
    w.run_steps(2);
    assert!(!shows(&w, "Stop preview"));
}

#[test]
fn a_pad_with_a_missing_file_can_be_repaired() {
    let backend = FakeBackend::new();
    backend.record().broken.insert(PadId(1), ClipError::Missing);
    let mut library = library(&["Air horn"]);
    let pad = &mut library.boards[0].pads[0];
    pad.color = PadColor::Rose;
    pad.hotkey = Some("F9".into());
    pad.volume = 40;
    pad.press_again = PressAgain::Stop;
    pad.looped = true;
    (pad.start, pad.end) = (24_000, 48_000);
    let old = pad.clone();
    let mut w = tall(library, &backend);
    wait_until(&mut w, "the sound tried", |w| {
        time_of(w, "Air horn") == "File missing"
    });
    open_settings(&mut w, "Air horn");
    assert!(shows(&w, "Choose a file"));
    click(&mut w, "Preview");
    assert!(shows(&w, "The sound file of Air horn is missing."));
    assert_eq!(backend.record().previewed, []);

    backend.record().broken.clear();
    let file = fixture(&backend, "new.wav");
    w.state_mut().replace_file(PadId(1), file);
    wait_until(&mut w, "the new sound", |w| {
        time_of(w, "Air horn") != "File missing"
    });
    let new = the_pad(&w, 1);
    assert_eq!(
        (new.name.as_str(), new.color, new.hotkey.as_deref()),
        ("Air horn", PadColor::Rose, Some("F9"))
    );
    assert_eq!(
        (new.volume, new.press_again, new.looped),
        (40, PressAgain::Stop, true)
    );
    assert_eq!((new.start, new.end), (0, new.frames));
    assert_ne!(new.frames, old.frames);
    assert_ne!(new.wave, old.wave);
    assert_ne!(new.file, old.file);
    assert!(backend.store().sounds_dir().join(&new.file).is_file());
    assert!(!shows(&w, "Choose a file"));
    assert_eq!(names(&w, 0).len(), 1);
}

#[test]
fn a_new_file_for_a_pad_that_is_gone_is_not_kept() {
    let backend = FakeBackend::new();
    let mut w = tall(library(&["Air horn"]), &backend);
    let file = fixture(&backend, "new.wav");
    let other = fixture(&backend, "other.wav");
    w.state_mut().replace_file(PadId(1), file);
    w.state_mut().library.remove_pad(PadId(1));
    // The files are read one after the other, so by the time this one is a pad, the first one
    // has been read and reported.
    drop_files(&mut w, &[other]);
    wait_until(&mut w, "the other sound", |w| names(w, 0) == ["other"]);
    let sounds = backend.store().sounds_dir();
    let kept = w.state().library.boards[0].pads[0].file.clone();
    wait_until(&mut w, "no copy but the pad's", |_| {
        let files = fs::read_dir(&sounds).unwrap();
        let files: Vec<_> = files.map(|file| file.unwrap().file_name()).collect();
        files == [kept.as_str()]
    });
}

#[test]
fn a_pad_deleted_while_its_sound_is_read_is_taken_back_from_the_backend() {
    let backend = FakeBackend::new();
    backend.record().let_through = Some(0);
    let mut w = tall(library(&["Air horn"]), &backend);
    wait_until(&mut w, "the call", |w| {
        w.state().backend.record().put.len() == 1
    });
    open_settings(&mut w, "Air horn");
    click(&mut w, "Delete");
    assert_eq!(backend.record().removed, [PadId(1)]);
    // Only now `put_pad` comes back, and the backend has the pad again.
    backend.record().let_through = None;
    wait_until(&mut w, "the second removal", |w| {
        w.state().backend.record().removed == [PadId(1), PadId(1)]
    });
    assert!(names(&w, 0).is_empty());
}

#[test]
fn a_changed_pad_goes_to_the_front_of_the_queue_and_waits_there_once() {
    let backend = FakeBackend::new();
    backend.record().let_through = Some(0); // the first pad is being read
    let mut w = tall(library(&["Air horn", "Rimshot", "Boing"]), &backend);
    wait_until(&mut w, "the first call", |w| {
        w.state().backend.record().put.len() == 1
    });
    for volume in [30, 20] {
        w.state_mut().library.pad_mut(PadId(3)).unwrap().volume = volume;
        w.run_steps(2);
    }
    assert_eq!(
        backend.record().put,
        [PadId(1)],
        "the window doesn't call it"
    );
    backend.record().let_through = None;
    wait_until(&mut w, "all of them", |w| {
        w.state().backend.record().put.len() == 3
    });
    thread::sleep(Duration::from_millis(100));
    w.run_steps(2);
    assert_eq!(backend.record().put, [PadId(1), PadId(3), PadId(2)]);
    assert_eq!(backend.record().forms[1].volume, 20);
}

#[test]
fn a_pad_deleted_while_loading_does_not_come_back() {
    let backend = FakeBackend::new();
    backend.record().let_through = Some(0);
    let mut w = tall(library(&["Air horn", "Rimshot"]), &backend);
    wait_until(&mut w, "the first call", |w| {
        w.state().backend.record().put.len() == 1
    });
    open_settings(&mut w, "Rimshot");
    click(&mut w, "Delete");
    backend.record().let_through = None;
    thread::sleep(Duration::from_millis(200));
    w.run_steps(2);
    assert_eq!(backend.record().put, [PadId(1)]);
    assert_eq!(backend.record().removed, [PadId(2)]);
}

#[test]
fn the_settings_scroll_in_the_smallest_window() {
    let app = app(with_hotkeys(), LoadNote::Fine, FakeBackend::new());
    let mut w = window_of(app, [720.0, 420.0]);
    right_click(&mut w, "Boing");
    let bottom = MARGIN + 420.0;
    let done = w.get_by_label("Done").rect();
    assert!(w.get_by_label("Delete").rect().top() > bottom - STATUS);
    let over = w.get_by_label("Name").rect().center();
    for _ in 0..40 {
        wheel_at(&mut w, over);
    }
    w.run_steps(4);
    assert!(w.get_by_label("Delete").rect().bottom() <= bottom - STATUS);
    assert_eq!(w.get_by_label("Done").rect(), done, "it stays");
}

/// How high the bottom line is.
const STATUS: f32 = 39.0;
/// The size that the real window opens at.
const OPENS_AT: [f32; 2] = [960.0, 560.0];

const GAME_HINT: &str = "Not working in a game? It may run as administrator. Turn the \
     soundboard off, right-click it and choose Run as administrator.";

#[test]
fn done_is_beside_the_heading() {
    let w = {
        let mut w = tall(with_hotkeys(), &FakeBackend::new());
        open_settings(&mut w, "Boing");
        w
    };
    let done = w.get_by_label("Done").rect();
    assert_eq!(done.height(), 28.0);
    assert!(done.right() >= MARGIN + 960.0 - 13.0, "{done}");
    assert!(
        done.bottom() < w.get_by_label("Name").rect().top(),
        "{done}"
    );
}

#[test]
fn all_of_the_settings_show_in_the_window_as_it_opens() {
    for pad in ["Air horn", "Rimshot"] {
        let app = app(with_hotkeys(), LoadNote::Fine, FakeBackend::new());
        let mut w = window_of(app, OPENS_AT);
        right_click(&mut w, pad);
        let edge = MARGIN + OPENS_AT[1] - STATUS;
        let hint = "Friends don't hear a preview. Viewers do if you're live.";
        for label in ["Loop", "Board", "Preview", "Delete", hint] {
            let bottom = w.get_by_label(label).rect().bottom();
            assert!(bottom <= edge, "{label} of {pad}: {bottom} > {edge}");
        }
        let preview = w.get_by_label("Preview").rect();
        let delete = w.get_by_label("Delete").rect();
        assert_eq!(preview.top(), delete.top(), "one row");
        assert_eq!(preview.width(), delete.width());
        assert!(preview.right() < delete.left());
    }
}

#[test]
fn the_hint_about_games_shows_while_a_key_is_picked_and_after_a_new_one() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    open_settings(&mut w, "Boing");
    click(&mut w, "Hotkey");
    assert!(shows(&w, GAME_HINT));
    // Nothing new was set: not by giving up, a key that isn't allowed, its own or a taken one.
    backend.taken_elsewhere("F10");
    for captured in [
        Captured::Cancelled,
        Captured::NotAllowed,
        Captured::Key("F9".into()),
        Captured::Key("F10".into()),
        Captured::Key("F8".into()),
    ] {
        pick_hotkey(&mut w, captured.clone());
        assert!(!shows(&w, GAME_HINT), "{captured:?}");
    }
    pick_hotkey(&mut w, Captured::Key("F11".into()));
    assert!(shows(&w, GAME_HINT));
    open_settings(&mut w, "Air horn");
    assert!(!shows(&w, GAME_HINT));
    pick_hotkey(&mut w, Captured::Key("F6".into()));
    click(&mut w, "Done");
    open_settings(&mut w, "Boing");
    assert!(!shows(&w, GAME_HINT));
}

/// Whether the capture was ended without an answer, with the old key kept and registered.
fn capture_was_left(window: &Window, backend: &FakeBackend, registered: usize) -> bool {
    let answer = backend.record().capture.take().expect("no capture");
    answer.send(Captured::Key("F11".into())).is_err()
        && value_of(window, "Hotkey") == "F9"
        && backend.record().hotkeys.len() > registered
}

/// Opens Boing's settings and asks for a key. Returns how often hotkeys were registered.
fn start_capture(window: &mut Window, backend: &FakeBackend) -> usize {
    open_settings(window, "Boing");
    click(window, "Hotkey");
    backend.record().hotkeys.len()
}

#[test]
fn a_press_anywhere_but_on_the_field_ends_the_capture() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    let before = start_capture(&mut w, &backend);
    click(&mut w, "Hotkey");
    assert_eq!(value_of(&w, "Hotkey"), "Press a key", "on the field");
    assert_eq!(backend.record().captures, 1);

    // Held for a moment, as by a hand: what is pressed stays under the mouse.
    let preview = w.get_by_label("Preview").rect().center();
    w.drag_at(preview);
    w.run_steps(3);
    w.drop_at(preview);
    w.run_steps(2);
    assert!(capture_was_left(&w, &backend, before));
    assert_eq!(backend.record().previewed, [PadId(2)], "and it did its job");
    assert!(!shows(&w, GAME_HINT), "gone once the button is up");

    // Where there is nothing, and with the other button.
    for button in [egui::PointerButton::Primary, egui::PointerButton::Secondary] {
        let before = start_capture(&mut w, &backend);
        let at = w.get_by_label("Name").rect().left_center() - egui::vec2(60.0, 0.0);
        w.event(egui::Event::PointerMoved(at));
        w.event(egui::Event::PointerButton {
            pos: at,
            button,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        w.run_steps(2);
        assert!(capture_was_left(&w, &backend, before), "{button:?}");
        w.drop_at(at);
        w.run_steps(2);
    }
}

#[test]
fn a_window_that_loses_the_focus_ends_the_capture() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    let before = start_capture(&mut w, &backend);
    w.input_mut().focused = false;
    w.event(egui::Event::WindowFocused(false));
    w.run_steps(2);
    assert!(capture_was_left(&w, &backend, before));
    w.input_mut().focused = true;
    w.run_steps(2);

    // Also when it is minimized, and nothing draws it: only `eframe::App::logic` runs.
    let before = start_capture(&mut w, &backend);
    let minimized = egui::RawInput {
        focused: false,
        ..Default::default()
    };
    let ctx = w.ctx.clone();
    let _ = ctx.run_logic(&minimized, |ctx| w.state_mut().tick(ctx));
    assert!(backend.record().hotkeys.len() > before);
    let answer = backend.record().capture.take().unwrap();
    assert!(answer.send(Captured::Cancelled).is_err());
}

const SLIDERS: [&str; 3] = [
    "Speaker volume",
    "Mic volume for friends",
    "Soundboard volume",
];

/// How many of each meter's segments are lit, from the left.
fn lit(window: &Window) -> [usize; 3] {
    let green = egui::Color32::from_rgb(0x74, 0xD2, 0x96);
    SLIDERS.map(|name| {
        let slider = window.get_by_label(name).rect();
        let shapes = window.output().shapes.iter();
        let segments = shapes.filter(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect) => {
                let gap = slider.left() - rect.rect.right();
                rect.fill == green && (0.0..8.0).contains(&gap)
            }
            _ => false,
        });
        segments.count()
    })
}

#[test]
fn three_sliders_with_names() {
    let w = window(empty());
    for name in SLIDERS {
        assert!(w.query_by_label(name).is_some(), "{name}");
    }
    let [speaker, mic, soundboard] = SLIDERS.map(|name| w.get_by_label(name).rect());
    assert!(speaker.right() < mic.left() && mic.right() < soundboard.left());
    assert_eq!((speaker.top(), speaker.height()), (mic.top(), mic.height()));
    assert_eq!(
        (mic.top(), mic.height()),
        (soundboard.top(), soundboard.height())
    );
}

#[test]
fn every_meter_shows_its_own_level() {
    let backend = FakeBackend::new();
    let mut w = window_with(empty(), backend.clone());
    assert_eq!(lit(&w), [0, 0, 0]);
    for (number, peaks) in [[0.1, 0.0, 0.0], [0.0, 0.1, 0.0], [0.0, 0.0, 0.1]]
        .into_iter()
        .enumerate()
    {
        let mut record = backend.record();
        [record.speaker_level, record.mic_level, record.level] = peaks;
        drop(record);
        w.run_steps(30);
        let lit = lit(&w);
        for (meter, count) in lit.into_iter().enumerate() {
            assert_eq!(count > 10, meter == number, "{peaks:?} lit {lit:?}");
        }
    }
}

#[test]
fn the_levels_are_asked_once_per_frame() {
    let backend = FakeBackend::new();
    let mut w = window_with(empty(), backend.clone());
    let before = backend.record().level_calls;
    w.run_steps(5);
    assert_eq!(backend.record().level_calls - before, 5);
}

#[test]
fn the_mic_slider_changes_the_volume_and_is_saved() {
    let backend = FakeBackend::new();
    let mut w = window_with(empty(), backend.clone());
    let top = w.get_by_label("Mic volume for friends").rect().center_top();
    drag(&mut w, "Mic volume for friends", top);
    assert_eq!(backend.record().sliders[Slider::Mic as usize], 100);
    assert_eq!(w.state().library.settings.mic_level, 100);
    thread::sleep(Duration::from_millis(600));
    w.run_steps(1);
    assert_eq!(saved(&backend).settings.mic_level, 100);
}

#[test]
fn the_speaker_slider_is_windows_volume_and_is_not_saved() {
    let backend = FakeBackend::new();
    backend.record().sliders[Slider::Speaker as usize] = 33;
    let mut w = window_with(empty(), backend.clone());
    assert!(shows(&w, "33%"));
    // Changed elsewhere, with the keyboard for example.
    backend.record().sliders[Slider::Speaker as usize] = 71;
    w.run_steps(1);
    assert!(shows(&w, "71%"));
    let before = w.state().library.clone();
    w.get_by_label("Speaker volume").focus();
    w.run_steps(1);
    press_key(&mut w, egui::Key::ArrowUp);
    assert_eq!(backend.record().sliders[Slider::Speaker as usize], 72);
    assert!(shows(&w, "72%"));
    assert!(w.state().library == before, "nothing to save");
}

#[test]
fn a_held_slider_that_does_not_move_changes_nothing() {
    let backend = FakeBackend::new();
    let mut w = window_with(empty(), backend.clone());
    let top = w.get_by_label("Speaker volume").rect().center_top();
    w.hover_at(top);
    w.run_steps(1);
    w.drag_at(top);
    w.run_steps(2);
    assert_eq!(backend.record().sliders[Slider::Speaker as usize], 100);
    // Other headphones take over, or the volume is changed with the keyboard.
    backend.record().sliders[Slider::Speaker as usize] = 20;
    w.run_steps(3);
    assert_eq!(backend.record().sliders[Slider::Speaker as usize], 20);
    assert!(shows(&w, "20%"));
    w.drop_at(top);
    w.run_steps(1);
}

#[test]
fn without_headphones_the_speaker_stays_at_0() {
    let backend = FakeBackend::new();
    backend.record().no_headphones = true;
    let mut w = window_with(empty(), backend.clone());
    let top = w.get_by_label("Speaker volume").rect().center_top();
    w.hover_at(top);
    w.run_steps(1);
    w.drag_at(top);
    // The frame of the press: later ones would read the slider anew and hide a wrong value.
    w.step();
    assert!(shows(&w, "0%"));
    let node = w.get_by_label("Speaker volume");
    assert_eq!(node.accesskit_node().numeric_value(), Some(0.0));
    w.drop_at(top);
    w.run_steps(1);
}

#[test]
fn mute_mic_silences_only_the_voice() {
    let backend = FakeBackend::new();
    let mut w = window_with(empty(), backend.clone());
    let toggled = |w: &Window| w.get_by_label("Mute mic").accesskit_node().toggled();
    assert_eq!(toggled(&w), Some(egui::accesskit::Toggled::False));
    w.get_by_label("Mute mic").click();
    w.run_steps(2);
    assert!(w.state().backend.muted());
    let muted = "Your mic is muted for friends. Discord still hears your sounds.";
    assert!(w.query_by_label(muted).is_some());
    assert_eq!(toggled(&w), Some(egui::accesskit::Toggled::True));
    assert_eq!(backend.record().stopped, 0, "sounds go on");
    w.get_by_label("Mute mic").click();
    w.run_steps(2);
    assert!(!w.state().backend.muted());
    // By its hotkey, from a game.
    backend.record().muted = true;
    w.run_steps(1);
    assert_eq!(toggled(&w), Some(egui::accesskit::Toggled::True));
}

#[test]
fn the_panel_fits_at_the_smallest_size() {
    let app = app(empty(), LoadNote::Fine, FakeBackend::new());
    let w = window_of(app, [720.0, 420.0]);
    let names = SLIDERS.iter().copied().chain(["Mute mic", "Stop all"]);
    let rects: Vec<_> = names.map(|name| w.get_by_label(name).rect()).collect();
    for (number, rect) in rects.iter().enumerate() {
        assert!(
            rect.right() <= MARGIN + 720.0 && rect.bottom() <= MARGIN + 420.0 - STATUS,
            "{rect}"
        );
        for other in &rects[number + 1..] {
            assert!(!rect.intersects(*other), "{rect} {other}");
        }
    }
    // Still long enough to aim at, and with its percent above the button.
    assert!(rects[0].height() >= 60.0);
    assert!(rects[3].top() - rects[0].bottom() >= 29.0 + 6.0);
    assert_eq!(rects[4].top() - rects[3].bottom(), 8.0);
}

// ---- the settings and the setup guide ----

fn by(names: &[&str]) -> Listening {
    Listening::By(names.iter().map(|name| name.to_string()).collect())
}

fn first_run() -> Library {
    let mut library = empty();
    library.settings.setup_done = false;
    library
}

fn open_setup_at(window: &mut Window, step: &str) {
    click(window, "Settings");
    click(window, "Run setup again");
    click(window, step);
}

const CABLE_TAB: &str = "1 Cable";
const MIC_TAB: &str = "2 Mic and headphones";
const APPS_TAB: &str = "3 Your apps";
const STREAM_TAB: &str = "4 Your stream";
const CLOSING_TAB: &str = "5 Closing";

/// The line's button with this name, not the gear.
fn line_button(window: &Window, label: &str) -> Option<egui::Rect> {
    let found = window.query_all_by_label(label);
    let mut rects = found.map(|node| node.rect());
    rects.find(|rect| rect.center().y > MARGIN + 100.0)
}

#[test]
fn setup_opens_on_the_first_run_and_can_be_skipped() {
    let backend = a_pc();
    let mut w = window_with(first_run(), backend.clone());
    assert!(shows(&w, "Set up the soundboard") && shows(&w, "The cable is ready."));
    // The pads and their top bar are gone, the levels and the line stay.
    assert!(!shows(&w, "Add sounds") && !shows(&w, "Search sounds"));
    assert!(shows(&w, "Stop all") && shows(&w, "Discord hears your voice and sounds."));
    press_key(&mut w, egui::Key::Escape);
    assert!(
        shows(&w, "Set up the soundboard"),
        "Escape does nothing here"
    );
    click(&mut w, "Skip setup");
    assert!(shows(&w, "Add sounds") && !shows(&w, "Set up the soundboard"));
    assert!(w.state().library.settings.setup_done);
    w.state_mut().close();
    assert!(saved(&backend).settings.setup_done);
    assert!(!shows(&window_with(saved(&backend), backend), "Skip setup"));
}

#[test]
fn the_guide_goes_step_by_step_to_the_end() {
    let backend = a_pc();
    backend.record().facts.listening = Listening::NotYet;
    let mut w = window_with(first_run(), backend.clone());
    assert!(!shows(&w, "Back"));
    click(&mut w, "Next");
    assert!(shows(&w, "Check your mic and headphones"));
    // The mic hasn't been heard yet.
    click(&mut w, "Skip this step");
    assert!(shows(&w, APPS_HEADING));
    click(&mut w, "Skip this step");
    assert!(shows(&w, "Check your stream"));
    click(&mut w, "Back");
    assert!(shows(&w, APPS_HEADING));
    click(&mut w, STREAM_TAB);
    click(&mut w, "Next");
    assert!(shows(&w, CLOSING) && shows(&w, "Skip this step"));
    // An X here brings the question over the step, and Escape takes it away again.
    ask_to_close(&mut w);
    assert!(shows(&w, ASK));
    w.check_accessibility();
    press_key(&mut w, egui::Key::Escape);
    assert!(!shows(&w, ASK) && shows(&w, CLOSING));
    // "Turn off" while Discord listens.
    backend.record().facts.listening = by(&["Discord"]);
    turn_off(&mut w);
    assert!(shows(&w, OFF));
    w.check_accessibility();
    press_key(&mut w, egui::Key::Escape);
    assert!(!shows(&w, OFF) && shows(&w, CLOSING));
    click(&mut w, "Skip this step");
    assert!(shows(&w, "Try it") && shows(&w, "Add a sound, then press its pad."));
    click(&mut w, "Back");
    assert!(shows(&w, CLOSING));
    click(&mut w, "Back");
    assert!(shows(&w, "Check your stream"));
    click(&mut w, "Next");
    click(&mut w, "Keep running");
    click(&mut w, "Next");
    assert!(!w.state().library.settings.setup_done);
    click(&mut w, "Done");
    assert!(w.state().library.settings.setup_done);
    assert!(shows(&w, "Add sounds"));
}

#[test]
fn the_last_step_plays_a_pad() {
    let backend = a_pc();
    let mut library = two_boards();
    library.add_board("Empty");
    let mut w = window_with(library, backend.clone());
    // The open board has none, so it's another board's first.
    click(&mut w, "Empty");
    open_setup_at(&mut w, CLOSING_TAB);
    click(&mut w, "Skip this step");
    click(&mut w, "Play Air horn");
    assert_eq!(backend.pressed(), [PadId(1)]);
}

#[test]
fn the_cable_step_says_what_is_wrong_and_finishes_by_itself() {
    let backend = a_pc();
    backend.record().devices.cable = None;
    let mut w = window_with(first_run(), backend.clone());
    assert!(shows(&w, "Install the cable") && shows(&w, "This step finishes by itself."));
    assert!(shows(&w, "Skip this step") && !shows(&w, "Next"));
    click(&mut w, "Open the download page");
    assert_eq!(backend.record().opened, [Open::CablePage]);

    let mut used = devices();
    used.windows_output = Some("cable in".into());
    backend.record().devices = used.clone();
    w.run_steps(2);
    assert!(shows(&w, "Pick your own devices in Windows"));
    assert!(shows(
        &w,
        "Installing the cable made Windows use it as your output."
    ));
    let pick = format!("In Windows' sound settings, pick {PHONES} under Output.");
    assert!(shows(&w, &pick));
    click(&mut w, "Open sound settings");
    assert_eq!(backend.record().opened[1], Open::SoundSettings);

    // With the mic on the cable too, it says the same: only the output is in the way.
    used.windows_mic = Some("cable out".into());
    backend.record().devices = used.clone();
    w.run_steps(2);
    let output = "Installing the cable made Windows use it as your output.";
    assert!(shows(&w, output) && shows(&w, &pick));
    assert!(w.query_by_label_contains("your mic.").is_none());
    assert!(w.query_by_label_contains("under Input").is_none());

    // The mic alone is fine: games without a mic setting need it there.
    used.windows_output = Some("phones".into());
    backend.record().devices = used;
    w.run_steps(2);
    assert!(shows(&w, "The cable is ready.") && shows(&w, "Next"));
}

#[test]
fn the_first_in_a_list_doesnt_claim_to_be_windows_when_that_is_the_cable() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    let mut used = devices();
    for (output, says) in [("phones", "Same as Windows"), ("cable in", "Automatic")] {
        used.windows_output = Some(output.into());
        used.windows_mic = Some("cable out".into());
        backend.record().devices = used.clone();
        w.run_steps(2);
        assert_eq!(value_of(&w, "Mic"), format!("Automatic: {MIC}"));
        assert_eq!(value_of(&w, "Headphones"), format!("{says}: {PHONES}"));
    }
    used.mics.clear();
    backend.record().devices = used;
    w.run_steps(2);
    assert_eq!(value_of(&w, "Mic"), "Automatic");
    // The last real one that Windows used, not the first in the list.
    let mut used = devices();
    used.windows_mic = Some("cable out".into());
    used.last_real_mic = Some("headset".into());
    backend.record().devices = used;
    w.run_steps(2);
    assert_eq!(value_of(&w, "Mic"), format!("Automatic: {HEADSET}"));
    backend.record().devices = devices();
    w.run_steps(2);
    assert_eq!(value_of(&w, "Mic"), format!("Same as Windows: {MIC}"));
}

const MUTED_IN_WINDOWS: &str = "Your mic is muted in Windows, so friends can't hear you. Unmute \
     it in Windows' sound settings.";

#[test]
fn a_mic_that_is_muted_in_windows_or_turned_down_is_not_heard() {
    const HEARD: &str = "Discord hears your voice and sounds.";
    const AT_0: &str = "Your Mic slider is at 0%, so friends can't hear you.";
    let backend = a_pc();
    let mut w = window_with(library(&[]), backend.clone());
    assert!(shows(&w, HEARD));
    backend.record().facts.muted_in_windows = true;
    w.run_steps(2);
    assert!(shows(&w, MUTED_IN_WINDOWS));
    // Its button goes to where the mic can be unmuted, which the soundboard's settings can't.
    assert!(line_button(&w, "Settings").is_none());
    click(&mut w, "Sound settings");
    assert_eq!(backend.record().opened, [Open::SoundSettings]);
    backend.record().facts.muted_in_windows = false;
    for (percent, says) in [(0, AT_0), (1, HEARD)] {
        backend.record().sliders[Slider::Mic as usize] = percent;
        w.run_steps(2);
        assert!(shows(&w, says), "{percent}");
    }
}

#[test]
fn the_mic_step_listens_and_says_what_it_hears() {
    const QUIET: &str =
        "You sound quiet. Raise the Mic slider until loud words reach the yellow part.";
    const WORKS: &str = "Your mic works.";
    let backend = a_pc();
    backend.record().mic_level = 0.01;
    let mut w = window_with(library(&[]), backend.clone());
    open_setup_at(&mut w, MIC_TAB);
    assert!(!shows(&w, QUIET), "too early to say");
    w.run_steps(12); // three seconds
    assert!(shows(&w, QUIET) && shows(&w, "Skip this step"));
    // Nothing is said while nothing gets through, the line says why then.
    backend.record().muted = true;
    backend.record().mic_level = 0.3;
    w.run_steps(2);
    assert!(!shows(&w, QUIET) && !shows(&w, WORKS));
    backend.record().muted = false;
    backend.record().facts.voice_flowing = false;
    w.run_steps(2);
    assert!(!shows(&w, QUIET) && !shows(&w, WORKS));
    backend.record().facts.voice_flowing = true;
    backend.record().facts.muted_in_windows = true;
    backend.record().mic_level = 0.0;
    w.run_steps(2);
    assert!(!shows(&w, QUIET) && shows(&w, MUTED_IN_WINDOWS));
    backend.record().facts.muted_in_windows = false;
    backend.record().mic_level = 0.3;
    w.run_steps(2);
    assert!(shows(&w, WORKS) && shows(&w, "Next"));
    backend.record().mic_level = 0.0;
    w.run_steps(2);
    assert!(shows(&w, WORKS), "it has been heard");
    // Another mic starts over.
    let mut unplugged = devices();
    unplugged.windows_mic = Some("headset".into());
    backend.record().devices = unplugged;
    w.run_steps(2);
    assert!(!shows(&w, WORKS) && !shows(&w, QUIET) && shows(&w, "Skip this step"));
}

#[test]
fn speakers_get_an_echo_warning() {
    const ECHO: &str = "Friends would hear an echo. Use headphones.";
    let backend = a_pc();
    let mut w = window_with(library(&[]), backend.clone());
    open_setup_at(&mut w, MIC_TAB);
    assert!(!shows(&w, ECHO));
    // Windows uses the speakers.
    backend.record().devices.windows_output = Some("speakers".into());
    w.run_steps(2);
    assert!(shows(&w, ECHO));
    // Or the user picks them.
    backend.record().devices = devices();
    w.state_mut().library.settings.headphones = Some("speakers".into());
    w.run_steps(2);
    assert!(shows(&w, ECHO));
}

#[test]
fn a_picked_device_counts_at_once_and_one_that_is_gone_says_so() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    let follows = format!("Same as Windows: {MIC}");
    assert_eq!(value_of(&w, "Mic"), follows);
    assert_eq!(
        value_of(&w, "Headphones"),
        format!("Same as Windows: {PHONES}")
    );
    w.get_by_label("Mic").click();
    w.run_steps(3);
    // Escape is for the list that is open.
    press_key(&mut w, egui::Key::Escape);
    assert!(shows(&w, "Run setup again"));
    w.get_by_label("Mic").click();
    w.run_steps(3);
    click_in_list(&mut w, HEADSET);
    assert_eq!(value_of(&w, "Mic"), HEADSET);
    assert_eq!(backend.record().picked, [(Some("headset".into()), None)]);
    assert_eq!(w.state().library.settings.mic.as_deref(), Some("headset"));
    backend.record().devices.mics.pop();
    w.run_steps(2);
    assert_eq!(value_of(&w, "Mic"), "Not connected");
    w.check_accessibility();
}

#[test]
fn the_gear_opens_the_settings_and_done_and_escape_close_them() {
    let backend = a_pc();
    let mut w = window_with(two_boards(), backend.clone());
    open_settings(&mut w, "Air horn");
    click(&mut w, "Settings");
    assert!(!shows(&w, "Preview"), "the pad's settings close first");
    assert!(shows(&w, "Mic and headphones") && !shows(&w, "Air horn"));
    assert!(!shows(&w, "Add sounds") && !shows(&w, "Search sounds"));
    assert!(shows(&w, "Stop all") && shows(&w, "Discord hears your voice and sounds."));
    // Dropped files still go to the open board.
    let file = fixture(&backend, "one.wav");
    drop_files(&mut w, &[file]);
    wait_until(&mut w, "the sound", |w| names(w, 0).len() == 3);
    click(&mut w, "Done");
    assert!(shows(&w, "Air horn") && !shows(&w, "Mic and headphones"));
    click(&mut w, "Settings");
    press_key(&mut w, egui::Key::Escape);
    assert!(shows(&w, "Air horn"));
}

#[test]
fn the_clean_up_and_the_level_for_friends_count_at_once() {
    let backend = a_pc();
    let mut library = empty();
    library.settings.friends_level = 50;
    let mut w = window_with(library, backend.clone());
    click(&mut w, "Settings");
    click(&mut w, "Voice clean-up");
    assert_eq!(backend.record().cleanup, Some(false));
    assert!(!w.state().library.settings.voice_cleanup);
    assert!(shows(&w, "Takes fan and keyboard noise out of your voice."));

    assert!(shows(&w, "Same as you hear"));
    assert!(shows(
        &w,
        "Move this if friends find the sounds too loud or too quiet. What you hear stays the same."
    ));
    w.get_by_label("Volume for friends").focus();
    // The arrows belong to the slider from its second frame with the keyboard on.
    w.run_steps(2);
    press_key(&mut w, egui::Key::ArrowRight);
    assert!(shows(&w, "Louder than you hear"));
    assert_eq!(backend.record().sliders[Slider::Friends as usize], 51);
    press_key(&mut w, egui::Key::ArrowLeft);
    press_key(&mut w, egui::Key::ArrowLeft);
    assert!(shows(&w, "Quieter than you hear"));
    assert_eq!(w.state().library.settings.friends_level, 49);
    w.state_mut().close();
    assert_eq!(saved(&backend).settings.friends_level, 49);
    assert!(!saved(&backend).settings.voice_cleanup);
}

#[test]
fn the_tick_for_the_sound_at_mute_counts_at_once_and_is_saved() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    assert!(w.state().library.settings.mute_sound, "on at first");
    assert!(shows(
        &w,
        "Two notes in your headphones: down for muted, up for back on. Friends don't hear them. \
         Viewers do if you're live."
    ));
    click(&mut w, "Sound when you mute");
    assert_eq!(backend.record().mute_sound, Some(false));
    assert!(!w.state().library.settings.mute_sound);
    w.state_mut().close();
    assert!(!saved(&backend).settings.mute_sound);
}

#[test]
fn the_sounds_folder_opens_and_a_failure_is_said() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    click(&mut w, "Open sounds folder");
    assert_eq!(backend.record().opened, [Open::SoundsFolder]);
    backend.record().cant_open = Some("C:\\made up\\sounds".into());
    click(&mut w, "Open sounds folder");
    assert!(shows(&w, "Couldn't open C:\\made up\\sounds."));
}

const APPS_HEADING: &str = "Pick CABLE Output as your mic";
const NOISE: &str = "Below that, set Noise Suppression to None. Switch off Echo Cancellation, \
     Automatic Gain Control and automatic input sensitivity, and move the sensitivity slider all \
     the way to the left. Otherwise Discord takes your sounds for noise.";

fn in_discord() -> String {
    format!(
        "In Discord, open User Settings, then Voice & Video. Pick {CABLE_NAME} as Input Device."
    )
}

fn in_a_game() -> String {
    format!(
        "In a game with a mic setting, pick {CABLE_NAME} there too. For a game without one, pick \
         it in Windows, as the input in the sound settings."
    )
}

#[test]
fn the_settings_say_how_apps_hear_the_soundboard_and_who_does() {
    let backend = a_pc();
    backend.record().facts.listening = Listening::NotYet;
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    assert!(shows(&w, "Your apps"));
    assert!(shows(&w, &in_discord()) && shows(&w, &in_a_game()));
    assert!(!shows(&w, NOISE), "that's for the guide");
    assert!(shows(&w, "No app has listened yet."));
    for (listening, text) in [
        (Listening::Nobody, "No app is listening right now."),
        (by(&["Discord"]), "Listening now: Discord."),
        (
            by(&["Discord", "PUBG", "OBS"]),
            "Listening now: Discord, PUBG, OBS.",
        ),
    ] {
        backend.record().facts.listening = listening;
        w.run_steps(2);
        assert!(shows(&w, text), "{text}");
    }
    click(&mut w, "Open sound settings");
    assert_eq!(backend.record().opened, [Open::SoundSettings]);
}

#[test]
fn the_apps_step_is_finished_once_an_app_has_listened() {
    let backend = a_pc();
    backend.record().facts.listening = Listening::NotYet;
    let mut w = window_with(empty(), backend.clone());
    open_setup_at(&mut w, APPS_TAB);
    assert!(shows(&w, APPS_HEADING) && shows(&w, NOISE));
    assert!(shows(&w, &in_discord()) && shows(&w, &in_a_game()));
    assert!(shows(&w, "Skip this step") && !shows(&w, "Next"));
    click(&mut w, "Open sound settings");
    assert_eq!(backend.record().opened, [Open::SoundSettings]);
    for listening in [by(&["Discord"]), Listening::Nobody] {
        backend.record().facts.listening = listening;
        w.run_steps(2);
        assert!(shows(&w, "Next") && !shows(&w, "Skip this step"));
    }
    w.check_accessibility();
}

const HELD_HINT: &str = "Hotkeys also work while you hold Shift or Ctrl. With Alt held, only Stop \
     all and Mute mic do. Numbers on the numpad don't work while you hold Shift.";

#[test]
fn stop_all_and_mute_mic_get_keys_like_the_pads() {
    let backend = a_pc();
    let mut library = library(&["Air horn"]);
    library.boards[0].pads[0].hotkey = Some("Numpad1".into());
    let mut w = window_with(library, backend.clone());
    click(&mut w, "Settings");
    assert_eq!(value_of(&w, "Stop all hotkey"), "F8");
    assert_eq!(value_of(&w, "Mute mic hotkey"), "F7");
    let fields = w.get_by_label("Mute mic hotkey").rect();
    assert!(w.get_by_label(HELD_HINT).rect().top() > fields.bottom());

    click(&mut w, "Stop all hotkey");
    assert_eq!(value_of(&w, "Stop all hotkey"), "Press a key");
    // Escape is for the capture, which the backend answers.
    press_key(&mut w, egui::Key::Escape);
    assert!(shows(&w, "Run setup again"));
    answer(&mut w, Captured::Key("Numpad1".into()));
    assert!(shows(&w, "Num 1 already belongs to Air horn."));
    assert_eq!(value_of(&w, "Stop all hotkey"), "F8");

    backend.taken_elsewhere("F12");
    click(&mut w, "Mute mic hotkey");
    answer(&mut w, Captured::Key("F12".into()));
    assert!(shows(
        &w,
        "Another program is using F12. The hotkey is still F7."
    ));

    click(&mut w, "Clear Stop all hotkey");
    assert_eq!(w.state().library.settings.stop_hotkey, None);
    assert_eq!(value_of(&w, "Stop all hotkey"), "None");
    assert!(!shows(&w, "Clear Stop all hotkey"));
    click(&mut w, "Stop all hotkey");
    answer(&mut w, Captured::Key("F12".into()));
    assert!(shows(
        &w,
        "Another program is using F12. Stop all has no hotkey yet."
    ));
    click(&mut w, "Stop all hotkey");
    answer(&mut w, Captured::Key("F9".into()));
    assert_eq!(
        w.state().library.settings.stop_hotkey.as_deref(),
        Some("F9")
    );
    assert!(
        last_hotkeys(&backend).contains(&(HotkeyAction::StopAll, "F9".into())),
        "registered"
    );
}

#[test]
fn leaving_the_page_ends_a_capture() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    let registered = backend.record().hotkeys.len();
    click(&mut w, "Mute mic hotkey");
    click(&mut w, "Done");
    assert!(backend.record().hotkeys.len() > registered);
}

#[test]
fn setup_opens_at_the_first_step_that_isnt_finished() {
    let backend = a_pc();
    backend.record().devices.cable = None;
    backend.record().facts.listening = Listening::NotYet;
    let mut w = window_with(empty(), backend.clone());
    let again = |w: &mut Window| {
        click(w, "Settings");
        click(w, "Run setup again");
    };
    again(&mut w);
    assert!(shows(&w, "Install the cable"));
    click(&mut w, "Skip setup");

    backend.record().devices = devices();
    again(&mut w);
    assert!(shows(&w, "Check your mic and headphones"));
    backend.record().mic_level = 0.3;
    w.run_steps(2);
    click(&mut w, "Skip setup");
    // The cable and the mic are fine now.
    again(&mut w);
    assert!(shows(&w, APPS_HEADING));
    // Then the stream, and after that what closing does.
    backend.record().facts.listening = by(&["Discord"]);
    click(&mut w, STREAM_TAB);
    click(&mut w, "Skip setup");
    w.state_mut().library.settings.on_close = None;
    let mut w = window_of(close(w), SIZE);
    again(&mut w);
    // A new guide, the same app: the stream has been seen.
    assert!(shows(&w, CLOSING), "the fifth step");
    click(&mut w, "Skip setup");
    w.state_mut().library.settings.on_close = Some(OnClose::TurnOff);
    again(&mut w);
    // Everything is finished.
    assert!(shows(&w, "The cable is ready."));
}

#[test]
fn the_lines_buttons_lead_to_their_pages() {
    let backend = a_pc();
    backend.record().facts.cable = false;
    let mut w = window_with(empty(), backend.clone());
    // To the step that the line is about, whatever else isn't finished.
    click(&mut w, "Set up");
    assert!(shows(&w, "The cable is ready."));
    assert!(line_button(&w, "Set up").is_none(), "they are there");
    click(&mut w, "Skip setup");

    backend.record().facts.cable = true;
    backend.record().facts.listening = Listening::NotYet;
    w.run_steps(2);
    click(&mut w, "Set up");
    assert!(shows(&w, APPS_HEADING));
    click(&mut w, "Skip setup");

    backend.record().facts.mic = MicFact::Missing;
    w.run_steps(2);
    let settings = line_button(&w, "Settings").expect("no button in the line");
    w.hover_at(settings.center());
    w.drag_at(settings.center());
    w.run_steps(1);
    w.drop_at(settings.center());
    w.run_steps(2);
    assert!(shows(&w, "Run setup again"));
    assert!(line_button(&w, "Settings").is_none());
}

/// The fake catches this as the key that was asked for.
fn answer(window: &mut Window, captured: Captured) {
    window.state().backend.answer(captured);
    window.run_steps(2);
}

#[test]
fn the_stream_step_names_the_devices() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    w.state_mut().library.settings.mic = Some("headset".into());
    open_setup_at(&mut w, STREAM_TAB);
    for line in [
        "Settings, Audio: Desktop Audio is Default.".to_string(),
        format!("Your mic is {HEADSET}, picked by name and not Default."),
        format!("Under Microphones it's {HEADSET}."),
        format!("Never pick {CABLE_NAME} there, or viewers hear everything twice."),
        "Mute mic only mutes you for friends. Viewers still hear you, so mute yourself in the \
         stream app too."
            .to_string(),
    ] {
        assert!(shows(&w, &line), "{line}");
    }
    assert!(shows(&w, "Next"));
    w.check_accessibility();
}

#[test]
fn the_pages_fit_the_smallest_window_and_work_by_keyboard() {
    let backend = a_pc();
    let mut w = window_of(
        app(two_boards(), LoadNote::Fine, backend.clone()),
        [720.0, 420.0],
    );
    let inside = |w: &Window, labels: &[&str]| {
        for label in labels {
            let rect = w.get_by_label(label).rect();
            assert!(
                rect.left() >= MARGIN && rect.right() <= MARGIN + 720.0 - 236.0,
                "{label}: {rect}"
            );
        }
    };
    click(&mut w, "Settings");
    inside(&w, &["Mic", "Headphones", "Open sound settings"]);
    inside(&w, &["Volume for friends", "Same as you hear"]);
    inside(&w, &["Open sounds folder", ADD_STARTERS, "Stop all hotkey"]);
    inside(&w, &[HELD_HINT]);
    w.check_accessibility();
    // What the keyboard moves to is brought into view.
    for _ in 0..30 {
        press_key(&mut w, egui::Key::Tab);
        if w.get_by_label("Run setup again").is_focused() {
            break;
        }
    }
    let rect = w.get_by_label("Run setup again").rect();
    assert!(
        rect.bottom() <= MARGIN + 420.0 - STATUS && rect.top() > MARGIN,
        "{rect}"
    );
    press_key(&mut w, egui::Key::Enter);
    assert!(shows(&w, "Set up the soundboard"));
    let tabs = [CABLE_TAB, MIC_TAB, APPS_TAB, STREAM_TAB, CLOSING_TAB];
    for tab in tabs {
        click(&mut w, tab);
        inside(&w, &tabs);
        // Back and Next are always in sight.
        let next = if shows(&w, "Next") {
            "Next"
        } else {
            "Skip this step"
        };
        let rect = w.get_by_label(next).rect();
        assert!(rect.bottom() <= MARGIN + 420.0 - STATUS, "{rect}");
        inside(&w, &[next]);
        w.check_accessibility();
    }
    inside(&w, &[ALSO, "Turn off", "Keep running"]);

    // The questions cover the whole window, and everything in them can be reached.
    let whole = |w: &Window, labels: &[&str]| {
        for label in labels {
            let rect = w.get_by_label(label).rect();
            assert!(
                rect.left() >= MARGIN
                    && rect.right() <= MARGIN + 720.0
                    && rect.top() >= MARGIN
                    && rect.bottom() <= MARGIN + 420.0,
                "{label}: {rect}"
            );
        }
    };
    click(&mut w, "Skip setup");
    ask_to_close(&mut w);
    whole(&w, &[ASK, ASK_TEXT, ALSO, "Turn off", "Keep running"]);
    w.check_accessibility();
    tab_to(&mut w, ALSO);
    press_key(&mut w, egui::Key::Space);
    assert!(!ticked(&w, ALSO));
    tab_to(&mut w, "Turn off");
    press_key(&mut w, egui::Key::Enter);
    let text = off_text("Discord is", "its");
    whole(&w, &[OFF, &text, "Keep running", "Turn off"]);
    w.check_accessibility();
    tab_to(&mut w, "Keep running");
    press_key(&mut w, egui::Key::Enter);
    assert_eq!(w.state_mut().answer(), Some(OnClose::KeepRunning));
}

// ---- the starter sounds ----

/// What they are called, their colours and their hotkeys.
const STARTERS: [(&str, PadColor, &str); 6] = [
    ("Air horn", PadColor::Tomato, "control+alt+Digit1"),
    ("Rimshot", PadColor::Amber, "control+alt+Digit2"),
    ("Drum roll", PadColor::Sand, "control+alt+Digit3"),
    ("Wrong buzzer", PadColor::Rose, "control+alt+Digit4"),
    ("Level up", PadColor::Sky, "control+alt+Digit5"),
    ("Boing", PadColor::Lime, "control+alt+Digit6"),
];
const ADD_STARTERS: &str = "Add starter sounds";

/// The names, colours and hotkeys of a board's pads, in order.
fn looks(window: &Window, board: usize) -> Vec<(&str, PadColor, Option<&str>)> {
    let pads = window.state().library.boards[board].pads.iter();
    pads.map(|pad| (pad.name.as_str(), pad.color, pad.hotkey.as_deref()))
        .collect()
}

fn keys(window: &Window, board: usize) -> Vec<Option<&str>> {
    let looks = looks(window, board).into_iter();
    looks.map(|(.., key)| key).collect()
}

#[test]
fn the_first_run_brings_six_sounds() {
    let backend = a_pc();
    let new = app(Library::default(), LoadNote::FirstRun, backend.clone());
    let mut w = window_of(new, SIZE);
    assert!(shows(&w, "Set up the soundboard"), "they aren't in the way");
    wait_until(&mut w, "six sounds", |w| names(w, 0).len() == 6);
    assert_eq!(boards(&w), ["My sounds"]);
    let wanted = STARTERS.map(|(name, color, key)| (name, color, Some(key)));
    assert_eq!(looks(&w, 0), wanted);

    click(&mut w, "Skip setup");
    for (name, ..) in STARTERS {
        click(&mut w, name);
    }
    let pads = w.state().library.boards[0].pads.clone();
    let ids: Vec<PadId> = pads.iter().map(|pad| pad.id).collect();
    assert_eq!(backend.pressed(), ids);
    assert_eq!(backend.record().put, ids, "each has its sound");
    let registered = last_hotkeys(&backend);
    for (id, (.., key)) in ids.into_iter().zip(STARTERS) {
        let hotkey = (HotkeyAction::Pad(id), key.to_string());
        assert!(registered.contains(&hotkey), "{key}");
    }
    w.state_mut().close();
    assert_eq!(saved(&backend).boards[0].pads, pads);
}

#[test]
fn only_the_first_run_brings_them() {
    for note in [LoadNote::Fine, LoadNote::UsedBackup, LoadNote::StartedFresh] {
        let backend = FakeBackend::new();
        let file = fixture(&backend, "tone.wav");
        let mut w = window_of(app(Library::default(), note, backend), SIZE);
        // One after the other, so they would be there before this one.
        drop_files(&mut w, &[file]);
        wait_until(&mut w, "the file", |w| {
            names(w, 0).contains(&"tone".to_string())
        });
        assert_eq!(names(&w, 0), ["tone"], "{note:?}");
    }
}

#[test]
fn the_button_adds_them_to_the_board_that_is_open() {
    let backend = a_pc();
    let file = fixture(&backend, "tone.wav");
    let mut w = window_with(two_boards(), backend.clone());
    click(&mut w, "Music");
    click(&mut w, "Settings");
    let line = "Six sounds to start with. They go on the board that's open.";
    let [folder, button, line] =
        ["Open sounds folder", ADD_STARTERS, line].map(|label| w.get_by_label(label).rect());
    assert!(button.left() > folder.right() && button.top() == folder.top());
    assert!(line.top() > button.bottom());

    backend.record().let_through = Some(2); // the board's own two pads
    click(&mut w, ADD_STARTERS);
    assert!(shows(&w, "Adding 6 sounds."));
    click(&mut w, "Done");
    click(&mut w, "Memes"); // switching meanwhile doesn't change where they go
    drop_files(&mut w, &[file]);
    backend.record().let_through = None;
    wait_until(&mut w, "the file", |w| names(w, 0).len() == 3);
    let wanted = STARTERS.map(|(name, color, key)| (name, color, Some(key)));
    assert_eq!(looks(&w, 1), wanted);
    // The colours go on after them: this is the ninth pad, and there are eight.
    assert_eq!(looks(&w, 0)[2], ("tone", PadColor::Tomato, None));
    w.run_steps(2);
    assert!(w.query_by_label_contains("Adding").is_none());
}

#[test]
fn a_hotkey_that_is_taken_stays_where_it_is() {
    let backend = a_pc();
    let [one, two, three, four, five, six] = STARTERS.map(|(.., key)| Some(key));
    let mut library = two_boards();
    library.boards[0].pads[0].hotkey = two.map(String::from);
    library.settings.stop_hotkey = three.map(String::from);
    library.settings.mute_hotkey = five.map(String::from);
    let mut w = window_with(library, backend.clone());
    click(&mut w, "Music");
    click(&mut w, "Settings");
    backend.record().let_through = Some(2);
    click(&mut w, ADD_STARTERS);
    // And one that the user picks while they are on their way.
    w.state_mut().library.boards[0].pads[1].hotkey = one.map(String::from);
    backend.record().let_through = None;
    wait_until(&mut w, "six sounds", |w| names(w, 1).len() == 6);
    assert_eq!(keys(&w, 1), [None, None, None, four, None, six]);
    assert_eq!(keys(&w, 0), [two, one]);

    // The same six once more: now all of the keys are taken.
    click(&mut w, ADD_STARTERS);
    wait_until(&mut w, "six more", |w| names(w, 1).len() == 12);
    assert_eq!(keys(&w, 1)[..6], [None, None, None, four, None, six]);
    assert_eq!(keys(&w, 1)[6..], [None; 6]);
}

#[test]
fn a_deleted_pad_that_can_come_back_keeps_its_hotkey_from_the_starters() {
    let [one, two, three, four, five, six] = STARTERS.map(|(.., key)| Some(key));
    let mut library = library(&["Party horn"]);
    library.boards[0].pads[0].hotkey = one.map(String::from);
    let mut w = tall(library, &a_pc());
    open_settings(&mut w, "Party horn");
    click(&mut w, "Delete");
    click(&mut w, "Settings");
    click(&mut w, ADD_STARTERS);
    wait_until(&mut w, "the first", |w| !names(w, 0).is_empty());
    click(&mut w, "Undo");
    wait_until(&mut w, "all of them", |w| names(w, 0).len() == 7);
    assert_eq!(names(&w, 0)[..2], ["Party horn", "Air horn"]);
    assert_eq!(keys(&w, 0), [one, None, two, three, four, five, six]);
}

#[test]
fn a_starter_that_cant_be_saved_is_named() {
    let backend = a_pc();
    let sounds = backend.store().sounds_dir();
    let mut w = window_with(empty(), backend.clone());
    fs::remove_dir(&sounds).unwrap();
    click(&mut w, "Settings");
    click(&mut w, ADD_STARTERS);
    wait_until(&mut w, "a word about the first", |w| {
        shows(w, "\"Air horn\" couldn't be saved. Is the disk full?")
    });
    assert!(names(&w, 0).is_empty() && backend.record().put.is_empty());
}

#[test]
fn closing_leaves_out_the_starters_that_are_still_to_come() {
    let backend = a_pc();
    backend.record().let_through = Some(1);
    let new = app(Library::default(), LoadNote::FirstRun, backend.clone());
    let mut w = window_of(new, SIZE);
    wait_until(&mut w, "the second at the backend", |w| {
        w.state().backend.record().put.len() == 2
    });
    w.state_mut().close();
    backend.record().let_through = None;
    drop(w); // which waits until the import thread has ended
    assert_eq!(backend.record().put.len(), 2);
    assert_eq!(on_disk(&backend).boards[0].pads.len(), 1);
}

// ---- keeping it running, or turning it off ----

const ASK: &str = "Keep the soundboard running?";
const ASK_TEXT: &str = "In the background, friends still hear you and your hotkeys still work. \
     You'll find it under the hidden icons, next to the clock.";
const ALSO: &str = "Also start it with Windows";
const OFF: &str = "Turn the soundboard off?";
const CLOSING: &str = "Keep running when you close the window?";
const CLOSING_LIST: &str = "Closing the window";
const KEEPS: &str = "Keeps it running under the hidden icons";
const TURNS: &str = "Turns it off";
const ASKS: &str = "Asks me";
const START: &str = "Start with Windows";
const KEPT_LINE: &str = "When you close the window, it keeps running.";
const OFF_LINE: &str = "When you close the window, it turns off.";
/// These can also come days later, with the next window.
const CANT_START: &str =
    "Windows didn't let the soundboard start by itself. You can try again in Settings.";
const STILL_STARTS: &str =
    "The soundboard still starts with Windows. You can try again in Settings.";

fn off_text(apps_are: &str, their: &str) -> String {
    format!(
        "{apps_are} using the soundboard as {their} mic. Turn it off, and nobody hears you there \
         until you pick your own mic."
    )
}

fn ticked(window: &Window, label: &str) -> bool {
    let toggled = window.get_by_label(label).accesskit_node().toggled();
    toggled == Some(egui::accesskit::Toggled::True)
}

/// X or Alt+F4.
fn ask_to_close(window: &mut Window) {
    assert_eq!(window.state_mut().wants_to_close(), None);
    window.run_steps(2);
}

/// "Turn off" in the icon's menu.
fn turn_off(window: &mut Window) {
    assert_eq!(window.state_mut().wants_to_turn_off(), None);
    window.run_steps(2);
}

fn tab_to(window: &mut Window, label: &str) {
    for _ in 0..40 {
        if window.get_by_label(label).is_focused() {
            return;
        }
        press_key(window, egui::Key::Tab);
    }
    panic!("the keyboard never got to {label}");
}

fn on_close(window: &Window) -> Option<OnClose> {
    window.state().library.settings.on_close
}

#[test]
fn the_first_closing_asks_and_the_answer_is_remembered() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    assert!(!shows(&w, ASK));
    ask_to_close(&mut w);
    for label in [ASK, ASK_TEXT, ALSO, "Turn off", "Keep running"] {
        assert!(shows(&w, label), "{label}");
    }
    assert!(ticked(&w, ALSO));
    assert_eq!(w.state_mut().answer(), None);
    click(&mut w, "Keep running");
    assert_eq!(w.state_mut().answer(), Some(OnClose::KeepRunning));
    assert_eq!(w.state_mut().answer(), None, "once");
    assert!(backend.record().starts_with_windows);
    assert!(!shows(&w, ASK));
    let app = close(w);
    assert_eq!(
        saved(&backend).settings.on_close,
        Some(OnClose::KeepRunning)
    );
    let mut w = window_of(app, SIZE);
    assert_eq!(w.state_mut().wants_to_close(), Some(OnClose::KeepRunning));
    w.run_steps(2);
    assert!(!shows(&w, ASK) && !shows(&w, OFF));
}

#[test]
fn without_the_tick_it_doesnt_start_with_windows() {
    for before in [false, true] {
        let backend = a_pc();
        backend.record().starts_with_windows = before;
        let mut w = window_with(empty(), backend.clone());
        ask_to_close(&mut w);
        assert!(ticked(&w, ALSO), "whatever Windows does now");
        // A click on the text counts.
        let text = w.get_by_label(ALSO).rect();
        click_at(&mut w, egui::pos2(text.right() - 4.0, text.center().y));
        assert!(!ticked(&w, ALSO));
        // And one on the box itself.
        click_at(&mut w, egui::pos2(text.left() + 4.0, text.center().y));
        assert!(ticked(&w, ALSO));
        click(&mut w, ALSO);
        assert_eq!(backend.record().starts_with_windows, before, "not yet");
        click(&mut w, "Keep running");
        assert!(!backend.record().starts_with_windows);
    }
}

#[test]
fn turn_off_is_remembered_too_and_leaves_the_start_with_windows_alone() {
    for before in [false, true] {
        let backend = a_pc();
        backend.record().facts.listening = Listening::Nobody;
        backend.record().starts_with_windows = before;
        let mut w = window_with(empty(), backend.clone());
        ask_to_close(&mut w);
        if before {
            click(&mut w, ALSO);
        }
        click(&mut w, "Turn off");
        assert_eq!(w.state_mut().answer(), Some(OnClose::TurnOff));
        assert!(!shows(&w, ASK) && !shows(&w, OFF));
        assert_eq!(backend.record().starts_with_windows, before);
        let mut w = window_of(close(w), SIZE);
        assert_eq!(saved(&backend).settings.on_close, Some(OnClose::TurnOff));
        assert_eq!(w.state_mut().wants_to_close(), Some(OnClose::TurnOff));
    }
}

#[test]
fn closing_while_it_asks_keeps_it_running_and_asks_again_the_next_time() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    ask_to_close(&mut w);
    assert_eq!(w.state_mut().wants_to_close(), Some(OnClose::KeepRunning));
    w.run_steps(2);
    assert!(!shows(&w, ASK));
    assert_eq!((on_close(&w), w.state_mut().answer()), (None, None));
    assert!(!backend.record().starts_with_windows);
    ask_to_close(&mut w);
    assert!(shows(&w, ASK));
    press_key(&mut w, egui::Key::Escape);

    // The second one, however it was come to.
    for chosen in [None, Some(OnClose::TurnOff), Some(OnClose::KeepRunning)] {
        w.state_mut().library.settings.on_close = chosen;
        turn_off(&mut w);
        assert!(shows(&w, OFF));
        assert_eq!(w.state_mut().wants_to_close(), Some(OnClose::KeepRunning));
        w.run_steps(2);
        assert!(!shows(&w, OFF));
        assert_eq!((on_close(&w), w.state_mut().answer()), (chosen, None));
    }
    w.state_mut().library.settings.on_close = Some(OnClose::TurnOff);
    ask_to_close(&mut w);
    assert!(shows(&w, OFF), "it asks again");
}

#[test]
fn escape_takes_a_question_away_and_the_window_stays() {
    let backend = a_pc();
    let mut w = window_with(library(&["Rimshot"]), backend.clone());
    type_search(&mut w, "r");
    ask_to_close(&mut w);
    // Neither does Enter play what was searched for.
    press_key(&mut w, egui::Key::Enter);
    assert!(backend.pressed().is_empty());
    press_key(&mut w, egui::Key::Escape);
    assert!(!shows(&w, ASK));
    assert_eq!((on_close(&w), w.state_mut().answer()), (None, None));
    assert_eq!(value_of(&w, "Search sounds"), "r");

    // A click beside it does the same.
    ask_to_close(&mut w);
    click_at(&mut w, egui::pos2(MARGIN + 6.0, MARGIN + 6.0));
    assert!(!shows(&w, ASK));
    assert_eq!((on_close(&w), w.state_mut().answer()), (None, None));
    turn_off(&mut w);
    click_at(&mut w, egui::pos2(MARGIN + 6.0, MARGIN + 6.0));
    assert!(!shows(&w, OFF));
    assert_eq!(w.state_mut().answer(), None);

    // On the settings page, with a list open.
    click(&mut w, "Settings");
    click(&mut w, "Mic");
    turn_off(&mut w);
    press_key(&mut w, egui::Key::Escape);
    assert!(!shows(&w, OFF));
    assert!(shows(&w, "Run setup again"), "the page stays");
}

#[test]
fn turning_off_while_an_app_listens_asks_first() {
    let lists = [
        (by(&["Discord"]), off_text("Discord is", "its")),
        (
            by(&["Discord", "PUBG"]),
            off_text("Discord and PUBG are", "their"),
        ),
        (
            by(&["Discord", "PUBG", "OBS"]),
            off_text("Discord and 2 other apps are", "their"),
        ),
    ];
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    for by_x in [false, true] {
        let chosen = by_x.then_some(OnClose::TurnOff);
        w.state_mut().library.settings.on_close = chosen;
        let ask = if by_x { ask_to_close } else { turn_off };
        for (listening, text) in &lists {
            for (button, answer) in [
                ("Keep running", OnClose::KeepRunning),
                ("Turn off", OnClose::TurnOff),
            ] {
                backend.record().facts.listening = listening.clone();
                ask(&mut w);
                assert!(shows(&w, OFF) && shows(&w, text), "{text}");
                assert!(!shows(&w, ASK) && !shows(&w, ALSO));
                // The apps stay the ones from when it was asked.
                backend.record().facts.listening = by(&["Zoom"]);
                w.run_steps(2);
                assert!(shows(&w, text), "{text}");
                click(&mut w, button);
                assert!(!shows(&w, OFF));
                assert_eq!(w.state_mut().answer(), Some(answer));
                assert_eq!(on_close(&w), chosen, "nothing is remembered");
            }
        }
    }
    assert!(!backend.record().starts_with_windows);
    // Nobody would notice.
    for listening in [Listening::Nobody, Listening::NotYet] {
        backend.record().facts.listening = listening;
        for chosen in [None, Some(OnClose::KeepRunning), Some(OnClose::TurnOff)] {
            w.state_mut().library.settings.on_close = chosen;
            assert_eq!(w.state_mut().wants_to_turn_off(), Some(OnClose::TurnOff));
        }
        assert_eq!(w.state_mut().wants_to_close(), Some(OnClose::TurnOff));
    }
    w.run_steps(2);
    assert!(!shows(&w, OFF) && !shows(&w, ASK));
    // "Turn off" in the menu while a question shows changes nothing about it.
    backend.record().facts.listening = by(&["Discord"]);
    w.state_mut().library.settings.on_close = None;
    ask_to_close(&mut w);
    turn_off(&mut w);
    assert!(shows(&w, ASK) && !shows(&w, OFF));
}

#[test]
fn the_first_answer_can_lead_to_the_second_question() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    ask_to_close(&mut w);
    click(&mut w, "Turn off");
    assert!(shows(&w, OFF) && shows(&w, &off_text("Discord is", "its")));
    assert!(!shows(&w, ASK));
    assert_eq!(w.state_mut().answer(), None);
    assert_eq!(on_close(&w), Some(OnClose::TurnOff));
    click(&mut w, "Turn off");
    assert_eq!(w.state_mut().answer(), Some(OnClose::TurnOff));
    assert!(!backend.record().starts_with_windows);
}

#[test]
fn a_question_takes_the_place_of_the_one_about_a_board_and_ends_a_capture() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    click(&mut w, "+");
    w.get_by_label("Board name").type_text("Games");
    w.run_steps(2);
    ask_to_close(&mut w);
    assert_eq!(boards(&w)[1], "Games", "the name is kept");
    press_key(&mut w, egui::Key::Escape);
    ask_to_delete(&mut w, "My sounds");
    assert!(shows(&w, "Keep"));
    turn_off(&mut w);
    assert!(!shows(&w, "Keep") && shows(&w, OFF));
    press_key(&mut w, egui::Key::Escape);
    assert!(!shows(&w, "Keep"), "it doesn't come back");

    click(&mut w, "My sounds");
    let before = start_capture(&mut w, &backend);
    ask_to_close(&mut w);
    assert!(capture_was_left(&w, &backend, before));
}

#[test]
fn a_window_that_closes_takes_its_question_along() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    ask_to_close(&mut w);
    let mut w = window_of(close(w), SIZE);
    assert!(!shows(&w, ASK));
    turn_off(&mut w);
    let mut w = window_of(close(w), SIZE);
    assert!(!shows(&w, OFF));
    // And an answer that nobody has asked for.
    ask_to_close(&mut w);
    click(&mut w, "Keep running");
    let mut w = window_of(close(w), SIZE);
    assert_eq!(w.state_mut().answer(), None);
}

#[test]
fn the_note_about_the_icon_comes_once() {
    assert_eq!(
        STILL_RUNNING,
        "The soundboard is still running. Click its icon to open it."
    );
    let backend = a_pc();
    let mut app = app(empty(), LoadNote::Fine, backend.clone());
    assert!(app.tells_about_icon());
    assert!(!app.tells_about_icon());
    app.close();
    assert!(saved(&backend).settings.told_about_icon);
    let mut app = support::app(saved(&backend), LoadNote::Fine, backend);
    assert!(!app.tells_about_icon());
}

#[test]
fn the_closing_step_remembers_and_shows_what_is_chosen() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    open_setup_at(&mut w, CLOSING_TAB);
    for label in [CLOSING, ASK_TEXT, ALSO, "Turn off", "Keep running"] {
        assert!(shows(&w, label), "{label}");
    }
    assert!(ticked(&w, ALSO) && shows(&w, "Skip this step"));
    assert!(!shows(&w, KEPT_LINE) && !shows(&w, OFF_LINE));
    // Until something is chosen the box only waits.
    click(&mut w, ALSO);
    assert!(!ticked(&w, ALSO));
    click(&mut w, ALSO);
    assert!(ticked(&w, ALSO) && !backend.record().starts_with_windows);
    click(&mut w, "Turn off");
    assert_eq!(on_close(&w), Some(OnClose::TurnOff));
    assert!(!backend.record().starts_with_windows, "left alone");
    assert!(shows(&w, OFF_LINE) && !shows(&w, KEPT_LINE) && shows(&w, "Next"));
    assert_eq!(w.state_mut().answer(), None, "it ends nothing here");
    assert!(!shows(&w, OFF));
    // From now on the box shows what Windows does, and counts at once.
    assert!(!ticked(&w, ALSO));
    backend.record().starts_with_windows = true;
    w.run_steps(2);
    assert!(ticked(&w, ALSO));
    click(&mut w, ALSO);
    assert!(!backend.record().starts_with_windows);
    click(&mut w, ALSO);
    assert!(backend.record().starts_with_windows);
    click(&mut w, "Keep running");
    assert_eq!(on_close(&w), Some(OnClose::KeepRunning));
    assert!(shows(&w, KEPT_LINE) && !shows(&w, OFF_LINE));
    assert!(backend.record().starts_with_windows);
    w.check_accessibility();

    // With nothing chosen, "Keep running" does what the box says.
    for (box_ticked, before) in [(true, false), (false, true)] {
        w.state_mut().library.settings.on_close = None;
        backend.record().starts_with_windows = before;
        w.run_steps(2);
        if ticked(&w, ALSO) != box_ticked {
            click(&mut w, ALSO);
        }
        click(&mut w, "Keep running");
        assert_eq!(backend.record().starts_with_windows, box_ticked);
    }
}

#[test]
fn the_settings_change_what_closing_does_and_the_start_with_windows() {
    let backend = a_pc();
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    let below = |w: &Window, top: &str, bottom: &str| {
        w.get_by_label(top).rect().top() < w.get_by_label(bottom).rect().top()
    };
    let group = "When you close the window";
    assert!(below(&w, "Your apps", group) && below(&w, group, "Sounds"));
    assert!(shows(&w, "It starts without its window."));
    assert_eq!(value_of(&w, CLOSING_LIST), ASKS);
    assert!(!ticked(&w, START));
    backend.record().starts_with_windows = true;
    w.run_steps(2);
    assert!(ticked(&w, START), "what Windows does");
    click(&mut w, START);
    assert!(!backend.record().starts_with_windows);
    click(&mut w, START);
    assert!(backend.record().starts_with_windows);

    click(&mut w, CLOSING_LIST);
    assert!(shows(&w, ASKS) && shows(&w, KEEPS));
    click_in_list(&mut w, TURNS);
    assert_eq!(on_close(&w), Some(OnClose::TurnOff));
    assert_eq!(value_of(&w, CLOSING_LIST), TURNS);
    click(&mut w, CLOSING_LIST);
    assert!(!shows(&w, ASKS), "there is no way back to it");
    click_in_list(&mut w, KEEPS);
    assert_eq!(on_close(&w), Some(OnClose::KeepRunning));
    assert_eq!(value_of(&w, CLOSING_LIST), KEEPS);
    assert!(backend.record().starts_with_windows, "left alone");
    w.check_accessibility();
    w.state_mut().close();
    assert_eq!(
        saved(&backend).settings.on_close,
        Some(OnClose::KeepRunning)
    );
}

#[test]
fn a_start_with_windows_that_is_refused_is_said() {
    let backend = a_pc();
    backend.record().cant_change_start = true;
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    assert!(!shows(&w, CANT_START));
    click(&mut w, START);
    assert!(shows(&w, CANT_START) && !ticked(&w, START));

    backend.record().starts_with_windows = true;
    let mut w = window_with(empty(), backend.clone());
    click(&mut w, "Settings");
    click(&mut w, START);
    assert!(shows(&w, STILL_STARTS) && ticked(&w, START));

    backend.record().starts_with_windows = false;
    let mut w = window_with(empty(), backend.clone());
    ask_to_close(&mut w);
    click(&mut w, "Keep running");
    assert!(shows(&w, CANT_START));
    // The rest of the answer counts.
    assert_eq!(on_close(&w), Some(OnClose::KeepRunning));
    assert_eq!(w.state_mut().answer(), Some(OnClose::KeepRunning));
}

// ---- without the window ----

/// Runs the app without a window on a thread of its own, until it's turned off.
fn run_hidden(mut app: App<FakeBackend>) -> JoinHandle<App<FakeBackend>> {
    thread::spawn(move || {
        run(
            &mut app,
            true,
            || unreachable!("nobody wants a window"),
            |_| unreachable!("no window has closed"),
            || {},
        )
        .unwrap();
        app
    })
}

/// "Turn off" while nobody listens, so that there is nothing to ask.
fn end(wishes: &Wishes, backend: &FakeBackend) {
    backend.record().facts.listening = Listening::Nobody;
    wishes.send(Wish::TurnOff);
}

/// How much the thread has worked so far. This stands still while it sleeps.
fn work_of<T>(thread: &JoinHandle<T>) -> u64 {
    let mut cycles = 0;
    unsafe { QueryThreadCycleTime(HANDLE(thread.as_raw_handle()), &mut cycles) }.unwrap();
    cycles
}

/// What is on the disk by now. Unlike `saved` this tidies nothing up there, so that an import can
/// go on meanwhile.
fn on_disk(backend: &FakeBackend) -> Library {
    let json = fs::read(backend.folder().join("data/library.json"));
    serde_json::from_slice(&json.unwrap_or_default()).unwrap_or_default()
}

#[test]
fn without_a_window_nothing_wakes_it_up_for_nothing() {
    let backend = FakeBackend::new();
    let app = app(with_hotkeys(), LoadNote::Fine, backend.clone());
    let wishes = app.wishes();
    let hidden = run_hidden(app);
    let so_far = || (backend.record().device_calls, work_of(&hidden));
    let rests_for = |time| {
        let before = so_far();
        thread::sleep(time);
        so_far() == before
    };
    // It loads the sounds, and saves half a second later what the first look has found.
    wait_for("rest", || rests_for(Duration::from_millis(700)));
    assert_eq!(backend.record().put.len(), 3);
    assert!(last_hotkeys(&backend).contains(&(HotkeyAction::Pad(PadId(2)), "F9".into())));
    assert!(rests_for(Duration::from_secs(1)));
    let (before, _) = so_far();

    backend.tell_news();
    wait_for("tick", || backend.record().device_calls > before);
    end(&wishes, &backend);
    hidden.join().unwrap();
}

#[test]
fn an_import_goes_on_without_the_window() {
    let backend = FakeBackend::new();
    let files = [fixture(&backend, "one.wav"), fixture(&backend, "two.wav")];
    backend.record().let_through = Some(0);
    let mut w = window_with(empty(), backend.clone());
    drop_files(&mut w, &files);
    let app = close(w);
    let wishes = app.wishes();
    let hidden = run_hidden(app);
    // Nothing else is due any more when the import has news.
    thread::sleep(Duration::from_millis(300));
    assert!(on_disk(&backend).boards[0].pads.is_empty());
    backend.record().let_through = None;
    wait_for("sounds on the disk", || {
        on_disk(&backend).boards[0].pads.len() == 2
    });
    end(&wishes, &backend);
    let w = window_of(hidden.join().unwrap(), SIZE);
    assert_eq!(names(&w, 0), ["one", "two"]);
}

#[test]
fn a_change_is_saved_without_the_window() {
    let backend = a_pc();
    backend.record().facts.listening = Listening::NotYet;
    let app = app(empty(), LoadNote::Fine, backend.clone());
    let wishes = app.wishes();
    let hidden = run_hidden(app);
    wait_for("tick", || backend.record().device_calls > 0);
    thread::sleep(Duration::from_millis(100));
    backend.record().facts.listening = by(&["Discord"]);
    backend.record().devices.last_real_mic = Some("headset".into());
    backend.tell_news();
    wait_for("both on the disk", || {
        let settings = on_disk(&backend).settings;
        settings.app_has_listened && settings.last_real_mic.as_deref() == Some("headset")
    });
    assert!(!on_disk(&backend).settings.muted);
    backend.record().muted = true;
    backend.tell_news();
    wait_for("mute on the disk", || on_disk(&backend).settings.muted);
    end(&wishes, &backend);
    hidden.join().unwrap();
}

/// A shutdown, or an installer that needs a file which the soundboard has open.
#[test]
fn windows_ends_it_with_everything_saved() {
    let backend = FakeBackend::new();
    let mut app = app(empty(), LoadNote::Fine, backend.clone());
    let (all_saved, saved) = mpsc::channel();
    let seen = backend.clone();
    let ending = move || assert_eq!(seen.record().closed, 0, "a crash can come from closing");
    let session_end = on_session_end(end_with_windows(&app, ending, saved));
    let running = thread::spawn(move || {
        let look = || unreachable!("nobody wants a window");
        run(&mut app, true, look, |_| {}, || {}).unwrap();
        app.close();
        let _ = all_saved.send(());
    });
    wait_for("tick", || backend.record().device_calls > 0);
    // A change from just before.
    backend.record().muted = true;
    session_end.pretend_windows_is_closing();
    assert!(on_disk(&backend).settings.muted);
    assert_eq!(backend.record().closed, 1);
    wait_for("end", || running.is_finished());
    running.join().unwrap();
}

/// When Windows' sound hangs, closing it can take for ever.
#[test]
fn a_sound_that_hangs_doesnt_keep_windows_from_having_a_change_saved() {
    let backend = FakeBackend::new();
    let (hanging, hangs) = mpsc::channel();
    backend.record().close_hangs = Some(hangs);
    let mut app = app(empty(), LoadNote::Fine, backend.clone());
    let (all_saved, saved) = mpsc::channel();
    let session_end = on_session_end(end_with_windows(&app, || {}, saved));
    let running = thread::spawn(move || {
        let look = || unreachable!("nobody wants a window");
        run(&mut app, true, look, |_| {}, || {}).unwrap();
        app.close();
        let _ = all_saved.send(());
    });
    wait_for("tick", || backend.record().device_calls > 0);
    // A change from just before.
    backend.record().muted = true;
    let start = Instant::now();
    session_end.pretend_windows_is_closing();
    let took = start.elapsed().as_secs_f32();
    assert!(took < 3.0, "{took} s");
    assert!(on_disk(&backend).settings.muted);
    assert_eq!(backend.record().closed, 1);
    drop(hanging);
    wait_for("end", || running.is_finished());
    running.join().unwrap();
}

#[test]
fn windows_never_waits_longer_than_two_seconds() {
    // Nobody runs this one, so it never gets anywhere.
    let app = app(empty(), LoadNote::Fine, FakeBackend::new());
    let (_all_saved, saved) = mpsc::channel();
    let session_end = on_session_end(end_with_windows(&app, || {}, saved));
    let start = Instant::now();
    session_end.pretend_windows_is_closing();
    let took = start.elapsed().as_secs_f32();
    assert!((1.9..3.0).contains(&took), "{took} s");
}

#[test]
fn a_save_that_fails_at_closing_is_tried_again_without_the_window() {
    let backend = FakeBackend::new();
    let in_the_way = backend.folder().join("data/library.json.tmp");
    let mut w = window_with(empty(), backend.clone());
    fs::create_dir_all(&in_the_way).unwrap();
    click(&mut w, "+");
    let app = close(w);
    let wishes = app.wishes();
    let hidden = run_hidden(app);
    thread::sleep(Duration::from_millis(300));
    fs::remove_dir(&in_the_way).unwrap();
    wait_for("second try", || on_disk(&backend).boards.len() == 2);
    end(&wishes, &backend);
    hidden.join().unwrap();
}

#[test]
fn a_deleted_pads_file_goes_without_the_window() {
    let backend = FakeBackend::new();
    let file = backend.store().sounds_dir().join("1.wav");
    fs::write(&file, "a copy").unwrap();
    let mut w = tall(library(&["Air horn", "Rimshot"]), &backend);
    open_settings(&mut w, "Air horn");
    click(&mut w, "Delete");
    let app = close(w);
    let wishes = app.wishes();
    let hidden = run_hidden(app);
    wait_for("end of the file", || !file.exists());
    // After that there is nothing left to wake up for.
    thread::sleep(Duration::from_millis(1_500));
    let before = work_of(&hidden);
    thread::sleep(Duration::from_millis(1_500));
    assert_eq!(work_of(&hidden), before);
    end(&wishes, &backend);
    hidden.join().unwrap();
}

#[test]
fn closing_the_window_saves_and_ends_a_capture() {
    let backend = FakeBackend::new();
    let mut w = tall(with_hotkeys(), &backend);
    let before = start_capture(&mut w, &backend);
    let mut w = window_of(close(w), TALL);
    assert!(capture_was_left(&w, &backend, before));

    // A name that is still being typed counts, and is saved at once.
    click(&mut w, "+");
    w.get_by_label("Board name").type_text("Games");
    w.run_steps(2);
    let app = close(w);
    assert_eq!(saved(&backend).boards[1].name, "Games");

    // A question is as good as answered with Keep.
    let mut w = window_of(app, TALL);
    ask_to_delete(&mut w, "My sounds");
    assert!(shows(&w, "Keep"));
    let mut w = window_of(close(w), TALL);
    assert!(!shows(&w, "Keep"));
    assert_eq!(boards(&w), ["My sounds", "Games"]);

    // Nobody could stop a preview without the window.
    click(&mut w, "My sounds");
    open_settings(&mut w, "Rimshot");
    click(&mut w, "Preview");
    assert_eq!(backend.record().preview, Some(PadId(3)));
    close(w);
    assert_eq!(backend.record().preview, None);
}

#[test]
fn a_new_window_shows_what_was_open() {
    let backend = a_pc();
    let mut w = window_with(two_boards(), backend.clone());
    wait_until(&mut w, "both sounds", |w| {
        w.state().backend.record().put.len() == 2
    });
    let registered = backend.record().hotkeys.len();
    open_settings(&mut w, "Rimshot");
    let mut w = window_of(close(w), SIZE);
    assert!(panel_is_open(&w));
    assert_eq!(value_of(&w, "Name"), "Rimshot");
    let case = egui::Color32::from_rgb(0x1C, 0x1F, 0x1E);
    assert_eq!(w.ctx.global_style().visuals.panel_fill, case);
    let medium = egui::FontFamily::Name("medium".into());
    let has_medium = |fonts: &mut egui::epaint::FontsView<'_>| {
        fonts.definitions().families.contains_key(&medium)
    };
    assert!(w.ctx.fonts_mut(has_medium));

    click(&mut w, "Music");
    let mut w = window_of(close(w), SIZE);
    assert!(shows(&w, "Drag sound files here, or press Add sounds."));

    click(&mut w, "Settings");
    let mut w = window_of(close(w), SIZE);
    assert!(shows(&w, "Open sound settings"));
    click(&mut w, "Run setup again");
    click(&mut w, STREAM_TAB);
    let w = window_of(close(w), SIZE);
    assert!(shows(&w, "Set up the soundboard"));
    assert!(w.query_by_label_contains("OBS").is_some());

    // All of that is the same app: nothing was loaded or registered again.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(backend.record().put.len(), 2);
    assert_eq!(backend.record().hotkeys.len(), registered);
}

#[test]
fn a_new_window_starts_with_the_loudness_of_now() {
    let backend = a_pc();
    let mut app = app(empty(), LoadNote::Fine, backend.clone());
    let ctx = egui::Context::default();
    app.set_window(&eframe::CreationContext::_new_kittest(ctx.clone()));
    // What was loud since the last window is over.
    assert_eq!(backend.record().level_calls, 1);
    // And the first frame has the fonts already.
    let case = egui::Color32::from_rgb(0x1C, 0x1F, 0x1E);
    assert_eq!(ctx.global_style().visuals.panel_fill, case);
}

/// The app's next window, which eframe has just made.
fn next_window(mut app: App<FakeBackend>) -> Window {
    let ctx = egui::Context::default();
    app.set_window(&eframe::CreationContext::_new_kittest(ctx));
    window_of(app, SIZE)
}

/// The colour that this text is drawn in.
fn ink_of(window: &Window, text: &str) -> egui::Color32 {
    let mut shapes = window.output().shapes.iter();
    let ink = shapes.find_map(|clipped| match &clipped.shape {
        egui::Shape::Text(shape) if shape.galley.text() == text => {
            Some(shape.galley.job.sections[0].format.color)
        }
        _ => None,
    });
    ink.unwrap_or_else(|| panic!("{text} isn't drawn"))
}

#[test]
fn a_key_that_another_program_had_is_tried_again_in_the_next_window() {
    const DEAD: [&str; 3] = [
        "Air horn, its hotkey F9 doesn't work",
        "Mute mic, its hotkey F7 doesn't work",
        "Stop all, its hotkey F8 doesn't work",
    ];
    let backend = FakeBackend::new();
    for key in ["F9", "F7", "F8"] {
        backend.taken_elsewhere(key);
    }
    let mut library = library(&["Air horn", "Rimshot"]);
    library.boards[0].pads[0].hotkey = Some("F9".into());
    library.boards[0].pads[1].hotkey = Some("F10".into());
    let w = next_window(app(library, LoadNote::Fine, backend.clone()));
    // What doesn't work is fainter than what does, and has it in its name.
    for (name, key) in DEAD.into_iter().zip(["F9", "F7", "F8"]) {
        assert!(shows(&w, name), "{name}");
        assert!(ink_of(&w, key).a() < ink_of(&w, "F10").a(), "{key}");
    }
    assert!(shows(&w, "Rimshot"));

    // The other program is still there. That has been said already.
    let app = close(w);
    let asked = backend.record().hotkeys.len();
    let w = next_window(app);
    assert_eq!(backend.record().hotkeys.len(), asked + 1);
    assert!(DEAD.into_iter().all(|name| shows(&w, name)));

    let app = close(w);
    backend.record().refused.clear();
    let w = next_window(app);
    assert!(shows(&w, "Air horn") && shows(&w, "Mute mic") && shows(&w, "Stop all"));
    for key in ["F9", "F7", "F8"] {
        assert_eq!(ink_of(&w, key), ink_of(&w, "F10"), "{key}");
    }
    // There's no need to ask any more.
    let asked = backend.record().hotkeys.len();
    let _w = next_window(close(w));
    assert_eq!(backend.record().hotkeys.len(), asked);
}

/// Without one the devices can close, as far as the window is concerned.
#[test]
fn the_backend_hears_when_there_is_a_window() {
    let backend = a_pc();
    let mut app = app(empty(), LoadNote::Fine, backend.clone());
    assert!(backend.record().shows.is_empty());
    for windows in 1..=2 {
        let ctx = egui::Context::default();
        app.set_window(&eframe::CreationContext::_new_kittest(ctx));
        assert_eq!(backend.record().shows.last(), Some(&true));
        app.leave_window();
        assert_eq!(backend.record().shows.last(), Some(&false));
        assert_eq!(backend.record().shows.len(), 2 * windows);
    }
}

// ---- the exe ----

/// Only looks into the file. Nothing in it runs.
#[test]
fn the_exe_has_the_icon_in_every_size_its_name_and_its_version() {
    let exe = HSTRING::from(env!("CARGO_BIN_EXE_Soundboard"));
    let file = unsafe { LoadLibraryExW(&exe, None, LOAD_LIBRARY_AS_DATAFILE) }.unwrap();
    let first_of = |kind: PCWSTR| unsafe {
        let found = FindResourceW(Some(file), PCWSTR(ptr::without_provenance(1)), kind);
        let data = LockResource(LoadResource(Some(file), found).unwrap());
        slice::from_raw_parts(
            data.cast::<u16>(),
            SizeofResource(Some(file), found) as usize / 2,
        )
    };
    // Three numbers say what it is, and seven belong to each picture. Its width is in the first
    // of them, together with its height.
    let icon = first_of(RT_GROUP_ICON);
    let widths: Vec<u32> = icon[3..].chunks(7).map(|one| one[0].into()).collect();
    assert_eq!(widths, SIZES.map(|size| size % 256 * 0x101));

    let words = String::from_utf16_lossy(first_of(RT_VERSION)).replace('\0', "");
    for expected in [
        "FileDescriptionSoundboard",
        concat!("FileVersion", env!("CARGO_PKG_VERSION")),
    ] {
        assert!(words.contains(expected), "{words}");
    }
    unsafe { FreeLibrary(file) }.unwrap();
}

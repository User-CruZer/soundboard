// Keeps a console window from opening behind the app in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::ViewportBuilder;
use soundboard::app::{App, Wish};
use soundboard::audio::{Engine, EngineOptions};
use soundboard::backend::{Backend, RealBackend, apply_settings};
use soundboard::library::Store;
use soundboard::log;
use soundboard::running::{CANT_OPEN, end_with_windows, run};
use soundboard::status::status_line;
use soundboard::system::again::{APP, HIDDEN, Over, last_crash, look_after, started_again};
use soundboard::system::autostart::Autostart;
use soundboard::system::session_end::on_session_end;
use soundboard::system::single::claim;
use soundboard::system::tray::{Pick, Tray};
use soundboard::system::{crash, tell};
use std::env;
use std::ffi::OsString;
use std::sync::mpsc;

fn main() {
    // `args` would panic on one that isn't Unicode, and that would count as a crash.
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    let has = |wanted: &str| arguments.iter().any(|argument| argument == wanted);
    if !has(APP) {
        return stay_with_it(&arguments);
    }
    if soundboard(has(HIDDEN), last_crash(&arguments)) {
        // At once, with 0. Otherwise the DLLs of the sound and graphics drivers would still run
        // their own code on the way out, and a crash there would bring the soundboard back.
        // Everything of its own is gone by now.
        crash::end_now();
    }
}

/// What the user opens: it runs the soundboard as a second process and waits for it.
fn stay_with_it(arguments: &[OsString]) {
    let over = match env::current_exe() {
        Ok(exe) => look_after(&exe, arguments),
        Err(error) => Over::DidntStart(error),
    };
    match over {
        Over::Ended => {}
        Over::CrashedTooOften(code) => {
            // The next one notes how the last one ended, and after this one there is none.
            log::start(&Store::default_dir());
            log::note(format_args!("The third crash, with {code:#X}."));
            tell(
                "The soundboard has crashed three times, so it's off now.\nOpen it again to try \
                 once more. %APPDATA%\\Soundboard\\log.txt says what happened.",
            );
        }
        Over::DidntStart(error) => tell(&format!("The soundboard couldn't start.\n{error}")),
    }
}

/// `hidden`: it starts without its window. `last_crash`: the exit code of the one before, if that
/// has crashed. True once it has got as far as running, also if its first window couldn't open:
/// either way it ends on purpose then. False if it never got that far.
fn soundboard(hidden: bool, last_crash: Option<&str>) -> bool {
    crash::prepare();
    // First of all, because the log, the settings and the devices are the running one's.
    let the_one = match claim(hidden) {
        Ok(Some(the_one)) => the_one,
        Ok(None) => return false,
        Err(why) => {
            tell(&why);
            return false;
        }
    };
    let folder = Store::default_dir();
    log::start(&folder);
    if let Some(code) = last_crash {
        log::note(format_args!(
            "Started again. The one before ended with {code}."
        ));
    }
    // Only the one that runs does this: a copy somewhere else mustn't take the entry over.
    if let Ok(exe) = env::current_exe() {
        Autostart::new(&exe).keep_up();
    }
    let store = match Store::open(folder.clone()) {
        Ok(store) => store,
        Err(error) => {
            // The next try doesn't have to wait until the user has read this.
            drop(the_one);
            tell(&format!(
                "The soundboard couldn't open its folder.\n{error}"
            ));
            return false;
        }
    };
    let (library, note) = store.load();

    let engine = Engine::start(EngineOptions {
        sounds_dir: store.sounds_dir(),
        mic: library.settings.mic.clone(),
        headphones: library.settings.headphones.clone(),
        last_real_mic: library.settings.last_real_mic.clone(),
        tone_instead_of_mic: false,
        no_headphones: false,
        window: !hidden,
    });
    let after_crash = last_crash.is_some();
    apply_settings(engine.shared(), &library.settings, after_crash);
    let backend = RealBackend::new(engine, folder, library.settings.app_has_listened);
    let mut app = App::new(library, note, store, backend.clone());
    let (all_saved, saved) = mpsc::channel();
    let _session_end = on_session_end(end_with_windows(&app, crash::ending_on_purpose, saved));
    let icon = icon(&app);
    if after_crash {
        icon.say(started_again(backend.muted()));
    }

    let look = || {
        ViewportBuilder::default()
            .with_title("Soundboard")
            .with_inner_size([960.0, 560.0])
            .with_min_inner_size([720.0, 420.0])
    };
    let say = |text: &str| icon.say(text);
    let ended = run(&mut app, hidden, look, say, crash::ending_on_purpose);
    // Also on the way on which the first window couldn't open.
    crash::ending_on_purpose();
    // Everything is saved before the devices close, which can take a while. The icon goes at
    // once, and the next soundboard can only start when all of this is done.
    app.close();
    let _ = all_saved.send(()); // Windows may be waiting for it
    drop(icon);
    backend.close();
    app.delete_leftovers();
    drop(the_one);
    if let Err(error) = ended {
        tell(&format!("{CANT_OPEN}\n{error}"));
    }
    // The icon and the place for one copy are gone already, the rest goes as this returns.
    true
}

/// The icon beside the clock. What it does for the sound doesn't wait for the app.
fn icon(app: &App<RealBackend>) -> Tray {
    let (wishes, picked) = (app.wishes(), app.backend.clone());
    let (seen, asked) = (picked.clone(), picked.clone());
    Tray::start(
        move || format!("Soundboard\n{}", status_line(&seen.facts()).text),
        move || asked.muted(),
        move |pick| match pick {
            Pick::Open => wishes.send(Wish::Open),
            Pick::MuteMic(muted) => picked.set_muted(muted),
            Pick::StopAll => picked.stop_all(),
            Pick::TurnOff => wishes.send(Wish::TurnOff),
        },
    )
}

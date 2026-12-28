//! Pictures of the window, drawn without opening one. Run them with
//! `cargo test --test look -- --ignored` and look at `target/look/*.png`.

mod support;

use eframe::egui;
use egui_kittest::kittest::Queryable;
use soundboard::audio::Playing;
use soundboard::backend::Slider;
use soundboard::hotkeys::Captured;
use soundboard::library::{Library, LoadNote, Pad, PadColor, PadId};
use soundboard::status::Listening;
use std::path::Path;
use support::*;

/// A made-up waveform, a bit different with each seed.
fn wave(shape: &str, seed: &mut u64) -> Vec<u8> {
    let hump = |t: f64, at: f64, width: f64| (-(t - at).powi(2) * width).exp();
    (0..28)
        .map(|bar| {
            let t = f64::from(bar) / 27.0;
            let value = match shape {
                "burst" => {
                    if t % 0.34 < 0.25 {
                        1.0 - 0.25 * t
                    } else {
                        0.1
                    }
                }
                "rise" => 0.12 + 0.88 * t * t,
                "hits" => hump(t, 0.08, 300.0)
                    .max(0.8 * hump(t, 0.32, 300.0))
                    .max(hump(t, 0.7, 60.0)),
                "swell" => (std::f64::consts::PI * (t * 1.02).min(1.0))
                    .sin()
                    .max(0.0)
                    .powf(0.6),
                "pulse" => 0.15 + 0.8 * (t * std::f64::consts::PI * 4.5).sin().abs(),
                "flat" => {
                    if t > 0.92 {
                        0.25
                    } else {
                        0.95
                    }
                }
                "steps" => 0.3 + 0.23 * (t * 4.0).floor(),
                "fall" => {
                    let part = ((t * 4.0).floor() as usize).min(3);
                    [0.95, 0.8, 0.65, 0.9][part] * (1.0 - 0.45 * (t * 4.0 % 1.0))
                }
                _ => (-3.2 * t).exp(),
            };
            *seed = *seed * 16807 % 2_147_483_647;
            let random = *seed as f64 / 2_147_483_647.0;
            ((value * (0.68 + 0.32 * random)).clamp(0.07, 1.0) * 255.0) as u8
        })
        .collect()
}

/// Three made-up boards.
fn mockup() -> Library {
    use PadColor::{Amber, Iris, Lime, Mint, Rose, Sand, Sky, Tomato};
    #[rustfmt::skip]
    let memes = [
        ("Air horn", Tomato, "Numpad1", 1.4, "burst"), ("Drum roll", Amber, "Numpad2", 3.2, "rise"),
        ("Rimshot", Amber, "Numpad3", 0.9, "hits"), ("Applause", Mint, "Numpad4", 4.8, "swell"),
        ("Crickets", Lime, "Numpad5", 5.5, "pulse"), ("Wrong buzzer", Tomato, "Numpad6", 0.8, "flat"),
        ("Level up", Sky, "Numpad7", 1.6, "steps"), ("Record scratch", Sand, "Numpad8", 1.1, "hits"),
        ("Suspense", Iris, "Numpad9", 6.0, "rise"), ("Boing", Lime, "F9", 0.7, "decay"),
        ("Sad trombone", Sky, "F10", 3.4, "fall"), ("Evil laugh", Rose, "F11", 2.7, "pulse"),
    ];
    let mut seed = 7;
    let mut library = Library::default();
    library.settings.setup_done = true;
    library.settings.mic_level = 76;
    library.settings.soundboard_level = 64;
    library.boards[0].name = "Memes".into();
    library.boards[0].pads = (1..)
        .zip(memes)
        .map(|(id, (name, color, hotkey, seconds, shape))| {
            let frames = (seconds * 48_000.0) as u32;
            Pad {
                color,
                hotkey: Some(hotkey.into()),
                end: frames,
                frames,
                wave: wave(shape, &mut seed),
                ..pad(id, name)
            }
        })
        .collect();
    library.add_board("Music");
    library.add_board("Stream");
    library
}

/// Saves the picture to `target/look`, and checks that something is on it.
fn picture(window: &mut Window, name: &str) {
    let image = window.render().unwrap();
    // Without the harness's own margin, which makes it the size of the real window.
    let margin = MARGIN as u32;
    let (width, height) = (image.width() - 2 * margin, image.height() - 2 * margin);
    let image = image::imageops::crop_imm(&image, margin, margin, width, height).to_image();
    let first = image.get_pixel(0, 0);
    assert!(
        image.pixels().any(|pixel| pixel != first),
        "{name} is blank"
    );
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/look");
    std::fs::create_dir_all(&folder).unwrap();
    image.save(folder.join(format!("{name}.png"))).unwrap();
}

fn drawn(library: Library, backend: FakeBackend, size: [f32; 2]) -> Window {
    // Where the Speaker slider stands.
    backend.record().sliders[Slider::Speaker as usize] = 58;
    let mut window = window_of(app(library, LoadNote::Fine, backend), size);
    window.run_steps(6);
    window
}

fn a_full_board_with_two_pads_playing() {
    let backend = FakeBackend::new();
    let mut record = backend.record();
    // Something on the Speaker and Mic meters, and some sound from the pads.
    (record.speaker_level, record.mic_level, record.level) = (0.025, 0.07, 0.2);
    record.playing = vec![
        Playing {
            pad: PadId(2),
            position: 0.45,
            seconds_left: 1.8,
        },
        Playing {
            pad: PadId(9),
            position: 0.7,
            seconds_left: 1.8,
        },
    ];
    drop(record);
    let mut window = drawn(mockup(), backend, SIZE);
    window.get_by_label("Rimshot").hover();
    window.run_steps(2);
    picture(&mut window, "full");
}

fn a_muted_mic() {
    let backend = FakeBackend::new();
    let mut record = backend.record();
    record.muted = true;
    record.speaker_level = 0.025;
    drop(record);
    let mut window = drawn(mockup(), backend, SIZE);
    picture(&mut window, "muted");
}

fn an_empty_board() {
    let mut window = drawn(empty(), FakeBackend::new(), SIZE);
    picture(&mut window, "empty");
}

/// As the first run leaves the board, once the guide is through.
fn the_starter_sounds() {
    for (size, name) in [
        (SIZE_OPENED, "starters"),
        ([720.0, 420.0], "starters-small"),
    ] {
        let app = app(empty(), LoadNote::FirstRun, a_pc());
        let mut window = window_of(app, size);
        wait_until(&mut window, "six sounds", |window| {
            window.state().library.boards[0].pads.len() == 6
        });
        window.run_steps(6);
        picture(&mut window, name);
    }
}

fn a_search() {
    let mut window = drawn(mockup(), FakeBackend::new(), SIZE);
    window.get_by_label("Search sounds").focus();
    window.run_steps(1);
    window.get_by_label("Search sounds").type_text("r");
    window.run_steps(3);
    picture(&mut window, "search");
}

fn the_smallest_window_with_long_texts() {
    let backend = FakeBackend::new();
    let mut record = backend.record();
    record.facts.other_output = Some("Speakers (Realtek High Definition Audio)".into());
    record
        .broken
        .insert(PadId(1), soundboard::audio::ClipError::Missing);
    drop(record);
    let mut library = mockup();
    library.boards[0].pads[1].name = "A very long sound name that never ends".into();
    let mut window = drawn(library, backend, [720.0, 420.0]);
    picture(&mut window, "small");
}

fn the_menu_the_question_and_a_name_being_typed() {
    let mut window = drawn(mockup(), FakeBackend::new(), SIZE);
    window.get_by_label("Memes").click_secondary();
    window.run_steps(3);
    picture(&mut window, "menu");
    window.get_by_label("Delete board").click();
    window.run_steps(3);
    picture(&mut window, "question");
    window.get_by_label("Keep").click();
    window.run_steps(3);
    window.get_by_label("+").click();
    window.run_steps(3);
    picture(&mut window, "rename");
}

fn many_boards_in_a_small_window() {
    let mut library = mockup();
    for name in ["Game night", "Reactions", "Songs for the break", "Alerts"] {
        library.add_board(name);
    }
    let mut window = drawn(library.clone(), FakeBackend::new(), [720.0, 420.0]);
    picture(&mut window, "boards");
    // The last one opened, so that the start is what is cut off.
    let mut window = drawn(library, FakeBackend::new(), [720.0, 420.0]);
    for name in [
        "Game night",
        "Reactions",
        "Songs for the break",
        "Alerts",
        "+",
    ] {
        window.get_by_label(name).click();
        window.run_steps(3);
    }
    window.key_press(egui::Key::Enter);
    window.run_steps(4);
    picture(&mut window, "boards-end");
}

fn the_settings_of_a_pad() {
    // As the window opens.
    let mut window = drawn(mockup(), FakeBackend::new(), [960.0, 560.0]);
    window.get_by_label("Air horn").click_secondary();
    window.run_steps(3);
    picture(&mut window, "settings");
    // All of it at once, in a window high enough.
    let mut window = drawn(mockup(), FakeBackend::new(), [960.0, 900.0]);
    window.get_by_label("Boing").click_secondary();
    window.run_steps(3);
    picture(&mut window, "settings-all");
    window.get_by_label("Press again").click();
    window.run_steps(3);
    picture(&mut window, "settings-list");
}

fn the_settings_with_messages() {
    let backend = FakeBackend::new();
    backend.taken_elsewhere("F12");
    let mut window = drawn(mockup(), backend.clone(), [960.0, 900.0]);
    window.get_by_label("Boing").click_secondary();
    window.run_steps(3);
    window.get_by_label("Hotkey").click();
    window.run_steps(3);
    picture(&mut window, "settings-catching");
    backend.answer(Captured::NotAllowed);
    window.run_steps(3);
    // Until then the window ignores the keyboard.
    std::thread::sleep(std::time::Duration::from_millis(300));
    window.run_steps(2);
    window.get_by_label("End").focus();
    for _ in 0..3 {
        window.run_steps(1);
    }
    for _ in 0..30 {
        window.key_press(egui::Key::ArrowLeft);
        window.run_steps(1);
    }
    window.get_by_label("Loop").click();
    window.get_by_label("Preview").click();
    window.run_steps(3);
    picture(&mut window, "settings-note");
    window.get_by_label("Delete").click();
    window.run_steps(3);
    picture(&mut window, "deleted");

    let backend = FakeBackend::new();
    backend
        .record()
        .broken
        .insert(PadId(1), soundboard::audio::ClipError::Missing);
    let mut window = drawn(mockup(), backend, [720.0, 420.0]);
    window.get_by_label("Air horn").click_secondary();
    window.run_steps(3);
    picture(&mut window, "settings-small");
}

fn scroll_to_the_end(window: &mut Window) {
    window.hover_at(egui::pos2(300.0, 250.0));
    for _ in 0..4 {
        window.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -600.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        window.run_steps(3);
    }
}

fn click(window: &mut Window, label: &str) {
    window.get_by_label(label).click();
    window.run_steps(3);
}

fn by(apps: &[&str]) -> Listening {
    Listening::By(apps.iter().map(|app| app.to_string()).collect())
}

fn the_settings_page() {
    for (size, name) in [(SIZE_OPENED, "page"), ([720.0, 420.0], "page-small")] {
        let mut window = drawn(mockup(), a_pc(), size);
        click(&mut window, "Settings");
        picture(&mut window, name);
        scroll_to_the_end(&mut window);
        picture(&mut window, &format!("{name}-end"));
    }
    // Nobody has listened yet, and a list open.
    let backend = a_pc();
    backend.record().facts.listening = Listening::NotYet;
    let mut window = drawn(mockup(), backend, SIZE_OPENED);
    click(&mut window, "Settings");
    click(&mut window, "Mic");
    picture(&mut window, "page-list");
}

/// The bottom line for each of those who may be listening.
fn the_bottom_line() {
    for (name, listening, muted) in [
        ("line-not-yet", Listening::NotYet, false),
        ("line-nobody", Listening::Nobody, false),
        ("line-one", by(&["Discord"]), false),
        ("line-two", by(&["Discord", "PUBG"]), false),
        ("line-more", by(&["Discord", "PUBG", "OBS"]), false),
        ("line-muted", by(&["Discord", "PUBG"]), true),
        ("line-muted-nobody", Listening::Nobody, true),
    ] {
        let backend = a_pc();
        backend.record().facts.listening = listening;
        backend.record().muted = muted;
        let mut window = drawn(mockup(), backend, SIZE_OPENED);
        picture(&mut window, name);
    }
    // The longest name that there is, in the smallest window, beside a warning.
    let long = "Some Very Long Voice Chat Application 40";
    for (name, muted, into_cable) in [
        ("line-long", false, false),
        ("line-long-muted", true, false),
        ("line-long-cable", false, true),
    ] {
        let backend = a_pc();
        backend.record().facts.listening = by(&[long]);
        backend.record().facts.other_output = Some("Headphones (WH-1000XM5 Stereo)".into());
        backend.record().facts.windows_plays_into_cable = into_cable;
        backend.record().muted = muted;
        let mut window = drawn(mockup(), backend, [720.0, 420.0]);
        picture(&mut window, name);
    }
}

/// What keeps friends from hearing anything, or makes them hear too much, in the smallest window.
fn the_bottom_line_in_trouble() {
    let small = |name: &str, change: fn(&mut Record, &mut Library)| {
        let (backend, mut library) = (a_pc(), mockup());
        change(&mut backend.record(), &mut library);
        let mut window = drawn(library, backend, [720.0, 420.0]);
        picture(&mut window, name);
    };
    small("trouble-cable", |record, _| record.facts.cable_stuck = true);
    small("trouble-windows-mute", |record, _| {
        record.facts.muted_in_windows = true;
    });
    small("trouble-slider", |_, library| {
        library.settings.mic_level = 0;
    });
    small("trouble-into-cable", |record, _| {
        record.facts.windows_plays_into_cable = true;
    });
    small("trouble-administrator", |record, _| record.admin = true);
    // The longest line with a button, beside a warning.
    small("trouble-both", |record, _| {
        record.facts.muted_in_windows = true;
        record.facts.windows_plays_into_cable = true;
    });
}

/// On a dark pad, on a lit one, and on both buttons.
fn hotkeys_that_dont_work() {
    let backend = FakeBackend::new();
    for key in ["Numpad2", "F9", "F7", "F8"] {
        backend.taken_elsewhere(key);
    }
    let mut record = backend.record();
    record.muted = true;
    record.playing = vec![Playing {
        pad: PadId(2),
        position: 0.45,
        seconds_left: 1.8,
    }];
    drop(record);
    let mut window = drawn(mockup(), backend, SIZE);
    picture(&mut window, "dead-keys");
}

fn the_setup_guide() {
    let new = || {
        let mut library = mockup();
        library.settings.setup_done = false;
        library
    };
    let fresh = a_pc();
    fresh.record().facts.listening = Listening::NotYet;

    fresh.record().devices.cable = None;
    let mut window = drawn(new(), fresh.clone(), SIZE_OPENED);
    picture(&mut window, "setup-cable-missing");
    let mut used = devices();
    used.windows_output = Some("cable in".into());
    used.windows_mic = Some("cable out".into());
    fresh.record().devices = used;
    window.run_steps(3);
    picture(&mut window, "setup-cable-used");
    fresh.record().devices = devices();
    window.run_steps(3);
    picture(&mut window, "setup-cable-ready");

    fresh.record().mic_level = 0.01;
    click(&mut window, "Next");
    window.run_steps(14);
    picture(&mut window, "setup-mic-quiet");
    fresh.record().facts.muted_in_windows = true;
    window.run_steps(3);
    picture(&mut window, "setup-mic-windows-mute");
    fresh.record().facts.muted_in_windows = false;
    fresh.record().mic_level = 0.2;
    fresh.record().devices.windows_output = Some("speakers".into());
    window.run_steps(3);
    picture(&mut window, "setup-mic-heard");

    fresh.record().devices = devices();
    click(&mut window, "Next");
    picture(&mut window, "setup-apps");
    scroll_to_the_end(&mut window);
    picture(&mut window, "setup-apps-end");
    fresh.record().facts.listening = by(&["Discord"]);
    window.run_steps(3);
    picture(&mut window, "setup-apps-done");
    click(&mut window, "4 Your stream");
    picture(&mut window, "setup-stream");
    click(&mut window, "Next");
    picture(&mut window, "setup-closing");
    click(&mut window, "Keep running");
    picture(&mut window, "setup-closing-chosen");
    click(&mut window, "Next");
    picture(&mut window, "setup-try");

    fresh.record().facts.listening = Listening::NotYet;
    let mut window = drawn(new(), fresh.clone(), [720.0, 420.0]);
    picture(&mut window, "setup-small-cable");
    window.get_by_label("3 Your apps").click();
    window.run_steps(3);
    picture(&mut window, "setup-small-apps");
    scroll_to_the_end(&mut window);
    picture(&mut window, "setup-small-apps-end");
    click(&mut window, "4 Your stream");
    picture(&mut window, "setup-small-stream");
    scroll_to_the_end(&mut window);
    picture(&mut window, "setup-small-stream-end");
    click(&mut window, "5 Closing");
    picture(&mut window, "setup-small-closing");
    click(&mut window, "Turn off");
    picture(&mut window, "setup-small-closing-chosen");
}

/// Both questions about closing, and the settings' group for it.
fn closing() {
    for (size, small) in [(SIZE_OPENED, ""), ([720.0, 420.0], "-small")] {
        let backend = a_pc();
        let mut window = drawn(mockup(), backend.clone(), size);
        window.state_mut().wants_to_close();
        window.run_steps(3);
        picture(&mut window, &format!("closing-first{small}"));
        for (name, apps) in [
            ("one", &["Discord"][..]),
            ("two", &["Discord", "PUBG"]),
            (
                "more",
                &["Some Very Long Voice Chat Application 40", "PUBG", "OBS"],
            ),
        ] {
            window.key_press(egui::Key::Escape);
            window.run_steps(3);
            backend.record().facts.listening = by(apps);
            window.state_mut().wants_to_turn_off();
            window.run_steps(3);
            picture(&mut window, &format!("closing-second-{name}{small}"));
        }
        window.key_press(egui::Key::Escape);
        window.run_steps(3);
        click(&mut window, "Settings");
        window.get_by_label("Start with Windows").scroll_to_me();
        window.run_steps(6);
        picture(&mut window, &format!("page-closing{small}"));
        // As long as nothing is chosen there are three in the list.
        click(&mut window, "Closing the window");
        picture(&mut window, &format!("page-closing-list{small}"));
    }
}

/// The window as it opens.
const SIZE_OPENED: [f32; 2] = [960.0, 560.0];

/// One test, because drawing on several threads at once can crash the graphics driver.
#[test]
#[ignore = "draws pictures to look at"]
fn draw_the_pictures() {
    a_full_board_with_two_pads_playing();
    a_muted_mic();
    an_empty_board();
    the_starter_sounds();
    a_search();
    the_smallest_window_with_long_texts();
    the_menu_the_question_and_a_name_being_typed();
    many_boards_in_a_small_window();
    the_settings_of_a_pad();
    the_settings_with_messages();
    the_settings_page();
    the_bottom_line();
    the_bottom_line_in_trouble();
    hotkeys_that_dont_work();
    the_setup_guide();
    closing();
}

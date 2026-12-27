//! Starting again after a crash, with real processes. This program is its own stand-in for the
//! soundboard: it writes down how it was started and then ends the way it's told to. No part of
//! the app runs, and nothing shows. It has a `main` of its own, because the stand-in gets the
//! soundboard's arguments, which the usual one wouldn't understand.

use soundboard::system::again::{AFTER_CRASH, APP, HIDDEN, Over, look_after};
use soundboard::system::crash;
use std::ffi::OsString;
use std::io::{ErrorKind, Write as _};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, process};
use windows::Win32::System::Diagnostics::Debug::RaiseException;
use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

/// The folder that a stand-in writes into. Only a stand-in has it.
const STAND_IN: &str = "SOUNDBOARD_STAND_IN";
/// However wrong the counting goes, no stand-in is started again after this many.
const ENOUGH: usize = 8;

const TESTS: [(&str, fn()); 8] = [
    (
        "a_crash_while_ending_on_purpose_is_the_end",
        a_crash_while_ending_on_purpose_is_the_end,
    ),
    (
        "a_panic_while_ending_on_purpose_is_the_end",
        a_panic_while_ending_on_purpose_is_the_end,
    ),
    ("a_normal_end_is_the_end", a_normal_end_is_the_end),
    (
        "ended_by_another_program_is_the_end",
        ended_by_another_program_is_the_end,
    ),
    (
        "a_panic_and_a_real_crash_start_it_again_hidden",
        a_panic_and_a_real_crash_start_it_again_hidden,
    ),
    ("after_three_crashes_it_stops", after_three_crashes_it_stops),
    ("it_is_back_within_a_second", it_is_back_within_a_second),
    (
        "an_exe_that_isnt_there_is_told_about",
        an_exe_that_isnt_there_is_told_about,
    ),
];

fn main() {
    if let Some(folder) = env::var_os(STAND_IN) {
        stand_in(Path::new(&folder));
    }
    let mut filters = Vec::new();
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            // Somebody has started a stand-in without saying where it writes. It must not go on
            // to the tests, which would start more of them.
            APP => process::exit(2),
            "--test-threads" => {
                arguments.next(); // its number, which is nobody's name
            }
            "--list" | "--ignored" => {
                println!("again: nothing to run for these arguments");
                return;
            }
            option if option.starts_with('-') => {}
            _ => filters.push(argument),
        }
    }
    let wanted = |name: &str| filters.is_empty() || filters.iter().any(|part| name.contains(part));
    let mut run = 0;
    for (name, test) in TESTS {
        if wanted(name) {
            test();
            println!("test {name} ... ok");
            run += 1;
        }
    }
    println!("again: {run} of {} tests, all well", TESTS.len());
}

// ---- the stand-in ----

fn stand_in(folder: &Path) -> ! {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    write_down(folder, "starts", &format!("{arguments:?}"));
    write_down(folder, "started", &now().to_string());
    let start = lines(folder, "starts").len();
    let ends = lines(folder, "ends");
    let way = match start {
        start if start > ENOUGH => "0",
        start => &ends[start.min(ends.len()) - 1],
    };
    match way {
        // As Task Manager does it.
        "another program" => {
            let _ = unsafe { TerminateProcess(GetCurrentProcess(), 1) };
        }
        "panic" => {
            crash::prepare();
            write_down(folder, "crashing", &now().to_string());
            panic!("made up");
        }
        // As what breaks on the way out, after the user has turned it off.
        "panic on the way out" => {
            crash::prepare();
            crash::ending_on_purpose();
            panic!("made up");
        }
        // The same with a real crash, as in a driver while the devices close.
        "violation on the way out" => {
            crash::prepare();
            crash::ending_on_purpose();
            unsafe { RaiseException(0xC000_0005, 0, None) };
        }
        // An access violation, as inside a driver. `prepare` sees to it that Windows shows
        // nothing about it.
        "violation" => {
            crash::prepare();
            write_down(folder, "crashing", &now().to_string());
            unsafe { RaiseException(0xC000_0005, 0, None) };
        }
        code => process::exit(code.parse().expect("a way to end")),
    }
    unreachable!("still there after {way}");
}

fn write_down(folder: &Path, file: &str, line: &str) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(folder.join(file))
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn lines(folder: &Path, file: &str) -> Vec<String> {
    let text = fs::read_to_string(folder.join(file)).unwrap_or_default();
    text.lines().map(String::from).collect()
}

/// In microseconds, and the same clock in every process.
fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros()
}

// ---- the tests ----

/// What `look_after` has said, and what its stand-ins have written down.
struct Ran {
    over: Over,
    folder: tempfile::TempDir,
}

impl Ran {
    /// The arguments of every start.
    fn starts(&self) -> Vec<String> {
        lines(self.folder.path(), "starts")
    }

    fn times(&self, file: &str) -> Vec<u128> {
        let lines = lines(self.folder.path(), file);
        lines.iter().map(|line| line.parse().unwrap()).collect()
    }
}

/// `ends` says how the first stand-in ends, then the next one, and the last of them counts for
/// all that come after it.
fn run(ends: &[&str], arguments: &[OsString]) -> Ran {
    let folder = tempfile::tempdir().unwrap();
    fs::write(folder.path().join("ends"), ends.join("\n")).unwrap();
    // SAFETY: this program has only this thread, and `look_after` starts none.
    unsafe { env::set_var(STAND_IN, folder.path()) };
    let over = look_after(&env::current_exe().unwrap(), arguments);
    unsafe { env::remove_var(STAND_IN) };
    Ran { over, folder }
}

fn words(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

/// As a stand-in writes them down.
fn written(arguments: &[OsString]) -> String {
    format!("{arguments:?}")
}

/// How it is started after a crash with this code.
fn after(code: &str) -> String {
    written(&words(&[APP, HIDDEN, &format!("{AFTER_CRASH}={code}")]))
}

fn a_normal_end_is_the_end() {
    assert_eq!(
        [APP, HIDDEN, AFTER_CRASH],
        ["--app", "--hidden", "--after-crash"]
    );
    let mut arguments = words(&[HIDDEN, "two words", "a \"quote\"", "", r"ends\"]);
    // Half a character, which a file's name can have.
    arguments.push(OsString::from_wide(&[0x61, 0xD800]));
    let ran = run(&["0"], &arguments);
    assert!(matches!(ran.over, Over::Ended), "{:?}", ran.over);
    let mut expected = words(&[APP]);
    expected.extend(arguments);
    assert_eq!(ran.starts(), [written(&expected)]);
}

fn ended_by_another_program_is_the_end() {
    for end in ["another program", "2"] {
        let ran = run(&[end, "0"], &[]);
        assert!(matches!(ran.over, Over::Ended), "{:?}", ran.over);
        assert_eq!(ran.starts(), [written(&words(&[APP]))], "{end}");
    }
}

fn a_panic_and_a_real_crash_start_it_again_hidden() {
    let arguments = words(&["--something-new"]);
    let ran = run(&["panic", "violation", "0"], &arguments);
    assert!(matches!(ran.over, Over::Ended), "{:?}", ran.over);
    let first = written(&words(&[APP, "--something-new"]));
    assert_eq!(ran.starts(), [first, after("0x65"), after("0xC0000005")]);
}

fn a_panic_while_ending_on_purpose_is_the_end() {
    let ran = run(&["panic on the way out", "0"], &[]);
    assert!(matches!(ran.over, Over::Ended), "{:?}", ran.over);
    assert_eq!(ran.starts(), [written(&words(&[APP]))]);
}

fn a_crash_while_ending_on_purpose_is_the_end() {
    let ran = run(&["violation on the way out", "0"], &[]);
    assert!(matches!(ran.over, Over::Ended), "{:?}", ran.over);
    assert_eq!(ran.starts(), [written(&words(&[APP]))]);
}

fn after_three_crashes_it_stops() {
    let ran = run(&["panic"], &[]);
    let too_often = matches!(ran.over, Over::CrashedTooOften(0x65));
    assert!(too_often, "{:?}", ran.over);
    let first = written(&words(&[APP]));
    assert_eq!(ran.starts(), [first, after("0x65"), after("0x65")]);
}

fn it_is_back_within_a_second() {
    for end in ["panic", "violation"] {
        let ran = run(&[end, "0"], &[]);
        let (crashing, started) = (ran.times("crashing"), ran.times("started"));
        let took = Duration::from_micros((started[1] - crashing[0]) as u64);
        println!("after a {end} the next one runs {took:.1?} later");
        assert!(took < Duration::from_secs(1), "{took:?}");
    }
}

fn an_exe_that_isnt_there_is_told_about() {
    let gone = PathBuf::from(r"C:\no such folder\Soundboard.exe");
    match look_after(&gone, &[]) {
        Over::DidntStart(error) => assert_eq!(error.kind(), ErrorKind::NotFound),
        over => panic!("{over:?}"),
    }
}

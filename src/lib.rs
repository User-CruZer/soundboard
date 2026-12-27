//! A Windows soundboard. `main.rs` starts it; the parts live in this library.

pub mod app;
pub mod audio;
pub mod backend;
pub mod hotkeys;
pub mod library;
pub mod log;
pub mod running;
pub mod sound;
pub mod status;
pub mod system;

// The made-up backend of the tests in `tests`, which know this crate only by its name.
#[cfg(test)]
extern crate self as soundboard;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

#[cfg(test)]
mod tests {
    /// The soundboard never goes online, and has no crate that could.
    #[test]
    fn nothing_in_here_can_go_online() {
        let lock = include_str!("../Cargo.lock");
        for name in ["ureq", "native-tls", "rustls", "reqwest"] {
            assert!(!lock.contains(&format!("name = \"{name}\"")), "{name}");
        }
    }
}

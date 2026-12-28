//! The user's pads, boards and settings.

mod edit;
mod store;
mod trash;

pub use edit::hotkey_owner;
pub use store::{LoadNote, Store};
pub use trash::{RemovedPad, Trash, UNDO_TIME};

use serde::{Deserialize, Serialize};
use std::hash::{BuildHasher, RandomState};

/// A random number that is never 0.
fn random_id() -> u64 {
    loop {
        // Every `RandomState` has its own random keys.
        let id = RandomState::new().hash_one(0u8);
        if id != 0 {
            return id;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PadId(pub u64);

impl PadId {
    #[allow(clippy::new_without_default)] // the default is 0, which means "no ID yet"
    pub fn new() -> Self {
        Self(random_id())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BoardId(pub u64);

impl BoardId {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(random_id())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PadColor {
    #[default]
    Tomato,
    Amber,
    Lime,
    Mint,
    Sky,
    Iris,
    Rose,
    Sand,
}

/// What pressing a pad does while its sound is still playing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PressAgain {
    #[default]
    StartOver,
    Stop,
    Overlap,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pad {
    pub id: PadId,
    pub name: String,
    pub color: PadColor,
    pub hotkey: Option<String>,
    pub volume: u8,
    /// `start`, `end` and `frames` count 48 kHz frames. `end` is exclusive.
    pub start: u32,
    pub end: u32,
    pub frames: u32,
    pub press_again: PressAgain,
    pub looped: bool,
    /// File name in the sounds folder.
    pub file: String,
    /// 28 bars.
    pub wave: Vec<u8>,
    pub auto_gain_db: f32,
}

impl Default for Pad {
    fn default() -> Self {
        Self {
            id: PadId::default(),
            name: String::new(),
            color: PadColor::default(),
            hotkey: None,
            volume: 80,
            start: 0,
            end: 0,
            frames: 0,
            press_again: PressAgain::default(),
            looped: false,
            file: String::new(),
            wave: Vec::new(),
            auto_gain_db: 0.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Board {
    pub id: BoardId,
    pub name: String,
    pub pads: Vec<Pad>,
}

/// What closing the window does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnClose {
    KeepRunning,
    TurnOff,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Windows device id. `None` follows Windows.
    pub mic: Option<String>,
    pub headphones: Option<String>,
    pub mic_level: u8,
    pub soundboard_level: u8,
    pub friends_level: u8,
    pub voice_cleanup: bool,
    /// Two notes in the headphones when the user mutes the mic or unmutes it.
    pub mute_sound: bool,
    pub setup_done: bool,
    pub mute_hotkey: Option<String>,
    pub stop_hotkey: Option<String>,
    /// An app has recorded from the cable at least once.
    pub app_has_listened: bool,
    /// The last mic that Windows itself used, leaving out the cable.
    pub last_real_mic: Option<String>,
    /// `None` until the user has chosen. Then closing asks.
    pub on_close: Option<OnClose>,
    /// Windows has said once that the soundboard is still running.
    pub told_about_icon: bool,
    /// The mic is muted. Only a start after a crash goes by this.
    pub muted: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mic: None,
            headphones: None,
            mic_level: 50,
            soundboard_level: 80,
            friends_level: 50,
            voice_cleanup: true,
            mute_sound: true,
            setup_done: false,
            mute_hotkey: Some("F7".into()),
            stop_hotkey: Some("F8".into()),
            app_has_listened: false,
            last_real_mic: None,
            on_close: None,
            told_about_icon: false,
            muted: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Library {
    pub version: u32,
    pub boards: Vec<Board>,
    pub settings: Settings,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            version: 1,
            boards: vec![Board {
                id: BoardId(1),
                name: "My sounds".into(),
                pads: Vec::new(),
            }],
            settings: Settings::default(),
        }
    }
}

#[cfg(test)]
mod testing {
    use super::*;

    /// One board holding these pads, with ids 1, 2, 3 and so on.
    pub fn library(names: &[&str]) -> Library {
        let mut library = Library::default();
        for (number, name) in (1..).zip(names) {
            library.boards[0].pads.push(Pad {
                id: PadId(number),
                name: name.to_string(),
                ..Pad::default()
            });
        }
        library
    }

    /// The pad names on the first board.
    pub fn names(library: &Library) -> Vec<&str> {
        let pads = &library.boards[0].pads;
        pads.iter().map(|pad| pad.name.as_str()).collect()
    }
}

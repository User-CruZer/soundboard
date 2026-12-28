//! Turning the user's sound and video files into the app's own copies, and making the sounds that
//! come with it.

mod decode;
mod import;
mod loudness;
mod mute;
mod starter;
mod windows_decoder;

pub use decode::{DecodeError, Reader, SourceFormat, decode, readers_for};
pub use import::{ImportError, ImportedSound, import, import_samples};
pub use loudness::auto_gain_db;
pub use mute::mute_sound;
pub use starter::{StarterSound, starter_sounds};

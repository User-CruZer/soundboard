//! Deleted pads, kept for a short while so the user can undo.

use super::{BoardId, Pad};
use std::time::{Duration, Instant};

/// How long a deleted pad can be brought back.
pub const UNDO_TIME: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
pub struct RemovedPad {
    pub pad: Pad,
    pub board: BoardId,
    pub index: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trash {
    /// Oldest first.
    removed: Vec<(RemovedPad, Instant)>,
}

fn expired(put: Instant, now: Instant) -> bool {
    now.saturating_duration_since(put) > UNDO_TIME
}

impl Trash {
    pub fn put(&mut self, removed: RemovedPad, now: Instant) {
        self.removed.push((removed, now));
    }

    /// Takes back the newest pad, if it can still be undone.
    pub fn undo(&mut self, now: Instant) -> Option<RemovedPad> {
        let &(_, put) = self.removed.last()?;
        if expired(put, now) {
            return None;
        }
        self.removed.pop().map(|(removed, _)| removed)
    }

    /// Whether the pad that `undo` would take back has this hotkey.
    pub fn has_hotkey(&self, hotkey: &str, now: Instant) -> bool {
        self.removed.last().is_some_and(|(removed, put)| {
            !expired(*put, now) && removed.pad.hotkey.as_deref() == Some(hotkey)
        })
    }

    /// Takes out the pads that can no longer be undone.
    pub fn take_expired(&mut self, now: Instant) -> Vec<RemovedPad> {
        self.removed
            .extract_if(.., |(_, put)| expired(*put, now))
            .map(|(removed, _)| removed)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::library::testing::library;
    use crate::library::*;
    use std::time::{Duration, Instant};

    #[test]
    fn undo_lasts_ten_seconds() {
        let removed = library(&["Air horn"]).remove_pad(PadId(1)).unwrap();
        let mut trash = Trash::default();
        let (t, almost, after) = (
            Instant::now(),
            Duration::from_millis(9_900),
            Duration::from_millis(10_100),
        );
        trash.put(removed.clone(), t);
        assert!(trash.take_expired(t + almost).is_empty());
        assert_eq!(trash.undo(t + almost), Some(removed.clone()));
        trash.put(removed.clone(), t);
        assert_eq!(trash.undo(t + after), None);
        assert_eq!(trash.take_expired(t + after), [removed]);
    }

    #[test]
    fn undo_brings_back_the_newest_first() {
        let mut l = library(&["Air horn", "Rimshot"]);
        let first = l.remove_pad(PadId(1)).unwrap();
        let second = l.remove_pad(PadId(2)).unwrap();
        let mut trash = Trash::default();
        let t = Instant::now();
        trash.put(first.clone(), t);
        trash.put(second.clone(), t + Duration::from_secs(5));
        assert_eq!(trash.take_expired(t + Duration::from_secs(12)), [first]);
        assert_eq!(trash.undo(t + Duration::from_secs(12)), Some(second));
        assert_eq!(trash.undo(t + Duration::from_secs(12)), None);
    }

    #[test]
    fn a_hotkey_is_free_once_undo_cant_bring_its_pad_back() {
        let mut l = library(&["Air horn", "Rimshot"]);
        let mut trash = Trash::default();
        let t = Instant::now();
        let [almost, after] = [9_900, 10_100].map(|ms| t + Duration::from_millis(ms));
        for (id, key) in [(1, "F9"), (2, "F10")] {
            l.pad_mut(PadId(id)).unwrap().hotkey = Some(key.into());
            trash.put(l.remove_pad(PadId(id)).unwrap(), t);
            assert!(trash.has_hotkey(key, almost), "{key}");
            assert!(!trash.has_hotkey(key, after), "{key}");
        }
        // Undo is for the newest only.
        assert!(!trash.has_hotkey("F9", almost));
    }
}

//! Who needs which devices right now. The desk keeps track of it, and the supervisor opens and
//! closes the devices by it.

use std::time::{Duration, Instant};

/// How long the devices stay open after the last app and the last sound. Some games open the mic
/// for every press of their talk key, so after a shorter time the first word would often be lost.
const STAYS_OPEN: Duration = Duration::from_secs(10 * 60);

/// Who needs the devices:
///
/// |                                                            | Mic    | Cable, headphones |
/// |------------------------------------------------------------|--------|-------------------|
/// | The window shows                                           | open   | open              |
/// | Anyone listens, or nobody can tell, and ten minutes longer | open   | open              |
/// | A sound plays, and ten minutes longer                      |        | open              |
/// | None of these                                              | closed | closed            |
///
/// Windows' sound settings count as someone who listens, because they show how loud the cable is.
/// What nobody needs rests. That's the word for closed on purpose, here and in the supervisor.
/// The cable goes with the headphones and not with the mic, so that a loop that goes on for long
/// is still there for the friends when an app begins to listen.
pub(super) struct Needs {
    pub(super) window: bool,
    listens: bool,
    /// When the last one has stopped.
    listened: Option<Instant>,
    /// When a sound was last pressed, or seen playing.
    pub(super) played: Option<Instant>,
    /// `STAYS_OPEN`, except in tests.
    pub(super) stays_open: Duration,
    /// Since when it has been needed, as of the last `settle`. `None` lets it rest.
    pub(super) mic_since: Option<Instant>,
    pub(super) outputs_since: Option<Instant>,
}

impl Needs {
    pub(super) fn new(window: bool) -> Needs {
        Needs {
            window,
            listens: false,
            listened: None,
            played: None,
            stays_open: STAYS_OPEN,
            mic_since: None,
            outputs_since: None,
        }
    }

    pub(super) fn someone_listens(&mut self, listens: bool, now: Instant) {
        if self.listens && !listens {
            self.listened = Some(now);
        }
        self.listens = listens;
    }

    /// Goes by the table. True if something is needed now that has been resting.
    pub(super) fn settle(&mut self, now: Instant) -> bool {
        let lately = |last: Option<Instant>| {
            last.is_some_and(|last| now.duration_since(last) < self.stays_open)
        };
        let mic = self.window || self.listens || lately(self.listened);
        let outputs = mic || lately(self.played);
        let mut wakes = false;
        for (needed, since) in [
            (mic, &mut self.mic_since),
            (outputs, &mut self.outputs_since),
        ] {
            wakes |= needed && since.is_none();
            *since = needed.then(|| since.unwrap_or(now));
        }
        wakes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each line of the table: what is needed, the mic and then the outputs.
    #[test]
    fn everything_is_needed_for_as_long_as_the_table_says() {
        const MINUTE: u64 = 60_000;
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let needed = |needs: &mut Needs, ms| {
            needs.settle(at(ms));
            (needs.mic_since.is_some(), needs.outputs_since.is_some())
        };
        let (all, outputs, nothing) = ((true, true), (false, true), (false, false));

        // The window shows, and adds nothing when it's gone.
        let mut needs = Needs::new(true);
        assert_eq!(needed(&mut needs, 0), all);
        assert_eq!(needed(&mut needs, 600 * MINUTE), all);
        needs.window = false;
        assert_eq!(needed(&mut needs, 600 * MINUTE), nothing);

        // An app listens, and ten minutes longer.
        let mut needs = Needs::new(false);
        assert_eq!(needed(&mut needs, 0), nothing);
        for ms in [0, 250, 60 * MINUTE] {
            needs.someone_listens(true, at(ms));
            assert_eq!(needed(&mut needs, ms), all);
        }
        for ms in [60 * MINUTE + 250, 65 * MINUTE, 70 * MINUTE + 249] {
            needs.someone_listens(false, at(ms)); // every look says so
            assert_eq!(needed(&mut needs, ms), all, "{ms}");
        }
        assert_eq!(needed(&mut needs, 70 * MINUTE + 250), nothing);
        // The talk key of a game: every press of it counts.
        for ms in [80 * MINUTE, 89 * MINUTE, 98 * MINUTE] {
            needs.someone_listens(true, at(ms));
            needs.someone_listens(false, at(ms + 500));
        }
        assert_eq!(needed(&mut needs, 108 * MINUTE + 499), all);
        assert_eq!(needed(&mut needs, 108 * MINUTE + 500), nothing);

        // A sound plays, and ten minutes longer. Nobody needs the mic for that.
        let mut needs = Needs::new(false);
        needs.played = Some(at(MINUTE));
        assert_eq!(needed(&mut needs, 11 * MINUTE - 1), outputs);
        assert_eq!(needed(&mut needs, 11 * MINUTE), nothing);
    }

    #[test]
    fn what_is_needed_counts_from_when_nobody_needed_it() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut needs = Needs::new(false);
        assert!(!needs.settle(at(0)));
        // A sound wakes the outputs, and an app after that the mic.
        needs.played = Some(at(1_000));
        assert!(needs.settle(at(1_000)));
        assert!(!needs.settle(at(1_001)), "only once");
        needs.someone_listens(true, at(2_000));
        assert!(needs.settle(at(2_000)));
        needs.window = true;
        assert!(!needs.settle(at(3_000)), "everything is open already");
        assert_eq!(needs.outputs_since, Some(at(1_000)));
        assert_eq!(needs.mic_since, Some(at(2_000)));
    }
}

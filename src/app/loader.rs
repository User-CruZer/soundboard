//! The thread that hands pads to the backend, which may read their files. All of them go there at
//! the start, and later every pad that was changed. It lives as long as the app.

use super::importing::{News, Reporter};
use super::spawn;
use crate::backend::Backend;
use crate::library::{Pad, PadId};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

#[derive(Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    more: Condvar,
}

#[derive(Default)]
struct Waiting {
    /// The next one first. Each pad is here at most once.
    pads: VecDeque<Pad>,
    /// The app is gone.
    over: bool,
}

/// A panic ends the whole app, so it doesn't matter if one happened under a lock.
fn lock(queue: &Queue) -> MutexGuard<'_, Waiting> {
    queue.waiting.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The app's end of the queue.
pub(super) struct Loader(Arc<Queue>);

impl Loader {
    /// Begins with these pads, in this order.
    pub(super) fn start<B: Backend>(pads: Vec<Pad>, backend: B, reporter: Reporter) -> Loader {
        let queue = Arc::<Queue>::default();
        lock(&queue).pads = pads.into();
        let end = queue.clone();
        spawn("load", move || {
            while let Some(pad) = next(&end) {
                if reporter.is_closing() {
                    break;
                }
                let loaded = backend.put_pad(&pad);
                reporter.send(News::Loaded(pad.id, loaded));
            }
        });
        Loader(queue)
    }

    /// Puts the pad first in line, in place of an older form of it.
    pub(super) fn changed(&self, pad: Pad) {
        let mut waiting = lock(&self.0);
        waiting.pads.retain(|other| other.id != pad.id);
        waiting.pads.push_front(pad);
        self.0.more.notify_one();
    }

    pub(super) fn remove(&self, id: PadId) {
        lock(&self.0).pads.retain(|pad| pad.id != id);
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        lock(&self.0).over = true;
        self.0.more.notify_one();
    }
}

/// Waits for the next pad. `None` once the app is gone.
fn next(queue: &Queue) -> Option<Pad> {
    let mut waiting = lock(queue);
    loop {
        if waiting.over {
            return None;
        }
        if let Some(pad) = waiting.pads.pop_front() {
            return Some(pad);
        }
        waiting = queue
            .more
            .wait(waiting)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

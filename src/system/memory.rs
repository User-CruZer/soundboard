//! Which of the program's memory Windows keeps at hand.

use std::ptr;
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

/// Windows gives memory out in pages of this size.
const PAGE: usize = 4096;

/// This program gives Windows all the memory that it isn't using right now. Whatever it uses
/// again comes back by itself.
pub fn give_back() {
    // Windows takes these two sizes to mean just this. If it refuses, nothing is lost.
    let _ = unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
}

/// Has these samples in memory again, by reading one of them in every page.
pub fn keep_ready(samples: &[i16]) {
    let one_in_each = samples.iter().step_by(PAGE / size_of::<i16>());
    // Where they don't begin at a page's edge, the steps may end a page before the last one.
    for sample in one_in_each.chain(samples.last()) {
        // Nothing is done with it, and the compiler mustn't leave it out for that.
        let _ = unsafe { ptr::read_volatile(sample) };
    }
}

/// For the tests that give memory back, or ask what is in it.
#[cfg(test)]
pub(crate) mod testing {
    use super::PAGE;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use windows::Win32::System::ProcessStatus::{
        PSAPI_WORKING_SET_EX_INFORMATION, QueryWorkingSetEx,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    /// Giving memory back is about the whole process, and tests run side by side. So one that
    /// does it, or asks what is in memory, holds this meanwhile.
    pub fn alone() -> MutexGuard<'static, ()> {
        static ALONE: Mutex<()> = Mutex::new(());
        // One that has failed leaves nothing behind that another one could trip over.
        ALONE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many of the pages that hold these samples are in memory, and how many there are.
    pub fn in_memory(samples: &[i16]) -> (usize, usize) {
        let start = samples.as_ptr().addr();
        let pages = (start - start % PAGE..start + size_of_val(samples)).step_by(PAGE);
        let mut pages: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = pages
            .map(|page| PSAPI_WORKING_SET_EX_INFORMATION {
                VirtualAddress: std::ptr::without_provenance_mut(page),
                ..Default::default()
            })
            .collect();
        let size = size_of_val(&*pages) as u32;
        unsafe { QueryWorkingSetEx(GetCurrentProcess(), pages.as_mut_ptr().cast(), size) }.unwrap();
        // The lowest bit says whether the page is there.
        let is_there = |page: &&PSAPI_WORKING_SET_EX_INFORMATION| unsafe {
            page.VirtualAttributes.Flags & 1 != 0
        };
        (pages.iter().filter(is_there).count(), pages.len())
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{alone, in_memory};
    use super::*;
    use crate::support::wait_for;

    /// The samples in 4 KB.
    const IN_A_PAGE: usize = 2048;

    /// 4 MB, written to, so that all of it is in memory.
    fn samples() -> Vec<i16> {
        vec![1; 2 * 1024 * 1024]
    }

    #[test]
    fn what_is_given_back_is_there_again_once_it_is_kept_ready() {
        let _alone = alone();
        let samples = samples();
        let (there, pages) = in_memory(&samples);
        assert_eq!(there, pages);
        // Windows sometimes leaves what was written just before, so once isn't always enough.
        // What else lies in the pages at the edges may be in use.
        wait_for("memory given back", || {
            give_back();
            in_memory(&samples).0 <= 4
        });
        keep_ready(&samples);
        assert_eq!(in_memory(&samples), (pages, pages));
    }

    #[test]
    fn the_last_page_is_kept_ready_wherever_the_samples_begin() {
        let _alone = alone();
        let samples = samples();
        let to_an_edge = samples.as_ptr().addr().wrapping_neg() % 4096 / 2;
        // From 10 samples before a page's edge to 10 after another. A step of one page from the
        // first sample never gets to the last page.
        let edge = to_an_edge + IN_A_PAGE;
        let part = &samples[edge - 10..edge + 4 * IN_A_PAGE + 10];
        give_back();
        keep_ready(part);
        assert_eq!(in_memory(part), (6, 6));
    }

    #[test]
    fn nothing_is_as_good_to_keep_ready() {
        keep_ready(&[]);
    }
}

//! Who may write a value that one thread hands from writer to writer and
//! other threads write: a station's readout, the output device's loss.

use std::sync::atomic::{AtomicU64, Ordering};

/// Which writer may write, and whether it is writing now.
///
/// The word holds the writer's number above its lowest bit, and that bit
/// set while the writer writes. A writer writes only if it is still the
/// one (a compare-and-swap that also sets the bit), and the engine, once it
/// made another writer the one, waits for a write already under way to
/// end. So the last values of a station that is stopped or fading out
/// never land after the next station's, or after the readout was cleared.
/// Checked first and stored after, they could, in the few instructions
/// between.
///
/// The writer never waits: it writes or gives up at once. Only the engine
/// waits, and for no longer than a write of a few stores takes. The number
/// goes up by one a writer: it can't wrap in a lifetime.
///
/// Each number has one writer, on one thread at a time: of two writing
/// with the same number at once, one would give up.
#[derive(Debug, Default)]
pub(crate) struct WriteOwner(AtomicU64);

/// The lowest bit of [`WriteOwner`]: the writer is writing
const WRITING: u64 = 1;

impl WriteOwner {
    /// A new writer is the one; the last one can't write any more.
    /// Returns once a write of the last one has ended.
    pub(crate) fn claim(&self) -> u64 {
        let before = self.0.fetch_add(2, Ordering::AcqRel);
        self.wait_for_writes();
        (before >> 1) + 1
    }

    /// The number the next [`claim`](Self::claim) gives, if only this
    /// thread claims
    pub(crate) fn next(&self) -> u64 {
        (self.0.load(Ordering::Acquire) >> 1) + 1
    }

    /// `write` if `owner` is still the one, all of it before a new one is
    /// made. Never waits.
    #[inline(always)]
    pub(crate) fn write_if(&self, owner: u64, write: impl FnOnce()) {
        let mine = owner << 1;
        if self
            .0
            .compare_exchange(mine, mine | WRITING, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            write();
            // The number may have moved on meanwhile: only the bit is ours
            self.0.fetch_and(!WRITING, Ordering::Release);
        }
    }

    fn wait_for_writes(&self) {
        let mut spins = 0u32;
        while self.0.load(Ordering::Acquire) & WRITING != 0 {
            // The writer is a few stores from done, unless it was
            // preempted there: then let it run
            spins += 1;
            if spins < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

/// Runs `engine` on a thread of its own while the writer is between its
/// check and its stores (`write_if`'s `write` calls this). Returns once
/// `engine` made a new owner and has had time to run on: it must still
/// wait, the write not done.
#[cfg(test)]
pub(crate) fn engine_during_write<'s>(
    s: &'s std::thread::Scope<'s, '_>,
    owner: &'s WriteOwner,
    was: u64,
    engine: impl FnOnce() + Send + 's,
) {
    use std::thread;
    use std::time::Duration;

    let engine = s.spawn(engine);
    while owner.0.load(Ordering::SeqCst) >> 1 == was {
        thread::yield_now();
    }
    thread::sleep(Duration::from_millis(20));
    assert!(
        !engine.is_finished(),
        "the engine went on while a write was under way"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::thread;

    #[test]
    fn only_the_writer_claimed_last_writes() {
        let owner = WriteOwner::default();
        assert_eq!(owner.next(), 1);
        let a = owner.claim();
        assert_eq!((a, owner.next()), (1, 2));
        let b = owner.claim();
        assert_eq!(b, 2);
        let written = AtomicU32::new(0);
        owner.write_if(a, || written.store(1, Ordering::SeqCst));
        assert_eq!(written.load(Ordering::SeqCst), 0);
        owner.write_if(b, || written.store(2, Ordering::SeqCst));
        assert_eq!(written.load(Ordering::SeqCst), 2);
        // Still its turn after a write
        owner.write_if(b, || written.store(3, Ordering::SeqCst));
        assert_eq!(written.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_claim_waits_for_the_write_under_way_and_no_longer() {
        let owner = WriteOwner::default();
        let a = owner.claim();
        let written = AtomicU32::new(0);
        thread::scope(|s| {
            owner.write_if(a, || {
                engine_during_write(s, &owner, a, || {
                    let b = owner.claim();
                    // The write under way is in, whole, before the claim
                    // returns
                    assert_eq!(written.load(Ordering::SeqCst), 1);
                    owner.write_if(b, || written.store(2, Ordering::SeqCst));
                });
                written.store(1, Ordering::SeqCst);
            });
        });
        assert_eq!(written.load(Ordering::SeqCst), 2);
    }
}

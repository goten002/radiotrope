//! Work handed to the window's thread by another one: a directory answer,
//! a decoded logo. One place, so the tests can run that work themselves,
//! in order, and time it.

/// Run `job` on the window's thread, after what is already waiting there.
/// Dropped when the window is gone.
pub(crate) fn post(job: impl FnOnce() + Send + 'static) {
    #[cfg(test)]
    let job = match testing::take(Box::new(job)) {
        Some(job) => job,
        None => return,
    };
    let _ = slint::invoke_from_event_loop(job);
}

/// The tests have no event loop: they hold the jobs and run them
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    type Job = Box<dyn FnOnce() + Send>;

    static HELD: Mutex<Option<Sender<Job>>> = Mutex::new(None);

    /// The job back when no test holds them
    pub(super) fn take(job: Job) -> Option<Job> {
        let held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        match held.as_ref() {
            Some(queue) => {
                let _ = queue.send(job);
                None
            }
            None => Some(job),
        }
    }

    /// The jobs posted while it lives, run by the test on its own thread
    pub(crate) struct Jobs(Receiver<Job>);

    /// Hold every job posted from now on (one test at a time)
    pub(crate) fn hold() -> Jobs {
        let (sender, receiver) = channel();
        *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
        Jobs(receiver)
    }

    impl Jobs {
        /// Run the jobs waiting now. How long each took.
        pub(crate) fn run(&self) -> Vec<Duration> {
            let mut took = Vec::new();
            while let Ok(job) = self.0.try_recv() {
                let start = Instant::now();
                job();
                took.push(start.elapsed());
            }
            took
        }

        /// Wait for the next job and run it. How long it took; `None` when
        /// none came in `timeout`.
        pub(crate) fn run_next(&self, timeout: Duration) -> Option<Duration> {
            let job = self.0.recv_timeout(timeout).ok()?;
            let start = Instant::now();
            job();
            Some(start.elapsed())
        }
    }

    impl Drop for Jobs {
        fn drop(&mut self) {
            *HELD.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

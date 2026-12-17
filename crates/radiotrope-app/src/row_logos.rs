//! Logos of the station browser's rows
//!
//! Only rows on screen (and a few either side) get a decoded logo. Rows that
//! scroll far away give theirs back, and closing the browser lets go of
//! them all, so memory stays flat however many stations are loaded. The
//! logos themselves come from [`BrowseLogos`]: downloaded once, shrunk and
//! kept on disk, and decoded at the size the tile takes on screen.
//!
//! Rows flying past (a flick) get only the logos the disk has: nothing is
//! downloaded for a row gone before its logo could come. The rest load
//! once the list rests ([`Flight`]).

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use slint::{ComponentHandle, Model, SharedPixelBuffer};

use radiotrope_app::config::ui::{
    SEARCH_LOGO_FAST_ROWS_PER_SEC, SEARCH_LOGO_REST, SEARCH_LOGO_SPEED_SPAN,
};
use radiotrope_app::network::browse_logos::{row_logo_px, BrowseLogos};
use radiotrope_app::network::LogoService;

use crate::App;

/// Threads downloading and decoding logos
const WORKERS: usize = 6;

/// Rows beyond those on screen whose logos are loaded ahead of scrolling
pub(crate) const PRELOAD_ROWS: usize = 10;

/// Rows beyond those on screen that keep their logo; farther ones let go
const KEEP_ROWS: usize = 40;

/// Logos waiting to load, for the list of one generation
#[derive(Default)]
struct Queue {
    gen: u64,
    /// (row, logo URL), nearest to the screen first
    pending: VecDeque<(usize, String)>,
    /// Rows being loaded right now, with their generation
    busy: HashSet<(u64, usize)>,
}

#[derive(Clone)]
pub struct RowLogos {
    logos: Arc<BrowseLogos>,
    service: Arc<LogoService>,
    /// Bumped whenever the browser list is replaced, so late logos of an
    /// older list are dropped
    gen: Arc<AtomicU64>,
    queue: Arc<(Mutex<Queue>, Condvar)>,
    /// The list flies past: workers take logos from the disk cache only
    flying: Arc<AtomicBool>,
    /// The size logos are decoded at (the tile in device pixels); 0 until
    /// the first refresh
    size: Arc<AtomicU32>,
}

thread_local! {
    /// Rows whose logo is set in the model, for the generation shown
    static SHOWN: RefCell<(u64, HashSet<usize>)> = RefCell::new((0, HashSet::new()));
    /// How fast the list moves, for its logos, for the generation shown
    static FLIGHT: RefCell<(u64, Flight)> = RefCell::new((0, Flight::default()));
    /// Loads the logos of a list that flew past, once it rests
    static REST: slint::Timer = slint::Timer::default();
}

/// Whether the list flies past too fast to download logos for its rows,
/// from the first row in view as it changes: faster than
/// [`SEARCH_LOGO_FAST_ROWS_PER_SEC`], measured over at least
/// [`SEARCH_LOGO_SPEED_SPAN`]. A move after a rest of
/// [`SEARCH_LOGO_REST`] (a key, a click on the track) is not flying.
#[derive(Default)]
pub(crate) struct Flight {
    /// When the speed was last measured, and the first row in view then
    since: Option<(Duration, usize)>,
    flying: bool,
}

impl Flight {
    /// The first row in view is `first` at `now`: flying past or not
    pub(crate) fn moved(&mut self, now: Duration, first: usize) -> bool {
        let Some((then, was)) = self.since else {
            self.since = Some((now, first));
            return false;
        };
        let gap = now.saturating_sub(then);
        if gap >= SEARCH_LOGO_REST {
            self.since = Some((now, first));
            self.flying = false;
        } else if gap >= SEARCH_LOGO_SPEED_SPAN {
            let per_sec = first.abs_diff(was) as f32 / gap.as_secs_f32();
            self.since = Some((now, first));
            self.flying = per_sec > SEARCH_LOGO_FAST_ROWS_PER_SEC;
        }
        self.flying
    }

    /// The dialog closed, or a new list: it starts at rest
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

impl RowLogos {
    /// Start the worker threads, which wait until there is work
    pub fn start(
        ui: slint::Weak<App>,
        logos: Arc<BrowseLogos>,
        service: Arc<LogoService>,
        gen: Arc<AtomicU64>,
    ) -> Self {
        let this = Self {
            logos,
            service,
            gen,
            queue: Default::default(),
            flying: Default::default(),
            size: Default::default(),
        };
        for w in 0..WORKERS {
            let this = this.clone();
            let ui = ui.clone();
            std::thread::Builder::new()
                .name(format!("row-logo-{w}"))
                .spawn(move || this.work(ui))
                .ok();
        }
        this
    }

    pub fn logos(&self) -> &BrowseLogos {
        &self.logos
    }

    fn work(&self, ui: slint::Weak<App>) {
        let (lock, ready) = &*self.queue;
        loop {
            let (gen, row, url, size) = {
                let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some((row, url)) = q.pending.pop_front() {
                        let gen = q.gen;
                        q.busy.insert((gen, row));
                        break (gen, row, url, self.size.load(Ordering::Relaxed));
                    }
                    q = ready.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            let logo = loop {
                let current = self.gen.load(Ordering::Relaxed) == gen;
                let flying = self.flying.load(Ordering::Relaxed);
                let logo = match (current, flying) {
                    (false, _) => None,
                    (true, true) => self.logos.row_logo_if_cached(&url, size),
                    (true, false) => self.logos.row_logo(&self.service, &url, size),
                };
                let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                // The list came to rest while the disk was looked at: the
                // refresh at rest may have passed this row by as one being
                // loaded, so it is loaded here, download and all. (That
                // refresh says the list rests before it takes this lock:
                // if it still flies here, the next refresh takes the row.)
                let rested = current && flying && !self.flying.load(Ordering::Relaxed);
                if logo.is_none() && rested {
                    continue;
                }
                q.busy.remove(&(gen, row));
                break logo;
            };
            // On its fog when it needs one, done there off the UI thread
            let Some((rgba, w, h)) = logo else { continue };
            let ui = ui.clone();
            let this = self.clone();
            crate::ui_thread::post(move || {
                let Some(ui) = ui.upgrade() else { return };
                this.set_logo(&ui, (gen, size), row, &rgba, w, h);
            });
        }
    }

    /// Put a loaded logo on its row, if the row is still near the screen.
    /// Not once the dialog has closed: a logo that was on its way then
    /// would stay in memory until the dialog closed the next time. Nor
    /// one decoded for another scale than the window's now.
    fn set_logo(&self, ui: &App, (gen, size): (u64, u32), row: usize, rgba: &[u8], w: u32, h: u32) {
        if self.gen.load(Ordering::Relaxed) != gen
            || self.size.load(Ordering::Relaxed) != size
            || !ui.get_browse_open()
            || !keep_range(ui).contains(&row)
        {
            return;
        }
        let model = ui.get_browse_logos();
        if row >= model.row_count() {
            return;
        }
        let pixels = SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba, w, h);
        model.set_row_data(row, slint::Image::from_rgba8(pixels));
        SHOWN.with(|shown| {
            let mut shown = shown.borrow_mut();
            if shown.0 != gen {
                *shown = (gen, HashSet::new());
            }
            shown.1.insert(row);
        });
    }

    /// Load the logos of the rows on screen and nearby, nearest first, and
    /// let go of those far away. Called whenever the rows shown or the list
    /// change. Rows flying past get only cached logos; the others load
    /// once the list rests. A new scale (the window moved to another
    /// screen) loads them all again at its size.
    pub fn refresh(&self, ui: &App) {
        let gen = self.gen.load(Ordering::Relaxed);
        let model = ui.get_browse_logos();
        let keep = keep_range(ui);
        // The window's scale factor has the zoom in it
        let size = row_logo_px(ui.window().scale_factor());
        let rescaled = self.size.swap(size, Ordering::Relaxed) != size;
        let shown = SHOWN.with(|shown| {
            let mut shown = shown.borrow_mut();
            if shown.0 != gen {
                *shown = (gen, HashSet::new());
            }
            let far: Vec<usize> = shown
                .1
                .iter()
                .copied()
                .filter(|r| rescaled || !keep.contains(r))
                .collect();
            for row in far {
                shown.1.remove(&row);
                if row < model.row_count() {
                    model.set_row_data(row, slint::Image::default());
                }
            }
            shown.1.clone()
        });

        let results = ui.get_search_results();
        let (first, count) = visible(ui);
        let flying = FLIGHT.with_borrow_mut(|(flight_gen, flight)| {
            // A new list starts at rest
            if *flight_gen != gen {
                *flight_gen = gen;
                flight.reset();
            }
            flight.moved(crate::browse_ui::clock(), first)
        });
        self.flying.store(flying, Ordering::Relaxed);
        if flying {
            self.rest_later(ui);
        }
        let end = (first + count + PRELOAD_ROWS).min(results.row_count());
        let start = first.saturating_sub(PRELOAD_ROWS);
        // On-screen rows first, then below, then above
        let order = (first..end).chain((start..first).rev());

        let (lock, ready) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.gen = gen;
        if rescaled {
            // Those on their way are at the old size (dropped when they
            // come): asked again at the new one
            q.busy.clear();
        }
        q.pending = order
            .filter(|row| !shown.contains(row) && !q.busy.contains(&(gen, *row)))
            .filter_map(|row| {
                let url = results.row_data(row)?.logo_url;
                (!url.is_empty()).then(|| (row, url.to_string()))
            })
            .collect();
        ready.notify_all();
    }

    /// The list flies past: load its logos once it has rested for
    /// [`SEARCH_LOGO_REST`] (each move starts the wait again)
    fn rest_later(&self, ui: &App) {
        let (this, ui) = (self.clone(), ui.as_weak());
        REST.with(|timer| {
            timer.start(slint::TimerMode::SingleShot, SEARCH_LOGO_REST, move || {
                if let Some(ui) = ui.upgrade() {
                    if ui.get_browse_open() {
                        this.refresh(&ui);
                    }
                }
            });
        });
    }

    /// Forget the logos of `rows`: they show other stations now (a page
    /// replaced in place), or none (a page let go). The next
    /// [`refresh`](Self::refresh) loads what they need.
    pub fn forget_rows(&self, ui: &App, rows: &[usize]) {
        if rows.is_empty() {
            return;
        }
        let model = ui.get_browse_logos();
        let gen = self.gen.load(Ordering::Relaxed);
        SHOWN.with(|shown| {
            let mut shown = shown.borrow_mut();
            if shown.0 != gen {
                return;
            }
            for row in rows {
                if shown.1.remove(row) && *row < model.row_count() {
                    model.set_row_data(*row, slint::Image::default());
                }
            }
        });
        let (lock, _) = &*self.queue;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .retain(|(row, _)| !rows.contains(row));
    }

    /// Let go of every logo in the list (the browser closed, or the list is
    /// being put aside), and stop loading
    pub fn release(&self, ui: &App) {
        let model = ui.get_browse_logos();
        SHOWN.with(|shown| {
            for row in shown.borrow_mut().1.drain() {
                if row < model.row_count() {
                    model.set_row_data(row, slint::Image::default());
                }
            }
        });
        let (lock, _) = &*self.queue;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .clear();
        FLIGHT.with_borrow_mut(|(_, flight)| flight.reset());
        self.flying.store(false, Ordering::Relaxed);
        REST.with(slint::Timer::stop);
    }
}

/// First row on screen and how many
fn visible(ui: &App) -> (usize, usize) {
    (
        ui.get_browse_visible_first().max(0) as usize,
        ui.get_browse_visible_count().max(0) as usize,
    )
}

/// Rows that keep their logo
fn keep_range(ui: &App) -> std::ops::Range<usize> {
    let (first, count) = visible(ui);
    first.saturating_sub(KEEP_ROWS)..first + count + KEEP_ROWS
}

/// Give memory freed by the browser back to the system. Windows' heap does
/// this by itself; glibc keeps freed memory for reuse unless asked.
pub fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free heap pages; it has no
    // preconditions.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_scroll_the_cdn_keeps_up_with_is_not_flying() {
        let mut flight = Flight::default();
        assert!(!flight.moved(ms(0), 0));
        // A wheel: 3 rows every 60 ms, 50 rows a second
        for step in 1..20 {
            assert!(
                !flight.moved(ms(60 * step), 3 * step as usize),
                "step {step}"
            );
        }
        // A quick scroll (2,000 px/s, 36 rows a second), frame by frame
        let mut flight = Flight::default();
        for frame in 0..120u64 {
            let first = (frame * 16 * 36 / 1000) as usize;
            assert!(!flight.moved(ms(16 * frame), first), "frame {frame}");
        }
        // A fling the logo CDN keeps up with (5,000 px/s, 89 rows a second)
        let mut flight = Flight::default();
        for frame in 0..120u64 {
            let first = (frame * 16 * 89 / 1000) as usize;
            assert!(!flight.moved(ms(16 * frame), first), "frame {frame}");
        }
    }

    #[test]
    fn a_flick_flies_once_measured_over_its_span() {
        let mut flight = Flight::default();
        assert!(!flight.moved(ms(0), 0));
        // 5 rows a frame (312 rows a second): not judged before 50 ms
        assert!(!flight.moved(ms(16), 5));
        assert!(!flight.moved(ms(32), 10));
        assert!(!flight.moved(ms(48), 15));
        assert!(flight.moved(ms(64), 20), "measured over 64 ms: flying");
        // Between two measures the verdict stays
        assert!(flight.moved(ms(80), 20));
        assert!(flight.moved(ms(96), 20));
        // Slowing down under the line: 2 rows in 64 ms (31 a second)
        assert!(!flight.moved(ms(128), 22));
    }

    #[test]
    fn a_jump_after_a_rest_is_not_flying() {
        let mut flight = Flight::default();
        flight.moved(ms(0), 0);
        flight.moved(ms(16), 30);
        assert!(flight.moved(ms(64), 120));
        // The list rested: what the rest timer sees
        assert!(!flight.moved(ms(64) + SEARCH_LOGO_REST, 120));
        // The timer a millisecond early by the list's clock (the two
        // don't round alike), on a list that stopped right at a measure:
        // nothing moved since, so it is at rest all the same
        let mut early = Flight::default();
        early.moved(ms(0), 0);
        assert!(early.moved(ms(64), 120));
        assert!(!early.moved(ms(64) + SEARCH_LOGO_REST - ms(1), 120));
        // The End key after a rest: a long way, but one move
        assert!(!flight.moved(ms(1000), 13_000));
        // A reset forgets the speed
        flight.moved(ms(1016), 13_050);
        assert!(flight.moved(ms(1066), 13_100));
        flight.reset();
        assert!(!flight.moved(ms(1082), 13_200));
    }
}

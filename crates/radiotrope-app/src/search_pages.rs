//! The Search Stations list as a full-size list of pages (VIRT)
//!
//! A directory that pages by offset lets the list be as long as the
//! directory says it is from its first answer: row `r` is in page
//! `r / 100`, and only the pages in view (and one ahead) are asked for. A
//! row whose page is not here is a placeholder, which the row draws as a
//! quiet skeleton.
//!
//! [`Pages`] is the list's state and its rules, with no window: which
//! pages it holds, from which of the directory's snapshots, which to ask
//! for or to ask about. [`StationPages`] is the same as the model the
//! window's rows read, telling the window only the rows that changed.
//! [`Motion`] tells a slow scroll from a fast one, which waits to settle.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use slint::{Model, ModelNotify, ModelTracker};

use radiotrope_app::config::ui::{
    SEARCH_BEHIND_RECHECK, SEARCH_FAST_ROWS_PER_SEC, SEARCH_PAGES_KEPT, SEARCH_PAGE_SIZE,
    SEARCH_SETTLE,
};

use crate::BrowseStation;

/// Rows in a page: page `k` is rows `k * PAGE` to `k * PAGE + PAGE - 1`
pub(crate) const PAGE: usize = SEARCH_PAGE_SIZE;

/// Rows from a page's edge at which the next page, in the way the list
/// moves, is asked for too (at least; or three screens): SNAP-1's distance
const AHEAD_ROWS: usize = 50;

/// Rows from a page's edge at which the page behind is asked for too
const BEHIND_ROWS: usize = 10;

/// How far a page's rows can be trusted
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trust {
    /// Of the list's snapshot (or the directory's answer this opening)
    Ready,
    /// From the disk cache while the list's snapshot is not known yet
    Unsure,
    /// Of another snapshot: shown, and asked about with its ETag once
    /// the list's clock passes `not_before`
    Stale { not_before: Duration },
}

/// A page held: its rows, as shown
#[derive(Clone)]
pub(crate) struct Page {
    rows: Vec<BrowseStation>,
    snapshot: Option<u64>,
    trust: Trust,
    /// How many rows it was asked for with (a name typed has a short
    /// first page, 20 rows, which page 0 replaces when more are wanted)
    limit: usize,
}

/// What the list asks the directory for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
    /// Page `page` (`limit` rows from its start): from the disk cache, or
    /// from the directory
    Load { page: usize, limit: usize },
    /// Ask about page `page` with its ETag (its rows are shown meanwhile)
    Check { page: usize, limit: usize },
}

impl Ask {
    pub(crate) fn page(&self) -> usize {
        match self {
            Ask::Load { page, .. } | Ask::Check { page, .. } => *page,
        }
    }
}

/// Where a page landing came from
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Came {
    /// The disk cache (also: stored, the directory failing)
    Cache,
    /// The directory, now (also its 304)
    Network,
}

/// The state of a list of pages: the rows held, the list's length and
/// snapshot. Rows are placed by their number: nothing here moves a row.
pub(crate) struct Pages {
    total: usize,
    pages: BTreeMap<usize, Page>,
    /// Pages whose request failed: not asked for again until Try Again
    failed: BTreeSet<usize>,
    /// The list's generation: the newest snapshot the directory gave for
    /// it. It never goes back (a server behind the others).
    gen: Option<u64>,
    /// The directory answered for this list since the dialog opened. Until
    /// it does, the page in view is asked about once (a list all from the
    /// cache would otherwise never be asked).
    checked: bool,
}

/// The row of a place whose page is not here
pub(crate) fn placeholder() -> BrowseStation {
    BrowseStation {
        placeholder: true,
        ..Default::default()
    }
}

/// Two rows show the same station the same way
fn same_row(a: &BrowseStation, b: &BrowseStation) -> bool {
    a.placeholder == b.placeholder
        && a.provider_id == b.provider_id
        && a.name == b.name
        && a.url == b.url
        && a.logo_url == b.logo_url
        && a.country == b.country
        && a.genres == b.genres
        && a.codec == b.codec
        && a.bitrate == b.bitrate
        && a.is_favorite == b.is_favorite
        && a.streams.row_count() == b.streams.row_count()
        && a.streams.iter().zip(b.streams.iter()).all(|(x, y)| x == y)
}

impl Pages {
    /// A list of `total` rows, none of them here yet
    pub(crate) fn new(total: usize) -> Self {
        Self {
            total,
            pages: BTreeMap::new(),
            failed: BTreeSet::new(),
            gen: None,
            checked: false,
        }
    }

    /// The directory said, in an answer that was not for this list (the
    /// search before's, come late), that it is on `snapshot`: the pages
    /// held of another one are asked about when wanted. One the directory
    /// still calls fresh keeps its time.
    pub(crate) fn learn(&mut self, snapshot: Option<u64>, now: Duration) {
        self.checked = true;
        let Some(snapshot) = snapshot else { return };
        if self.gen.is_some_and(|gen| snapshot <= gen) {
            return;
        }
        self.gen = Some(snapshot);
        for held in self.pages.values_mut() {
            if held.snapshot == self.gen {
                held.trust = Trust::Ready;
            } else if !matches!(held.trust, Trust::Stale { .. }) {
                held.trust = Trust::Stale { not_before: now };
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn total(&self) -> usize {
        self.total
    }

    /// The newest snapshot the directory gave
    pub(crate) fn gen(&self) -> Option<u64> {
        self.gen
    }

    /// The directory answered since the dialog opened
    pub(crate) fn checked(&self) -> bool {
        self.checked
    }

    /// What is known of the directory from the list before: the snapshot
    /// it is on (its number is the directory's, the same for every list),
    /// and whether it answered since the dialog opened. So a list that
    /// comes from the disk right after has its pages of another snapshot
    /// asked about, and those of this one not asked about again.
    pub(crate) fn knowing(mut self, gen: Option<u64>, checked: bool) -> Self {
        self.gen = gen;
        self.checked = checked;
        self
    }

    /// The pages held, by number
    #[cfg(test)]
    pub(crate) fn held(&self) -> impl Iterator<Item = usize> + '_ {
        self.pages.keys().copied()
    }

    #[cfg(test)]
    pub(crate) fn trust(&self, page: usize) -> Option<Trust> {
        self.pages.get(&page).map(|p| p.trust)
    }

    /// Row `row`, if its page is here
    pub(crate) fn row(&self, row: usize) -> Option<&BrowseStation> {
        self.pages.get(&(row / PAGE))?.rows.get(row % PAGE)
    }

    fn row_mut(&mut self, row: usize) -> Option<&mut BrowseStation> {
        self.pages.get_mut(&(row / PAGE))?.rows.get_mut(row % PAGE)
    }

    /// Every row held, with its number
    pub(crate) fn rows(&self) -> impl Iterator<Item = (usize, &BrowseStation)> + '_ {
        self.pages.iter().flat_map(|(k, p)| {
            p.rows
                .iter()
                .enumerate()
                .map(move |(i, r)| (k * PAGE + i, r))
        })
    }

    /// The dialog opened again: the page in view is asked about once
    pub(crate) fn opened(&mut self) {
        self.checked = false;
    }

    /// A request for `page` failed: it stays placeholders (or its rows),
    /// and is not asked for again until [`retry`](Self::retry)
    pub(crate) fn fail(&mut self, page: usize, network: bool) {
        if network {
            // Tried: no once-per-opening check again for it
            self.checked = true;
        }
        if !self.pages.contains_key(&page) {
            self.failed.insert(page);
        }
    }

    /// Don't ask about page `page` before `until` (its check failed, or
    /// the stored page stood in for a failing directory)
    pub(crate) fn defer(&mut self, page: usize, until: Duration) {
        self.checked = true;
        if let Some(p) = self.pages.get_mut(&page) {
            p.trust = Trust::Stale { not_before: until };
        }
    }

    /// The directory lets page `page` be used without asking until `until`
    /// (its `Cache-Control: max-age`): it is not asked about before then,
    /// nor for the check per opening, which waits until then too
    pub(crate) fn fresh_until(&mut self, page: usize, until: Duration) {
        self.checked = true;
        if let Some(p) = self.pages.get_mut(&page) {
            p.trust = Trust::Stale { not_before: until };
        }
    }

    pub(crate) fn has_failed(&self) -> bool {
        !self.failed.is_empty()
    }

    /// Try Again: the failed pages are asked for when wanted
    pub(crate) fn retry(&mut self) {
        self.failed.clear();
    }

    /// Set the list's length; the rows added or taken away at its end
    /// (as [`set_total`](StationPages::set_total) tells the window)
    fn resize(&mut self, total: usize) -> (usize, usize) {
        let was = self.total;
        self.total = total;
        let last = total.div_ceil(PAGE);
        self.pages.retain(|k, _| *k < last.max(1));
        if let Some(page) = self.pages.get_mut(&(total / PAGE)) {
            page.rows.truncate(total % PAGE);
        }
        (was, total)
    }

    /// Page `page` came, `limit` rows asked for, of `snapshot`, from the
    /// cache or the directory, with the list's `total` as its answer said.
    /// The rows it changed (placeholders filled, other stations, rows
    /// gone), and the list's length before and after.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn land(
        &mut self,
        page: usize,
        limit: usize,
        rows: Vec<BrowseStation>,
        snapshot: Option<u64>,
        total: Option<usize>,
        came: Came,
        now: Duration,
    ) -> Landed {
        self.failed.remove(&page);
        let mut trust = Trust::Ready;
        let mut newer = false;
        match came {
            Came::Network => {
                self.checked = true;
                match (snapshot, self.gen) {
                    (Some(s), Some(g)) if s < g => {
                        trust = Trust::Stale {
                            not_before: now + SEARCH_BEHIND_RECHECK,
                        };
                    }
                    (Some(s), g) if g.is_none_or(|g| s > g) => {
                        self.gen = Some(s);
                        newer = true;
                    }
                    _ => {}
                }
            }
            Came::Cache => {
                trust = match self.gen {
                    None => Trust::Unsure,
                    Some(g) if snapshot == Some(g) => Trust::Ready,
                    Some(_) => Trust::Stale { not_before: now },
                };
            }
        }
        if newer {
            // Pages of another snapshot are asked about when wanted
            let gen = self.gen;
            for (k, held) in self.pages.iter_mut() {
                if *k != page && held.snapshot != gen {
                    held.trust = Trust::Stale { not_before: now };
                } else if *k != page && held.trust == Trust::Unsure {
                    held.trust = Trust::Ready;
                }
            }
        }
        // The list's length: the directory's newest word on it. A full
        // page that comes back short ends the list there.
        let mut length = self.total;
        let current = came == Came::Network && trust == Trust::Ready;
        if current || self.gen.is_none() {
            if let Some(total) = total {
                length = total;
            }
        }
        if current && limit == PAGE && rows.len() < PAGE {
            let end = page * PAGE + rows.len();
            if end < length {
                length = end;
            }
        }
        let resized = (length != self.total).then(|| self.resize(length));
        let start = page * PAGE;
        if start >= self.total && page > 0 {
            // Past the list's end now
            self.pages.remove(&page);
            return Landed {
                changed: Vec::new(),
                resized,
            };
        }
        let mut changed = Vec::new();
        let old = self.pages.remove(&page);
        let rows: Vec<BrowseStation> = rows
            .into_iter()
            .take(self.total.saturating_sub(start))
            .collect();
        let old_len = old.as_ref().map_or(0, |o| o.rows.len());
        for i in 0..rows.len().max(old_len) {
            let differs = match (old.as_ref().and_then(|o| o.rows.get(i)), rows.get(i)) {
                (Some(a), Some(b)) => !same_row(a, b),
                _ => true,
            };
            if differs && start + i < self.total {
                changed.push(start + i);
            }
        }
        self.pages.insert(
            page,
            Page {
                rows,
                snapshot,
                trust,
                limit,
            },
        );
        self.recheck_doubles(page, now);
        Landed { changed, resized }
    }

    /// A station in two neighbouring pages of different snapshots: one of
    /// them is out of date (the station moved between them). The older one
    /// is asked about.
    fn recheck_doubles(&mut self, page: usize, now: Duration) {
        let ids = |p: &Page| -> HashMap<String, ()> {
            p.rows
                .iter()
                .filter(|r| !r.provider_id.is_empty())
                .map(|r| (r.provider_id.to_string(), ()))
                .collect()
        };
        let Some(this) = self.pages.get(&page) else {
            return;
        };
        let mine = ids(this);
        let my_snapshot = this.snapshot;
        let mut older = Vec::new();
        for other in [page.wrapping_sub(1), page + 1] {
            let Some(next) = self.pages.get(&other) else {
                continue;
            };
            if next.snapshot == my_snapshot {
                continue;
            }
            if next
                .rows
                .iter()
                .any(|r| !r.provider_id.is_empty() && mine.contains_key(r.provider_id.as_str()))
            {
                older.push(if next.snapshot < my_snapshot {
                    other
                } else {
                    page
                });
            }
        }
        for k in older {
            if let Some(p) = self.pages.get_mut(&k) {
                if !matches!(p.trust, Trust::Stale { .. }) {
                    p.trust = Trust::Stale { not_before: now };
                }
            }
        }
    }

    /// The pages to ask for or about, given the pages `wanted` (in view
    /// first), at the list's clock `now`. `full_first`: rows past a short
    /// first page are wanted (it is replaced by the whole page 0).
    pub(crate) fn plan(&self, wanted: &[usize], full_first: bool, now: Duration) -> Vec<Ask> {
        let mut asks = Vec::new();
        for &k in wanted {
            if self.failed.contains(&k) || k * PAGE >= self.total.max(1) {
                continue;
            }
            match self.pages.get(&k) {
                None => asks.push(Ask::Load {
                    page: k,
                    limit: PAGE,
                }),
                // Not a short page that is the whole list already
                Some(p) if k == 0 && p.limit < PAGE && full_first && p.rows.len() < self.total => {
                    asks.push(Ask::Load {
                        page: 0,
                        limit: PAGE,
                    })
                }
                Some(_) => {}
            }
        }
        for &k in wanted {
            let Some(p) = self.pages.get(&k) else {
                continue;
            };
            if asks.iter().any(|a| a.page() == k) {
                continue;
            }
            if let Trust::Stale { not_before } = p.trust {
                if not_before <= now {
                    asks.push(Ask::Check {
                        page: k,
                        limit: p.limit,
                    });
                }
            }
        }
        // Once per opening: the page in view, asked about
        if !self.checked {
            let first = wanted
                .iter()
                .find(|k| self.pages.contains_key(k) && !asks.iter().any(|a| a.page() == **k));
            if let Some(&k) = first {
                asks.push(Ask::Check {
                    page: k,
                    limit: self.pages[&k].limit,
                });
            }
        }
        asks
    }

    /// Let go of pages past [`SEARCH_PAGES_KEPT`]: never one of `keep` or
    /// page 0 (the top, where the list opens again), first the farthest
    /// from page `around`. The pages let go.
    pub(crate) fn trim(&mut self, keep: &[usize], around: usize) -> Vec<usize> {
        self.trim_to(SEARCH_PAGES_KEPT, keep, around)
    }

    fn trim_to(&mut self, most: usize, keep: &[usize], around: usize) -> Vec<usize> {
        let mut gone = Vec::new();
        while self.pages.len() > most {
            let far = self
                .pages
                .keys()
                .copied()
                .filter(|k| *k != 0 && !keep.contains(k))
                .max_by_key(|k| k.abs_diff(around));
            let Some(far) = far else { break };
            self.pages.remove(&far);
            gone.push(far);
        }
        gone
    }

    /// Keep only pages `0..pages` (the dialog closed far down the list)
    pub(crate) fn keep_first(&mut self, pages: usize) -> Vec<usize> {
        let gone: Vec<usize> = self.pages.keys().copied().filter(|k| *k >= pages).collect();
        for k in &gone {
            self.pages.remove(k);
        }
        gone
    }
}

/// What a page landing changed
#[derive(Debug, Default)]
pub(crate) struct Landed {
    /// Rows that show something else now
    pub(crate) changed: Vec<usize>,
    /// The list's length changed: (before, after)
    pub(crate) resized: Option<(usize, usize)>,
}

/// The list's pages as the window's model: as many rows as the list has,
/// a placeholder for each row whose page is not here. The window only
/// ever reads the rows in view.
pub(crate) struct StationPages {
    pages: RefCell<Pages>,
    notify: ModelNotify,
}

impl StationPages {
    pub(crate) fn new(pages: Pages) -> Self {
        Self {
            pages: RefCell::new(pages),
            notify: Default::default(),
        }
    }

    pub(crate) fn with<T>(&self, read: impl FnOnce(&Pages) -> T) -> T {
        read(&self.pages.borrow())
    }

    /// Change the pages (without telling the window: for what changes
    /// no row, such as failures and the check per opening)
    pub(crate) fn update<T>(&self, change: impl FnOnce(&mut Pages) -> T) -> T {
        change(&mut self.pages.borrow_mut())
    }

    /// A page came: see [`Pages::land`]. The window is told of the rows
    /// that changed only; the rows changed are returned.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn land(
        &self,
        page: usize,
        limit: usize,
        rows: Vec<BrowseStation>,
        snapshot: Option<u64>,
        total: Option<usize>,
        came: Came,
        now: Duration,
    ) -> Vec<usize> {
        let landed = self
            .pages
            .borrow_mut()
            .land(page, limit, rows, snapshot, total, came, now);
        if let Some((was, now)) = landed.resized {
            self.tell_resized(was, now);
        }
        for &row in &landed.changed {
            self.notify.row_changed(row);
        }
        landed.changed
    }

    fn tell_resized(&self, was: usize, now: usize) {
        if now > was {
            self.notify.row_added(was, now - was);
        } else if now < was {
            self.notify.row_removed(now, was - now);
        }
    }

    /// Let go of pages (see [`Pages::trim`]); their rows become
    /// placeholders. The rows let go.
    pub(crate) fn trim(&self, keep: &[usize], around: usize) -> Vec<usize> {
        let gone = self.pages.borrow_mut().trim(keep, around);
        self.tell_gone(&gone)
    }

    /// Keep only the first `pages` pages; the rows let go
    pub(crate) fn keep_first(&self, pages: usize) -> Vec<usize> {
        let gone = self.pages.borrow_mut().keep_first(pages);
        self.tell_gone(&gone)
    }

    fn tell_gone(&self, gone: &[usize]) -> Vec<usize> {
        let total = self.pages.borrow().total;
        let mut rows = Vec::new();
        for &k in gone {
            for row in k * PAGE..((k + 1) * PAGE).min(total) {
                self.notify.row_changed(row);
                rows.push(row);
            }
        }
        rows
    }
}

impl Model for StationPages {
    type Data = BrowseStation;

    fn row_count(&self) -> usize {
        self.pages.borrow().total
    }

    fn row_data(&self, row: usize) -> Option<BrowseStation> {
        let pages = self.pages.borrow();
        if row >= pages.total {
            return None;
        }
        Some(pages.row(row).cloned().unwrap_or_else(placeholder))
    }

    /// A row held is changed (its stream picked, its star); a placeholder
    /// stays one
    fn set_row_data(&self, row: usize, data: BrowseStation) {
        let set = match self.pages.borrow_mut().row_mut(row) {
            Some(held) => {
                *held = data;
                true
            }
            None => false,
        };
        if set {
            self.notify.row_changed(row);
        }
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// The rows' logos for a list of pages: as many as the list has rows,
/// only those set held
#[derive(Default)]
pub(crate) struct PageLogos {
    total: std::cell::Cell<usize>,
    set: RefCell<HashMap<usize, slint::Image>>,
    notify: ModelNotify,
}

impl PageLogos {
    pub(crate) fn new(total: usize) -> Self {
        Self {
            total: std::cell::Cell::new(total),
            ..Default::default()
        }
    }

    /// The list's length changed
    pub(crate) fn resize(&self, total: usize) {
        let was = self.total.replace(total);
        self.set.borrow_mut().retain(|row, _| *row < total);
        if total > was {
            self.notify.row_added(was, total - was);
        } else if total < was {
            self.notify.row_removed(total, was - total);
        }
    }

    /// Logos held
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.set.borrow().len()
    }
}

impl Model for PageLogos {
    type Data = slint::Image;

    fn row_count(&self) -> usize {
        self.total.get()
    }

    fn row_data(&self, row: usize) -> Option<slint::Image> {
        (row < self.total.get()).then(|| self.set.borrow().get(&row).cloned().unwrap_or_default())
    }

    fn set_row_data(&self, row: usize, data: slint::Image) {
        if row >= self.total.get() {
            return;
        }
        let had = if data.size().width == 0 {
            self.set.borrow_mut().remove(&row).is_some()
        } else {
            self.set.borrow_mut().insert(row, data);
            true
        };
        if had {
            self.notify.row_changed(row);
        }
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// How the list moved since it was last told of
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Speed {
    /// Slowly, or a jump after a rest (a key, a click on the track): the
    /// pages under it are asked for at once
    Slow,
    /// Fast (a flick, the thumb dragged): only once it settles
    Fast,
}

/// The way the list moves, from the rows in view as they change
#[derive(Default)]
pub(crate) struct Motion {
    last: Option<(Duration, usize)>,
    /// Down (1) or up (-1), as it last moved
    down: bool,
}

impl Motion {
    /// The first row in view is `first` at `now`
    pub(crate) fn moved(&mut self, now: Duration, first: usize) -> Speed {
        let Some((then, was)) = self.last.replace((now, first)) else {
            self.down = true;
            return Speed::Slow;
        };
        if first != was {
            self.down = first > was;
        }
        let gap = now.saturating_sub(then);
        if gap >= SEARCH_SETTLE {
            return Speed::Slow;
        }
        let rows = first.abs_diff(was) as f32;
        let per_sec = rows / gap.as_secs_f32().max(0.001);
        if per_sec > SEARCH_FAST_ROWS_PER_SEC {
            Speed::Fast
        } else {
            Speed::Slow
        }
    }

    /// The list moves down (or last did)
    pub(crate) fn down(&self) -> bool {
        self.down
    }

    /// A new list
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The pages wanted for the rows `first .. first + count` in view of a
/// list of `total`: the pages under them (top first), then the next page
/// in the way it moves when the view is near it, then the one behind when
/// very near. Ahead only once the list has been scrolled (`first > 0`).
pub(crate) fn wanted_pages(first: usize, count: usize, total: usize, down: bool) -> Vec<usize> {
    if total == 0 {
        return Vec::new();
    }
    let first = first.min(total - 1);
    let last = (first + count.max(1)).min(total) - 1;
    let mut pages: Vec<usize> = (first / PAGE..=last / PAGE).collect();
    if first == 0 {
        return pages;
    }
    let ahead = AHEAD_ROWS.max(3 * count);
    let below = |within: usize| {
        let next = last / PAGE + 1;
        (next * PAGE < total && next * PAGE - last <= within).then_some(next)
    };
    let above = |within: usize| {
        let page = first / PAGE;
        (page > 0 && first - page * PAGE < within).then(|| page - 1)
    };
    let (forward, back) = if down {
        (below(ahead), above(BEHIND_ROWS))
    } else {
        (above(ahead), below(BEHIND_ROWS))
    };
    pages.extend(forward);
    pages.extend(back);
    pages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station(id: usize) -> BrowseStation {
        BrowseStation {
            name: format!("S{id}").into(),
            url: format!("https://s{id}.example/").into(),
            provider_id: format!("st_{id}").into(),
            ..Default::default()
        }
    }

    fn rows(from: usize, count: usize) -> Vec<BrowseStation> {
        (from..from + count).map(station).collect()
    }

    const T0: Duration = Duration::ZERO;

    #[test]
    fn rows_are_placed_by_number_and_the_rest_are_placeholders() {
        let model = StationPages::new(Pages::new(12216));
        assert_eq!(model.row_count(), 12216);
        assert!(model.row_data(5000).unwrap().placeholder);
        assert!(model.row_data(12216).is_none());
        let changed = model.land(
            122,
            PAGE,
            rows(12200, 16),
            Some(1),
            Some(12216),
            Came::Network,
            T0,
        );
        assert_eq!(changed, (12200..12216).collect::<Vec<_>>());
        assert_eq!(model.row_data(12215).unwrap().name, "S12215");
        assert!(model.row_data(12199).unwrap().placeholder);
        // The same rows again change nothing
        let again = model.land(
            122,
            PAGE,
            rows(12200, 16),
            Some(1),
            Some(12216),
            Came::Network,
            T0,
        );
        assert!(again.is_empty());
        // A picked stream (a row held) is kept; a placeholder stays one
        let mut row = model.row_data(12201).unwrap();
        row.codec = "AAC".into();
        model.set_row_data(12201, row);
        assert_eq!(model.row_data(12201).unwrap().codec, "AAC");
        model.set_row_data(3, station(3));
        assert!(model.row_data(3).unwrap().placeholder);
    }

    /// The list's length costs nothing: a list of a hundred million rows
    /// holds the pages that came and the logos set, and no more
    #[test]
    fn nothing_is_held_per_row_of_the_list() {
        let total = 100_000_000;
        let model = StationPages::new(Pages::new(total));
        let logos = PageLogos::new(total);
        assert_eq!((model.row_count(), logos.row_count()), (total, total));
        assert_eq!(model.with(|p| p.pages.len()), 0);
        assert_eq!(logos.held(), 0);
        let last = total / PAGE - 1;
        model.land(
            last,
            PAGE,
            rows(last * PAGE, PAGE),
            Some(1),
            Some(total),
            Came::Network,
            T0,
        );
        assert!(!model.row_data(total - 1).unwrap().placeholder);
        assert!(model.row_data(total / 2).unwrap().placeholder);
        assert_eq!(logos.row_data(total - 1).unwrap().size().width, 0);
        assert_eq!(model.with(|p| p.pages.len()), 1);
        assert_eq!(model.with(|p| p.rows().count()), PAGE);
        assert_eq!(logos.held(), 0);
    }

    #[test]
    fn a_page_of_another_snapshot_shows_and_is_asked_about() {
        let mut pages = Pages::new(1000);
        // From the cache before any answer: shown, the snapshot unknown
        pages.land(0, PAGE, rows(0, 100), Some(5), Some(1000), Came::Cache, T0);
        assert_eq!(pages.trust(0), Some(Trust::Unsure));
        // The page in view is asked about once per opening
        assert_eq!(
            pages.plan(&[0], false, T0),
            vec![Ask::Check {
                page: 0,
                limit: PAGE
            }]
        );
        // The directory is on snapshot 6, page 0 unchanged (a 304)
        pages.land(
            0,
            PAGE,
            rows(0, 100),
            Some(6),
            Some(1000),
            Came::Network,
            T0,
        );
        assert_eq!(pages.gen(), Some(6));
        assert_eq!(pages.plan(&[0], false, T0), vec![]);
        // Page 1 from the cache, of snapshot 5: shown, then asked about
        pages.land(
            1,
            PAGE,
            rows(100, 100),
            Some(5),
            Some(1000),
            Came::Cache,
            T0,
        );
        assert!(matches!(pages.trust(1), Some(Trust::Stale { .. })));
        assert_eq!(
            pages.plan(&[1], false, T0),
            vec![Ask::Check {
                page: 1,
                limit: PAGE
            }]
        );
        // A 200 replaces its rows in place: only the rows that differ
        let mut new = rows(100, 100);
        new[7] = station(9999);
        let landed = pages.land(1, PAGE, new, Some(6), Some(1000), Came::Network, T0);
        assert_eq!(landed.changed, vec![107]);
        assert_eq!(pages.trust(1), Some(Trust::Ready));
    }

    #[test]
    fn a_newer_snapshot_puts_the_others_in_doubt_and_an_older_never_wins() {
        let mut pages = Pages::new(1000);
        pages.land(
            0,
            PAGE,
            rows(0, 100),
            Some(6),
            Some(1000),
            Came::Network,
            T0,
        );
        pages.land(
            1,
            PAGE,
            rows(100, 100),
            Some(6),
            Some(1000),
            Came::Network,
            T0,
        );
        pages.land(
            2,
            PAGE,
            rows(200, 100),
            Some(7),
            Some(1001),
            Came::Network,
            T0,
        );
        assert_eq!(pages.gen(), Some(7));
        assert_eq!(pages.total(), 1001, "the newest total");
        assert!(matches!(pages.trust(0), Some(Trust::Stale { .. })));
        assert!(matches!(pages.trust(1), Some(Trust::Stale { .. })));
        // A server behind the others: shown, kept in doubt, asked about
        // again only a minute later; the generation stays
        pages.land(
            3,
            PAGE,
            rows(300, 100),
            Some(6),
            Some(990),
            Came::Network,
            T0,
        );
        assert_eq!(pages.gen(), Some(7));
        assert_eq!(pages.total(), 1001, "its total is not taken");
        assert!(!pages.plan(&[3], false, T0).contains(&Ask::Check {
            page: 3,
            limit: PAGE
        }));
        let later = SEARCH_BEHIND_RECHECK + Duration::from_secs(1);
        assert!(pages.plan(&[3], false, later).contains(&Ask::Check {
            page: 3,
            limit: PAGE
        }));
    }

    #[test]
    fn the_length_follows_the_directory_and_a_short_page_ends_the_list() {
        let model = StationPages::new(Pages::new(1000));
        model.land(
            0,
            PAGE,
            rows(0, 100),
            Some(1),
            Some(1000),
            Came::Network,
            T0,
        );
        model.land(
            9,
            PAGE,
            rows(900, 40),
            Some(1),
            Some(1000),
            Came::Network,
            T0,
        );
        assert_eq!(model.row_count(), 940, "the page ended early");
        model.land(
            9,
            PAGE,
            rows(900, 40),
            Some(2),
            Some(1200),
            Came::Network,
            T0,
        );
        assert_eq!(model.row_count(), 940, "still short in the newer snapshot");
        model.land(
            5,
            PAGE,
            rows(500, 100),
            Some(3),
            Some(300),
            Came::Network,
            T0,
        );
        assert_eq!(model.row_count(), 300, "shorter");
        assert!(
            model.with(|p| p.held().all(|k| k < 3)),
            "pages past the end go"
        );
    }

    #[test]
    fn a_station_in_two_pages_of_different_snapshots_rechecks_the_older() {
        let mut pages = Pages::new(1000);
        pages.land(
            0,
            PAGE,
            rows(0, 100),
            Some(6),
            Some(1000),
            Came::Network,
            T0,
        );
        pages.land(
            1,
            PAGE,
            rows(100, 100),
            Some(6),
            Some(1000),
            Came::Network,
            T0,
        );
        // Page 1 was of 6; a station of it moved up into page 0 in 7
        let mut moved = rows(0, 100);
        moved[99] = station(100);
        pages.land(0, PAGE, moved, Some(7), Some(1000), Came::Network, T0);
        assert!(matches!(pages.trust(1), Some(Trust::Stale { .. })));
        assert_eq!(pages.trust(0), Some(Trust::Ready));
    }

    #[test]
    fn a_short_first_page_is_replaced_when_more_is_wanted() {
        let mut pages = Pages::new(298);
        pages.land(0, 20, rows(0, 20), Some(1), Some(298), Came::Network, T0);
        assert_eq!(pages.plan(&[0], false, T0), vec![], "not scrolled");
        assert_eq!(
            pages.plan(&[0], true, T0),
            vec![Ask::Load {
                page: 0,
                limit: PAGE
            }]
        );
        pages.land(0, PAGE, rows(0, 100), Some(1), Some(298), Came::Network, T0);
        assert_eq!(
            pages.plan(&[0, 1], true, T0),
            vec![Ask::Load {
                page: 1,
                limit: PAGE
            }]
        );
        // The list ends where the directory says, not at a short preview
        assert_eq!(pages.total(), 298);
        // A short page that is the whole list is all there is to ask for
        let mut few = Pages::new(12);
        few.land(0, 20, rows(0, 12), Some(1), Some(12), Came::Network, T0);
        assert_eq!(few.plan(&[0], true, T0), vec![], "nothing more to get");
    }

    #[test]
    fn a_page_the_directory_calls_fresh_is_not_asked_about_until_then() {
        let minute = Duration::from_secs(60);
        let mut pages = Pages::new(1000);
        pages.land(0, PAGE, rows(0, 100), Some(5), Some(1000), Came::Cache, T0);
        // Asked about for the opening; the answer was "still fresh"
        assert_eq!(pages.plan(&[0], false, T0).len(), 1);
        pages.land(0, PAGE, rows(0, 100), Some(5), Some(1000), Came::Cache, T0);
        pages.fresh_until(0, minute);
        assert_eq!(pages.plan(&[0], false, T0), vec![]);
        assert_eq!(
            pages.plan(&[0], false, minute - Duration::from_secs(1)),
            vec![]
        );
        // Once that time is over it is asked about (with its ETag)
        assert_eq!(
            pages.plan(&[0], false, minute),
            vec![Ask::Check {
                page: 0,
                limit: PAGE
            }]
        );
    }

    #[test]
    fn a_new_list_knows_the_snapshot_the_list_before_learned() {
        // The directory is on 6, and answered since the dialog opened
        let mut pages = Pages::new(1000).knowing(Some(6), true);
        // Its first page from the disk, of 6: nothing to ask
        pages.land(0, PAGE, rows(0, 100), Some(6), Some(1000), Came::Cache, T0);
        assert_eq!(pages.trust(0), Some(Trust::Ready));
        assert_eq!(pages.plan(&[0], false, T0), vec![]);
        // A page from the disk of 5: asked about
        pages.land(
            1,
            PAGE,
            rows(100, 100),
            Some(5),
            Some(1000),
            Came::Cache,
            T0,
        );
        assert_eq!(
            pages.plan(&[0, 1], false, T0),
            vec![Ask::Check {
                page: 1,
                limit: PAGE
            }]
        );
        // An answer for the search before says the directory is on 7 now
        pages.learn(Some(7), T0);
        assert_eq!(pages.gen(), Some(7));
        assert_eq!(
            pages.plan(&[0], false, T0),
            vec![Ask::Check {
                page: 0,
                limit: PAGE
            }]
        );
        pages.learn(Some(6), T0);
        assert_eq!(pages.gen(), Some(7), "never back");
        // The dialog opened again: the page in view is asked about once
        pages.opened();
        assert!(pages.plan(&[0], false, T0).contains(&Ask::Check {
            page: 0,
            limit: PAGE
        }));
    }

    #[test]
    fn a_failed_page_waits_for_try_again() {
        let mut pages = Pages::new(1000);
        pages.fail(4, true);
        assert_eq!(
            pages.plan(&[4, 5], false, T0),
            vec![Ask::Load {
                page: 5,
                limit: PAGE
            }]
        );
        pages.retry();
        assert_eq!(
            pages.plan(&[4], false, T0),
            vec![Ask::Load {
                page: 4,
                limit: PAGE
            }]
        );
    }

    #[test]
    fn memory_holds_eight_pages_at_most_and_keeps_the_top_and_the_view() {
        let model = StationPages::new(Pages::new(12216));
        for k in 0..20 {
            model.land(
                k,
                PAGE,
                rows(k * PAGE, PAGE),
                Some(1),
                Some(12216),
                Came::Network,
                T0,
            );
            model.trim(&[k], k);
        }
        let held: Vec<usize> = model.with(|p| p.held().collect());
        assert_eq!(held, vec![0, 13, 14, 15, 16, 17, 18, 19]);
        assert!(model.row_data(500).unwrap().placeholder, "let go");
        // Pages in view are never let go, also far from where it is
        model.land(
            100,
            PAGE,
            rows(10000, PAGE),
            Some(1),
            Some(12216),
            Came::Network,
            T0,
        );
        let gone = model.trim(&[100, 19], 100);
        assert_eq!(gone.len(), PAGE);
        assert!(model.with(|p| p.trust(100).is_some() && p.trust(19).is_some()));
        assert_eq!(model.with(|p| p.held().count()), SEARCH_PAGES_KEPT);
    }

    #[test]
    fn the_pages_wanted_are_those_in_view_and_one_ahead() {
        // At the top: the page in view only (a list not scrolled asks for
        // nothing more)
        assert_eq!(wanted_pages(0, 15, 12216, true), vec![0]);
        // Over a page's edge: both
        assert_eq!(wanted_pages(95, 15, 12216, true), vec![0, 1]);
        // Scrolling down, near the next page: it too
        assert_eq!(wanted_pages(140, 15, 12216, true), vec![1, 2]);
        // Far from it: not yet
        assert_eq!(wanted_pages(110, 15, 12216, true), vec![1]);
        // Going up near the page above: it, and very near below: that too
        assert_eq!(wanted_pages(130, 15, 12216, false), vec![1, 0]);
        assert_eq!(wanted_pages(185, 10, 12216, false), vec![1, 2]);
        // The end: no page past it
        assert_eq!(wanted_pages(12201, 15, 12216, true), vec![122, 121]);
        assert_eq!(wanted_pages(0, 15, 0, true), Vec::<usize>::new());
    }

    #[test]
    fn a_flick_is_fast_and_a_jump_after_a_rest_is_not() {
        let ms = Duration::from_millis;
        let mut motion = Motion::default();
        assert_eq!(motion.moved(ms(0), 0), Speed::Slow);
        // A wheel: a few rows a frame
        assert_eq!(motion.moved(ms(16), 2), Speed::Slow);
        assert_eq!(motion.moved(ms(32), 4), Speed::Slow);
        assert!(motion.down());
        // A flick: 30 rows a frame
        assert_eq!(motion.moved(ms(48), 34), Speed::Fast);
        assert_eq!(motion.moved(ms(64), 64), Speed::Fast);
        // End after a rest: one jump, asked for at once
        assert_eq!(motion.moved(ms(1000), 12200), Speed::Slow);
        assert_eq!(motion.moved(ms(1016), 100), Speed::Fast);
        assert!(!motion.down());
    }

    #[test]
    fn logos_are_held_for_the_rows_that_have_one() {
        let logos = PageLogos::new(12216);
        assert_eq!(logos.row_count(), 12216);
        let image = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(2, 2));
        logos.set_row_data(9000, image);
        assert_eq!(logos.held(), 1);
        assert_eq!(logos.row_data(9000).unwrap().size().width, 2);
        logos.set_row_data(9000, slint::Image::default());
        assert_eq!(logos.held(), 0);
        logos.set_row_data(
            5,
            slint::Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1)),
        );
        logos.resize(4);
        assert_eq!((logos.row_count(), logos.held()), (4, 0));
    }
}

//! The Search Stations window: the directory's stations, the country and
//! genre filters' lists, and the flags

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use slint::{ComponentHandle, Model, ModelRc, SharedPixelBuffer, VecModel};

use radiotrope_app::config::ui::{
    SEARCH_BUSY_MAX_WAIT, SEARCH_BUSY_TRIES, SEARCH_BUSY_WAIT, SEARCH_MIN_GAP, SEARCH_PAGE_SIZE,
    SEARCH_TYPED_PAGE_SIZE,
};
use radiotrope_app::data::favorites::{FavoritesManager, PlayMetadata};
use radiotrope_app::data::types::Station;
use radiotrope_app::error::ServiceProblem;
use radiotrope_app::network::browse_logos::BrowseLogos;
use radiotrope_app::providers::types::{CategoryType, SearchOrder, SearchResults, StationFilter};
use radiotrope_app::providers::{RadiotropeProvider, StationProvider};

use crate::context::{lock, AppContext};
use crate::favorites_list::refresh_favorites;
use crate::player_ui::play_station_with_metadata;
use crate::{row_logos, App, BrowseStation, FilterEntry};

/// When each step of a next page happened, with its offset: asked for,
/// taken by the search thread, let go by its pace, fetched, shown. The
/// measurements read it (`search_review_measure`).
#[cfg(test)]
pub(crate) static TIMELINE: Mutex<Vec<(std::time::Instant, &'static str, usize)>> =
    Mutex::new(Vec::new());

/// Note a step of a page in [`TIMELINE`] (nothing outside the tests)
fn mark(_what: &'static str, _offset: usize) {
    #[cfg(test)]
    lock(&TIMELINE).push((std::time::Instant::now(), _what, _offset));
}

/// Wire the Search Stations window: searching and paging, the rows'
/// logos, the star and Play on a row, and the country and genre filters
pub(crate) fn setup(
    ui: &App,
    ctx: &AppContext,
    browse_logos: Arc<BrowseLogos>,
    settings: &radiotrope_app::data::settings::Settings,
) {
    let (favorites, logo_service) = (&ctx.favorites, &ctx.logos);

    // The order picked last, and a new one kept for the next run
    ui.set_search_order(order_code(order_of(&settings.search_order)).into());
    ui.on_search_order_changed(|order| {
        let order = order_code(order_of(&order));
        crate::window_settings::update_settings(|settings| settings.search_order = order.into());
    });
    // Bumped whenever the list on screen is replaced: a logo of the list
    // before, loaded late, is dropped
    let list_gen = Arc::new(AtomicU64::new(0));

    let row_logos = row_logos::RowLogos::start(
        ui.as_weak(),
        browse_logos,
        logo_service.clone(),
        list_gen.clone(),
    );
    let browse = Browse {
        ui: ui.as_weak(),
        state: Arc::new(Mutex::new(Listed {
            first: SEARCH_PAGE_SIZE,
            ..Default::default()
        })),
        asked: Default::default(),
        list: list_gen,
        row_logos: row_logos.clone(),
        favorites: favorites.clone(),
    };
    let worker = {
        let browse = browse.clone();
        SearchWorker::start(move |request, results| {
            let browse = browse.clone();
            crate::ui_thread::post(move || show_answer(&browse, &request, results));
        })
    };
    {
        let row_logos = row_logos.clone();
        let ctx = ctx.clone();
        ui.on_browse_rows_changed(move || {
            // Not for a dialog that just closed (its list may change as
            // it goes): nothing shows logos then
            if let Some(ui) = ctx.ui.upgrade().filter(|ui| ui.get_browse_open()) {
                row_logos.refresh(&ui);
            }
        });
    }
    {
        let browse = browse.clone();
        ui.on_browse_closed(move || {
            if let Some(ui) = browse.ui.upgrade() {
                browse.row_logos.release(&ui);
                shorten_closed_list(&ui, &browse);
                row_logos::return_freed_memory();
            }
        });
    }

    // The dialog opens on the list it had. One kept since yesterday shows
    // at once and is asked for again behind it.
    {
        let (browse, worker) = (browse.clone(), worker.clone());
        ui.on_browse_opened(move || {
            let Some(ui) = browse.ui.upgrade() else {
                return;
            };
            // The logos of the rows it opens on (a list that came while
            // it was closed has none yet)
            browse.row_logos.refresh(&ui);
            let old = list_age().is_some_and(|age| age >= LIST_FRESH);
            if old && ui.get_search_results().row_count() > 0 && !ui.get_search_loading() {
                let (query, first) = {
                    let listed = lock(&browse.state);
                    (listed.query.clone(), listed.first)
                };
                ask_first_page(&browse, &worker, query, first, true);
            }
        });
    }

    // search-stations callback: a name query within the filters, in an
    // order (nothing given shows the most played stations)
    {
        let (browse, worker) = (browse.clone(), worker.clone());
        ui.on_search_stations(move |query, country, genre, order| {
            let query = BrowseQuery {
                name: query.trim().to_string(),
                country: country.to_string(),
                genre: genre.to_string(),
                order: order_of(&order),
            };
            start_browse(&browse, &worker, query, SEARCH_PAGE_SIZE);
        });
    }

    // search-typed callback: the same for a name as it is typed (the
    // dialog waited for the keys to pause). A name's first page is short.
    {
        let (browse, worker) = (browse.clone(), worker.clone());
        ui.on_search_typed(move |query, country, genre, order| {
            let query = BrowseQuery {
                name: query.trim().to_string(),
                country: country.to_string(),
                genre: genre.to_string(),
                order: order_of(&order),
            };
            let limit = if query.name.is_empty() {
                SEARCH_PAGE_SIZE
            } else {
                SEARCH_TYPED_PAGE_SIZE
            };
            start_browse(&browse, &worker, query, limit);
        });
    }

    // A key was typed in the field: how long the dialog waits for the next
    // one before it searches, which follows the typist's pace
    {
        let pace = std::cell::RefCell::new(radiotrope_app::text::TypingPace::default());
        ui.on_search_typing_wait(move |shortest| {
            let shortest = std::time::Duration::from_millis(shortest.max(0) as u64);
            let wait = pace.borrow_mut().key(std::time::Instant::now(), shortest);
            wait.as_millis() as i64
        });
    }

    // load-more-stations callback
    {
        let (browse, worker) = (browse.clone(), worker.clone());
        ui.on_load_more_stations(move || {
            let Some(ui) = browse.ui.upgrade() else {
                return;
            };
            // The list is about to be replaced: its next page is not wanted
            if ui.get_search_loading() {
                ui.set_search_loading_more(false);
                return;
            }
            // The offset moves on only once the page is in the list, so a
            // list put aside meanwhile keeps the offset of the rows it holds
            let (query, offset, first_failed) = {
                let listed = lock(&browse.state);
                (listed.query.clone(), listed.next, listed.first_failed)
            };
            // The rows on screen are another search's (its first page
            // failed): Try Again asks for that first page
            if first_failed {
                ui.set_search_loading_more(false);
                return;
            }
            mark("asked", offset);
            worker.ask(PageRequest {
                query,
                offset,
                limit: SEARCH_PAGE_SIZE,
                keep_place: false,
                asked: browse.asked.load(Ordering::Relaxed),
            });
        });
    }

    // Try the failed browser request again: the first page, or the next one
    {
        let (browse, worker) = (browse.clone(), worker.clone());
        ui.on_retry_browse(move || {
            let Some(ui) = browse.ui.upgrade() else {
                return;
            };
            if ui.get_search_loading() || ui.get_search_loading_more() {
                return;
            }
            ui.set_search_error(Default::default());
            let (query, first, first_failed) = {
                let listed = lock(&browse.state);
                (listed.query.clone(), listed.first, listed.first_failed)
            };
            if ui.get_search_results().row_count() == 0 || first_failed {
                start_browse(&browse, &worker, query, first);
            } else {
                ui.set_search_loading_more(true);
                ui.invoke_load_more_stations();
            }
        });
    }

    // Star on a search result: add the station to favorites, or remove it
    {
        let row_logos = row_logos.clone();
        let ctx = ctx.clone();
        ui.on_toggle_browse_favorite(move |item| {
            let Some(ui) = ctx.ui.upgrade() else { return };
            let mut f = lock(&ctx.favorites);
            let existing = f
                .find_match(&item.url, Some(item.provider_id.as_str()))
                .map(|fav| fav.id());
            let mut removed = None;
            match existing {
                // One click removes; the Undo offered for a favorite
                // removed from the list puts it back
                Some(id) => removed = crate::favorites_ui::remove_keeping_place(&mut f, &id),
                None => {
                    use radiotrope_app::data::types::Favorite;
                    // With every stream the directory lists, and the one
                    // the row plays as its default
                    let fav = Favorite::from_station(station_of(&item));
                    if !item.logo_url.is_empty() {
                        // The browser already has the logo: no new download
                        if let Some(png) = row_logos.logos().cached_png(&item.logo_url) {
                            let _ = ctx.logos.cache().put_logo(&fav, &png);
                        }
                    }
                    let _ = f.add(fav);
                    // Starred again by hand: its Undo has nothing left to do
                    crate::favorites_ui::forget_undo_of(&ui, |removed| {
                        removed.url() == item.url.as_str()
                            || (!item.provider_id.is_empty()
                                && removed.station.provider_id.as_deref()
                                    == Some(item.provider_id.as_str()))
                    });
                }
            }
            let current = ui.get_station_url();
            ui.set_is_station_favorited(!current.is_empty() && f.is_favorite(&current));
            drop(f);
            crate::favorites_ui::save_favorites();
            refresh_favorites(&ui, &ctx.favorites, &ctx.logos);
            crate::favorites_ui::offer_undo(&ui, removed);
        });
    }

    // A filter's list opens: the countries or genres. Once loaded they
    // show at once; the directory is asked again behind them only when
    // they were loaded a while ago.
    {
        let ui_weak = ui.as_weak();
        ui.on_load_filter_entries(move |_kind| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !show_filter_entries(&ui) {
                ui.set_filter_entries(ModelRc::default());
                ui.set_filter_entries_error(Default::default());
                ui.set_filter_entries_loading(true);
            }
            ask_for_filter_lists(&ui);
        });
    }
    install_filter(ui);

    // The side panel of a wide window shows (or Try Again in it): its
    // picks, the countries and genres with the most stations. Lists
    // loaded before give them at once; otherwise the directory is asked.
    {
        let ui_weak = ui.as_weak();
        ui.on_load_top_filters(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !show_top_filters(&ui) {
                ui.set_top_filters_error(Default::default());
                ui.set_top_filters_loading(true);
            }
            ask_for_filter_lists(&ui);
        });
    }

    // play-station callback
    {
        let ctx = ctx.clone();
        ui.on_play_station(move |station| {
            if let Some(ui) = ctx.ui.upgrade() {
                // Its play is counted once it plays (Report Play Count)
                if !station.provider_id.is_empty() {
                    crate::app::controller::play_report::picked_from_directory(
                        &Station::new(station.name.as_str(), station.url.as_str()).with_provider(
                            radiotrope_app::providers::radiotrope::PROVIDER_ID,
                            Some(station.provider_id.to_string()),
                        ),
                    );
                }
                // Its default stream, with the others to fall back to
                play_station_with_metadata(&ui, &ctx, PlayMetadata::of(&station_of(&station)));
            }
        });
    }

    // A stream picked from a row's menu: the row plays that one from now
    // on, and so does the station's favorite, if it has one
    {
        let ctx = ctx.clone();
        ui.on_pick_browse_stream(move |row, stream| {
            let Some(ui) = ctx.ui.upgrade() else { return };
            let model = ui.get_search_results();
            let Some(item) = usize::try_from(row)
                .ok()
                .and_then(|row| model.row_data(row))
            else {
                return;
            };
            let item = with_stream(item, stream);
            model.set_row_data(row as usize, item.clone());
            let was = pick_favorite_stream(&mut lock(&ctx.favorites), &item);
            if let Some(was) = was {
                keep_favorite_logo(ctx.logos.cache(), &was, &item.url);
                crate::favorites_ui::save_favorites();
                refresh_favorites(&ui, &ctx.favorites, &ctx.logos);
            }
        });
    }
}

/// A closed dialog keeps up to this many stations of its list (whole
/// pages), to open on again in this session. Nothing of it is written to
/// disk.
const CLOSED_LIST_ROWS: usize = 3 * SEARCH_PAGE_SIZE;

/// How many rows of a list are kept when it closes: its first page and
/// as many next pages as [`CLOSED_LIST_ROWS`] has room for
fn closed_list_rows(first: usize) -> usize {
    let first = first.clamp(1, CLOSED_LIST_ROWS);
    first + (CLOSED_LIST_ROWS - first) / SEARCH_PAGE_SIZE * SEARCH_PAGE_SIZE
}

/// How long a kept list is shown as it is. Opened later than this after
/// its search, the dialog shows it at once and asks for it again.
const LIST_FRESH: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

thread_local! {
    /// When the list on screen came from the directory (its first page)
    static LIST_LOADED: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
    /// Time a test let pass since then
    #[cfg(test)]
    static LIST_AGED: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

/// How long ago the list on screen came
fn list_age() -> Option<std::time::Duration> {
    let age = LIST_LOADED.get()?.elapsed();
    #[cfg(test)]
    let age = age + LIST_AGED.get();
    Some(age)
}

/// Let `time` pass for the list on screen (a test's day)
#[cfg(test)]
pub(crate) fn age_list(time: std::time::Duration) {
    LIST_AGED.set(LIST_AGED.get() + time);
}

/// The dialog closed. It opens again as it was left: the list it had, at
/// the place it was scrolled to. A list paged far down would hold memory
/// for as long as the app runs, so of a long one the first pages stay
/// ([`CLOSED_LIST_ROWS`]); it keeps its place when that is among them, and
/// opens at its top otherwise.
fn shorten_closed_list(ui: &App, browse: &Browse) {
    let results = ui.get_search_results();
    let keep = closed_list_rows(lock(&browse.state).first);
    // Another list is on its way and replaces this one whole
    if results.row_count() <= keep || ui.get_search_loading() {
        return;
    }
    let kept: Vec<BrowseStation> = results.iter().take(keep).collect();
    // A page on its way belongs after the rows let go: it is dropped
    browse.asked.fetch_add(1, Ordering::Relaxed);
    browse.list.fetch_add(1, Ordering::Relaxed);
    // The next page asked for is the one after the last kept
    lock(&browse.state).next = keep;
    ui.set_search_loading_more(false);
    let in_view = ui.get_browse_visible_first().max(0) + ui.get_browse_visible_count().max(0);
    if in_view as usize > keep {
        ui.set_browse_scroll(0.0);
    }
    ui.set_browse_logos(ModelRc::from(std::rc::Rc::new(VecModel::from(vec![
        slint::Image::default();
        kept.len()
    ]))));
    ui.set_search_results(ModelRc::from(std::rc::Rc::new(VecModel::from(kept))));
    // The rest is asked for again when the list is scrolled to its end
    ui.set_has_more(true);
    // A failed next page was the old list's
    ui.set_search_error(Default::default());
}

/// How long the countries and genres are shown as loaded, before the
/// directory is asked for them again when a list or the side panel opens.
/// The one place that sets it.
const FILTER_LISTS_FRESH: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

thread_local! {
    /// The countries and genres are being asked for
    static FILTER_LISTS_ASKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// When they last came
    static FILTER_LISTS_LOADED: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

/// Ask the directory for its countries and genres (one answer has both),
/// for the open filter list and the side panel's picks. Not while they
/// are on their way already, or came a moment ago.
fn ask_for_filter_lists(ui: &App) {
    let fresh = FILTER_LISTS_LOADED
        .get()
        .is_some_and(|loaded| loaded.elapsed() < FILTER_LISTS_FRESH);
    if fresh || FILTER_LISTS_ASKED.replace(true) {
        return;
    }
    let ui_weak = ui.as_weak();
    let spawned = std::thread::Builder::new()
        .name("load-filters".into())
        .spawn(move || {
            let results = browse_directory().and_then(|p| p.browse_categories());
            crate::ui_thread::post(move || {
                FILTER_LISTS_ASKED.set(false);
                let Some(ui) = ui_weak.upgrade() else { return };
                match results {
                    Ok(categories) => {
                        FILTER_LISTS_LOADED.set(Some(std::time::Instant::now()));
                        let mut changed = false;
                        for kind in ["country", "genre"] {
                            changed |= keep_filter_entries(kind, filter_entries(kind, &categories));
                        }
                        // The same lists as on screen stay as they are: an
                        // open one keeps its rows and its place
                        if changed || ui.get_filter_entries_loading() {
                            show_filter_entries(&ui);
                        }
                        if changed || ui.get_top_filters_loading() {
                            show_top_filters(&ui);
                        }
                    }
                    Err(e) => {
                        // The same words as the search window. Lists
                        // loaded before stay on screen.
                        let problem = ServiceProblem::of(&e);
                        if ui.get_filter_entries_loading() {
                            ui.set_filter_entries_error(problem.message().into());
                            ui.set_filter_entries_loading(false);
                        }
                        if ui.get_top_filters_loading() {
                            ui.set_top_filters_error(problem.message().into());
                            ui.set_top_filters_loading(false);
                        }
                    }
                }
            });
        });
    if spawned.is_err() {
        FILTER_LISTS_ASKED.set(false);
    }
}

/// The order a code of the window or the settings stands for; one that is
/// not known (a settings file from another version) is the default
fn order_of(code: &str) -> SearchOrder {
    match code {
        "name" => SearchOrder::Name,
        "most-played" => SearchOrder::MostPlayed,
        _ => SearchOrder::Popular,
    }
}

/// An order's code, in the window and in the settings
fn order_code(order: SearchOrder) -> &'static str {
    match order {
        SearchOrder::Popular => "popular",
        SearchOrder::Name => "name",
        SearchOrder::MostPlayed => "most-played",
    }
}

/// What the station browser is listing: stations whose name matches,
/// within the filters, in an order. Each part may be empty; all empty
/// lists the most played stations. The next pages are asked for with the
/// same query, so they come in the same order.
#[derive(Clone, Default)]
struct BrowseQuery {
    pub(crate) name: String,
    /// ISO 3166-1 code
    pub(crate) country: String,
    /// The directory's genre slug
    pub(crate) genre: String,
    pub(crate) order: SearchOrder,
}

impl BrowseQuery {
    pub(crate) fn filter(&self) -> StationFilter {
        let given = |v: &str| Some(v.to_string()).filter(|v| !v.is_empty());
        StationFilter {
            name: given(&self.name),
            country: given(&self.country),
            genre: given(&self.genre),
            order: self.order,
            ..Default::default()
        }
    }
}

/// Fetch one page of browser results from the Radiotrope directory
fn fetch_browse_page(
    directory: &RadiotropeProvider,
    request: &PageRequest,
) -> radiotrope_app::error::Result<SearchResults> {
    directory.search_filtered(&request.query.filter(), request.limit, request.offset)
}

/// The directory the station browser lists, made once: it remembers where
/// each list's next page starts
fn browse_directory() -> radiotrope_app::error::Result<Arc<RadiotropeProvider>> {
    let mut made = lock(&DIRECTORY);
    if let Some(directory) = made.as_ref() {
        return Ok(directory.clone());
    }
    let directory = Arc::new(RadiotropeProvider::new()?);
    *made = Some(directory.clone());
    Ok(directory)
}

static DIRECTORY: Mutex<Option<Arc<RadiotropeProvider>>> = Mutex::new(None);

/// List another directory from now on (a test's own, on a local port)
#[cfg(test)]
pub(crate) fn use_directory(directory: RadiotropeProvider) {
    *lock(&DIRECTORY) = Some(Arc::new(directory));
}

/// What the Search Stations list is made of: what it lists, and where an
/// answer of the directory goes
#[derive(Clone)]
struct Browse {
    ui: slint::Weak<App>,
    /// What is listed, and how far it has paged
    state: Arc<Mutex<Listed>>,
    /// Bumped with every new search: the answer to an older one, and the
    /// next page of its list, are dropped when they come
    asked: Arc<AtomicU64>,
    /// Bumped whenever the list on screen is replaced (the rows' logos)
    list: Arc<AtomicU64>,
    row_logos: row_logos::RowLogos,
    favorites: Arc<Mutex<FavoritesManager>>,
}

/// What the list is of, and how far it has paged
#[derive(Default)]
struct Listed {
    query: BrowseQuery,
    /// Where its next page starts (the rows it holds, once its pages came)
    next: usize,
    /// How long its first page is: a name searched as it is typed has a
    /// short one ([`SEARCH_TYPED_PAGE_SIZE`])
    first: usize,
    /// Its first page failed and the rows on screen are the search before
    /// (the directory was busy): Try Again asks for the first page
    first_failed: bool,
}

/// A page of a list, to ask the directory for
struct PageRequest {
    query: BrowseQuery,
    offset: usize,
    /// How many stations
    limit: usize,
    /// A first page that brings the list on screen up to date: the list
    /// keeps its place when the new one is as long
    keep_place: bool,
    /// The search it belongs to ([`Browse::asked`] when it was made)
    asked: u64,
}

/// The one thread that asks the directory for stations. When it is free it
/// takes the newest request: one replaced while it waited is never sent.
/// The HTTP client can't be stopped midway, so a directory that hangs
/// holds this one thread until its timeout, not a thread for every filter
/// changed meanwhile.
#[derive(Clone, Default)]
struct SearchWorker {
    newest: Arc<(Mutex<Option<PageRequest>>, Condvar)>,
}

impl SearchWorker {
    /// Start the thread, which waits until there is a request. `answer`
    /// runs on it with each request sent and what the directory said.
    fn start(
        answer: impl Fn(PageRequest, radiotrope_app::error::Result<SearchResults>) + Send + 'static,
    ) -> Self {
        let this = Self::default();
        let newest = this.newest.clone();
        std::thread::Builder::new()
            .name("station-browse".into())
            .spawn(move || {
                let (lock, ready) = &*newest;
                let mut pace = Pace::default();
                // The newest request, once there is one
                let take = || {
                    let mut waiting = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(request) = waiting.take() {
                            return request;
                        }
                        waiting = ready.wait(waiting).unwrap_or_else(|e| e.into_inner());
                    }
                };
                // A request made within `wait`, if one is. One made since
                // the last was taken is there already: its wake-up came
                // when nobody waited, so it is looked for first.
                let newer_within = |wait| {
                    let mut waiting = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if waiting.is_none() {
                        waiting = ready
                            .wait_timeout(waiting, wait)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                    waiting.take()
                };
                'requests: loop {
                    let mut request = take();
                    mark("taken", request.offset);
                    let directory = browse_directory();
                    loop {
                        // A page the disk cache has fresh is shown at once:
                        // it sends nothing, so it waits for no pace
                        let cached = directory.as_ref().ok().and_then(|directory| {
                            directory.from_cache_only(|d| fetch_browse_page(d, &request))
                        });
                        if let Some(results) = cached {
                            mark("cached", request.offset);
                            answer(request, Ok(results));
                            continue 'requests;
                        }
                        // Not sooner than the directory allows: a request
                        // made meanwhile takes this one's place
                        let Some(wait) = pace.wait(&request) else {
                            break;
                        };
                        if let Some(newer) = newer_within(wait) {
                            request = newer;
                        }
                    }
                    mark("paced", request.offset);
                    pace.sent(&request);
                    let (results, rest) = match directory {
                        Ok(directory) => {
                            let results = fetch_browse_page(&directory, &request);
                            mark("fetched", request.offset);
                            (results, directory.take_busy())
                        }
                        Err(e) => (Err(e), None),
                    };
                    // Busy, but a list kept from before was there to
                    // show: it is shown, and the directory is still left
                    // alone for as long as it asked
                    if let (Ok(_), Some(retry_after)) = (&results, rest) {
                        pace.rest(retry_after);
                        answer(request, results);
                        continue;
                    }
                    // Busy: the same request again once the directory
                    // allows it, unless a newer one came meanwhile. The
                    // rows on screen stay until then.
                    let busy = results.as_ref().err().and_then(|e| e.busy_for());
                    if let Some(retry_after) = busy {
                        if pace.busy(&request, retry_after) {
                            let mut waiting = lock.lock().unwrap_or_else(|e| e.into_inner());
                            if waiting.is_none() {
                                *waiting = Some(request);
                            }
                            continue;
                        }
                    } else {
                        pace.not_busy();
                    }
                    answer(request, results);
                }
            })
            .ok();
        this
    }

    /// Ask for a page, in place of a request still waiting
    fn ask(&self, request: PageRequest) {
        let (lock, ready) = &*self.newest;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(request);
        ready.notify_one();
    }
}

/// When the search thread may send its next request: requests are
/// [`SEARCH_MIN_GAP`] apart, and a directory that said it is busy (429) is
/// left alone for as long as it asked. A list's second page may follow its
/// first at once (the list asks for it early, as it is scrolled), once.
/// A page the disk cache has sends nothing and is not paced.
#[derive(Default)]
struct Pace {
    last_sent: Option<std::time::Instant>,
    /// The request sent last: its search and offset
    last: Option<(u64, usize)>,
    busy_until: Option<std::time::Instant>,
    /// The request the directory was busy for (its search and offset),
    /// and how many times in a row
    busy_for: Option<(u64, usize)>,
    busy_tries: u32,
}

impl Pace {
    /// How long to wait before `request` may go; `None`: now
    fn wait(&self, request: &PageRequest) -> Option<std::time::Duration> {
        let now = std::time::Instant::now();
        // The next page right after its list's first: no gap
        let follows_first = request.offset > 0 && self.last == Some((request.asked, 0));
        let gap = self
            .last_sent
            .filter(|_| !follows_first)
            .map(|sent| sent + SEARCH_MIN_GAP);
        let until = gap.max(self.busy_until)?;
        (until > now).then(|| until - now)
    }

    fn sent(&mut self, request: &PageRequest) {
        self.last_sent = Some(std::time::Instant::now());
        self.last = Some((request.asked, request.offset));
    }

    /// The directory was busy for `request`. True when it is to be sent
    /// again (after its Retry-After); false when it has been tried
    /// [`SEARCH_BUSY_TRIES`] times, and the failure is to be shown.
    fn busy(&mut self, request: &PageRequest, retry_after: Option<std::time::Duration>) -> bool {
        self.rest(retry_after);
        let this = (request.asked, request.offset);
        if self.busy_for != Some(this) {
            self.busy_for = Some(this);
            self.busy_tries = 0;
        }
        self.busy_tries += 1;
        self.busy_tries < SEARCH_BUSY_TRIES
    }

    /// The directory said it is busy: nothing is sent for as long as it
    /// asked ([`SEARCH_BUSY_WAIT`] when it didn't say)
    fn rest(&mut self, retry_after: Option<std::time::Duration>) {
        let wait = retry_after
            .unwrap_or(SEARCH_BUSY_WAIT)
            .clamp(SEARCH_MIN_GAP, SEARCH_BUSY_MAX_WAIT);
        self.busy_until = Some(std::time::Instant::now() + wait);
    }

    fn not_busy(&mut self) {
        self.busy_until = None;
        self.busy_for = None;
        self.busy_tries = 0;
    }
}

/// Replace the browser list with the first page of `query`, `limit`
/// stations long, fetched in the background. The list on screen stays
/// until the answer comes. The answer to an older request that comes
/// later is dropped.
fn start_browse(browse: &Browse, worker: &SearchWorker, query: BrowseQuery, limit: usize) {
    ask_first_page(browse, worker, query, limit, false);
}

/// Ask for the first page of `query`, for a new list or (`keep_place`) to
/// bring the one on screen up to date
fn ask_first_page(
    browse: &Browse,
    worker: &SearchWorker,
    query: BrowseQuery,
    limit: usize,
    keep_place: bool,
) {
    // The list on screen is still the one paged so far while it is only
    // brought up to date: its offset moves when the answer is shown
    if !keep_place {
        *lock(&browse.state) = Listed {
            query: query.clone(),
            next: 0,
            first: limit,
            first_failed: false,
        };
    }
    let asked = browse.asked.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(ui) = browse.ui.upgrade() {
        ui.set_search_error(Default::default());
        ui.set_search_loading(true);
        // A page still loading for the old list is dropped when it comes
        ui.set_search_loading_more(false);
    }
    worker.ask(PageRequest {
        query,
        offset: 0,
        limit,
        keep_place,
        asked,
    });
}

/// The directory answered `request` (on the window's thread): show its
/// page, unless a newer search was made meanwhile
fn show_answer(
    browse: &Browse,
    request: &PageRequest,
    results: radiotrope_app::error::Result<SearchResults>,
) {
    let Some(ui) = browse.ui.upgrade() else {
        return;
    };
    if browse.asked.load(Ordering::Relaxed) != request.asked {
        return;
    }
    if request.offset > 0 {
        ui.set_search_loading_more(false);
        match results {
            Ok(results) => {
                lock(&browse.state).next = request.offset + request.limit;
                show_browse_results(&ui, results, true, browse);
                mark("shown", request.offset);
                // A page that came after the dialog closed: the closed
                // list is no longer for it
                if !ui.get_browse_open() {
                    shorten_closed_list(&ui, browse);
                }
            }
            // The offset stayed, so the retry asks for this page again
            Err(e) => show_browse_error(&ui, &e),
        }
        return;
    }
    // The list on screen was only to be brought up to date and the
    // directory can't be reached: it stays as it is, and is asked for
    // again the next time the dialog opens
    if request.keep_place && results.is_err() {
        ui.set_search_loading(false);
        return;
    }
    // The directory stayed busy: the rows on screen stay too (they are the
    // search before), with what happened and when it is tried again
    if let Err(e) = &results {
        if e.busy_for().is_some() && ui.get_search_results().row_count() > 0 {
            lock(&browse.state).first_failed = true;
            ui.set_search_loading(false);
            show_browse_error(&ui, e);
            return;
        }
    }
    // The list on screen until now goes, with the logos on their way to it
    browse.list.fetch_add(1, Ordering::Relaxed);
    let as_long = results
        .as_ref()
        .is_ok_and(|results| results.stations.len() >= ui.get_search_results().row_count());
    if !(request.keep_place && as_long) {
        ui.set_browse_scroll(0.0);
    }
    match results {
        Ok(results) => {
            {
                let mut listed = lock(&browse.state);
                listed.next = request.limit;
                listed.first = request.limit;
                // Also for a list only brought up to date: the rows are
                // its own again
                listed.first_failed = false;
            }
            LIST_LOADED.set(Some(std::time::Instant::now()));
            #[cfg(test)]
            LIST_AGED.set(std::time::Duration::ZERO);
            show_browse_results(&ui, results, false, browse)
        }
        Err(e) => {
            ui.set_search_results(ModelRc::default());
            ui.set_browse_logos(ModelRc::default());
            ui.set_has_more(false);
            ui.set_search_total(-1);
            show_browse_error(&ui, &e);
        }
    }
    ui.set_search_loading(false);
    // The keyboard's row and the focus follow the new list (or go to the
    // search field when there is none)
    ui.invoke_browse_answered();
}

/// Show a page of browser results, appending to the list or replacing it,
/// then load the logos of the rows on screen
fn show_browse_results(ui: &App, results: SearchResults, append: bool, browse: &Browse) {
    let mut new_items: Vec<BrowseStation> =
        results.stations.iter().map(station_to_browse).collect();
    {
        let f = lock(&browse.favorites);
        for item in &mut new_items {
            item.is_favorite = browse_is_favorite(&f, item);
            if item.is_favorite {
                *item = show_favorite_default(&f, item.clone());
            }
        }
    }
    // No logos yet: rows get theirs as they come on screen
    let no_logos = vec![slint::Image::default(); new_items.len()];
    if !(append && add_rows(ui, &new_items, &no_logos)) {
        ui.set_search_results(ModelRc::from(std::rc::Rc::new(VecModel::from(new_items))));
        ui.set_browse_logos(ModelRc::from(std::rc::Rc::new(VecModel::from(no_logos))));
    }
    ui.set_has_more(results.has_more);
    // "100 of 2500 stations", when the directory says how many it has
    let total = results.total.and_then(|total| i32::try_from(total).ok());
    ui.set_search_total(total.unwrap_or(-1));
    ui.set_search_error(Default::default());
    BROWSE_FAILURES.set(0);
    // A closed dialog shows no logos: an answer that comes after it
    // closed loads none (they come when it opens)
    if ui.get_browse_open() {
        browse.row_logos.refresh(ui);
    }
}

/// Add a page to the end of the list on screen: the rows there stay as
/// they are, so a long list costs a page no more than a short one. False
/// when the list is not one made here (nothing is added).
fn add_rows(ui: &App, stations: &[BrowseStation], logos: &[slint::Image]) -> bool {
    let (results, shown) = (ui.get_search_results(), ui.get_browse_logos());
    let lists = (
        results.as_any().downcast_ref::<VecModel<BrowseStation>>(),
        shown.as_any().downcast_ref::<VecModel<slint::Image>>(),
    );
    let (Some(results), Some(shown)) = lists else {
        return false;
    };
    if results.row_count() != shown.row_count() {
        return false;
    }
    results.extend_from_slice(stations);
    shown.extend_from_slice(logos);
    true
}

thread_local! {
    /// Station browser requests failed in a row, which spaces out the retries
    static BROWSE_FAILURES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Say why a station browser request failed, and when it is tried again
fn show_browse_error(ui: &App, e: &radiotrope_app::error::AppError) {
    let failures = BROWSE_FAILURES.get() + 1;
    BROWSE_FAILURES.set(failures);
    let problem = ServiceProblem::of(e);
    ui.set_search_error(problem.message().into());
    ui.set_search_retry_in(problem.retry_delay_secs(failures) as i32);
}

fn station_to_browse(s: &Station) -> BrowseStation {
    BrowseStation {
        name: s.name.as_str().into(),
        url: s.url.as_str().into(),
        logo_url: s.logo_url.as_deref().unwrap_or("").into(),
        country: s.country.as_deref().unwrap_or("").into(),
        genres: genre_names(s).into(),
        // radio-browser said "UNKNOWN" when it had no codec; show no badge
        codec: s
            .codec
            .as_deref()
            .filter(|c| !c.eq_ignore_ascii_case("unknown"))
            .unwrap_or("")
            .into(),
        bitrate: s.bitrate.unwrap_or(0) as i32,
        streams: crate::stream_edit::rows_of(s),
        provider_id: s.provider_id.as_deref().unwrap_or("").into(),
        is_favorite: false,
    }
}

/// The station a row stands for: its streams, with the one the row plays
/// (the directory's first, or the one picked from the row's stream menu)
/// as its default
fn station_of(item: &BrowseStation) -> Station {
    let streams: Vec<_> = item
        .streams
        .iter()
        .map(|row| crate::stream_edit::stream_of(&row))
        .collect();
    let mut station = Station::new(item.name.as_str(), item.url.as_str())
        .with_audio_info(
            Some(item.codec.to_string()).filter(|c| !c.is_empty()),
            u32::try_from(item.bitrate).ok().filter(|b| *b > 0),
        )
        .with_metadata(
            Some(item.country.to_string()).filter(|c| !c.is_empty()),
            None,
            Default::default(),
        )
        .with_provider(
            radiotrope_app::providers::radiotrope::PROVIDER_ID,
            Some(item.provider_id.to_string()).filter(|id| !id.is_empty()),
        )
        .with_logo_opt(Some(item.logo_url.to_string()).filter(|l| !l.is_empty()));
    if streams.iter().any(|s| s.url == station.url) {
        station.set_streams(streams, item.url.as_str());
    }
    station
}

/// The row with the stream at `index` of its streams as the one it plays;
/// unchanged when it has no such stream
pub(crate) fn with_stream(mut item: BrowseStation, index: i32) -> BrowseStation {
    let picked = usize::try_from(index)
        .ok()
        .and_then(|index| item.streams.row_data(index));
    if let Some(stream) = picked {
        item.url = stream.url;
        item.codec = stream.codec;
        item.bitrate = stream.bitrate;
    }
    item
}

/// A favorite plays its own default stream, whatever the directory lists
/// first: its row in the results shows that one as the stream it plays
fn show_favorite_default(favs: &FavoritesManager, item: BrowseStation) -> BrowseStation {
    let default = favs
        .find_match(&item.url, Some(item.provider_id.as_str()))
        .map(|fav| fav.url().to_string());
    let index = default.and_then(|url| item.streams.iter().position(|row| row.url == url.as_str()));
    match index.and_then(|index| i32::try_from(index).ok()) {
        Some(index) => with_stream(item, index),
        None => item,
    }
}

/// A stream was picked from a row's menu, to be played. A favorite takes
/// it as its default (and into its streams, when it didn't have it), so
/// it is what the favorite plays from now on. When a favorite changed: the
/// ID it had (a favorite's ID is made from its default stream's address).
fn pick_favorite_stream(favs: &mut FavoritesManager, item: &BrowseStation) -> Option<String> {
    let fav = favs
        .find_match(&item.url, Some(item.provider_id.as_str()))
        .cloned()?;
    if fav.url() == item.url.as_str() {
        return None;
    }
    let mut streams = fav.station.streams.clone();
    if !streams.iter().any(|s| s.url == item.url.as_str()) {
        let picked = station_of(item).default_stream();
        streams.push(picked);
    }
    let update =
        radiotrope_app::data::types::FavoriteUpdate::new().streams(streams, item.url.as_str());
    favs.update(&fav.id(), update).ok().map(|_| fav.id())
}

/// A favorite's default stream changed, and its ID with it. Its logo is
/// the station's, not the stream's: the cached one moves to the new ID, so
/// the favorite keeps its logo, also with no network to fetch it again.
fn keep_favorite_logo(cache: &radiotrope_app::data::cache::ImageCache, was: &str, url: &str) {
    let id = radiotrope_app::data::types::url_to_id(url);
    if cache.rename_id(was, &id) {
        crate::favorites_list::invalidate_logo_image(was);
        crate::favorites_list::invalidate_logo_image(&id);
    }
}

/// How many genres a row names
const ROW_GENRES: usize = 3;

/// A station's genres for its row, by name ("Blues, Jazz"): the first few,
/// A to Z (the station keeps them in no order)
fn genre_names(station: &Station) -> String {
    let mut names: Vec<&str> = station
        .genres
        .iter()
        .map(|genre| genre.trim())
        .filter(|genre| !genre.is_empty())
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    names.truncate(ROW_GENRES);
    names.join(", ")
}

/// A search result is a favorite by URL or by the provider's station ID
fn browse_is_favorite(favs: &FavoritesManager, item: &BrowseStation) -> bool {
    favs.find_match(&item.url, Some(item.provider_id.as_str()))
        .is_some()
}

/// Update the stars on the search results after favorites changed
pub(crate) fn mark_browse_favorites(ui: &App, favs: &FavoritesManager) {
    let model = ui.get_search_results();
    for i in 0..model.row_count() {
        let Some(mut item) = model.row_data(i) else {
            continue;
        };
        let fav = browse_is_favorite(favs, &item);
        if item.is_favorite != fav {
            item.is_favorite = fav;
            model.set_row_data(i, item);
        }
    }
    // Lists put aside for the other mode get theirs when shown again
}

// Decoded flag images keyed by country code. Flags are tiny and shared by many
// rows, so each is decoded once. Runs on the Slint event-loop thread only.
thread_local! {
    static FLAG_IMAGE_CACHE: std::cell::RefCell<HashMap<String, slint::Image>> =
        std::cell::RefCell::new(HashMap::new());
}

thread_local! {
    /// The directory's countries and genres, by kind ("country", "genre"),
    /// once loaded; a filter's list shows the ones that match its text
    static ALL_FILTER_ENTRIES: std::cell::RefCell<HashMap<String, Vec<FilterEntry>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// The directory's countries or genres (`kind`: "country" or "genre") as
/// filter entries, A to Z. Each has the name to show (the directory's own
/// for a genre, the English one for a country code) and the code to ask
/// the directory for (the genre's slug, the country's ISO code).
fn filter_entries(
    kind: &str,
    categories: &[radiotrope_app::providers::types::Category],
) -> Vec<FilterEntry> {
    let wanted = match kind {
        "genre" => CategoryType::Genre,
        _ => CategoryType::Country,
    };
    let mut entries: Vec<FilterEntry> = categories
        .iter()
        .filter(|c| c.category_type == wanted)
        .map(|c| {
            let code = match wanted {
                CategoryType::Country => c.code.clone().unwrap_or_default(),
                _ => c.id.clone(),
            };
            FilterEntry {
                flag: if wanted == CategoryType::Country {
                    flag_image(c.code.as_deref(), Some(&c.name))
                } else {
                    Default::default()
                },
                name: filter_name(wanted, &c.name, &code).into(),
                code: code.into(),
                station_count: c.station_count.unwrap_or(0) as i32,
            }
        })
        // One the directory can't be asked for is no use as a filter
        .filter(|e| !e.code.is_empty())
        .collect();
    entries.sort_by_key(|e| e.name.to_lowercase());
    entries
}

/// The name a filter entry shows. The directory names its genres ("Hip
/// Hop" for `hip-hop`) and the country table names the codes; should one
/// come without a name (empty, or the slug or code itself), a genre gets a
/// readable one made from its slug and a country keeps its code.
fn filter_name(kind: CategoryType, name: &str, code: &str) -> String {
    let name = name.trim();
    if kind == CategoryType::Genre && (name.is_empty() || name == code) {
        return name_from_slug(code);
    }
    name.to_string()
}

/// "hip-hop" -> "Hip Hop": a genre's slug as a name, for one the directory
/// gave no name
fn name_from_slug(slug: &str) -> String {
    slug.split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut letters = word.chars();
            match letters.next() {
                // "and" stays small inside a name ("Drum and Bass")
                _ if word == "and" => word.to_string(),
                Some(first) => first.to_uppercase().chain(letters).collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Forget the lists, as in a window just started
#[cfg(test)]
pub(crate) fn forget_filter_entries() {
    ALL_FILTER_ENTRIES.with_borrow_mut(|all| all.clear());
    FILTER_LISTS_ASKED.set(false);
    FILTER_LISTS_LOADED.set(None);
}

/// Keep a kind's entries for its filter's list. False when they are the
/// ones kept already.
pub(crate) fn keep_filter_entries(kind: &str, entries: Vec<FilterEntry>) -> bool {
    let same = |a: &FilterEntry, b: &FilterEntry| {
        a.code == b.code && a.name == b.name && a.station_count == b.station_count
    };
    ALL_FILTER_ENTRIES.with_borrow_mut(|all| {
        let kept = all.get(kind).is_some_and(|kept| {
            kept.len() == entries.len() && kept.iter().zip(&entries).all(|(a, b)| same(a, b))
        });
        if !kept {
            all.insert(kind.to_string(), entries);
        }
        !kept
    })
}

/// How many countries and genres the side panel offers to pick from
/// (`in-top` in station-browser.slint looks at as many)
const TOP_FILTERS: usize = 5;

/// The entries with the most stations, most first; ones with as many stay
/// A to Z, as the list is
fn top_entries(all: &[FilterEntry]) -> Vec<FilterEntry> {
    let mut top = all.to_vec();
    top.sort_by_key(|entry| std::cmp::Reverse(entry.station_count));
    top.truncate(TOP_FILTERS);
    top
}

/// Show the side panel's picks, from the lists once both are loaded.
/// False while they are not.
pub(crate) fn show_top_filters(ui: &App) -> bool {
    let top = ALL_FILTER_ENTRIES.with_borrow(|all| {
        Some((
            top_entries(all.get("country")?),
            top_entries(all.get("genre")?),
        ))
    });
    let Some((countries, genres)) = top else {
        return false;
    };
    ui.set_top_countries(ModelRc::from(std::rc::Rc::new(VecModel::from(countries))));
    ui.set_top_genres(ModelRc::from(std::rc::Rc::new(VecModel::from(genres))));
    ui.set_top_filters_error(Default::default());
    ui.set_top_filters_loading(false);
    true
}

/// Narrow the open filter list as its text box is typed in
pub(crate) fn install_filter(ui: &App) {
    let ui_weak = ui.as_weak();
    ui.on_filter_filter_entries(move |_| {
        if let Some(ui) = ui_weak.upgrade() {
            show_filter_entries(&ui);
        }
    });
}

/// Show the open filter list's entries that match its text box, best match
/// first. False while that kind has not been loaded.
pub(crate) fn show_filter_entries(ui: &App) -> bool {
    let kind = ui.get_filter_kind();
    let text = ui.get_filter_entries_text();
    let entries = ALL_FILTER_ENTRIES.with_borrow(|all| {
        all.get(kind.as_str())
            .map(|all| matching_entries(all, &text))
    });
    let Some(entries) = entries else { return false };
    ui.set_filter_entries(ModelRc::from(std::rc::Rc::new(VecModel::from(entries))));
    ui.set_filter_entries_error(Default::default());
    ui.set_filter_entries_loading(false);
    true
}

/// The entries a typed text finds, whatever the case: names that start
/// with it first, then names with a word that starts with it, then names
/// that have it anywhere, each group A to Z as the list is. A country is
/// also found by its code ("gb"). Nothing typed finds everything.
fn matching_entries(all: &[FilterEntry], text: &str) -> Vec<FilterEntry> {
    let needle = text.trim().to_lowercase();
    if needle.is_empty() {
        return all.to_vec();
    }
    let rank = |entry: &FilterEntry| -> Option<u8> {
        let name = entry.name.to_lowercase();
        if name.starts_with(&needle) || entry.code.to_lowercase() == needle {
            Some(0)
        } else if name
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.starts_with(&needle))
        {
            Some(1)
        } else if name.contains(&needle) {
            Some(2)
        } else {
            None
        }
    };
    let mut found: Vec<(u8, &FilterEntry)> = all
        .iter()
        .filter_map(|entry| rank(entry).map(|rank| (rank, entry)))
        .collect();
    // Stable: each rank keeps the list's order
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, entry)| entry.clone()).collect()
}

/// Flag image for a country (an empty image if there is no flag for it)
pub(crate) fn flag_image(country_code: Option<&str>, country: Option<&str>) -> slint::Image {
    use radiotrope_app::data::flags;

    let Some(code) = flags::flag_code(country_code, country) else {
        return Default::default();
    };
    FLAG_IMAGE_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .entry(code)
            .or_insert_with_key(|code| {
                flags::flag_png(code)
                    .and_then(|png| image::load_from_memory(png).ok())
                    .map(|img| {
                        let rgba = img.to_rgba8();
                        let pixel_buf = SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                            rgba.as_raw(),
                            rgba.width(),
                            rgba.height(),
                        );
                        slint::Image::from_rgba8(pixel_buf)
                    })
                    .unwrap_or_default()
            })
            .clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory station with three streams, as its row
    fn three_streams() -> BrowseStation {
        use radiotrope_app::data::types::Stream;
        let station = Station::new("Jazz FM", "http://a.test")
            .with_streams(vec![
                Stream::new("http://a.test").with_audio_info(Some("AAC".into()), Some(128)),
                Stream {
                    hls: true,
                    status: Some("online".into()),
                    ..Stream::new("http://b.test").with_audio_info(Some("MP3".into()), Some(64))
                },
                Stream::new("http://c.test"),
            ])
            .with_provider(
                radiotrope_app::providers::radiotrope::PROVIDER_ID,
                Some("st_0000000000001".into()),
            )
            .with_logo("http://a.test/logo.png")
            .with_metadata(Some("Greece".into()), None, Default::default());
        station_to_browse(&station)
    }

    fn page(asked: u64, offset: usize) -> PageRequest {
        PageRequest {
            query: BrowseQuery::default(),
            offset,
            limit: SEARCH_PAGE_SIZE,
            keep_place: false,
            asked,
        }
    }

    /// A list's second page follows its first at once; any other request
    /// keeps the gap after the one before (SNAP-1)
    #[test]
    fn the_second_page_follows_the_first_with_no_gap() {
        let mut pace = Pace::default();
        assert_eq!(
            pace.wait(&page(1, 0)),
            None,
            "the first request goes at once"
        );
        pace.sent(&page(1, 0));
        assert_eq!(pace.wait(&page(1, 100)), None, "its next page too");
        // Another search, or another list's page, waits for the gap
        assert!(pace.wait(&page(2, 0)).is_some());
        assert!(pace.wait(&page(2, 100)).is_some());
        // Once only: the page after waits
        pace.sent(&page(1, 100));
        assert!(pace.wait(&page(1, 200)).is_some());
        // A busy directory is still left alone, also for a second page
        pace.sent(&page(3, 0));
        pace.rest(Some(std::time::Duration::from_secs(5)));
        let wait = pace.wait(&page(3, 100)).expect("a wait");
        assert!(wait > std::time::Duration::from_secs(4));
    }

    #[test]
    fn a_row_shows_the_default_stream_and_keeps_them_all() {
        let row = three_streams();
        assert_eq!(
            (row.url.as_str(), row.codec.as_str(), row.bitrate),
            ("http://a.test", "AAC", 128)
        );
        assert_eq!(row.streams.row_count(), 3);

        // And is the station it came from
        let station = station_of(&row);
        assert_eq!(station.url, "http://a.test");
        assert_eq!(station.backups(), ["http://b.test", "http://c.test"]);
        assert!(station.streams[1].hls);
        assert_eq!(station.streams[1].status.as_deref(), Some("online"));
        assert_eq!(station.provider_id.as_deref(), Some("st_0000000000001"));
        assert_eq!(station.country.as_deref(), Some("Greece"));
        assert_eq!(station.logo_url.as_deref(), Some("http://a.test/logo.png"));
    }

    #[test]
    fn picking_a_stream_makes_it_the_one_the_row_plays() {
        let row = with_stream(three_streams(), 1);
        assert_eq!(
            (row.url.as_str(), row.codec.as_str(), row.bitrate),
            ("http://b.test", "MP3", 64)
        );
        let station = station_of(&row);
        assert_eq!(station.url, "http://b.test");
        // The list keeps the directory's order; the others are tried in it
        assert_eq!(station.backups(), ["http://a.test", "http://c.test"]);
        let play = PlayMetadata::of(&station);
        assert_eq!(play.url, "http://b.test");
        assert_eq!(play.backups, ["http://a.test", "http://c.test"]);

        // A stream nothing is known of shows no codec or bitrate
        let row = with_stream(row, 2);
        assert_eq!(
            (row.url.as_str(), row.codec.as_str(), row.bitrate),
            ("http://c.test", "", 0)
        );
        // No such stream: the row stays
        assert_eq!(with_stream(row.clone(), 3).url, "http://c.test");
        assert_eq!(with_stream(row, -1).url, "http://c.test");
    }

    #[test]
    fn a_row_without_a_list_is_a_station_with_its_one_stream() {
        let row = BrowseStation {
            name: "Old".into(),
            url: "http://old.test".into(),
            codec: "MP3".into(),
            bitrate: 96,
            ..Default::default()
        };
        let station = station_of(&row);
        assert_eq!(station.streams.len(), 1);
        assert_eq!(station.bitrate, Some(96));
        assert_eq!(station.provider_id, None);
    }

    #[test]
    fn a_stream_picked_for_a_favorite_becomes_its_default() {
        use radiotrope_app::data::types::{url_to_id, Favorite};
        let mut favs = FavoritesManager::new();
        // Starred from the row: it has every stream
        favs.add(Favorite::from_station(station_of(&three_streams())))
            .unwrap();

        // Its row shows the favorite's default; picking it again changes nothing
        assert!(pick_favorite_stream(&mut favs, &three_streams()).is_none());

        let picked = with_stream(three_streams(), 2);
        assert_eq!(
            pick_favorite_stream(&mut favs, &picked),
            Some(url_to_id("http://a.test"))
        );
        let fav = favs.get(&url_to_id("http://c.test")).unwrap();
        assert_eq!(fav.url(), "http://c.test");
        assert_eq!(fav.station.streams.len(), 3);
        assert_eq!(favs.count(), 1);

        // Results listed later show that default on its row
        let row = show_favorite_default(&favs, three_streams());
        assert_eq!(row.url, "http://c.test");

        // A station that is no favorite: nothing to change
        let mut none = FavoritesManager::new();
        assert!(pick_favorite_stream(&mut none, &picked).is_none());
        assert_eq!(
            show_favorite_default(&none, three_streams()).url,
            "http://a.test"
        );
    }

    #[test]
    fn a_favorite_keeps_its_logo_when_another_stream_is_picked() {
        use radiotrope_app::data::cache::ImageCache;
        use radiotrope_app::data::types::{url_to_id, Favorite};
        let folder = std::env::temp_dir().join(format!(
            "radiotrope_stream_pick_logo_{}",
            std::process::id()
        ));
        let cache = ImageCache::with_dir(folder.clone()).unwrap();
        let mut favs = FavoritesManager::new();
        let fav = Favorite::from_station(station_of(&three_streams()));
        let logo = b"the station's logo".to_vec();
        cache.put_logo(&fav, &logo).unwrap();
        cache.set_source(&fav.id(), "https://logos.test/a.png");
        favs.add(fav).unwrap();

        let picked = with_stream(three_streams(), 2);
        let was = pick_favorite_stream(&mut favs, &picked).unwrap();
        keep_favorite_logo(&cache, &was, &picked.url);

        // The favorite has another ID now, and its logo under it
        let fav = favs.get(&url_to_id("http://c.test")).unwrap().clone();
        assert_ne!(fav.id(), was);
        assert_eq!(cache.get_logo(&fav), Some(logo));
        assert!(cache.source(&fav.id()).is_some(), "with where it came from");
        assert!(!cache.has(&was), "and no copy is left under the old one");
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn a_favorite_takes_in_a_stream_it_didnt_have() {
        use radiotrope_app::data::types::{url_to_id, Favorite};
        let mut favs = FavoritesManager::new();
        // Saved when the directory listed one stream for it
        favs.add(Favorite::new("Jazz FM", "http://a.test").with_provider(
            radiotrope_app::providers::radiotrope::PROVIDER_ID,
            Some("st_0000000000001".into()),
        ))
        .unwrap();
        assert!(pick_favorite_stream(&mut favs, &with_stream(three_streams(), 1)).is_some());
        let fav = favs.get(&url_to_id("http://b.test")).unwrap();
        let urls: Vec<&str> = fav.station.streams.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(urls, ["http://a.test", "http://b.test"]);
        assert_eq!(fav.station.bitrate, Some(64));
        assert!(fav.station.streams[1].hls);
    }

    #[test]
    fn filter_entries_take_the_kind_asked_for_with_the_code_the_directory_wants() {
        use radiotrope_app::providers::types::Category;
        let categories = || {
            vec![
                Category::new("rock", "Rock", CategoryType::Genre).with_station_count(9),
                Category::new("ambient", "Ambient", CategoryType::Genre),
                Category::new("GR", "Greece", CategoryType::Country)
                    .with_code(Some("GR".into()))
                    .with_station_count(4),
                // No code: the directory can't be asked for it
                Category::new("Atlantis", "Atlantis", CategoryType::Country),
                Category::new("ell", "Greek", CategoryType::Language),
            ]
        };

        let genres = filter_entries("genre", &categories());
        let names: Vec<_> = genres.iter().map(|e| e.name.to_string()).collect();
        assert_eq!(names, ["Ambient", "Rock"], "A to Z");
        assert_eq!(genres[1].code, "rock", "the slug");
        assert_eq!(genres[1].station_count, 9);

        let countries = filter_entries("country", &categories());
        assert_eq!(countries.len(), 1);
        assert_eq!(
            (countries[0].name.as_str(), countries[0].code.as_str()),
            ("Greece", "GR")
        );

        // Languages aren't a filter
        assert!(filter_entries("genre", &categories())
            .iter()
            .all(|e| e.name != "Greek"));
    }

    fn entry(name: &str, code: &str) -> FilterEntry {
        FilterEntry {
            name: name.into(),
            code: code.into(),
            station_count: 1,
            flag: Default::default(),
        }
    }

    #[test]
    fn a_genre_shows_its_name_and_is_asked_for_by_its_slug() {
        use radiotrope_app::providers::types::Category;
        let genres = filter_entries(
            "genre",
            &[
                Category::new("hip-hop", "Hip Hop", CategoryType::Genre),
                Category::new("r-and-b", "R&B", CategoryType::Genre),
                // Should the directory ever send a genre without a name
                Category::new("drum-and-bass", "drum-and-bass", CategoryType::Genre),
                Category::new("lo-fi", "", CategoryType::Genre),
            ],
        );
        let shown: Vec<_> = genres
            .iter()
            .map(|e| (e.name.as_str(), e.code.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("Drum and Bass", "drum-and-bass"),
                ("Hip Hop", "hip-hop"),
                ("Lo Fi", "lo-fi"),
                ("R&B", "r-and-b"),
            ]
        );
        assert_eq!(name_from_slug("hip-hop"), "Hip Hop");
        assert_eq!(name_from_slug("jazz"), "Jazz");
    }

    #[test]
    fn typing_finds_names_that_start_with_it_first() {
        let all = [
            entry("Reunion", "RE"),
            entry("Tunisia", "TN"),
            entry("United Arab Emirates", "AE"),
            entry("United Kingdom", "GB"),
            entry("United States", "US"),
        ];
        let names = |text: &str| -> Vec<String> {
            matching_entries(&all, text)
                .iter()
                .map(|e| e.name.to_string())
                .collect()
        };
        assert_eq!(names("").len(), 5, "nothing typed finds everything");
        assert_eq!(
            names(" UNI "),
            [
                "United Arab Emirates",
                "United Kingdom",
                "United States",
                "Reunion",
                "Tunisia"
            ]
        );
        // A later word that starts with it comes before a match inside one
        assert_eq!(names("k"), ["United Kingdom"]);
        assert_eq!(names("ar"), ["United Arab Emirates"]);
        assert_eq!(names("united k"), ["United Kingdom"]);
        // A country by its code
        assert_eq!(names("gb"), ["United Kingdom"]);
        assert!(names("atlantis").is_empty());
    }

    #[test]
    fn the_panel_picks_the_five_with_the_most_stations() {
        let counted = |name: &str, count: i32| FilterEntry {
            station_count: count,
            ..entry(name, name)
        };
        // A to Z, as the lists are kept
        let all = [
            counted("Austria", 40),
            counted("Belgium", 7),
            counted("France", 900),
            counted("Germany", 2500),
            counted("Greece", 40),
            counted("Ireland", 0),
            counted("United States", 6300),
        ];
        let names = |entries: &[FilterEntry]| -> Vec<String> {
            entries.iter().map(|e| e.name.to_string()).collect()
        };
        assert_eq!(
            names(&top_entries(&all)),
            ["United States", "Germany", "France", "Austria", "Greece"],
            "most stations first, a tie A to Z"
        );
        // Fewer than five: all of them
        assert_eq!(names(&top_entries(&all[..2])), ["Austria", "Belgium"]);
        assert!(top_entries(&[]).is_empty());
    }

    #[test]
    fn a_row_names_a_few_genres_in_a_steady_order() {
        let mut station = Station::new("Jazz FM", "http://jazz.test");
        assert_eq!(station_to_browse(&station).genres, "");
        station.genres = ["Soul", "Jazz", "Hip Hop", "Blues"]
            .map(String::from)
            .into();
        assert_eq!(station_to_browse(&station).genres, "Blues, Hip Hop, Jazz");
    }

    #[test]
    fn a_browse_query_asks_only_for_what_is_given() {
        assert_eq!(BrowseQuery::default().filter(), StationFilter::default());
        let query = BrowseQuery {
            name: "kiss".into(),
            country: "GR".into(),
            ..Default::default()
        };
        let filter = query.filter();
        assert_eq!(filter.name.as_deref(), Some("kiss"));
        assert_eq!(filter.country.as_deref(), Some("GR"));
        assert_eq!(filter.genre, None);
        assert_eq!(filter.order, SearchOrder::Popular);
    }

    #[test]
    fn a_browse_query_asks_in_its_order() {
        for (code, order) in [
            ("popular", SearchOrder::Popular),
            ("name", SearchOrder::Name),
            ("most-played", SearchOrder::MostPlayed),
        ] {
            assert_eq!(order_of(code), order);
            assert_eq!(order_code(order), code);
            let query = BrowseQuery {
                name: "kiss".into(),
                order: order_of(code),
                ..Default::default()
            };
            assert_eq!(query.filter().order, order);
        }
        // A code this version doesn't know is the default order
        assert_eq!(order_of("votes"), SearchOrder::Popular);
        assert_eq!(order_of(""), SearchOrder::Popular);
    }
}

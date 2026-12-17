//! Search Stations end to end, in the real `App`, headless: the window's own
//! handlers (`browse_ui`), a station directory on a local port, and the
//! software renderer. The tests guard what the dialog does with answers
//! that come late and with memory once it closes; the `#[ignore]`d ones at
//! the end measure memory, speed and frame times (see `measure`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use radiotrope_app::data::cache::ImageCache;
use radiotrope_app::data::favorites::FavoritesManager;
use radiotrope_app::network::browse_logos::BrowseLogos;
use radiotrope_app::network::LogoService;
use radiotrope_app::providers::RadiotropeProvider;

use super::*;
use crate::ui_thread::testing::Jobs;

/// The directory `browse_ui` lists and the held jobs are the process's:
/// one of these tests at a time
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// How long a test waits for the directory before it gives up
const PATIENCE: Duration = Duration::from_secs(20);

/// A station directory on a local port. A search for a name finds
/// `stations` stations called "<name> <n>"; a name that starts with "none"
/// finds nothing.
struct Directory {
    base: String,
    /// Every request seen, as "GET /v1/…"
    requests: Arc<Mutex<Vec<String>>>,
    /// Requests whose path and query contain the key wait this long
    delays: Arc<Mutex<HashMap<String, Duration>>>,
    /// Requests whose path and query contain one of these wait until it is
    /// let go
    held: Arc<Mutex<Vec<String>>>,
    /// Answer 503 to everything
    failing: Arc<AtomicBool>,
    /// How many stations every list has
    stations: Arc<AtomicUsize>,
    /// Station lists answered 429 ("busy", Retry-After: 1 s) before the
    /// directory answers again
    busy: Arc<Mutex<usize>>,
    /// The Retry-After of those answers, in seconds
    retry_after: Arc<AtomicUsize>,
    /// When each station list was asked for, with its request
    lists: Arc<Mutex<Vec<(Instant, String)>>>,
    /// How the directory pages, and which snapshot it is on
    edge: Arc<Mutex<Edge>>,
    /// Bytes of station lists sent (bodies, not packed), and how many
    /// lists were answered 304
    list_bytes: Arc<AtomicUsize>,
    not_modified: Arc<AtomicUsize>,
}

/// How the test directory answers lists
#[derive(Clone)]
struct Edge {
    /// It knows `offset` (and says it back); otherwise it pages by
    /// cursor only, as the directory does today
    by_offset: bool,
    /// The snapshot it is on, in the body and the headers
    snapshot: u64,
    /// Added to every station's name (the stations changed)
    renamed: String,
    /// Header lines sent with every list, its 304 too ("Cache-Control:
    /// public, max-age=60")
    headers: String,
}

impl Default for Edge {
    fn default() -> Self {
        Self {
            by_offset: false,
            snapshot: 1,
            renamed: String::new(),
            headers: String::new(),
        }
    }
}

/// ISO codes the directory lists stations for
const COUNTRIES: [&str; 46] = [
    "AE", "AR", "AT", "AU", "BE", "BG", "BR", "CA", "CH", "CL", "CO", "CZ", "DE", "DK", "ES", "FI",
    "FR", "GB", "GR", "HR", "HU", "IE", "IL", "IN", "IT", "JP", "KR", "MX", "NL", "NO", "NZ", "PL",
    "PT", "RO", "RS", "RU", "SE", "SI", "SK", "TN", "TR", "UA", "US", "UY", "VE", "ZA",
];

/// As many genres as the real directory has
const GENRES: usize = 273;

impl Directory {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
        let origin = format!("http://{}", listener.local_addr().expect("its address"));
        let directory = Self {
            base: format!("{origin}/v1"),
            requests: Default::default(),
            delays: Default::default(),
            held: Default::default(),
            failing: Default::default(),
            stations: Arc::new(AtomicUsize::new(2500)),
            busy: Default::default(),
            retry_after: Arc::new(AtomicUsize::new(1)),
            lists: Default::default(),
            edge: Default::default(),
            list_bytes: Default::default(),
            not_modified: Default::default(),
        };
        let (requests, delays, held, failing, stations) = (
            directory.requests.clone(),
            directory.delays.clone(),
            directory.held.clone(),
            directory.failing.clone(),
            directory.stations.clone(),
        );
        let (busy, lists) = (directory.busy.clone(), directory.lists.clone());
        let edge = directory.edge.clone();
        let (list_bytes, not_modified) =
            (directory.list_bytes.clone(), directory.not_modified.clone());
        let retry_after = directory.retry_after.clone();
        let logo = Arc::new(logo_png());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (busy, lists) = (busy.clone(), lists.clone());
                let retry_after = retry_after.clone();
                let edge = edge.clone();
                let (list_bytes, not_modified) = (list_bytes.clone(), not_modified.clone());
                let (requests, delays, held, failing, stations, origin, logo) = (
                    requests.clone(),
                    delays.clone(),
                    held.clone(),
                    failing.clone(),
                    stations.clone(),
                    origin.clone(),
                    logo.clone(),
                );
                // Each on its own thread: a slow answer holds up no other
                std::thread::spawn(move || {
                    let Ok(read) = stream.try_clone() else { return };
                    let mut reader = BufReader::new(read);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let mut header = String::new();
                    // The ETag a cached list was stored with, if sent
                    let mut if_none_match = None;
                    while reader.read_line(&mut header).unwrap_or(0) > 2 {
                        if let Some((name, value)) = header.split_once(':') {
                            if name.eq_ignore_ascii_case("if-none-match") {
                                if_none_match = Some(value.trim().to_string());
                            }
                        }
                        header.clear();
                    }
                    let target = line.split(' ').nth(1).unwrap_or("").to_string();
                    requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(format!("GET {target}"));
                    let list = target.starts_with("/v1/stations");
                    if list {
                        lists
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((Instant::now(), target.clone()));
                    }
                    let too_many = list && {
                        let mut left = busy.lock().unwrap_or_else(|e| e.into_inner());
                        let busy = *left > 0;
                        *left = left.saturating_sub(1);
                        busy
                    };
                    if too_many {
                        let body = r#"{"error":"rate_limited"}"#;
                        let _ = write!(
                            stream,
                            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {}\r\n\
                             Content-Type: application/json\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n{body}",
                            retry_after.load(Ordering::Relaxed),
                            body.len()
                        );
                        return;
                    }
                    let delay = delays
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .find(|(key, _)| target.contains(key.as_str()))
                        .map(|(_, delay)| *delay);
                    if let Some(delay) = delay {
                        std::thread::sleep(delay);
                    }
                    let waiting = Instant::now();
                    while waiting.elapsed() < PATIENCE
                        && held
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .iter()
                            .any(|key| target.contains(key.as_str()))
                    {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    let (snapshot, more_headers) = {
                        let edge = edge.lock().unwrap_or_else(|e| e.into_inner());
                        let headers = if edge.headers.is_empty() {
                            String::new()
                        } else {
                            format!("{}\r\n", edge.headers)
                        };
                        (edge.snapshot, headers)
                    };
                    let (status, kind, body) = if failing.load(Ordering::Relaxed) {
                        (503, "application/json", b"{}".to_vec())
                    } else if target.starts_with("/logo/") {
                        (200, "image/png", logo.to_vec())
                    } else {
                        let total = stations.load(Ordering::Relaxed);
                        let edge = edge.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        let (status, body) = answer_on(&origin, &target, total, &edge);
                        (status, "application/json", body.into_bytes())
                    };
                    // A station list carries an ETag, as the directory's
                    // do: asked with it, an unchanged list is a 304
                    let etag = (list && status == 200).then(|| {
                        use std::hash::{Hash, Hasher};
                        let mut hash = std::collections::hash_map::DefaultHasher::new();
                        // Of the content: not of the snapshot's number
                        let text = String::from_utf8_lossy(&body);
                        text.split(",\"snapshot\"").next().hash(&mut hash);
                        format!("W/\"{:016x}\"", hash.finish())
                    });
                    if etag.is_some() && etag == if_none_match {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 304 Not Modified\r\nETag: {}\r\nRadiotrope-Snapshot: {snapshot}\r\n\
                             {more_headers}Content-Length: 0\r\nConnection: close\r\n\r\n",
                            etag.unwrap_or_default()
                        );
                        not_modified.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    let tag = etag
                        .map(|tag| {
                            format!(
                                "ETag: {tag}\r\nRadiotrope-Snapshot: {snapshot}\r\n{more_headers}"
                            )
                        })
                        .unwrap_or_default();
                    if list {
                        list_bytes.fetch_add(body.len(), Ordering::Relaxed);
                    }
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\n{tag}\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&body);
                });
            }
        });
        directory
    }

    fn delay(&self, part: &str, delay: Duration) {
        self.delays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(part.to_string(), delay);
    }

    /// Requests with `part` in their path and query get no answer until
    /// [`Self::let_go`]: a wait that no slow machine can outlast
    fn hold(&self, part: &str) {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(part.to_string());
    }

    fn let_go(&self, part: &str) {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key| key != part);
    }

    /// Answer the next `lists` station lists 429
    fn set_busy(&self, lists: usize) {
        *self.busy.lock().unwrap_or_else(|e| e.into_inner()) = lists;
    }

    /// The station lists asked for since `since`, with when
    fn lists_since(&self, since: Instant) -> Vec<(Instant, String)> {
        self.lists
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(at, _)| *at >= since)
            .cloned()
            .collect()
    }

    /// How many requests had `part` in their path and query
    fn asked(&self, part: &str) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|request| request.contains(part))
            .count()
    }
}

/// A logo as stations have them: bigger than a row shows it
fn logo_png() -> Vec<u8> {
    let img = image::RgbaImage::from_fn(256, 256, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
    });
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("a PNG");
    out
}

/// The directory's answer to a request, as `edge` answers: (status, JSON)
fn answer_on(origin: &str, target: &str, total: usize, edge: &Edge) -> (u16, String) {
    let url = reqwest::Url::parse(&format!("http://x{target}")).expect("a request target");
    let get = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    match url.path() {
        "/v1/stations" => {
            let name = get("q").unwrap_or_default();
            let total = match name.as_str() {
                name if name.starts_with("none") => 0,
                "few" => 3,
                _ => total,
            };
            let limit: usize = get("limit").and_then(|l| l.parse().ok()).unwrap_or(100);
            let offset: Option<usize> = get("offset")
                .and_then(|o| o.parse().ok())
                .filter(|_| edge.by_offset);
            let start: usize = offset
                .or_else(|| get("cursor").and_then(|c| c.parse().ok()))
                .unwrap_or(0)
                .min(total);
            let end = (start + limit).min(total);
            let label = match name.as_str() {
                "" => "Station".to_string(),
                // A name no row has room for
                "long" => "The Extraordinarily Long-Named Community Radio Station \
                           of the Northern Coastal Districts and Surrounding Islands"
                    .to_string(),
                _ => name.clone(),
            };
            let label = format!("{label}{}", edge.renamed);
            let stations: Vec<String> = (start..end)
                .map(|i| station_json(origin, &label, i))
                .collect();
            let next = if end < total {
                format!("\"{end}\"")
            } else {
                "null".into()
            };
            let echo = offset
                .map(|o| format!(r#","offset":{o}"#))
                .unwrap_or_default();
            (
                200,
                format!(
                    r#"{{"stations":[{}],"total":{total},"next_cursor":{next}{echo},"snapshot":{}}}"#,
                    stations.join(","),
                    edge.snapshot
                ),
            )
        }
        "/v1/genres" => {
            let items: Vec<String> = (0..GENRES)
                .map(|i| {
                    format!(
                        r#"{{"slug":"genre-{i}","name":"Genre {i}","stations":{}}}"#,
                        1000 - i
                    )
                })
                .collect();
            (200, format!(r#"{{"items":[{}]}}"#, items.join(",")))
        }
        "/v1/countries" => {
            let items: Vec<String> = COUNTRIES
                .iter()
                .enumerate()
                .map(|(i, code)| format!(r#"{{"code":"{code}","stations":{}}}"#, 5000 - 100 * i))
                .collect();
            (200, format!(r#"{{"items":[{}]}}"#, items.join(",")))
        }
        "/v1/languages" => (
            200,
            r#"{"items":[{"code":"eng","stations":9}]}"#.to_string(),
        ),
        "/v1/categories" => (200, r#"{"items":[]}"#.to_string()),
        _ => (404, "{}".to_string()),
    }
}

/// One station as the directory sends it: a logo of its own, three genres
/// and two streams
fn station_json(origin: &str, label: &str, i: usize) -> String {
    let n = i + 1;
    format!(
        r#"{{"id":"st_{i:013}","name":"{label} {n}","country":"{country}","region":"Region {r}",
           "city":null,"languages":["eng","deu"],"homepage":"https://station{n}.example/",
           "geo":null,"category":{{"code":10,"name":"Pop music"}},
           "genres":[{{"slug":"jazz","name":"Jazz"}},{{"slug":"soul","name":"Soul"}},
                     {{"slug":"blues","name":"Blues"}}],
           "status":"online","logo":"{origin}/logo/{n}.png","logo_source":"official",
           "streams":[{{"url":"https://stream{n}.example/live.mp3","codec":"mp3",
                        "bitrate_kbps":128,"hls":false,"status":"online"}},
                      {{"url":"https://stream{n}.example/live.aac","codec":"aac",
                        "bitrate_kbps":64,"hls":false,"status":"online"}}]}}"#,
        country = COUNTRIES[i % COUNTRIES.len()],
        r = i % 7,
    )
}

/// The window with Search Stations wired as in the app, on a directory of
/// the test's own
struct Search {
    ctx: crate::context::AppContext,
    ui: App,
    window: Rc<MinimalSoftwareWindow>,
    pixels: SharedPixelBuffer<Rgb8Pixel>,
    time: Rc<Cell<Duration>>,
    jobs: Jobs,
    directory: Directory,
    /// What the last frame drew again: the box around it, in pixels.
    /// `None` when nothing was drawn.
    drawn: Option<Drawn>,
    /// The logo caches' folder, removed at the end
    folder: std::path::PathBuf,
    _one_at_a_time: MutexGuard<'static, ()>,
}

/// The part of the window a frame drew again
#[derive(Clone, Copy, Debug, PartialEq)]
struct Drawn {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    /// Pixels drawn (the parts of the box that changed)
    pixels: u32,
}

/// What one frame cost the window's thread
#[derive(Clone, Copy, Default)]
struct Frame {
    /// The directory's answers and logos put on screen (our code)
    jobs: Duration,
    /// Timers, animations and change handlers
    update: Duration,
    /// The software renderer
    draw: Duration,
}

impl Frame {
    fn total(&self) -> Duration {
        self.jobs + self.update + self.draw
    }
}

impl Search {
    /// Save the window as it was drawn last, when `UX2R_SHOTS` names a folder
    fn shot(&self, name: &str) {
        let Ok(folder) = std::env::var("UX2R_SHOTS") else {
            return;
        };
        let _ = std::fs::create_dir_all(&folder);
        let name = name.replace([' ', '(', ')'], "-");
        let _ = image::save_buffer(
            std::path::Path::new(&folder).join(format!("{name}.png")),
            self.pixels.as_bytes(),
            self.pixels.width(),
            self.pixels.height(),
            image::ColorType::Rgb8,
        );
    }
}

static FOLDERS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The theme the window opens in ("dark" or "light")
    static SHOT_THEME: Cell<&'static str> = const { Cell::new("dark") };
}

impl Search {
    /// The window showing `shot` (one of the snapshot tool's), then wired
    /// to the directory. `keep_buffer`: draw only what changed.
    fn open(shot: &str, options: Options, keep_buffer: bool) -> Self {
        Self::open_with(shot, options, keep_buffer, &Default::default())
    }

    /// The same, with the settings the app was started with
    fn open_with(
        shot: &str,
        options: Options,
        keep_buffer: bool,
        settings: &radiotrope_app::data::settings::Settings,
    ) -> Self {
        let one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let platform = HeadlessPlatform {
            keep_buffer,
            ..Default::default()
        };
        let made = platform.window.clone();
        let time = platform.time.clone();
        slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
        let shot = SHOTS
            .iter()
            .find(|candidate| candidate.name == shot)
            .expect("the shot exists");
        let theme = SHOT_THEME.get();
        let Staged { ui, window, pixels } =
            stage(&made, shot, theme, &options).expect("the screen opens");

        let directory = Directory::start();
        crate::browse_ui::use_directory(
            RadiotropeProvider::with_base_url(&directory.base).expect("a directory client"),
        );
        crate::browse_ui::use_clock(time.clone());
        let jobs = crate::ui_thread::testing::hold();
        let folder = std::env::temp_dir().join(format!(
            "radiotrope_search_review_{}_{}",
            std::process::id(),
            FOLDERS.fetch_add(1, Ordering::SeqCst)
        ));
        let cache = |name: &str| ImageCache::with_dir(folder.join(name)).expect("a cache folder");
        let (tx, _rx) = crossbeam_channel::bounded(8);
        let ctx = crate::context::AppContext {
            ui: ui.as_weak(),
            tx: crate::app::ui_sender::UiSender::new(tx),
            state: Default::default(),
            favorites: Arc::new(Mutex::new(FavoritesManager::new())),
            logos: Arc::new(LogoService::with_cache(cache("favorites")).expect("a logo service")),
        };
        crate::browse_ui::setup(
            &ui,
            &ctx,
            Arc::new(BrowseLogos::with_cache(cache("browse"))),
            settings,
        );
        // The directory's own lists, not the snapshot tool's
        crate::browse_ui::forget_filter_entries();
        ui.set_top_countries(ModelRc::default());
        ui.set_top_genres(ModelRc::default());
        // Nothing of the test reaches the settings or the favorites on disk
        ui.on_search_order_changed(|_| {});
        ui.on_play_station(|_| {});
        let mut search = Self {
            ctx,
            ui,
            window,
            pixels,
            time,
            jobs,
            directory,
            drawn: None,
            folder,
            _one_at_a_time: one_at_a_time,
        };
        search.frame();
        search
    }

    /// The default window with the dialog as it opens
    fn open_default() -> Self {
        let mut search = Self::open("search-popular", Options::default(), false);
        search.search("");
        search
    }

    /// One frame: the clock moves on, the answers waiting are shown, the
    /// window draws what changed
    fn frame(&mut self) -> Frame {
        let jobs: Duration = self.jobs.run().iter().sum();
        let after_jobs = Instant::now();
        self.time.set(self.time.get() + Duration::from_millis(16));
        slint::platform::update_timers_and_animations();
        let after_update = Instant::now();
        let stride = self.pixels.width() as usize;
        let pixels = &mut self.pixels;
        let mut drawn = None;
        self.window.draw_if_needed(|renderer| {
            let region = renderer.render(pixels.make_mut_slice(), stride);
            let (at, size) = (region.bounding_box_origin(), region.bounding_box_size());
            drawn = Some(Drawn {
                x: at.x,
                y: at.y,
                width: size.width,
                height: size.height,
                pixels: region
                    .iter()
                    .map(|(_, part)| part.width * part.height)
                    .sum(),
            });
        });
        self.drawn = drawn;
        Frame {
            jobs,
            update: after_update - after_jobs,
            draw: after_update.elapsed(),
        }
    }

    /// Frames until `done`, waiting for the directory in between. The
    /// frames drawn.
    fn frames_until(&mut self, what: &str, done: impl Fn(&App) -> bool) -> Vec<Frame> {
        let deadline = Instant::now() + PATIENCE;
        let mut frames = vec![self.frame()];
        while !done(&self.ui) {
            assert!(Instant::now() < deadline, "waited too long for {what}");
            let job = self.jobs.run_next(Duration::from_millis(5));
            let mut frame = self.frame();
            frame.jobs += job.unwrap_or_default();
            frames.push(frame);
        }
        frames
    }

    /// Frames for `time` of the wall clock, with what comes meanwhile
    fn frames_for(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.jobs.run_next(Duration::from_millis(5));
            self.frame();
        }
    }

    /// Frames for `time`, with the window's clock moving as the wall
    /// clock does (the dialog's waits and the search thread's agree)
    fn frames_in_real_time(&mut self, time: Duration) {
        let until = Instant::now() + time;
        let mut last = Instant::now();
        loop {
            self.jobs.run_next(Duration::from_millis(4));
            let now = Instant::now();
            self.time.set(self.time.get() + (now - last));
            last = now;
            slint::platform::update_timers_and_animations();
            if now >= until {
                break;
            }
        }
    }

    /// Type `text` into the search field, a key at a time
    fn type_slowly(&mut self, text: &str, gap: Duration) {
        for c in text.chars() {
            type_text(&self.ui, &c.to_string());
            self.frames_in_real_time(gap);
        }
    }

    /// Frames until the directory has been asked for `part` (a piece of a
    /// request's path and query)
    fn until_asked(&mut self, part: &str) {
        let deadline = Instant::now() + PATIENCE;
        while self.directory.asked(part) == 0 {
            assert!(Instant::now() < deadline, "{part} was never asked for");
            self.frames_for(Duration::from_millis(5));
        }
    }

    /// Search for `name` as the dialog does, and wait for the first page
    fn search(&mut self, name: &str) -> Vec<Frame> {
        self.ui
            .invoke_search_stations(name.into(), "".into(), "".into(), "popular".into());
        self.frames_until("the first page", |ui| !ui.get_search_loading())
    }

    /// Ask for the next page as the list does near its end, and wait for it
    fn next_page(&mut self) -> Vec<Frame> {
        assert!(self.ui.get_has_more(), "the list has a next page");
        self.ui.set_search_loading_more(true);
        self.ui.invoke_load_more_stations();
        self.frames_until("the next page", |ui| !ui.get_search_loading_more())
    }

    /// Wait until the rows on screen have their logos
    fn logos_shown(&mut self) {
        self.frames_until("the logos", |ui| {
            let first = ui.get_browse_visible_first().max(0) as usize;
            let count = ui.get_browse_visible_count().max(0) as usize;
            let logos = ui.get_browse_logos();
            (first..first + count)
                .all(|row| logos.row_data(row).is_none_or(|logo| logo.size().width > 0))
        });
    }

    fn rows(&self) -> usize {
        self.ui.get_search_results().row_count()
    }

    fn first_name(&self) -> String {
        self.ui
            .get_search_results()
            .row_data(0)
            .map(|row| row.name.to_string())
            .unwrap_or_default()
    }

    /// Rows of the list that hold a decoded logo
    fn logos_held(&self) -> usize {
        self.ui
            .get_browse_logos()
            .iter()
            .filter(|logo| logo.size().width > 0)
            .count()
    }

    /// Esc, and the frames of the fade-out
    fn close(&mut self) {
        press(&self.ui, Key::Escape);
        for _ in 0..12 {
            self.frame();
        }
        assert!(!self.ui.get_dialog_open(), "Esc closed the dialog");
    }

    /// Open it again, as the menu and the shortcut do
    fn reopen(&mut self) {
        self.ui.invoke_open_search();
        self.frame();
    }

    /// Turn the wheel over the results
    fn wheel(&mut self, delta: f32) {
        let size = self
            .ui
            .window()
            .size()
            .to_logical(self.ui.window().scale_factor());
        let position = slint::LogicalPosition::new(size.width * 0.6, size.height * 0.62);
        self.ui
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        self.ui
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position,
                delta_x: 0.0,
                delta_y: delta,
            });
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

#[test]
fn both_stars_save_the_same_station_even_on_a_backup_offline() {
    use radiotrope_app::data::types::{Station, Stream};
    let search = Search::open("search-popular", Options::default(), false);
    let (ui, ctx) = (&search.ui, &search.ctx);
    search.directory.failing.store(true, Ordering::SeqCst);
    crate::favorites_ui::setup(ui, ctx);
    let mut station = Station::new("Jazz", "http://a.test")
        .with_provider("radiotrope", Some("st_0000000000001".into()))
        .with_streams(vec![
            Stream::new("http://a.test"),
            Stream {
                hls: true,
                status: Some("online".into()),
                ..Stream::new("http://b.test").with_audio_info(Some("AAC".into()), Some(96))
            },
            Stream::new("http://c.test"),
        ]);
    station.set_default("http://b.test");
    let row = crate::BrowseStation {
        name: station.name.as_str().into(),
        url: station.url.as_str().into(),
        provider_id: station.provider_id.as_deref().unwrap().into(),
        streams: crate::stream_edit::rows_of(&station),
        ..Default::default()
    };
    ui.invoke_toggle_browse_favorite(row);
    let path = search.folder.join("favorites.json");
    let saved = || {
        ctx.favorites.lock().unwrap().save_to(&path).unwrap();
        FavoritesManager::load_from(&path)
            .unwrap()
            .get_by_url(&station.url)
            .unwrap()
            .station
            .clone()
    };
    assert_eq!(saved(), station);
    std::fs::remove_file(&path).unwrap();
    *ctx.favorites.lock().unwrap() = FavoritesManager::new();
    crate::player_ui::setup_header(ui, ctx, Some(&station));
    ctx.state.lock().unwrap().stream_url = Some("http://c.test".into());
    ui.invoke_toggle_favorite();
    assert_eq!(saved(), station);
    let last = crate::window_settings::window_settings(&ctx.state.lock().unwrap(), ui).last_station;
    assert_eq!(last.as_ref(), Some(&station));

    // An edit after playback started survives an unstar and re-star.
    let key = radiotrope_app::data::types::url_to_id(&station.url);
    ctx.favorites
        .lock()
        .unwrap()
        .get_mut(&key)
        .unwrap()
        .station
        .name = "Edited".into();
    ui.invoke_toggle_favorite();
    assert!(ctx.favorites.lock().unwrap().is_empty());
    ui.invoke_toggle_favorite();
    assert_eq!(saved().name, "Edited");

    let mut other = station.clone();
    other.set_default("http://a.test");
    crate::player_ui::setup_header(ui, ctx, Some(&other));
    assert!(ui.get_is_station_favorited());
    ui.invoke_toggle_favorite();
    assert!(ctx.favorites.lock().unwrap().is_empty());
    ui.invoke_toggle_favorite();
    assert_eq!(saved().url, station.url);
    assert_eq!(ctx.favorites.lock().unwrap().count(), 1);

    ui.set_station_url("http://unrelated.test".into());
    ui.invoke_toggle_favorite();
    let favorites = ctx.favorites.lock().unwrap();
    let bare = favorites.get_by_url("http://unrelated.test").unwrap();
    assert_eq!(bare.station.provider_id, None);
    assert_eq!(bare.station.streams.len(), 1);
}

#[test]
fn a_new_search_wins_over_an_older_one_that_answers_later() {
    let mut search = Search::open_default();
    assert_eq!(search.first_name(), "Station 1");
    search.directory.delay("q=slow", Duration::from_millis(400));

    // The slow one is asked first and answers last
    search
        .ui
        .invoke_search_stations("slow".into(), "".into(), "".into(), "popular".into());
    search.frame();
    assert_eq!(search.first_name(), "Station 1", "the old list stays");
    assert!(search.ui.get_search_loading());
    // Sent once the search thread may (its requests are spaced out)
    let deadline = Instant::now() + PATIENCE;
    while search.directory.asked("q=slow") == 0 {
        assert!(Instant::now() < deadline, "waited too long for the request");
        search.frames_in_real_time(Duration::from_millis(10));
    }
    search.search("fast");
    assert_eq!(search.first_name(), "fast 1");
    assert_eq!(search.directory.asked("q=slow"), 1);

    search.frames_for(Duration::from_millis(700));
    assert_eq!(search.first_name(), "fast 1", "the late answer is dropped");
    assert_eq!(search.rows(), 100);
    assert!(!search.ui.get_search_loading());
    assert_eq!(search.ui.get_search_error(), "");
}

#[test]
fn a_new_search_drops_the_next_page_of_the_old_list() {
    let mut search = Search::open_default();
    search
        .directory
        .delay("cursor=100", Duration::from_millis(400));
    // The old list's second page is on its way
    search.ui.set_search_loading_more(true);
    search.ui.invoke_load_more_stations();
    search.frame();

    search.search("fast");
    search.frames_for(Duration::from_millis(700));
    assert_eq!(search.rows(), 100, "the old list's page is not added");
    assert!((0..100).all(|row| {
        search
            .ui
            .get_search_results()
            .row_data(row)
            .is_some_and(|station| station.name.starts_with("fast "))
    }));
    assert!(!search.ui.get_search_loading_more());

    // And the new list pages on from its own first page
    search.directory.delay("cursor=100", Duration::ZERO);
    search.next_page();
    assert_eq!(search.rows(), 200);
    let last = search.ui.get_search_results().row_data(199);
    assert_eq!(last.map(|station| station.name), Some("fast 200".into()));
}

/// The list's view and content, in logical pixels: the view rounded up to
/// whole rows (the rows the list keeps, less two either side), so within a
/// row of the real one
fn list_heights(search: &Search) -> (f32, f32) {
    let view = (search.ui.get_browse_visible_count() - 4).max(1) as f32 * 56.0;
    (view, search.rows() as f32 * 56.0 + 8.0)
}

/// Scroll the list so that `below` pixels of it are under the view
fn scroll_to_below(search: &mut Search, below: f32) {
    let (view, content) = list_heights(search);
    search
        .ui
        .set_browse_scroll(-(content - view - below).max(0.0));
    search.frame();
}

/// The next page is asked for while the view is still a few screens from
/// the end of the list, not as it reaches it (SNAP-1)
#[test]
fn the_next_page_is_asked_for_screens_before_the_end() {
    let mut search = Search::open_default();
    let screens = search.ui.get_browse_prefetch_screens();
    let rows = search.ui.get_browse_prefetch_rows();
    assert!(screens >= 2.0, "at least two screens ahead: {screens}");
    assert!(rows >= 30, "at least 30 rows ahead: {rows}");
    let (view, _) = list_heights(&search);
    let ahead = (screens * view).max(rows as f32 * 56.0);
    // A screen further than that: nothing yet
    scroll_to_below(&mut search, ahead + view);
    for _ in 0..3 {
        search.frame();
    }
    assert!(!search.ui.get_search_loading_more());
    assert_eq!(search.directory.asked("cursor=100"), 0);
    // Within it, well before the end
    scroll_to_below(&mut search, ahead - view);
    assert!(
        search.ui.get_search_loading_more(),
        "asked for {} px from the end",
        ahead - view
    );
    search.frames_until("the next page", |ui| !ui.get_search_loading_more());
    assert_eq!(search.rows(), 200);
    assert_eq!(search.directory.asked("cursor=100"), 1);

    // A new list put at its top asks for nothing, short as it is
    search
        .ui
        .invoke_search_typed("few".into(), "".into(), "".into(), "popular".into());
    search.frames_until("the new list", |ui| !ui.get_search_loading());
    search.frames_for(Duration::from_millis(50));
    assert_eq!(search.directory.asked("cursor="), 1);
    assert!(!search.ui.get_search_loading_more());
}

/// A page the disk cache has is shown at once: no request, and no wait for
/// the search thread's pace, also right after the page before (SNAP-1)
#[test]
fn a_page_in_the_disk_cache_is_shown_with_no_request_and_no_wait() {
    let mut search = Search::open("search-popular", Options::default(), false);
    let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
        .expect("a cache folder");
    let base = search.directory.base.clone();
    let provider =
        || RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).expect("a directory");
    crate::browse_ui::use_directory(provider());
    search.search("");
    search.next_page();
    search.next_page();
    // A new session; every request would now hang
    crate::browse_ui::use_directory(provider());
    let asked = search.directory.asked("/v1/stations");
    search.directory.hold("/v1/stations");
    crate::context::lock(&crate::browse_ui::TIMELINE).clear();
    search.search("");
    search.next_page();
    search.next_page();
    assert_eq!(search.rows(), 300);
    assert_eq!(
        search.directory.asked("/v1/stations"),
        asked,
        "nothing sent"
    );
    let steps: Vec<(&str, usize)> = crate::context::lock(&crate::browse_ui::TIMELINE)
        .iter()
        .map(|(_, step, offset)| (*step, *offset))
        .collect();
    for offset in [0, 100, 200] {
        assert!(steps.contains(&("cached", offset)), "{offset}: {steps:?}");
        assert!(
            !steps.contains(&("paced", offset)),
            "{offset} paced: {steps:?}"
        );
    }
    search.directory.let_go("/v1/stations");
}

/// A busy directory's wait holds no page the disk cache has: the list is
/// shown at once, with the directory still left alone (SNAP-1)
#[test]
fn a_list_in_the_disk_cache_does_not_wait_for_a_busy_directory() {
    let mut search = Search::open("search-popular", Options::default(), false);
    let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
        .expect("a cache folder");
    crate::browse_ui::use_directory(
        RadiotropeProvider::with_base_url_and_cache(&search.directory.base, cache)
            .expect("a directory"),
    );
    // A list in the cache, then another on screen
    search.search("");
    search.search("jazz");
    // The directory is busy, for longer than a test waits
    search.directory.retry_after.store(30, Ordering::Relaxed);
    search.directory.set_busy(100);
    search
        .ui
        .invoke_search_stations("rock".into(), "".into(), "".into(), "popular".into());
    search.until_asked("q=rock");
    let asked = search.directory.asked("/v1/stations");
    crate::context::lock(&crate::browse_ui::TIMELINE).clear();
    // Back to the first list: `search` gives up long before those 30 s
    search.search("");
    assert_eq!(search.first_name(), "Station 1");
    assert_eq!(
        search.directory.asked("/v1/stations"),
        asked,
        "nothing sent"
    );
    let steps: Vec<&str> = crate::context::lock(&crate::browse_ui::TIMELINE)
        .iter()
        .map(|(_, step, _)| *step)
        .collect();
    assert!(steps.contains(&"cached"), "{steps:?}");
    assert!(!steps.contains(&"paced"), "{steps:?}");
}

/// While the next page loads nothing changes on screen, unless it takes a
/// moment: then a thin line runs along the bottom of the list. The list
/// doesn't move when the page comes, and that frame is the only one drawn
/// (SNAP-1).
#[test]
fn a_page_loads_out_of_sight_and_the_list_stays_where_it_is() {
    let mut search = Search::open("search-popular", Options::default(), true);
    search.search("");
    search.logos_shown();
    // Until nothing is drawn any more (the dialog's own animations end)
    let mut quiet = 0;
    for _ in 0..200 {
        search.frame();
        quiet = if search.drawn.is_none() { quiet + 1 } else { 0 };
        if quiet == 5 {
            break;
        }
    }
    assert_eq!(quiet, 5, "the window settles");
    search.directory.hold("cursor=100");
    // The logos of the rows scrolled to would draw them: held, so what is
    // drawn is the page's alone
    search.directory.hold("/logo/");
    // At the very end of the list, the page still on its way
    scroll_to_below(&mut search, 0.0);
    assert!(search.ui.get_search_loading_more());
    let (scroll, first) = (
        search.ui.get_browse_scroll(),
        search.ui.get_browse_visible_first(),
    );
    // A moment: nothing drawn, no footer and no line
    search.frame();
    // (The search field's caret blinks above the list: that may draw)
    let field_bottom = 140;
    for frame in 0..12 {
        search.frame();
        assert!(
            search
                .drawn
                .is_none_or(|drawn| drawn.y + drawn.height as i32 <= field_bottom),
            "drawn while the page loads ({frame}): {:?}",
            search.drawn
        );
    }
    assert!(!search.ui.get_browse_more_hint());
    search.shot("snap-end-of-list-page-on-its-way");
    // It takes a while: the line
    for _ in 0..10 {
        search.frame();
    }
    assert!(search.ui.get_browse_more_hint());
    let line = search.drawn.expect("the line is drawn");
    assert!(line.height <= 2, "only the line: {line:?}");
    search.shot("snap-end-of-list-page-is-slow");

    search.directory.let_go("cursor=100");
    search.frames_until("the next page", |ui| !ui.get_search_loading_more());
    assert_eq!(search.rows(), 200);
    assert!(!search.ui.get_browse_more_hint());
    assert_eq!(
        search.ui.get_browse_scroll(),
        scroll,
        "the list didn't move"
    );
    assert_eq!(search.ui.get_browse_visible_first(), first);
    search.frame();
    search.shot("snap-end-of-list-page-came");

    // A quick page in the middle of the list: the frame that adds it is
    // the only one drawn for it, and the rows in view stay as they are
    let view = list_heights(&search).0;
    scroll_to_below(&mut search, 2.0 * view);
    search.frames_until("the page after", |ui| !ui.get_search_loading_more());
    for _ in 0..2 {
        search.frame();
        assert!(
            search
                .drawn
                .is_none_or(|drawn| drawn.y + drawn.height as i32 <= field_bottom),
            "nothing more is drawn for the page: {:?}",
            search.drawn
        );
    }
    assert_eq!(search.rows(), 300);
    assert!(!search.ui.get_browse_more_hint());
    search.directory.let_go("/logo/");
}

/// The scroll bar's thumb: its top and its height, in logical pixels
fn thumb(search: &Search) -> (f32, f32) {
    (
        search.ui.get_browse_thumb_y(),
        search.ui.get_browse_thumb_height(),
    )
}

/// A page that comes leaves the scroll bar's thumb where it is, at the
/// size it has, and the list where it is: the thumb doesn't jump back up
/// the track (SNAP-2)
#[test]
fn the_thumb_stays_where_it_is_when_a_page_comes() {
    let mut search = Search::open_default();
    let view = list_heights(&search).0;
    for page in 1..=3 {
        let cursor = format!("cursor={}", page * 100);
        search.directory.hold(&cursor);
        // Half a screen into the distance the page is asked for at
        let ahead = (search.ui.get_browse_prefetch_screens() * view)
            .max(search.ui.get_browse_prefetch_rows() as f32 * 56.0);
        scroll_to_below(&mut search, ahead - view / 2.0);
        assert!(search.ui.get_search_loading_more(), "page {page} asked for");
        search.frame();
        let (scroll, before) = (search.ui.get_browse_scroll(), thumb(&search));
        search.directory.let_go(&cursor);
        search.frames_until("the page", |ui| !ui.get_search_loading_more());
        search.frame();
        assert_eq!(search.rows(), 100 + page * 100);
        assert_eq!(search.ui.get_browse_scroll(), scroll, "the list moved");
        let after = thumb(&search);
        assert!(
            (after.0 - before.0).abs() < 0.5 && (after.1 - before.1).abs() < 0.5,
            "page {page}: the thumb was at {before:?} and is at {after:?}"
        );
        // It is not at the bottom of the track: the list goes on
        assert!(before.0 > 0.0 && before.0 + before.1 < view - 8.0);
    }
}

/// Scrolled down through its pages, the thumb only goes down, a little at
/// a time, and keeps its size (SNAP-2)
#[test]
fn the_thumb_only_goes_down_as_the_list_is_scrolled_through_its_pages() {
    let mut search = Search::open_default();
    let mut last = thumb(&search);
    let mut frames = 0;
    while search.rows() < 500 {
        frames += 1;
        assert!(frames < 2000, "the list never got to 500 rows");
        search.wheel(-120.0);
        if search.ui.get_search_loading_more() {
            search.jobs.run_next(Duration::from_millis(2));
        }
        search.frame();
        let now = thumb(&search);
        assert!(
            now.0 >= last.0 - 0.01,
            "the thumb went up, from {last:?} to {now:?} at {} rows",
            search.rows()
        );
        assert!(
            now.0 - last.0 < 12.0,
            "the thumb jumped, from {last:?} to {now:?} at {} rows",
            search.rows()
        );
        assert!(
            (now.1 - last.1).abs() < 2.0,
            "the thumb's size jumped, from {last:?} to {now:?}"
        );
        last = now;
    }
}

/// The list doesn't end where its rows do while a page is to come: the
/// wheel goes on into the places of that page's rows, which fill in where
/// they are. A view left at the end of the new rows asks for the page
/// after by itself (SNAP-2).
#[test]
fn the_list_goes_on_past_its_rows_while_the_next_page_loads() {
    let mut search = Search::open_default();
    let view = list_heights(&search).0;
    assert_eq!(search.ui.get_browse_reserve_rows(), 100);
    search.directory.hold("cursor=100");
    search.directory.hold("cursor=200");
    // The wheel turns well past the 100 rows there are
    let end = 100.0 * 56.0 + 8.0 - view;
    for _ in 0..60 {
        search.wheel(-240.0);
        search.frame();
    }
    for _ in 0..20 {
        search.frame();
    }
    let scrolled = -search.ui.get_browse_scroll();
    assert_eq!(search.rows(), 100);
    assert!(
        scrolled > end + 50.0 * 56.0,
        "the list went on past its rows: {scrolled} px, its rows end at {end}"
    );
    search.shot("snap2-rows-to-come");
    // No further than the page to come
    assert!(scrolled <= 200.0 * 56.0 + 8.0, "{scrolled}");
    let before = thumb(&search);
    search.directory.let_go("cursor=100");
    search.frames_until("the page", |ui| search_rows(ui) == 200);
    assert_eq!(-search.ui.get_browse_scroll(), scrolled, "the list moved");
    let after = thumb(&search);
    assert!(
        (after.0 - before.0).abs() < 0.5 && (after.1 - before.1).abs() < 0.5,
        "the thumb was at {before:?} and is at {after:?}"
    );
    // The view is at the end of the rows that came: the page after is
    // asked for with nothing scrolled
    search.until_asked("cursor=200");
    assert!(search.ui.get_search_loading_more());
    search.directory.let_go("cursor=200");
    search.frames_until("the page after", |ui| search_rows(ui) == 300);
    // That page ends well below the view: nothing more is asked for
    search.frames_for(Duration::from_millis(50));
    assert!(!search.ui.get_search_loading_more());
    assert_eq!(search.directory.asked("cursor=300"), 0);
}

fn search_rows(ui: &App) -> usize {
    ui.get_search_results().row_count()
}

/// The room for the rows to come is no more than the directory says it
/// has, and goes when the list ends or its next page fails: the view goes
/// back to the end of the rows (SNAP-2)
#[test]
fn the_room_for_the_next_page_ends_with_the_list() {
    let mut search = Search::open_default();
    let view = list_heights(&search).0;
    // 130 stations: the list is 130 rows tall with 100 of them there
    search.directory.stations.store(130, Ordering::Relaxed);
    search.search("jazz");
    assert_eq!(search.rows(), 100);
    assert_eq!(search.ui.get_browse_rows_sized(), 130);
    search.directory.hold("cursor=100");
    for _ in 0..60 {
        search.wheel(-240.0);
        search.frame();
    }
    for _ in 0..20 {
        search.frame();
    }
    let scrolled = -search.ui.get_browse_scroll();
    let end = 130.0 * 56.0 + 8.0;
    assert!(
        (scrolled + view - end).abs() <= 112.0,
        "at the end of 130 rows: {scrolled} + {view}"
    );
    // The last page: the thumb is at the bottom before and after it
    let before = thumb(&search);
    search.directory.let_go("cursor=100");
    search.frames_until("the last page", |ui| !ui.get_search_loading_more());
    search.frame();
    assert_eq!(search.rows(), 130);
    assert!(!search.ui.get_has_more());
    assert_eq!(-search.ui.get_browse_scroll(), scrolled);
    let after = thumb(&search);
    assert!(
        (after.0 - before.0).abs() < 0.5 && (after.1 - before.1).abs() < 0.5,
        "the thumb was at {before:?} and is at {after:?}"
    );

    // A page that fails: the list ends at its rows again
    search.directory.stations.store(2500, Ordering::Relaxed);
    search.search("rock");
    assert_eq!(search.ui.get_browse_rows_sized(), 200);
    search.directory.failing.store(true, Ordering::Relaxed);
    for _ in 0..60 {
        search.wheel(-240.0);
        search.frame();
    }
    search.frames_until("the failure", |ui| ui.get_search_error() != "");
    for _ in 0..20 {
        search.frame();
    }
    assert_eq!(search.rows(), 100);
    assert_eq!(search.ui.get_browse_rows_sized(), 100);
    let scrolled = -search.ui.get_browse_scroll();
    let end = 100.0 * 56.0 + 8.0;
    assert!(
        (scrolled + view - end).abs() <= 112.0,
        "back at the end of the 100 rows: {scrolled} + {view}"
    );
    search.directory.failing.store(false, Ordering::Relaxed);
}

/// The thumb follows the pointer that drags it, in a list with pages to
/// come and in one that is whole (SNAP-2)
#[test]
fn the_thumb_follows_the_pointer_that_drags_it() {
    let mut search = Search::open_default();
    for whole in [false, true] {
        if whole {
            search.directory.stations.store(60, Ordering::Relaxed);
            search.search("jazz");
            assert!(!search.ui.get_has_more());
        }
        // Until the dialog has slid in: the bar is where it stays
        let mut top = -1.0;
        for _ in 0..200 {
            search.frame();
            if search.ui.get_browse_bar_y() == top {
                break;
            }
            top = search.ui.get_browse_bar_y();
        }
        let x = search.ui.get_browse_bar_x();
        let (y, height) = thumb(&search);
        assert_eq!(y, 0.0);
        let at = |down: f32| slint::LogicalPosition::new(x, top + height / 2.0 + down);
        let window = search.ui.window();
        window.dispatch_event(WindowEvent::PointerMoved { position: at(0.0) });
        window.dispatch_event(WindowEvent::PointerPressed {
            position: at(0.0),
            button: slint::platform::PointerEventButton::Left,
        });
        for down in [10.0, 40.0, 90.0, 60.0] {
            search
                .ui
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position: at(down) });
            search.frame();
            search.frame();
            let (y, _) = thumb(&search);
            assert!(
                (y - down).abs() < 1.0,
                "dragged {down} px, the thumb is at {y} (whole list: {whole})"
            );
        }
        search
            .ui
            .window()
            .dispatch_event(WindowEvent::PointerReleased {
                position: at(60.0),
                button: slint::platform::PointerEventButton::Left,
            });
        search.frame();
    }
}

#[test]
fn the_next_page_is_added_to_the_list_on_screen() {
    let mut search = Search::open_default();
    let (list, logos) = (search.ui.get_search_results(), search.ui.get_browse_logos());
    search.logos_shown();
    let held = search.logos_held();
    assert!(held > 0, "the rows on screen have their logos");

    search.next_page();
    assert_eq!(search.rows(), 200);
    // The same lists, longer: the rows on screen are not made again
    assert!(search.ui.get_search_results() == list);
    assert!(search.ui.get_browse_logos() == logos);
    assert_eq!(search.ui.get_browse_logos().row_count(), 200);
    assert!(search.logos_held() >= held, "and keep their logos");
}

#[test]
fn closing_lets_go_of_the_logos_and_of_a_long_list() {
    let mut search = Search::open_default();
    search.next_page();
    search.logos_shown();
    assert!(search.logos_held() > 0);

    // A list of a few pages is there again when the dialog opens
    search.close();
    assert_eq!(search.logos_held(), 0, "no logo is held while closed");
    assert_eq!(search.rows(), 200);
    search.reopen();
    search.logos_shown();

    // Of a long one the first three pages stay, with the rest to ask for
    for _ in 0..3 {
        search.next_page();
    }
    assert_eq!(search.rows(), 500);
    // Its next page is on its way as the dialog closes
    search
        .directory
        .delay("cursor=500", Duration::from_millis(300));
    search.ui.set_search_loading_more(true);
    search.ui.invoke_load_more_stations();
    search.close();
    assert_eq!(search.logos_held(), 0);
    assert_eq!(search.rows(), 300);
    assert_eq!(search.ui.get_browse_logos().row_count(), 300);
    assert!(search.ui.get_has_more());
    assert!(!search.ui.get_search_loading_more());
    assert_eq!(search.ui.get_browse_scroll(), 0.0);
    search.frames_for(Duration::from_millis(600));
    assert_eq!(search.rows(), 300, "the late page is not added to it");
    assert_eq!(search.logos_held(), 0, "and no logo is loaded for it");

    search.reopen();
    assert_eq!(search.first_name(), "Station 1");
    search.next_page();
    assert_eq!(search.rows(), 400);
    let last = search.ui.get_search_results().row_data(399);
    assert_eq!(last.map(|station| station.name), Some("Station 400".into()));
}

#[test]
fn the_countries_and_genres_are_asked_for_once() {
    let mut search = Search::open_default();
    // A list opens while the side panel asks for its picks
    search.ui.set_filter_kind("country".into());
    search.ui.invoke_load_filter_entries("country".into());
    search.ui.invoke_load_top_filters();
    assert!(search.ui.get_filter_entries_loading());
    assert!(search.ui.get_top_filters_loading());
    search.frames_until("the lists", |ui| {
        !ui.get_filter_entries_loading() && !ui.get_top_filters_loading()
    });
    assert_eq!(search.ui.get_filter_entries().row_count(), COUNTRIES.len());
    assert_eq!(search.ui.get_top_countries().row_count(), 5);
    assert_eq!(search.ui.get_top_genres().row_count(), 5);
    assert_eq!(search.directory.asked("/v1/genres"), 1);
    assert_eq!(search.directory.asked("/v1/countries"), 1);

    // Opened again: they show at once, and nothing is asked
    for kind in ["genre", "country", "genre"] {
        search.ui.set_filter_kind(kind.into());
        search.ui.invoke_load_filter_entries(kind.into());
        assert!(!search.ui.get_filter_entries_loading());
        search.frames_for(Duration::from_millis(50));
    }
    assert_eq!(search.ui.get_filter_entries().row_count(), GENRES);
    search.ui.invoke_load_top_filters();
    search.frames_for(Duration::from_millis(50));
    assert_eq!(search.directory.asked("/v1/genres"), 1);
    assert_eq!(search.directory.asked("/v1/countries"), 1);
}

#[test]
fn esc_closes_the_dialog_while_the_directory_is_slow() {
    let mut search = Search::open_default();
    search.directory.delay("q=slow", Duration::from_millis(300));
    search
        .ui
        .invoke_search_stations("slow".into(), "".into(), "".into(), "popular".into());
    search.frame();
    assert!(search.ui.get_search_loading());
    search.close();

    // The answer comes to a closed dialog, which stays closed
    search.frames_for(Duration::from_millis(600));
    assert!(!search.ui.get_dialog_open());
    assert!(!search.ui.get_search_loading());
    assert_eq!(search.first_name(), "slow 1");
}

#[test]
fn a_directory_that_fails_says_so_and_a_retry_recovers() {
    let mut search = Search::open_default();
    search.directory.failing.store(true, Ordering::Relaxed);
    search.ui.set_browse_query("jazz".into());
    search.search("jazz");
    assert_eq!(search.rows(), 0);
    assert_ne!(search.ui.get_search_error(), "");
    assert!(
        search.ui.get_search_retry_in() > 0,
        "it is tried again by itself"
    );
    // Esc still closes it
    search.close();
    // Opened again with nothing listed, it asks again, and fails again
    search.reopen();
    search.frames_until("the next failure", |ui| !ui.get_search_loading());
    assert_ne!(search.ui.get_search_error(), "");

    search.directory.failing.store(false, Ordering::Relaxed);
    search.ui.invoke_retry_browse();
    search.frames_until("the retry", |ui| !ui.get_search_loading());
    assert_eq!(search.ui.get_search_error(), "");
    assert_eq!(search.first_name(), "jazz 1");

    // A next page that fails keeps the list, and the retry adds the page
    search.directory.failing.store(true, Ordering::Relaxed);
    search.next_page();
    assert_eq!(search.rows(), 100);
    assert_ne!(search.ui.get_search_error(), "");
    search.directory.failing.store(false, Ordering::Relaxed);
    search.ui.invoke_retry_browse();
    search.frames_until("the page", |ui| !ui.get_search_loading_more());
    assert_eq!(search.rows(), 200);
    assert_eq!(search.ui.get_search_error(), "");
}

#[test]
fn nothing_found_and_a_short_list_end_the_list() {
    let mut search = Search::open_default();
    search.search("none");
    assert_eq!(search.rows(), 0);
    assert!(!search.ui.get_has_more());
    assert_eq!(search.ui.get_search_error(), "");
    search.search("few");
    assert_eq!(search.rows(), 3);
    assert!(!search.ui.get_has_more());
}

#[test]
fn the_list_stays_with_its_focus_until_the_new_one_comes() {
    let mut search = Search::open_default();
    search.directory.hold("q=slow");
    // Into the list with the keyboard, and down it
    for _ in 0..4 {
        press(&search.ui, Key::DownArrow);
        search.frame();
    }
    assert!(search.ui.get_browse_list_focused());
    assert_eq!(search.ui.get_browse_active_row(), 3);

    search
        .ui
        .invoke_search_stations("slow".into(), "".into(), "".into(), "popular".into());
    for _ in 0..5 {
        search.frame();
    }
    assert_eq!(search.rows(), 100, "the rows stay while it loads");
    assert_eq!(search.first_name(), "Station 1");
    assert_eq!(search.ui.get_browse_count(), "100 of 2500 stations");
    assert!(search.ui.get_browse_list_focused(), "and so does the focus");
    assert_eq!(search.ui.get_browse_active_row(), 3);
    assert!(!search.ui.get_browse_reload_hint(), "no line yet");
    // The end of the old list asks for no page of the new one
    press(&search.ui, Key::End);
    search.frame();
    assert_eq!(search.ui.get_browse_active_row(), 99);
    assert!(!search.ui.get_search_loading_more());
    // It takes a while: the line shows
    for _ in 0..20 {
        search.frame();
    }
    assert!(search.ui.get_search_loading(), "still on its way");
    assert!(search.ui.get_browse_reload_hint());

    search.directory.let_go("q=slow");
    search.frames_until("the new list", |ui| !ui.get_search_loading());
    search.frame();
    assert_eq!(search.first_name(), "slow 1");
    assert_eq!(search.directory.asked("cursor="), 0);
    assert_eq!(search.ui.get_browse_scroll(), 0.0, "from its top");
    assert!(search.ui.get_browse_list_focused());
    assert_eq!(search.ui.get_browse_active_row(), 0);
    assert!(!search.ui.get_browse_reload_hint());
    // The keys still move in it
    press(&search.ui, Key::DownArrow);
    search.frame();
    assert_eq!(search.ui.get_browse_active_row(), 1);
    search.close();
}

#[test]
fn a_list_that_goes_gives_its_focus_to_the_search_field() {
    let mut search = Search::open_default();
    for query in ["none", "failing"] {
        search.search("");
        assert_eq!(search.rows(), 100);
        press(&search.ui, Key::DownArrow);
        search.frame();
        assert!(search.ui.get_browse_list_focused());

        search
            .directory
            .failing
            .store(query == "failing", Ordering::Relaxed);
        search.search(query);
        search.frame();
        assert_eq!(search.rows(), 0, "{query}: nothing to list");
        assert_eq!(search.ui.get_browse_count(), "");
        assert!(!search.ui.get_browse_list_focused());
        assert_eq!(search.ui.get_browse_active_row(), -1);
        // The search field has it: what is typed there is searched for,
        // and Esc closes
        search
            .ui
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: "z".into() });
        search
            .ui
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: "z".into() });
        search.frame();
        search.directory.failing.store(false, Ordering::Relaxed);
        let before = search.directory.asked("q=z");
        press(&search.ui, Key::Return);
        search.frames_until("its search", |ui| !ui.get_search_loading());
        assert_eq!(search.directory.asked("q=z"), before + 1, "{query}");
    }
    search.close();
}

/// An answer that comes at once (as one from the disk cache does), before
/// the window has had a turn: the focus is handed over all the same
#[test]
fn an_answer_that_comes_at_once_still_hands_the_focus_over() {
    let mut search = Search::open_default();
    press(&search.ui, Key::DownArrow);
    search.frame();
    assert!(search.ui.get_browse_list_focused());

    search
        .ui
        .invoke_search_stations("none".into(), "".into(), "".into(), "popular".into());
    // The answer is shown with no frame between the asking and it
    let deadline = Instant::now() + PATIENCE;
    while search.ui.get_search_loading() {
        assert!(Instant::now() < deadline, "waited too long for the answer");
        search.jobs.run_next(Duration::from_millis(5));
    }
    search.frame();
    search.frame();
    assert_eq!(search.rows(), 0);
    assert!(!search.ui.get_browse_list_focused());
    assert_eq!(search.ui.get_browse_active_row(), -1);
    // The search field has the focus: Esc closes the dialog
    search.close();
}

#[test]
fn the_count_says_how_many_the_directory_has() {
    let mut search = Search::open_default();
    assert_eq!(search.ui.get_browse_count(), "100 of 2500 stations");
    search.next_page();
    assert_eq!(search.ui.get_browse_count(), "200 of 2500 stations");
    // All of them listed
    search.search("few");
    assert_eq!(search.ui.get_browse_count(), "3 stations");
    search.directory.stations.store(1, Ordering::Relaxed);
    search.search("one");
    assert_eq!(search.ui.get_browse_count(), "1 station");
    search
        .directory
        .stations
        .store(1_234_567, Ordering::Relaxed);
    search.search("many");
    assert_eq!(search.ui.get_browse_count(), "100 of 1234567 stations");
    search.directory.stations.store(2005, Ordering::Relaxed);
    search.search("some");
    assert_eq!(search.ui.get_browse_count(), "100 of 2005 stations");
    // A directory that doesn't say: as before
    search.ui.set_search_total(-1);
    assert_eq!(search.ui.get_browse_count(), "100+ stations");
}

#[test]
fn a_directory_that_hangs_holds_one_request_and_the_newest_is_next() {
    let mut search = Search::open_default();
    search.directory.hold("q=hang");
    // Five filters changed in a row while the first request hangs
    for name in ["hang-a", "hang-b", "hang-c", "hang-d", "hang-e"] {
        search
            .ui
            .invoke_search_stations(name.into(), "".into(), "".into(), "popular".into());
        search.frames_for(Duration::from_millis(80));
        // The first is with the directory before the next is asked for.
        // (It is sent a moment after the list the dialog opened on: how
        // soon the others follow must not decide which one hangs.)
        if name == "hang-a" {
            search.until_asked("q=hang-a");
        }
    }
    assert_eq!(
        search.directory.asked("q=hang"),
        1,
        "one request waits on the directory, not five"
    );
    assert_eq!(search.first_name(), "Station 1", "the list stays meanwhile");
    assert!(search.ui.get_search_loading());

    search.directory.let_go("q=hang");
    search.frames_until("the newest", |ui| !ui.get_search_loading());
    assert_eq!(search.first_name(), "hang-e 1");
    assert_eq!(search.directory.asked("q=hang-a"), 1);
    assert_eq!(search.directory.asked("q=hang-e"), 1);
    assert_eq!(
        search.directory.asked("q=hang"),
        2,
        "the ones between were never sent"
    );
    // Esc worked all along
    search.close();
}

/// A key typed in the search field draws the field again and nothing
/// else. (Drawing only what changed, as the kiosk's software renderer
/// does.) The box each key drew.
fn keys_draw(shot: &str) -> Vec<Drawn> {
    let mut search = Search::open(shot, Options::default(), true);
    search.search("");
    search.logos_shown();
    for _ in 0..80 {
        search.frame();
    }
    let mut drawn = Vec::new();
    for c in "smooth jazz".chars() {
        type_text(&search.ui, &c.to_string());
        search.frame();
        drawn.push(search.drawn.expect("a key draws something"));
        // The frames between two keys
        for _ in 0..3 {
            search.frame();
        }
    }
    let window = search.ui.window().size();
    eprintln!("{shot}: of {window:?}, the keys drew {drawn:?}");
    // The first key also lights the Search button and the ✕ of the field,
    // in the field's row; the others change the text alone
    assert!(
        drawn.iter().all(|key| key.height <= 64),
        "{shot}: more than the field's row: {drawn:?}"
    );
    assert!(
        drawn[1..].iter().all(|key| *key == drawn[1]),
        "{shot}: every key draws the same box: {drawn:?}"
    );
    // The field alone, not the Search button beside it (the two together
    // are four fifths of the window's width)
    assert!(
        drawn[1].width * 10 < window.width * 7,
        "{shot}: wider than the field: {drawn:?}"
    );
    answer_draws(&mut search, shot);
    drawn
}

/// Search as you type: after the keys, the name is searched once they
/// pause, and its answer draws the list in one frame. Until then nothing
/// but the field's row (or the thin busy line) is drawn. What the frames
/// drew, from the last key to the answer.
fn answer_draws(search: &mut Search, shot: &str) -> Vec<Option<Drawn>> {
    let before = search.first_name();
    let deadline = Instant::now() + PATIENCE;
    let mut frames = Vec::new();
    loop {
        assert!(
            Instant::now() < deadline,
            "{shot}: waited too long for the answer"
        );
        let answered = !search.ui.get_search_loading() && search.first_name() != before;
        if answered {
            break;
        }
        search.jobs.run_next(Duration::from_millis(5));
        search.frame();
        frames.push(search.drawn);
    }
    let window = search.ui.window().size();
    let (answer, waiting) = frames.split_last().expect("frames");
    eprintln!(
        "{shot}: {} frames waiting drew {:?}; the answer drew {answer:?}",
        waiting.len(),
        waiting.iter().flatten().collect::<Vec<_>>()
    );
    // Waiting: the field's row at most (its caret), or the busy line. The
    // line may come in the frame the caret blinks in (when the answer
    // takes longer than the line waits, which is up to the machine): the
    // box around both is taller, but what is drawn is still less than a
    // row of the list (56 px of the list's 672, over 37000 pixels).
    assert!(
        waiting
            .iter()
            .flatten()
            .all(|drawn| drawn.height <= 64 || drawn.pixels <= 30_000),
        "{shot}: drawn while waiting: {waiting:?}"
    );
    // The answer: the list, once, in one frame
    let answer = answer.expect("the answer draws");
    assert!(
        answer.height > 100 && answer.height < window.height,
        "{shot}: the answer drew {answer:?}"
    );
    frames
}

/// The same with the kiosk's on-screen keyboard: a key tapped draws the
/// key and the search field, not the results between them
#[test]
fn a_key_of_the_on_screen_keyboard_draws_the_key_and_the_field() {
    let mut search = Search::open("search-osk-touch", Options::default(), true);
    search.search("");
    search.logos_shown();
    for _ in 0..80 {
        search.frame();
    }
    let size = search.ui.window().size();
    // The keyboard's "e", the third key of its top row
    let position = slint::LogicalPosition::new(180.0, size.height as f32 - 160.0);
    let button = slint::platform::PointerEventButton::Left;
    let mut most = 0;
    for _ in 0..5 {
        let window = search.ui.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        search.frame();
        most = most.max(search.drawn.map_or(0, |drawn| drawn.pixels));
        search
            .ui
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        // The key typed, and the key's colour fading back
        for _ in 0..12 {
            search.frame();
            most = most.max(search.drawn.map_or(0, |drawn| drawn.pixels));
        }
    }
    assert!(search.ui.get_browse_query().ends_with("eeeee"));
    eprintln!("search-osk-touch: of {size:?}, a key drew at most {most} pixels");
    // The field's row (about 650 x 50) and a key (about 75 x 44)
    assert!(most <= 40_000, "a key drew {most} pixels");
    // Then the answer, above the keyboard
    let frames = answer_draws(&mut search, "search-osk-touch");
    let answer = frames.last().copied().flatten().expect("the answer draws");
    assert!(
        (answer.y + answer.height as i32) as u32 <= size.height - 188,
        "the rows above the keyboard only: {answer:?}"
    );
}

#[test]
fn a_key_in_the_search_field_draws_the_field_only_on_the_kiosk() {
    keys_draw("search-filtered-touch");
}

#[test]
fn a_key_in_the_search_field_draws_the_field_only_on_the_desktop() {
    keys_draw("search-results");
}

/// The side panel of a wide window draws itself and nothing else: a
/// section opening (no animation, the results not touched), each key in
/// its find box, and the frames after them (the caret at most). Drawing
/// only what changed, as the software renderer does.
#[test]
fn the_side_panel_draws_only_itself() {
    let mut search = Search::open("search-results-wide", Options::default(), true);
    search.search("");
    // The panel asked before the window was wired to the directory
    search.ui.invoke_load_top_filters();
    search.frames_until("the panel's picks", |ui| {
        ui.get_top_countries().row_count() > 0
    });
    search.logos_shown();
    for _ in 0..80 {
        search.frame();
    }
    // The panel is 248 px wide; the results beside it are 776
    let in_panel = |drawn: &Drawn| drawn.width <= 260;

    // To the Country head: the field's ✕, Search, the three orders
    for _ in 0..6 {
        press(&search.ui, Key::Tab);
        search.frame();
    }
    for _ in 0..20 {
        search.frame();
    }
    // Enter opens it, filled from the lists kept: one frame draws it
    press(&search.ui, Key::Return);
    search.frames_until("the whole list", |ui| {
        !ui.get_filter_entries_loading() && ui.get_filter_entries().row_count() > 0
    });
    let opened = search.drawn.expect("the section opening draws");
    assert!(in_panel(&opened), "the section opening drew {opened:?}");
    let mut after = Vec::new();
    for _ in 0..30 {
        search.frame();
        after.extend(search.drawn);
    }
    assert!(
        after.iter().all(|drawn| drawn.height <= 40),
        "after the section opened (the caret at most): {after:?}"
    );

    // Each key narrows the list: the panel again, not the results
    let mut keys = Vec::new();
    for c in "uni".chars() {
        type_text(&search.ui, &c.to_string());
        search.frame();
        keys.extend(search.drawn);
        for _ in 0..3 {
            search.frame();
            keys.extend(search.drawn);
        }
    }
    eprintln!("side panel: opening drew {opened:?}; the keys drew {keys:?}");
    assert!(!keys.is_empty(), "the keys drew something");
    assert!(keys.iter().all(in_panel), "the keys drew {keys:?}");
    assert_eq!(search.ui.get_filter_entries_text(), "uni");
    // Esc clears the find box, then closes the section, then the dialog
    for _ in 0..2 {
        press(&search.ui, Key::Escape);
        search.frame();
    }
    assert!(search.ui.get_dialog_open());
    search.close();
}

/// A search for jazz in the United Kingdom, two pages, scrolled down
fn jazz_in_gb_scrolled(search: &mut Search) -> f32 {
    search.ui.set_browse_query("jazz".into());
    search.ui.set_browse_country("GB".into());
    search.ui.set_browse_genre("jazz".into());
    search
        .ui
        .invoke_search_stations("jazz".into(), "GB".into(), "jazz".into(), "popular".into());
    search.frames_until("the list", |ui| !ui.get_search_loading());
    search.next_page();
    for _ in 0..6 {
        search.wheel(-400.0);
        search.frame();
    }
    let scroll = search.ui.get_browse_scroll();
    assert!(scroll < -1000.0, "scrolled down: {scroll}");
    scroll
}

#[test]
fn closed_and_opened_again_it_is_as_it_was_left() {
    let mut search = Search::open_default();
    let scroll = jazz_in_gb_scrolled(&mut search);
    let first_in_view = search.ui.get_browse_visible_first();
    search.logos_shown();
    let asked = search.directory.asked("/v1/stations");

    search.close();
    assert_eq!(search.logos_held(), 0, "the logos are let go");
    search.reopen();
    assert!(search.ui.get_dialog_open());
    assert_eq!(search.ui.get_browse_query(), "jazz");
    assert_eq!(search.ui.get_browse_country(), "GB");
    assert_eq!(search.ui.get_browse_genre(), "jazz");
    assert_eq!(search.rows(), 200);
    assert_eq!(search.first_name(), "jazz 1");
    assert_eq!(search.ui.get_browse_scroll(), scroll);
    assert_eq!(search.ui.get_browse_visible_first(), first_in_view);
    assert_eq!(search.ui.get_browse_count(), "200 of 2500 stations");
    assert!(!search.ui.get_search_loading());
    // From the disk cache: the directory's stations are not asked for
    search.logos_shown();
    assert!(search.logos_held() > 0, "the logos are back");
    assert_eq!(search.directory.asked("/v1/stations"), asked);

    // A list paged far down, left at a place beyond what is kept: the
    // first three pages, from the top
    for _ in 0..3 {
        search.next_page();
    }
    assert_eq!(search.rows(), 500);
    search.ui.set_browse_scroll(-56.0 * 450.0);
    search.frame();
    assert!(search.ui.get_browse_visible_first() > 300);
    search.close();
    search.reopen();
    assert_eq!(search.rows(), 300);
    assert_eq!(search.ui.get_browse_scroll(), 0.0);
    assert_eq!(search.ui.get_browse_query(), "jazz");
    search.close();
}

#[test]
fn a_list_kept_for_a_day_shows_at_once_and_is_asked_for_again() {
    let mut search = Search::open_default();
    for _ in 0..3 {
        search.wheel(-400.0);
        search.frame();
    }
    let scroll = search.ui.get_browse_scroll();
    assert!(scroll < 0.0);
    search.close();

    // Opened again the same day: nothing is asked
    crate::browse_ui::age_list(Duration::from_secs(23 * 60 * 60));
    let asked = search.directory.asked("/v1/stations");
    search.reopen();
    search.frames_for(Duration::from_millis(100));
    assert_eq!(search.directory.asked("/v1/stations"), asked);
    assert!(!search.ui.get_search_loading());
    search.close();

    // The day after: the list as it was, and its stations asked for again
    crate::browse_ui::age_list(Duration::from_secs(2 * 60 * 60));
    search
        .directory
        .delay("/v1/stations", Duration::from_millis(300));
    search.directory.stations.store(2600, Ordering::Relaxed);
    search.reopen();
    assert_eq!(search.rows(), 100, "the old list shows at once");
    assert_eq!(search.ui.get_browse_scroll(), scroll);
    assert_eq!(search.ui.get_browse_count(), "100 of 2500 stations");
    assert!(search.ui.get_search_loading());
    search.frames_until("the list again", |ui| !ui.get_search_loading());
    assert_eq!(search.directory.asked("/v1/stations"), asked + 1);
    assert_eq!(search.ui.get_browse_count(), "100 of 2600 stations");
    assert_eq!(search.ui.get_browse_scroll(), scroll, "at the place it was");

    // It is new now
    search.close();
    search.reopen();
    search.frames_for(Duration::from_millis(100));
    assert_eq!(search.directory.asked("/v1/stations"), asked + 1);
}

#[test]
fn a_new_session_starts_fresh_but_for_the_order() {
    // A session leaves a search behind
    std::thread::spawn(|| {
        let mut search = Search::open_default();
        jazz_in_gb_scrolled(&mut search);
        search.close();
    })
    .join()
    .expect("the first session");

    // The next one (the app started again) knows the order and no more
    std::thread::spawn(|| {
        let settings = radiotrope_app::data::settings::Settings {
            search_order: "name".into(),
            ..Default::default()
        };
        let mut search = Search::open_with("main-stopped", Options::default(), false, &settings);
        assert_eq!(search.ui.get_browse_query(), "");
        assert_eq!(search.ui.get_browse_country(), "");
        assert_eq!(search.ui.get_browse_genre(), "");
        assert_eq!(search.rows(), 0);
        assert_eq!(search.ui.get_search_order(), "name");

        search.reopen();
        search.frames_until("the first list", |ui| !ui.get_search_loading());
        assert_eq!(search.first_name(), "Station 1");
        assert_eq!(search.ui.get_browse_scroll(), 0.0);
        let requests = search
            .directory
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stations: Vec<&String> = requests
            .iter()
            .filter(|request| request.contains("/v1/stations"))
            .collect();
        assert_eq!(stations.len(), 1);
        assert!(
            !stations[0].contains("jazz") && !stations[0].contains("GB"),
            "{}",
            stations[0]
        );
    })
    .join()
    .expect("the second session");

    // Nothing of a search is in the settings file but the order
    let saved = serde_json::to_value(radiotrope_app::data::settings::Settings::default())
        .expect("the settings as JSON");
    let kept: Vec<&String> = saved
        .as_object()
        .expect("an object")
        .keys()
        .filter(|key| {
            ["search", "browse", "query", "filter_country", "genre"]
                .iter()
                .any(|word| key.contains(word))
        })
        .collect();
    assert_eq!(kept, ["search_order"]);
}

#[test]
fn an_answer_that_comes_after_closing_loads_no_logos() {
    let mut search = Search::open_default();
    search.logos_shown();
    // Another list is asked for, and the dialog closes before it comes
    search.directory.hold("q=late");
    search
        .ui
        .invoke_search_stations("late".into(), "".into(), "".into(), "popular".into());
    search.frame();
    search.close();
    assert_eq!(search.logos_held(), 0);
    search.directory.let_go("q=late");
    search.frames_until("the late list", |ui| !ui.get_search_loading());
    assert_eq!(search.first_name(), "late 1", "the list is kept for later");
    search.frames_for(Duration::from_millis(300));
    assert_eq!(search.logos_held(), 0, "with no logo while it is closed");

    // Opened, its rows get theirs
    search.reopen();
    search.logos_shown();
    assert!(search.logos_held() > 0);
    search.close();
    assert_eq!(search.logos_held(), 0);
}

/// The list's first row at `row`, a frame later
fn scroll_to_row(search: &mut Search, row: usize) {
    search.ui.set_browse_scroll(-(row as f32 * 56.0));
    search.frame();
}

/// Requests for the logo of each of `rows`: the logo its station has,
/// which is not numbered as the row is (row 0 shows "/logo/1.png")
fn logos_asked(search: &Search, rows: std::ops::Range<usize>) -> usize {
    let results = search.ui.get_search_results();
    rows.map(|row| {
        let station = results.row_data(row).expect("a row of the list");
        let path = station
            .logo_url
            .find("/logo/")
            .map(|at| &station.logo_url[at..])
            .expect("a station with a logo");
        search.directory.asked(path)
    })
    .sum()
}

/// The rows the list shows now, the ones [`Search::logos_shown`] waits
/// for. The rows near them get their logos too, in their own time.
fn rows_in_view(search: &Search) -> std::ops::Range<usize> {
    let first = search.ui.get_browse_visible_first().max(0) as usize;
    first..first + search.ui.get_browse_visible_count().max(0) as usize
}

/// A flick over loaded rows downloads no logo for the rows flying past
/// (LOGO-OPT): those under the list come once it rests. Logos the disk
/// has show while it flies. The test window's clock: no wall-clock timing.
#[test]
fn rows_flying_past_download_no_logos_until_the_list_rests() {
    use radiotrope_app::config::ui::SEARCH_LOGO_REST;
    let mut search = Search::open_default();
    search.next_page();
    search.logos_shown();
    let first_logos = search.directory.asked("/logo/");
    assert!(first_logos > 0);

    // A flick: 6 rows a frame (375 rows a second), from the top to row 150
    let mut at = 0;
    while at < 150 {
        at += 6;
        scroll_to_row(&mut search, at);
    }
    // Rows that were only on screen (or near it) while it flew
    assert_eq!(
        logos_asked(&search, 60..130),
        0,
        "nothing downloaded for rows flying past"
    );
    let view = rows_in_view(&search);
    assert!(view.contains(&150) && view.len() > 5, "{view:?}");
    assert_eq!(logos_asked(&search, view.clone()), 0, "not yet");

    // At rest: the rows under the list get theirs
    let rest_frames = SEARCH_LOGO_REST.as_millis() as usize / 16 + 1;
    for _ in 0..rest_frames {
        search.frame();
    }
    search.logos_shown();
    assert_eq!(logos_asked(&search, view.clone()), view.len());
    assert_eq!(logos_asked(&search, 60..130), 0, "and still none of these");

    // Back up the same way: rows 1 to 20 have their logos on disk and get
    // them while the list flies, with nothing asked of the logo host
    while at > 24 {
        at -= 6;
        scroll_to_row(&mut search, at);
    }
    // Of the rows now coming near: a download begun before the list flew
    // may still be on its way to the logo host for a row far behind
    let asked = logos_asked(&search, 0..40);
    at = 12;
    scroll_to_row(&mut search, at);
    let deadline = Instant::now() + PATIENCE;
    // Only the jobs the loaders send: the window's clock stands still, so
    // the list doesn't rest meanwhile
    while search
        .ui
        .get_browse_logos()
        .row_data(at + 1)
        .is_none_or(|logo| logo.size().width == 0)
    {
        assert!(
            Instant::now() < deadline,
            "waited too long for a cached logo"
        );
        search.jobs.run_next(Duration::from_millis(5));
    }
    assert_eq!(logos_asked(&search, 0..40), asked, "from the disk alone");
}

/// A dialog closed while its list flew past holds nothing and waits for
/// nothing: opened again, the rows it shows get their logos
#[test]
fn a_dialog_closed_in_a_flick_opens_with_its_logos() {
    let mut search = Search::open_default();
    search.next_page();
    search.logos_shown();
    let mut at = 0;
    while at < 120 {
        at += 6;
        scroll_to_row(&mut search, at);
    }
    let view = rows_in_view(&search);
    assert!(view.contains(&120) && view.len() > 5, "{view:?}");
    assert_eq!(logos_asked(&search, view.clone()), 0, "flying");
    search.close();
    // (The list rested while the dialog faded out: some were asked for.)
    assert_eq!(search.logos_held(), 0);

    search.reopen();
    assert_eq!(rows_in_view(&search), view, "where it was");
    search.logos_shown();
    assert_eq!(logos_asked(&search, view.clone()), view.len(), "each once");
}

/// Row logos are decoded at the tile's size on screen: 40 pixels at 1x,
/// 80 at 2x. A new scale (the window on another screen) loads them again
/// with nothing scrolled, from the disk.
#[test]
fn row_logos_come_at_the_tiles_size_and_again_for_a_new_scale() {
    let mut search = Search::open_default();
    search.logos_shown();
    let view = |search: &Search| {
        (
            search.ui.get_browse_visible_first() as usize,
            search.ui.get_browse_visible_count() as usize,
        )
    };
    let widths = |search: &Search| -> Vec<u32> {
        let (first, count) = view(search);
        let logos = search.ui.get_browse_logos();
        (first..first + count)
            .filter_map(|row| logos.row_data(row))
            .map(|logo| logo.size().width)
            .collect()
    };
    let rescale = |search: &mut Search, scale: f32, side: u32| {
        let window = search.ui.window();
        let size = window.size().to_logical(window.scale_factor());
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        // The window keeps its size in logical pixels: more to draw on
        window.set_size(size);
        search.pixels = SharedPixelBuffer::new(
            (size.width * scale).ceil() as u32 + 1,
            (size.height * scale).ceil() as u32 + 1,
        );
        search.frames_until("logos at the new scale", |ui| {
            let first = ui.get_browse_visible_first() as usize;
            ui.get_browse_logos()
                .row_data(first)
                .is_some_and(|logo| logo.size().width == side)
        });
        search.logos_shown();
    };
    assert!(widths(&search).iter().all(|width| *width == 40));
    // The rows near the view get their logos too, after the ones in view.
    // All of them on disk first: one still on its way at a new scale is
    // asked for again.
    let near = {
        let (first, count) = view(&search);
        let ahead = crate::row_logos::PRELOAD_ROWS;
        (first + count + ahead).min(search.rows()) - first.saturating_sub(ahead)
    };
    let stored = ImageCache::with_dir(search.folder.join("browse")).expect("the cache folder");
    search.frames_until("the logos nearby, on disk", |_| {
        stored.list_ids().len() >= near
    });
    let asked = search.directory.asked("/logo/");
    assert_eq!(asked, near, "each once");

    // A little larger: the same rows in view, so nothing but the scale
    // asks for the logos again
    let rows = view(&search);
    rescale(&mut search, 1.05, 42);
    assert_eq!(view(&search), rows, "the same rows at 1.05x");
    assert!(widths(&search).iter().all(|width| *width == 42));

    rescale(&mut search, 2.0, 80);
    assert!(!widths(&search).is_empty());
    assert!(widths(&search).iter().all(|width| *width == 80));
    assert_eq!(search.directory.asked("/logo/"), asked, "from the disk");
}

#[test]
fn a_logo_on_its_way_when_the_dialog_closes_is_not_kept() {
    let mut search = Search::open("search-popular", Options::default(), false);
    // The first logos are asked for and the directory takes its time
    search.directory.hold("/logo/");
    search.search("");
    let deadline = Instant::now() + PATIENCE;
    while search.directory.asked("/logo/") == 0 {
        assert!(Instant::now() < deadline, "waited too long for a logo");
        search.frame();
    }
    search.close();
    assert_eq!(search.logos_held(), 0);
    search.directory.let_go("/logo/");
    search.frames_for(Duration::from_millis(400));
    assert_eq!(
        search.logos_held(),
        0,
        "a late logo is not put on a closed list"
    );

    search.reopen();
    search.logos_shown();
    assert!(search.logos_held() > 0);
    search.close();
}

#[test]
fn a_page_that_comes_after_closing_does_not_grow_the_kept_list() {
    let mut search = Search::open_default();
    search.next_page();
    search.next_page();
    assert_eq!(search.rows(), 300);
    // The fourth page is on its way when the dialog closes
    search.directory.hold("cursor=300");
    search.ui.set_search_loading_more(true);
    search.ui.invoke_load_more_stations();
    search.frame();
    search.close();
    assert_eq!(search.rows(), 300);
    search.directory.let_go("cursor=300");
    search.frames_until("the late page", |ui| !ui.get_search_loading_more());
    assert_eq!(search.rows(), 300, "three pages are kept, no more");
    assert_eq!(search.ui.get_browse_logos().row_count(), 300);
    assert!(search.ui.get_has_more());
    assert_eq!(search.logos_held(), 0);

    // Opened again, the list goes on from there
    search.reopen();
    search.next_page();
    assert_eq!(search.rows(), 400);
    let last = search.ui.get_search_results().row_data(399);
    assert_eq!(last.map(|station| station.name), Some("Station 400".into()));
    search.close();
}

#[test]
fn a_kept_list_stays_when_it_cant_be_brought_up_to_date() {
    let mut search = Search::open_default();
    search.next_page();
    for _ in 0..3 {
        search.wheel(-400.0);
        search.frame();
    }
    let scroll = search.ui.get_browse_scroll();
    assert!(scroll < 0.0);
    search.close();

    // The day after, with no directory to ask: the list shows and stays
    crate::browse_ui::age_list(Duration::from_secs(25 * 60 * 60));
    search.directory.failing.store(true, Ordering::Relaxed);
    let asked = search.directory.asked("/v1/stations");
    search.reopen();
    assert!(search.ui.get_search_loading(), "it is asked for again");
    search.frames_until("the answer", |ui| !ui.get_search_loading());
    assert_eq!(search.directory.asked("/v1/stations"), asked + 1);
    assert_eq!(search.rows(), 200, "the list stays");
    assert_eq!(search.ui.get_search_error(), "", "and nothing is said");
    assert_eq!(search.ui.get_browse_scroll(), scroll);
    assert_eq!(search.ui.get_browse_count(), "200 of 2500 stations");

    // The directory is back: the next page follows the rows kept
    search.directory.failing.store(false, Ordering::Relaxed);
    search.next_page();
    assert_eq!(search.rows(), 300);
    let last = search.ui.get_search_results().row_data(299);
    assert_eq!(last.map(|station| station.name), Some("Station 300".into()));

    // And the next opening asks for the list again
    search.close();
    let asked = search.directory.asked("/v1/stations");
    search.reopen();
    search.frames_until("the list again", |ui| !ui.get_search_loading());
    assert_eq!(search.directory.asked("/v1/stations"), asked + 1);
    assert_eq!(search.first_name(), "Station 1");
    search.close();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[path = "search_review_measure.rs"]
mod measure;

/// Search as you type, end to end: a name typed is searched once the keys
/// pause, with a short first page, and the next pages come as before
#[test]
fn a_name_typed_is_searched_once_the_keys_pause() {
    let mut search = Search::open_default();
    let since = Instant::now();
    search.ui.set_browse_query("".into());
    search.type_slowly("jazz", Duration::from_millis(60));
    assert!(
        search.directory.lists_since(since).is_empty(),
        "not while typing"
    );
    search.frames_until("the typed search", |ui| {
        !ui.get_search_loading() && ui.get_browse_count().starts_with("20 ")
    });
    let asked = search.directory.lists_since(since);
    assert_eq!(asked.len(), 1, "one request for the word: {asked:?}");
    assert!(asked[0].1.contains("q=jazz&limit=20"), "{asked:?}");
    assert_eq!(search.first_name(), "jazz 1");
    assert_eq!(search.ui.get_browse_count(), "20 of 2500 stations");
    // The next page is a long one, from the 21st station
    search.next_page();
    assert_eq!(search.rows(), 120);
    assert_eq!(search.ui.get_browse_count(), "120 of 2500 stations");
    let last = search.ui.get_search_results().row_data(119);
    assert_eq!(last.map(|station| station.name), Some("jazz 120".into()));
    // Back under two letters: the filters' list
    for _ in 0..3 {
        press(&search.ui, Key::Backspace);
        search.frames_in_real_time(Duration::from_millis(60));
    }
    search.frames_until("the filters' list", |ui| {
        !ui.get_search_loading() && ui.get_browse_count().starts_with("100 ")
    });
    assert_eq!(search.first_name(), "Station 1");
}

/// An answer to an older name is never shown: one that comes after a newer
/// name was asked for is dropped, whatever the order the answers come in
#[test]
fn a_stale_answer_is_never_shown_while_typing() {
    let mut search = Search::open_default();
    search.ui.set_browse_query("".into());
    search.directory.hold("q=slow&");
    search.type_slowly("slow", Duration::from_millis(60));
    search.frames_in_real_time(Duration::from_millis(300));
    assert_eq!(search.directory.asked("q=slow&"), 1, "asked, and held");
    // More keys while it hangs: the newer name waits for the thread
    search.type_slowly("er", Duration::from_millis(60));
    search.frames_in_real_time(Duration::from_millis(300));
    // The old answer comes now, after the newer name was asked for
    search.directory.let_go("q=slow&");
    let deadline = Instant::now() + PATIENCE;
    while search.ui.get_search_loading() {
        assert!(Instant::now() < deadline, "waited too long for the answer");
        search.jobs.run_next(Duration::from_millis(5));
        search.frame();
        assert_ne!(search.first_name(), "slow 1", "the stale answer showed");
    }
    assert_eq!(search.first_name(), "slower 1");
    search.frames_in_real_time(Duration::from_millis(300));
    assert_eq!(search.first_name(), "slower 1");
    assert_eq!(search.directory.asked("q=slower&"), 1);
}

/// A busy directory (429): the newest search waits for as long as it asks
/// (Retry-After) and is sent again; the rows stay meanwhile. When it stays
/// busy, that is said under the rows, which still stay.
#[test]
fn a_busy_directory_is_waited_for_and_the_rows_stay() {
    let mut search = Search::open_default();
    search.ui.set_browse_query("".into());
    search.directory.set_busy(2);
    let since = Instant::now();
    search.type_slowly("busy", Duration::from_millis(60));
    let deadline = Instant::now() + PATIENCE;
    while search.directory.asked("q=busy&") < 3 {
        assert!(Instant::now() < deadline, "waited too long for the retries");
        assert_eq!(search.first_name(), "Station 1", "the rows stay");
        assert_eq!(search.ui.get_search_error(), "", "nothing is said yet");
        search.frames_in_real_time(Duration::from_millis(50));
    }
    search.frames_until("the answer", |ui| !ui.get_search_loading());
    assert_eq!(search.first_name(), "busy 1");
    let asked = search.directory.lists_since(since);
    assert_eq!(asked.len(), 3, "{asked:?}");
    for pair in asked.windows(2) {
        let waited = pair[1].0 - pair[0].0;
        assert!(
            waited >= Duration::from_millis(950),
            "Retry-After kept: {waited:?}"
        );
    }

    // Busy every time: four tries, then it is said, and the rows stay
    search.directory.set_busy(100);
    search.type_slowly("x", Duration::from_millis(60));
    let deadline = Instant::now() + PATIENCE;
    while search.directory.asked("q=busyx&") < 4 || search.ui.get_search_loading() {
        assert!(
            Instant::now() < deadline,
            "waited too long for the last try"
        );
        assert_eq!(search.first_name(), "busy 1", "the rows stay");
        search.frames_in_real_time(Duration::from_millis(50));
    }
    assert_eq!(search.directory.asked("q=busyx&"), 4);
    assert_eq!(search.first_name(), "busy 1", "the rows stay");
    assert_eq!(
        search.ui.get_search_error(),
        "The station directory is busy"
    );
    // No next page is asked for on the rows of the search before
    search.ui.invoke_load_more_stations();
    search.frames_in_real_time(Duration::from_millis(400));
    assert_eq!(search.directory.asked("cursor="), 0);
    // Try Again asks for the newest name's first page
    search.directory.set_busy(0);
    search.ui.invoke_retry_browse();
    search.frames_until("the retry", |ui| !ui.get_search_loading());
    assert_eq!(search.first_name(), "busyx 1");
    assert_eq!(search.ui.get_search_error(), "");
}

/// "No stations found" stays while the next name is on its way, as rows
/// do: it doesn't blink to "Loading stations…" and back with every pause
/// of a name being typed. Nothing but the field and the thin busy line is
/// drawn until the answer, and an answer that finds nothing again draws
/// nothing more.
#[test]
fn nothing_found_stays_while_the_next_name_is_on_its_way() {
    let mut search = Search::open("search-popular", Options::default(), true);
    search.search("");
    search.ui.set_browse_query("".into());
    search.type_slowly("none", Duration::from_millis(60));
    search.frames_until("nothing found", |ui| {
        !ui.get_search_loading() && ui.get_search_results().row_count() == 0
    });
    for _ in 0..10 {
        search.frame();
    }
    // Three more letters, and a directory that takes its time
    search.directory.hold("q=nonesuch&");
    search.type_slowly("such", Duration::from_millis(60));
    search.frame();
    let deadline = Instant::now() + PATIENCE;
    while search.directory.asked("q=nonesuch&") == 0 {
        assert!(Instant::now() < deadline, "waited too long for the request");
        search.frames_in_real_time(Duration::from_millis(10));
    }
    search.frame();
    // Long enough for the busy line to show
    let mut waiting = Vec::new();
    for _ in 0..40 {
        search.frame();
        waiting.push(search.drawn);
    }
    assert!(search.ui.get_search_loading());
    eprintln!(
        "waiting on nothing found drew {:?}",
        waiting.iter().flatten().collect::<Vec<_>>()
    );
    // The busy line runs along the top of the results: nothing under it
    // is drawn (the words in the middle of the results stay as they are)
    let line = waiting
        .iter()
        .flatten()
        .find(|drawn| drawn.height == 2 && drawn.pixels > 0)
        .expect("the busy line shows");
    let under = line.y + line.height as i32;
    assert!(
        waiting
            .iter()
            .flatten()
            .all(|drawn| drawn.y + drawn.height as i32 <= under),
        "the field and the busy line at most: {waiting:?}"
    );
    search.directory.let_go("q=nonesuch&");
    let frames = search.frames_until("the answer", |ui| !ui.get_search_loading());
    assert_eq!(search.rows(), 0);
    assert_eq!(search.ui.get_search_error(), "");
    search.frame();
    eprintln!(
        "{} frames to the answer; the last drew {:?}",
        frames.len(),
        search.drawn
    );
    // A first page that fails still says so
    search.directory.failing.store(true, Ordering::Relaxed);
    search.type_slowly("x", Duration::from_millis(60));
    search.frames_until("the failure", |ui| ui.get_search_error() != "");
    assert!(!search.ui.get_search_loading());
}

/// A busy directory left the rows of the search before on screen. Once
/// the list is brought up to date (the dialog opened a day later), the
/// rows are the new search's own and its next pages come again.
#[test]
fn a_list_shown_after_a_busy_directory_pages_again() {
    let mut search = Search::open_default();
    search.ui.set_browse_query("".into());
    search.directory.set_busy(100);
    search.type_slowly("busy", Duration::from_millis(60));
    let deadline = Instant::now() + PATIENCE;
    while search.ui.get_search_error().is_empty() {
        assert!(Instant::now() < deadline, "waited too long for the tries");
        search.frames_in_real_time(Duration::from_millis(50));
    }
    assert_eq!(search.first_name(), "Station 1", "the rows stay");
    search.close();
    crate::browse_ui::age_list(Duration::from_secs(25 * 60 * 60));
    search.directory.set_busy(0);
    search.reopen();
    assert!(search.ui.get_search_loading(), "it is asked for again");
    let deadline = Instant::now() + PATIENCE;
    while search.ui.get_search_loading() {
        assert!(Instant::now() < deadline, "waited too long for the list");
        search.frames_in_real_time(Duration::from_millis(50));
    }
    assert_eq!(search.first_name(), "busy 1");
    assert_eq!(search.rows(), 20);
    search.next_page();
    assert_eq!(search.rows(), 120, "its next page comes");
    search.close();
}

/// Requests while a 10-letter word is typed, at a speed (ms between keys),
/// on the desktop or the on-screen keyboard: (requests, most in any 1 s)
fn requests_typing(shot: &str, gap_ms: u64) -> (usize, usize) {
    let mut search = Search::open(shot, Options::default(), false);
    search.search("");
    search.ui.set_browse_query("".into());
    let since = Instant::now();
    if shot.contains("osk") {
        let size = search.ui.window().size();
        let position = slint::LogicalPosition::new(180.0, size.height as f32 - 160.0);
        let button = slint::platform::PointerEventButton::Left;
        for _ in 0..10 {
            let window = search.ui.window();
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            search.frames_in_real_time(Duration::from_millis(40));
            search
                .ui
                .window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
            search.frames_in_real_time(Duration::from_millis(gap_ms - 40));
        }
    } else {
        search.type_slowly("smoothjazz", Duration::from_millis(gap_ms));
    }
    search.frames_in_real_time(Duration::from_millis(800));
    search.frames_until("the last answer", |ui| !ui.get_search_loading());
    let asked = search.directory.lists_since(since);
    let most = asked
        .iter()
        .map(|(at, _)| {
            asked
                .iter()
                .filter(|(other, _)| *other >= *at && *other - *at < Duration::from_secs(1))
                .count()
        })
        .max()
        .unwrap_or(0);
    (asked.len(), most)
}

/// [`requests_typing`] on a thread of its own (a window, and Slint's
/// platform, per thread)
fn typing_requests(shot: &'static str, gap_ms: u64) -> (usize, usize) {
    std::thread::spawn(move || requests_typing(shot, gap_ms))
        .join()
        .expect("the typing ran")
}

/// The search thread sends at most four requests a second, however fast
/// the keys come; a fast typist's word is one request
#[test]
fn typing_a_word_asks_a_few_times_a_second_at_most() {
    let (fast, _) = typing_requests("search-popular", 80);
    assert_eq!(fast, 1, "a fast typist's word is one request");
    // A slow typist's word too, as the wait follows their pace (a few
    // more only if this machine stalls between two keys)
    let (slow, most) = typing_requests("search-popular", 400);
    eprintln!("10 letters, 400 ms apart: {slow} requests, at most {most} in a second");
    assert!(
        slow <= 4 && most <= 4,
        "{slow} requests, {most} in a second"
    );
    // Slower than the longest wait: a search after every key, and never
    // more than four a second
    let (slowest, most) = typing_requests("search-popular", 700);
    eprintln!("10 letters, 700 ms apart: {slowest} requests, at most {most} in a second");
    assert!(
        (1..=10).contains(&slowest) && most <= 4,
        "{slowest} requests, {most} in a second"
    );
}

/// Requests per 10-letter word at several speeds, for the report:
/// `cargo test … measure_typing_requests -- --ignored --nocapture`
#[test]
#[ignore]
fn measure_typing_requests() {
    let mut rows = Vec::new();
    for (shot, how, gaps) in [
        ("search-popular", "keys", [80u64, 150, 250, 400, 700]),
        ("search-osk-touch", "taps", [250u64, 300, 450, 600, 800]),
    ] {
        for gap in gaps {
            let (requests, most) = typing_requests(shot, gap);
            eprintln!("{how} {gap} ms apart: {requests} requests, at most {most} in 1 s");
            rows.push(serde_json::json!({
                "input": how, "gap_ms": gap, "requests": requests, "most_in_1s": most,
            }));
        }
    }
    if let Ok(out) = std::env::var("SAYT_OUT") {
        let _ = std::fs::write(out, serde_json::to_string_pretty(&rows).unwrap_or_default());
    }
}

/// Pictures of search as you type, both themes, desktop and the kiosk's
/// 800 x 480 with the keyboard up:
/// `SAYT_SHOTS=<folder> cargo test … pictures_of_search_as_you_type -- --ignored`
#[test]
#[ignore]
fn pictures_of_search_as_you_type() {
    let Ok(folder) = std::env::var("SAYT_SHOTS") else {
        return;
    };
    // `SAYT_SHOTS_MORE`: more sizes too (the review's pictures)
    let mut shots = vec![
        ("search-popular", "desktop"),
        ("search-osk-touch", "kiosk-osk"),
    ];
    if std::env::var("SAYT_SHOTS_MORE").is_ok() {
        shots.extend([
            ("search-osk-touch-min", "kiosk-640-osk"),
            ("search-filtered-touch", "kiosk-filtered"),
            ("search-long-filters-touch-min", "kiosk-640-filtered"),
            ("search-results-min", "desktop-min"),
            ("search-results-wide", "desktop-wide"),
            ("search-results-w1100", "desktop-1100"),
        ]);
    }
    for theme in ["dark", "light"] {
        for (shot, name) in shots.clone() {
            let folder = folder.clone();
            std::thread::spawn(move || {
                SHOT_THEME.set(theme);
                let mut search = Search::open(shot, Options::default(), false);
                search.search("");
                search.ui.set_browse_query("".into());
                let save = |search: &Search, what: &str| {
                    let _ = image::save_buffer(
                        std::path::Path::new(&folder).join(format!("{name}-{what}-{theme}.png")),
                        search.pixels.as_bytes(),
                        search.pixels.width(),
                        search.pixels.height(),
                        image::ColorType::Rgb8,
                    );
                };
                // "jaz" typed and searched: 20 rows, the count
                search.type_slowly("jaz", Duration::from_millis(60));
                search.frames_until("jaz", |ui| {
                    !ui.get_search_loading() && ui.get_browse_count().starts_with("20 ")
                });
                search.logos_shown();
                for _ in 0..30 {
                    search.frame();
                }
                save(&search, "1-typed");
                // One more key, and a directory taking its time: the rows
                // stay with the busy line
                search.directory.hold("q=jazz&");
                search.type_slowly("z", Duration::from_millis(60));
                for _ in 0..50 {
                    search.frame();
                }
                assert!(search.ui.get_search_loading());
                save(&search, "2-busy");
                search.directory.let_go("q=jazz&");
                search.frames_until("jazz", |ui| !ui.get_search_loading());
                search.logos_shown();
                for _ in 0..30 {
                    search.frame();
                }
                save(&search, "3-answered");
                // A name that finds nothing, and the next one on its way
                search.ui.set_browse_query("".into());
                search.type_slowly("none", Duration::from_millis(60));
                search.frames_until("none", |ui| {
                    !ui.get_search_loading() && ui.get_search_results().row_count() == 0
                });
                search.directory.hold("q=nones&");
                search.type_slowly("s", Duration::from_millis(60));
                for _ in 0..50 {
                    search.frame();
                }
                assert!(search.ui.get_search_loading());
                save(&search, "4-nothing-busy");
                search.directory.let_go("q=nones&");
            })
            .join()
            .expect("the pictures");
        }
    }
}

// =============================================================================
// The full-size list (VIRT): a directory that pages by offset
// =============================================================================

impl Search {
    /// The default window on a directory that pages by offset, with the
    /// dialog's first page there
    fn open_paged(keep_buffer: bool) -> Self {
        let mut search = Self::open("search-popular", Options::default(), keep_buffer);
        search.edge(|edge| edge.by_offset = true);
        search.search("");
        search
    }

    fn edge(&self, change: impl FnOnce(&mut Edge)) {
        change(
            &mut self
                .directory
                .edge
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    /// Row `row` of the list
    fn row(&self, row: usize) -> BrowseStation {
        self.ui
            .get_search_results()
            .row_data(row)
            .expect("a row of the list")
    }

    /// Put the list's top at row `row`, and draw a frame
    fn scroll_to_row(&mut self, row: usize) {
        self.ui.set_browse_scroll(-(row as f32 * 56.0));
        self.frame();
    }

    /// Frames until row `row` has its station
    fn until_row(&mut self, row: usize) {
        self.frames_until("the row's page", |ui| {
            ui.get_search_results()
                .row_data(row)
                .is_some_and(|station| !station.placeholder)
        });
    }

    /// Pages of the list held in memory
    fn pages_held(&self) -> usize {
        let model = self.ui.get_search_results();
        model
            .as_any()
            .downcast_ref::<crate::search_pages::StationPages>()
            .expect("a full-size list")
            .with(|pages| pages.held().count())
    }

    /// Frames until the search threads have nothing to do, and every page
    /// they answered is in the list
    fn until_idle(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.frame();
            if crate::browse_ui::worker_holds() == (0, 0, 0) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the search threads never came to rest"
            );
            self.frames_for(Duration::from_millis(5));
        }
    }

    /// Station lists asked for
    fn lists_asked(&self) -> usize {
        self.directory.asked("/v1/stations")
    }

    /// Frames until `lists` station lists have been asked for
    fn until_lists_asked(&mut self, lists: usize) {
        let deadline = Instant::now() + PATIENCE;
        while self.lists_asked() < lists {
            assert!(
                Instant::now() < deadline,
                "list {lists} was never asked for"
            );
            self.frames_for(Duration::from_millis(5));
        }
    }
}

/// The list is as long as the directory says from its first answer; rows
/// whose page has not come are placeholders
#[test]
fn a_full_size_list_is_as_long_as_the_directory_says() {
    let search = Search::open_paged(false);
    assert!(search.ui.get_browse_virtual());
    assert_eq!(search.rows(), 2500);
    assert!(!search.ui.get_has_more(), "no list that grows");
    assert_eq!(search.ui.get_browse_count(), "2500 stations");
    assert_eq!(search.first_name(), "Station 1");
    assert_eq!(search.row(99).name, "Station 100");
    assert!(search.row(100).placeholder);
    assert!(search.row(2499).placeholder);
    assert_eq!(search.directory.asked("limit=100&offset=0"), 1);
    assert_eq!(search.directory.asked("cursor="), 0);
}

/// A directory that doesn't say the offset back (the directory today) gets
/// the list that grows as it is scrolled, by cursor
#[test]
fn a_directory_without_offset_gets_the_list_that_grows() {
    let mut search = Search::open_default();
    assert!(!search.ui.get_browse_virtual());
    assert_eq!(search.rows(), 100);
    assert!(search.ui.get_has_more());
    search.next_page();
    assert_eq!(search.directory.asked("cursor=100"), 1);
    assert_eq!(search.rows(), 200);
}

/// The end of the list is one request away, with no walk through the pages
/// before it
#[test]
fn the_end_of_the_list_is_one_request_away() {
    let mut search = Search::open_paged(false);
    let asked = search.lists_asked();
    search.scroll_to_row(2490);
    search.until_row(2499);
    assert_eq!(search.row(2499).name, "Station 2500");
    assert_eq!(search.directory.asked("offset=2400"), 1);
    assert_eq!(search.lists_asked(), asked + 1, "one request");
    // The list didn't move or change its length
    assert_eq!(search.rows(), 2500);
    assert_eq!(search.ui.get_browse_scroll(), -(2490.0 * 56.0));
}

/// A fast drag asks the directory for nothing while it moves, and for the
/// page under it once it rests
#[test]
fn a_fast_drag_asks_only_where_it_rests() {
    let mut search = Search::open_paged(false);
    let asked = search.lists_asked();
    // 40 rows a frame, down to row 1200: far faster than a page a second
    for step in 1..=30 {
        search.scroll_to_row(step * 40);
    }
    assert_eq!(search.lists_asked(), asked, "nothing while it moves");
    // It rests: the page under it
    search.until_row(1205);
    assert_eq!(
        search.directory.asked("offset=1200"),
        1,
        "{:?}",
        search
            .directory
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    );
    assert!(
        search.lists_asked() <= asked + 2,
        "the page under it (and one ahead): {:?}",
        search
            .directory
            .lists_since(Instant::now() - Duration::from_secs(60))
    );
    // (The rows kept either side of the view reach into page 11)
    assert!(search.directory.asked("offset=1100") <= 1);
    for offset in [100, 500, 1000] {
        assert_eq!(
            search.directory.asked(&format!("offset={offset}")),
            0,
            "{offset}"
        );
    }
}

/// A slow scroll asks for the next page before the view gets to it
#[test]
fn a_slow_scroll_asks_for_the_next_page_ahead() {
    let mut search = Search::open_paged(false);
    let mut row = 0;
    while search.directory.asked("offset=100") == 0 {
        row += 2;
        assert!(row < 100, "asked for before its rows are in view");
        search.scroll_to_row(row);
    }
    let last_in_view = search.ui.get_browse_visible_first() + search.ui.get_browse_visible_count();
    assert!(last_in_view < 100, "asked with the view at {last_in_view}");
}

/// A name typed keeps its short first page until the list is scrolled;
/// then page 0 (100 rows) replaces it, the list as long all along
#[test]
fn a_name_typed_keeps_its_short_page_until_scrolled() {
    let mut search = Search::open_paged(false);
    search
        .ui
        .invoke_search_typed("jazz".into(), "".into(), "".into(), "popular".into());
    search.frames_until("the typed page", |ui| !ui.get_search_loading());
    assert_eq!(search.directory.asked("q=jazz&limit=20&offset=0"), 1);
    assert_eq!(search.rows(), 2500);
    assert!(search.row(20).placeholder);
    search.frames_for(Duration::from_millis(50));
    assert_eq!(
        search.directory.asked("q=jazz&limit=100"),
        0,
        "not scrolled"
    );
    search.scroll_to_row(5);
    search.until_row(30);
    assert_eq!(search.directory.asked("q=jazz&limit=100&offset=0"), 1);
    assert_eq!(search.row(30).name, "jazz 31");
}

/// Pages from the disk cache of another snapshot show at once and are asked
/// about with their ETag; changed, their rows are replaced in place
#[test]
fn cached_pages_of_another_snapshot_show_and_are_replaced_in_place() {
    let mut search = Search::open("search-popular", Options::default(), false);
    search.edge(|edge| edge.by_offset = true);
    let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
        .expect("a cache folder");
    let base = search.directory.base.clone();
    let provider =
        || RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).expect("a directory");
    crate::browse_ui::use_directory(provider());
    search.search("");
    search.scroll_to_row(120);
    search.until_row(120);
    search.scroll_to_row(0);
    // (Nothing of this session is still on its way: the page ahead of the
    // view, come late, would tell the next one's list of the directory)
    search.until_idle();

    // A new session; the directory has a new snapshot, its stations renamed
    crate::browse_ui::use_directory(provider());
    search.edge(|edge| {
        edge.snapshot = 2;
        edge.renamed = "-new".into();
    });
    let asked = search.lists_asked();
    // (The directory's answers wait until the cached rows have been looked
    // at: on a machine with much else to do, the answer to the question
    // about a page can be in the list as soon as the page itself)
    search.directory.hold("/v1/stations");
    search.search("");
    assert_eq!(search.first_name(), "Station 1", "the cached page at once");
    search.directory.let_go("/v1/stations");
    // Asked about once (this opening), and replaced in place
    search.frames_until("the new rows", |ui| {
        ui.get_search_results()
            .row_data(0)
            .is_some_and(|s| s.name == "Station-new 1")
    });
    assert_eq!(search.lists_asked(), asked + 1);
    assert_eq!(search.ui.get_browse_scroll(), 0.0, "nothing moved");
    // Page 1 from the cache is of the old snapshot: shown, then asked about
    search.directory.hold("/v1/stations");
    search.scroll_to_row(120);
    search.until_row(120);
    assert_eq!(search.row(120).name, "Station 121", "the cached rows first");
    search.directory.let_go("/v1/stations");
    search.frames_until("page 1 renewed", |ui| {
        ui.get_search_results()
            .row_data(120)
            .is_some_and(|s| s.name == "Station-new 121")
    });
    assert_eq!(search.lists_asked(), asked + 2);
}

/// A list all from the cache is asked about once per opening of the dialog:
/// one conditional request, a 304 when nothing changed
#[test]
fn a_cached_list_is_asked_about_once_per_opening() {
    let mut search = Search::open("search-popular", Options::default(), false);
    search.edge(|edge| edge.by_offset = true);
    let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
        .expect("a cache folder");
    let base = search.directory.base.clone();
    let provider =
        || RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).expect("a directory");
    crate::browse_ui::use_directory(provider());
    search.search("");
    crate::browse_ui::use_directory(provider());
    // A newer snapshot, the stations the same: the check is a 304
    search.edge(|edge| edge.snapshot = 2);
    let asked = search.lists_asked();
    search.search("");
    // (Waited for, however slow the machine; then time for one too many)
    search.until_lists_asked(asked + 1);
    search.frames_for(Duration::from_millis(150));
    assert_eq!(
        search.lists_asked(),
        asked + 1,
        "one check: {:?}",
        search
            .directory
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    );
    assert_eq!(search.first_name(), "Station 1");
    // Scrolling within the page asks nothing more
    for row in [10, 20, 30, 0] {
        search.scroll_to_row(row);
    }
    search.frames_for(Duration::from_millis(100));
    assert_eq!(search.lists_asked(), asked + 1);
    // Opened again: one more check
    search.close();
    search.reopen();
    search.until_lists_asked(asked + 2);
    search.frames_for(Duration::from_millis(150));
    assert_eq!(search.lists_asked(), asked + 2);
}

/// A page that fails stays placeholders and says so once, with a
/// countdown; it is not asked for again until then (no requests in a
/// loop), and Try Again fills it in
#[test]
fn a_page_that_fails_says_so_and_try_again_fills_it_in() {
    let mut search = Search::open_paged(false);
    search.directory.failing.store(true, Ordering::Relaxed);
    let asked = search.lists_asked();
    // Over a page's edge: two pages fail together
    search.scroll_to_row(995);
    search.frames_until("the failure", |ui| !ui.get_search_error().is_empty());
    search.until_lists_asked(asked + 2);
    search.frames_for(Duration::from_millis(100));
    assert_eq!(search.lists_asked(), asked + 2, "each asked for once");
    assert!(search.row(995).placeholder && search.row(1005).placeholder);
    assert_eq!(
        search.ui.get_search_retry_in(),
        5,
        "one failure counted for the two pages"
    );
    assert_eq!(search.rows(), 2500, "the list keeps its length");
    // Scrolling within the failed pages asks nothing more
    search.scroll_to_row(996);
    search.frames_for(Duration::from_millis(50));
    assert_eq!(search.lists_asked(), asked + 2);

    search.directory.failing.store(false, Ordering::Relaxed);
    search.ui.invoke_retry_browse();
    search.until_row(996);
    search.until_row(1005);
    assert_eq!(search.row(1005).name, "Station 1006");
    assert_eq!(search.ui.get_search_error(), "");
    assert_eq!(search.lists_asked(), asked + 4);
}

/// The directory's `Cache-Control: max-age` is kept to: a page it still
/// calls fresh is not asked about when the dialog opens again, and once
/// that time is over it is asked about once (with its ETag: a 304)
#[test]
fn a_page_the_directory_calls_fresh_is_not_asked_about() {
    // That time is the wall clock's, and the dialog has to be opened again
    // and searched within it. Two seconds are plenty where the tests run
    // alone; a machine that is slower gets a longer time, not a pass.
    for max_age in [2, 8, 30] {
        // (A window of its own, on a thread of its own)
        let in_time = std::thread::spawn(move || fresh_for(Duration::from_secs(max_age)))
            .join()
            .expect("the session");
        if in_time {
            return;
        }
    }
    panic!("the dialog was not opened again and searched in 30 seconds");
}

/// The test above, with pages the directory calls fresh for `max_age`.
/// `false` when that time was over before the dialog had been opened again
/// and searched (the machine is too slow for it): nothing is said then of
/// what was sent.
fn fresh_for(max_age: Duration) -> bool {
    let mut search = Search::open("search-popular", Options::default(), false);
    search.edge(|edge| {
        edge.by_offset = true;
        edge.headers = format!(
            "Cache-Control: public, max-age={}\r\nVary: accept-encoding",
            max_age.as_secs()
        );
    });
    let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
        .expect("a cache folder");
    crate::browse_ui::use_directory(
        RadiotropeProvider::with_base_url_and_cache(&search.directory.base, cache)
            .expect("a directory"),
    );
    // The page is fresh from when its answer came: no sooner than `asked`,
    // no later than `answered`
    let asked_at = Instant::now();
    search.search("");
    let answered_at = Instant::now();
    let asked = search.lists_asked();
    assert_eq!(asked, 1);
    // Opened again, and the same list searched again, within that time
    search.close();
    search.reopen();
    search.frames_in_real_time(Duration::from_millis(200));
    search.search("");
    search.frames_in_real_time(Duration::from_millis(200));
    let sent = search.lists_asked();
    if asked_at.elapsed() + Duration::from_millis(100) >= max_age {
        return false;
    }
    assert_eq!(sent, asked, "nothing sent while fresh");
    // Past it nothing is sent by itself (an open dialog doesn't poll)
    while answered_at.elapsed() < max_age + Duration::from_millis(300) {
        search.frames_in_real_time(Duration::from_millis(50));
    }
    assert_eq!(search.lists_asked(), asked, "no polling");
    // The next time the list moves, the page in view is asked about: one
    // request, a 304. (The list's clock here is the test window's, 16 ms
    // a frame however long the frame took, so it may be behind the wall
    // clock: the list is moved until its clock is past that time too.)
    let deadline = Instant::now() + PATIENCE;
    let mut row = 10;
    while search.lists_asked() == asked {
        assert!(
            Instant::now() < deadline,
            "the page was never asked about once its time was over"
        );
        row = 21 - row;
        search.scroll_to_row(row);
        search.frames_in_real_time(Duration::from_millis(50));
    }
    search.frames_in_real_time(Duration::from_millis(300));
    search.scroll_to_row(14);
    search.frames_in_real_time(Duration::from_millis(100));
    assert_eq!(search.lists_asked(), asked + 1);
    assert_eq!(search.directory.not_modified.load(Ordering::Relaxed), 1);
    assert_eq!(search.first_name(), "Station 1");
    true
}

impl Search {
    /// A round of a long session on the full-size list: from the top to
    /// the end and back with rests, jumps all over, the thumb dragged to
    /// the end, searches with filters and orders, a name typed, and the
    /// dialog closed and opened
    fn session_round(&mut self, round: usize) {
        let shown = |ui: &App| !ui.get_search_loading();
        self.search("");
        let total = self.rows();
        let end = total.saturating_sub(9);
        let stops = 10;
        for stop in (0..=stops).chain((0..stops).rev()) {
            let row = end * stop / stops;
            self.scroll_to_row(row);
            self.until_row(row);
        }
        let mut seed = round as u64 * 7919 + 17;
        for _ in 0..10 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let row = (seed >> 33) as usize % total;
            self.scroll_to_row(row);
            self.until_row(row);
        }
        self.scroll_to_row(0);
        for step in 1..=30 {
            self.scroll_to_row(end * step / 30);
        }
        self.until_row(total - 1);
        for (name, country, order) in [
            ("jazz", "", "popular"),
            ("jazz", "GB", "popular"),
            ("rock", "", "name"),
            ("news", "DE", "most-played"),
            ("", "", "name"),
        ] {
            self.ui
                .invoke_search_stations(name.into(), country.into(), "".into(), order.into());
            self.frames_until("the list", shown);
            let row = 150.min(self.rows().saturating_sub(1));
            self.scroll_to_row(row);
            self.until_row(row);
        }
        for name in ["ja", "jaz", "jazz"] {
            self.ui
                .invoke_search_typed(name.into(), "".into(), "".into(), "popular".into());
            self.frames_until("the typed list", shown);
        }
        self.search("");
        self.scroll_to_row(end / 2);
        self.until_row(end / 2);
        for _ in 0..3 {
            self.close();
            self.reopen();
            self.frames_for(Duration::from_millis(10));
        }
    }

    /// What the list and its helpers hold now: pages, logos set, and the
    /// search threads' requests (wanted, being served, answered)
    fn holds(&self) -> (usize, usize, (usize, usize, usize)) {
        let logos = self.ui.get_browse_logos();
        let logos = logos
            .as_any()
            .downcast_ref::<crate::search_pages::PageLogos>()
            .map_or(0, |logos| logos.held());
        (self.pages_held(), logos, crate::browse_ui::worker_holds())
    }
}

/// However long the session and however long the list, what is held stays
/// within its bounds: 8 pages, the logos near the view, a handful of
/// requests. Nothing is as long as the list but the list's length.
#[test]
fn a_long_session_holds_no_more_than_its_bounds() {
    for total in [12_216, 250_000] {
        // (A window of its own, on a thread of its own)
        std::thread::spawn(move || long_session(total))
            .join()
            .expect("the session");
    }
}

fn long_session(total: usize) {
    {
        let mut search = Search::open("search-popular", Options::default(), false);
        search.directory.stations.store(total, Ordering::Relaxed);
        search.edge(|edge| edge.by_offset = true);
        let rounds = if total > 100_000 { 1 } else { 2 };
        for round in 0..rounds {
            search.session_round(round);
            search.frames_for(Duration::from_millis(30));
            assert_eq!(search.rows(), total);
            let (pages, logos, (wanted, busy, answered)) = search.holds();
            assert!(pages <= 8, "{pages} pages held");
            // The rows near the view (40 either side) at most
            assert!(logos <= 120, "{logos} logos held");
            assert!(wanted <= 4 && busy <= 2, "{wanted} wanted, {busy} served");
            assert!(answered <= 8, "{answered} answered and not landed");
        }
        // Closed: the top pages only, and no logos
        search.close();
        let (pages, logos, _) = search.holds();
        assert!(pages <= 3, "{pages} pages kept closed");
        assert_eq!(logos, 0);
    }
}

/// The dialog opens (its check goes out) and a list is searched at once,
/// so the check's answer comes for a search that is no longer the one on
/// screen. What it says of the directory still counts: the new list's
/// pages from the disk, of the snapshot before, are asked about and
/// replaced in place, though its first page is still fresh by max-age.
#[test]
fn a_late_answer_still_tells_the_new_list_the_directorys_snapshot() {
    let mut search = Search::open("search-popular", Options::default(), false);
    search.edge(|edge| {
        edge.by_offset = true;
        edge.headers = "Cache-Control: public, max-age=60".into();
    });
    let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
        .expect("a cache folder");
    let base = search.directory.base.clone();
    let provider =
        || RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).expect("a directory");
    crate::browse_ui::use_directory(provider());
    search.search("");
    search.scroll_to_row(120);
    search.until_row(120);
    search.close();
    // The app started again; the directory has a new snapshot
    crate::browse_ui::use_directory(provider());
    search.edge(|edge| {
        edge.snapshot = 2;
        edge.renamed = "-new".into();
    });
    search.reopen();
    search.search("");
    search.scroll_to_row(120);
    search.frames_until("page 1 renewed", |ui| {
        ui.get_search_results()
            .row_data(120)
            .is_some_and(|s| s.name == "Station-new 121")
    });
}

/// A new search that comes while the list is scrolled far down asks for
/// its own first page only: not for the pages at the place the list
/// before was scrolled to
#[test]
fn a_new_list_asks_for_no_pages_where_the_old_one_was_scrolled() {
    let mut search = Search::open_paged(false);
    search.scroll_to_row(990);
    search.until_row(990);
    search.frames_for(Duration::from_millis(100));
    let asked = search.lists_asked();
    search
        .ui
        .invoke_search_typed("jazz".into(), "".into(), "".into(), "popular".into());
    search.frames_until("the typed page", |ui| !ui.get_search_loading());
    search.frames_for(Duration::from_millis(150));
    assert_eq!(search.ui.get_browse_scroll(), 0.0);
    assert_eq!(
        search.lists_asked(),
        asked + 1,
        "{:?}",
        search
            .directory
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    );
    assert_eq!(search.directory.asked("q=jazz&limit=20&offset=0"), 1);
}

/// A name typed that finds a few stations has them all in its short first
/// page: moving through them asks for nothing more
#[test]
fn a_short_typed_list_is_whole_and_asks_for_nothing_more() {
    let mut search = Search::open_paged(false);
    search.directory.stations.store(12, Ordering::Relaxed);
    search
        .ui
        .invoke_search_typed("jazz".into(), "".into(), "".into(), "popular".into());
    search.frames_until("the typed page", |ui| !ui.get_search_loading());
    assert!(search.ui.get_browse_virtual());
    assert_eq!(search.rows(), 12);
    let asked = search.lists_asked();
    search.scroll_to_row(3);
    press(&search.ui, Key::DownArrow);
    search.frame();
    press(&search.ui, Key::End);
    search.frames_for(Duration::from_millis(100));
    assert_eq!(search.ui.get_browse_active_row(), 11);
    assert_eq!(
        search.lists_asked(),
        asked,
        "{:?}",
        search
            .directory
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    );
}

/// A directory server that stops saying the offset back mid-list (one behind
/// the others while they are updated): the list starts again as one that
/// grows, by cursor
#[test]
fn a_page_without_its_offset_said_back_falls_back_to_the_list_that_grows() {
    let mut search = Search::open_paged(false);
    search.edge(|edge| edge.by_offset = false);
    search.scroll_to_row(500);
    search.frames_until("the list that grows", |ui| {
        !ui.get_browse_virtual() && !ui.get_search_loading()
    });
    assert_eq!(search.rows(), 100);
    assert!(search.ui.get_has_more());
    assert_eq!(search.first_name(), "Station 1");
}

/// A placeholder plays nothing and stars nothing; the keyboard can stand on
/// it, and once its page comes the row is the station
#[test]
fn a_placeholder_does_nothing_until_its_page_comes() {
    let mut search = Search::open_paged(false);
    let played = Rc::new(Cell::new(0));
    let count = played.clone();
    search
        .ui
        .on_play_station(move |_| count.set(count.get() + 1));
    search.directory.hold("offset=2400");
    // Into the list, then End: the last row, its page on its way
    press(&search.ui, Key::DownArrow);
    search.frame();
    press(&search.ui, Key::End);
    search.frame();
    assert_eq!(search.ui.get_browse_active_row(), 2499);
    assert!(search.row(2499).placeholder);
    search.until_asked("offset=2400");
    press(&search.ui, Key::Return);
    search.frame();
    assert_eq!(played.get(), 0, "a placeholder plays nothing");
    search.directory.let_go("offset=2400");
    search.until_row(2499);
    press(&search.ui, Key::Return);
    search.frame();
    assert_eq!(played.get(), 1);
}

/// However far the list is jumped through, at most eight pages are held
#[test]
fn memory_holds_eight_pages_at_most() {
    let mut search = Search::open_paged(false);
    for page in [3, 7, 11, 15, 19, 23, 5, 9, 13, 17, 21, 1] {
        search.frames_for(Duration::from_millis(20));
        // A jump after a rest is asked for at once
        for _ in 0..10 {
            search.frame();
        }
        search.scroll_to_row(page * 100 + 10);
        search.until_row(page * 100 + 10);
        assert!(search.pages_held() <= 8, "{} pages", search.pages_held());
    }
    // Page 0 is kept: the top is there at once
    assert!(!search.row(0).placeholder);
}

/// A page that lands draws its rows in one frame and nothing after; the
/// list doesn't move (the software renderer, drawing only what changed)
#[test]
fn a_page_landing_draws_one_frame() {
    let mut search = Search::open_paged(true);
    search.directory.hold("/logo/");
    search.directory.hold("offset=1000");
    search.scroll_to_row(1010);
    search.until_asked("offset=1000");
    let mut quiet = 0;
    for _ in 0..200 {
        search.frame();
        quiet = if search.drawn.is_none() { quiet + 1 } else { 0 };
        if quiet == 5 {
            break;
        }
    }
    assert_eq!(quiet, 5, "nothing drawn while the page loads");
    let scroll = search.ui.get_browse_scroll();
    search.directory.let_go("offset=1000");
    let frames = {
        let deadline = Instant::now() + PATIENCE;
        loop {
            search.jobs.run_next(Duration::from_millis(5));
            search.frame();
            if !search.row(1010).placeholder {
                break;
            }
            assert!(Instant::now() < deadline, "the page never came");
        }
        let mut drawn_after = 0;
        for _ in 0..5 {
            search.frame();
            // (The search field's caret may blink above the list)
            if search.drawn.is_some_and(|d| d.y + d.height as i32 > 140) {
                drawn_after += 1;
            }
        }
        drawn_after
    };
    assert_eq!(frames, 0, "nothing drawn after the landing frame");
    assert_eq!(
        search.ui.get_browse_scroll(),
        scroll,
        "the list didn't move"
    );
    search.directory.let_go("/logo/");
}

/// The full-size list measured (VIRT), in real time on a 60 ms link, with
/// the software renderer: whole frames (desktop) and only what changed
/// (kiosk). Not run with the tests:
///
/// ```sh
/// cargo test --release -p radiotrope-app --bin radiotrope measure_virtual -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement"]
fn measure_virtual() {
    for (setup, keep_buffer) in [("desktop", false), ("kiosk (only what changed)", true)] {
        let out = std::thread::spawn(move || virtual_run(keep_buffer))
            .join()
            .expect("the run");
        println!("{setup}: {out}");
    }
}

fn virtual_run(keep_buffer: bool) -> serde_json::Value {
    let ms = |d: Duration| (d.as_secs_f64() * 1e5).round() / 100.0;
    let middle = |mut v: Vec<Duration>| {
        v.sort();
        v.get(v.len() / 2).copied().unwrap_or_default()
    };
    let mut search = Search::open("search-popular", Options::default(), keep_buffer);
    search.directory.stations.store(12216, Ordering::Relaxed);
    search
        .directory
        .delay("/v1/stations", Duration::from_millis(60));
    search.edge(|edge| edge.by_offset = true);
    let started = Instant::now();
    search.search("");
    let first_page = started.elapsed();
    let rss_open = resident_kb_now();
    // A frame every 16 ms of the wall clock (the window's clock moves 16)
    let real_frame = |search: &mut Search| {
        let start = Instant::now();
        search.jobs.run_next(Duration::ZERO);
        let frame = search.frame();
        let spent = start.elapsed();
        if spent < Duration::from_millis(16) {
            std::thread::sleep(Duration::from_millis(16) - spent);
        }
        frame
    };
    let placeholders_in_view = |search: &Search| {
        let first = search.ui.get_browse_visible_first().max(0) as usize + 2;
        let rows = (search.ui.get_browse_visible_count() - 4).max(1) as usize;
        (first..first + rows)
            .filter(|row| search.row(*row.min(&12215)).placeholder)
            .count()
    };
    let mut runs = serde_json::Map::new();
    for px_per_sec in [2000.0_f32, 5000.0, 20000.0] {
        search.scroll_to_row(0);
        for _ in 0..20 {
            real_frame(&mut search);
        }
        let asked = search.lists_asked();
        let since = Instant::now();
        let mut frames = Vec::new();
        let mut placeholder_frames = 0;
        let mut y = 0.0_f32;
        let end = 3000.0 * 56.0_f32;
        let per_frame = px_per_sec * 0.016;
        while y < end && since.elapsed() < Duration::from_secs(8) {
            y += per_frame;
            search.ui.set_browse_scroll(-y);
            frames.push(real_frame(&mut search).total());
            if placeholders_in_view(&search) > 0 {
                placeholder_frames += 1;
            }
        }
        let moving = since.elapsed();
        let requests = search.lists_asked() - asked;
        runs.insert(
            format!("wheel {px_per_sec} px/s"),
            serde_json::json!({
                "rows_passed": (y / 56.0) as usize,
                "requests": requests,
                "requests_per_s": (requests as f64 / moving.as_secs_f64() * 10.0).round() / 10.0,
                "frames_with_placeholders_in_view": placeholder_frames,
                "frames": frames.len(),
                "frame_p50_ms": ms(middle(frames.clone())),
                "frame_max_ms": ms(frames.iter().copied().max().unwrap_or_default()),
            }),
        );
    }
    // The thumb dragged from the top to the end in one second, then let go
    search.scroll_to_row(0);
    for _ in 0..30 {
        real_frame(&mut search);
    }
    let asked = search.lists_asked();
    let end_y = 12216.0 * 56.0 + 8.0 - 450.0;
    for step in 1..=60 {
        search.ui.set_browse_scroll(-(end_y * step as f32 / 60.0));
        real_frame(&mut search);
    }
    let during_drag = search.lists_asked() - asked;
    let rest = Instant::now();
    while search.row(12200).placeholder && rest.elapsed() < PATIENCE {
        real_frame(&mut search);
    }
    let drag_to_end_shown = rest.elapsed();
    let after_drag = search.lists_asked() - asked;
    // The End jump: a page far away, one request
    search.scroll_to_row(0);
    for _ in 0..30 {
        real_frame(&mut search);
    }
    search.scroll_to_row(7000);
    let jump = Instant::now();
    let mut landing = Duration::ZERO;
    while search.row(7005).placeholder && jump.elapsed() < PATIENCE {
        let frame = real_frame(&mut search);
        if !search.row(7005).placeholder {
            landing = frame.total();
        }
    }
    let jump_shown = jump.elapsed();
    serde_json::json!({
        "rows": search.rows(),
        "first_page_ms": ms(first_page),
        "rss_kb_open": rss_open,
        "runs": runs,
        "thumb_drag_to_end_1s": {
            "requests_while_dragging": during_drag,
            "requests_in_all": after_drag,
            "end_shown_after_release_ms": ms(drag_to_end_shown),
        },
        "jump_to_row_7000": {
            "shown_ms": ms(jump_shown),
            "landing_frame_ms": ms(landing),
        },
        "pages_held": search.pages_held(),
        "rss_kb_end": resident_kb_now(),
    })
}

/// The process's resident memory, in KB (Linux; 0 elsewhere)
fn resident_kb_now() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

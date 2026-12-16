//! Measurements of Search Stations, not run with the tests:
//!
//! ```sh
//! UX2R_OUT=<folder> UX2R_LABEL=before cargo test --release -p radiotrope-app \
//!     --bin radiotrope measure_memory -- --ignored --nocapture
//! ```
//!
//! and the same with `measure_speed`, each in a run of its own (memory is
//! the process's). They write `<folder>/<label>-memory.json` and
//! `<label>-speed.json`. The renderer is Slint's software renderer, as on
//! the kiosk; the frame times are this machine's.

use super::*;

/// Resident memory of the process, in kB
fn resident_kb() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = statm
        .split(' ')
        .nth(1)
        .and_then(|pages| pages.parse().ok())
        .unwrap_or(0);
    pages * 4
}

/// Heap in use (what the program holds, whatever the allocator keeps), in kB
fn heap_kb() -> u64 {
    // SAFETY: mallinfo2 only reads the allocator's counters
    let info = unsafe { libc::mallinfo2() };
    (info.uordblks as u64 + info.hblkhd as u64) / 1024
}

fn out_file(kind: &str) -> std::path::PathBuf {
    let folder = std::env::var("UX2R_OUT").unwrap_or_else(|_| ".".into());
    let label = std::env::var("UX2R_LABEL").unwrap_or_else(|_| "run".into());
    let _ = std::fs::create_dir_all(&folder);
    std::path::Path::new(&folder).join(format!("{label}-{kind}.json"))
}

fn ms(time: Duration) -> f64 {
    (time.as_secs_f64() * 1e5).round() / 100.0
}

/// Middle, 95th percentile and longest of some times, in ms
fn spread(times: &[Duration]) -> serde_json::Value {
    let mut sorted = times.to_vec();
    sorted.sort();
    let at = |part: f64| {
        sorted
            .get(((sorted.len() as f64 - 1.0) * part).round() as usize)
            .copied()
            .unwrap_or_default()
    };
    serde_json::json!({
        "frames": sorted.len(),
        "p50_ms": ms(at(0.5)),
        "p95_ms": ms(at(0.95)),
        "max_ms": ms(at(1.0)),
        "over_16ms": sorted.iter().filter(|t| **t > Duration::from_millis(16)).count(),
    })
}

fn totals(frames: &[Frame]) -> Vec<Duration> {
    frames.iter().map(Frame::total).collect()
}

impl Search {
    /// Wheel down until the list has `rows` rows (or its end), a notch a
    /// frame. The frames drawn.
    fn scroll_to_rows(&mut self, rows: usize) -> Vec<Frame> {
        let mut frames = Vec::new();
        let deadline = Instant::now() + 20 * PATIENCE;
        while self.rows() < rows && (self.ui.get_has_more() || self.ui.get_search_loading_more()) {
            assert!(
                Instant::now() < deadline,
                "scrolling never reached {rows} rows"
            );
            self.wheel(-240.0);
            if self.ui.get_search_loading_more() {
                self.jobs.run_next(Duration::from_millis(2));
            }
            frames.push(self.frame());
        }
        frames
    }
}

#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_memory() {
    let mut points: Vec<serde_json::Value> = Vec::new();
    let mut mark = |what: &str, search: &Search| {
        let (rss, heap) = (resident_kb(), heap_kb());
        crate::row_logos::return_freed_memory();
        let point = serde_json::json!({
            "at": what,
            "rss_kb": rss,
            "rss_trimmed_kb": resident_kb(),
            "heap_kb": heap,
            "rows": search.rows(),
            "logos_held": search.logos_held(),
        });
        println!("{point}");
        points.push(point);
    };

    let mut search = Search::open("search-popular", Options::default(), false);
    search.close();
    // What the fixture left in the list is not the app's
    search.ui.set_search_results(ModelRc::default());
    search.ui.set_browse_logos(ModelRc::default());
    for _ in 0..30 {
        search.frame();
    }
    mark("window, dialog never opened", &search);

    search.reopen();
    search.search("");
    search.logos_shown();
    mark(
        "dialog open, first page (100 rows), logos on screen",
        &search,
    );

    search.scroll_to_rows(1000);
    search.logos_shown();
    mark("scrolled through 10 pages (1000 rows)", &search);
    search.scroll_to_rows(2500);
    search.logos_shown();
    mark(
        "scrolled through 25 pages (2500 rows, the list's end)",
        &search,
    );

    search.close();
    for _ in 0..30 {
        search.frame();
    }
    mark("dialog closed after 2500 rows", &search);

    search.reopen();
    for round in 0..200 {
        let name = ["jazz", "rock", "news", ""][round % 4];
        search.search(name);
        search.logos_shown();
    }
    mark(
        "200 searches (filter and sort changes), dialog open",
        &search,
    );
    search.close();
    for _ in 0..30 {
        search.frame();
    }
    mark("dialog closed after the 200 searches", &search);

    for round in 1..=50 {
        search.reopen();
        if search.rows() == 0 {
            search.search("");
        }
        search.logos_shown();
        search.scroll_to_rows(300);
        search.logos_shown();
        search.close();
        for _ in 0..10 {
            search.frame();
        }
        if round % 10 == 0 {
            mark(
                &format!("opened, scrolled 3 pages and closed {round} times"),
                &search,
            );
        }
    }

    // An hour of the app's clock with the dialog open, a frame every 100 ms
    search.reopen();
    if search.rows() == 0 {
        search.search("");
    }
    search.logos_shown();
    mark("dialog open again, before the idle hour", &search);
    for tick in 1..=36_000 {
        search
            .time
            .set(search.time.get() + Duration::from_millis(84));
        search.frame();
        if tick % 9_000 == 0 {
            mark(
                &format!("open and idle for {} min of the app's clock", tick / 600),
                &search,
            );
        }
    }
    search.close();
    for _ in 0..30 {
        search.frame();
    }
    mark("dialog closed at the end", &search);

    let file = out_file("memory");
    std::fs::write(&file, serde_json::to_string_pretty(&points).expect("JSON")).expect("the file");
    println!("wrote {}", file.display());
}

/// One window size of the speed run
struct Setup {
    name: &'static str,
    size: (f32, f32),
    touch: bool,
    /// Draw only what changed, as a screen's renderer does
    keep_buffer: bool,
}

#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_speed() {
    let mut setups = Vec::new();
    for (name, size, touch) in [
        ("min 640x480", (640.0, 480.0), false),
        ("default 800x600", (800.0, 600.0), false),
        ("1100x720 (side panel)", (1100.0, 720.0), false),
        ("1920x1080 (side panel)", (1920.0, 1080.0), false),
        ("kiosk 800x480 touch", (800.0, 480.0), true),
        ("kiosk 640x480 touch", (640.0, 480.0), true),
    ] {
        for keep_buffer in [false, true] {
            setups.push(Setup {
                name,
                size,
                touch,
                keep_buffer,
            });
        }
    }
    let mut runs = Vec::new();
    for setup in setups {
        // Each on a thread of its own: Slint's platform is the thread's
        let setup = std::sync::Arc::new(setup);
        let of = setup.clone();
        let mut run = std::thread::spawn(move || speed_of(&of))
            .join()
            .expect("the run finished");
        let of = setup.clone();
        let genres = std::thread::spawn(move || genre_list_speed(&of))
            .join()
            .expect("the genre list's run finished");
        run.insert("genre_list".into(), genres);
        let run = serde_json::Value::from(run);
        println!("measured {} ({})", run["setup"], run["drawing"]);
        runs.push(run);
    }
    let file = out_file("speed");
    std::fs::write(&file, serde_json::to_string_pretty(&runs).expect("JSON")).expect("the file");
    println!("wrote {}", file.display());
}

fn speed_of(setup: &Setup) -> serde_json::Map<String, serde_json::Value> {
    let options = Options {
        size: Size::Exact(setup.size.0, setup.size.1),
        touch: setup.touch,
        ..Options::default()
    };
    let mut search = Search::open("search-popular", options, setup.keep_buffer);
    let mut out = serde_json::Map::new();
    out.insert("setup".into(), setup.name.into());
    out.insert(
        "drawing".into(),
        if setup.keep_buffer {
            "what changed"
        } else {
            "whole frame"
        }
        .into(),
    );

    // The dialog opens: its first frame
    search.close();
    search.ui.set_search_results(ModelRc::default());
    search.ui.set_browse_logos(ModelRc::default());
    search.frame();
    let start = Instant::now();
    search.reopen();
    out.insert("open_first_frame_ms".into(), ms(start.elapsed()).into());

    // Its first list: asked, answered, on screen
    let start = Instant::now();
    let frames = search.search("");
    out.insert("first_page_ms".into(), ms(start.elapsed()).into());
    out.insert(
        "first_page_ui_thread_ms".into(),
        ms(frames.iter().map(|f| f.jobs).max().unwrap_or_default()).into(),
    );
    search.logos_shown();

    // Typing a name in the search field: a key and its frame
    let mut typing = Vec::new();
    for c in "smooth jazz radio".chars() {
        let start = Instant::now();
        type_text(&search.ui, &c.to_string());
        search.frame();
        typing.push(start.elapsed());
    }
    out.insert("typing_key_to_frame".into(), spread(&typing));

    // Enter: asked, answered, on screen (a directory with no latency)
    let mut enters = Vec::new();
    let mut shows = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        press(&search.ui, Key::Return);
        let frames = search.frames_until("the results", |ui| !ui.get_search_loading());
        enters.push(start.elapsed());
        shows.push(frames.iter().map(|f| f.jobs).max().unwrap_or_default());
        search.logos_shown();
    }
    out.insert("enter_to_results".into(), spread(&enters));
    out.insert("enter_results_ui_thread".into(), spread(&shows));

    // The filters' lists: the first time (the flags are decoded), then again
    if !search.ui.get_top_filters_loading() && search.ui.get_top_countries().row_count() == 0 {
        search.ui.set_filter_kind("country".into());
        let start = Instant::now();
        search.ui.invoke_load_filter_entries("country".into());
        let call = start.elapsed();
        let frames = search.frames_until("the countries", |ui| !ui.get_filter_entries_loading());
        out.insert("filter_list_first_ms".into(), ms(start.elapsed()).into());
        out.insert(
            "filter_list_first_ui_thread_ms".into(),
            ms(call + frames.iter().map(|f| f.jobs).max().unwrap_or_default()).into(),
        );
    } else {
        // The side panel asked for them as it opened
        let frames = search.frames_until("the panel's picks", |ui| !ui.get_top_filters_loading());
        out.insert(
            "filter_list_first_ui_thread_ms".into(),
            ms(frames.iter().map(|f| f.jobs).max().unwrap_or_default()).into(),
        );
    }
    search.frames_for(Duration::from_millis(100));
    search.ui.set_filter_kind("genre".into());
    let start = Instant::now();
    search.ui.invoke_load_filter_entries("genre".into());
    out.insert(
        "filter_list_again_call_ms".into(),
        ms(start.elapsed()).into(),
    );
    let asked = search.directory.asked("/v1/genres");
    search.frames_for(Duration::from_millis(100));
    out.insert(
        "filter_list_again_asks_directory".into(),
        (search.directory.asked("/v1/genres") > asked || asked > 1).into(),
    );
    // Typing in a list's text box narrows it
    let mut typing = Vec::new();
    for text in ["g", "ge", "gen", "genr", "genre", "genre 1", "genre 12"] {
        search.ui.set_filter_entries_text(text.into());
        let start = Instant::now();
        search.ui.invoke_filter_filter_entries(text.into());
        typing.push(start.elapsed());
    }
    out.insert("filter_list_typing_ui_thread".into(), spread(&typing));

    // Scrolling the first page, logos arriving: a notch a frame
    let mut frames = Vec::new();
    for _ in 0..80 {
        search.wheel(-60.0);
        frames.push(search.frame());
    }
    for _ in 0..80 {
        search.wheel(60.0);
        frames.push(search.frame());
    }
    out.insert("scroll_frame".into(), spread(&totals(&frames)));
    out.insert(
        "scroll_frame_draw".into(),
        spread(&frames.iter().map(|f| f.draw).collect::<Vec<_>>()),
    );

    // The next pages: what putting each on screen costs the window's thread
    let mut pages = serde_json::Map::new();
    let mut all = Vec::new();
    while search.rows() < 2000 && search.ui.get_has_more() {
        let before = search.rows();
        let frames = search.next_page();
        let job = frames.iter().map(|f| f.jobs).max().unwrap_or_default();
        let whole = frames.iter().map(Frame::total).max().unwrap_or_default();
        all.push(whole);
        if [100, 500, 1000, 1900].contains(&before) {
            pages.insert(
                format!("at_{before}_rows"),
                serde_json::json!({ "ui_thread_ms": ms(job), "frame_ms": ms(whole) }),
            );
        }
    }
    out.insert("next_page".into(), pages.into());
    out.insert("next_page_frame".into(), spread(&all));

    // A long list scrolled fast, logos arriving and leaving
    let mut frames = Vec::new();
    for _ in 0..200 {
        search.wheel(-400.0);
        frames.push(search.frame());
    }
    out.insert("scroll_2000_rows_frame".into(), spread(&totals(&frames)));
    out.insert(
        "scroll_2000_rows_ui_thread".into(),
        spread(&frames.iter().map(|f| f.jobs).collect::<Vec<_>>()),
    );

    // The window dragged across the side panel's width and back
    if !setup.touch && setup.size.0 >= 800.0 {
        let mut frames = Vec::new();
        let widths = (1000..=1200)
            .step_by(8)
            .chain((1000..=1200).rev().step_by(8));
        for width in widths {
            search
                .window
                .set_size(LogicalSize::new(width as f32, setup.size.1));
            let size = search.window.size();
            search.pixels = SharedPixelBuffer::new(size.width, size.height);
            let start = Instant::now();
            search.frame();
            frames.push(start.elapsed());
        }
        out.insert("resize_across_1100_frame".into(), spread(&frames));
    }

    // Esc while the next page is on its way
    search
        .directory
        .delay("/v1/stations", Duration::from_millis(300));
    search
        .ui
        .invoke_search_stations("held".into(), "".into(), "".into(), "popular".into());
    search.frame();
    press(&search.ui, Key::Escape);
    let mut frames = Vec::new();
    for _ in 0..12 {
        let start = Instant::now();
        search.frame();
        frames.push(start.elapsed());
    }
    out.insert(
        "esc_while_loading".into(),
        serde_json::json!({ "closed": !search.ui.get_dialog_open(), "frame": spread(&frames) }),
    );
    out
}

/// The genre filter's list, open: the directory's genres come in (273
/// rows), then a name is typed in its text box, a key a frame
fn genre_list_speed(setup: &Setup) -> serde_json::Value {
    let wide = !setup.touch && setup.size.0 >= 1100.0;
    let options = Options {
        size: Size::Exact(setup.size.0, setup.size.1),
        touch: setup.touch,
        ..Options::default()
    };
    // The list is open as the snapshot tool opens it, with its few genres
    let shot = if wide {
        "search-more-genre-w1100"
    } else {
        "search-filter-genre"
    };
    let mut search = Search::open(shot, options, setup.keep_buffer);
    for _ in 0..20 {
        search.frame();
    }
    search.ui.set_filter_kind("genre".into());
    search.ui.set_filter_entries(ModelRc::default());
    search.frame();
    let start = Instant::now();
    search.ui.invoke_load_filter_entries("genre".into());
    let mut frames = search.frames_until("the genres", |ui| {
        !ui.get_filter_entries_loading() && ui.get_filter_entries().row_count() > 0
    });
    frames.push(search.frame());
    let shown = start.elapsed();
    let rows = search.ui.get_filter_entries().row_count();
    search.shot(&format!("{}-genre-list", setup.name));

    // The wheel over the list
    let size = search
        .ui
        .window()
        .size()
        .to_logical(search.ui.window().scale_factor());
    let mut scrolling = Vec::new();
    for _ in 0..60 {
        let start = Instant::now();
        let position = slint::LogicalPosition::new(
            if wide { 150.0 } else { size.width * 0.4 },
            size.height * 0.75,
        );
        search
            .ui
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        search
            .ui
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position,
                delta_x: 0.0,
                delta_y: -60.0,
            });
        search.frame();
        scrolling.push(start.elapsed());
    }

    let mut typing = Vec::new();
    for c in "genre 12".chars() {
        let start = Instant::now();
        type_text(&search.ui, &c.to_string());
        search.frame();
        typing.push(start.elapsed());
    }
    // And back to the whole list, a key at a time
    for _ in 0..8 {
        let start = Instant::now();
        press(&search.ui, Key::Backspace);
        search.frame();
        typing.push(start.elapsed());
    }
    serde_json::json!({
        "rows": rows,
        "rows_after_typing_and_erasing": search.ui.get_filter_entries().row_count(),
        "shown_ms": ms(shown),
        "show_frame": spread(&totals(&frames)),
        "scroll_frame": spread(&scrolling),
        "typing_key_to_frame": spread(&typing),
    })
}

/// What a key typed in the search field costs, and how much of the window
/// it draws again: the key itself (Slint's text field takes it), the
/// change handlers, and the software renderer drawing what changed. On the
/// kiosk's screen and in the desktop's default window, in
/// `<label>-typing.json`.
#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_typing() {
    let mut out = serde_json::Map::new();
    for shot in ["search-filtered-touch", "search-results"] {
        let one = std::thread::spawn(move || {
            let mut search = Search::open(shot, Options::default(), true);
            search.search("");
            search.logos_shown();
            for _ in 0..80 {
                search.frame();
            }
            let (mut keys, mut updates, mut draws, mut totals) = (vec![], vec![], vec![], vec![]);
            let mut pixels = Vec::new();
            let mut boxes = Vec::new();
            for c in "smooth jazz radio from the north coast".chars() {
                let start = Instant::now();
                type_text(&search.ui, &c.to_string());
                keys.push(start.elapsed());
                let frame = search.frame();
                totals.push(start.elapsed());
                updates.push(frame.update);
                draws.push(frame.draw);
                if let Some(drawn) = search.drawn {
                    pixels.push(drawn.pixels);
                    boxes.push(format!("{}x{}", drawn.width, drawn.height));
                }
                for _ in 0..3 {
                    search.frame();
                }
            }
            boxes.dedup();
            let size = search.ui.window().size();
            serde_json::json!({
                "window": format!("{}x{}", size.width, size.height),
                "window_pixels": size.width * size.height,
                "key_to_frame": spread(&totals),
                "the_key": spread(&keys),
                "handlers": spread(&updates),
                "drawing": spread(&draws),
                "pixels_drawn_most": pixels.iter().max(),
                "pixels_drawn_least": pixels.iter().min(),
                "boxes_drawn": boxes,
            })
        })
        .join()
        .expect("the measurement");
        out.insert(shot.into(), one);
    }
    let text = serde_json::to_string_pretty(&out).expect("JSON");
    std::fs::write(out_file("typing"), &text).expect("the file");
    println!("{text}");
}

/// Memory across many names searched as they are typed: 600 names, each
/// searched once the keys pause, with the logos of the rows on screen.
/// Nothing may grow with the number of names (lists, timers, requests
/// waiting, the cursors remembered). Noted every 100 names in
/// `<label>-typed-memory.json`.
#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_typed_memory() {
    let mut search = Search::open("search-popular", Options::default(), true);
    search.search("");
    search.ui.set_browse_query("".into());
    let mut points = Vec::new();
    let mut note = |search: &Search, names: usize| {
        // SAFETY: gives freed memory back, so what stays is what is held
        unsafe { libc::malloc_trim(0) };
        let point = serde_json::json!({
            "names": names,
            "rss_kb": resident_kb(),
            "heap_kb": heap_kb(),
            "rows": search.rows(),
        });
        println!("{point}");
        points.push(point);
    };
    // Warm: the first lists and logos bring their own buffers
    for n in 0..20 {
        search.ui.set_browse_query("".into());
        search.type_slowly(&format!("warm{n}"), Duration::from_millis(5));
        let first = format!("warm{n} 1");
        search.frames_until("the list", |ui| {
            let shown = ui.get_search_results().row_data(0);
            !ui.get_search_loading() && shown.is_some_and(|row| row.name == first.as_str())
        });
    }
    note(&search, 0);
    for n in 1..=600usize {
        search.ui.set_browse_query("".into());
        // The filters' list in between, as when the field is emptied
        search.type_slowly(&format!("name{n}"), Duration::from_millis(5));
        let first = format!("name{n} 1");
        search.frames_until("the list", |ui| {
            let shown = ui.get_search_results().row_data(0);
            !ui.get_search_loading() && shown.is_some_and(|row| row.name == first.as_str())
        });
        if n % 3 == 0 {
            search.logos_shown();
        }
        search
            .directory
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        search
            .directory
            .lists
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if n % 100 == 0 {
            note(&search, n);
        }
    }
    std::fs::write(
        out_file("typed-memory"),
        serde_json::to_string_pretty(&points).expect("JSON"),
    )
    .expect("the file");
}

/// The dialog used for `UX2R_SOAK_MIN` minutes of the wall clock (60 when
/// not set): searches, paging, scrolling, the filter lists, closing and
/// opening again, around and around. Memory is noted every minute in
/// `<label>-soak.json`.
#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_soak() {
    let minutes: u64 = std::env::var("UX2R_SOAK_MIN")
        .ok()
        .and_then(|minutes| minutes.parse().ok())
        .unwrap_or(60);
    let mut search = Search::open("search-popular", Options::default(), true);
    search.search("");
    let start = Instant::now();
    let mut points = Vec::new();
    let (mut rounds, mut noted) = (0u64, 0u64);
    while start.elapsed() < Duration::from_secs(60 * minutes) {
        let name = ["jazz", "", "rock", "news", "long"][(rounds % 5) as usize];
        search.search(name);
        search.logos_shown();
        search.scroll_to_rows(100 * (1 + (rounds % 7) as usize));
        for _ in 0..40 {
            search.wheel(300.0);
            search.frame();
        }
        for kind in ["country", "genre"] {
            search.ui.set_filter_kind(kind.into());
            search.ui.invoke_load_filter_entries(kind.into());
            search.ui.set_filter_entries_text("ge".into());
            search.ui.invoke_filter_filter_entries("ge".into());
            search.frame();
        }
        search.close();
        search.frames_for(Duration::from_millis(200));
        search.reopen();
        // The test directory's own log is not the app's memory
        search
            .directory
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        rounds += 1;
        let minute = start.elapsed().as_secs() / 60;
        if minute > noted {
            noted = minute;
            let point = serde_json::json!({
                "minute": minute,
                "rounds": rounds,
                "rss_kb": resident_kb(),
                "heap_kb": heap_kb(),
                "rows": search.rows(),
            });
            println!("{point}");
            points.push(point);
            let _ = std::fs::write(
                out_file("soak"),
                serde_json::to_string_pretty(&points).expect("JSON"),
            );
        }
    }
}

/// Where the next pages of a scrolled list come from
#[derive(Clone, Copy, Debug)]
enum Source {
    /// The disk cache, fresh: no request
    Fresh,
    /// The disk cache, past its time: each page is asked about with its
    /// ETag and is a 304
    Stale,
    /// Nothing cached: each page comes from the directory
    Cold,
    /// Nothing cached, and a slow link: each page takes [`SLOW`]
    Slow,
}

/// A slow link's time to answer (Wi-Fi far from the router, a phone's
/// hotspot)
const SLOW: Duration = Duration::from_millis(300);

struct ScrollSetup {
    name: &'static str,
    size: (f32, f32),
    touch: bool,
    keep_buffer: bool,
    source: Source,
    /// How fast the wheel turns, in pixels a second (0: swipes)
    speed: f32,
    /// The list is a name typed (a short first page), scrolled at once
    typed: bool,
}

/// The directory's time to answer a station list, as the live API takes
/// (30 to 75 ms measured, SNAP-1); also for a 304
const LATENCY: Duration = Duration::from_millis(60);

/// The next pages a measured list is scrolled through
const SCROLLED_PAGES: usize = 3;

/// A list's row, in logical pixels (Theme.row-media)
const ROW: f32 = 56.0;

/// Scroll Search Stations' list down at a steady speed in real time, as a
/// hand on the wheel does, through [`SCROLLED_PAGES`] next pages: when
/// each page was asked for, how far from the end, each step until it was
/// on screen, and how long the list stood still at its end.
///
/// ```sh
/// UX2R_OUT=<folder> UX2R_LABEL=before cargo test --release -p radiotrope-app \
///     --bin radiotrope measure_scroll -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_scroll() {
    let mut runs = Vec::new();
    for (name, size, touch, keep_buffer) in [
        ("desktop 800x600", (800.0, 600.0), false, false),
        ("kiosk 800x480 touch", (800.0, 480.0), true, true),
    ] {
        let mut runs_of = Vec::new();
        for source in [Source::Fresh, Source::Stale, Source::Cold, Source::Slow] {
            // 0: a swipe every half second, the list flung (a touchpad
            // or a finger)
            // 20000: a wheel that spins freely
            for speed in [2000.0, 5000.0, 20000.0, 0.0] {
                runs_of.push((source, speed, false));
            }
        }
        // A name typed, its 20 rows scrolled as soon as they show
        for source in [Source::Fresh, Source::Cold] {
            runs_of.push((source, 2000.0, true));
        }
        for (source, speed, typed) in runs_of {
            {
                let setup = ScrollSetup {
                    name,
                    size,
                    touch,
                    keep_buffer,
                    source,
                    speed,
                    typed,
                };
                // Each on a thread of its own: Slint's platform is the thread's
                let run = std::thread::spawn(move || scroll_timeline(&setup))
                    .join()
                    .expect("the run finished");
                println!("{}", serde_json::to_string(&run).expect("JSON"));
                runs.push(run);
            }
        }
    }
    let file = out_file("scroll");
    std::fs::write(&file, serde_json::to_string_pretty(&runs).expect("JSON")).expect("the file");
    println!("wrote {}", file.display());
}

/// Set every file of the response cache past its time
fn make_old(cache: &radiotrope_app::network::ApiCache) {
    let old = std::time::SystemTime::now() - Duration::from_secs(25 * 3600);
    for entry in std::fs::read_dir(cache.dir()).expect("the cache").flatten() {
        let _ = std::fs::File::options()
            .write(true)
            .open(entry.path())
            .and_then(|file| file.set_modified(old));
    }
}

fn scroll_timeline(setup: &ScrollSetup) -> serde_json::Value {
    use crate::browse_ui::TIMELINE;
    let options = Options {
        size: Size::Exact(setup.size.0, setup.size.1),
        touch: setup.touch,
        ..Options::default()
    };
    let mut search = Search::open("search-popular", options, setup.keep_buffer);
    let latency = if matches!(setup.source, Source::Slow) {
        SLOW
    } else {
        LATENCY
    };
    search.directory.delay("/v1/stations", latency);
    let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
        .expect("a cache folder");
    let base = search.directory.base.clone();
    let provider =
        || RadiotropeProvider::with_base_url_and_cache(&base, cache.clone()).expect("a directory");
    // The pages seen before, in the disk cache
    let name = if setup.typed { "Station" } else { "" };
    if matches!(setup.source, Source::Fresh | Source::Stale) {
        crate::browse_ui::use_directory(provider());
        if setup.typed {
            search
                .ui
                .invoke_search_typed(name.into(), "".into(), "".into(), "popular".into());
            search.frames_until("the first page", |ui| !ui.get_search_loading());
        } else {
            search.search(name);
        }
        for _ in 0..SCROLLED_PAGES + 1 {
            search.next_page();
        }
    }
    if matches!(setup.source, Source::Stale) {
        make_old(&cache);
    }
    // A new session: the directory client knows no cursors yet
    crate::browse_ui::use_directory(provider());
    let view;
    if setup.typed {
        // Something else on screen first, so the typed name is a new list
        search.search("");
        search.frames_for(Duration::from_millis(400));
        view = (search.ui.get_browse_visible_count() - 4).max(1) as f32 * ROW;
        search
            .ui
            .invoke_search_typed(name.into(), "".into(), "".into(), "popular".into());
        search.frames_until("the first page", |ui| !ui.get_search_loading());
    } else {
        search.search(name);
        search.logos_shown();
        // A moment to look at the first page
        search.frames_for(Duration::from_millis(400));
        view = (search.ui.get_browse_visible_count() - 4).max(1) as f32 * ROW;
    }
    let first_rows = search.rows();

    crate::context::lock(&TIMELINE).clear();
    let mut frames: Vec<(Instant, f32, usize, bool, Frame, f32)> = Vec::new();
    // The scroll bar's thumb after each frame: where it is and how tall
    let mut thumbs: Vec<(f32, f32)> = Vec::new();
    let mut fling = Fling::default();
    // How far the wheel has asked the list to go
    let mut wheeled = 0.0_f32;
    let first_y = -search.ui.get_browse_scroll();
    let clock = search.time.get();
    let start = Instant::now();
    let target = first_rows + 100 * SCROLLED_PAGES;
    let deadline = start + Duration::from_secs(60);
    let mut last = start;
    let mut triggers = Vec::new();
    let mut was_loading = false;
    loop {
        let now = Instant::now();
        assert!(now < deadline, "the list never scrolled through");
        // The wheel turns by what this frame's time covers
        if setup.speed > 0.0 {
            let turn = setup.speed * (now - last).as_secs_f32();
            search.wheel(-turn);
            wheeled += turn;
        } else {
            fling.step(&search.ui, now - start);
        }
        last = now;
        // The window's clock follows the wall clock (frame() adds 16 ms)
        search
            .time
            .set(clock + start.elapsed().saturating_sub(Duration::from_millis(16)));
        let frame = search.frame();
        let y = -search.ui.get_browse_scroll();
        let loading = search.ui.get_search_loading_more();
        if loading && !was_loading {
            let below = search.rows() as f32 - (y + view) / ROW;
            triggers.push(serde_json::json!({
                "at_row": search.rows(),
                "rows_below_view": (below * 10.0).round() / 10.0,
                "ms_to_the_end_at_this_speed": (setup.speed > 0.0).then(|| ms(
                    Duration::from_secs_f32((below * ROW / setup.speed).max(0.0))
                )),
            }));
        }
        was_loading = loading;
        // What the wheel asked for and the list didn't go (it is behind
        // by a wheel animation's worth, and by what its end swallowed)
        let behind = first_y + wheeled - y;
        frames.push((Instant::now(), y, search.rows(), loading, frame, behind));
        thumbs.push((
            search.ui.get_browse_thumb_y(),
            search.ui.get_browse_thumb_height(),
        ));
        if search.rows() >= target && !loading && y + view > (target as f32 - 10.0) * ROW {
            break;
        }
        // Until the next frame: what the other threads hand over comes in
        let next = now + Duration::from_micros(16_667);
        while let Some(wait) = next.checked_duration_since(Instant::now()) {
            if search.jobs.run_next(wait).is_none() {
                break;
            }
        }
    }

    // Each page's steps, from the moment the list asked for it
    let timeline = crate::context::lock(&TIMELINE).clone();
    let at = |what: &str, offset: usize| {
        timeline
            .iter()
            .find(|(_, step, of)| *step == what && *of == offset)
            .map(|(at, ..)| *at)
    };
    let mut pages = Vec::new();
    let mut stalls = Vec::new();
    for page in 0..SCROLLED_PAGES {
        let offset = first_rows + page * 100;
        let Some(asked) = at("asked", offset) else {
            continue;
        };
        let step = |from: Option<Instant>, to: Option<Instant>| match (from, to) {
            (Some(from), Some(to)) => ms(to.saturating_duration_since(from)).into(),
            _ => serde_json::Value::Null,
        };
        let (taken, mut paced, mut fetched, shown) = (
            at("taken", offset),
            at("paced", offset),
            at("fetched", offset),
            at("shown", offset),
        );
        // Served from the disk cache with no request: not paced
        let cached = at("cached", offset);
        if cached.is_some() {
            (paced, fetched) = (taken, cached);
        }
        // The first frame drawn after the rows came
        let drawn =
            shown.and_then(|shown| frames.iter().find(|(t, ..)| *t >= shown).map(|(t, ..)| *t));
        // The list stood still at its end (the wheel turned, the rows did
        // not move) while this page was on its way
        let mut still = Duration::ZERO;
        for pair in frames.windows(2) {
            let ((t0, y0, ..), (t1, y1, rows, ..)) = (&pair[0], &pair[1]);
            if *t1 > asked && *rows <= offset && (y1 - y0).abs() < 0.5 {
                still += *t1 - *t0;
            }
        }
        stalls.push(still);
        // Scroll the end swallowed: how much further behind the list is
        // after the page than before it was asked for, in time at this speed
        let behind_at = |t: Instant| {
            frames
                .iter()
                .rev()
                .find(|f| f.0 <= t)
                .or(frames.first())
                .map(|f| f.5)
                .unwrap_or(0.0)
        };
        let lost = drawn.filter(|_| setup.speed > 0.0).map(|drawn| {
            let after = behind_at(drawn + Duration::from_millis(150));
            (after - behind_at(asked)).max(0.0)
        });
        pages.push(serde_json::json!({
            "offset": offset,
            "cache_only": cached.is_some(),
            "queue_ms": step(Some(asked), taken),
            "pace_wait_ms": step(taken, paced),
            "fetch_ms": step(paced, fetched),
            "to_window_and_shown_ms": step(fetched, shown),
            "drawn_ms": step(shown, drawn),
            "asked_to_on_screen_ms": step(Some(asked), drawn),
            "list_stood_still_ms": ms(still),
            "scroll_lost_px": lost.map(|px| (px * 10.0).round() / 10.0),
            "scroll_lost_ms": lost.map(|px| ms(Duration::from_secs_f32(px / setup.speed))),
        }));
    }
    // The frame each page came in: the thumb before and after it, and how
    // far the list went in that frame and in the one before
    let mut thumb_landings = Vec::new();
    for at in 1..frames.len() {
        if frames[at].2 > frames[at - 1].2 {
            let step = |at: usize| frames[at].1 - frames[at.saturating_sub(1)].1;
            thumb_landings.push(serde_json::json!({
                "rows": [frames[at - 1].2, frames[at].2],
                "thumb_y": [thumbs[at - 1].0, thumbs[at].0],
                "thumb_height": [thumbs[at - 1].1, thumbs[at].1],
                "list_moved_px": [step(at - 1), step(at)],
                "frame_ms": ms(frames[at].4.total()),
            }));
        }
    }
    // The furthest the thumb went back up in one frame, the list going down
    let thumb_back = (1..frames.len())
        .filter(|at| frames[*at].1 >= frames[*at - 1].1)
        .map(|at| thumbs[at - 1].0 - thumbs[at].0)
        .fold(0.0_f32, f32::max);
    // The most the thumb's height changed in one frame
    let thumb_resized = thumbs
        .windows(2)
        .map(|pair| (pair[1].1 - pair[0].1).abs())
        .fold(0.0_f32, f32::max);
    let landing: Vec<Duration> = frames
        .windows(2)
        .filter(|pair| pair[1].2 > pair[0].2)
        .map(|pair| pair[1].4.total())
        .collect();
    serde_json::json!({
        "setup": setup.name,
        "drawing": if setup.keep_buffer { "what changed" } else { "whole frame" },
        "source": format!("{:?}", setup.source),
        "typed": setup.typed,
        "latency_ms": ms(latency),
        "speed_px_s": setup.speed,
        "view_px": view,
        "triggers": triggers,
        "pages": pages,
        "stood_still_ms_total": ms(stalls.iter().sum()),
        "flings": fling_travels(&frames, &fling.starts),
        "thumb_landings": thumb_landings,
        "thumb_back_px_max": (thumb_back * 10.0).round() / 10.0,
        "thumb_resized_px_max": (thumb_resized * 10.0).round() / 10.0,
        "frames": spread(&totals(&frames.iter().map(|f| f.4).collect::<Vec<_>>())),
        "landing_frame": spread(&landing),
    })
}

/// A swipe up the list every half second: pressed, dragged 3 frames at
/// about 4000 px a second, let go, and the list goes on by itself
#[derive(Default)]
struct Fling {
    /// When each swipe was let go
    starts: Vec<Duration>,
    /// The frame of the swipe going on, if one is
    at: Option<usize>,
}

impl Fling {
    fn step(&mut self, ui: &App, since: Duration) {
        let size = ui.window().size().to_logical(ui.window().scale_factor());
        let x = size.width * 0.6;
        let top = size.height * 0.85;
        let swipe = Duration::from_millis(500) * (self.starts.len() as u32 + 1);
        let position = |frame: usize| slint::LogicalPosition::new(x, top - 66.0 * frame as f32);
        match self.at {
            None if since >= swipe => {
                ui.window().dispatch_event(WindowEvent::PointerMoved {
                    position: position(0),
                });
                ui.window().dispatch_event(WindowEvent::PointerPressed {
                    position: position(0),
                    button: slint::platform::PointerEventButton::Left,
                });
                self.at = Some(1);
            }
            Some(frame) if frame <= 3 => {
                ui.window().dispatch_event(WindowEvent::PointerMoved {
                    position: position(frame),
                });
                self.at = Some(frame + 1);
            }
            Some(frame) => {
                ui.window().dispatch_event(WindowEvent::PointerReleased {
                    position: position(frame - 1),
                    button: slint::platform::PointerEventButton::Left,
                });
                self.starts.push(since);
                self.at = None;
            }
            None => {}
        }
    }
}

/// How far each swipe took the list (from one let-go to the next), and
/// whether a page was on its way then: a swipe that met the end of the
/// list stops there
fn fling_travels(
    frames: &[(Instant, f32, usize, bool, Frame, f32)],
    starts: &[Duration],
) -> serde_json::Value {
    let Some(first) = frames.first().map(|f| f.0) else {
        return serde_json::Value::Null;
    };
    let y_at = |since: Duration| {
        frames
            .iter()
            .rev()
            .find(|f| f.0 - first <= since)
            .map(|f| (f.1, f.3, f.2))
            .unwrap_or((0.0, false, 0))
    };
    let mut travels = Vec::new();
    for pair in starts.windows(2) {
        let (from, _, rows_from) = y_at(pair[0]);
        let (to, _, rows_to) = y_at(pair[1]);
        // A page was asked for and not yet there at some point of it
        let waited = frames.iter().any(|f| {
            let at = f.0 - first;
            at >= pair[0] && at < pair[1] && f.3
        });
        travels.push(serde_json::json!({
            "px": (to - from).round(),
            "page_on_its_way": waited,
            "rows": [rows_from, rows_to],
        }));
    }
    travels.into()
}

/// The most memory the process ever had resident (VmHWM), in kB
fn resident_peak_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// Bytes of the files in `folder`
fn folder_kb(folder: &std::path::Path) -> u64 {
    std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.metadata().ok())
                .map(|meta| meta.len())
                .sum::<u64>()
        })
        .unwrap_or(0)
        / 1024
}

impl Search {
    /// The window on a directory of `stations` that pages by offset or
    /// not, with a response cache on disk and the directory's own
    /// `Cache-Control`
    fn open_measured(
        stations: usize,
        by_offset: bool,
    ) -> (Self, radiotrope_app::network::ApiCache) {
        let search = Search::open("search-popular", Options::default(), false);
        search.directory.stations.store(stations, Ordering::Relaxed);
        search.edge(|edge| {
            edge.by_offset = by_offset;
            edge.headers = "Cache-Control: public, max-age=60\r\nVary: accept-encoding".into();
        });
        let cache = radiotrope_app::network::ApiCache::with_dir(search.folder.join("api"))
            .expect("a cache folder");
        search.new_session(&cache);
        (search, cache)
    }

    /// As the app started again: what the disk cache has stays, what the
    /// directory client remembered (cursors, freshness) is gone
    fn new_session(&self, cache: &radiotrope_app::network::ApiCache) {
        crate::browse_ui::use_directory(
            RadiotropeProvider::with_base_url_and_cache(&self.directory.base, cache.clone())
                .expect("a directory"),
        );
    }

    /// Scroll the full-size list down to `row` as a wheel does (under the
    /// speed that waits to settle), and wait for its page
    fn scroll_slowly_to(&mut self, row: usize) {
        let mut at = self.ui.get_browse_visible_first().max(0) as usize;
        while at < row {
            at = (at + 3).min(row);
            self.jobs.run_next(Duration::ZERO);
            self.scroll_to_row(at);
        }
        self.until_row(row);
    }
}

/// Memory of the full-size list over long sessions, on a directory of
/// 12,216 and of 120,000 stations, against the list that grows (paged to
/// its end), in one process:
///
/// ```sh
/// UX2R_OUT=<folder> UX2R_LABEL=virt cargo test --release -p radiotrope-app \
///     --bin radiotrope measure_virtual_memory -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_virtual_memory() {
    let mut all = Vec::new();
    for (stations, by_offset, rounds) in [
        (12_216, true, 10),
        (120_000, true, 5),
        (1_200_000, true, 0),
        (12_216, false, 0),
    ] {
        let points = std::thread::spawn(move || virtual_memory_run(stations, by_offset, rounds))
            .join()
            .expect("the run");
        all.push(serde_json::json!({
            "stations": stations,
            "full_size": by_offset,
            "points": points,
        }));
    }
    std::fs::write(
        out_file("virtual-memory"),
        serde_json::to_string_pretty(&all).unwrap_or_default(),
    )
    .expect("the results are written");
}

fn virtual_memory_run(stations: usize, by_offset: bool, rounds: usize) -> Vec<serde_json::Value> {
    let mut points: Vec<serde_json::Value> = Vec::new();
    let (mut search, cache) = Search::open_measured(stations, by_offset);
    let mut mark = |what: &str, search: &Search| {
        let (rss, heap) = (resident_kb(), heap_kb());
        crate::row_logos::return_freed_memory();
        let virtual_list = search.ui.get_browse_virtual();
        let point = serde_json::json!({
            "at": what,
            "stations": stations,
            "full_size": by_offset,
            "heap_kb": heap,
            "rss_kb": rss,
            "rss_trimmed_kb": resident_kb(),
            "rss_peak_kb": resident_peak_kb(),
            "rows": search.rows(),
            "pages_held": if virtual_list { search.pages_held() } else { 0 },
            "logos_held": if virtual_list { search.holds().1 } else { search.logos_held() },
            "requests_held": format!("{:?}", crate::browse_ui::worker_holds()),
            "disk_cache_kb": folder_kb(cache.dir()),
            "lists_asked": search.lists_asked(),
        });
        println!("{point}");
        points.push(point);
    };
    search.close();
    search.ui.set_search_results(ModelRc::default());
    search.ui.set_browse_logos(ModelRc::default());
    for _ in 0..30 {
        search.frame();
    }
    mark("window, dialog never opened", &search);
    search.reopen();
    search.search("");
    search.logos_shown();
    mark("dialog open, first page, logos on screen", &search);

    if !by_offset {
        // The list that grows, read to its end
        for rows in [1000, 2500, stations] {
            search.scroll_to_rows(rows);
            search.logos_shown();
            mark(&format!("paged through {rows} rows"), &search);
        }
        search.close();
        for _ in 0..30 {
            search.frame();
        }
        mark("dialog closed", &search);
        return points;
    }
    if rounds == 0 {
        // Only how much a list this long costs to have: its end, then closed
        search.scroll_to_row(stations - 9);
        search.until_row(stations - 1);
        search.logos_shown();
        mark("at the list's end", &search);
        search.close();
        for _ in 0..30 {
            search.frame();
        }
        mark("dialog closed", &search);
        return points;
    }
    // A page landing with the pages already at their most
    for stop in 1..=9 {
        search.scroll_to_row(stop * 300);
        search.until_row(stop * 300);
    }
    search.logos_shown();
    let before = heap_kb();
    search.scroll_to_row(5000);
    search.until_row(5000);
    let landed = heap_kb();
    search.logos_shown();
    mark(
        &format!(
            "8 pages held; one more page landed: heap {before} -> {landed} kB, with its logos {}",
            heap_kb()
        ),
        &search,
    );
    for round in 1..=rounds {
        search.session_round(round);
        search.logos_shown();
        // What the tests themselves keep of the round is not the app's:
        // the steps noted for the measurements, the requests the test
        // directory saw
        let noted = {
            let mut timeline = crate::context::lock(&crate::browse_ui::TIMELINE);
            let noted = timeline.len();
            *timeline = Vec::new();
            noted
        };
        let seen = {
            let mut lists = search
                .directory
                .lists
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let seen = lists.len();
            *lists = Vec::new();
            seen
        };
        mark(
            &format!("session round {round}, dialog open ({noted} steps noted, {seen} lists seen by the tests)"),
            &search,
        );
    }
    search.close();
    for _ in 0..30 {
        search.frame();
    }
    mark("dialog closed after the rounds", &search);
    for round in 1..=50 {
        search.reopen();
        search.scroll_to_row(250);
        search.until_row(250);
        search.close();
        for _ in 0..10 {
            search.frame();
        }
        if round % 25 == 0 {
            mark(
                &format!("opened, scrolled and closed {round} times"),
                &search,
            );
        }
    }
    points
}

/// Requests and bytes of the same sessions on the full-size list and on
/// the list that grows (12,216 stations, a disk cache, `max-age=60`):
///
/// ```sh
/// cargo test --release -p radiotrope-app --bin radiotrope \
///     measure_virtual_requests -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_virtual_requests() {
    let mut all = Vec::new();
    for by_offset in [true, false] {
        let rows = std::thread::spawn(move || virtual_requests_run(by_offset))
            .join()
            .expect("the run");
        all.push(serde_json::json!({ "full_size": by_offset, "sessions": rows }));
    }
    std::fs::write(
        out_file("virtual-requests"),
        serde_json::to_string_pretty(&all).unwrap_or_default(),
    )
    .expect("the results are written");
}

fn virtual_requests_run(by_offset: bool) -> Vec<serde_json::Value> {
    let (mut search, cache) = Search::open_measured(12_216, by_offset);
    let mut rows = Vec::new();
    let counts = |search: &Search| {
        (
            search.lists_asked(),
            search.directory.list_bytes.load(Ordering::Relaxed),
            search.directory.not_modified.load(Ordering::Relaxed),
        )
    };
    let mut session = |what: &str, search: &mut Search, run: &mut dyn FnMut(&mut Search)| {
        let before = counts(search);
        let since = Instant::now();
        run(search);
        search.frames_for(Duration::from_millis(400));
        let after = counts(search);
        let asked: Vec<String> = search
            .directory
            .lists_since(since)
            .into_iter()
            .map(|(_, target)| target.replace("/v1/stations?", ""))
            .collect();
        let row = serde_json::json!({
            "asked": if asked.len() <= 12 { asked } else { Vec::new() },
            "session": what,
            "full_size": by_offset,
            "requests": after.0 - before.0,
            "of_them_304": after.2 - before.2,
            "body_kb": (after.1 - before.1) / 1024,
        });
        println!("{row}");
        rows.push(row);
    };
    let through = |search: &mut Search, rows: usize| {
        if search.ui.get_browse_virtual() {
            search.scroll_slowly_to(rows - 10);
        } else {
            search.scroll_to_rows(rows);
        }
    };
    session(
        "first visit: open, wheel through 1000 rows",
        &mut search,
        &mut |s| {
            s.search("");
            through(s, 1000);
        },
    );
    session(
        "closed and opened again within the minute",
        &mut search,
        &mut |s| {
            s.close();
            s.reopen();
        },
    );
    session(
        "app started again, same snapshot: the same 1000 rows",
        &mut search,
        &mut |s| {
            s.close();
            s.new_session(&cache);
            s.reopen();
            s.search("");
            through(s, 1000);
        },
    );
    session(
        "started again, newer snapshot, rows unchanged: the same 1000 rows",
        &mut search,
        &mut |s| {
            s.close();
            s.new_session(&cache);
            s.edge(|edge| edge.snapshot = 2);
            s.reopen();
            s.search("");
            through(s, 1000);
        },
    );
    session(
        "started again, newer snapshot, every row changed: the same 1000 rows",
        &mut search,
        &mut |s| {
            s.close();
            s.new_session(&cache);
            s.edge(|edge| {
                edge.snapshot = 3;
                edge.renamed = "-new".into();
            });
            s.reopen();
            s.search("");
            through(s, 1000);
        },
    );
    let shows_new = search.row(500).name.contains("-new");
    println!(
        "{}",
        serde_json::json!({"full_size": by_offset, "row_500_is_the_new_one": shows_new})
    );
    session("a name typed (one search of 20)", &mut search, &mut |s| {
        s.ui.invoke_search_typed("jazz".into(), "".into(), "".into(), "popular".into());
        s.frames_until("the typed list", |ui| !ui.get_search_loading());
    });
    session(
        "the default list again, then to its end",
        &mut search,
        &mut |s| {
            s.search("");
            if s.ui.get_browse_virtual() {
                s.scroll_to_row(12_216 - 9);
                s.until_row(12_215);
            } else {
                s.scroll_to_rows(12_216);
            }
        },
    );
    rows
}

/// A few pages of the live directory through the directory client, with a
/// response cache of its own: what each costs in memory and on the wire's
/// far side, and what the cache headers make of a second ask (12 requests
/// at most, a generic client):
///
/// ```sh
/// cargo test --release -p radiotrope-app --bin radiotrope measure_live_pages -- --ignored --nocapture
/// ```
#[test]
#[ignore = "asks the live directory"]
fn measure_live_pages() {
    use radiotrope_app::providers::types::StationFilter;
    use radiotrope_app::providers::PageAsk;
    let folder = std::env::temp_dir().join(format!("radiotrope_live_pages_{}", std::process::id()));
    let cache = radiotrope_app::network::ApiCache::with_dir(folder.clone()).expect("a folder");
    let provider = RadiotropeProvider::with_base_url_and_cache(
        radiotrope_app::config::providers::RADIOTROPE_API_URL,
        cache.clone(),
    )
    .expect("a directory");
    let filter = StationFilter::default();
    let first = provider
        .station_page(&filter, 0, 100, PageAsk::Network)
        .expect("the first page");
    let total = first.total.expect("a total");
    println!(
        "total {total}, snapshot {:?}, by offset {}, fresh for {:?}",
        first.snapshot, first.by_offset, first.fresh_for
    );
    let heap_before = heap_kb();
    let mut held = vec![first];
    let last = (total - 1) / 100 * 100;
    for offset in [100, 2500, 5000, 7500, 10000, last - 100, last] {
        let started = Instant::now();
        let page = provider
            .station_page(&filter, offset, 100, PageAsk::Network)
            .expect("a page");
        println!(
            "offset {offset}: {} rows ({} without a stream), {:?}, snapshot {:?}, fresh for {:?}, {} ms",
            page.rows.len(),
            page.rows.iter().filter(|row| row.is_none()).count(),
            page.source,
            page.snapshot,
            page.fresh_for,
            ms(started.elapsed())
        );
        assert!(page.by_offset);
        held.push(page);
        std::thread::sleep(Duration::from_millis(250));
    }
    println!(
        "8 pages held: {} kB of heap; on disk {} kB",
        heap_kb().saturating_sub(heap_before),
        folder_kb(cache.dir())
    );
    // Asked again within max-age: from the cache, nothing sent
    for offset in [0, 5000, last] {
        let started = Instant::now();
        let again = provider
            .station_page(&filter, offset, 100, PageAsk::Network)
            .expect("the page again");
        println!(
            "offset {offset} again: {:?}, fresh for {:?}, {} ms",
            again.source,
            again.fresh_for,
            ms(started.elapsed())
        );
    }
    // As after a restart (nothing remembered of max-age): asked about, a 304
    let restarted = RadiotropeProvider::with_base_url_and_cache(
        radiotrope_app::config::providers::RADIOTROPE_API_URL,
        cache.clone(),
    )
    .expect("a directory");
    for offset in [0, 5000] {
        let started = Instant::now();
        let checked = restarted
            .station_page(&filter, offset, 100, PageAsk::Network)
            .expect("the page checked");
        println!(
            "offset {offset} after a restart: {:?}, snapshot {:?}, {} ms",
            checked.source,
            checked.snapshot,
            ms(started.elapsed())
        );
    }
    let _ = std::fs::remove_dir_all(folder);
}

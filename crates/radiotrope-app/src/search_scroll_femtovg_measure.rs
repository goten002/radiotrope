//! A next page of Search Stations landing while the list is scrolled,
//! drawn by FemtoVG (the desktop app's renderer) with no screen: what a
//! frame costs as the list scrolls, and the frame that adds the page. Not
//! run with the tests (SNAP-1):
//!
//! ```sh
//! UX2R_OUT=<folder> UX2R_LABEL=before cargo test --release -p radiotrope-app \
//!     --bin radiotrope measure_next_page_femtovg -- --ignored --nocapture
//! ```
//!
//! Each frame is a whole snapshot (drawn, then read back from the GPU), so
//! the numbers are higher than a screen's; the difference between a
//! scrolled frame and a landing one is what the page costs.

use std::time::Instant;

use super::*;
use crate::headless_femtovg::{self, FemtoPlatform};

fn rows(from: usize, count: usize) -> Vec<BrowseStation> {
    (from..from + count)
        .map(|i| BrowseStation {
            name: format!("Station {}", i + 1).into(),
            url: format!("https://stream{i}.example/live.mp3").into(),
            country: "GB".into(),
            genres: "Blues, Jazz, Soul".into(),
            codec: "MP3".into(),
            bitrate: 128,
            provider_id: format!("st_{i:013}").into(),
            ..Default::default()
        })
        .collect()
}

fn ms(time: Duration) -> f64 {
    (time.as_secs_f64() * 1e5).round() / 100.0
}

fn middle(times: &mut [Duration]) -> f64 {
    times.sort();
    ms(times[times.len() / 2])
}

#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_next_page_femtovg() {
    if let Err(error) = headless_femtovg::available() {
        eprintln!("skipped: no FemtoVG without a display ({error})");
        return;
    }
    let platform = FemtoPlatform::default();
    let made = platform.window.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let shot = SHOTS
        .iter()
        .find(|candidate| candidate.name == "search-popular")
        .expect("the shot exists");
    let options = Options {
        size: Size::Exact(800.0, 600.0),
        ..Options::default()
    };
    let staged = stage(&made, shot, "dark", &options).expect("the window opens");
    let (ui, window) = (staged.ui, staged.window);
    let results = Rc::new(VecModel::from(rows(0, 100)));
    let logos = Rc::new(VecModel::from(vec![slint::Image::default(); 100]));
    ui.set_search_results(ModelRc::from(results.clone()));
    ui.set_browse_logos(ModelRc::from(logos.clone()));
    ui.set_has_more(true);
    ui.set_search_loading(false);
    let frame = || {
        let start = Instant::now();
        window.snapshot().expect("FemtoVG draws");
        start.elapsed()
    };
    for _ in 0..10 {
        frame();
    }
    let mut y = 0.0_f32;
    let mut scrolled = Vec::new();
    let mut landing = Vec::new();
    for page in 1..=10 {
        // Down the page, 33 px a frame (2000 px a second)
        let end = (page * 100) as f32 * 56.0 - 1200.0;
        while y < end {
            y += 33.0;
            ui.set_browse_scroll(-y);
            scrolled.push(frame());
        }
        // The next page comes
        let start = Instant::now();
        results.extend_from_slice(&rows(page * 100, 100));
        logos.extend_from_slice(&vec![slint::Image::default(); 100]);
        y += 33.0;
        ui.set_browse_scroll(-y);
        window.snapshot().expect("FemtoVG draws");
        landing.push(start.elapsed());
    }
    let out = serde_json::json!({
        "renderer": "FemtoVG (snapshot: drawn and read back)",
        "size": "800x600",
        "scroll_frame_p50_ms": middle(&mut scrolled),
        "scroll_frame_max_ms": ms(scrolled.iter().copied().max().unwrap_or_default()),
        "landing_frame_p50_ms": middle(&mut landing),
        "landing_frame_max_ms": ms(landing.iter().copied().max().unwrap_or_default()),
    });
    println!("{out}");
    let folder = std::env::var("UX2R_OUT").unwrap_or_else(|_| ".".into());
    let label = std::env::var("UX2R_LABEL").unwrap_or_else(|_| "run".into());
    let _ = std::fs::create_dir_all(&folder);
    let file = std::path::Path::new(&folder).join(format!("{label}-femtovg.json"));
    std::fs::write(&file, serde_json::to_string_pretty(&out).expect("JSON")).expect("the file");
}

/// The same for the full-size list (VIRT): a list of 12,216 rows with
/// only some pages held, scrolled over placeholders and rows, pages landing
/// in view, and a jump to the end
#[test]
#[ignore = "a measurement: see the top of this file"]
fn measure_virtual_femtovg() {
    use crate::search_pages::{Came, PageLogos, Pages, StationPages, PAGE};
    if let Err(error) = headless_femtovg::available() {
        eprintln!("skipped: no FemtoVG without a display ({error})");
        return;
    }
    let platform = FemtoPlatform::default();
    let made = platform.window.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let shot = SHOTS
        .iter()
        .find(|candidate| candidate.name == "search-popular")
        .expect("the shot exists");
    let options = Options {
        size: Size::Exact(800.0, 600.0),
        ..Options::default()
    };
    let staged = stage(&made, shot, "dark", &options).expect("the window opens");
    let (ui, window) = (staged.ui, staged.window);
    let total = 12216;
    let pages = Rc::new(StationPages::new(Pages::new(total)));
    let now = Duration::ZERO;
    pages.land(
        0,
        PAGE,
        rows(0, PAGE),
        Some(1),
        Some(total),
        Came::Network,
        now,
    );
    ui.set_browse_virtual(true);
    ui.set_search_results(ModelRc::from(pages.clone()));
    ui.set_browse_logos(ModelRc::new(PageLogos::new(total)));
    ui.set_has_more(false);
    ui.set_search_total(total as i32);
    ui.set_search_loading(false);
    let frame = || {
        let start = Instant::now();
        window.snapshot().expect("FemtoVG draws");
        start.elapsed()
    };
    for _ in 0..10 {
        frame();
    }
    let mut y = 0.0_f32;
    let (mut over_rows, mut over_placeholders, mut landing) = (Vec::new(), Vec::new(), Vec::new());
    for page in 1..=10 {
        // Down through the page held, then into the next (placeholders)
        let end = (page * PAGE) as f32 * 56.0;
        while y < end + 600.0 {
            y += 33.0;
            ui.set_browse_scroll(-y);
            if y < end - 600.0 {
                over_rows.push(frame());
            } else if y > end {
                over_placeholders.push(frame());
            } else {
                frame();
            }
        }
        // Its page lands under the view
        let start = Instant::now();
        pages.land(
            page,
            PAGE,
            rows(page * PAGE, PAGE),
            Some(1),
            Some(total),
            Came::Network,
            now,
        );
        window.snapshot().expect("FemtoVG draws");
        landing.push(start.elapsed());
    }
    // Straight to the end: one frame over placeholders
    let start = Instant::now();
    ui.set_browse_scroll(-(total as f32 * 56.0 + 8.0 - 500.0));
    window.snapshot().expect("FemtoVG draws");
    let jump = start.elapsed();
    let out = serde_json::json!({
        "renderer": "FemtoVG (snapshot: drawn and read back)",
        "size": "800x600",
        "rows": total,
        "scroll_over_rows_p50_ms": middle(&mut over_rows),
        "scroll_over_rows_max_ms": ms(over_rows.iter().copied().max().unwrap_or_default()),
        "scroll_over_placeholders_p50_ms": middle(&mut over_placeholders),
        "landing_frame_p50_ms": middle(&mut landing),
        "landing_frame_max_ms": ms(landing.iter().copied().max().unwrap_or_default()),
        "jump_to_end_frame_ms": ms(jump),
    });
    println!("{out}");
}

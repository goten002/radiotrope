//! FIX-5: Search Stations draws a long list with a few rows that it reuses.
//! The tint of the station that plays must stay on that station's row while
//! the window is resized: in a list scrolled a few rows down it used to show
//! on other rows for a moment, when a taller or shorter list dealt the
//! stations out again among the rows and each row faded from its old
//! background. The same after a long jump of the list, which hands rows to
//! other stations whatever the number of rows.

use super::*;

/// The default accent, which the dark theme draws as it is (the row's rail)
const ACCENT: [u8; 3] = [0xf7, 0x93, 0x1e];
/// A station row's height, and where the playing one is in the list
const ROW: usize = 56;
const PLAYING: usize = 30;
/// How many rows the list is scrolled down by, and so how many rows are in
/// view above the playing one. The stations are dealt out by their place
/// in the list modulo the number of rows, so the first screenful comes out
/// the same whatever that number is: the fault needs a list scrolled
/// further than that.
const SCROLLED: usize = 25;

fn results() -> Vec<BrowseStation> {
    (0..60)
        .map(|index| BrowseStation {
            name: format!("Station {}", index + 1).into(),
            url: format!("https://radio.example/result/{}", index + 1).into(),
            country: "United Kingdom".into(),
            genres: "Jazz".into(),
            logo_url: "".into(),
            provider_id: format!("directory-{}", index + 1).into(),
            streams: Default::default(),
            codec: "MP3".into(),
            bitrate: 128,
            is_favorite: false,
            placeholder: false,
        })
        .collect()
}

/// The window as it is now, as rows of RGB pixels
struct Frame {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Frame {
    fn of(staged: &mut Staged) -> Self {
        let size = staged.window.size();
        if staged.pixels.width() != size.width || staged.pixels.height() != size.height {
            staged.pixels = SharedPixelBuffer::new(size.width, size.height);
        }
        paint(&staged.window, &mut staged.pixels);
        // ROW_REUSE_FRAMES=<folder> keeps every frame looked at, to see
        // what a failure looked like
        if let Some(folder) = std::env::var_os("ROW_REUSE_FRAMES") {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = image::save_buffer(
                Path::new(&folder).join(format!("frame-{number:02}.png")),
                staged.pixels.as_bytes(),
                size.width,
                size.height,
                image::ColorType::Rgb8,
            );
        }
        Self {
            width: size.width as usize,
            height: size.height as usize,
            pixels: staged.pixels.as_bytes().to_vec(),
        }
    }

    fn at(&self, x: usize, y: usize) -> [u8; 3] {
        let start = (y * self.width + x) * 3;
        [
            self.pixels[start],
            self.pixels[start + 1],
            self.pixels[start + 2],
        ]
    }

    /// The rails of the rows marked as current: the left edge and the top
    /// of every upright accent line of a rail's length
    fn rails(&self) -> Vec<(usize, usize)> {
        let mut rails = Vec::new();
        for x in 1..self.width {
            let mut run = 0;
            for y in 0..self.height {
                let lit = self.at(x, y) == ACCENT && self.at(x - 1, y) != ACCENT;
                run = if lit { run + 1 } else { 0 };
                // The rail is the row's height less 8px at either end;
                // the playing bars and the icons are much shorter
                if run == ROW - 24 {
                    rails.push((x, y + 1 - run));
                }
            }
        }
        rails
    }
}

#[test]
fn the_playing_tint_stays_on_its_row_while_the_window_is_resized() {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let options = Options {
        theme: Theme::Dark,
        size: Size::Exact(800.0, 700.0),
        ..Options::default()
    };
    let shot = SHOTS
        .iter()
        .find(|shot| shot.name == "search-results")
        .expect("the shot exists");
    let mut staged = stage(&made, shot, "dark", &options).expect("the screen opens");
    let ui = staged.ui.clone_strong();
    let stations = results();
    ui.set_station_url(stations[PLAYING].url.clone());
    ui.set_is_playing(true);
    ui.set_search_results(ModelRc::from(Rc::new(VecModel::from(stations))));
    ui.set_browse_logos(ModelRc::default());
    let step = |by: u64| {
        slint::platform::update_timers_and_animations();
        time.set(time.get() + Duration::from_millis(by));
        slint::platform::update_timers_and_animations();
    };
    step(350);
    // The wheel, over the list; then the pointer leaves, so no row is hovered
    let over_list = slint::LogicalPosition::new(400.0, 400.0);
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: over_list,
        delta_x: 0.0,
        delta_y: -((SCROLLED * ROW) as f32),
    });
    ui.window().dispatch_event(WindowEvent::PointerExited);
    step(350);

    // At rest: one rail, and the tint beside it. Two rows down, the list's
    // own background.
    let frame = Frame::of(&mut staged);
    let rails = frame.rails();
    assert_eq!(rails.len(), 1, "one row is the playing one: {rails:?}");
    let (x, top) = rails[0];
    // Between the rail and the logo, in the middle of the row
    let beside = x + 6;
    let middle = |row_top: usize| row_top + ROW / 2 - 8;
    let tint = frame.at(beside, middle(top));
    let plain = frame.at(beside, middle(top + 2 * ROW));
    assert_ne!(tint, plain, "the playing row has a tint");

    // Taller and shorter by more than a row each time, so the number of
    // rows the list needs changes; looked at right away and in the middle
    // of what would be a fade
    for height in [760.0, 880.0, 1000.0, 940.0, 820.0, 700.0, 1000.0] {
        staged
            .window
            .set_size(slint::WindowSize::Logical(LogicalSize::new(800.0, height)));
        for moment in ["at once", "40 ms later", "80 ms later"] {
            if moment != "at once" {
                step(40);
            } else {
                slint::platform::update_timers_and_animations();
            }
            let frame = Frame::of(&mut staged);
            let rails = frame.rails();
            assert_eq!(
                rails.len(),
                1,
                "{height}, {moment}: one row is the playing one: {rails:?}"
            );
            let (x, top) = rails[0];
            let beside = x + 6;
            // The rows in view above it and two below: only its own has
            // the tint
            for row in SCROLLED..PLAYING + 3 {
                let row_top = top + row * ROW - PLAYING * ROW;
                let expected = if row == PLAYING { tint } else { plain };
                assert_eq!(
                    frame.at(beside, middle(row_top)),
                    expected,
                    "{height}, {moment}: the background of row {row}"
                );
            }
        }
        step(350);
    }

    // A long jump hands rows to other stations too: a list scrolled by as
    // many rows as there are (whatever that number is: every jump from 10
    // to 24 rows is tried) shows another station in the playing one's row,
    // at the same place on the screen. It must not start with the tint and
    // fade: only the window's size stood still for the checks above.
    staged
        .window
        .set_size(slint::WindowSize::Logical(LogicalSize::new(800.0, 700.0)));
    step(350);
    let frame = Frame::of(&mut staged);
    let rails = frame.rails();
    assert_eq!(rails.len(), 1, "back at the first size: {rails:?}");
    let (x, top) = rails[0];
    let beside = x + 6;
    for jump in 10..=24 {
        let by = (jump * ROW) as f32;
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: over_list,
            delta_x: 0.0,
            delta_y: -by,
        });
        ui.window().dispatch_event(WindowEvent::PointerExited);
        for moment in ["at once", "40 ms later"] {
            if moment != "at once" {
                step(40);
            } else {
                slint::platform::update_timers_and_animations();
            }
            let frame = Frame::of(&mut staged);
            let rails = frame.rails();
            assert!(
                rails.is_empty(),
                "{jump} rows down, {moment}: the playing station is out of view: {rails:?}"
            );
            // Where the playing row was, and the rows around it
            for row in [-3i32, -2, -1, 0, 1, 2] {
                let row_top = (top as i32 + row * ROW as i32) as usize;
                assert_eq!(
                    frame.at(beside, middle(row_top)),
                    plain,
                    "{jump} rows down, {moment}: the background {row} rows from where the playing one was"
                );
            }
        }
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: over_list,
            delta_x: 0.0,
            delta_y: by,
        });
        ui.window().dispatch_event(WindowEvent::PointerExited);
        step(350);
    }
}

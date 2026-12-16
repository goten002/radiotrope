//! Opens every screen of the snapshot tool in the real `App`, headless:
//! each dialog must count as open (the menus are then off and the window's
//! shortcuts wait) and Esc must close it again.

use super::*;

/// Known bugs, left to the package that owns the dialog. Remove a shot
/// here once it is fixed: the test fails while a fixed shot is listed.
const KNOWN_FAILURES: &[&str] = &[];

/// Let change handlers run and the short transitions finish
fn settle(time: &Cell<Duration>) {
    slint::platform::update_timers_and_animations();
    time.set(time.get() + Duration::from_millis(350));
    slint::platform::update_timers_and_animations();
}

// One test only: Slint's platform is set once per thread, and the window
// it makes is handed over through the platform
#[test]
fn every_dialog_opens_and_esc_closes_it() {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    // A quarter of the pixels to draw: the layout is the same
    let options = Options {
        theme: Theme::Dark,
        scale: Some(0.5),
        ..Options::default()
    };

    let mut failures = Vec::new();
    let mut known = Vec::new();
    for shot in SHOTS {
        let before = failures.len();
        let staged = stage(&made, shot, "dark", &options)
            .unwrap_or_else(|error| panic!("{}: {error}", shot.name));
        let ui = staged.ui;
        settle(&time);
        let open = ui.get_dialog_open();
        if open != shot.is_dialog() {
            failures.push(format!("{}: dialog-open is {open} once shown", shot.name));
        } else if open {
            let escapes = shot.escapes();
            for press_number in 1..=escapes {
                press(&ui, Key::Escape);
                settle(&time);
                let open = ui.get_dialog_open();
                if open != (press_number < escapes) {
                    failures.push(format!(
                        "{}: dialog-open is {open} after Esc {press_number} of {escapes}",
                        shot.name
                    ));
                    break;
                }
            }
        }
        ui.hide().expect("the window hides");
        if KNOWN_FAILURES.contains(&shot.name) {
            if failures.len() == before {
                failures.push(format!(
                    "{}: works now, take it off KNOWN_FAILURES",
                    shot.name
                ));
            } else {
                known.extend(failures.drain(before..));
            }
        }
    }
    for failure in &known {
        eprintln!("known bug: {failure}");
    }
    failures.extend(disabled_play_has_no_halo(&made, &time));
    failures.extend(statistics_fits_a_small_window(&made, &time));
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// Stage `shot` at `options`, let it settle and draw it
fn draw(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
    shot: &str,
    theme: &str,
    options: &Options,
) -> (App, Rc<MinimalSoftwareWindow>, SharedPixelBuffer<Rgb8Pixel>) {
    let shot = SHOTS
        .iter()
        .find(|s| s.name == shot)
        .unwrap_or_else(|| panic!("no shot {shot}"));
    let Staged {
        ui,
        window,
        mut pixels,
    } = stage(made, shot, theme, options).unwrap_or_else(|error| panic!("{}: {error}", shot.name));
    settle(time);
    paint(&window, &mut pixels);
    (ui, window, pixels)
}

/// With no station the Play button is greyed out, and has no ring of the
/// accent round it: its glow's shadow is see-through, not just unblurred.
/// The default accent is orange, so an accent pixel is one clearly redder
/// than it is blue; the panel and the greyed-out button are grey.
fn disabled_play_has_no_halo(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for theme in ["dark", "light"] {
        let options = Options {
            scale: Some(1.0),
            ..Options::default()
        };
        let (ui, _window, pixels) = draw(made, time, "main-empty", theme, &options);
        ui.hide().expect("the window hides");
        // The Play button sits at the left of the bottom panel
        let (width, height) = (pixels.width() as usize, pixels.height() as usize);
        let tinted = pixels.as_slice()[(height - 62) * width..]
            .chunks(width)
            .flat_map(|row| &row[..90])
            .filter(|p| i16::from(p.r) - i16::from(p.b) > 4)
            .count();
        if tinted > 0 {
            failures.push(format!(
                "{theme}: {tinted} accent-tinted pixels round the disabled Play button"
            ));
        }
    }
    failures
}

/// Statistics fits a 480-pixel-high window (the smallest window, and the
/// kiosk's screen) with nothing to scroll: End changes nothing. In a window
/// too small for it, it still scrolls.
fn statistics_fits_a_small_window(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for (size, touch, should_scroll) in [
        (Size::Min, false, false),
        (Size::Exact(800.0, 480.0), true, false),
        (Size::Exact(640.0, 400.0), false, true),
    ] {
        let options = Options {
            theme: Theme::Dark,
            size,
            touch,
            ..Options::default()
        };
        let (ui, window, mut pixels) = draw(made, time, "statistics", "dark", &options);
        let before = pixels.as_bytes().to_vec();
        press(&ui, Key::End);
        settle(time);
        paint(&window, &mut pixels);
        ui.hide().expect("the window hides");
        let scrolled = pixels.as_bytes() != before.as_slice();
        if scrolled != should_scroll {
            failures.push(format!(
                "statistics at {size:?} (touch {touch}): scrolls is {scrolled}, should be {should_scroll}"
            ));
        }
    }
    failures
}

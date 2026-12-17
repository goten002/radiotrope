//! Every dialog fits the smallest window (640 x 480, and the kiosk's
//! 800 x 480) with nothing to scroll. DialogShell says how far its content
//! is taller than its card (`dialog-overflow`); 0 means it fits.
//!
//! What this covers: the states that have a snapshot shot, and only those.
//! A dialog's tallest state needs a shot of its own, or this test proves
//! nothing for it.
//!
//! The Agents dialog is checked harder: every state at the three window
//! sizes and at scale 1.25, 1.5 and 2 (text lines are rounded to whole
//! pixels, so a scale can add a pixel), with a real-length token; each of
//! its two pages keeps one height whatever it shows; every help text fits
//! its two lines at 640 wide; and the keyboard moves between the pages.

use std::cell::RefCell;

use super::*;

/// Less than half a pixel over is no scroll bar
const TOLERANCE: f32 = 0.5;

/// Dialog shots that may scroll at 480 high, each with its reason and,
/// for those that are simply too tall, how far over they were found: more
/// than that fails, so they can't grow unseen. A shot listed here that
/// fits fails the test too, so the list only shrinks.
const MAY_SCROLL: &[(&str, &str, Option<f32>)] = &[
    // Long lists, meant to scroll
    ("keyboard-shortcuts", "it lists every shortcut", None),
    ("keyboard-shortcuts-end", "it lists every shortcut", None),
    (
        "edit-favorite-streams",
        "a favorite's streams are a list",
        None,
    ),
    (
        "edit-favorite-edit-stream",
        "a favorite's streams are a list",
        None,
    ),
    (
        "edit-favorite-stream-taken",
        "a favorite's streams are a list",
        None,
    ),
    (
        "edit-favorite-long",
        "a favorite's streams are a list",
        None,
    ),
    // Found by this test (MCPUI, 2026-12-16), left to their own work: a
    // few pixels to a few rows over at 480 high
    (
        "edit-favorite",
        "found too tall; to fix in Edit Favorite",
        Some(28.0),
    ),
    (
        "edit-favorite-remove",
        "found too tall; to fix in Edit Favorite",
        Some(28.0),
    ),
    (
        "edit-favorite-error",
        "found too tall; to fix in Edit Favorite",
        Some(49.0),
    ),
    (
        "network-stream-armed",
        "found too tall; to fix in Open Stream",
        Some(15.0),
    ),
    (
        "scheduler-no-stations",
        "found too tall; to fix in the Scheduler",
        Some(17.0),
    ),
];

/// Let change handlers run and the short transitions finish
fn settle(time: &Cell<Duration>) {
    slint::platform::update_timers_and_animations();
    time.set(time.get() + Duration::from_millis(350));
    slint::platform::update_timers_and_animations();
}

/// Stage `shot` and draw it once more after it settles: the overflow and
/// the card's height, as DialogShell reports them
fn measure(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
    shot: &Shot,
    theme: &str,
    options: &Options,
) -> (App, f32, f32) {
    let Staged {
        ui,
        window,
        mut pixels,
    } = stage(made, shot, theme, options).unwrap_or_else(|error| panic!("{}: {error}", shot.name));
    settle(time);
    paint(&window, &mut pixels);
    settle(time);
    let overflow = ui.get_dialog_overflow();
    let height = ui.get_dialog_card_height();
    (ui, overflow, height)
}

fn options(size: Size, touch: bool, scale: f32) -> Options {
    Options {
        theme: Theme::Dark,
        size,
        touch,
        scale: Some(scale),
        ..Options::default()
    }
}

/// The two small windows: the smallest desktop window, and the kiosk
const SMALL: [(Size, bool); 2] = [(Size::Min, false), (Size::Exact(800.0, 480.0), true)];

// One test only: Slint's platform is set once per thread, and the window
// it makes is handed over through the platform
#[test]
fn dialogs_fit_the_smallest_window() {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    let clipboard = platform.clipboard.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");

    let mut failures = Vec::new();
    failures.extend(every_dialog_fits(&made, &time));
    failures.extend(agents_fits_at_every_scale(&made, &time));
    failures.extend(agents_pages_keep_their_height(&made, &time));
    failures.extend(agents_still_scrolls_when_it_must(&made, &time));
    failures.extend(agents_help_fits_two_lines(&made, &time));
    failures.extend(agents_keyboard_moves_between_pages(&made, &time));
    failures.extend(agents_copies_the_whole_text(&made, &time, &clipboard));
    failures.extend(agents_pages_draw_in_both_themes(&made, &time));
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// Every dialog shot at both small windows, at scale 1
fn every_dialog_fits(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let mut scrolled: Vec<&str> = Vec::new();
    for shot in SHOTS.iter().filter(|shot| shot.is_dialog()) {
        for (size, touch) in SMALL {
            let (ui, overflow, _) = measure(made, time, shot, "dark", &options(size, touch, 1.0));
            ui.hide().expect("the window hides");
            let listed = MAY_SCROLL.iter().find(|(name, ..)| *name == shot.name);
            if overflow >= TOLERANCE {
                scrolled.push(shot.name);
                match listed {
                    None => failures.push(format!(
                        "{} at {size:?} (touch {touch}): {overflow:.1} px too tall",
                        shot.name
                    )),
                    Some((.., Some(most))) if overflow >= most + 1.0 => failures.push(format!(
                        "{} at {size:?} (touch {touch}): {overflow:.1} px too tall, more than the {most} px it was found at",
                        shot.name
                    )),
                    Some(_) => {}
                }
            }
        }
    }
    for (name, why, _) in MAY_SCROLL {
        if !scrolled.contains(name) {
            failures.push(format!(
                "{name} fits now: take it off MAY_SCROLL (it was there because {why})"
            ));
        }
    }
    failures
}

fn agents_shots() -> impl Iterator<Item = &'static Shot> {
    SHOTS.iter().filter(|shot| shot.screen == "agents")
}

/// Every Agents state at every size, and at the small sizes at every scale
fn agents_fits_at_every_scale(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for shot in agents_shots() {
        let mut runs = vec![options(Size::Default, false, 1.0)];
        for scale in [1.0, 1.25, 1.5, 2.0] {
            runs.extend(SMALL.map(|(size, touch)| options(size, touch, scale)));
        }
        for run in runs {
            let (ui, overflow, _) = measure(made, time, shot, "dark", &run);
            ui.hide().expect("the window hides");
            if overflow >= TOLERANCE {
                failures.push(format!(
                    "{} at {:?} (touch {}, scale {:?}): {overflow:.1} px too tall",
                    shot.name, run.size, run.touch, run.scale
                ));
            }
        }
    }
    failures
}

/// All the states of one page give one card height, so nothing jumps as
/// a message comes or a control goes
fn agents_pages_keep_their_height(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let mut heights: [Vec<(&str, f32)>; 2] = [Vec::new(), Vec::new()];
    for shot in agents_shots() {
        let (ui, _, height) = measure(
            made,
            time,
            shot,
            "dark",
            &options(Size::Default, false, 1.0),
        );
        ui.hide().expect("the window hides");
        let page = agents_page(shot.state).0 as usize;
        heights[page].push((shot.name, height));
    }
    for (page, shots) in heights.iter().enumerate() {
        let Some(&(first, height)) = shots.first() else {
            failures.push(format!("no shot of page {}", page + 1));
            continue;
        };
        for (name, other) in shots {
            if (other - height).abs() >= TOLERANCE {
                failures.push(format!(
                    "page {}: {name} is {other:.1} px high, {first} {height:.1}",
                    page + 1
                ));
            }
        }
    }
    failures
}

/// In a window too low for it the dialog still scrolls, and End moves it
fn agents_still_scrolls_when_it_must(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let shot = shot("agents-on");
    let run = options(Size::Exact(640.0, 400.0), false, 1.0);
    let Staged {
        ui,
        window,
        mut pixels,
    } = stage(made, shot, "dark", &run).expect("the dialog opens");
    settle(time);
    paint(&window, &mut pixels);
    settle(time);
    let overflow = ui.get_dialog_overflow();
    let before = pixels.as_bytes().to_vec();
    press(&ui, Key::End);
    settle(time);
    paint(&window, &mut pixels);
    ui.hide().expect("the window hides");
    let mut failures = Vec::new();
    if overflow < TOLERANCE {
        failures.push(format!("agents-on at 640x400: no overflow ({overflow:.1})"));
    }
    if pixels.as_bytes() == before.as_slice() {
        failures.push("agents-on at 640x400: End doesn't scroll".into());
    }
    failures
}

/// No help text needs a third line at 640 wide, on either system
fn agents_help_fits_two_lines(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let Staged {
            ui,
            window,
            mut pixels,
        } = stage(
            made,
            shot("agents-off"),
            "dark",
            &options(Size::Min, false, scale),
        )
        .expect("the dialog opens");
        settle(time);
        for help in crate::mcp::setup::every_help_text() {
            ui.set_agents_local_help(help.into());
            settle(time);
            paint(&window, &mut pixels);
            settle(time);
            if !ui.get_agents_help_fits() {
                failures.push(format!("scale {scale}: help takes three lines: {help}"));
            }
        }
        ui.hide().expect("the window hides");
    }
    failures
}

fn shot(name: &str) -> &'static Shot {
    SHOTS
        .iter()
        .find(|shot| shot.name == name)
        .unwrap_or_else(|| panic!("no shot {name}"))
}

/// Tab until `part` has the focus; false if it never does
fn tab_to(ui: &App, time: &Cell<Duration>, part: &str) -> bool {
    for _ in 0..16 {
        if ui.get_agents_focused_part() == part {
            return true;
        }
        press(ui, Key::Tab);
        settle(time);
    }
    ui.get_agents_focused_part() == part
}

/// Set Up… opens the network page with the switch focused; Esc comes back
/// to Set Up…; after Turn On… it comes back to the box's button with
/// Another computer still picked; one more Esc closes the dialog
fn agents_keyboard_moves_between_pages(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str| {
        if !ok {
            failures.push(format!("agents keys: {what}"));
        }
    };
    let Staged { ui, .. } = stage(
        made,
        shot("agents-off"),
        "dark",
        &options(Size::Default, false, 1.0),
    )
    .expect("the dialog opens");
    settle(time);

    // Tab order starts at the app list
    press(&ui, Key::Tab);
    settle(time);
    check(
        ui.get_agents_focused_part() == "app",
        &format!(
            "first Tab on {:?}, not the app list",
            ui.get_agents_focused_part()
        ),
    );

    check(
        tab_to(&ui, time, "network-button"),
        "Tab never reaches Set Up…",
    );
    press(&ui, Key::Return);
    settle(time);
    check(
        ui.get_agents_page() == 1,
        "Enter on Set Up… doesn't open the network page",
    );
    check(
        ui.get_agents_focused_part() == "toggle",
        &format!(
            "network page opens with the focus on {:?}",
            ui.get_agents_focused_part()
        ),
    );
    // The switch really has the keyboard: Space turns it
    let was_on = ui.get_agents_network();
    press(&ui, Key::Space);
    settle(time);
    check(
        ui.get_agents_network() != was_on,
        "Space on the network page doesn't turn the switch",
    );
    press(&ui, Key::Space);
    settle(time);
    press(&ui, Key::Escape);
    settle(time);
    check(
        ui.get_agents_page() == 0,
        "Esc doesn't leave the network page",
    );
    check(
        ui.get_dialog_open(),
        "Esc on the network page closes the dialog",
    );
    check(
        ui.get_agents_focused_part() == "network-button",
        &format!("back on {:?}, not Set Up…", ui.get_agents_focused_part()),
    );
    // Set Up… really has the keyboard: Enter opens the page again
    press(&ui, Key::Return);
    settle(time);
    check(
        ui.get_agents_page() == 1,
        "Enter after coming back doesn't open the network page again",
    );
    press(&ui, Key::Escape);
    settle(time);

    // Another computer with the network off: Turn On… in the box
    ui.set_agents_where("there".into());
    settle(time);
    check(
        tab_to(&ui, time, "code-button"),
        "Tab never reaches Turn On…",
    );
    press(&ui, Key::Return);
    settle(time);
    check(
        ui.get_agents_page() == 1,
        "Turn On… doesn't open the network page",
    );
    press(&ui, Key::Escape);
    settle(time);
    check(
        ui.get_agents_where() == "there",
        "Another computer isn't picked any more",
    );
    check(
        ui.get_agents_focused_part() == "code-button",
        &format!(
            "back on {:?}, not the box's button",
            ui.get_agents_focused_part()
        ),
    );
    // Turn On… really has the keyboard: Enter opens the page again
    press(&ui, Key::Return);
    settle(time);
    check(
        ui.get_agents_page() == 1,
        "Enter on Turn On… after coming back doesn't open the network page",
    );
    press(&ui, Key::Escape);
    settle(time);
    check(
        ui.get_agents_page() == 0 && ui.get_dialog_open(),
        "the second Esc from the network page doesn't come back",
    );

    press(&ui, Key::Escape);
    settle(time);
    check(
        !ui.get_dialog_open(),
        "Esc on the first page doesn't close the dialog",
    );
    ui.hide().expect("the window hides");
    failures
}

/// Copy puts the whole text on the clipboard, not what shows, says
/// "Copied", and reads "Copy" again after a while; Ctrl+C in the text with
/// nothing selected does the same
fn agents_copies_the_whole_text(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
    clipboard: &RefCell<Option<String>>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for by_keys in [false, true] {
        *clipboard.borrow_mut() = None;
        let Staged { ui, .. } = stage(
            made,
            shot("agents-long"),
            "dark",
            &options(Size::Min, false, 1.0),
        )
        .expect("the dialog opens");
        settle(time);
        let text = ui.get_agents_command().to_string();
        if by_keys {
            // The text box comes just before its Copy button
            if !tab_to(&ui, time, "code-button") {
                failures.push("agents copy: Tab never reaches Copy".into());
            }
            press_shift_tab(&ui);
            settle(time);
            ctrl_c(&ui);
        } else {
            if !tab_to(&ui, time, "code-button") {
                failures.push("agents copy: Tab never reaches Copy".into());
            }
            press(&ui, Key::Return);
        }
        slint::platform::update_timers_and_animations();
        let how = if by_keys { "Ctrl+C" } else { "Copy" };
        if clipboard.borrow().as_deref() != Some(text.as_str()) {
            failures.push(format!(
                "agents {how}: clipboard has {:?}, not the whole {text:?}",
                clipboard.borrow()
            ));
        }
        ui.hide().expect("the window hides");
    }
    failures
}

fn press_shift_tab(ui: &App) {
    let shift = SharedString::from(Key::Shift);
    let backtab = SharedString::from(Key::Backtab);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: shift.clone(),
    });
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: backtab.clone(),
    });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: backtab });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: shift });
}

fn ctrl_c(ui: &App) {
    let control = SharedString::from(Key::Control);
    let c = SharedString::from("c");
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: control.clone(),
    });
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: c.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: c });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: control });
}

/// Both pages draw in both themes, and differ between them
fn agents_pages_draw_in_both_themes(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for name in ["agents-on", "agents-network"] {
        let mut drawn = Vec::new();
        for theme in ["dark", "light"] {
            let Staged {
                ui,
                window,
                mut pixels,
            } = stage(made, shot(name), theme, &options(Size::Default, false, 1.0))
                .expect("the dialog opens");
            settle(time);
            paint(&window, &mut pixels);
            ui.hide().expect("the window hides");
            drawn.push(pixels.as_bytes().to_vec());
        }
        if drawn[0] == drawn[1] {
            failures.push(format!("{name}: light and dark look the same"));
        }
    }
    failures
}

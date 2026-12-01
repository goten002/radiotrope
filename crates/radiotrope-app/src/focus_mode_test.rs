//! FIX-5: focus rings show only while the keyboard is in use (`FocusMode`
//! in component-primitives.slint). Every place that takes keys must say a
//! key was pressed, the popups too, which the window's key scope doesn't
//! reach: a ring that stays away under the keyboard is the worse mistake.
//! (scripts/lint-ui-semantics.py checks that every popup says so.)

use super::*;

/// One screen for each key scope: the window, a dialog, and the popups
/// (a menu, a favorite's menu, the filter list, a dropdown, the presets)
const SCREENS: &[&str] = &[
    "main-stopped",
    "search-results",
    "menu-open",
    "favorite-menu",
    "search-filter-country",
    "recording-bitrates",
    "equalizer-presets",
];

// One test only: Slint's platform is set once per thread, and the window
// it makes is handed over through the platform
#[test]
fn a_key_brings_the_focus_rings_back_on_every_screen() {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let options = Options {
        theme: Theme::Dark,
        scale: Some(0.5),
        ..Options::default()
    };
    let settle = || {
        slint::platform::update_timers_and_animations();
        time.set(time.get() + Duration::from_millis(350));
        slint::platform::update_timers_and_animations();
    };

    for name in SCREENS {
        let shot = SHOTS
            .iter()
            .find(|shot| shot.name == *name)
            .unwrap_or_else(|| panic!("{name}: no such shot"));
        let staged =
            stage(&made, shot, "dark", &options).unwrap_or_else(|error| panic!("{name}: {error}"));
        let ui = staged.ui;
        settle();
        let mode = ui.global::<crate::FocusMode>();

        // A click or a tap (Rust says so from the window's events)
        mode.invoke_pointer_used();
        assert!(!mode.get_keyboard(), "{name}: rings after a click");

        press(&ui, Key::DownArrow);
        settle();
        assert!(mode.get_keyboard(), "{name}: no rings after a key");

        ui.hide().expect("the window hides");
    }
}

#[test]
fn no_focus_ring_until_a_key_is_used() {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let options = Options {
        theme: Theme::Dark,
        scale: Some(0.5),
        ..Options::default()
    };
    let shot = SHOTS
        .iter()
        .find(|shot| shot.name == "main-stopped")
        .expect("the main window's shot");
    let staged = stage(&made, shot, "dark", &options).expect("the window opens");
    let ui = staged.ui;
    let mode = ui.global::<crate::FocusMode>();
    assert!(!mode.get_keyboard());

    // A modifier on its own is not a use of the keyboard: Shift or Ctrl
    // held for a click, Alt on the way to another window
    for modifier in [
        Key::Shift,
        Key::ShiftR,
        Key::Control,
        Key::ControlR,
        Key::Alt,
        Key::AltGr,
        Key::Meta,
        Key::MetaR,
        Key::CapsLock,
    ] {
        press(&ui, modifier);
        assert!(!mode.get_keyboard(), "rings after {modifier:?} alone");
    }

    press(&ui, Key::Tab);
    assert!(mode.get_keyboard());

    // A key held down across a click: its repeats don't bring the rings
    // back, the next key pressed does
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::DownArrow.into(),
    });
    mode.invoke_pointer_used();
    ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
        text: Key::DownArrow.into(),
    });
    assert!(!mode.get_keyboard(), "rings after a repeat of a held key");
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::DownArrow.into(),
    });
    press(&ui, Key::DownArrow);
    assert!(mode.get_keyboard());

    // A shortcut counts: the modifier is held, the key is a key
    mode.invoke_pointer_used();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    assert!(!mode.get_keyboard());
    type_text(&ui, "f");
    assert!(mode.get_keyboard(), "no rings after Ctrl+F");
}

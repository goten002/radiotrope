//! The list inside a filter's dropdown (`FilterListBody`), built on its own
//! in the shape the side panel of Search Stations gives it: a fixed height,
//! 28px rows, as many rows made as that height holds, and a pick that
//! leaves it open. The popup's own shape is covered by the snapshots and
//! the key tests of the real dialog.

use std::cell::RefCell;
use std::rc::Rc;

use slint::platform::{PointerEventButton, WindowEvent};
use slint::{LogicalPosition, Model, ModelRc, SharedString, VecModel};

use crate::headless::HeadlessPlatform;

slint::slint! {
    #[edition = "1.19"]
    import { FilterListBody, FilterEntry } from "ui/filter-dropdown.slint";
    // The app's own font, as its window has: with none of its own the
    // renderer asks the system for one, and a machine may have none (the
    // FreeBSD CI image)
    import "ui/fonts/Inter/static/Inter_18pt-Regular.ttf";
    import "ui/fonts/Inter/static/Inter_18pt-SemiBold.ttf";

    export component BodyProbe inherits Window {
        default-font-family: "Inter 18pt";
        in property <[FilterEntry]> entries;
        in-out property <string> text;
        in property <length> body-height: 500px;
        out property <string> picked-code: "-";
        out property <int> picks;
        out property <int> escapes;
        out property <bool> has-keys: body.has-keys;
        callback narrow(string);
        width: 248px;
        height: 600px;

        body := FilterListBody {
            x: 0;
            y: 0;
            width: 248px;
            height: root.body-height;
            any-label: "Any country";
            plural: "countries";
            list-label: "Countries";
            selected-code: root.picked-code;
            show-flags: false;
            entries: root.entries;
            filter-text <=> root.text;
            row-height: 28px;
            on-surface: true;
            type-to-find: true;
            filter-entries(text) => { root.narrow(text); }
            picked(entry) => {
                root.picked-code = entry.code;
                root.picks += 1;
            }
            escaped => { root.escapes += 1; }
        }
    }
}

fn entries(names: &[String]) -> Vec<FilterEntry> {
    names
        .iter()
        .map(|name| FilterEntry {
            name: name.into(),
            code: name.to_lowercase().into(),
            station_count: 10,
            flag: Default::default(),
        })
        .collect()
}

fn key(probe: &BodyProbe, text: impl Into<SharedString>) {
    let text = text.into();
    probe
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    probe
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    slint::platform::update_timers_and_animations();
}

fn click(probe: &BodyProbe, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let window = probe.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    slint::platform::update_timers_and_animations();
}

/// The middle of a list row, in the window: under the text box (6px inset,
/// 36px box, 6px gap) and the list's own 4px edge
fn row_y(row: usize) -> f32 {
    6.0 + 36.0 + 6.0 + 4.0 + 28.0 * row as f32 + 14.0
}

#[test]
fn the_list_body_in_the_side_panel_shape() {
    let platform = HeadlessPlatform::default();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let names: Vec<String> = (0..40).map(|index| format!("Land {index:02}")).collect();
    let probe = BodyProbe::new().expect("the probe builds");
    let all = Rc::new(VecModel::from(entries(&names)));
    probe.set_entries(ModelRc::from(all.clone()));
    let narrowed = Rc::new(RefCell::new(Vec::<String>::new()));
    probe.on_narrow({
        let narrowed = narrowed.clone();
        move |text| narrowed.borrow_mut().push(text.to_string())
    });
    probe.show().expect("the probe shows");
    slint::platform::update_timers_and_animations();

    // Rows far past the popup's eight: the pool follows the height. Row
    // 13 (Any, then Land 00…) is made and picks its entry.
    click(&probe, 100.0, row_y(13));
    assert_eq!(probe.get_picked_code(), "land 12");
    // A pick leaves the list as it is: the next one is one click again
    click(&probe, 100.0, row_y(2));
    assert_eq!(probe.get_picked_code(), "land 01");
    assert_eq!(probe.get_picks(), 2);
    // Any, the first row, clears
    click(&probe, 100.0, row_y(0));
    assert_eq!(probe.get_picked_code(), "");

    // The text box took the focus when the body was made: a letter types
    // there
    key(&probe, "l");
    assert_eq!(probe.get_text(), "l");
    assert_eq!(narrowed.borrow().last().map(String::as_str), Some("l"));
    // Down into the rows, Down again, Enter picks. The first match is the
    // text box's, so Down goes on to the second.
    key(&probe, slint::platform::Key::DownArrow);
    key(&probe, slint::platform::Key::DownArrow);
    key(&probe, slint::platform::Key::Return);
    assert_eq!(probe.get_picked_code(), "land 02");
    assert!(probe.get_has_keys(), "the rows keep the keys after a pick");
    // A letter in the rows goes on in the text box (type-to-find)
    key(&probe, "a");
    assert_eq!(probe.get_text(), "la");
    // Esc is the holder's to handle, from the text box or the rows
    key(&probe, slint::platform::Key::Escape);
    assert_eq!(probe.get_escapes(), 1);
    key(&probe, slint::platform::Key::DownArrow);
    key(&probe, slint::platform::Key::Escape);
    assert_eq!(probe.get_escapes(), 2);

    // A short body still shows its rows and picks from them
    probe.set_text("".into());
    probe.set_body_height(160.0);
    slint::platform::update_timers_and_animations();
    click(&probe, 100.0, row_y(3));
    assert_eq!(probe.get_picked_code(), "land 02");
    assert_eq!(all.row_count(), 40);
}

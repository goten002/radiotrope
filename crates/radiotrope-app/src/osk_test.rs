//! The kiosk's on-screen keyboard in Search Stations, in the real `App`,
//! headless, by taps at the keys' places on the 800 x 480 screen: a tap on
//! the search field brings it up, its keys type into the field, and Search,
//! Enter, its Hide key and a tap on the results put it away. Esc still
//! closes the dialog. Desktop builds never show it.

use std::cell::RefCell;

use super::*;

/// The window showing `shot`, on a platform of this test's own (Slint's
/// platform is set once per thread, and each test runs on its own)
fn open(shot: &str) -> (App, Rc<Cell<Duration>>) {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let options = Options {
        theme: Theme::Dark,
        ..Options::default()
    };
    let shot = SHOTS
        .iter()
        .find(|candidate| candidate.name == shot)
        .expect("the shot exists");
    let staged = stage(&made, shot, "dark", &options).expect("the screen opens");
    settle(&time);
    (staged.ui, time)
}

/// Let change handlers run and the short transitions finish
fn settle(time: &Cell<Duration>) {
    slint::platform::update_timers_and_animations();
    time.set(time.get() + Duration::from_millis(350));
    slint::platform::update_timers_and_animations();
}

/// A tap (a left click) at (`x`, `y`) in the window
fn tap(ui: &App, time: &Cell<Duration>, x: f32, y: f32) {
    let position = slint::LogicalPosition::new(x, y);
    let button = slint::platform::PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    settle(time);
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    settle(time);
}

/// The window's height: the keyboard sits at the bottom of it
fn height(ui: &App) -> f32 {
    let size = ui.window().size();
    size.height as f32 / ui.window().scale_factor()
}

/// The keyboard's "e", the third key of its top row: four rows of 44 px
/// keys, 5 px apart, 6 px in from its edges. Over the dialog's card at 800
/// and at 640 px wide (a tap left of the card would close the dialog).
fn tap_e(ui: &App, time: &Cell<Duration>) {
    tap(ui, time, 180.0, height(ui) - 203.0 + 6.0 + 22.0);
}

/// The keyboard's Hide key, the first of its bottom row
fn tap_hide(ui: &App, time: &Cell<Duration>) {
    tap(ui, time, 38.0, height(ui) - 6.0 - 22.0);
}

/// The keyboard's Search key, the last of its bottom row
fn tap_search_key(ui: &App, time: &Cell<Duration>) {
    let width = ui.window().size().width as f32 / ui.window().scale_factor();
    tap(ui, time, width - 50.0, height(ui) - 6.0 - 22.0);
}

/// Every name searched for: at once (Enter, Search) or as it was typed
fn searches(ui: &App) -> Rc<RefCell<Vec<String>>> {
    let searched = Rc::new(RefCell::new(Vec::new()));
    ui.on_search_stations({
        let searched = searched.clone();
        move |name, _, _, _| searched.borrow_mut().push(name.to_string())
    });
    ui.on_search_typed({
        let searched = searched.clone();
        move |name, _, _, _| searched.borrow_mut().push(name.to_string())
    });
    searched
}

/// The names searched at once, and the names searched as they were typed
type Searched = (Rc<RefCell<Vec<String>>>, Rc<RefCell<Vec<String>>>);

fn searches_apart(ui: &App) -> Searched {
    let (now, typed) = Default::default();
    ui.on_search_stations({
        let now: Rc<RefCell<Vec<String>>> = Rc::clone(&now);
        move |name, _, _, _| now.borrow_mut().push(name.to_string())
    });
    ui.on_search_typed({
        let typed: Rc<RefCell<Vec<String>>> = Rc::clone(&typed);
        move |name, _, _, _| typed.borrow_mut().push(name.to_string())
    });
    (now, typed)
}

/// A key typed, and `gap` of time after it (no settling)
fn key_then(ui: &App, time: &Cell<Duration>, text: &str, gap: Duration) {
    let text = SharedString::from(text);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    slint::platform::update_timers_and_animations();
    time.set(time.get() + gap);
    slint::platform::update_timers_and_animations();
}

/// `text` typed on a physical keyboard
fn type_keys(ui: &App, time: &Cell<Duration>, text: &str) {
    let text = SharedString::from(text);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    settle(time);
}

fn press_key(ui: &App, time: &Cell<Duration>, key: Key) {
    press(ui, key);
    settle(time);
}

/// The search field, at the top of the dialog's body (the same place with
/// the keyboard up or not, and in the desktop's window). Right of the
/// shots' "jazz", so a click puts the caret at the end.
fn tap_field(ui: &App, time: &Cell<Duration>) {
    tap(ui, time, 300.0, 120.0);
}

/// Every station played (a tap on a result plays it)
fn plays(ui: &App) -> Rc<RefCell<Vec<String>>> {
    let played = Rc::new(RefCell::new(Vec::new()));
    ui.on_play_station({
        let played = played.clone();
        move |station| played.borrow_mut().push(station.name.to_string())
    });
    played
}

/// With the keyboard away, its "e" is over the results: a tap there plays
/// a station (and closes the dialog) rather than typing
fn assert_keyboard_away(ui: &App, time: &Cell<Duration>, played: &RefCell<Vec<String>>) {
    let before = played.borrow().len();
    tap_e(ui, time);
    assert_eq!(
        played.borrow().len(),
        before + 1,
        "a result was tapped, not the keyboard"
    );
}

#[test]
fn its_keys_type_and_search_puts_it_away() {
    let (ui, time) = open("search-osk-touch");
    let searched = searches(&ui);
    let played = plays(&ui);

    // Up from the start: its "e" types
    tap_e(&ui, &time);
    tap_e(&ui, &time);
    assert!(played.borrow().is_empty());
    // Each tap searched once the taps paused (they are slow here)
    assert_eq!(*searched.borrow(), ["jazze", "jazzee"]);
    // Its list is on screen: Search puts the keyboard away and asks for
    // nothing more
    tap_search_key(&ui, &time);
    assert_eq!(*searched.borrow(), ["jazze", "jazzee"]);
    assert_keyboard_away(&ui, &time, &played);
}

#[test]
fn enter_searches_and_puts_it_away() {
    let (ui, time) = open("search-osk-touch-min");
    let searched = searches(&ui);
    let played = plays(&ui);

    tap_e(&ui, &time);
    press_key(&ui, &time, Key::Return);
    assert_eq!(*searched.borrow(), ["jazze"]);
    assert_keyboard_away(&ui, &time, &played);
}

/// Search as you type: keys that come fast make one search, once they
/// pause. A typist's keys, 120 ms apart: the desktop waits 200 ms.
#[test]
fn fast_keys_make_one_search_once_they_pause() {
    let (ui, time) = open("search-results");
    let (now, typed) = searches_apart(&ui);
    ui.set_browse_query("".into());
    tap_field(&ui, &time);
    for key in "smoothjazz".chars() {
        key_then(&ui, &time, &key.to_string(), Duration::from_millis(120));
    }
    assert!(typed.borrow().is_empty(), "nothing while the keys come");
    key_then(&ui, &time, "!", Duration::from_millis(220));
    assert_eq!(*typed.borrow(), ["smoothjazz!"], "one search");
    settle(&time);
    assert_eq!(typed.borrow().len(), 1, "and no more");
    assert!(now.borrow().is_empty());
}

/// Taps 300 ms apart on the on-screen keyboard, which waits 350 ms
#[test]
fn fast_taps_make_one_search_once_they_pause() {
    let (ui, time) = open("search-osk-touch");
    let (now, typed) = searches_apart(&ui);
    ui.set_browse_query("".into());
    let (x, y) = (180.0, height(&ui) - 203.0 + 6.0 + 22.0);
    let position = slint::LogicalPosition::new(x, y);
    let button = slint::platform::PointerEventButton::Left;
    for _ in 0..10 {
        let window = ui.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        slint::platform::update_timers_and_animations();
        time.set(time.get() + Duration::from_millis(60));
        slint::platform::update_timers_and_animations();
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        time.set(time.get() + Duration::from_millis(240));
        slint::platform::update_timers_and_animations();
    }
    assert_eq!(ui.get_browse_query(), "eeeeeeeeee");
    assert!(typed.borrow().is_empty(), "nothing while the taps come");
    // A key types when the finger lifts: 350 ms after the last lift
    time.set(time.get() + Duration::from_millis(120));
    slint::platform::update_timers_and_animations();
    assert_eq!(*typed.borrow(), ["eeeeeeeeee"], "one search");
    assert!(now.borrow().is_empty());
}

/// The wait follows the typist: keys 400 ms apart make one search too,
/// once they pause (the wait grew past their gap), and a fast typist who
/// comes after is waited for 200 ms again. The window's clock is the
/// test's, so the pace is told from it.
#[test]
fn a_slow_typists_word_is_one_search_too() {
    let (ui, time) = open("search-results");
    let (now, typed) = searches_apart(&ui);
    let started = std::time::Instant::now();
    let pace = RefCell::new(radiotrope_app::text::TypingPace::default());
    let clock = time.clone();
    ui.on_search_typing_wait(move |shortest| {
        let shortest = Duration::from_millis(shortest as u64);
        let wait = pace.borrow_mut().key(started + clock.get(), shortest);
        wait.as_millis() as i64
    });
    ui.set_browse_query("".into());
    tap_field(&ui, &time);
    for key in "smoothjazz".chars() {
        key_then(&ui, &time, &key.to_string(), Duration::from_millis(400));
    }
    assert!(typed.borrow().is_empty(), "nothing while the keys come");
    // 560 ms after the last key
    key_then(&ui, &time, "!", Duration::from_millis(540));
    assert!(typed.borrow().is_empty(), "not yet");
    time.set(time.get() + Duration::from_millis(40));
    slint::platform::update_timers_and_animations();
    assert_eq!(*typed.borrow(), ["smoothjazz!"], "one search");
    // Someone fast: their second and third keys tell the pace
    time.set(time.get() + Duration::from_secs(5));
    slint::platform::update_timers_and_animations();
    for key in "fm9".chars() {
        key_then(&ui, &time, &key.to_string(), Duration::from_millis(100));
    }
    assert_eq!(typed.borrow().len(), 1);
    key_then(&ui, &time, "8", Duration::from_millis(220));
    assert_eq!(typed.borrow().len(), 2, "200 ms after the last key");
    assert!(now.borrow().is_empty());
}

/// Fewer than two letters search nothing: the filters' list stays
#[test]
fn one_letter_searches_nothing_and_two_do() {
    let (ui, time) = open("search-results");
    let (now, typed) = searches_apart(&ui);
    ui.set_browse_query("".into());
    tap_field(&ui, &time);
    type_keys(&ui, &time, "j");
    settle(&time);
    assert!(typed.borrow().is_empty(), "one letter: no request");
    type_keys(&ui, &time, "a");
    assert_eq!(*typed.borrow(), ["ja"]);
    // Back to one letter: the filters' list again ("" is that list)
    press_key(&ui, &time, Key::Backspace);
    assert_eq!(*typed.borrow(), ["ja", ""]);
    press_key(&ui, &time, Key::Backspace);
    settle(&time);
    assert_eq!(
        *typed.borrow(),
        ["ja", ""],
        "emptied: that list is on screen"
    );
    assert!(now.borrow().is_empty());
}

/// Enter (and the Search button) search what is typed at once, without
/// waiting for the pause; the wait is dropped, so it is not asked twice
#[test]
fn enter_searches_at_once() {
    let (ui, time) = open("search-results");
    let (now, typed) = searches_apart(&ui);
    tap_field(&ui, &time);
    key_then(&ui, &time, "x", Duration::from_millis(16));
    press(&ui, Key::Return);
    assert_eq!(*now.borrow(), ["jazzx"], "at once");
    settle(&time);
    settle(&time);
    assert!(typed.borrow().is_empty(), "the wait was dropped");
    // Enter again with that list on screen asks for nothing
    press_key(&ui, &time, Key::Return);
    assert_eq!(*now.borrow(), ["jazzx"]);
    // A single letter is searched when Enter asks for it
    ui.set_browse_query("".into());
    key_then(&ui, &time, "q", Duration::from_millis(16));
    press_key(&ui, &time, Key::Return);
    assert_eq!(*now.borrow(), ["jazzx", "q"]);
    // A space after it doesn't put the filters' list back
    type_keys(&ui, &time, " ");
    settle(&time);
    assert!(typed.borrow().is_empty(), "{:?}", typed.borrow());
    // One more letter is a name to search as it is typed
    type_keys(&ui, &time, "r");
    settle(&time);
    assert_eq!(*typed.borrow(), ["q r"]);
}

#[test]
fn the_hide_key_puts_it_away_and_searches_nothing() {
    let (ui, time) = open("search-osk-touch");
    let searched = searches(&ui);
    let played = plays(&ui);

    tap_hide(&ui, &time);
    assert!(searched.borrow().is_empty());
    assert_keyboard_away(&ui, &time, &played);
}

#[test]
fn a_tap_on_the_results_only_puts_it_away() {
    let (ui, time) = open("search-osk-touch");
    let played = plays(&ui);

    // The first result, above the keyboard
    tap(&ui, &time, 400.0, 200.0);
    assert!(played.borrow().is_empty(), "the tap only hid the keyboard");
    assert!(ui.get_dialog_open());
    assert_keyboard_away(&ui, &time, &played);
}

#[test]
fn a_tap_on_the_field_brings_it_up_and_esc_still_closes() {
    let (ui, time) = open("search-filtered-touch");
    let searched = searches(&ui);
    let played = plays(&ui);

    tap_field(&ui, &time);
    tap_e(&ui, &time);
    assert!(played.borrow().is_empty());
    press_key(&ui, &time, Key::Return);
    assert_eq!(last(&searched).as_deref(), Some("jazze"));

    // Esc closes the dialog with the keyboard up, and it is away when the
    // dialog opens again
    tap_field(&ui, &time);
    press_key(&ui, &time, Key::Escape);
    assert!(
        !ui.get_dialog_open(),
        "Esc closes the dialog with the keyboard up"
    );
}

#[test]
fn a_swipe_down_over_the_keys_puts_it_away_and_types_nothing() {
    let (ui, time) = open("search-osk-touch");
    let searched = searches(&ui);
    let played = plays(&ui);

    // A finger down on the "e", drawn down the keyboard, and lifted
    let button = slint::platform::PointerEventButton::Left;
    let (x, top) = (180.0, height(&ui) - 203.0 + 6.0 + 22.0);
    let at = |y: f32| slint::LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at(top) });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at(top),
        button,
    });
    for step in 1..=8 {
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: at(top + 10.0 * step as f32),
        });
    }
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at(top + 80.0),
        button,
    });
    settle(&time);
    assert!(ui.get_dialog_open());
    assert!(searched.borrow().is_empty());
    assert_keyboard_away(&ui, &time, &played);
    assert_eq!(
        ui.get_browse_query(),
        "jazz",
        "the key under the finger typed nothing"
    );
}

#[test]
fn it_folds_the_title_and_the_filters_away_and_back() {
    let (ui, time) = open("search-filtered-touch");
    let played = plays(&ui);
    // The field is under the title; with the keyboard up it is at the top
    // of the card, where the title was
    tap_field(&ui, &time);
    type_keys(&ui, &time, "x");
    assert_eq!(ui.get_browse_query(), "jazzx");
    tap(&ui, &time, 300.0, 75.0);
    tap_e(&ui, &time);
    assert_eq!(
        ui.get_browse_query(),
        "jazzxe",
        "the field took the tap, the keyboard stayed"
    );
    assert!(ui.get_dialog_open());

    // Away again: the title is back, and a tap where it is does nothing
    tap_hide(&ui, &time);
    tap(&ui, &time, 300.0, 75.0);
    assert!(ui.get_dialog_open());
    assert!(played.borrow().is_empty());
    assert_keyboard_away(&ui, &time, &played);
}

/// The name searched for last
fn last(searched: &RefCell<Vec<String>>) -> Option<String> {
    searched.borrow().last().cloned()
}

#[test]
fn desktop_builds_never_show_it() {
    let (ui, time) = open("search-results");
    let searched = searches(&ui);
    let played = plays(&ui);

    tap_field(&ui, &time);
    type_keys(&ui, &time, "x");
    press_key(&ui, &time, Key::Return);
    assert_eq!(last(&searched).as_deref(), Some("jazzx"));
    assert_keyboard_away(&ui, &time, &played);
}

#[test]
fn done_in_a_filter_list_picks_the_first_match() {
    let (ui, time) = open("search-filter-osk-touch");
    let picked = Rc::new(RefCell::new(Vec::<String>::new()));
    ui.on_search_stations({
        let picked = picked.clone();
        move |_, country, _, _| picked.borrow_mut().push(country.to_string())
    });

    // "uni" typed: Done, at the right of the keyboard's bottom row
    tap(&ui, &time, 670.0, height(&ui) - 6.0 - 22.0);
    assert_eq!(
        *picked.borrow(),
        ["AE"],
        "United Arab Emirates, the first match"
    );
}

//! The lists with the keyboard only, in the real `App`, headless: each is
//! one Tab stop with an active row that the arrows move. Search Stations'
//! pills too: the filters picked by typing or with the arrows and reset,
//! and the order picked from its list.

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
        scale: Some(0.5),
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

fn press_times(ui: &App, time: &Cell<Duration>, key: Key, times: usize) {
    for _ in 0..times {
        press(ui, key);
        settle(time);
    }
}

fn type_text(ui: &App, time: &Cell<Duration>, text: &str) {
    let text = SharedString::from(text);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    settle(time);
}

fn results(range: std::ops::Range<usize>) -> Vec<BrowseStation> {
    range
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

#[test]
fn search_results_reach_row_40_the_next_page_and_the_star_by_keyboard() {
    let (ui, time) = open("search-results");
    let stations = Rc::new(VecModel::from(results(0..200)));
    ui.set_search_results(ModelRc::from(stations.clone()));
    ui.set_browse_logos(ModelRc::default());
    ui.set_has_more(true);
    settle(&time);

    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let starred = Rc::new(RefCell::new(Vec::<String>::new()));
    let pages = Rc::new(Cell::new(0));
    ui.on_play_station({
        let played = played.clone();
        move |station| played.borrow_mut().push(station.name.to_string())
    });
    ui.on_toggle_browse_favorite({
        let starred = starred.clone();
        move |station| starred.borrow_mut().push(station.name.to_string())
    });
    ui.on_load_more_stations({
        let pages = pages.clone();
        let stations = stations.clone();
        let ui = ui.as_weak();
        move || {
            pages.set(pages.get() + 1);
            for station in results(200..220) {
                stations.push(station);
            }
            let ui = ui.unwrap();
            ui.set_has_more(false);
            ui.set_search_loading_more(false);
        }
    });

    // The search field has the focus: Down goes into the list, on row 1
    press_times(&ui, &time, Key::DownArrow, 40);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*played.borrow(), ["Station 40"]);
    assert_eq!(pages.get(), 0, "row 40 of 200 is not near the end yet");

    type_text(&ui, &time, "f");
    assert_eq!(*starred.borrow(), ["Station 40"]);

    // Page Down moves by less than a screen; End loads the next page
    press(&ui, Key::PageDown);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    let after_page = played.borrow()[1].clone();
    assert!(
        after_page != "Station 40" && after_page != "Station 200",
        "Page Down went to {after_page}"
    );

    press(&ui, Key::End);
    settle(&time);
    assert_eq!(pages.get(), 1, "the last row asks for the next page");
    press(&ui, Key::End);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(played.borrow()[2], "Station 220");

    // Home, then Up, goes back to the search field: Esc still closes
    press(&ui, Key::Home);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(played.borrow()[3], "Station 1");
    press(&ui, Key::UpArrow);
    settle(&time);
    type_text(&ui, &time, "f");
    assert_eq!(starred.borrow().len(), 1, "f is typed in the field again");
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn the_list_is_one_tab_stop_in_search() {
    let (ui, time) = open("search-results");
    ui.set_search_results(ModelRc::from(Rc::new(VecModel::from(results(0..60)))));
    ui.set_browse_logos(ModelRc::default());
    settle(&time);
    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    ui.on_play_station({
        let played = played.clone();
        move |station| played.borrow_mut().push(station.name.to_string())
    });

    // From the field: its ✕, Search, Country, Genre, the order, the list
    press_times(&ui, &time, Key::Tab, 6);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*played.borrow(), ["Station 1"]);
    // One more Tab leaves the list (for the close button): Enter closes
    press(&ui, Key::Tab);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(played.borrow().len(), 1);
    assert!(!ui.get_dialog_open());
}

/// Every search asked for, as (country code, genre slug)
fn searches(ui: &App) -> Rc<RefCell<Vec<(String, String)>>> {
    let searched = Rc::new(RefCell::new(Vec::new()));
    ui.on_search_stations({
        let searched = searched.clone();
        move |_, country, genre, _| {
            searched
                .borrow_mut()
                .push((country.to_string(), genre.to_string()))
        }
    });
    searched
}

/// Every search asked for, as (name, order), and every order picked
type Orders = (Rc<RefCell<Vec<(String, String)>>>, Rc<RefCell<Vec<String>>>);

fn orders(ui: &App) -> Orders {
    let searched = Rc::new(RefCell::new(Vec::new()));
    let picked = Rc::new(RefCell::new(Vec::new()));
    ui.on_search_stations({
        let searched = searched.clone();
        move |name, _, _, order| {
            searched
                .borrow_mut()
                .push((name.to_string(), order.to_string()))
        }
    });
    ui.on_search_order_changed({
        let picked = picked.clone();
        move |order| picked.borrow_mut().push(order.to_string())
    });
    (searched, picked)
}

#[test]
fn filters_are_picked_and_reset_by_keyboard() {
    let (ui, time) = open("search-results");
    ui.set_search_order("name".into());
    settle(&time);
    let searched = searches(&ui);
    let asked = |index: usize| searched.borrow()[index].clone();

    // From the search field: its ✕, Search, then Country: Enter opens its
    // list, with the text box ready
    press_times(&ui, &time, Key::Tab, 3);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(ui.get_filter_kind(), "country");
    type_text(&ui, &time, "united k");
    let found: Vec<String> = ui
        .get_filter_entries()
        .iter()
        .map(|entry| entry.name.to_string())
        .collect();
    assert_eq!(found, ["United Kingdom"]);
    // Enter in the text box picks the first match
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(asked(0), ("GB".to_string(), String::new()));
    assert!(ui.get_dialog_open());

    // The focus is back on Country: its ✕, then Genre. Down opens the
    // list too; in it, Down goes from the text box to Any genre, on to
    // Classical (the most stations first) and to Jazz
    press_times(&ui, &time, Key::Tab, 2);
    press(&ui, Key::DownArrow);
    settle(&time);
    assert_eq!(ui.get_filter_kind(), "genre");
    press_times(&ui, &time, Key::DownArrow, 3);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(asked(1), ("GB".to_string(), "jazz".to_string()));

    // Genre's ✕, then Reset
    press_times(&ui, &time, Key::Tab, 2);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(asked(2), (String::new(), String::new()));
    assert_eq!(searched.borrow().len(), 3);
    // The order is no filter: Reset left it alone
    assert_eq!(ui.get_search_order(), "name");
    // Reset went away with the focus on it: Esc still closes
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn the_order_is_picked_by_keyboard_and_searches_again() {
    let (ui, time) = open("search-results");
    let (searched, picked) = orders(&ui);

    // From the search field: its ✕, Search, Country, Genre, the order.
    // Enter opens its list on the order in force; Down, Enter picks the next
    press_times(&ui, &time, Key::Tab, 5);
    press(&ui, Key::Return);
    settle(&time);
    press(&ui, Key::DownArrow);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*picked.borrow(), ["name"]);
    assert_eq!(
        *searched.borrow(),
        [("jazz".to_string(), "name".to_string())]
    );
    assert_eq!(ui.get_search_order(), "name");

    // The focus is back on the pill. A name is typed, so the list has a
    // third row: Most played
    press(&ui, Key::DownArrow);
    settle(&time);
    press(&ui, Key::End);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*picked.borrow(), ["name", "most-played"]);
    assert_eq!(searched.borrow()[1].1, "most-played");

    // Esc closes the list only, and picks nothing
    press(&ui, Key::Return);
    settle(&time);
    press(&ui, Key::Escape);
    settle(&time);
    assert!(ui.get_dialog_open());
    assert_eq!(picked.borrow().len(), 2);
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn most_played_is_offered_only_with_a_name() {
    let (ui, time) = open("search-popular");
    let (searched, picked) = orders(&ui);

    // Back from the empty search field: Close, the list, the order. Its
    // list ends with Name, A to Z
    press_times(&ui, &time, Key::Backtab, 3);
    press(&ui, Key::Return);
    settle(&time);
    press(&ui, Key::End);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*picked.borrow(), ["name"]);
    assert_eq!(*searched.borrow(), [(String::new(), "name".to_string())]);
}

#[test]
fn try_again_under_the_list_leaves_the_focus_in_the_dialog() {
    let (ui, time) = open("search-next-page-error");
    let retried = Rc::new(Cell::new(0));
    ui.on_retry_browse({
        let retried = retried.clone();
        let ui = ui.as_weak();
        move || {
            retried.set(retried.get() + 1);
            // As the window does: the error goes while the page loads
            ui.unwrap().set_search_error("".into());
        }
    });

    // From the search field: its ✕, Search, Country and its ✕, Genre and
    // its ✕, Reset, the order, the list, then Try Again in the bar
    press_times(&ui, &time, Key::Tab, 10);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(retried.get(), 1);
    // The bar went away with the focus on its button: Esc still closes
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn a_retry_on_its_own_leaves_the_focus_in_the_dialog() {
    let (ui, time) = open("search-next-page-error");
    let retried = Rc::new(Cell::new(0));
    ui.on_retry_browse({
        let retried = retried.clone();
        let ui = ui.as_weak();
        move || {
            retried.set(retried.get() + 1);
            ui.unwrap().set_search_error("".into());
        }
    });

    // Try Again has the focus when the countdown runs out
    press_times(&ui, &time, Key::Tab, 10);
    ui.set_search_retry_in(1);
    for _ in 0..4 {
        settle(&time);
    }
    assert_eq!(retried.get(), 1);
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn esc_closes_a_filter_list_and_leaves_the_dialog() {
    let (ui, time) = open("search-results");
    let searched = searches(&ui);

    // From the search field: its ✕, Search, Country
    press_times(&ui, &time, Key::Tab, 3);
    press(&ui, Key::Return);
    settle(&time);
    type_text(&ui, &time, "fr");
    assert_eq!(ui.get_filter_entries().row_count(), 1);
    press(&ui, Key::Escape);
    settle(&time);
    assert!(ui.get_dialog_open(), "Esc closed the list only");
    assert!(searched.borrow().is_empty(), "nothing was picked");

    // Opened again, the list is whole: the text typed before is gone.
    // Up from the first row goes back to the text box, where Enter picks
    // nothing while nothing is typed
    press(&ui, Key::Return);
    settle(&time);
    assert!(ui.get_filter_entries().row_count() > 1);
    press_times(&ui, &time, Key::DownArrow, 1);
    press(&ui, Key::UpArrow);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert!(searched.borrow().is_empty());

    press(&ui, Key::Escape);
    settle(&time);
    assert!(ui.get_dialog_open());
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn a_filter_list_reaches_the_40th_country_by_keyboard() {
    let (ui, time) = open("search-results");
    ui.on_load_filter_entries({
        let ui = ui.as_weak();
        move |kind| {
            crate::browse_ui::keep_filter_entries(
                &kind,
                (0..60)
                    .map(|index| FilterEntry {
                        name: format!("Country {:02}", index + 1).into(),
                        code: format!("C{}", index + 1).into(),
                        station_count: 10,
                        flag: Image::default(),
                    })
                    .collect(),
            );
            crate::browse_ui::show_filter_entries(&ui.unwrap());
        }
    });
    let searched = searches(&ui);

    press_times(&ui, &time, Key::Tab, 3);
    press(&ui, Key::Return);
    settle(&time);
    // The text box has the focus: Down goes to "Any country", then 40
    // more to the 40th country
    press_times(&ui, &time, Key::DownArrow, 41);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*searched.borrow(), [("C40".to_string(), String::new())]);

    // Page Down and End move in the list too
    press(&ui, Key::Return);
    settle(&time);
    press(&ui, Key::DownArrow);
    settle(&time);
    press(&ui, Key::End);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(searched.borrow()[1].0, "C60");
}

#[test]
fn undo_is_offered_in_search_and_taken_with_ctrl_z() {
    let (ui, time) = open("search-results");
    let undone = Rc::new(Cell::new(0));
    ui.on_undo_remove_favorite({
        let undone = undone.clone();
        let ui = ui.as_weak();
        move || {
            undone.set(undone.get() + 1);
            ui.unwrap().set_favorite_undo(0);
        }
    });
    let ctrl_z = || {
        let control = SharedString::from(Key::Control);
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: control.clone(),
        });
        type_text(&ui, &time, "z");
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: control });
        settle(&time);
    };

    // Nothing was removed: Ctrl+Z is the search field's own
    ctrl_z();
    assert_eq!(undone.get(), 0);

    // A favorite was un-starred: the offer shows here, and Ctrl+Z takes it
    ui.set_favorite_undo(1);
    settle(&time);
    ctrl_z();
    assert_eq!(undone.get(), 1);

    // Offered again, its Undo button is a Tab stop after the list: the
    // field's ✕, Search, Country, Genre, the order, the list, Undo
    ui.set_favorite_undo(2);
    settle(&time);
    press_times(&ui, &time, Key::Tab, 7);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(undone.get(), 2);
    // The offer went away with the focus in it: Esc still closes
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn favorites_are_one_tab_stop_on_the_highlighted_row() {
    let (ui, time) = open("main-stopped");
    ui.on_locate_favorite(|model, highlighted, playing, action, page| {
        crate::shortcuts::favorite_highlight(
            model.iter().map(|station| station.url),
            highlighted.as_str(),
            playing.as_str(),
            action,
            page.max(0) as usize,
        )
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
    });
    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    ui.on_play_favorite({
        let played = played.clone();
        move |station| played.borrow_mut().push(station.name.to_string())
    });
    let names: Vec<String> = ui
        .get_favorites_list()
        .iter()
        .map(|station| station.name.to_string())
        .collect();

    // Arrows from anywhere in the window highlight a row and the list
    // takes the focus, so the next arrow and Enter are the list's own
    press_times(&ui, &time, Key::DownArrow, 3);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*played.borrow(), [names[2].clone()]);

    // Away and back by Tab: the list is one stop, on the highlighted row,
    // and Space plays it like any focused button
    press(&ui, Key::Tab);
    settle(&time);
    press(&ui, Key::Backtab);
    settle(&time);
    type_text(&ui, &time, " ");
    assert_eq!(*played.borrow(), [names[2].clone(), names[2].clone()]);
    press(&ui, Key::End);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(played.borrow()[2], *names.last().unwrap());

    // With a dialog open nothing in the list takes keys
    ui.invoke_snapshot_open("about".into(), "".into());
    settle(&time);
    assert!(ui.get_dialog_open());
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(played.borrow().len(), 3);
}

/// The pill row's pixels in the smallest window (the band between the
/// search field and the results)
fn pill_row(window: &MinimalSoftwareWindow, pixels: &mut SharedPixelBuffer<Rgb8Pixel>) -> Vec<u8> {
    paint(window, pixels);
    let width = pixels.width() as usize;
    pixels.as_slice()[width * 145..width * 185]
        .iter()
        .flat_map(|pixel| [pixel.r, pixel.g, pixel.b])
        .collect()
}

#[test]
fn the_pill_row_scrolls_sideways_with_the_wheel_and_with_tab() {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let options = Options {
        theme: Theme::Dark,
        ..Options::default()
    };
    // The longest pills in the smallest window: the order is cut off
    let shot = SHOTS
        .iter()
        .find(|candidate| candidate.name == "search-long-filters-min")
        .expect("the shot exists");
    let Staged {
        ui,
        window,
        mut pixels,
    } = stage(&made, shot, "dark", &options).expect("the screen opens");
    settle(&time);
    // The pointer rests on the row throughout (what is under it lights up)
    let position = slint::LogicalPosition::new(300.0, 165.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    settle(&time);
    let at_start = pill_row(&window, &mut pixels);

    let wheel = |delta_y: f32| {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y,
        });
        settle(&time);
    };
    wheel(-60.0);
    let scrolled = pill_row(&window, &mut pixels);
    assert!(scrolled != at_start, "the wheel moved the row");
    // It stops at the row's end, and comes back to its start
    wheel(-2000.0);
    let at_end = pill_row(&window, &mut pixels);
    wheel(-60.0);
    assert!(pill_row(&window, &mut pixels) == at_end);
    wheel(4000.0);
    assert!(pill_row(&window, &mut pixels) == at_start);

    // Tab to the order (cut off at the start) brings it into view: the
    // row is at its end again, with the focus ring on the pill
    press_times(&ui, &time, Key::Tab, SORT_PILL_TABS);
    let on_order = pill_row(&window, &mut pixels);
    assert!(on_order != at_start && on_order != at_end);
    // Without the ring it is the row at its end: Shift+Tab to Reset, which
    // is in view, leaves the row where it is
    wheel(4000.0);
    press(&ui, Key::Tab);
    settle(&time);
    press_times(&ui, &time, Key::Backtab, 1);
    let back_on_order = pill_row(&window, &mut pixels);
    assert!(
        back_on_order == on_order,
        "Tab back to the order shows it again"
    );
}

/// The window showing `shot` in a window of its own size
fn open_sized(shot: &str, width: f32, height: f32, touch: bool) -> (App, Rc<Cell<Duration>>) {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let options = Options {
        theme: Theme::Dark,
        scale: Some(0.5),
        size: Size::Exact(width, height),
        touch,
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

/// Every search asked for, as (name, country code, genre slug, order)
type Asked = Rc<RefCell<Vec<[String; 4]>>>;

fn all_searches(ui: &App) -> Asked {
    let searched = Asked::default();
    ui.on_search_stations({
        let searched = searched.clone();
        move |name, country, genre, order| {
            searched
                .borrow_mut()
                .push([name, country, genre, order].map(|part| part.to_string()))
        }
    });
    searched
}

fn top_names(entries: ModelRc<FilterEntry>) -> Vec<String> {
    entries.iter().map(|entry| entry.name.to_string()).collect()
}

#[test]
fn the_side_panel_is_used_by_keyboard() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    // Its picks: the five with the most stations, most first
    assert_eq!(
        top_names(ui.get_top_countries()),
        [
            "United States",
            "Germany",
            "France",
            "United Kingdom",
            "Greece"
        ]
    );
    assert_eq!(
        top_names(ui.get_top_genres()),
        ["Classical", "Jazz", "Hip Hop", "Soul", "Blues"]
    );
    let searched = all_searches(&ui);
    let last = |what: &str| {
        let asked = searched.borrow().last().cloned().expect(what);
        (asked[1].clone(), asked[2].clone(), asked[3].clone())
    };
    let picked = |country: &str, genre: &str| {
        (
            country.to_string(),
            genre.to_string(),
            "popular".to_string(),
        )
    };
    let count = || searched.borrow().len();

    // From the search field: its ✕, Search, the three orders, the Country
    // head, then the countries, on the first. Enter picks it
    press_times(&ui, &time, Key::Tab, 7);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(last("a country"), picked("US", ""));
    // Down, Enter: another one instead
    press(&ui, Key::DownArrow);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(last("another country"), picked("DE", ""));
    // Enter on the one in force clears it
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(last("no country"), picked("", ""));
    assert_eq!(count(), 3, "one list for each pick");

    // Tab: More countries. Enter opens Country in place, its find box with
    // the focus; a country that is not among the five is picked by typing,
    // at once
    press(&ui, Key::Tab);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(ui.get_filter_kind(), "country");
    type_text(&ui, &time, "portu");
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(last("a country from the list"), picked("PT", ""));
    assert_eq!(count(), 4);
    // The section stays open, the text selected: what is typed next
    // replaces it
    type_text(&ui, &time, "germ");
    assert_eq!(ui.get_filter_entries_text(), "germ");
    // Down into the list, Enter: picked at once
    press(&ui, Key::DownArrow);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(last("a country from the rows"), picked("DE", ""));
    assert_eq!(count(), 5);
    // Again on the one in force: nothing to do
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(count(), 5);
    // A letter in the rows goes to the find box
    type_text(&ui, &time, "a");
    assert_eq!(ui.get_filter_entries_text(), "germa");
    // Esc clears the text, a second Esc closes the section
    press(&ui, Key::Escape);
    settle(&time);
    assert_eq!(ui.get_filter_entries_text(), "");
    assert!(ui.get_dialog_open());
    press(&ui, Key::Escape);
    settle(&time);
    assert!(ui.get_dialog_open());
    // The Country head has the focus: Enter opens the section again, on
    // an empty find box
    press(&ui, Key::Return);
    settle(&time);
    type_text(&ui, &time, "fr");
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(last("France"), picked("FR", ""));
    press_times(&ui, &time, Key::Escape, 2);

    // Closed again. The Country head, its picks, More countries, then the
    // Genre head: Enter opens it; Down from the find box is Any genre, then
    // Classical (most stations first)
    press_times(&ui, &time, Key::Tab, 3);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(ui.get_filter_kind(), "genre");
    press_times(&ui, &time, Key::DownArrow, 2);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(last("a genre"), picked("FR", "classical"));

    // Back to the Country head (closed to one line above): Enter opens
    // Country and closes Genre. Esc closes Country, and Esc on its head
    // closes the dialog.
    // (from the rows: the find box, the Genre head, the Country head)
    press_times(&ui, &time, Key::Backtab, 3);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(ui.get_filter_kind(), "country");
    press(&ui, Key::Escape);
    settle(&time);
    assert!(ui.get_dialog_open());
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn a_chip_removed_by_keyboard_hands_the_focus_on() {
    let (ui, time) = open_sized("search-filtered", 1200.0, 800.0, false);
    let searched = all_searches(&ui);
    // From the search field: its ✕, Search, the country chip's ✕
    press_times(&ui, &time, Key::Tab, 3);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(
        *searched.borrow(),
        [["jazz", "", "jazz", "popular"].map(String::from)]
    );
    // The genre chip's ✕ has the focus now: Space removes it too
    press(&ui, Key::Space);
    settle(&time);
    assert_eq!(searched.borrow().len(), 2);
    assert_eq!(searched.borrow()[1][2], "");
    // The last chip went: the search field has the focus, Esc closes
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn a_section_left_open_is_closed_by_a_narrower_window() {
    let (ui, time) = open_sized("search-filtered", 1200.0, 800.0, false);
    let searched = all_searches(&ui);
    // From the search field: its ✕, Search, the two chips, Clear All, the
    // three orders, then the Country head: open it and type
    press_times(&ui, &time, Key::Tab, 9);
    press(&ui, Key::Return);
    settle(&time);
    type_text(&ui, &time, "uni");
    assert_eq!(ui.get_filter_entries_text(), "uni");

    // The window narrows: the filters stay, the find text goes, and the
    // search field has the focus (Enter there searches nothing new)
    ui.window().set_size(LogicalSize::new(800.0, 600.0));
    settle(&time);
    assert_eq!(ui.get_filter_entries_text(), "");
    assert_eq!(
        (ui.get_browse_country(), ui.get_browse_genre()),
        ("GB".into(), "jazz".into())
    );
    // Wide again: both sections closed. Tab nine times lands on the Country
    // head again, and once more on the countries (not a find box, which
    // an open section would have there): Down, Enter picks Germany
    ui.window().set_size(LogicalSize::new(1200.0, 800.0));
    settle(&time);
    assert!(searched.borrow().is_empty(), "nothing new to search");
    press_times(&ui, &time, Key::Tab, 10);
    press(&ui, Key::DownArrow);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(
        searched.borrow().last().map(|asked| asked[1].clone()),
        Some("DE".into())
    );
    assert_eq!(searched.borrow().len(), 1, "one list for the pick");
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn the_order_is_one_click_in_a_wide_window() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    let searched = all_searches(&ui);
    let orders = Rc::new(RefCell::new(Vec::<String>::new()));
    ui.on_search_order_changed({
        let orders = orders.clone();
        move |order| orders.borrow_mut().push(order.to_string())
    });
    // From the search field: its ✕, Search, then the orders. A name is
    // typed, so all three can be picked.
    press_times(&ui, &time, Key::Tab, 4);
    press(&ui, Key::Return);
    settle(&time);
    press(&ui, Key::Tab);
    settle(&time);
    press(&ui, Key::Space);
    settle(&time);
    assert_eq!(*orders.borrow(), ["name", "most-played"]);
    assert_eq!(
        searched.borrow().last().map(|asked| asked[3].clone()),
        Some("most-played".to_string())
    );
    // The order in force again: nothing to do
    let searches = searched.borrow().len();
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(searched.borrow().len(), searches);
    // Back to A to Z: one key again
    press(&ui, Key::Backtab);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*orders.borrow(), ["name", "most-played", "name"]);
}

#[test]
fn clear_all_in_the_top_bar_leaves_the_order() {
    let (ui, time) = open_sized("search-filtered", 1200.0, 800.0, false);
    ui.set_search_order("name".into());
    settle(&time);
    let searched = all_searches(&ui);

    // From the search field: its ✕, Search, the two chips' ✕, Clear All
    press_times(&ui, &time, Key::Tab, 5);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(
        *searched.borrow(),
        [["jazz", "", "", "name"].map(String::from)]
    );
    assert_eq!(ui.get_search_order(), "name");
    // Clear All went away with the focus on it: Esc still closes
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn a_window_resized_across_the_width_keeps_its_filters_and_order() {
    let (ui, time) = open("search-filtered");
    ui.set_search_order("name".into());
    settle(&time);
    let searched = all_searches(&ui);
    let kept = ["jazz", "GB", "jazz", "name"].map(String::from);
    // The pills: no side panel has asked for its picks
    assert_eq!(ui.get_top_countries().row_count(), 0);

    // The focus on the Country pill, which goes away as the window widens
    press_times(&ui, &time, Key::Tab, 3);
    ui.window().set_size(LogicalSize::new(1200.0, 800.0));
    settle(&time);
    // The search field has the focus: Enter searches, with what was set
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(ui.get_top_countries().row_count(), 5, "the panel shows");
    assert_eq!(*searched.borrow(), std::slice::from_ref(&kept));

    // The focus on a chip's ✕ over the results, and back to the pills
    press_times(&ui, &time, Key::Tab, 3);
    ui.window().set_size(LogicalSize::new(800.0, 600.0));
    settle(&time);
    // The filters and the order stay. Enter asks for nothing more: that
    // list is on screen (search as you type would have asked for it)
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*searched.borrow(), [kept]);
    assert_eq!(
        (ui.get_browse_country(), ui.get_browse_genre()),
        ("GB".into(), "jazz".into())
    );
    assert_eq!(ui.get_search_order(), "name");
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn finger_sizes_keep_the_pills_in_a_wide_window() {
    // The kiosk build on a screen wider than any Pi panel
    let (ui, time) = open_sized("search-results", 1920.0, 1080.0, true);
    assert_eq!(
        ui.get_top_countries().row_count(),
        0,
        "no side panel asked for its picks"
    );
    // From the field: its ✕, Search, Country, Genre, the order: a pill
    let (searched, picked) = orders(&ui);
    press_times(&ui, &time, Key::Tab, 5);
    press(&ui, Key::Return);
    settle(&time);
    press(&ui, Key::DownArrow);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(*picked.borrow(), ["name"]);
    assert_eq!(searched.borrow().len(), 1);
}

/// Click down the panel from `y`, 10 px at a time, until a search is asked
/// for (or the panel's foot is passed); the `y` that did it
fn click_down_until_a_search(ui: &App, time: &Cell<Duration>, searched: &Asked, mut y: f32) -> f32 {
    let button = slint::platform::PointerEventButton::Left;
    let before = searched.borrow().len();
    while searched.borrow().len() == before && y < 700.0 {
        click_at(ui, time, button, y);
        y += 10.0;
    }
    y - 10.0
}

fn click_at(ui: &App, time: &Cell<Duration>, button: slint::platform::PointerEventButton, y: f32) {
    let position = slint::LogicalPosition::new(180.0, y);
    let window = ui.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    settle(time);
}

/// Where the Country head of the side panel is, found by clicking down
/// the panel until one opens the section; that click closes it again
fn country_head_y(ui: &App, time: &Cell<Duration>) -> f32 {
    let button = slint::platform::PointerEventButton::Left;
    let mut y = 150.0;
    while ui.get_filter_kind() != "country" {
        assert!(y < 400.0, "a head under the field");
        click_at(ui, time, button, y);
        y += 4.0;
    }
    y -= 4.0;
    click_at(ui, time, button, y);
    y
}

#[test]
fn a_click_on_a_pick_in_the_side_panel_sets_the_filter() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    let searched = all_searches(&ui);
    // Under the Country head (32 px), until a click lands on a country
    let head = country_head_y(&ui, &time);
    assert!(searched.borrow().is_empty(), "the head searches nothing");
    click_down_until_a_search(&ui, &time, &searched, head + 30.0);
    assert!(ui.get_dialog_open(), "the clicks were inside the dialog");
    let asked = searched.borrow().first().cloned().expect("a pick");
    assert_eq!(asked[0], "jazz");
    assert_ne!(asked[1], "", "a country is set");
    assert_eq!(asked[2], "");
}

#[test]
fn a_click_in_an_open_section_filters_at_once_and_leaves_it_open() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    let searched = all_searches(&ui);
    let button = slint::platform::PointerEventButton::Left;
    let head = country_head_y(&ui, &time);
    // Genre opens (as the snapshot tool opens it). Country closes to its
    // head above it; under the two heads come the find box and Any genre.
    ui.set_snapshot_overlay("more-genre".into());
    settle(&time);
    assert_eq!(ui.get_filter_kind(), "genre");
    assert!(searched.borrow().is_empty(), "opening searches nothing");
    // Clicks down the open list, past Any genre (in force: a click on it
    // does nothing), until one sets a genre: one new list
    let y = click_down_until_a_search(&ui, &time, &searched, head + 120.0);
    assert_eq!(searched.borrow().len(), 1, "one new list");
    let genre = searched.borrow()[0][2].clone();
    assert_ne!(genre, "", "a genre is set");
    assert_eq!(searched.borrow()[0][1], "", "no country");
    // The section is still open and its rows where they were: the same
    // row again is the one in force, so nothing more is asked for (a double
    // click is harmless); the next row down picks another genre
    click_at(&ui, &time, button, y);
    assert_eq!(searched.borrow().len(), 1);
    click_at(&ui, &time, button, y + 28.0);
    assert_eq!(searched.borrow().len(), 2);
    assert_ne!(searched.borrow()[1][2], genre);
    assert_eq!(ui.get_filter_kind(), "genre");
}

#[test]
fn a_section_closed_by_a_click_on_its_head_leaves_the_focus_there() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    // Opened by a click (the find box takes the focus), closed by another
    country_head_y(&ui, &time);
    // The head has the focus: Enter opens the section again, and what is
    // typed goes to its find box
    press(&ui, Key::Return);
    settle(&time);
    type_text(&ui, &time, "fr");
    assert_eq!(ui.get_filter_entries_text(), "fr");
    // Esc clears it, Esc closes the section, Esc on the head closes the
    // dialog
    press_times(&ui, &time, Key::Escape, 2);
    assert!(ui.get_dialog_open());
    press(&ui, Key::Escape);
    settle(&time);
    assert!(!ui.get_dialog_open());
}

#[test]
fn down_from_the_search_field_goes_into_the_results_in_a_wide_window() {
    let (ui, time) = open_sized("search-filtered", 1200.0, 800.0, false);
    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    ui.on_play_station({
        let played = played.clone();
        move |station| played.borrow_mut().push(station.name.to_string())
    });
    // Past the chips, Clear All, the orders and the panel: Down from the
    // field is the first result, Down again the second
    press_times(&ui, &time, Key::DownArrow, 2);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(played.borrow().len(), 1);
    let second = ui
        .get_search_results()
        .row_data(1)
        .expect("a second result");
    assert_eq!(played.borrow()[0], second.name.as_str());
}

/// The order's picker shows the order in force also after a click in it:
/// Most played falls back to Best match when the name is cleared, so Best
/// match there is the one in force and a click on it asks for nothing.
#[test]
fn most_played_in_the_picker_falls_back_when_the_name_is_cleared() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    let searched = all_searches(&ui);
    let orders = Rc::new(RefCell::new(Vec::<String>::new()));
    ui.on_search_order_changed({
        let orders = orders.clone();
        move |order| orders.borrow_mut().push(order.to_string())
    });
    let click = |x: f32, y: f32| {
        let button = slint::platform::PointerEventButton::Left;
        let position = slint::LogicalPosition::new(x, y);
        let window = ui.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        settle(&time);
    };
    // The picker ends the row over the results (the card is 1080 px wide,
    // 20 px inside it; each order is 84 px): down that row's end until a
    // click lands on Most played
    let (best_match, a_to_z, most_played) = (904.0, 990.0, 1076.0);
    let mut y = 120.0;
    while orders.borrow().is_empty() {
        assert!(y < 260.0, "the picker is under the search field");
        click(most_played, y);
        y += 4.0;
    }
    let y = y - 4.0 + 6.0;
    assert_eq!(*orders.borrow(), ["most-played"]);
    let searches = searched.borrow().len();
    // The name goes: Best match is the order in force, and shown so
    ui.set_browse_query("".into());
    settle(&time);
    click(best_match, y);
    assert_eq!(*orders.borrow(), ["most-played"], "Best match is in force");
    assert_eq!(searched.borrow().len(), searches);
    // Most played is greyed
    click(most_played, y);
    assert_eq!(orders.borrow().len(), 1);
    // A to Z is still one click
    click(a_to_z, y);
    assert_eq!(*orders.borrow(), ["most-played", "name"]);
    assert_eq!(searched.borrow().len(), searches + 1);
}

/// In the rows of an open section a digit goes to the find box as a
/// letter does ("80s")
#[test]
fn a_digit_in_an_open_sections_rows_goes_to_the_find_box() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    // From the search field: its ✕, Search, the three orders, the Country
    // head: Enter opens it; Down goes into the rows
    press_times(&ui, &time, Key::Tab, 6);
    press(&ui, Key::Return);
    settle(&time);
    press(&ui, Key::DownArrow);
    settle(&time);
    type_text(&ui, &time, "8");
    assert_eq!(ui.get_filter_entries_text(), "8");
    // The find box has the caret now
    type_text(&ui, &time, "0s");
    assert_eq!(ui.get_filter_entries_text(), "80s");
}

/// A click on the head of an open section closes it and leaves the caret
/// in the search field, if it was there: the name can be typed on
#[test]
fn a_section_closed_by_a_click_leaves_the_caret_in_the_search_field() {
    let (ui, time) = open_sized("search-results", 1200.0, 800.0, false);
    let button = slint::platform::PointerEventButton::Left;
    let head = country_head_y(&ui, &time);
    click_at(&ui, &time, button, head);
    assert_eq!(ui.get_filter_kind(), "country");
    type_text(&ui, &time, "fr");
    assert_eq!(ui.get_filter_entries_text(), "fr");
    // Back from the find box: the head, the three orders, Search, the
    // field's ✕, the field
    press_times(&ui, &time, Key::Backtab, 7);
    // (the name is selected when Tab brings the caret, and the text typed
    // replaces it; on a Mac Slint leaves it unselected, with the caret at
    // its end, and the text typed follows it)
    let name = if cfg!(target_vendor = "apple") {
        ui.get_browse_query().to_string()
    } else {
        String::new()
    };
    type_text(&ui, &time, "x");
    assert_eq!(ui.get_browse_query(), format!("{name}x"));
    click_at(&ui, &time, button, head);
    assert_eq!(ui.get_filter_entries_text(), "", "the section closed");
    type_text(&ui, &time, "y");
    assert_eq!(ui.get_browse_query(), format!("{name}xy"));
}

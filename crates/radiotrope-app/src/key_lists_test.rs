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
        })
        .collect()
}

#[test]
fn search_results_reach_row_40_the_next_page_and_the_star_by_keyboard() {
    let (ui, time) = open("search-results");
    let stations = Rc::new(VecModel::from(results(0..60)));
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
            for station in results(60..80) {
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
    assert_eq!(pages.get(), 0, "row 40 of 60 is not near the end yet");

    type_text(&ui, &time, "f");
    assert_eq!(*starred.borrow(), ["Station 40"]);

    // Page Down moves by less than a screen; End loads the next page
    press(&ui, Key::PageDown);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    let after_page = played.borrow()[1].clone();
    assert!(
        after_page != "Station 40" && after_page != "Station 60",
        "Page Down went to {after_page}"
    );

    press(&ui, Key::End);
    settle(&time);
    assert_eq!(pages.get(), 1, "the last row asks for the next page");
    press(&ui, Key::End);
    settle(&time);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(played.borrow()[2], "Station 80");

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
    // Ambient and to Blues
    press_times(&ui, &time, Key::Tab, 2);
    press(&ui, Key::DownArrow);
    settle(&time);
    assert_eq!(ui.get_filter_kind(), "genre");
    press_times(&ui, &time, Key::DownArrow, 3);
    press(&ui, Key::Return);
    settle(&time);
    assert_eq!(asked(1), ("GB".to_string(), "blues".to_string()));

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

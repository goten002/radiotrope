// On Windows the release build is a GUI program, so no console window opens
// next to it. Debug builds keep the console for their logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod about_ui;
mod agents_ui;
mod app;
mod args;
#[cfg(feature = "desktop")]
mod autostart;
mod browse_ui;
mod caches;
mod context;
mod control;
mod favorites_list;
mod favorites_ui;
#[cfg(any(test, feature = "ui-snapshots"))]
mod headless;
// The desktop app's renderer with no screen, for the label tests
#[cfg(all(test, target_os = "linux", feature = "desktop"))]
mod headless_femtovg;
mod import_ui;
mod instance;
mod log_file;
#[cfg(all(target_os = "macos", feature = "desktop"))]
mod macos_app;
mod mcp;
#[cfg(feature = "desktop")]
mod media;
// Playlists opened with the app: only macOS hands them over (the tests run
// everywhere)
#[cfg(all(feature = "desktop", any(test, target_os = "macos")))]
mod open_file;
mod player_ui;
mod quit_ui;
mod recording_ui;
mod remote;
mod remote_ui;
mod renderer;
mod row_logos;
mod schedule_ui;
mod search_pages;
mod shortcuts;
mod stats_ui;
mod stream_edit;
#[cfg(feature = "desktop")]
mod tray;
mod ui_thread;
mod update_ui;
mod view_options;
mod viz_ui;
mod window_settings;
// The tests open every screen of the snapshot tool
#[cfg(any(test, feature = "ui-snapshots"))]
#[cfg_attr(not(feature = "ui-snapshots"), allow(dead_code))]
mod ui_snapshots;
#[cfg(feature = "embedded")]
mod wifi_ui;
#[cfg(feature = "desktop")]
mod window_frame;
#[cfg(windows)]
mod windows_console;

slint::include_modules!();

#[cfg(test)]
mod native_menu_test;

#[cfg(test)]
mod filter_body_test;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use crossbeam_channel::bounded;
use slint::Model;

use radiotrope::audio::{AudioAnalysis, CrackleLevel, HissLevel, LevelTarget, SharedStats};

use radiotrope_app::config::ui::{SHUTDOWN_GRACE, SHUTDOWN_SEND_TIMEOUT};
use radiotrope_app::data::favorites::FavoritesManager;
use radiotrope_app::network::browse_logos::BrowseLogos;
use radiotrope_app::network::logo::LogoService;

use app::controller::AppController;
use app::listening::ListenSession;
use app::state::AppSnapshot;
use app::ui_sender::UiSender;
use args::Args;
use caches::{migrate_logo_ids, prune_caches_daily};
use context::{lock, AppContext};
use favorites_list::refresh_favorites;
use favorites_ui::{credit_listening, show_edited_favorite, EditedFavorite};
use recording_ui::save_recording_settings;
use window_settings::save_settings_at_exit;

// What the snapshot tool takes from the crate root
#[cfg(any(test, feature = "ui-snapshots"))]
pub(crate) use about_ui::{author_names, license_label};
#[cfg(any(test, feature = "ui-snapshots"))]
pub(crate) use agents_ui::show_agent_lines_for;
#[cfg(any(test, feature = "ui-snapshots"))]
pub(crate) use browse_ui::flag_image;
#[cfg(any(test, feature = "ui-snapshots"))]
pub(crate) use player_ui::UNNAMED_STATION;
#[cfg(any(test, feature = "ui-snapshots"))]
pub(crate) use stats_ui::{clear_stats_ui, show_health};
#[cfg(any(test, feature = "ui-snapshots"))]
pub(crate) use window_settings::show_eq_presets;

/// Our crates' messages from info up; other libraries' only when they fail
const DEFAULT_LOG: &str = "error,radiotrope=info";
/// The engine's messages, one line each on stderr. `--log-level` (`level`),
/// `RADIOTROPE_LOG_LEVEL` or `RUST_LOG` change how much (for example
/// `--log-level=debug`). Returns the warning about a bad variable, for
/// [`say_once`]: stderr may yet become the log file.
fn init_logging(level: Option<&str>) -> Option<String> {
    use std::io::Write;
    let filter = radiotrope::log_level::filter_from_env(level, DEFAULT_LOG);
    env_logger::Builder::new()
        .parse_filters(&filter.filter)
        .format(|out, record| writeln!(out, "{}", record.args()))
        .init();
    filter.warning
}

/// Log a warning kept from before stderr was settled, once
fn say_once(warning: &mut Option<String>) {
    if let Some(warning) = warning.take() {
        log::warn!("{warning}");
    }
}

fn main() {
    #[cfg(windows)]
    windows_console::set_up();
    log_file::log_panics();

    let mut args = Args::try_parse().unwrap_or_else(|e| usage_failed(e));
    let mut log_warning = init_logging(args.start.log_level.as_deref());
    // --data-dir: before anything reads a folder. Kept absolute, for the
    // player the relay starts.
    match radiotrope_app::data::storage::use_data_dir(args.start.data_dir.as_deref()) {
        Ok(dir) => args.start.data_dir = dir,
        Err(e) => start_up_failed(&e.to_string()),
    }
    #[cfg(windows)]
    windows_console::log_if_unread();
    // An action keeps the stderr it was started with; a player started
    // from the desktop says it in its log file, below
    if cfg!(windows) || args.actions.mcp || args.actions.quit {
        say_once(&mut log_warning);
    }
    if let Some(kind) = args
        .start
        .aac_decoder
        .as_deref()
        .and_then(radiotrope::audio::AacDecoderKind::from_name)
    {
        radiotrope::audio::prefer_aac_decoder(kind);
    }
    if let Some(mode) = args
        .start
        .updates
        .as_deref()
        .and_then(radiotrope_app::update::Mode::parse)
    {
        radiotrope_app::update::limit_this_run(mode);
    }

    #[cfg(feature = "ui-snapshots")]
    if let Some(out_dir) = args.ui_snapshots {
        say_once(&mut log_warning);
        let options = ui_snapshots::Options {
            theme: args.theme.unwrap_or_default(),
            scale: args.scale,
            size: args.size.unwrap_or_default(),
            touch: args.touch,
            only: args.only,
            accent: args.accent,
        };
        if let Err(error) = ui_snapshots::run(&out_dir, &options) {
            eprintln!("UI snapshots: {error}");
            std::process::exit(1);
        }
        return;
    }

    // `--mcp` relays the agent to the running player and never opens a
    // window of its own
    if args.actions.mcp && !args.actions.standalone {
        std::process::exit(mcp::local::run_relay(&args.start.to_args()));
    }

    // `--quit` closes the running player, e.g. for an installer
    if args.actions.quit {
        std::process::exit(match instance::ask_to_quit() {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("Can't close Radiotrope: {e}");
                1
            }
        });
    }

    // `--start-at-login on|off` (macOS): what View > System Tray > Start at
    // Login does, for scripts and the package's checks
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    if let Some(choice) = args.actions.start_at_login.as_deref() {
        say_once(&mut log_warning);
        std::process::exit(start_at_login_from_the_command_line(choice == "on"));
    }

    // Started from the desktop, with no terminal to read it: the window's
    // messages go to the log file. Not with `--mcp`, whose client reads
    // what we print.
    #[cfg(all(any(free_desktop, target_os = "macos"), feature = "desktop"))]
    if !args.actions.mcp {
        log_file::set_up();
    }
    say_once(&mut log_warning);

    // One player per user; a second launch brings the first one forward.
    // Its start-up options are left out: the player keeps its own.
    // (A link handler is to be registered as `radiotrope -- %u`, so that a
    // link is never read as an option.)
    let instance = if args.actions.standalone {
        None
    } else {
        match instance::acquire() {
            instance::Acquire::Primary(guard) => Some(Arc::new(guard)),
            instance::Acquire::Running => {
                if !args.start.to_args().is_empty() {
                    log::debug!("Radiotrope is already running: this start's options are left out");
                }
                if !instance::ask_to_show() {
                    eprintln!("Radiotrope is already running");
                }
                return;
            }
            instance::Acquire::Unavailable(e) => {
                eprintln!("Single instance check unavailable, agents can't connect: {e}");
                None
            }
        }
    };

    // View > Zoom: before any thread starts, and before the window is made
    view_options::apply_zoom();

    // The renderer: before anything of Slint's is made. After the zoom,
    // whose variable is set while only this thread runs: picking a
    // renderer makes Slint's event loop at once.
    let renderer = renderer::resolve(
        args.start.renderer.as_deref(),
        std::env::var(renderer::VARIABLE).ok().as_deref(),
    );
    if let Err(e) = renderer::apply(&renderer) {
        start_up_failed(&window_error(&e, &renderer));
    }

    // Shared command channel + state
    let (cmd_tx, cmd_rx) = bounded(64);
    // What the UI thread sends never blocks it, even when the controller
    // is stuck
    let ui_tx = UiSender::new(cmd_tx.clone());
    let shared_state = Arc::new(Mutex::new(AppSnapshot::default()));

    // Channel for the engine's analysis Arc (one-shot handshake)
    let (analysis_tx, analysis_rx) = bounded::<Arc<Mutex<AudioAnalysis>>>(1);

    // Channel for the engine's SharedStats (one-shot handshake)
    let (stats_tx, stats_rx) = bounded::<SharedStats>(1);

    // Favorites manager + shared logo service (created early so MCP can use them)
    // A favorites file that can't be read starts an empty list (the file
    // itself is kept aside by the loader), and the logo cache is left alone
    let (favorites, favorites_loaded) = match FavoritesManager::load() {
        Ok(f) => (f, true),
        Err(e) => {
            eprintln!("Favorites: {e}");
            (FavoritesManager::new(), false)
        }
    };
    let favorites = Arc::new(Mutex::new(favorites));
    // Only its web client can fail (a cache folder that can't be made
    // leaves it without one); with no client nothing could be fetched
    let logo_service = match LogoService::new() {
        Ok(service) => Arc::new(service),
        Err(e) => start_up_failed(&format!("Radiotrope can't start its web client: {e}")),
    };
    // Listening time is saved a moment after it is added, on a thread of
    // its own: the UI doesn't wait on the disk once a minute
    // Every recording's cover art, whoever starts it: the window, the
    // schedule, the phone remote or MCP
    let cover_source = recording_ui::cover_source(logo_service.clone());
    let favorites_saver = favorites_ui::start_saver(&favorites);

    // `--mcp --standalone`: serve this agent on stdio, in this process
    if args.actions.mcp {
        let mcp_tx = cmd_tx.clone();
        let mcp_state = shared_state.clone();
        let mcp_favs = favorites.clone();
        std::thread::Builder::new()
            .name("mcp-stdio".into())
            .spawn(move || {
                mcp::server::run(mcp_tx, mcp_state, mcp_favs);
            })
            .expect("Failed to spawn MCP thread");
    }

    // Load settings
    let mut settings = radiotrope_app::data::settings::Settings::load().unwrap_or_default();
    // A preset that has since been renamed or retired: its saved band
    // gains still play, as a custom curve
    settings.eq_preset_name = settings
        .eq_preset_name
        .take()
        .filter(|name| radiotrope::audio::find_preset(name).is_some());
    {
        let mut state = lock(&shared_state);
        state.volume = settings.volume;
        state.is_muted = settings.muted;
        state.eq_gains = settings.eq_gains;
        state.eq_preamp = settings.eq_preamp;
        state.eq_preamp_moved = settings.eq_preamp_moved;
        state.eq_enabled = settings.eq_enabled;
        state.eq_preset_name = settings.eq_preset_name.clone();
        state.match_volume = settings.match_volume;
        state.level_target = LevelTarget::parse(&settings.match_level).unwrap_or_default();
        state.hiss = HissLevel::parse(&settings.hiss_reducer).unwrap_or_default();
        state.crackle = CrackleLevel::parse(&settings.crackle_filter).unwrap_or_default();
        state.hum_filter = settings.hum_filter;
        state.rumble_filter = settings.rumble_filter;
        state.smooth_switching = settings.smooth_switching;
        state.accent_color = settings.accent_color.clone();
        state.recording_setup = app::state::RecordingSetup::from_settings(&settings);
    }

    // Create Slint UI
    let ui = App::new().unwrap_or_else(|e| start_up_failed(&window_error(&e, &renderer)));
    // What the window's handlers share
    let ctx = AppContext {
        ui: ui.as_weak(),
        tx: ui_tx.clone(),
        state: shared_state.clone(),
        favorites: favorites.clone(),
        logos: logo_service.clone(),
    };
    shortcuts::install(&ui);
    // What the menus leave out on macOS (ui/platform/desktop)
    ui.global::<Platform>().set_macos(cfg!(target_os = "macos"));
    // macOS: the menus are in the system's menu bar, not in the window
    // (ui/platform/macos/window.slint). Set before the window is shown,
    // which is when the menu bar is made.
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    {
        ui.global::<NativeMenu>().set_active(true);
        ui.on_bring_all_to_front(macos_app::bring_all_to_front);
    }
    ui.on_locate_favorite(|model, highlighted, playing, action, page| {
        shortcuts::favorite_highlight(
            model.iter().map(|station| station.url),
            highlighted.as_str(),
            playing.as_str(),
            action,
            page.max(0) as usize,
        )
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
    });

    // Wayland app_id / X11 WM_CLASS: desktops match it against the
    // `app.radiotrope.Radiotrope.desktop` file (and its StartupWMClass) to
    // find the icon. A no-op on Windows and macOS.
    let _ = slint::set_xdg_app_id(radiotrope_app::config::APP_ID);

    // Agents (`radiotrope --mcp`) and later launches reach us over a local
    // socket
    let agents = instance.as_ref().map(|instance| {
        let agents = Arc::new(mcp::agents::Agents::new(mcp::tools::RadioTools::new(
            cmd_tx.clone(),
            shared_state.clone(),
            favorites.clone(),
        )));
        let instance = Arc::clone(instance);
        let tools = agents.tools();
        let window = ui.as_weak();
        let show_window: mcp::local::ShowWindow = Arc::new(move || {
            let _ = window.upgrade_in_event_loop(|ui| {
                // A window that is open but covered is raised, which
                // asking for the focus doesn't do on Wayland
                #[cfg(feature = "desktop")]
                if window_frame::raise_shown(ui.window()) {
                    return;
                }
                bring_to_front(ui.window());
            });
        });
        // `radiotrope --quit`: exit as the menu's Quit does
        let quit: mcp::local::QuitApp = Arc::new(|| {
            let _ = slint::invoke_from_event_loop(quit_app);
        });
        std::thread::Builder::new()
            .name("mcp-local".into())
            .spawn(move || {
                mcp::local::serve(&instance, tools, show_window, quit);
            })
            .expect("Failed to spawn MCP thread");
        agents
    });
    // Network agents, when turned on, and the Agents dialog
    let _network_timer = agents_ui::setup(&ui, agents.clone(), &settings);
    let _agents_timer = agents_ui::watch(&ui, agents.as_ref().map(|a| a.tools().presence()));
    // Phones (Radiotrope Remote), when turned on, in the main player only
    let remote = instance.as_ref().map(|_| {
        Arc::new(remote::Remote::new(
            control::Control::new(cmd_tx.clone(), shared_state.clone(), favorites.clone())
                .with_cover_source(cover_source.clone()),
            Some(logo_service.clone()),
            remote_window_hooks(&ui, &favorites, &logo_service, &shared_state),
        ))
    });
    let _remote_timer = remote_ui::setup(&ui, remote, &settings);

    // Initial load of favorites into UI model
    migrate_logo_ids(&favorites, settings.last_station.as_ref(), &logo_service);
    refresh_favorites(&ui, &favorites, &logo_service);

    // The saved settings and the station of the last run
    window_settings::apply(&ui, &settings);
    player_ui::setup_header(&ui, &ctx, settings.last_station.as_ref());

    // Send initial volume/mute to controller so engine starts at the correct level
    {
        ui_tx.send(app::state::AppCommand::SetVolume(settings.volume));
        if settings.muted {
            ui_tx.send(app::state::AppCommand::Mute);
        }
    }

    // Send initial EQ state to controller (which will forward to engine once started)
    for command in app::state::AppCommand::restore_eq(&settings) {
        ui_tx.send(command);
    }
    for command in app::state::AppCommand::restore_sound(&settings) {
        ui_tx.send(command);
    }

    // What the window's controls do
    player_ui::setup(&ui, &ctx);
    // The media keys and the system's media controls, while turned on
    #[cfg(feature = "desktop")]
    media::setup(
        &ui,
        shared_state.clone(),
        logo_service.clone(),
        settings.media_controls,
    );
    favorites_ui::setup(&ui, &ctx);
    window_settings::setup(&ui, &ctx);
    // WiFi settings and Power Off / Restart (Raspberry Pi build only)
    #[cfg(feature = "embedded")]
    wifi_ui::setup(&ui);
    #[cfg(feature = "embedded")]
    wifi_ui::setup_power(&ui);

    about_ui::setup(&ui);
    update_ui::setup(&ui, &settings, &shared_state);
    setup_text_util(&ui);
    recording_ui::setup(&ui, &ctx, &settings, cover_source.clone());
    schedule_ui::setup(&ui, &settings, ui_tx.clone(), shared_state.clone());

    // Logos of the browser rows on screen, kept small on disk
    let browse_logos = Arc::new(BrowseLogos::open());
    // The caches are trimmed now (the logos the favorites lack are being
    // fetched already, and the restored station is in the shared state)
    // and then once a day
    // Favorite logos downloaded again by the daily check show at once
    let logos_refreshed = {
        let ui_weak = ui.as_weak();
        let favorites = favorites.clone();
        let logo_service = logo_service.clone();
        move || {
            let favorites = favorites.clone();
            let logo_service = logo_service.clone();
            let _ = ui_weak.upgrade_in_event_loop(move |ui| {
                refresh_favorites(&ui, &favorites, &logo_service);
            });
        }
    };
    // The directory, asked past the cache, for a station that fails to
    // play (the favorites' monthly check asks it for many at once)
    let directory_lookup = app::controller::fresh_streams::directory_lookup();
    // Favorites that took in streams from the directory are saved and shown
    let favorites_checked = {
        let refresh = logos_refreshed.clone();
        move || {
            favorites_ui::save_favorites();
            refresh();
        }
    };
    prune_caches_daily(
        caches::Upkeep {
            favorites: favorites.clone(),
            favorites_loaded,
            shared_state: shared_state.clone(),
            logo_service: logo_service.clone(),
            browse_logos: browse_logos.clone(),
            api_cache: radiotrope_app::network::ApiCache::open_default(),
            lookup: Some(app::controller::fresh_streams::directory_batch_lookup()),
        },
        logos_refreshed,
        favorites_checked.clone(),
    );
    browse_ui::setup(&ui, &ctx, browse_logos, &settings);
    import_ui::setup(&ui, &ctx);

    // Spawn controller on its own thread
    let ctrl_state = shared_state.clone();
    let ctrl_tx = cmd_tx.clone();
    let schedule_path = radiotrope_app::data::data_path(radiotrope_app::data::schedule::FILE_NAME);
    let play_reporter = app::controller::play_report::reporter(favorites.clone());
    let station_of = app::controller::fallback::favorite_station(favorites.clone());
    let stream_finder = app::controller::fresh_streams::finder(
        favorites.clone(),
        cmd_tx.clone(),
        directory_lookup,
        Arc::new(favorites_checked),
    );
    let controller = std::thread::Builder::new()
        .name("controller".into())
        .spawn(move || {
            let mut ctrl = AppController::new(cmd_rx, ctrl_tx, ctrl_state, analysis_tx, stats_tx)
                .with_cover_source(cover_source)
                .with_play_reporter(play_reporter)
                .with_station_of(station_of)
                .with_stream_finder(stream_finder);
            #[cfg(feature = "desktop")]
            {
                ctrl = ctrl.with_observer(media::observer());
            }
            match schedule_path {
                Ok(path) => ctrl = ctrl.with_schedule(path),
                Err(e) => eprintln!("Schedule unavailable: {e}"),
            }
            ctrl.run();
        })
        .expect("Failed to spawn controller thread");

    // The engine sends its analysis Arc and SharedStats once its audio
    // device is open, which can take a while (a Bluetooth device waking
    // up). The window doesn't wait for them: the timers below pick them up
    // when they come.

    let viz_timer = viz_ui::start_timer(&ui, analysis_rx);
    let engine_stats = stats_ui::setup(&ui, &shared_state, stats_rx, &viz_timer);

    // Listening session of the station playing now, for favorite stats
    let listen_session: std::rc::Rc<std::cell::RefCell<Option<ListenSession>>> = Default::default();
    let listen_favs = favorites.clone();
    let _favorites_timers = favorites_ui::start_timers(&ui, &favorites);
    let _poll_timer = player_ui::start_poll(
        &ui,
        &ctx,
        settings.last_station.as_ref(),
        &viz_timer,
        &engine_stats,
        &listen_session,
        &favorites_saver,
    );

    // Quit like a closed window on SIGTERM (systemd on stop or reboot),
    // SIGINT (Ctrl+C) and SIGHUP (the terminal closed), so the exit below
    // saves and finishes a recording
    #[cfg(unix)]
    quit_on_signals();

    // Closing the window ends the app, or only hides it when View > Close
    // to Tray is on and the tray shows our icon. Closing that would stop a
    // recording or skip a Scheduler entry asks first, as Quit does.
    // On macOS closing always hides, as a Mac app's window does: the app
    // keeps running (and playing), the Dock icon brings the window back,
    // and Quit (Cmd+Q) ends it.
    quit_ui::setup(&ui, &shared_state);
    {
        let ui_weak = ui.as_weak();
        let state = shared_state.clone();
        ui.window().on_close_requested(move || {
            let Some(ui) = ui_weak.upgrade() else {
                quit_app();
                return slint::CloseRequestResponse::HideWindow;
            };
            #[cfg(feature = "desktop")]
            if tray::hides_on_close(&ui) {
                return slint::CloseRequestResponse::HideWindow;
            }
            quit_ui::request_quit(&ui, &state);
            if quit_ui::asking(&ui) {
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                slint::CloseRequestResponse::HideWindow
            }
        });
    }

    // The tray icon, and whether the desktop shows one (GNOME only with
    // the AppIndicator extension)
    #[cfg(feature = "desktop")]
    let start_hidden = {
        let available = tray::host::available();
        ui.set_tray_available(available);
        let ui_weak = ui.as_weak();
        tray::host::watch(move |available| {
            let _ = ui_weak.upgrade_in_event_loop(move |ui| ui.set_tray_available(available));
        });
        tray::start(&ui);
        setup_start_at_login(&ui);
        let start_hidden = settings.start_in_tray && settings.tray_icon && available;
        if start_hidden {
            let ui_weak = ui.as_weak();
            let _ = slint::spawn_local(async move {
                use slint::winit_030::WinitWindowAccessor;
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                if ui.window().winit_window().await.is_ok() {
                    window_frame::drop_hidden_window(ui.window());
                }
            });
        }
        start_hidden
    };
    #[cfg(not(feature = "desktop"))]
    let start_hidden = false;

    // What the exit saves and waits for. Run once: after the event loop,
    // or on macOS from inside it when the system ends the app (logout).
    let finish: ExitWork = {
        let ui = ui.clone_strong();
        let work: Box<dyn FnOnce()> = Box::new(move || {
            // Tell the controller first, so a recording starts finishing
            // while the rest is saved. A controller stuck on its audio
            // device doesn't take it, and isn't waited for.
            let shutdown_sent = ui_tx.shutdown(SHUTDOWN_SEND_TIMEOUT);
            let deadline = Instant::now() + SHUTDOWN_GRACE;

            // Credit the session still playing at exit, and save what is
            // waiting to be saved
            if let Some(session) = listen_session.borrow_mut().take() {
                credit_listening(&ui, &listen_favs, &favorites_saver, session);
            }
            favorites_ui::save_at_exit(&favorites, &favorites_saver);

            // Final save before shutdown
            save_settings_at_exit(&shared_state, &ui);

            // Give the controller time to finish a recording in progress,
            // so the end of the file is written before the process exits
            while shutdown_sent && !controller.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        std::rc::Rc::new(std::cell::Cell::new(Some(work)))
    };

    // macOS: Quit in the menu bar and the Dock, Cmd+Q and logout go
    // through this exit too
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    quit_as_macos_asks(&ui, &finish);
    // macOS: the Dock icon brings the window back, playlists opened in
    // Finder play, and the Mac stays awake while a recording runs
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    let _awake_timer = {
        show_and_open_as_macos_asks(&ui);
        stay_awake_while_recording(&ctx.state)
    };

    // Run Slint event loop (blocks main thread) until Quit, or a close
    // that doesn't go to the tray; a hidden window keeps it going. An
    // error (the display went away, e.g. at logout) ends it like closing
    // the window does.
    if !start_hidden {
        if let Err(e) = ui.show() {
            start_up_failed(&window_error(&e, &renderer));
        }
    }
    let window_made = watch_window_made(&ui);
    let result = slint::run_event_loop_until_quit();
    // A player started in the tray has asked for no window yet where the
    // desktop makes one only to show it (Wayland): an error there is the
    // display going away, not a window that can't open. Windows and macOS
    // make the hidden window at once.
    let window_asked = !start_hidden || ui.window().is_visible() || !cfg!(free_desktop);
    match loop_end(result, window_made.get(), window_asked) {
        LoopEnd::Quit => {}
        // No OpenGL: `show()` only asks for the window, which the event
        // loop then fails to make
        LoopEnd::StartUpFailed(e) => {
            // Opened from the tray after playing there for a while: what
            // every exit saves and finishes (a recording) comes first
            if start_hidden {
                let _ = ui.hide();
                run_exit_work(&finish);
            }
            start_up_failed(&window_error(&e, &renderer))
        }
        LoopEnd::EndedLater(e) => eprintln!("Event loop ended: {e}"),
    }
    let _ = ui.hide();
    run_exit_work(&finish);
    // What AppKit's questions were answered with holds the window: let go
    // of it here, not when the thread's own storage is taken down
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    macos_app::forget_handlers();
}

/// The work of the exit, until it has been run
type ExitWork = std::rc::Rc<std::cell::Cell<Option<Box<dyn FnOnce()>>>>;

/// Run the exit's work, unless it has run already
fn run_exit_work(work: &ExitWork) {
    if let Some(work) = work.take() {
        work();
    }
}

/// macOS ends an app by asking it to terminate (see [`macos_app`]). Asked
/// by the user (Quit in the app's menu or the Dock's, Cmd+Q), the player
/// quits as from its own menu, which may ask first. Asked by the system
/// (logout, restart, shutdown), it saves and finishes a recording at once
/// and lets the system go on.
#[cfg(all(target_os = "macos", feature = "desktop"))]
fn quit_as_macos_asks(ui: &App, finish: &ExitWork) {
    use macos_app::{Answer, AskedBy};

    let ui_weak = ui.as_weak();
    let finish = finish.clone();
    let installed = macos_app::on_terminate(move |asked_by| match asked_by {
        AskedBy::User => {
            match ui_weak.upgrade() {
                Some(ui) => ui.invoke_quit_app(),
                None => quit_app(),
            }
            Answer::Cancel
        }
        AskedBy::System => {
            run_exit_work(&finish);
            macos_app::forget_handlers();
            Answer::TerminateNow
        }
    });
    if let Err(e) = installed {
        eprintln!("Quit from the menu bar and the Dock won't save first: {e}");
    }
}

/// macOS tells a running app that the user asked for it again (a click on
/// the Dock icon, a second launch from Finder or Spotlight) and what was
/// opened with it (a playlist in Finder, `open -a Radiotrope list.m3u`):
/// see [`macos_app`]. The window is shown, and a playlist's station plays.
/// Both are done after AppKit's call has returned, from the event loop.
#[cfg(all(target_os = "macos", feature = "desktop"))]
fn show_and_open_as_macos_asks(ui: &App) {
    let ui_weak = ui.as_weak();
    let reopen = macos_app::on_reopen(move || {
        let _ = ui_weak.upgrade_in_event_loop(|ui| {
            eprintln!("Asked for again (the Dock icon or a second launch): showing the window");
            tray::show_window(&ui);
        });
    });
    if let Err(e) = reopen {
        eprintln!("The Dock icon won't bring the window back: {e}");
    }
    let ui_weak = ui.as_weak();
    let open = macos_app::on_open(move |opened| open_file::open_later(&ui_weak, opened));
    if let Err(e) = open {
        eprintln!("Playlists opened in Finder won't play: {e}");
    }
}

/// macOS: while a recording runs the Mac doesn't go to sleep by itself
/// (it still does when the lid is closed or Sleep is chosen). Looked at
/// every two seconds, as long as the returned timer lives; a recording
/// that waits for its station to come back counts as running.
#[cfg(all(target_os = "macos", feature = "desktop"))]
fn stay_awake_while_recording(state: &Arc<Mutex<AppSnapshot>>) -> slint::Timer {
    let state = state.clone();
    let mut awake: Option<macos_app::Activity> = None;
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(2),
        move || {
            let recording = lock(&state).recording.is_some();
            if recording && awake.is_none() {
                awake = macos_app::Activity::begin("Recording a radio station");
                if awake.is_some() {
                    eprintln!("Recording: the Mac is kept from sleeping by itself");
                }
            } else if !recording && awake.take().is_some() {
                eprintln!("Recording ended: the Mac may sleep again");
            }
        },
    );
    timer
}

/// `radiotrope --start-at-login on|off` (macOS): write or remove the
/// LaunchAgent file, say where it is, and return the exit status
#[cfg(all(target_os = "macos", feature = "desktop"))]
fn start_at_login_from_the_command_line(on: bool) -> i32 {
    let path = autostart::launch_agent_path()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    match autostart::set_enabled(on) {
        Ok(()) if on => {
            println!("Start at Login is on: {path}");
            0
        }
        Ok(()) => {
            println!("Start at Login is off: {path} removed");
            0
        }
        Err(e) => {
            eprintln!("Start at Login: {e}");
            1
        }
    }
}

/// View > System Tray > Start at Login: the tick shows what the autostart
/// file, the Run key or the LaunchAgent file says, also after a change
/// that failed
#[cfg(feature = "desktop")]
fn setup_start_at_login(ui: &App) {
    // macOS: an app moved since is started from where it is now
    autostart::keep_current();
    ui.set_start_at_login(autostart::is_enabled());
    let ui_weak = ui.as_weak();
    ui.on_start_at_login_changed(move |on| {
        if let Err(e) = autostart::set_enabled(on) {
            eprintln!("Start at Login: {e}");
        }
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_start_at_login(autostart::is_enabled());
        }
    });
}

/// How the event loop ended
#[derive(Debug, PartialEq)]
enum LoopEnd {
    /// Quit, or the last window closed
    Quit,
    /// An error before the window that was asked for was ever made: the
    /// player can't open it
    StartUpFailed(String),
    /// An error later (the display went away, e.g. at logout), or in a
    /// player in the tray that never asked for its window: it ends the
    /// player like closing the window does
    EndedLater(String),
}

/// What the end of the event loop means, from its result, whether the
/// window was ever made, and whether it was ever asked for (a player
/// started in the tray may not have)
fn loop_end(
    result: Result<(), impl std::fmt::Display>,
    window_made: bool,
    window_asked: bool,
) -> LoopEnd {
    match result {
        Ok(()) => LoopEnd::Quit,
        Err(e) if window_asked && !window_made => LoopEnd::StartUpFailed(e.to_string()),
        Err(e) => LoopEnd::EndedLater(e.to_string()),
    }
}

/// Becomes true once the window and its renderer are made, which happens
/// inside the event loop. Slint says so only when both worked.
#[cfg(feature = "desktop")]
fn watch_window_made(ui: &App) -> std::rc::Rc<std::cell::Cell<bool>> {
    use slint::winit_030::WinitWindowAccessor;

    let made = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = made.clone();
    let ui_weak = ui.as_weak();
    let _ = slint::spawn_local(async move {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        if ui.window().winit_window().await.is_ok() {
            flag.set(true);
        }
    });
    made
}

/// The kiosk build's screen is made by `show()` itself
#[cfg(not(feature = "desktop"))]
fn watch_window_made(_ui: &App) -> std::rc::Rc<std::cell::Cell<bool>> {
    std::rc::Rc::new(std::cell::Cell::new(true))
}

/// What to tell a user whose window didn't open (no display, no usable
/// graphics driver: a remote session, a VM), and how to start it with the
/// software renderer when that wasn't the one tried
fn window_error(error: &dyn std::fmt::Display, renderer: &renderer::Choice) -> String {
    let message = format!("Radiotrope can't open its window: {error}.");
    if renderer.renderer == renderer::Renderer::Software {
        return message;
    }
    format!("{message}\n\n{SOFTWARE_HINT}")
}

/// How to start the player with the software renderer, on this system
const SOFTWARE_HINT: &str = if cfg!(windows) {
    "Start it with the software renderer: `radiotrope.exe --renderer=software` \
     (in a shortcut, add --renderer=software to its Target), or set \
     RADIOTROPE_RENDERER=software."
} else if cfg!(target_os = "macos") {
    "Start it with the software renderer: \
     `open -a Radiotrope --args --renderer=software`, or set \
     RADIOTROPE_RENDERER=software."
} else {
    "Start it with the software renderer: `radiotrope --renderer=software`, \
     or set RADIOTROPE_RENDERER=software."
};

/// Say why the player can't start, in words rather than a panic, and end
/// it with status 1
fn start_up_failed(message: &str) -> ! {
    tell_user(message);
    std::process::exit(1);
}

/// A bad command line: clap's message, also in a message box where
/// nobody may read stderr (a Windows shortcut, `open --args` on macOS),
/// and clap's exit status. `--help` and `--version` print as usual.
fn usage_failed(error: clap::Error) -> ! {
    use clap::error::ErrorKind;

    if matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        error.exit();
    }
    let _ = error.print();
    #[cfg(feature = "desktop")]
    if message_box_wanted() {
        show_message_box(&error.render().to_string());
    }
    std::process::exit(error.exit_code());
}

/// Print `message` on stderr (which is the log file when the player was
/// started from the desktop), and show it in a message box where nobody
/// may read either: always on Windows, whose release build has no
/// terminal; on macOS, Linux and the BSDs when stderr is not a terminal;
/// never for the `--mcp` relay ([`message_box_wanted`]).
/// None of these boxes needs OpenGL, or an event loop of ours: Windows'
/// and macOS' own (a system alert), and on Linux zenity, a GTK program
/// that draws without it (when zenity is installed; without it, stderr
/// and the log are all there is).
fn tell_user(message: &str) {
    eprintln!("{message}");
    #[cfg(feature = "desktop")]
    if message_box_wanted() {
        show_message_box(message);
    }
}

/// An error message in a box with an OK button
#[cfg(feature = "desktop")]
fn show_message_box(message: &str) {
    let _ = rfd::MessageDialog::new()
        .set_title("Radiotrope")
        .set_description(message)
        .set_level(rfd::MessageLevel::Error)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// Whether [`tell_user`] shows a message box too. Never for the `--mcp`
/// relay: the agent's program reads its stderr, and would wait on a box
/// for someone to press OK.
#[cfg(feature = "desktop")]
fn message_box_wanted() -> bool {
    if is_relay(std::env::args_os().skip(1)) {
        return false;
    }
    #[cfg(windows)]
    return true;
    #[cfg(not(windows))]
    {
        use std::io::IsTerminal;
        !std::io::stderr().is_terminal()
    }
}

/// Whether these arguments start the `--mcp` relay (not `--standalone`,
/// which is a player). Read from the words themselves: a command line
/// that clap refused has to be judged too.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
fn is_relay(args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    let options: Vec<_> = args.take_while(|arg| arg != "--").collect();
    options.iter().any(|arg| arg == "--mcp") && !options.iter().any(|arg| arg == "--standalone")
}

/// Quit the event loop on SIGTERM, SIGINT or SIGHUP. The signals are
/// taken on a thread of their own (a signal handler may not touch the
/// event loop). A second one while the first is being handled ends the
/// process at once, so a stuck exit can still be interrupted. A signal
/// ignored by whoever started us (`nohup`, a script's background job)
/// stays ignored.
#[cfg(unix)]
fn quit_on_signals() {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    use std::sync::atomic::AtomicBool;

    let ignored = |sig: libc::c_int| {
        // Safety: with no new action, sigaction only reads the current one
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        let read = unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) } == 0;
        read && old.sa_sigaction == libc::SIG_IGN
    };
    let signals: Vec<_> = [SIGTERM, SIGINT, SIGHUP]
        .into_iter()
        .filter(|&sig| !ignored(sig))
        .collect();
    let quitting = Arc::new(AtomicBool::new(false));
    for &sig in &signals {
        // Checked before it is set: only the second signal ends us
        let _ = signal_hook::flag::register_conditional_shutdown(sig, 1, quitting.clone());
        let _ = signal_hook::flag::register(sig, quitting.clone());
    }
    match signal_hook::iterator::Signals::new(signals) {
        Ok(mut signals) => {
            let _ = std::thread::Builder::new()
                .name("signals".into())
                .spawn(move || {
                    for _ in signals.forever() {
                        let _ = slint::quit_event_loop();
                    }
                });
        }
        Err(e) => eprintln!("Signal handling unavailable: {e}"),
    }
}

/// End the app: the event loop stops, and the exit saves and finishes a
/// recording
fn quit_app() {
    #[cfg(feature = "desktop")]
    tray::quit();
    #[cfg(not(feature = "desktop"))]
    let _ = slint::quit_event_loop();
}

/// Show the window and ask for focus (a second launch of radiotrope, an
/// agent, the tray icon)
fn bring_to_front(window: &slint::Window) {
    let _ = window.show();
    #[cfg(feature = "desktop")]
    window_frame::bring_to_front(window);
}

/// Text helpers the UI calls back into
fn setup_text_util(ui: &App) {
    let text_util = ui.global::<TextUtil>();
    text_util.on_steady_digits(|text| radiotrope_app::text::steady_digits(&text).into());
    text_util.on_drop_last(|text| radiotrope_app::text::drop_last(&text).into());
    text_util.on_search_name(|text, typed| radiotrope_app::text::search_name(&text, typed).into());
}

/// What the window does when a phone changes the accent or the recording
/// settings, or edits a favorite; all run on the window's thread
fn remote_window_hooks(
    ui: &App,
    favorites: &Arc<Mutex<FavoritesManager>>,
    logo_service: &Arc<LogoService>,
    shared_state: &Arc<Mutex<AppSnapshot>>,
) -> remote::WindowHooks {
    let accent_ui = ui.as_weak();
    let edit_ui = ui.as_weak();
    let favs = favorites.clone();
    let logo_svc = logo_service.clone();
    let state = shared_state.clone();
    let recording_ui = ui.as_weak();
    let recording_state = shared_state.clone();
    remote::WindowHooks {
        accent: Some(Box::new(move |hex: String| {
            let Some((r, g, b)) = radiotrope_app::data::settings::parse_hex_rgb(&hex) else {
                return;
            };
            let _ = accent_ui.upgrade_in_event_loop(move |ui| {
                ui.set_accent_color(slint::Color::from_rgb_u8(r, g, b));
            });
        })),
        favorite_edited: Some(Box::new(move |old, new| {
            let favs = favs.clone();
            let logo_svc = logo_svc.clone();
            let state = state.clone();
            let _ = edit_ui.upgrade_in_event_loop(move |ui| {
                let s = &new.station;
                let id = old.id();
                let edited = EditedFavorite {
                    old: Some(&old),
                    id: &id,
                    name: &s.name,
                    url: &s.url,
                    logo_url: s.logo_url.as_deref().unwrap_or(""),
                    country: s.country.as_deref().unwrap_or(""),
                };
                show_edited_favorite(&ui, &favs, &logo_svc, &state, edited);
            });
        })),
        recording_settings: Some(Box::new(move |change| {
            let state = recording_state.clone();
            let _ = recording_ui.upgrade_in_event_loop(move |ui| {
                save_recording_settings(&state, |s| change.apply(s));
                if let Some(format) = change.format {
                    ui.set_recording_format(format.id().into());
                }
                if let Some(bitrate) = change.bitrate {
                    ui.set_recording_bitrate(bitrate.unwrap_or(0) as i32);
                }
                if let Some(on) = change.with_eq {
                    ui.set_record_with_eq(on);
                }
            });
        })),
    }
}

#[cfg(test)]
mod start_up_tests {
    use super::*;

    #[test]
    fn the_command_line_is_valid_in_this_build() {
        use clap::CommandFactory;
        Args::command().debug_assert();
        #[cfg(feature = "ui-snapshots")]
        assert!(
            Args::try_parse_from(["radiotrope", "--ui-snapshots=out", "--renderer=software"])
                .is_err()
        );
        // The kiosk build has no FemtoVG
        let femtovg = Args::try_parse_from(["radiotrope", "--renderer=femtovg"]);
        assert_eq!(femtovg.is_ok(), cfg!(not(feature = "embedded")));
    }

    #[test]
    fn the_relay_hands_the_start_up_options_to_the_player() {
        let args = Args::try_parse_from([
            "radiotrope",
            "--mcp",
            "--aac-decoder=FDK",
            "--renderer",
            "software",
            "--data-dir",
            "/srv/radio test",
            "--log-level=debug",
        ])
        .unwrap();
        assert_eq!(
            args.start.to_args(),
            [
                "--data-dir=/srv/radio test",
                "--aac-decoder=FDK",
                "--renderer=software",
                "--log-level=debug"
            ]
        );
        // Nothing to hand on: the player starts as it always did
        let plain = Args::try_parse_from(["radiotrope", "--mcp"]).unwrap();
        assert!(plain.start.to_args().is_empty());
        // What is handed on is read back as it was given
        let mut again = vec!["radiotrope".into()];
        again.extend(args.start.to_args());
        let again = Args::try_parse_from(again).unwrap();
        assert_eq!(again.start.to_args(), args.start.to_args());
    }

    #[test]
    fn a_loop_that_fails_before_the_window_is_made_is_a_start_up_failure() {
        let error: Result<(), &str> = Err("Error creating OpenGL display");
        assert_eq!(
            loop_end(error, false, true),
            LoopEnd::StartUpFailed("Error creating OpenGL display".into())
        );
        // Later (the display went away at logout) it ends quietly, as before
        assert_eq!(
            loop_end(error, true, true),
            LoopEnd::EndedLater("Error creating OpenGL display".into())
        );
        for (made, asked) in [(false, false), (false, true), (true, true)] {
            assert_eq!(loop_end(Ok::<(), &str>(()), made, asked), LoopEnd::Quit);
        }
    }

    #[test]
    fn a_player_in_the_tray_that_never_asked_for_its_window_ends_quietly() {
        // Started in the tray on Wayland, the display went away: no window
        // failed to open, and the exit saves as it always did
        let error: Result<(), &str> = Err("Error running winit event loop: Io error");
        assert_eq!(
            loop_end(error, false, false),
            LoopEnd::EndedLater("Error running winit event loop: Io error".into())
        );
    }

    #[test]
    fn the_relay_is_told_from_a_player_by_its_words() {
        let relay = |args: &[&str]| is_relay(args.iter().map(std::ffi::OsString::from));
        assert!(relay(&["--mcp"]));
        // Also on a command line clap refuses
        assert!(relay(&["--mcp", "--renderer=skia"]));
        assert!(relay(&["--data-dir", "/x", "--mcp"]));
        // Players: the usual one, and an agent's own
        assert!(!relay(&[]));
        assert!(!relay(&["--renderer=software"]));
        assert!(!relay(&["--mcp", "--standalone"]));
        // After `--` come no options (a link, for the handler to be)
        assert!(!relay(&["--", "--mcp"]));
    }

    #[test]
    fn the_window_error_says_how_to_start_with_the_software_renderer() {
        let auto = renderer::resolve(None, None);
        let message = window_error(&"no OpenGL", &auto);
        assert!(message.starts_with("Radiotrope can't open its window: no OpenGL."));
        assert!(message.contains("--renderer=software"), "{message}");
        assert!(
            message.contains("RADIOTROPE_RENDERER=software"),
            "{message}"
        );
        // Software failed too: no hint to try it
        let software = renderer::resolve(Some("software"), None);
        assert_eq!(
            window_error(&"no display", &software),
            "Radiotrope can't open its window: no display."
        );
    }
}

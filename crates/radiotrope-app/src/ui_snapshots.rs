//! `--ui-snapshots`: every screen of the window, drawn headless in both
//! themes on a fixed clock, with no audio or network. The same staging opens
//! each screen for the dialog test at the end of this file.

use std::cell::Cell;
use std::error::Error;
use std::fmt::Write as _;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::platform::{Key, WindowEvent};
use slint::{
    Color, ComponentHandle, Image, LogicalSize, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer,
    SharedString, VecModel,
};

use radiotrope::audio::health::{FailureReason, HealthState};
use radiotrope_app::config::remote::PORT as REMOTE_PORT;
use radiotrope_app::data::settings::McpAuth;
use radiotrope_app::text::{status, MISSING};

use crate::headless::HeadlessPlatform;
use crate::mcp::setup::AgentApp;
use crate::{
    flag_image, remote_ui::qr_image, show_eq_presets, AboutInfo, AgentRow, App, BrowseStation,
    ConnectedPhone, Defaults, FavoriteStation, FilterEntry, RemoteDevice, ScheduleDraft,
    ScheduleRow, ViewOptions, VizData,
};

#[derive(clap::ValueEnum, Clone, Copy, Default)]
pub enum Theme {
    Dark,
    Light,
    #[default]
    Both,
}

pub fn parse_scale(value: &str) -> Result<f32, String> {
    value
        .parse::<f32>()
        .ok()
        .filter(|scale| (0.25..=8.0).contains(scale))
        .ok_or_else(|| "scale must be a number between 0.25 and 8".into())
}

/// `--accent`: a hex color as the Accent Color dialog takes it
pub fn parse_accent(value: &str) -> Result<(u8, u8, u8), String> {
    radiotrope_app::hex_color::parse_hex_color(value)
        .ok_or_else(|| "accent must be a hex color such as #ffd866".into())
}

/// The window size the screens are drawn at
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub enum Size {
    /// The window's size on first start
    #[default]
    Default,
    /// The smallest the window can be made
    Min,
    /// Width and height in logical pixels
    Exact(f32, f32),
}

/// `--size`: `WxH` in logical pixels, or `min` for the smallest window
pub fn parse_size(value: &str) -> Result<Size, String> {
    if value.eq_ignore_ascii_case("min") {
        return Ok(Size::Min);
    }
    let pixels = |part: &str| {
        part.trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (64..=8192).contains(n))
    };
    value
        .split_once(['x', 'X'])
        .and_then(|(w, h)| Some(Size::Exact(pixels(w)? as f32, pixels(h)? as f32)))
        .ok_or_else(|| "size must be WIDTHxHEIGHT (each 64 to 8192), or min".into())
}

/// How `--ui-snapshots` draws
#[derive(Default)]
pub struct Options {
    pub theme: Theme,
    pub scale: Option<f32>,
    pub size: Size,
    /// Finger sizes in every shot, as the kiosk build has them (the
    /// `-touch` shots have them anyway)
    pub touch: bool,
    /// Only the shots whose names start with one of these (comma-separated)
    pub only: Option<String>,
    /// The accent color (red, green, blue) in every shot that doesn't set
    /// its own, instead of the default
    pub accent: Option<(u8, u8, u8)>,
}

struct Shot {
    name: &'static str,
    screen: &'static str,
    state: &'static str,
    description: &'static str,
}

impl Shot {
    const fn new(
        name: &'static str,
        screen: &'static str,
        state: &'static str,
        description: &'static str,
    ) -> Self {
        Self {
            name,
            screen,
            state,
            description,
        }
    }

    /// Shots that show a dialog over the window
    #[cfg(test)]
    fn is_dialog(&self) -> bool {
        DIALOG_SCREENS.contains(&self.screen)
    }

    /// Drawn with finger sizes, as in the kiosk build
    fn is_touch(&self) -> bool {
        self.name.contains("-touch")
    }

    /// How many presses of Esc close the dialog. Each one first closes
    /// what is on top: a dropdown (Search's filter and order lists too), then the
    /// Scheduler's form (back to its list) or a pairing overlay.
    #[cfg(test)]
    fn escapes(&self) -> usize {
        let dropdown = matches!(
            self.state,
            "presets" | "bitrate" | "agent" | "interface" | "auth" | "station" | "date" | "volume"
        ) || self.state.starts_with("filter-")
            || (self.screen == "search" && self.state.starts_with("more-"))
            || (self.screen == "search" && self.state == "sort")
            // A search result's list of streams
            || self.name == "search-streams";
        let nested = match self.screen {
            "remote" => matches!(self.state, "code" | "qr"),
            "schedule" => !matches!(self.state, "" | "empty" | "remove" | "last-result"),
            // Esc first leaves an address edited in place
            "edit-favorite" => matches!(self.state, "edit-stream" | "stream-taken"),
            // Esc first leaves the network access page
            "agents" => agents_page(self.state).0 == 1,
            // An open section of the side panel with text in its find box:
            // Esc clears the text, then closes the section
            "search" => self.state == "more-country",
            _ => false,
        };
        1 + usize::from(dropdown) + usize::from(nested)
    }
}

const SHOTS: &[Shot] = &[
    Shot::new(
        "main-stopped",
        "main",
        "stopped",
        "Playback stopped with eight favorites.",
    ),
    Shot::new(
        "main-loading",
        "main",
        "loading",
        "Connecting to the selected station.",
    ),
    Shot::new(
        "main-playing",
        "main",
        "",
        "Playing station with codec, now-playing metadata and favorite row stats.",
    ),
    Shot::new(
        "main-error",
        "main",
        "error",
        "Selected station failed to connect.",
    ),
    Shot::new(
        "main-reconnecting",
        "main",
        "reconnecting",
        "The stream dropped: the status chip while it reconnects.",
    ),
    Shot::new(
        "main-waiting",
        "main",
        "waiting",
        "Connected, no audio yet: the status chip's longest busy text.",
    ),
    Shot::new(
        "main-recording",
        "main",
        "recording",
        "Recording indicator, duration and size.",
    ),
    Shot::new(
        "main-recording-confirm",
        "main",
        "recording-confirm",
        "REC chip after one press: a second press stops the recording.",
    ),
    Shot::new(
        "main-viz-hover",
        "main",
        "viz-name",
        "Visualizer tile on hover: its outline, and the hint that a click changes the style.",
    ),
    Shot::new(
        "main-sleep-countdown",
        "main",
        "sleep",
        "Active sleep timer in the playback panel.",
    ),
    Shot::new(
        "main-schedule-countdown",
        "main",
        "schedule",
        "Upcoming scheduled recording in the playback panel.",
    ),
    Shot::new(
        "main-empty",
        "main",
        "empty",
        "No favorites and nothing chosen yet: the idle header and the empty state.",
    ),
    Shot::new(
        "main-empty-min",
        "main",
        "empty",
        "No favorites, in the smallest window: the empty state still fits whole.",
    ),
    Shot::new(
        "main-empty-schedule",
        "main",
        "empty-schedule",
        "Nothing chosen yet, with a Scheduler entry coming up: its chip, and no status chip.",
    ),
    Shot::new(
        "main-empty-undo-min",
        "main",
        "empty-undo",
        "The last favorite was removed while it plays, in the smallest window: the offer to put it back, clear of the empty state.",
    ),
    Shot::new(
        "main-few-tall",
        "main",
        "few",
        "Three favorites in a tall window: the controls stay at the bottom edge.",
    ),
    Shot::new(
        "main-find",
        "main",
        "find",
        "Find in favorites: the list narrowed to the names containing the text.",
    ),
    Shot::new(
        "main-undo",
        "main",
        "undo",
        "A favorite was removed: the offer to put it back, under the list.",
    ),
    Shot::new(
        "favorite-armed",
        "main",
        "armed",
        "Another favorite pressed once while recording: a second press switches.",
    ),
    Shot::new(
        "main-no-row-stats",
        "main",
        "no-stats",
        "Favorites with per-station stats hidden.",
    ),
    Shot::new(
        "main-recording-saved",
        "main",
        "recording-saved",
        "Playback panel notice after a recording is saved.",
    ),
    Shot::new(
        "main-recording-error",
        "main",
        "recording-error",
        "Playback panel notice after a recording failure.",
    ),
    Shot::new(
        "main-notice-error",
        "main",
        "notice-error",
        "A failed recording's notice: it stays until it is closed.",
    ),
    Shot::new(
        "main-notice-missed",
        "main",
        "notice-missed",
        "A missed Scheduler entry's notice: it stays until it is closed.",
    ),
    Shot::new(
        "main-notice-bubble",
        "main",
        "chip-bubble",
        "Full text of a cut-off notice in a bubble, with the pointer on it.",
    ),
    Shot::new(
        "main-save-error",
        "main",
        "save-error",
        "Favorites that can't be saved: a red chip until a save works.",
    ),
    Shot::new(
        "main-chips",
        "main",
        "chips",
        "Playing, with a saved recording's notice and the Scheduler's countdown: each chip whole.",
    ),
    Shot::new(
        "main-chips-crowded",
        "main",
        "chips-crowded",
        "More chips than fit: Playing and REC stay whole, the others end in \"…\".",
    ),
    Shot::new(
        "main-error-long",
        "main",
        "error-long",
        "A long connection error, whole in its chip.",
    ),
    Shot::new(
        "main-schedule-bubble",
        "main",
        "schedule-bubble",
        "The Scheduler label's bubble: what the entry does and when.",
    ),
    Shot::new(
        "main-schedule-started",
        "main",
        "schedule-started",
        "Dismissible notice after scheduled playback starts.",
    ),
    Shot::new(
        "main-alarm",
        "main",
        "alarm",
        "Scheduler fallback alarm in the playback panel.",
    ),
    Shot::new(
        "main-muted",
        "main",
        "muted",
        "Playing stream with volume muted.",
    ),
    Shot::new(
        "main-volume-bubble",
        "main",
        "volume-bubble",
        "Volume percentage bubble above the slider.",
    ),
    Shot::new(
        "main-title-bubble",
        "main",
        "title-bubble",
        "Full now-playing title above a truncated track name.",
    ),
    Shot::new(
        "main-title-copied",
        "main",
        "title-copied",
        "Clipboard confirmation after copying the current track title.",
    ),
    Shot::new(
        "main-fade-in",
        "main",
        "fade-in",
        "Volume slider while the sound fades in after Play.",
    ),
    Shot::new(
        "main-long-names",
        "main",
        "long-names",
        "Long station names in the header and the favorites list.",
    ),
    Shot::new(
        "main-accent-purple",
        "main",
        "accent-purple",
        "Playing with the Purple accent instead of the default orange.",
    ),
    Shot::new(
        "main-accent-white",
        "main",
        "accent-white",
        "Playing with a custom white accent.",
    ),
    Shot::new(
        "main-accent-black",
        "main",
        "accent-black",
        "Playing with a custom near-black accent.",
    ),
    Shot::new(
        "main-no-logo",
        "main",
        "no-logo",
        "A station without a logo: the same radio tile in the header and its row.",
    ),
    Shot::new(
        "main-no-logo-white",
        "main",
        "no-logo-white",
        "Stations without a logo with a custom white accent.",
    ),
    Shot::new(
        "main-no-logo-black",
        "main",
        "no-logo-black",
        "Stations without a logo with a custom near-black accent.",
    ),
    Shot::new(
        "main-system-title-bar",
        "main",
        "system-frame",
        "Radiotrope’s own title bar off; the system draws its bar outside the snapshot.",
    ),
    Shot::new(
        "main-spectrum",
        "visualizer",
        "spectrum",
        "Spectrum visualizer.",
    ),
    Shot::new(
        "main-mirror",
        "visualizer",
        "mirror",
        "Mirrored spectrum visualizer.",
    ),
    Shot::new(
        "main-dot-matrix",
        "visualizer",
        "dots",
        "Dot Matrix visualizer with peak dots.",
    ),
    Shot::new("main-vu", "visualizer", "vu", "Vertical stereo VU meters."),
    Shot::new(
        "main-horizontal-vu",
        "visualizer",
        "hbars",
        "Horizontal stereo VU meters.",
    ),
    Shot::new(
        "menu-open",
        "menu",
        "open",
        "Open menu with sources and import choices.",
    ),
    Shot::new("menu-stations", "menu", "stations", "Stations menu."),
    Shot::new(
        "menu-view",
        "menu",
        "view",
        "View menu with the inline Theme selector.",
    ),
    Shot::new(
        "menu-view-end",
        "view-group",
        "tray",
        "View menu with System Tray open, after End: the last row has the focus (scrolled into view in a short window).",
    ),
    Shot::new(
        "menu-theme",
        "view-group",
        "theme",
        "Theme selector in the View menu, with the current theme selected.",
    ),
    Shot::new(
        "menu-zoom",
        "view-group",
        "zoom",
        "Zoom choices expanded in the View menu.",
    ),
    Shot::new(
        "menu-zoom-pending",
        "view-group",
        "zoom",
        "Zoom choices with another zoom picked than the window's: the restart note.",
    ),
    Shot::new(
        "menu-window-options",
        "view-group",
        "window",
        "Window options expanded in the View menu.",
    ),
    Shot::new(
        "menu-system-tray",
        "view-group",
        "tray",
        "System Tray options expanded in the View menu.",
    ),
    Shot::new(
        "menu-view-macos",
        "menu",
        "view",
        "View menu on macOS: no Window group, the system's title bar is the only one.",
    ),
    Shot::new(
        "menu-system-tray-macos",
        "view-group",
        "tray",
        "System Tray options on macOS: no Minimize to Tray, no Start at Login.",
    ),
    Shot::new("menu-tools", "menu", "tools", "Tools menu."),
    Shot::new(
        "menu-recordings",
        "tools-group",
        "recordings",
        "Recordings options expanded in the Tools menu.",
    ),
    Shot::new(
        "menu-connections",
        "tools-group",
        "connections",
        "Connections options expanded in the Tools menu.",
    ),
    Shot::new(
        "menu-tools-keys",
        "menu",
        "tools",
        "Tools menu walked with the arrow keys: the focus ring on Equalizer.",
    ),
    Shot::new(
        "menu-tools-square",
        "menu",
        "tools",
        "Tools menu with View > Window > Rounded Corners off: square like the window.",
    ),
    Shot::new(
        "menu-help",
        "menu",
        "help",
        "Help menu, with the update rows of a build that looks for updates.",
    ),
    Shot::new(
        "menu-help-update",
        "menu",
        "help",
        "Help menu with a newer version out: a dot on Help and Update Available first.",
    ),
    Shot::new(
        "menu-window",
        "menu",
        "window",
        "Radiotrope’s fallback title-bar context menu.",
    ),
    Shot::new(
        "favorite-menu",
        "favorite-menu",
        "open",
        "A favorite’s context menu.",
    ),
    Shot::new(
        "favorite-reset-confirm",
        "favorite-menu",
        "reset",
        "Press-again confirmation for resetting a favorite’s stats.",
    ),
    Shot::new(
        "favorite-remove-confirm",
        "favorite-menu",
        "remove",
        "Press-again confirmation for removing a favorite.",
    ),
    Shot::new(
        "favorite-stats",
        "favorite-stats",
        "",
        "Favorite listening-time and play-count bubble.",
    ),
    Shot::new(
        "agents-bubble",
        "bubble",
        "agents",
        "Connected and recently seen AI agents.",
    ),
    Shot::new(
        "agents-bubble-one-address",
        "bubble",
        "agents-one-address",
        "Two network agents on one computer, each with its own entry.",
    ),
    Shot::new(
        "phones-chip",
        "bubble",
        "phones-one",
        "Menu bar chip: one phone with the Remote app connected.",
    ),
    Shot::new(
        "phones-bubble",
        "bubble",
        "phones",
        "Phones connected (two), the one listening marked.",
    ),
    Shot::new(
        "search-popular",
        "search",
        "popular",
        "Search Stations as it opens, no name typed: the most played stations, the filters and the order in one row of pills, the count at its end.",
    ),
    Shot::new(
        "search-results",
        "search",
        "results",
        "Station results for a name; \"24 of 1280 stations\" while the directory has more.",
    ),
    Shot::new(
        "search-results-min",
        "search",
        "results",
        "Station results in the smallest window.",
    ),
    Shot::new(
        "search-results-wide",
        "search",
        "results",
        "Station results in a 1920 x 1080 window: the dialog grows to 1080 x 960. The search field, the count and the order (one click) across the top; the side panel's Country and Genre, both closed (their five biggest and More…), beside the results. No filter set.",
    ),
    Shot::new(
        "search-popular-wide",
        "search",
        "popular",
        "No name typed: Most played is greyed in the order picker.",
    ),
    Shot::new(
        "search-filtered-wide",
        "search",
        "filtered",
        "A country and a genre set from the panel's picks: both ticked there, both chips with a ✕ and Clear All on top, each section's head says its filter.",
    ),
    Shot::new(
        "search-filtered-other-wide",
        "search",
        "filtered-other",
        "A country and a genre that are not among the five picks: each follows its picks, ticked.",
    ),
    Shot::new(
        "search-sorted-wide",
        "search",
        "sorted",
        "The order changed to A to Z in the picker on top.",
    ),
    Shot::new(
        "search-side-keys-wide",
        "search",
        "side-keys",
        "The side panel with the keyboard: Tab past the orders and the Country head to the countries, Down to the second.",
    ),
    Shot::new(
        "search-side-loading-wide",
        "search",
        "side-loading",
        "The side panel while its picks load: one quiet line in each section, More countries and More genres ready.",
    ),
    Shot::new(
        "search-side-error-wide",
        "search",
        "side-error",
        "The side panel when its picks could not be loaded: the reason and Try Again in each section; the results are not touched.",
    ),
    Shot::new(
        "search-more-country-wide",
        "search",
        "more-country",
        "Country opened in place (More countries), \"uni\" typed in its find box: the list narrows; Genre closes to its head at the bottom of the panel.",
    ),
    Shot::new(
        "search-results-w1100",
        "search",
        "results",
        "The side panel in the narrowest window that has it, 1100 x 720.",
    ),
    Shot::new(
        "search-filtered-w1100",
        "search",
        "filtered",
        "1100 x 720 with a country and a genre set.",
    ),
    Shot::new(
        "search-filtered-other-w1100",
        "search",
        "filtered-other",
        "1100 x 720 with a country and a genre from the whole lists: two more rows, so the panel scrolls.",
    ),
    Shot::new(
        "search-sorted-w1100",
        "search",
        "sorted",
        "1100 x 720 with the order changed to Name, A to Z.",
    ),
    Shot::new(
        "search-side-error-w1100",
        "search",
        "side-error",
        "1100 x 720 when the picks could not be loaded.",
    ),
    Shot::new(
        "search-more-genre-w1100",
        "search",
        "more-genre",
        "1100 x 720 with Genre open: Country closed to its head above it, the find box with the focus, Any and the whole list (most stations first).",
    ),
    Shot::new(
        "search-more-country-w1100",
        "search",
        "more-country-list",
        "1100 x 720, a country and a genre set, Country open: the country in force ticked in its place, the Genre head says Jazz.",
    ),
    Shot::new(
        "search-more-loading-wide",
        "search",
        "more-loading",
        "Country opened while the whole list is still loading.",
    ),
    Shot::new(
        "search-more-error-wide",
        "search",
        "more-error",
        "Country opened when the whole list could not be loaded: the reason and Try Again.",
    ),
    Shot::new(
        "search-filtered-other-h480",
        "search",
        "filtered-other",
        "The shortest wide window, 1100 x 480: both sections closed, the panel scrolls as a whole.",
    ),
    Shot::new(
        "search-more-country-h480",
        "search",
        "more-country-list",
        "1100 x 480 with Country open: the panel doesn't scroll, the list does (four to five rows).",
    ),
    Shot::new(
        "search-long-filters-w1100",
        "search",
        "long-filters",
        "1100 x 720 with the longest filter names and the longest count: both chips, Clear All, the count and the order fit in the row over the results.",
    ),
    Shot::new(
        "search-streams",
        "search",
        "streams",
        "The streams of the first result, opened from its codec and bitrate: the one it plays is ticked.",
    ),
    Shot::new(
        "search-long-text",
        "search",
        "long-text",
        "A search longer than the field: the text scrolls with the caret and stops before the clear button.",
    ),
    Shot::new(
        "search-no-logos",
        "search",
        "no-logos",
        "Results without logos: the radio tile of the favorites list.",
    ),
    Shot::new(
        "search-filtered",
        "search",
        "filtered",
        "A country and a genre set: tinted pills, each with its own clear button, and Reset.",
    ),
    Shot::new(
        "search-filtered-min",
        "search",
        "filtered",
        "A country and a genre set, in the smallest window.",
    ),
    Shot::new(
        "search-long-filters-min",
        "search",
        "long-filters",
        "The longest pills in the smallest window: the row is cut at the count and scrolls sideways.",
    ),
    Shot::new(
        "search-long-filters-keys-min",
        "search",
        "long-filters-keys",
        "The same row after Tab reached the order: scrolled to its end, the order pill whole.",
    ),
    Shot::new(
        "search-sort",
        "search",
        "sort",
        "The order's list open: Best match, Name, A to Z and (a name is typed) Most played.",
    ),
    Shot::new(
        "search-filtered-touch",
        "search",
        "filtered",
        "Finger sizes on the kiosk's 800 x 480 screen: 44px field, pills, star and stream buttons.",
    ),
    Shot::new(
        "search-filter-country-touch",
        "search",
        "filter-country",
        "Finger sizes: the country list with 44px rows.",
    ),
    Shot::new(
        "search-sort-touch",
        "search",
        "sort",
        "Finger sizes: the order's list with 44px rows.",
    ),
    Shot::new(
        "search-long-filters-touch-min",
        "search",
        "long-filters",
        "Finger sizes at 640 x 480 with the longest pills: the row scrolls sideways.",
    ),
    Shot::new(
        "search-osk-touch",
        "search",
        "osk",
        "The kiosk's on-screen keyboard after a tap on the search field: the dialog ends above it, the pills make room for the first results.",
    ),
    Shot::new(
        "search-osk-touch-min",
        "search",
        "osk",
        "The on-screen keyboard at 640 x 480: the field and the first results above it.",
    ),
    Shot::new(
        "search-filter-osk-touch",
        "search",
        "filter-osk",
        "The country list with the on-screen keyboard after a tap on its text box, \"uni\" typed: the list over the dialog, the keyboard under it.",
    ),
    Shot::new(
        "search-filter-osk-touch-min",
        "search",
        "filter-osk",
        "The country list with the on-screen keyboard at 640 x 480.",
    ),
    Shot::new(
        "search-undo",
        "search",
        "results",
        "A result just un-starred: Removed from Favorites and Undo over the results.",
    ),
    Shot::new(
        "search-loading",
        "search",
        "loading",
        "Station directory query in progress.",
    ),
    Shot::new(
        "search-error",
        "search",
        "error",
        "Station directory failure with retry.",
    ),
    Shot::new(
        "search-empty",
        "search",
        "empty",
        "Query without matching stations.",
    ),
    Shot::new(
        "search-filtered-empty",
        "search",
        "filtered-empty",
        "Query without matches under the selected filters.",
    ),
    Shot::new(
        "search-next-page-loading",
        "search",
        "next-loading",
        "Loaded results while another page is requested.",
    ),
    Shot::new(
        "search-reloading",
        "search",
        "reloading",
        "A filter changed and the directory is slow: the list stays, with a thin line along its top.",
    ),
    Shot::new(
        "search-next-page-error",
        "search",
        "next-error",
        "Results retained after another page fails: the reason and Try Again in a bar under the list.",
    ),
    Shot::new(
        "search-row-loading",
        "search",
        "row-loading",
        "A result row connecting after it was picked.",
    ),
    Shot::new(
        "search-row-failed",
        "search",
        "row-failed",
        "A result row whose station failed to connect.",
    ),
    Shot::new(
        "search-keyboard-row",
        "search",
        "keyboard",
        "The results list with the keyboard: Down from the search field, the second row active.",
    ),
    Shot::new(
        "search-filter-country",
        "search",
        "filter-country",
        "The country list open with \"uni\" typed: the matches, the first one Enter's.",
    ),
    Shot::new(
        "search-filter-genre",
        "search",
        "filter-genre",
        "The genre list open: Any genre, then the genres by name with their counts.",
    ),
    Shot::new(
        "search-filter-keys",
        "search",
        "filter-keys",
        "The country list with the keyboard: Down from the text box, the third row active.",
    ),
    Shot::new(
        "search-filter-loading",
        "search",
        "filter-loading",
        "The country list loading.",
    ),
    Shot::new(
        "search-filter-error",
        "search",
        "filter-error",
        "The country list after the directory failed, with Try Again.",
    ),
    Shot::new(
        "search-filter-no-match",
        "search",
        "filter-no-match",
        "The country list with a text that matches no country.",
    ),
    Shot::new(
        "network-stream-empty",
        "network-stream",
        "",
        "Empty custom stream form.",
    ),
    Shot::new(
        "network-stream-filled",
        "network-stream",
        "filled",
        "Custom stream form ready to play.",
    ),
    Shot::new(
        "network-stream-armed",
        "network-stream",
        "armed",
        "Play pressed once for another stream while recording: a second press switches.",
    ),
    Shot::new(
        "edit-favorite",
        "edit-favorite",
        "",
        "Existing favorite values in the edit form.",
    ),
    Shot::new(
        "edit-favorite-streams",
        "edit-favorite",
        "streams",
        "A favorite with three streams: the default marked, each with Edit Address, Move Up, Move Down and Remove.",
    ),
    Shot::new(
        "edit-favorite-edit-stream",
        "edit-favorite",
        "edit-stream",
        "The second stream's address edited in place: a field where its text was, with Done.",
    ),
    Shot::new(
        "edit-favorite-stream-taken",
        "edit-favorite",
        "stream-taken",
        "An address edited in place to another stream's: the reason under the list, Done off.",
    ),
    Shot::new(
        "edit-favorite-long",
        "edit-favorite",
        "long",
        "Very long logo and stream URLs: the text stops before the clear button, the default stream's URL is elided before its buttons and the next row is hovered.",
    ),
    Shot::new(
        "edit-favorite-remove",
        "edit-favorite",
        "remove",
        "Remove confirmation in the edit form.",
    ),
    Shot::new(
        "edit-favorite-error",
        "edit-favorite",
        "error",
        "Save refused, with the reason under the URL.",
    ),
    Shot::new(
        "import-choice",
        "import",
        "",
        "Import Favorites add-or-replace choice.",
    ),
    Shot::new(
        "import-result",
        "import",
        "result",
        "Successful favorites import summary.",
    ),
    Shot::new(
        "import-error",
        "import",
        "error",
        "Favorites import failed with an explanation.",
    ),
    Shot::new(
        "equalizer",
        "equalizer",
        "",
        "Enabled ten-band equalizer with adjusted gains.",
    ),
    Shot::new(
        "equalizer-presets",
        "equalizer",
        "presets",
        "Grouped equalizer preset menu.",
    ),
    Shot::new(
        "filters",
        "filters",
        "",
        "Audio filters and their current values.",
    ),
    Shot::new(
        "filters-info",
        "filters",
        "info",
        "Volume Leveler information bubble.",
    ),
    Shot::new(
        "filters-crackle-info",
        "filters",
        "crackle-info",
        "Crackle Filter information bubble.",
    ),
    Shot::new(
        "recording-settings",
        "recording",
        "",
        "Recording folder, format, bitrate and EQ setting.",
    ),
    Shot::new(
        "recording-bitrates",
        "recording",
        "bitrate",
        "Recording bitrate dropdown.",
    ),
    Shot::new(
        "recording-folder-error",
        "recording",
        "folder-error",
        "A recording folder that can't be used, with the reason.",
    ),
    Shot::new(
        "sleep-idle",
        "sleep",
        "",
        "Sleep Timer with a duration ready to start.",
    ),
    Shot::new(
        "sleep-running",
        "sleep",
        "running",
        "Sleep Timer showing the remaining time.",
    ),
    Shot::new(
        "sleep-nothing-playing",
        "sleep",
        "",
        "Sleep Timer with nothing playing: Start waits for a station.",
    ),
    Shot::new(
        "scheduler",
        "schedule",
        "",
        "Scheduled playback, recording and stop entries.",
    ),
    Shot::new(
        "scheduler-last-result",
        "schedule",
        "last-result",
        "Scheduler entries with how their last run went.",
    ),
    Shot::new(
        "scheduler-empty",
        "schedule",
        "empty",
        "Scheduler with no entries yet.",
    ),
    Shot::new(
        "scheduler-save-error",
        "schedule",
        "add",
        "New entry refused on save, with the reason.",
    ),
    Shot::new(
        "scheduler-add",
        "schedule",
        "add",
        "New scheduler entry form.",
    ),
    Shot::new(
        "scheduler-no-stations",
        "schedule",
        "add",
        "New entry with no station to pick: Stop only, and Search Stations.",
    ),
    Shot::new(
        "scheduler-edit",
        "schedule",
        "edit",
        "Existing weekly scheduler entry in the edit form.",
    ),
    Shot::new(
        "scheduler-remove",
        "schedule",
        "remove",
        "Press-again confirmation for removing a schedule.",
    ),
    Shot::new(
        "scheduler-stations",
        "schedule",
        "station",
        "Favorite station dropdown in the scheduler form.",
    ),
    Shot::new(
        "scheduler-dates",
        "schedule",
        "date",
        "Date dropdown for a one-time schedule.",
    ),
    Shot::new(
        "scheduler-volume",
        "schedule",
        "volume",
        "Volume dropdown in the scheduler form.",
    ),
    Shot::new(
        "scheduler-fallback-info",
        "schedule",
        "fallback-info",
        "Fallback sound information bubble.",
    ),
    Shot::new(
        "agents-off",
        "agents",
        "off",
        "Agents (MCP): set up Claude Code on this computer, network access off.",
    ),
    Shot::new(
        "agents-there-off",
        "agents",
        "there-off",
        "Another computer picked while network access is off: the box offers Turn On.",
    ),
    Shot::new(
        "agents-on",
        "agents",
        "on",
        "Another computer: the network command with a real-length token, and a connected agent.",
    ),
    Shot::new(
        "agents-apps",
        "agents",
        "agent",
        "The list of apps.",
    ),
    Shot::new(
        "agents-json",
        "agents",
        "json",
        "Cursor / Grok Build: JSON to add to its settings file.",
    ),
    Shot::new(
        "agents-codex-toml",
        "agents",
        "codex-toml",
        "Codex over the network with a token: settings for its config.toml.",
    ),
    Shot::new(
        "agents-claude-desktop",
        "agents",
        "claude-desktop",
        "Claude Desktop on another computer: why it has no network text.",
    ),
    Shot::new(
        "agents-status-error",
        "agents",
        "status-error",
        "Network access on, but the server can't listen: said on the first page.",
    ),
    Shot::new(
        "agents-standalone",
        "agents",
        "standalone",
        "A player that serves one agent only (--mcp --standalone).",
    ),
    Shot::new(
        "agents-kiosk",
        "agents",
        "kiosk",
        "As on the kiosk: no clipboard and no browser, so no Copy and no help link.",
    ),
    Shot::new(
        "agents-long",
        "agents",
        "long",
        "The longest texts: VS Code's JSON with a token, an IPv6 address and a long data folder.",
    ),
    Shot::new(
        "agents-network",
        "agents",
        "network",
        "Network access page: listening on a network with a token.",
    ),
    Shot::new(
        "agents-network-off",
        "agents",
        "network-off",
        "Network access page with network access off.",
    ),
    Shot::new(
        "agents-interfaces",
        "agents",
        "interface",
        "Network listen interface dropdown.",
    ),
    Shot::new(
        "agents-auth",
        "agents",
        "auth",
        "Network sign-in dropdown.",
    ),
    Shot::new(
        "agents-new-token",
        "agents",
        "new-token",
        "New Token pressed once: the second press replaces the token.",
    ),
    Shot::new(
        "agents-token-error",
        "agents",
        "token-error",
        "A new token couldn't be made: said in the message slot.",
    ),
    Shot::new(
        "agents-network-status-error",
        "agents",
        "network-status-error",
        "The server can't listen: the reason in the message slot.",
    ),
    Shot::new(
        "agents-network-open",
        "agents",
        "network-open",
        "Listening on a network with no token, in red.",
    ),
    Shot::new(
        "agents-network-long",
        "agents",
        "network-long",
        "Network access page with an IPv6 address and a long interface name.",
    ),
    Shot::new("remote-off", "remote", "off", "Remote Control disabled."),
    Shot::new(
        "remote-on",
        "remote",
        "on",
        "Remote Control enabled with paired devices.",
    ),
    Shot::new(
        "remote-no-phones",
        "remote",
        "no-phones",
        "Remote Control enabled with no phone paired yet.",
    ),
    Shot::new(
        "remote-status-info",
        "remote",
        "status-info",
        "Remote Control startup error with its full explanation open.",
    ),
    Shot::new(
        "remote-address-info",
        "remote",
        "address-info",
        "Remote Control address information bubble.",
    ),
    Shot::new(
        "remote-recordings-info",
        "remote",
        "recordings-info",
        "Recording sharing information bubble.",
    ),
    Shot::new(
        "remote-remove",
        "remote",
        "remove",
        "Press-again confirmation for removing a device.",
    ),
    Shot::new(
        "remote-pairing-code",
        "remote",
        "code",
        "Time-limited confirmation code for a phone.",
    ),
    Shot::new(
        "remote-pairing-qr",
        "remote",
        "qr",
        "QR pairing overlay and expiration countdown.",
    ),
    Shot::new(
        "statistics",
        "statistics",
        "",
        "Live stream, codec, network, buffer and decode statistics.",
    ),
    Shot::new(
        "statistics-stopped",
        "statistics",
        "stopped",
        "Statistics with nothing playing.",
    ),
    Shot::new(
        "statistics-failed",
        "statistics",
        "failed",
        "Statistics for a stream that stopped sending audio.",
    ),
    Shot::new(
        "about",
        "about",
        "",
        "About Radiotrope with build details and links.",
    ),
    Shot::new(
        "about-square",
        "about",
        "",
        "About Radiotrope with Rounded Corners off: a square dialog card.",
    ),
    Shot::new(
        "about-update",
        "about",
        "update",
        "About with a newer version out, in a build that installs it: Download Update.",
    ),
    Shot::new(
        "about-update-downloading",
        "about",
        "downloading",
        "About while the update downloads: the percent, and the button greyed.",
    ),
    Shot::new(
        "about-update-ready",
        "about",
        "ready",
        "About with the update downloaded and checked: Restart to Update.",
    ),
    Shot::new(
        "about-update-notify",
        "about",
        "notify",
        "About with a newer version out, in a build that only says so: What's New, no button.",
    ),
    Shot::new(
        "about-up-to-date",
        "about",
        "up-to-date",
        "About after Help > Check for Updates found nothing newer.",
    ),
    Shot::new(
        "about-update-check-failed",
        "about",
        "check-failed",
        "About after Help > Check for Updates got no answer.",
    ),
    Shot::new(
        "accent-color",
        "accent",
        "",
        "Accent Color presets and custom color controls.",
    ),
    Shot::new(
        "accent-color-white",
        "accent",
        "white",
        "A custom white accent: no note under the picker, the same height.",
    ),
    Shot::new(
        "accent-color-hex",
        "accent",
        "hex",
        "C97718 typed in the hex field and applied with Enter.",
    ),
    Shot::new(
        "accent-color-hex-invalid",
        "accent",
        "hex-invalid",
        "Text that isn't a hex color, with the error beside the field.",
    ),
    Shot::new(
        "keyboard-shortcuts",
        "shortcuts",
        "",
        "Desktop keyboard shortcut reference.",
    ),
    Shot::new(
        "keyboard-shortcuts-end",
        "shortcuts",
        "scrolled-end",
        "Keyboard Shortcuts scrolled to the last card with the End key.",
    ),
    Shot::new(
        "quit",
        "quit",
        "",
        "Quit Radiotrope? while recording, with Scheduler entries due.",
    ),
    Shot::new(
        "report-plays",
        "report-plays",
        "",
        "Report Play Count? asked when Stations > Report Play Count is switched on, in plain words.",
    ),
];

/// The screens that open a dialog
#[cfg(test)]
const DIALOG_SCREENS: &[&str] = &[
    "search",
    "network-stream",
    "edit-favorite",
    "import",
    "equalizer",
    "filters",
    "recording",
    "sleep",
    "schedule",
    "agents",
    "remote",
    "statistics",
    "about",
    "accent",
    "shortcuts",
    "quit",
    "report-plays",
];

pub fn run(out_dir: &Path, options: &Options) -> Result<(), Box<dyn Error>> {
    let only: Vec<&str> = options
        .only
        .as_deref()
        .map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let shots: Vec<&Shot> = SHOTS
        .iter()
        .filter(|shot| only.is_empty() || only.iter().any(|p| shot.name.starts_with(p)))
        .collect();
    if shots.is_empty() {
        return Err(format!("no shot name starts with {}", only.join(" or ")).into());
    }

    let platform = HeadlessPlatform::default();
    let window = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform))?;
    std::fs::create_dir_all(out_dir)?;

    let themes: &[&str] = match options.theme {
        Theme::Dark => &["dark"],
        Theme::Light => &["light"],
        Theme::Both => &["dark", "light"],
    };
    let mut index = String::from(concat!(
        "# Radiotrope UI snapshots\n\n",
        "The Theme selector is inline in the View menu.\n",
        "Wi-Fi Settings and the on-screen keyboard are embedded-only. ",
        "OS-native file pickers and tray and window menus are outside the Slint app.\n",
    ));
    let mut window_noted = false;
    for &theme in themes {
        writeln!(index, "\n## {theme}\n")?;
        for shot in &shots {
            let Staged {
                ui,
                window,
                mut pixels,
            } = stage(&window, shot, theme, options)?;
            if !window_noted {
                let scale = ui.window().scale_factor();
                let size = ui.window().size().to_logical(scale);
                let heading = index.rfind("\n## ").unwrap_or(index.len());
                let note = format!(
                    "\nWindow: {} x {} logical pixels at scale {scale}.\n",
                    size.width, size.height
                );
                index.insert_str(heading, &note);
                window_noted = true;
            }
            time.set(time.get() + Duration::from_millis(350));
            slint::platform::update_timers_and_animations();
            paint(&window, &mut pixels);
            ui.hide()?;

            let name = format!("{theme}-{}.png", shot.name);
            image::save_buffer(
                out_dir.join(&name),
                pixels.as_bytes(),
                pixels.width(),
                pixels.height(),
                image::ColorType::Rgb8,
            )
            .map_err(|error| format!("could not save {name}: {error}"))?;
            writeln!(index, "- [{name}]({name}) · {}", shot.description)?;
        }
    }
    std::fs::write(out_dir.join("index.md"), index)?;
    Ok(())
}

/// A window with no screen that a shot is staged in
trait Canvas {
    fn resize(&self, size: LogicalSize);
    fn pixel_size(&self) -> slint::PhysicalSize;
    /// Draw the window as it is now into `pixels`
    fn paint_into(&self, pixels: &mut SharedPixelBuffer<Rgb8Pixel>);
}

impl Canvas for MinimalSoftwareWindow {
    fn resize(&self, size: LogicalSize) {
        self.set_size(size);
    }

    fn pixel_size(&self) -> slint::PhysicalSize {
        self.size()
    }

    fn paint_into(&self, pixels: &mut SharedPixelBuffer<Rgb8Pixel>) {
        paint(self, pixels);
    }
}

/// One shot's window with its screen open, drawn once
struct Staged<W = MinimalSoftwareWindow> {
    ui: App,
    window: Rc<W>,
    pixels: SharedPixelBuffer<Rgb8Pixel>,
}

/// Make the window for `shot`, fill it with the fixtures and open its
/// screen, as a user would see it; the clock has not moved on yet
fn stage<W: Canvas>(
    made: &Cell<Option<Rc<W>>>,
    shot: &Shot,
    theme: &str,
    options: &Options,
) -> Result<Staged<W>, Box<dyn Error>> {
    let ui = App::new()?;
    // The shortcut list and the menu hints, as in the live app
    crate::shortcuts::install(&ui);
    crate::favorites_ui::install_find(&ui);
    crate::stream_edit::install(&ui);
    let window = made.take().ok_or("Slint did not create a window adapter")?;
    let defaults = ui.global::<Defaults>();
    ui.window().dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: options.scale.unwrap_or(1.0),
    });
    // Some shots are about the window's size: they have their own, unless
    // a size is asked for
    let size = match options.size {
        Size::Default if shot.name.ends_with("-min") => Size::Min,
        Size::Default if shot.name.ends_with("-tall") => Size::Exact(800.0, 900.0),
        Size::Default if shot.name.ends_with("-wide") => Size::Exact(1920.0, 1080.0),
        // The narrowest window with Search Stations' side panel
        Size::Default if shot.name.ends_with("-w1100") => Size::Exact(1100.0, 720.0),
        // The same at the shortest window there is
        Size::Default if shot.name.ends_with("-h480") => Size::Exact(1100.0, 480.0),
        // The kiosk's screen
        Size::Default if shot.name.ends_with("-touch") => Size::Exact(800.0, 480.0),
        size => size,
    };
    window.resize(match size {
        Size::Default => {
            LogicalSize::new(defaults.get_window_width(), defaults.get_window_height())
        }
        Size::Min => LogicalSize::new(
            defaults.get_window_min_width(),
            defaults.get_window_min_height(),
        ),
        Size::Exact(width, height) => LogicalSize::new(width, height),
    });
    ui.set_snapshot_mode(true);
    ui.global::<crate::Platform>()
        .set_touch(options.touch || shot.is_touch());
    ui.set_theme_mode(theme.into());
    crate::setup_text_util(&ui);
    crate::window_settings::setup_hex_color(&ui);
    seed(&ui);
    if let Some((red, green, blue)) = options.accent {
        ui.set_accent_color(Color::from_rgb_u8(red, green, blue));
    }
    configure(&ui, shot);
    let needs_layout = matches!(shot.screen, "menu" | "view-group" | "tools-group");
    if !needs_layout {
        open_screen(&ui, shot);
    }
    if shot.screen == "agents" {
        // Before the first layout, so a list on the second page opens
        let (page, place) = agents_page(shot.state);
        ui.set_agents_page(page);
        ui.set_agents_where(place.into());
    }
    ui.show()?;
    let size = window.pixel_size();
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);

    // Lay out the window before opening popups, whose origins depend on
    // the geometry of the items that open them.
    window.paint_into(&mut pixels);
    if needs_layout {
        open_screen(&ui, shot);
    }
    after_open(&ui, shot);
    // Let Slint evaluate change handlers and finish its short UI
    // transitions on a fixed clock, without a GUI event loop.
    slint::platform::update_timers_and_animations();
    window.paint_into(&mut pixels);
    Ok(Staged { ui, window, pixels })
}

/// What a user does once the screen is open: a key, a popup
fn after_open(ui: &App, shot: &Shot) {
    match (shot.screen, shot.state) {
        (_, "scrolled-end") => press(ui, Key::End),
        // Enter in the form's first field saves it, and the save fails
        ("edit-favorite", "error") => press(ui, Key::Return),
        _ if shot.name == "scheduler-save-error" => press(ui, Key::Return),
        _ if shot.name == "menu-view-end" => press(ui, Key::End),
        // Up from the top lands on the last row, Connections; then
        // Statistics, then Equalizer
        _ if shot.name == "menu-tools-keys" => {
            for _ in 0..3 {
                press(ui, Key::UpArrow);
                slint::platform::update_timers_and_animations();
            }
        }
        // Down from the text field goes into the list, then moves in it
        ("search", "long-text") => type_text(
            ui,
            "classical music from the late romantic period with a long name that runs past the field",
        ),
        ("search", "keyboard") => {
            for _ in 0..2 {
                press(ui, Key::DownArrow);
                slint::platform::update_timers_and_animations();
            }
        }
        // From the search field: its ✕, Search, Country and its ✕, Genre
        // and its ✕, Reset, then the order
        ("search", "long-filters-keys") => {
            for _ in 0..SORT_PILL_TABS {
                press(ui, Key::Tab);
                slint::platform::update_timers_and_animations();
            }
        }
        // From the search field: its ✕, Search, the three orders, the
        // Country head, then its countries
        ("search", "side-keys") => {
            let tabs = [Key::Tab; 7];
            for key in tabs.into_iter().chain([Key::DownArrow, Key::DownArrow]) {
                press(ui, key);
                slint::platform::update_timers_and_animations();
            }
        }
        // Tab to the hex field, type and press Enter
        ("accent", "hex" | "hex-invalid") => {
            for _ in 0..HEX_FIELD_TABS {
                press(ui, Key::Tab);
            }
            type_text(
                ui,
                if shot.state == "hex" {
                    " C97718 "
                } else {
                    "#12g"
                },
            );
            press(ui, Key::Return);
        }
        _ => {}
    }
    if shot.screen == "main" && matches!(shot.state, "chip-bubble" | "schedule-bubble") {
        // The pointer on the chip after the status, under the station
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(300.0, 112.0),
        });
    }
    if shot.name == "edit-favorite-long" {
        // The pointer on the second stream row
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(300.0, 266.0),
        });
    }
    if shot.screen == "favorite-menu" {
        ui.set_snapshot_favorite_menu(shot.state.into());
    }
    if shot.screen == "bubble" {
        // Every "agents…" state opens the agents chip's bubble
        let bubble = if shot.state.starts_with("agents") {
            "agents"
        } else {
            shot.state
        };
        ui.set_snapshot_bubble(bubble.into());
    }
    if shot.screen == "accent" && shot.state == "white" {
        ui.set_accent_color(Color::from_rgb_u8(0xff, 0xff, 0xff));
    }
    if shot.state == "presets" {
        // A preset in use, so the list shows its tick
        ui.set_eq_preset_name("Rock".into());
        ui.set_snapshot_preset_menu(true);
    }
    ui.set_snapshot_overlay(shot.state.into());
    if shot.screen == "search" && shot.state.starts_with("filter-") {
        use_filter_list(ui, shot.state);
    }
    if shot.screen == "search" {
        match shot.state {
            "more-country" => use_filter_list(ui, "filter-country"),
            "more-loading" => use_filter_list(ui, "filter-loading"),
            "more-error" => use_filter_list(ui, "filter-error"),
            _ => {}
        }
    }
}

/// Tab presses from Search Stations' field to the order pill while a name
/// is typed and both filters are set
const SORT_PILL_TABS: usize = 8;

/// What a user does in a filter's list of Search Stations, once it opens
fn use_filter_list(ui: &App, state: &str) {
    // The list opens when the overlay's change is seen
    slint::platform::update_timers_and_animations();
    match state {
        "filter-country" | "filter-osk" => type_text(ui, "uni"),
        "filter-no-match" => type_text(ui, "Atlantis"),
        // Down from the text box goes into the list, then moves in it
        "filter-keys" => {
            for _ in 0..3 {
                press(ui, Key::DownArrow);
                slint::platform::update_timers_and_animations();
            }
        }
        "filter-loading" => {
            ui.set_filter_entries(ModelRc::default());
            ui.set_filter_entries_loading(true);
        }
        "filter-error" => {
            ui.set_filter_entries(ModelRc::default());
            ui.set_filter_entries_error("The station directory did not respond.".into());
        }
        _ => {}
    }
}

/// Tab presses from an opened Accent Color dialog to its hex field
const HEX_FIELD_TABS: usize = 13;

/// Type `text` a character at a time
fn type_text(ui: &App, text: &str) {
    for c in text.chars() {
        let text = SharedString::from(c.to_string());
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
}

/// Press and release one key
fn press(ui: &App, key: Key) {
    let text = SharedString::from(key);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn paint(window: &MinimalSoftwareWindow, pixels: &mut SharedPixelBuffer<Rgb8Pixel>) {
    window.request_redraw();
    let stride = pixels.width() as usize;
    window.draw_if_needed(|renderer| {
        renderer.render(pixels.make_mut_slice(), stride);
    });
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items.into_iter().collect::<Vec<_>>()))
}

fn strings<'a>(items: impl IntoIterator<Item = &'a str>) -> ModelRc<SharedString> {
    model(items.into_iter().map(SharedString::from))
}

const STATIONS: [(&str, &str, [u8; 3]); 8] = [
    ("Harbour Jazz", "United Kingdom", [33, 109, 116]),
    ("North Coast FM", "Ireland", [60, 105, 65]),
    ("Studio Canal", "France", [129, 67, 125]),
    ("Midnight Assembly", "United Kingdom", [42, 74, 139]),
    ("Küste Kultur", "Germany", [153, 73, 50]),
    ("Radio Verde", "Portugal", [38, 114, 88]),
    ("Dawn Sessions", "Canada", [155, 68, 88]),
    ("Sundial Radio", "Australia", [157, 105, 35]),
];

fn logo(index: usize) -> Image {
    let [red, green, blue] = STATIONS[index].2;
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(64, 64);
    for (i, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        let x = (i % 64) as i32 - 32;
        let y = (i / 64) as i32 - 32;
        let ring = (x * x + y * y) / 90;
        let stripe = if (x + y + index as i32 * 3).rem_euclid(19) < 7 {
            28
        } else {
            0
        };
        let glow = (24 - ring).max(0) as u8 + stripe;
        *pixel = Rgb8Pixel::new(red + glow, green + glow, blue + glow);
    }
    Image::from_rgb8(pixels)
}

fn station_url(index: usize) -> SharedString {
    format!("https://radio.example/stream/{}", index + 1).into()
}

/// The streams of fixture station `index`: its own, or with `several`
/// that one and two backups, as the directory lists a station
fn fixture_streams(index: usize, several: bool) -> ModelRc<crate::StationStream> {
    use radiotrope_app::data::types::Stream;
    let own = Stream::new(station_url(index).as_str());
    let streams = if several {
        vec![
            own.with_audio_info(Some("AAC".into()), Some(192)),
            Stream::new(format!(
                "https://backup.radio.example/stream/{}.mp3",
                index + 1
            ))
            .with_audio_info(Some("MP3".into()), Some(128)),
            Stream::new(format!(
                "https://relay.radio.example/a-long-mount-name/stream-{}-low.mp3",
                index + 1
            ))
            .with_audio_info(Some("MP3".into()), Some(64)),
        ]
    } else {
        vec![own]
    };
    model(streams.iter().map(crate::stream_edit::row))
}

fn seed(ui: &App) {
    ui.set_favorites_list(model(STATIONS.iter().enumerate().map(
        |(index, &(name, country, _))| {
            FavoriteStation {
                id: format!("station-{index}").into(),
                name: name.into(),
                country: country.into(),
                url: station_url(index),
                streams: fixture_streams(index, index == 1),
                logo_url: format!("https://radio.example/logos/{}.png", index + 1).into(),
                listen_time: radiotrope_app::text::minutes(
                    ((8 - index) * 60 + 34 + index * 2) as u64 * 60,
                )
                .into(),
                last_played: if index == 0 { "Today" } else { "Yesterday" }.into(),
                play_count: 27 - index as i32 * 3,
                session_time: if index == 0 { "24 min" } else { "" }.into(),
            }
        },
    )));
    ui.set_favorite_logos(model((0..STATIONS.len()).map(logo)));
    ui.set_station_name(STATIONS[0].0.into());
    ui.set_station_country(STATIONS[0].1.into());
    ui.set_station_url(station_url(0));
    ui.set_station_logo_url("https://radio.example/logos/1.png".into());
    ui.set_current_logo(logo(0));
    ui.set_is_station_favorited(true);
    ui.set_codec_info("AAC · 192 kbps · 48 kHz · Stereo".into());
    ui.set_is_playing(true);
    ui.set_status_text(status::PLAYING.into());
    ui.set_show_visualizer(true);
    ui.set_viz_mode("wave".into());
    let viz = ui.global::<VizData>();
    viz.set_active(true);
    viz.set_has_signal(true);
    viz.set_vu_left(0.72);
    viz.set_vu_right(0.61);
    viz.set_spectrum(model([
        0.66, 0.71, 0.63, 0.50, 0.39, 0.56, 0.62, 0.43, 0.30, 0.41, 0.38, 0.26, 0.20, 0.26, 0.17,
        0.09,
    ]));
    viz.set_columns(model([0.69, 0.57, 0.48, 0.53, 0.36, 0.32, 0.23, 0.13]));
    viz.set_peaks(model([0.86, 0.71, 0.72, 0.78, 0.52, 0.43, 0.39, 0.27]));
    ui.set_can_record(true);
    ui.set_now_playing_title("The Cedar Quartet — Blue Hour".into());
    ui.set_volume(0.72);
    // The fade level: the slider at rest, not mid-fade (see main-fade-in)
    ui.set_volume_level(1.0);
    ui.set_show_station_stats(true);

    ui.set_eq_enabled(true);
    ui.set_eq_preset_name("".into());
    ui.set_eq_preamp(-2.0);
    ui.set_eq_band0(3.0);
    ui.set_eq_band1(2.0);
    ui.set_eq_band2(1.0);
    ui.set_eq_band3(-1.0);
    ui.set_eq_band4(-2.0);
    ui.set_eq_band6(1.0);
    ui.set_eq_band7(2.0);
    ui.set_eq_band8(1.0);
    show_eq_presets(ui);
    ui.set_hiss_reducer("light".into());
    ui.set_crackle_filter("strong".into());
    ui.set_recording_folder("/home/radio/Music/Radiotrope".into());
    ui.set_recording_default_folder(ui.get_recording_folder());
    ui.set_recording_format("mp3".into());
    ui.set_recording_bitrate(192);
    ui.set_record_with_eq(true);

    seed_schedule(ui);
    seed_connections(ui);
    seed_statistics(ui);
    let about = ui.global::<AboutInfo>();
    about.set_version(env!("CARGO_PKG_VERSION").into());
    about.set_commit("a1b2c3d45".into());
    about.set_commit_date("2026-11-01".into());
    about.set_platform("Linux x86_64".into());
    about.set_config_dir("/home/radio/.config/radiotrope".into());
    about.set_cache_dir("/home/radio/.cache/radiotrope".into());
    ui.set_quit_recording_line(crate::quit_ui::recording_line(Some("Harbour Jazz")).into());
    ui.set_quit_schedule_line(
        crate::quit_ui::schedule_line(2, "Record Harbour Jazz", "tomorrow at 07:00").into(),
    );
    ui.set_quit_can_keep_running(true);
    about.set_log_file("/home/radio/.local/state/radiotrope/radiotrope.log".into());
    about.set_repository(env!("CARGO_PKG_REPOSITORY").into());
    about.set_license(crate::license_label(env!("CARGO_PKG_LICENSE")).into());
    about.set_authors(crate::author_names(env!("CARGO_PKG_AUTHORS")).into());
}

fn seed_schedule(ui: &App) {
    ui.set_schedule_stations(strings(STATIONS.iter().map(|station| station.0)));
    ui.set_schedule_dates(strings([
        "Today, Sun 22 Nov",
        "Tomorrow, Mon 23 Nov",
        "Tue 24 Nov",
    ]));
    ui.set_schedule_today(0);
    ui.set_schedule_next("Next: Tomorrow 07:00, Harbour Jazz".into());
    ui.set_schedule_rows(model([
        ScheduleRow {
            id: 1,
            enabled: true,
            time: "07:00".into(),
            action: "play".into(),
            title: "Harbour Jazz".into(),
            details: "Weekdays · for 1 h · fade in".into(),
            running: false,
            last: Default::default(),
            last_bad: false,
        },
        ScheduleRow {
            id: 2,
            enabled: true,
            time: "19:30".into(),
            action: "record".into(),
            title: "North Coast FM".into(),
            details: "Friday · for 45 min".into(),
            running: false,
            last: Default::default(),
            last_bad: false,
        },
        ScheduleRow {
            id: 3,
            enabled: false,
            time: "23:45".into(),
            action: "stop".into(),
            title: "Stop playback".into(),
            details: "Every day".into(),
            running: false,
            last: Default::default(),
            last_bad: false,
        },
    ]));
    ui.on_schedule_draft(|id| {
        let editing = id != 0;
        ScheduleDraft {
            id,
            action: "play".into(),
            station: 0,
            start: if editing { "07:00" } else { "18:30" }.into(),
            once: !editing,
            date: 0,
            days: model([true, true, true, true, true, false, false]),
            end_kind: if editing { "after" } else { "never" }.into(),
            end_after: "60".into(),
            end_at: "22:00".into(),
            volume: 0,
            fade: editing,
            fallback: false,
        }
    });
}

/// The example address of this computer on the local network
const LAN_IP: &str = "192.0.2.42";

fn seed_connections(ui: &App) {
    ui.set_agents_available(true);
    ui.set_agents_apps(strings(AgentApp::ALL.iter().map(|app| app.label())));
    ui.set_agents_auths(strings(McpAuth::ALL.iter().map(|auth| auth.label())));
    ui.set_agents_auth(1);
    let interface = format!("wlan0 ({LAN_IP})");
    ui.set_agents_listen_options(strings([
        "This computer only",
        interface.as_str(),
        "All networks",
    ]));
    ui.set_agents_listen(1);
    ui.set_agents_listen_local(false);
    let port = radiotrope_app::config::mcp::DEFAULT_ADDRESS
        .rsplit_once(':')
        .map_or("8765", |(_, port)| port);
    ui.set_agents_port(port.into());
    // As long as a real token: 64 hex characters
    ui.set_agents_token(AGENTS_TOKEN.into());
    ui.set_agents_url(format!("http://{LAN_IP}:{port}/mcp").into());
    show_agent_lines(ui, AgentApp::ClaudeCode, false);

    ui.set_remote_name("Living Room Radio".into());
    ui.set_remote_name_placeholder("Radiotrope".into());
    ui.set_remote_address(format!("{LAN_IP}:{REMOTE_PORT}").into());
    ui.set_remote_address_note(crate::remote_ui::address_note().into());
    ui.set_remote_devices(model([
        RemoteDevice {
            id: "phone-1".into(),
            name: "Maya's phone".into(),
            seen: "Used just now".into(),
            connected: true,
            listening: true,
        },
        RemoteDevice {
            id: "phone-3".into(),
            name: "Studio iPad".into(),
            seen: "Used just now".into(),
            connected: true,
            listening: false,
        },
        RemoteDevice {
            id: "phone-2".into(),
            name: "Kitchen tablet".into(),
            seen: "Used yesterday".into(),
            connected: false,
            listening: false,
        },
    ]));
}

/// An example token, as long as a real one
const AGENTS_TOKEN: &str = "3f9c0a7be21d48c6a5f0e9b7d2c14a86f3e0b9d7c5a2148e6f0b3d9c7a5e21b4";

/// An IPv6 address, the longest kind
const LAN_IP6: &str = "2001:db8:4a7f:91c3:5e2d:8b06:f1a9:3c47";

/// The setup texts for `app`, picked in the dialog; `long`: for a player
/// installed deep in a folder, with a data folder of its own
fn show_agent_lines(ui: &App, app: AgentApp, long: bool) {
    let index = AgentApp::ALL.iter().position(|a| *a == app).unwrap_or(0);
    ui.set_agents_app(index as i32);
    // Not the program's own path, which differs on every machine
    if long {
        crate::show_agent_lines_for(
            ui,
            "/home/alexandra.konstantinidou/.local/share/applications/radiotrope/radiotrope",
            Some(Path::new(
                "/home/alexandra.konstantinidou/Music/Radio Players/Living Room Test Player",
            )),
        );
    } else {
        crate::show_agent_lines_for(ui, "radiotrope", None);
    }
}

/// The page and the place an Agents shot shows: (page, "here" or "there")
fn agents_page(state: &str) -> (i32, &'static str) {
    match state {
        "network"
        | "network-off"
        | "interface"
        | "auth"
        | "new-token"
        | "token-error"
        | "network-status-error"
        | "network-open"
        | "network-long" => (1, "here"),
        "off" | "agent" | "json" | "standalone" => (0, "here"),
        _ => (0, "there"),
    }
}

fn seed_statistics(ui: &App) {
    let ui = ui.global::<crate::StatsData>();
    crate::show_health(&ui, &HealthState::Healthy);
    ui.set_playtime("24:18".into());
    ui.set_codec("AAC".into());
    ui.set_bitrate("192 kbps".into());
    ui.set_sample_rate("48 kHz".into());
    ui.set_channels("Stereo".into());
    ui.set_received("33.4 MB".into());
    ui.set_segments(MISSING.into());
    ui.set_throughput("197 kbps".into());
    ui.set_buffer_level("352 KB".into());
    ui.set_buffer_capacity("512 KB".into());
    ui.set_frames_played("68,343".into());
    ui.set_decode_errors("0".into());
    ui.set_underruns("0".into());
    ui.set_hum("50 Hz".into());
    ui.set_leveler("−2.4 dB".into());
}

fn configure(ui: &App, shot: &Shot) {
    if shot.name == "menu-zoom-pending" {
        ui.global::<ViewOptions>().set_zoom(130);
    }
    // What the View menu leaves out on macOS, on any system
    if shot.name.ends_with("-macos") {
        ui.global::<crate::Platform>().set_macos(true);
    }
    // View > Window > Rounded Corners off: the window, menus and dialogs
    // are square
    if shot.name.ends_with("-square") {
        ui.set_rounded_corners(false);
    }
    configure_updates(ui, shot);
    match shot.screen {
        "main" => match shot.state {
            "stopped" | "loading" | "reconnecting" | "waiting" | "error" | "error-long"
            | "empty" | "empty-schedule" => {
                ui.set_is_playing(false);
                let viz = ui.global::<VizData>();
                viz.set_active(false);
                viz.set_has_signal(false);
                ui.set_status_text(status::STOPPED.into());
                ui.set_can_record(false);
                ui.set_now_playing_title("".into());
                ui.set_codec_info("".into());
                match shot.state {
                    "loading" => {
                        ui.set_is_loading(true);
                        ui.set_status_text(status::CONNECTING.into());
                    }
                    "reconnecting" => {
                        ui.set_is_loading(true);
                        ui.set_status_text(status::RECONNECTING.into());
                    }
                    "waiting" => {
                        ui.set_is_loading(true);
                        ui.set_status_text(status::WAITING_FOR_DATA.into());
                    }
                    "error" => {
                        ui.set_is_error(true);
                        ui.set_status_text("Can't connect to radio.example".into());
                    }
                    "error-long" => {
                        ui.set_is_error(true);
                        ui.set_status_text(
                            "Can't connect to stream.harbour-jazz-radio.example".into(),
                        );
                    }
                    "empty" | "empty-schedule" => {
                        ui.set_station_url("".into());
                        ui.set_station_name(crate::UNNAMED_STATION.into());
                        ui.set_status_text(status::READY.into());
                        ui.set_station_country("".into());
                        ui.set_is_station_favorited(false);
                        ui.set_current_logo(Image::default());
                        ui.set_favorites_list(ModelRc::default());
                        ui.set_favorite_logos(ModelRc::default());
                    }
                    _ => {}
                }
                if shot.state == "empty-schedule" {
                    configure_countdown(ui);
                }
            }
            // The station plays on; the list is empty and the offer is up
            "empty-undo" => {
                ui.set_is_station_favorited(false);
                ui.set_favorites_list(ModelRc::default());
                ui.set_favorite_logos(ModelRc::default());
                ui.set_favorite_undo(1);
            }
            // The first three favorites only, the first one playing
            "few" => {
                let favorites = ui.get_favorites_list();
                ui.set_favorites_list(model(favorites.iter().take(3)));
            }
            "sleep" => {
                configure_sleep(ui);
            }
            "schedule" | "schedule-bubble" => configure_countdown(ui),
            "chips" => {
                configure_countdown(ui);
                configure_saved(ui);
            }
            "chips-crowded" => {
                configure_countdown(ui);
                configure_saved(ui);
                configure_sleep(ui);
                ui.set_is_recording(true);
                ui.set_recording_text("2:36".into());
                ui.set_recording_size("3.6 MB".into());
            }
            "schedule-started" => {
                ui.set_schedule_label("Play · Harbour Jazz".into());
                ui.set_schedule_label_closable(true);
                ui.set_schedule_detail(
                    "Started 19:30 · Play Harbour Jazz · until 20:15 · repeats weekdays".into(),
                );
            }
            "alarm" => {
                ui.set_schedule_detail(
                    "The station didn't start, so the alarm sound plays instead.".into(),
                );
                ui.set_schedule_label("Alarm mode".into());
                ui.set_schedule_label_bell(true);
                ui.set_schedule_label_closable(true);
            }
            "undo" => ui.set_favorite_undo(1),
            "recording" | "recording-confirm" | "armed" => {
                ui.set_is_recording(true);
                ui.set_recording_text("2:36".into());
                ui.set_recording_size("3.6 MB".into());
            }
            "recording-saved" => configure_saved(ui),
            "recording-error" => {
                ui.set_recording_notice("Recording failed".into());
                ui.set_recording_notice_kind("error".into());
                ui.set_recording_notice_stays(true);
            }
            "notice-error" | "chip-bubble" => {
                ui.set_recording_notice(
                    "Recording stopped: no space left on device. Saved Harbour Jazz - 2026-11-20 19-30-00.mp3".into(),
                );
                ui.set_recording_notice_kind("error".into());
                ui.set_recording_notice_stays(true);
            }
            "notice-missed" => {
                ui.set_recording_notice("Missed 07:00: Play Harbour Jazz".into());
                ui.set_recording_notice_detail(
                    "Missed Fri 07:00 · Play Harbour Jazz · for 1 h · repeats weekdays\n\
                     Radiotrope wasn't running, or the computer was asleep."
                        .into(),
                );
                ui.set_recording_notice_kind("scheduler".into());
                ui.set_recording_notice_stays(true);
            }
            "save-error" => {
                ui.set_save_error("Can't save favorites: no space left on device".into());
            }
            "muted" => ui.set_is_muted(true),
            "fade-in" => ui.set_volume_level(0.72),
            "long-names" => configure_long_names(ui),
            "accent-purple" => ui.set_accent_color(Color::from_rgb_u8(0x91, 0x41, 0xac)),
            "accent-white" => ui.set_accent_color(Color::from_rgb_u8(0xff, 0xff, 0xff)),
            "accent-black" => ui.set_accent_color(Color::from_rgb_u8(0x0a, 0x0a, 0x0a)),
            "no-logo" | "no-logo-white" | "no-logo-black" => {
                // The current station and the third one have no logo
                ui.set_current_logo(Image::default());
                ui.set_favorite_logos(model((0..STATIONS.len()).map(|index| {
                    if index % 2 == 0 {
                        Image::default()
                    } else {
                        logo(index)
                    }
                })));
                match shot.state {
                    "no-logo-white" => ui.set_accent_color(Color::from_rgb_u8(0xff, 0xff, 0xff)),
                    "no-logo-black" => ui.set_accent_color(Color::from_rgb_u8(0x0a, 0x0a, 0x0a)),
                    _ => {}
                }
            }
            "system-frame" => ui.set_custom_frame(false),
            "title-bubble" => ui.set_now_playing_title("The Cedar Quartet and the North Coast Orchestra — Blue Hour: Live at Harbour Hall, second set (late-night encore and extended improvisation)".into()),
            "no-stats" => ui.set_show_station_stats(false),
            _ => {}
        },
        "visualizer" => ui.set_viz_mode(shot.state.into()),
        "search" => {
            if matches!(
                shot.state,
                "filtered"
                    | "filtered-empty"
                    | "next-loading"
                    | "next-error"
                    | "reloading"
                    | "more-country-list"
            ) {
                ui.set_snapshot_country_flag(flag_image(Some("GB"), None));
            }
            if shot.state == "filtered-other" {
                ui.set_snapshot_country_flag(flag_image(Some("PT"), None));
            }
            if shot.state.starts_with("long-filters") {
                ui.set_snapshot_country_flag(flag_image(Some("AE"), None));
            }
            if matches!(
                shot.state,
                "results"
                    | "popular"
                    | "no-logos"
                    | "filtered"
                    | "next-loading"
                    | "next-error"
                    | "reloading"
                    | "keyboard"
                    | "osk"
                    | "streams"
                    | "sort"
                    | "sorted"
                    | "filtered-other"
            ) || shot.state.starts_with("filter-")
                || shot.state.starts_with("side-")
                || shot.state.starts_with("more-")
                || shot.state.starts_with("long-filters")
            {
                set_results(ui);
            }
            // A name alone finds more than one page
            if matches!(shot.state, "results" | "popular" | "sort" | "sorted")
                || shot.state.starts_with("side-")
                || shot.state.starts_with("more-")
            {
                ui.set_has_more(true);
                ui.set_search_total(1280);
            }
            // The longest pills beside the longest count the row has to
            // take: "24 of 12480 stations"
            if shot.state.starts_with("long-filters") {
                ui.set_has_more(true);
                ui.set_search_total(12_480);
            }
            if shot.state == "no-logos" {
                ui.set_browse_logos(ModelRc::default());
            }
            install_filter_lists(ui);
            // The side panel's picks on their way, or not to be had
            if shot.state == "side-loading" {
                let ui_weak = ui.as_weak();
                ui.on_load_top_filters(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_top_filters_loading(true);
                    }
                });
            }
            if shot.state == "side-error" {
                let ui_weak = ui.as_weak();
                ui.on_load_top_filters(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_top_filters_error("The station directory did not respond.".into());
                    }
                });
            }
            if shot.name == "search-undo" {
                ui.set_favorite_undo(1);
            }
            if shot.state == "loading" {
                ui.set_search_loading(true);
            }
            if shot.state == "next-loading" {
                ui.set_has_more(true);
                ui.set_search_total(310);
                ui.set_search_loading_more(true);
            }
            if matches!(shot.state, "error" | "next-error") {
                ui.set_search_error("The station directory did not respond.".into());
            }
            if matches!(shot.state, "row-loading" | "row-failed") {
                // The third result picked from the list: the window plays it
                set_results(ui);
                let picked = ui.get_search_results().row_data(2).unwrap_or_default();
                ui.set_station_name(picked.name);
                ui.set_station_url(picked.url);
                ui.set_is_station_favorited(false);
                ui.set_is_playing(false);
                ui.set_now_playing_title("".into());
                ui.set_codec_info("".into());
                if shot.state == "row-loading" {
                    ui.set_is_loading(true);
                    ui.set_status_text(status::CONNECTING.into());
                } else {
                    ui.set_is_error(true);
                    ui.set_status_text("Can't connect to radio.example".into());
                }
            }
        }
        "edit-favorite" if shot.state == "long" => configure_long_urls(ui),
        "edit-favorite" if shot.state == "error" => {
            ui.on_edit_favorite(|_| {
                "Can't save: this favorite was removed. Close and try again.".into()
            });
        }
        "recording" if shot.state == "folder-error" => {
            ui.set_recording_folder_error(
                "Can't open the folder: Permission denied (os error 13)".into(),
            );
        }
        "schedule" if shot.state == "last-result" => {
            let last = [
                ("Last: played · Fri 07:00", false),
                ("Last: failed, no space left on device · Fri 19:30", true),
                ("Last: missed · Thu 23:45", true),
            ];
            let rows: Vec<ScheduleRow> = ui
                .get_schedule_rows()
                .iter()
                .zip(last)
                .map(|(row, (last, last_bad))| ScheduleRow {
                    last: last.into(),
                    last_bad,
                    ..row
                })
                .collect();
            ui.set_schedule_rows(model(rows));
        }
        "schedule" if shot.state == "empty" => {
            ui.set_schedule_rows(ModelRc::default());
            ui.set_schedule_next("".into());
        }
        "schedule" if shot.name == "scheduler-save-error" => ui.on_schedule_save(|draft| {
            format!(
                "{} has already passed today. Pick a later time or another day.",
                draft.start
            )
            .into()
        }),
        "sleep" if shot.state == "running" => configure_sleep(ui),
        "sleep" if shot.name == "sleep-nothing-playing" => {
            ui.set_is_playing(false);
            ui.set_is_loading(false);
        }
        "schedule" if shot.name == "scheduler-no-stations" => {
            ui.set_schedule_stations(ModelRc::default());
        }
        "import" => {
            ui.set_import_subtitle("12 stations found in favorites.json".into());
            ui.set_import_add_summary("Add 5 new stations".into());
            ui.set_import_replace_summary("Replace your list with 12 stations".into());
            if shot.state == "result" {
                ui.set_import_message("Favorites imported".into());
                ui.set_import_message_detail("Added 5 stations and skipped 7 duplicates.".into());
                ui.set_import_can_undo(true);
            } else if shot.state == "error" {
                ui.set_import_message("Can't read the file: permission denied".into());
                ui.set_import_message_detail(
                    "The selected file could not be read as a favorites list.".into(),
                );
                ui.set_import_message_error(true);
            }
            ui.set_show_import_favorites(true);
        }
        "bubble" => {
            if shot.state == "agents" {
                ui.set_agent_count(1);
                ui.set_agent_list(model([
                    AgentRow {
                        name: "Claude Code".into(),
                        place: "This computer".into(),
                        network: false,
                        seen: "Connected".into(),
                        connected: true,
                    },
                    AgentRow {
                        name: "Studio assistant".into(),
                        place: "192.0.2.18".into(),
                        network: true,
                        seen: "4 min ago".into(),
                        connected: false,
                    },
                ]));
            } else if shot.state == "agents-one-address" {
                // As the server counts them: two 2026-07-28 clients, which
                // have no sessions, calling from one address
                let presence = crate::mcp::presence::Presence::default();
                let ip = LAN_IP.parse().expect("an address");
                presence.client_seen(ip, "claude-code");
                presence.client_seen(ip, "codex-mcp-client");
                let rows = crate::agents_ui::agent_rows(&presence);
                ui.set_agent_count(rows.len() as i32);
                ui.set_agent_list(model(rows));
            } else if shot.state == "phones-one" {
                ui.set_remote_phones(model([ConnectedPhone {
                    name: "Maya's phone".into(),
                    listening: false,
                }]));
            } else {
                ui.set_remote_phones(model([
                    ConnectedPhone {
                        name: "Maya's phone".into(),
                        listening: true,
                    },
                    ConnectedPhone {
                        name: "Studio iPad".into(),
                        listening: false,
                    },
                ]));
                ui.set_remote_phones_listening(1);
            }
        }
        "agents" => configure_agents(ui, shot.state),
        "statistics" => match shot.state {
            "failed" => crate::show_health(
                &ui.global::<crate::StatsData>(),
                &HealthState::Failed(FailureReason::StreamStall),
            ),
            "stopped" => crate::clear_stats_ui(ui),
            _ => {}
        },
        "remote" if shot.state != "off" => {
            ui.set_remote_on(true);
            match shot.state {
                "status-info" => {
                    ui.set_remote_status(format!("Can't start Remote Control: port {REMOTE_PORT} is in use by another program. Close that program and try again.").into());
                    ui.set_remote_address("".into());
                    ui.set_remote_status_error(true);
                    ui.set_remote_status_short("Can't start".into());
                }
                "code" => {
                    ui.set_pairing_device("Maya's phone".into());
                    ui.set_pairing_code("483 621".into());
                    ui.set_pairing_seconds(52);
                    ui.set_pairing_shown(true);
                    // Cancel and Esc hide it, as in the app
                    let ui_weak = ui.as_weak();
                    ui.on_remote_cancel_pairing(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_pairing_shown(false);
                        }
                    });
                }
                "qr" => {
                    ui.set_pairing_qr(
                        qr_image("https://radio.example/pair?snapshot=3dfa70aab4e18507")
                            .expect("the fixed pairing payload fits in a QR code"),
                    );
                    ui.set_pairing_qr_seconds(88);
                    ui.set_pairing_qr_shown(true);
                    let ui_weak = ui.as_weak();
                    ui.on_remote_cancel_qr(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_pairing_qr_shown(false);
                        }
                    });
                }
                "no-phones" => ui.set_remote_devices(ModelRc::default()),
                _ => {}
            }
        }
        _ => {}
    }
}

fn open_screen(ui: &App, shot: &Shot) {
    ui.invoke_snapshot_open(shot.screen.into(), shot.state.into());
}

/// The Agents dialog's state for one shot
fn configure_agents(ui: &App, state: &str) {
    let long = matches!(state, "long" | "network-long");
    if long {
        let port = ui.get_agents_port();
        ui.set_agents_listen_options(strings([
            "This computer only",
            &format!("enx00e04c68a1b2 ({LAN_IP6})"),
            "All networks",
        ]));
        ui.set_agents_url(format!("http://[{LAN_IP6}]:{port}/mcp").into());
    }
    if !matches!(
        state,
        "off" | "there-off" | "network-off" | "agent" | "json" | "standalone"
    ) {
        ui.set_agents_network(true);
        if matches!(state, "status-error" | "network-status-error") {
            ui.set_agents_status(
                format!(
                    "Can't listen on {LAN_IP}:{}: Address already in use (os error 98)",
                    ui.get_agents_port()
                )
                .into(),
            );
            ui.set_agents_status_error(true);
        } else {
            ui.set_agents_status(format!("Listening on {}", ui.get_agents_url()).into());
        }
    }
    if state == "network-open" {
        ui.set_agents_auth(0);
    }
    if state == "token-error" {
        ui.set_agents_token_error("Can't make a new token: permission denied".into());
    }
    if state == "standalone" {
        ui.set_agents_available(false);
    }
    if state == "kiosk" {
        ui.set_snapshot_kiosk(true);
    }
    ui.set_agents_connected(
        if matches!(state, "on" | "kiosk" | "long") {
            "Connected: Claude Code"
        } else {
            "No agent connected yet"
        }
        .into(),
    );
    let app = match state {
        "json" => AgentApp::Cursor,
        "codex-toml" => AgentApp::Codex,
        "claude-desktop" => AgentApp::ClaudeDesktop,
        "long" | "network-long" => AgentApp::VsCode,
        _ => AgentApp::ClaudeCode,
    };
    show_agent_lines(ui, app, long);
}

/// Help's update rows and About's update line, with the texts the app shows
fn configure_updates(ui: &App, shot: &Shot) {
    use crate::update_ui::{show_view, view, Phase};
    use radiotrope_app::update::{Mode, Version};

    // A build that looks for updates, with nothing new
    let updates = ui.global::<crate::Updates>();
    updates.set_enabled(true);
    updates.set_auto_check(true);
    let (phase, newer, mode) = match shot.name {
        "menu-help-update" | "about-update" => (Phase::Quiet, true, Mode::SelfUpdate),
        "about-update-downloading" => (Phase::Downloading(Some(42)), true, Mode::SelfUpdate),
        "about-update-ready" => (Phase::Ready, true, Mode::SelfUpdate),
        "about-update-notify" => (Phase::Quiet, true, Mode::Notify),
        "about-up-to-date" => (Phase::UpToDate, false, Mode::SelfUpdate),
        "about-update-check-failed" => (Phase::CheckFailed, false, Mode::SelfUpdate),
        _ => return,
    };
    let version = Version {
        major: 0,
        minor: 2,
        patch: 0,
        pre: String::new(),
    };
    show_view(ui, &view(phase, newer.then_some(&version), mode));
}

/// The first favorite (the one Edit Favorite opens) with a logo URL and
/// stream URLs far longer than their fields and rows
fn configure_long_urls(ui: &App) {
    use radiotrope_app::data::types::Stream;
    let long = "https://streaming.radio.example/live/a-very-long-mount-point-name/\
                with/several/levels/of/folders/stream-320k.aac?listener=desktop&token=0123456789abcdef";
    let streams = [
        Stream::new(long).with_audio_info(Some("AAC".into()), Some(320)),
        Stream::new(format!("{long}&backup=1")).with_audio_info(Some("MP3".into()), Some(128)),
        Stream::new(station_url(0).as_str()),
    ];
    let favorites = ui.get_favorites_list();
    let mut first = favorites.row_data(0).unwrap_or_default();
    first.url = long.into();
    first.streams = model(streams.iter().map(crate::stream_edit::row));
    first.logo_url = "https://cdn.radio.example/images/stations/logos/high-resolution/\
                      a-very-long-logo-file-name-for-this-station-2048x2048.png"
        .into();
    favorites.set_row_data(0, first);
}

/// Names longer than the header and the rows have room for
fn configure_long_names(ui: &App) {
    const LONG: [&str; 3] = [
        "Harbour Jazz and Blues: The Late Night Session from the North Atlantic Coast",
        "Radio Nacional de las Islas Atlánticas · Programa Cultural",
        "Midnight Assembly Community Broadcasting Collective",
    ];
    let favorites = ui.get_favorites_list();
    ui.set_favorites_list(model(favorites.iter().enumerate().map(
        |(index, mut station)| {
            if let Some(name) = LONG.get(index) {
                station.name = (*name).into();
            }
            station
        },
    )));
    ui.set_station_name(LONG[0].into());
    ui.set_station_country("United Kingdom of Great Britain and Northern Ireland".into());
}

/// The Scheduler's label counting down to a recording, with its bubble
fn configure_countdown(ui: &App) {
    ui.set_schedule_label("Record in 0:12".into());
    ui.set_schedule_detail(
        "Today 19:30 · Record Harbour Jazz · for 45 min · repeats weekdays".into(),
    );
}

/// The notice of a recording just saved, with its bubble (the full path)
fn configure_saved(ui: &App) {
    ui.set_recording_notice("Saved Harbour Jazz - 2026-11-20 19-30-00.mp3".into());
    ui.set_recording_notice_detail(
        "/home/alex/Music/Radiotrope/Harbour Jazz - 2026-11-20 19-30-00.mp3".into(),
    );
}

fn configure_sleep(ui: &App) {
    ui.set_sleep_active(true);
    ui.set_sleep_left("18:42".into());
    ui.set_sleep_until("23:15".into());
    ui.set_sleep_left_secs(18 * 60 + 42);
    ui.set_sleep_length(30);
    ui.set_sleep_fade(true);
}

/// Search Stations' results: more than any window shows at once
fn set_results(ui: &App) {
    // (name, logo, codec, kbps, country, genres)
    let results: [(&str, usize, &str, i32, &str, &str); 24] = [
        (
            "Harbour Jazz",
            0,
            "AAC",
            192,
            "United Kingdom",
            "Jazz, Soul",
        ),
        (
            "Midnight Assembly",
            3,
            "MP3",
            128,
            "United Kingdom",
            "Blues, Jazz",
        ),
        ("Low Tide Jazz", 4, "MP3", 192, "United Kingdom", "Jazz"),
        (
            "Maple Street Radio",
            7,
            "AAC",
            128,
            "Canada",
            "Ambient, Jazz",
        ),
        (
            "Studio Canal Jazz",
            2,
            "AAC+",
            64,
            "France",
            "Chanson, Jazz",
        ),
        ("Küste Kultur", 4, "MP3", 320, "Germany", "Classical, Jazz"),
        (
            "Radio Verde Lisboa",
            5,
            "AAC",
            96,
            "Portugal",
            "Bossa Nova, Jazz",
        ),
        ("Dawn Sessions", 6, "FLAC", 1411, "Canada", "Jazz, Lo-Fi"),
        ("Sundial Radio", 7, "OPUS", 128, "Australia", "Funk, Jazz"),
        ("North Coast FM", 1, "MP3", 128, "Ireland", "Folk, Jazz"),
        ("Blue Hour 91.5", 3, "AAC", 256, "United States", "Jazz"),
        (
            "The Cedar Room",
            0,
            "MP3",
            192,
            "United States",
            "Jazz, Swing",
        ),
        ("Jazzkeller Nord", 4, "AAC", 128, "Germany", "Bebop, Jazz"),
        (
            "Radio Quai des Brumes",
            2,
            "MP3",
            128,
            "France",
            "Jazz, Soul",
        ),
        ("Smooth Meridian", 6, "AAC+", 48, "Greece", "Smooth Jazz"),
        ("Late Set Radio", 1, "MP3", 160, "Ireland", "Blues, Jazz"),
        ("Vinyl Cellar", 5, "OGG", 192, "Portugal", "Funk, Jazz"),
        ("Kingston Brass", 7, "MP3", 128, "Canada", "Brass, Jazz"),
        (
            "Night Train FM",
            3,
            "AAC",
            128,
            "United Kingdom",
            "Jazz, R&B",
        ),
        ("Café Central", 2, "AAC", 96, "France", "Jazz, Lounge"),
        ("Southbank Swing", 0, "MP3", 128, "Australia", "Jazz, Swing"),
        ("Fjord Jazz", 6, "FLAC", 900, "Norway", "Jazz, Nordic"),
        ("Tokyo Blue Note Relay", 1, "AAC", 192, "Japan", "Jazz"),
        ("Jazz Montevideo", 5, "MP3", 128, "Uruguay", "Latin Jazz"),
    ];
    // The first two are favorites of the fixture, by their address
    let stream_index = |index: usize, logo_index: usize| {
        if index < 2 {
            logo_index
        } else {
            index + STATIONS.len()
        }
    };
    ui.set_search_results(model(results.iter().enumerate().map(
        |(index, &(name, logo_index, codec, bitrate, country, genres))| BrowseStation {
            name: name.into(),
            url: station_url(stream_index(index, logo_index)),
            country: country.into(),
            genres: genres.into(),
            logo_url: "".into(),
            provider_id: format!("directory-{index}").into(),
            codec: codec.into(),
            bitrate,
            // The first, and a few more, have several streams to pick from
            streams: fixture_streams(stream_index(index, logo_index), index % 5 == 0),
            is_favorite: index < 2 || index == 7,
            placeholder: false,
        },
    )));
    ui.set_browse_logos(model(results.iter().map(|result| logo(result.1))));
}

/// The filters' lists of Search Stations, as the directory fills them:
/// opening one shows its entries, and typing narrows them
fn install_filter_lists(ui: &App) {
    crate::browse_ui::install_filter(ui);
    let ui_weak = ui.as_weak();
    ui.on_load_filter_entries(move |kind| {
        let Some(ui) = ui_weak.upgrade() else { return };
        crate::browse_ui::keep_filter_entries(&kind, filter_list(&kind));
        crate::browse_ui::show_filter_entries(&ui);
    });
    // The side panel's picks come from both lists
    let ui_weak = ui.as_weak();
    ui.on_load_top_filters(move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        for kind in ["country", "genre"] {
            crate::browse_ui::keep_filter_entries(kind, filter_list(kind));
        }
        crate::browse_ui::show_top_filters(&ui);
    });
}

fn filter_list(kind: &str) -> Vec<FilterEntry> {
    let entries: &[(&str, &str, i32)] = if kind == "country" {
        &[
            ("France", "FR", 1926),
            ("Germany", "DE", 2550),
            ("Greece", "GR", 412),
            ("Ireland", "IE", 199),
            ("Portugal", "PT", 315),
            ("Reunion", "RE", 12),
            ("Tunisia", "TN", 38),
            ("United Arab Emirates", "AE", 64),
            ("United Kingdom", "GB", 1842),
            ("United States", "US", 6305),
        ]
    } else {
        &[
            ("Ambient", "ambient", 293),
            ("Blues", "blues", 328),
            ("Classical", "classical", 1084),
            ("Drum and Bass", "drum-and-bass", 87),
            ("Hip Hop", "hip-hop", 541),
            ("Jazz", "jazz", 719),
            ("R&B", "r-and-b", 204),
            ("Soul", "soul", 496),
        ]
    };
    let mut entries: Vec<FilterEntry> = entries
        .iter()
        .map(|&(name, code, count)| FilterEntry {
            name: name.into(),
            code: code.into(),
            station_count: count,
            flag: if kind == "country" {
                flag_image(Some(code), None)
            } else {
                Image::default()
            },
        })
        .collect();
    // In the order the app keeps them in
    crate::browse_ui::order_filter_entries(kind, &mut entries);
    entries
}

#[cfg(test)]
#[path = "ui_snapshots_test.rs"]
mod tests;

#[cfg(test)]
#[path = "menu_keys_test.rs"]
mod menu_keys_tests;

#[cfg(test)]
#[path = "key_lists_test.rs"]
mod key_list_tests;

#[cfg(test)]
#[path = "stream_lists_test.rs"]
mod stream_lists_tests;

#[cfg(test)]
#[path = "favorites_keys_test.rs"]
mod favorites_keys_tests;

#[cfg(test)]
#[path = "recording_keys_test.rs"]
mod recording_keys_tests;

#[cfg(test)]
#[path = "accent_drag_test.rs"]
mod accent_drag_tests;

#[cfg(test)]
#[path = "report_plays_test.rs"]
mod report_plays_tests;

#[cfg(test)]
#[path = "zoom_stats_test.rs"]
mod zoom_stats_tests;

#[cfg(test)]
#[path = "status_chip_test.rs"]
mod status_chip_tests;

#[cfg(test)]
#[path = "osk_test.rs"]
mod osk_tests;

#[cfg(all(test, target_os = "linux", feature = "desktop"))]
#[path = "labels_femtovg_test.rs"]
mod labels_femtovg_tests;

#[cfg(all(test, target_os = "linux", feature = "desktop"))]
#[path = "search_scroll_femtovg_measure.rs"]
mod search_scroll_femtovg_measure;

#[cfg(test)]
#[path = "row_reuse_test.rs"]
mod row_reuse_tests;

#[cfg(test)]
#[path = "focus_mode_test.rs"]
mod focus_mode_tests;

#[cfg(test)]
#[path = "focus_ring_audit.rs"]
mod focus_ring_audit;

#[cfg(test)]
#[path = "search_review_test.rs"]
mod search_review_tests;

#[cfg(test)]
#[path = "dialog_fit_test.rs"]
mod dialog_fit_tests;

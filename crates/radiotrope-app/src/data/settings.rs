//! Application settings management
//!
//! User preferences and application state.

use crate::data::storage;
use crate::data::types::Station;
use crate::error::{AppError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Settings data file name
const SETTINGS_FILE: &str = "settings.json";

/// Settings file format version for migrations
const SETTINGS_VERSION: u32 = 1;

/// Fields earlier builds saved and no build reads: not kept with the
/// unknown ones
const RETIRED_FIELDS: &[&str] = &[
    "show_tray_icon",
    "minimize_to_tray",
    "start_minimized",
    "show_notifications",
    // View > Reduce Motion, which was taken out again
    "reduce_motion",
    // View > Window > Always on Top, left to the window manager now
    "always_on_top",
];

/// The version of the Report Play Count dialog's text. Plays are reported
/// only with a yes to this version: when what is sent or kept changes, raise
/// it and the dialog is asked again (with the switch off until then).
/// 2: plays of favorites from the directory are counted too, not only
/// those from Search Stations.
pub const REPORT_PLAYS_CONSENT: u32 = 2;

/// How long [`Settings::update`] waits for another player's update
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// Application settings
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// File format version
    #[serde(default = "default_version")]
    pub version: u32,

    // === Audio ===
    /// Volume level (0.0 - 1.0)
    #[serde(default = "default_volume", deserialize_with = "volume_or_default")]
    pub volume: f32,

    /// Muted state
    #[serde(default)]
    pub muted: bool,

    // === Playback ===
    /// Last played station (for resume)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_station: Option<Station>,

    // === Window ===
    /// Window width in logical pixels
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_width: Option<u32>,

    /// Window height in logical pixels
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_height: Option<u32>,

    // === Appearance ===
    /// Theme preference
    #[serde(default)]
    pub theme: Theme,

    // === System Tray ===
    // Earlier builds saved unused `show_tray_icon`, `minimize_to_tray`,
    // `start_minimized` and `show_notifications`, mostly as true. They are
    // left unread, so nobody finds Close to Tray switched on by them.
    /// Show the icon in the system tray (desktop)
    #[serde(default = "default_true")]
    pub tray_icon: bool,

    /// Closing the window hides it to the tray and keeps playing
    #[serde(default)]
    pub close_to_tray: bool,

    /// Start with the window hidden, only the tray icon showing
    #[serde(default)]
    pub start_in_tray: bool,

    /// Minimizing the window hides it to the tray. Not `minimize_to_tray`,
    /// which old files hold as true.
    #[serde(default)]
    pub hide_on_minimize: bool,

    // === Media keys ===
    /// The media keys, headset buttons and the system's media controls
    /// (MPRIS, Windows' media card, macOS Now Playing) control the player
    /// and show what it plays (desktop)
    #[serde(default = "default_true")]
    pub media_controls: bool,

    // === Visualization ===
    /// Visualization mode (wave, spectrum, mirror, dots, vu, hbars)
    #[serde(default = "default_viz_mode")]
    pub viz_mode: String,

    /// Visualizer colors: "logo" (the icon's gradient) or "accent"
    #[serde(default = "default_viz_palette")]
    pub viz_palette: String,

    /// Show the visualizer tile in the header
    #[serde(default = "default_true")]
    pub show_visualizer: bool,

    /// Show listening stats on favorites rows
    #[serde(default = "default_true")]
    pub show_station_stats: bool,

    /// Accent glow on the header, the controls and dialogs
    #[serde(default = "default_true")]
    pub panel_gradient: bool,

    /// The order of Search Stations' results: "popular" (the best match
    /// first when a name is searched), "name" or "most-played"
    #[serde(default = "default_search_order")]
    pub search_order: String,

    /// Draw our own title bar instead of the system frame (desktop). Not
    /// on macOS: see [`CUSTOM_TITLE_BAR_OFFERED`].
    #[serde(default = "default_custom_title_bar")]
    pub custom_title_bar: bool,

    /// Round the window's corners with our title bar (desktop)
    #[serde(default = "default_true")]
    pub rounded_corners: bool,

    /// View > Zoom, in percent: one of [`ZOOM_CHOICES`], read through
    /// [`zoom_percent`](Self::zoom_percent). Applied when the player starts.
    #[serde(default = "default_zoom")]
    pub zoom: u32,

    /// The display's own scale (1.0, 1.25, 2.0...) as the last run saw it:
    /// the zoom multiplies it, and it has to be known before the window is
    /// made. `None` until a run has seen it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_scale: Option<f32>,

    // === Accent Color ===
    /// Custom accent color as hex string (e.g. "#3584e4")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_color: Option<String>,

    // === Equalizer ===
    #[serde(default)]
    pub eq_gains: [f32; 10],

    #[serde(default)]
    pub eq_preamp: f32,

    /// The preamp was moved by hand after the preset was picked, so a
    /// restored preset keeps `eq_preamp` instead of bringing its own
    #[serde(default)]
    pub eq_preamp_moved: bool,

    #[serde(default)]
    pub eq_enabled: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eq_preset_name: Option<String>,

    // === Filters ===
    /// The Volume Leveler: turn loud stations down and quiet ones up
    #[serde(default = "default_true")]
    pub match_volume: bool,

    /// How loud leveled stations play: "quiet", "normal" or "loud"
    #[serde(default = "default_match_level")]
    pub match_level: String,

    /// The Hiss Reducer: "off", "light" or "strong"
    #[serde(default = "default_hiss_reducer")]
    pub hiss_reducer: String,

    /// The Crackle Filter: "off", "light" or "strong"
    #[serde(default = "default_crackle_filter")]
    pub crackle_filter: String,

    /// Take out mains hum when it is heard
    #[serde(default = "default_true")]
    pub hum_filter: bool,

    #[serde(default = "default_true")]
    pub rumble_filter: bool,

    /// Fade a station out when it is changed or stopped
    #[serde(default = "default_true")]
    pub smooth_switching: bool,

    // === Recording ===
    /// Folder for recordings; `None` means the default (`<Music>/Radiotrope`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_dir: Option<PathBuf>,

    /// Record the sound after the equalizer instead of the station's sound
    #[serde(default)]
    pub record_with_eq: bool,

    /// File format for new recordings
    #[serde(default)]
    pub recording_format: RecordingFormat,

    /// MP3/Opus bitrate in kbps; `None` means Auto (the station's bitrate)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_bitrate: Option<u32>,

    // === Sleep timer ===
    /// The sleep timer lowers the volume over its last minute
    #[serde(default = "default_true")]
    pub sleep_fade: bool,
    /// The length the sleep timer last started with, in minutes (the
    /// dialog opens on it)
    #[serde(default = "default_sleep_minutes")]
    pub sleep_minutes: u32,

    // === Agents (MCP) ===
    /// Agents over the network may use the player
    #[serde(default)]
    pub mcp_network: bool,

    /// What network agents must show to use the player
    #[serde(default)]
    pub mcp_auth: McpAuth,

    /// Address and port the network server listens on
    #[serde(default = "default_mcp_address")]
    pub mcp_address: String,

    /// The network interface picked for the address, e.g. "eth0" or "Wi-Fi":
    /// its address today is used, so a new one from the router still works
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_interface: Option<String>,

    /// The agent the Agents dialog shows setup lines for, e.g. "codex";
    /// `None` is Claude Code
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_client: Option<String>,

    // === Station directory ===
    /// Tell the station directory when one of its stations is played (the
    /// station's id, for its "most played" lists). Off until the user says
    /// yes in the Report Play Count dialog; read as off without a yes to the
    /// current dialog (see [`report_plays_consent`](Self::report_plays_consent)).
    #[serde(default)]
    pub report_plays: bool,

    /// The version of the Report Play Count dialog the user said yes to
    /// ([`REPORT_PLAYS_CONSENT`]); `None` with the switch off. Set both with
    /// [`allow_report_plays`](Self::allow_report_plays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_plays_consent: Option<u32>,

    // === Remote Control (phones) ===
    /// Phones on the local network may find and pair with the player
    #[serde(default)]
    pub remote_control: bool,

    /// The name phones see for this player; `None` is the computer's name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_name: Option<String>,

    /// Paired phones may list, download and delete the recordings
    #[serde(default)]
    pub remote_share_recordings: bool,

    // === Updates ===
    /// Help > Check for Updates Automatically. `None` until the user has
    /// chosen: the build's default then
    /// ([`AUTO_CHECK_BY_DEFAULT`](crate::update::check::AUTO_CHECK_BY_DEFAULT)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_for_updates: Option<bool>,

    /// When the releases were last asked for a newer version, in seconds
    /// since 1970: the next automatic check is a day later
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_checked: Option<u64>,

    /// The newer version the last check found, e.g. "0.2.0", shown until
    /// this version or a newer one runs
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_available: Option<String>,

    /// What the file holds that this build doesn't know (settings of a
    /// newer version): written back as it was
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// [`Settings`] as read from the file: each field on its own (see
/// [`Settings::from_fields`])
struct Stored(Settings);

impl<'de> Deserialize<'de> for Stored {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Map::deserialize(d).map(|fields| Stored(Settings::from_fields(fields)))
    }
}

fn default_mcp_address() -> String {
    crate::config::mcp::DEFAULT_ADDRESS.to_string()
}

fn default_version() -> u32 {
    SETTINGS_VERSION
}

fn default_volume() -> f32 {
    1.0
}

/// A volume saved as `null` (serde's spelling of NaN, which older builds
/// could save) or out of range reads as the default or is clamped, instead
/// of failing the whole file and resetting every setting
fn volume_or_default<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<f32, D::Error> {
    let volume: Option<f32> = Option::deserialize(d)?;
    Ok(volume
        .filter(|v| v.is_finite())
        .map_or_else(default_volume, |v| v.clamp(0.0, 1.0)))
}

fn default_viz_mode() -> String {
    "wave".to_string()
}

fn default_search_order() -> String {
    "popular".to_string()
}

fn default_viz_palette() -> String {
    "logo".to_string()
}

fn default_sleep_minutes() -> u32 {
    30
}

/// The choices of View > Zoom, in percent
pub const ZOOM_CHOICES: [u32; 5] = [90, 100, 115, 130, 150];

fn default_zoom() -> u32 {
    100
}

/// The zoom choice closest to `percent` (a hand-edited 120 reads as 115)
pub fn nearest_zoom(percent: u32) -> u32 {
    ZOOM_CHOICES
        .into_iter()
        .min_by_key(|choice| choice.abs_diff(percent))
        .unwrap_or_else(default_zoom)
}

fn default_match_level() -> String {
    radiotrope::audio::LevelTarget::default()
        .as_str()
        .to_string()
}

fn default_hiss_reducer() -> String {
    "off".to_string()
}

fn default_crackle_filter() -> String {
    "off".to_string()
}

fn default_true() -> bool {
    true
}

/// Whether the player may draw its own title bar. Not on macOS, where the
/// system's bar with its traffic lights is the only one: ours has the
/// window buttons of Windows and Linux, on the other side.
pub const CUSTOM_TITLE_BAR_OFFERED: bool = !cfg!(target_os = "macos");

fn default_custom_title_bar() -> bool {
    CUSTOM_TITLE_BAR_OFFERED
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            volume: default_volume(),
            muted: false,
            last_station: None,
            window_width: None,
            window_height: None,
            theme: Theme::default(),
            tray_icon: true,
            close_to_tray: false,
            start_in_tray: false,
            hide_on_minimize: false,
            media_controls: true,
            viz_mode: default_viz_mode(),
            viz_palette: default_viz_palette(),
            show_visualizer: true,
            show_station_stats: true,
            panel_gradient: true,
            search_order: default_search_order(),
            custom_title_bar: default_custom_title_bar(),
            rounded_corners: true,
            zoom: default_zoom(),
            display_scale: None,
            accent_color: None,
            eq_gains: [0.0; 10],
            eq_preamp: 0.0,
            eq_preamp_moved: false,
            eq_enabled: false,
            eq_preset_name: Some("Flat".to_string()),
            match_volume: true,
            match_level: default_match_level(),
            hiss_reducer: default_hiss_reducer(),
            crackle_filter: default_crackle_filter(),
            hum_filter: true,
            rumble_filter: true,
            smooth_switching: true,
            recording_dir: None,
            record_with_eq: false,
            recording_format: RecordingFormat::Mp3,
            recording_bitrate: None,
            sleep_fade: true,
            sleep_minutes: default_sleep_minutes(),
            mcp_network: false,
            mcp_auth: McpAuth::None,
            mcp_address: default_mcp_address(),
            mcp_interface: None,
            mcp_client: None,
            report_plays: false,
            report_plays_consent: None,
            remote_control: false,
            remote_name: None,
            remote_share_recordings: false,
            check_for_updates: None,
            update_checked: None,
            update_available: None,
            extra: Map::new(),
        }
    }
}

/// Updates of the settings file by this process wait here for their turn
static UPDATING: Mutex<()> = Mutex::new(());

impl Settings {
    /// Create default settings
    pub fn new() -> Self {
        Self::default()
    }

    /// The settings in a file's fields, each read on its own: a field this
    /// build can't read (a wrong type from a hand edit, a choice only a
    /// newer version has) is left at its default and costs no other.
    /// Fields it doesn't know are kept in [`extra`](Self::extra).
    fn from_fields(mut fields: Map<String, Value>) -> Self {
        for name in RETIRED_FIELDS {
            fields.remove(*name);
        }
        let mut settings: Settings = match serde_json::from_value(Value::Object(fields.clone())) {
            Ok(settings) => settings,
            Err(_) => {
                let mut readable = Map::new();
                for (name, value) in fields {
                    let alone = Map::from_iter([(name.clone(), value.clone())]);
                    match serde_json::from_value::<Settings>(Value::Object(alone)) {
                        Ok(_) => {
                            readable.insert(name, value);
                        }
                        Err(e) => eprintln!(
                            "Settings: \"{name}\" can't be read ({e}); its default is used"
                        ),
                    }
                }
                serde_json::from_value(Value::Object(readable)).unwrap_or_default()
            }
        };
        settings.check_report_plays_consent();
        settings.note_newer_version();
        settings
    }

    /// Turn Report Play Count on (the user said yes in its dialog) or off
    pub fn allow_report_plays(&mut self, allowed: bool) {
        self.report_plays = allowed;
        self.report_plays_consent = allowed.then_some(REPORT_PLAYS_CONSENT);
    }

    /// Report Play Count stays on only with a yes to this build's dialog. Files
    /// from before the dialog (on by default then, with no yes) and a yes
    /// to an older text read as off, so the user is asked again.
    fn check_report_plays_consent(&mut self) {
        if self.report_plays_consent != Some(REPORT_PLAYS_CONSENT) {
            self.report_plays = false;
            self.report_plays_consent = None;
        }
    }

    /// Log, once per run, that the file was saved by a newer version
    fn note_newer_version(&self) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if self.version > SETTINGS_VERSION && !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "Settings: saved by a newer Radiotrope (version {}, this one knows {}); \
                 what this one doesn't know is kept as it is",
                self.version, SETTINGS_VERSION
            );
        }
    }

    /// Load settings from default storage location
    pub fn load() -> Result<Self> {
        Self::load_from(&storage::data_path(SETTINGS_FILE)?)
    }

    /// Load settings from a specific path
    pub fn load_from(path: &Path) -> Result<Self> {
        match storage::load_from::<Stored>(path)? {
            Some(Stored(settings)) => Ok(settings),
            None => Ok(Self::default()),
        }
    }

    /// Change the saved settings: read the file, make `change`, write it
    /// back. Updates run one at a time, in this process and between
    /// players, so one never undoes another's.
    ///
    /// Returns the settings with the change, and how the save went. A file
    /// that can't be read is never written over: the change is then made
    /// to the defaults and lasts for this run only.
    pub fn update(change: impl FnOnce(&mut Settings)) -> (Self, Result<()>) {
        match storage::data_path(SETTINGS_FILE) {
            Ok(path) => Self::update_at(&path, change),
            Err(e) => {
                let mut settings = Self::default();
                change(&mut settings);
                (settings, Err(e))
            }
        }
    }

    /// [`update`](Self::update) of the file at `path`
    pub fn update_at(path: &Path, change: impl FnOnce(&mut Settings)) -> (Self, Result<()>) {
        let _turn = UPDATING.lock().unwrap_or_else(|e| e.into_inner());
        let lock = lock_for_update(path);
        let (mut settings, readable) = match Self::load_from(path) {
            Ok(settings) => (settings, Ok(())),
            Err(e) => (Self::default(), Err(e)),
        };
        change(&mut settings);
        let saved = readable
            .and_then(|()| lock.map(|_| ()))
            .and_then(|()| settings.save_to(path));
        (settings, saved)
    }

    /// Save settings to default storage location
    pub fn save(&self) -> Result<()> {
        storage::save(SETTINGS_FILE, self)
    }

    /// Save settings to a specific path
    pub fn save_to(&self, path: &std::path::Path) -> Result<()> {
        storage::save_to(path, self)
    }

    /// Set volume (clamped to 0.0 - 1.0)
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }

    /// Get effective volume (considering mute)
    pub fn effective_volume(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            self.volume
        }
    }

    /// Toggle mute state
    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
    }

    /// The zoom in percent, as one of [`ZOOM_CHOICES`]
    pub fn zoom_percent(&self) -> u32 {
        nearest_zoom(self.zoom)
    }

    /// The display's own scale as the last run saw it, if it is a usable
    /// one (a hand edit could make it anything)
    pub fn known_display_scale(&self) -> Option<f32> {
        self.display_scale
            .filter(|scale| scale.is_finite() && (0.5..=8.0).contains(scale))
    }

    /// Parse accent color hex string to RGB components
    pub fn accent_color_rgb(&self) -> Option<(u8, u8, u8)> {
        parse_hex_rgb(self.accent_color.as_ref()?)
    }
}

/// Take the lock that goes with the settings file at `path`, waiting up to
/// [`LOCK_WAIT`] for another player's update. `Ok(None)` where files can't
/// be locked (some network shares and FUSE mounts), or the lock file can't
/// be made (the save then says why): the update goes ahead without it.
fn lock_for_update(path: &Path) -> Result<Option<File>> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let path = path.with_file_name(name);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(lock) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
    else {
        return Ok(None);
    };
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(AppError::Config(format!(
                        "Timed out waiting for settings lock {}",
                        path.display()
                    )));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            Err(TryLockError::Error(_)) => return Ok(None),
        }
    }
}

/// Parse `#rrggbb` or `rrggbb` (surrounding spaces allowed) to RGB
///
/// Anything else is `None`, including non-ASCII text, which must not be
/// sliced by byte offsets.
pub fn parse_hex_rgb(text: &str) -> Option<(u8, u8, u8)> {
    let text = text.trim();
    let hex = text.strip_prefix('#').unwrap_or(text);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

/// What network agents must show to use the player
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAuth {
    /// Anyone who reaches the address may use the player
    #[default]
    None,
    /// Requests carry `Authorization: Bearer <token>`
    Token,
}

impl McpAuth {
    /// In the order the Agents dialog lists them
    pub const ALL: [McpAuth; 2] = [McpAuth::None, McpAuth::Token];

    /// Name shown in the Agents dialog
    pub fn label(self) -> &'static str {
        match self {
            McpAuth::None => "None",
            McpAuth::Token => "Token",
        }
    }
}

/// File format for recordings
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordingFormat {
    /// MP3, 192 kbps
    #[default]
    Mp3,
    /// Opus in Ogg, 128 kbps
    Opus,
    /// Uncompressed 16-bit WAV
    Wav,
}

impl RecordingFormat {
    /// Name used in settings and the UI ("mp3", "opus", "wav")
    pub fn id(self) -> &'static str {
        match self {
            RecordingFormat::Mp3 => "mp3",
            RecordingFormat::Opus => "opus",
            RecordingFormat::Wav => "wav",
        }
    }

    /// Parse a name from [`RecordingFormat::id`]; unknown names give MP3.
    pub fn from_id(id: &str) -> Self {
        match id {
            "opus" => RecordingFormat::Opus,
            "wav" => RecordingFormat::Wav,
            _ => RecordingFormat::Mp3,
        }
    }
}

impl From<RecordingFormat> for radiotrope::audio::RecordingFormat {
    fn from(format: RecordingFormat) -> Self {
        match format {
            RecordingFormat::Mp3 => radiotrope::audio::RecordingFormat::Mp3,
            RecordingFormat::Opus => radiotrope::audio::RecordingFormat::Opus,
            RecordingFormat::Wav => radiotrope::audio::RecordingFormat::Wav,
        }
    }
}

/// Theme preference
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow system theme
    #[default]
    System,
    /// Always light theme
    Light,
    /// Always dark theme
    Dark,
}

impl Theme {
    /// Check if this theme prefers dark mode
    pub fn is_dark(&self) -> bool {
        match self {
            Theme::Dark => true,
            Theme::Light => false,
            // The UI follows the OS live (Theme.dark-mode); dark is its
            // fallback when the OS doesn't say
            Theme::System => true,
        }
    }

    /// The name the UI uses (Theme.theme-mode), as saved in settings.json
    pub fn name(self) -> &'static str {
        match self {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
    }

    /// The theme for a UI name; `None` for an unknown one
    pub fn from_name(name: &str) -> Option<Self> {
        [Theme::System, Theme::Light, Theme::Dark]
            .into_iter()
            .find(|theme| theme.name() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env::temp_dir;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

    /// A settings path in a folder of its own, removed with what the test
    /// left in it (backups included). Another test run at the same time
    /// has its own.
    struct TempPath(PathBuf);

    impl std::ops::Deref for TempPath {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempPath {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    fn temp_path() -> TempPath {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = temp_dir().join(format!(
            "radiotrope-settings-test-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempPath(dir.join("settings.json"))
    }

    #[test]
    fn hex_colours_parse() {
        assert_eq!(parse_hex_rgb("#ff8000"), Some((255, 128, 0)));
        assert_eq!(parse_hex_rgb("FF8000"), Some((255, 128, 0)));
        assert_eq!(parse_hex_rgb(" #0a0B0c "), Some((10, 11, 12)));
    }

    #[test]
    fn bad_hex_colours_are_refused_without_panicking() {
        // Six bytes, but cut through a two-byte character by a byte slice
        assert_eq!(parse_hex_rgb("#aé123"), None);
        assert_eq!(parse_hex_rgb("#aé123 "), None);
        assert_eq!(parse_hex_rgb("αβγ"), None);
        assert_eq!(parse_hex_rgb("#12345"), None);
        assert_eq!(parse_hex_rgb("#1234567"), None);
        assert_eq!(parse_hex_rgb("#+f+f+f"), None);
        assert_eq!(parse_hex_rgb("#gg0000"), None);
        assert_eq!(parse_hex_rgb(""), None);
    }

    #[test]
    fn a_saved_non_ascii_accent_is_ignored() {
        let settings = Settings {
            accent_color: Some("#aé123".into()),
            ..Settings::default()
        };
        assert_eq!(settings.accent_color_rgb(), None);
    }

    #[test]
    fn test_default_settings() {
        let settings = Settings::default();
        assert_eq!(settings.volume, 1.0);
        assert!(!settings.muted);

        assert!(settings.tray_icon);
        assert!(!settings.close_to_tray);
        assert!(!settings.start_in_tray);
        assert!(!settings.hide_on_minimize);
        assert!(settings.media_controls);
        assert_eq!(settings.theme, Theme::System);
    }

    #[test]
    fn media_keys_are_on_unless_turned_off() {
        // A settings.json from before the switch
        let Stored(old) = serde_json::from_str(r#"{"volume": 0.5}"#).unwrap();
        assert!(old.media_controls);
        let Stored(off) = serde_json::from_str(r#"{"media_controls": false}"#).unwrap();
        assert!(!off.media_controls);
    }

    #[test]
    fn null_volume_reads_as_default_and_keeps_other_settings() {
        let settings: Settings =
            serde_json::from_str(r#"{"volume": null, "muted": true}"#).unwrap();
        assert_eq!(settings.volume, 1.0);
        assert!(settings.muted);

        let settings: Settings = serde_json::from_str(r#"{"volume": 7.5}"#).unwrap();
        assert_eq!(settings.volume, 1.0);
    }

    #[test]
    fn the_view_options_round_trip() {
        let path = temp_path();
        let defaults = Settings::load_from(&path).unwrap();
        assert_eq!(defaults.zoom_percent(), 100);
        assert!(!defaults.report_plays, "off until the user says yes");
        assert_eq!(defaults.known_display_scale(), None);

        let (_, saved) = Settings::update_at(&path, |s| {
            s.zoom = 130;
            s.display_scale = Some(1.25);
            s.allow_report_plays(true);
        });
        saved.unwrap();
        let loaded = Settings::load_from(&path).unwrap();
        assert_eq!(loaded.zoom_percent(), 130);
        assert_eq!(loaded.known_display_scale(), Some(1.25));
        assert!(loaded.report_plays);
        assert_eq!(loaded.report_plays_consent, Some(REPORT_PLAYS_CONSENT));

        // Switching it off forgets the yes
        let (_, saved) = Settings::update_at(&path, |s| s.allow_report_plays(false));
        saved.unwrap();
        let loaded = Settings::load_from(&path).unwrap();
        assert!(!loaded.report_plays);
        assert_eq!(loaded.report_plays_consent, None);
        assert!(!fs::read_to_string(&path)
            .unwrap()
            .contains("report_plays_consent"));
    }

    #[test]
    fn report_plays_is_off_without_a_yes_to_this_dialog() {
        let path = temp_path();
        let read = |text: &str| {
            fs::write(&path, text).unwrap();
            Settings::load_from(&path).unwrap()
        };
        // Saved before the dialog, when it was on by default: off, and
        // the user is asked again when they switch it on
        let old = read(r#"{"zoom": 115, "report_plays": true}"#);
        assert!(!old.report_plays);
        assert_eq!(old.report_plays_consent, None);
        assert_eq!(old.zoom_percent(), 115, "the rest is kept");
        assert!(!read("{}").report_plays);
        // A yes to an older text asks again
        let older = read(r#"{"report_plays": true, "report_plays_consent": 0}"#);
        assert!(!older.report_plays);
        // A yes to version 1, which counted only Search Stations' plays and
        // not favorites': off, and asked again
        let v1 = read(r#"{"report_plays": true, "report_plays_consent": 1}"#);
        assert!(!v1.report_plays);
        assert_eq!(v1.report_plays_consent, None);
        assert_eq!(REPORT_PLAYS_CONSENT, 2);
        // A yes to this one is kept
        let current =
            format!(r#"{{"report_plays": true, "report_plays_consent": {REPORT_PLAYS_CONSENT}}}"#);
        let yes = read(&current);
        assert!(yes.report_plays);
        assert_eq!(yes.report_plays_consent, Some(REPORT_PLAYS_CONSENT));
        // A yes with the switch off stays off
        let off = read(&format!(
            r#"{{"report_plays": false, "report_plays_consent": {REPORT_PLAYS_CONSENT}}}"#
        ));
        assert!(!off.report_plays);
    }

    #[test]
    fn an_old_reduce_motion_field_is_read_and_dropped() {
        // Saved by the builds that had View > Reduce Motion
        let Stored(old) = serde_json::from_str(r#"{"reduce_motion": true, "zoom": 115}"#).unwrap();
        assert_eq!(old.zoom_percent(), 115);
        let saved = serde_json::to_string(&old).unwrap();
        assert!(!saved.contains("reduce_motion"));
    }

    #[test]
    fn an_old_always_on_top_field_is_read_and_dropped() {
        // Saved by the builds that had View > Window > Always on Top
        let Stored(old) = serde_json::from_str(r#"{"always_on_top": true, "zoom": 115}"#).unwrap();
        assert_eq!(old.zoom_percent(), 115);
        let saved = serde_json::to_string(&old).unwrap();
        assert!(!saved.contains("always_on_top"));
    }

    #[test]
    fn a_zoom_that_is_no_choice_reads_as_the_nearest_one() {
        for (saved, read) in [
            (0, 90),
            (95, 90),
            (100, 100),
            (120, 115),
            (125, 130),
            (900, 150),
        ] {
            assert_eq!(nearest_zoom(saved), read, "{saved}%");
        }
        let path = temp_path();
        // A zoom of the wrong type costs only itself
        fs::write(
            &path,
            r#"{"zoom": "big", "report_plays": false, "display_scale": 0.0}"#,
        )
        .unwrap();
        let loaded = Settings::load_from(&path).unwrap();
        assert_eq!(loaded.zoom_percent(), 100);
        assert!(!loaded.report_plays);
        assert_eq!(loaded.known_display_scale(), None, "0 is no scale");
    }

    #[test]
    fn the_sleep_timer_remembers_its_length() {
        // Files from before this setting open on 30 minutes
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.sleep_minutes, 30);
        let settings: Settings = serde_json::from_str(r#"{"sleep_minutes": 190}"#).unwrap();
        assert_eq!(settings.sleep_minutes, 190);
    }

    #[test]
    fn test_volume_clamping() {
        let mut settings = Settings::new();

        settings.set_volume(1.5);
        assert_eq!(settings.volume, 1.0);

        settings.set_volume(-0.5);
        assert_eq!(settings.volume, 0.0);

        settings.set_volume(0.5);
        assert_eq!(settings.volume, 0.5);
    }

    #[test]
    fn test_effective_volume() {
        let mut settings = Settings::new();
        settings.volume = 0.8;

        assert_eq!(settings.effective_volume(), 0.8);

        settings.muted = true;
        assert_eq!(settings.effective_volume(), 0.0);
    }

    #[test]
    fn test_toggle_mute() {
        let mut settings = Settings::new();
        assert!(!settings.muted);

        settings.toggle_mute();
        assert!(settings.muted);

        settings.toggle_mute();
        assert!(!settings.muted);
    }

    #[test]
    fn test_save_and_load_roundtrip() {
        let path = temp_path();

        // Create and save
        {
            let mut settings = Settings::new();
            settings.volume = 0.5;
            settings.muted = true;
            settings.last_station = Some(Station::new("Test Station", "http://test.com/stream"));
            settings.theme = Theme::Dark;

            settings.window_width = Some(1024);
            settings.window_height = Some(768);
            settings.save_to(&path).unwrap();
        }

        // Load and verify
        {
            let settings = Settings::load_from(&path).unwrap();
            assert_eq!(settings.volume, 0.5);
            assert!(settings.muted);
            assert!(settings.last_station.is_some());
            let station = settings.last_station.as_ref().unwrap();
            assert_eq!(station.url, "http://test.com/stream");
            assert_eq!(station.name, "Test Station");
            assert_eq!(settings.theme, Theme::Dark);

            assert_eq!(settings.window_width, Some(1024));
            assert_eq!(settings.window_height, Some(768));
        }

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_load_nonexistent_returns_default() {
        let path = temp_path();
        let settings = Settings::load_from(&path).unwrap();

        // Should return defaults
        assert_eq!(settings.volume, 1.0);
        assert!(!settings.muted);
    }

    #[test]
    fn test_recording_defaults() {
        let settings = Settings::default();
        assert_eq!(settings.recording_dir, None);
        assert!(!settings.record_with_eq);
        assert_eq!(settings.recording_format, RecordingFormat::Mp3);
        assert_eq!(settings.recording_bitrate, None);

        // Settings files from before recording existed load unchanged
        let old: Settings = serde_json::from_str(r#"{"version":1,"volume":0.5}"#).unwrap();
        assert_eq!(old.recording_dir, None);
        assert!(!old.record_with_eq);
        assert_eq!(old.recording_format, RecordingFormat::Mp3);
    }

    #[test]
    fn test_theme_names_round_trip() {
        for theme in [Theme::System, Theme::Light, Theme::Dark] {
            assert_eq!(Theme::from_name(theme.name()), Some(theme));
            // The UI name is the one settings.json uses
            let json = serde_json::to_string(&theme).unwrap();
            assert_eq!(json, format!("\"{}\"", theme.name()));
        }
        assert_eq!(Theme::from_name("blue"), None);
    }

    #[test]
    fn test_theme_is_dark() {
        assert!(Theme::Dark.is_dark());
        assert!(!Theme::Light.is_dark());
        // Theme::System depends on system settings, can't reliably test
    }

    #[test]
    fn test_all_fields_persist() {
        let path = temp_path();

        // Set ALL fields to non-default values
        {
            let mut settings = Settings::new();
            settings.volume = 0.3;
            settings.muted = true;
            settings.last_station = Some(Station::new("Test Station", "http://station.url"));

            settings.window_width = Some(1920);
            settings.window_height = Some(1080);
            settings.theme = Theme::Light;
            settings.tray_icon = false;
            settings.close_to_tray = true;
            settings.start_in_tray = true;
            settings.hide_on_minimize = true;
            settings.accent_color = Some("#3584e4".to_string());
            settings.recording_dir = Some(PathBuf::from("/media/usb/radio"));
            settings.record_with_eq = true;
            settings.recording_format = RecordingFormat::Opus;
            settings.recording_bitrate = Some(256);
            settings.save_to(&path).unwrap();
        }

        // Verify all fields
        {
            let s = Settings::load_from(&path).unwrap();
            assert_eq!(s.volume, 0.3);
            assert!(s.muted);
            assert!(s.last_station.is_some());
            let station = s.last_station.as_ref().unwrap();
            assert_eq!(station.url, "http://station.url");
            assert_eq!(station.name, "Test Station");

            assert_eq!(s.window_width, Some(1920));
            assert_eq!(s.window_height, Some(1080));
            assert_eq!(s.theme, Theme::Light);
            assert!(!s.tray_icon);
            assert!(s.close_to_tray);
            assert!(s.start_in_tray);
            assert!(s.hide_on_minimize);
            assert_eq!(s.accent_color, Some("#3584e4".to_string()));
            assert_eq!(s.recording_dir, Some(PathBuf::from("/media/usb/radio")));
            assert!(s.record_with_eq);
            assert_eq!(s.recording_format, RecordingFormat::Opus);
            assert_eq!(s.recording_bitrate, Some(256));
        }

        let _ = fs::remove_file(&path);
    }

    // =========================================================================
    // Edge cases and error handling tests
    // =========================================================================

    #[test]
    fn test_partial_settings_file_uses_defaults() {
        let path = temp_path();

        // Write a minimal settings file (missing most fields)
        let partial_json = r#"{"volume": 0.5}"#;
        fs::write(&path, partial_json).unwrap();

        let settings = Settings::load_from(&path).unwrap();

        // Specified value should be loaded
        assert_eq!(settings.volume, 0.5);

        // Missing fields should use defaults
        assert!(!settings.muted);
        assert_eq!(settings.search_order, "popular");
        assert_eq!(settings.theme, Theme::System);
        assert!(settings.tray_icon);
        assert!(!settings.close_to_tray);
        assert!(!settings.start_in_tray);
        assert!(!settings.hide_on_minimize);
        assert!(settings.show_visualizer);
        assert!(settings.show_station_stats);
        assert!(settings.panel_gradient);
        // The system's title bar on macOS, ours elsewhere
        assert_eq!(settings.custom_title_bar, !cfg!(target_os = "macos"));
        assert_eq!(settings.custom_title_bar, CUSTOM_TITLE_BAR_OFFERED);
        assert!(settings.rounded_corners);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_unknown_fields_are_ignored() {
        let path = temp_path();

        // Write settings with extra unknown fields (future-proofing)
        let json_with_extra = r#"{
            "volume": 0.7,
            "muted": false,
            "unknown_field": "should be ignored",
            "another_unknown": 12345
        }"#;
        fs::write(&path, json_with_extra).unwrap();

        // Should load without error, ignoring unknown fields
        let settings = Settings::load_from(&path).unwrap();
        assert_eq!(settings.volume, 0.7);
        assert!(!settings.muted);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_unknown_choice_or_a_wrong_type_costs_that_setting_only() {
        let path = temp_path();
        fs::write(
            &path,
            r#"{
                "volume": 0.4,
                "theme": "sepia",
                "recording_format": "flac",
                "mcp_auth": "token",
                "muted": "yes",
                "eq_gains": [1, 2, 3],
                "window_width": -5,
                "sleep_minutes": 45,
                "recording_dir": "/music/radio"
            }"#,
        )
        .unwrap();

        let settings = Settings::load_from(&path).unwrap();
        // The ones this build can't read are at their defaults
        assert_eq!(settings.theme, Theme::System);
        assert_eq!(settings.recording_format, RecordingFormat::Mp3);
        assert!(!settings.muted);
        assert_eq!(settings.eq_gains, [0.0; 10]);
        assert_eq!(settings.window_width, None);
        // Every other one is as saved
        assert_eq!(settings.volume, 0.4);
        assert_eq!(settings.mcp_auth, McpAuth::Token);
        assert_eq!(settings.sleep_minutes, 45);
        assert_eq!(settings.recording_dir, Some(PathBuf::from("/music/radio")));
        // The file was read, not set aside
        assert!(path.exists());
    }

    #[test]
    fn settings_of_a_newer_version_survive_a_save_by_this_one() {
        let path = temp_path();
        fs::write(
            &path,
            r#"{
                "version": 7,
                "volume": 0.7,
                "text_size": 125,
                "start_at_login": {"enabled": true, "hidden": false}
            }"#,
        )
        .unwrap();

        let (settings, saved) = Settings::update_at(&path, |s| s.muted = true);
        saved.unwrap();
        assert_eq!(settings.extra["text_size"], 125);

        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 7);
        assert_eq!(saved["text_size"], 125);
        assert_eq!(saved["start_at_login"]["enabled"], true);
        assert_eq!(saved["muted"], true);
        assert_eq!(saved["volume"].as_f64().unwrap() as f32, 0.7);
        // And it reads back the same
        let again = Settings::load_from(&path).unwrap();
        assert_eq!(again.extra, settings.extra);
        assert_eq!(again.version, 7);
    }

    #[test]
    fn an_update_changes_what_it_names_and_keeps_the_rest() {
        let path = temp_path();
        let (first, saved) = Settings::update_at(&path, |s| s.sleep_minutes = 90);
        saved.unwrap();
        assert_eq!(first.sleep_minutes, 90);

        let (second, saved) = Settings::update_at(&path, |s| s.muted = true);
        saved.unwrap();
        assert!(second.muted);
        assert_eq!(second.sleep_minutes, 90);
        assert_eq!(Settings::load_from(&path).unwrap().sleep_minutes, 90);
    }

    #[test]
    fn updates_from_several_threads_all_land() {
        let path = temp_path();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..10 {
                    Settings::update_at(&path, |s| s.sleep_minutes += 1)
                        .1
                        .unwrap();
                }
            });
            scope.spawn(|| {
                for _ in 0..10 {
                    Settings::update_at(&path, |s| s.window_width = Some(900))
                        .1
                        .unwrap();
                }
            });
            scope.spawn(|| {
                Settings::update_at(&path, |s| s.muted = true).1.unwrap();
            });
        });
        let settings = Settings::load_from(&path).unwrap();
        assert_eq!(settings.sleep_minutes, default_sleep_minutes() + 10);
        assert_eq!(settings.window_width, Some(900));
        assert!(settings.muted);
    }

    #[test]
    fn an_update_waits_for_another_players_and_gives_up_without_saving() {
        let path = temp_path();
        Settings::update_at(&path, |s| s.sleep_minutes = 20)
            .1
            .unwrap();
        let held = lock_for_update(&path)
            .unwrap()
            .expect("the test folder can lock");

        let (settings, saved) = Settings::update_at(&path, |s| s.sleep_minutes = 75);
        assert_eq!(settings.sleep_minutes, 75);
        let error = saved.unwrap_err().to_string();
        assert!(error.contains("Timed out waiting"), "{error}");
        assert_eq!(Settings::load_from(&path).unwrap().sleep_minutes, 20);

        drop(held);
        Settings::update_at(&path, |s| s.sleep_minutes = 75)
            .1
            .unwrap();
        assert_eq!(Settings::load_from(&path).unwrap().sleep_minutes, 75);
    }

    /// A file that can't be read is not replaced by defaults plus the one
    /// change (it used to be: every other setting was lost)
    #[cfg(unix)]
    #[test]
    fn a_file_that_cant_be_read_is_never_written_over() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_path();
        let kept = r#"{"volume": 0.3, "theme": "light", "sleep_minutes": 55}"#;
        fs::write(&path, kept).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_to_string(&path).is_ok() {
            // Root reads it anyway: nothing to test
            return;
        }

        let (settings, saved) = Settings::update_at(&path, |s| s.muted = true);
        assert!(saved.is_err());
        // The change still holds for this run
        assert!(settings.muted);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), kept);
        assert!(!storage::backup_path(&path).exists());
    }

    #[test]
    fn a_damaged_file_is_kept_aside_not_written_over() {
        let path = temp_path();
        fs::write(&path, "{ \"volume\": 0.3, oops").unwrap();

        let (_, saved) = Settings::update_at(&path, |s| s.muted = true);
        assert!(saved.is_err());
        assert!(!path.exists(), "nothing was written in its place");
        let prefix = format!("{}.bad-", path.file_name().unwrap().to_string_lossy());
        let aside: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(
            fs::read_to_string(aside[0].path()).unwrap(),
            "{ \"volume\": 0.3, oops"
        );
    }

    #[test]
    fn test_invalid_json_returns_error() {
        let path = temp_path();

        fs::write(&path, "{ invalid json }").unwrap();

        let result = Settings::load_from(&path);
        assert!(result.is_err());

        let prefix = format!("{}.bad-", path.file_name().unwrap().to_string_lossy());
        for entry in fs::read_dir(path.parent().unwrap()).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    #[test]
    fn test_empty_file_returns_defaults() {
        let path = temp_path();

        fs::write(&path, "").unwrap();

        let settings = Settings::load_from(&path).unwrap();
        assert_eq!(settings.volume, 1.0); // default

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_whitespace_only_file_returns_defaults() {
        let path = temp_path();

        fs::write(&path, "   \n\t  \n  ").unwrap();

        let settings = Settings::load_from(&path).unwrap();
        assert_eq!(settings.volume, 1.0); // default

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_volume_boundary_values() {
        let mut settings = Settings::new();

        // Exact boundaries
        settings.set_volume(0.0);
        assert_eq!(settings.volume, 0.0);

        settings.set_volume(1.0);
        assert_eq!(settings.volume, 1.0);

        // Just inside boundaries
        settings.set_volume(0.001);
        assert_eq!(settings.volume, 0.001);

        settings.set_volume(0.999);
        assert_eq!(settings.volume, 0.999);
    }

    #[test]
    fn test_volume_special_float_values() {
        let mut settings = Settings::new();

        // NaN should clamp (NaN comparisons are tricky)
        settings.set_volume(f32::NAN);
        // NaN.clamp() returns NaN, so we need to handle this differently
        // For now, just verify it doesn't panic
        let _ = settings.volume;

        // Infinity should clamp to 1.0
        settings.set_volume(f32::INFINITY);
        assert_eq!(settings.volume, 1.0);

        // Negative infinity should clamp to 0.0
        settings.set_volume(f32::NEG_INFINITY);
        assert_eq!(settings.volume, 0.0);
    }

    #[test]
    fn test_unicode_in_strings() {
        let path = temp_path();

        let mut settings = Settings::new();
        // Japanese, Russian, Greek, Chinese in URL and name
        settings.last_station = Some(Station::new(
            "Ραδιοφωνικός σταθμός 电台",
            "http://example.com/日本語/стрим/ελληνικά",
        ));
        settings.save_to(&path).unwrap();

        let loaded = Settings::load_from(&path).unwrap();
        assert!(loaded.last_station.is_some());
        let station = loaded.last_station.unwrap();
        assert_eq!(station.url, "http://example.com/日本語/стрим/ελληνικά");
        assert_eq!(station.name, "Ραδιοφωνικός σταθμός 电台");

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_special_characters_in_url() {
        let path = temp_path();

        let mut settings = Settings::new();
        settings.last_station = Some(Station::new(
            "Test Station",
            "http://example.com/stream?param=value&other=123#anchor",
        ));
        settings.save_to(&path).unwrap();

        let loaded = Settings::load_from(&path).unwrap();
        assert!(loaded.last_station.is_some());
        let station = loaded.last_station.unwrap();
        assert_eq!(
            station.url,
            "http://example.com/stream?param=value&other=123#anchor"
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_theme_serialization() {
        let path = temp_path();

        // Test each theme variant serializes correctly
        for theme in [Theme::System, Theme::Light, Theme::Dark] {
            let mut settings = Settings::new();
            settings.theme = theme;
            settings.save_to(&path).unwrap();

            let loaded = Settings::load_from(&path).unwrap();
            assert_eq!(loaded.theme, theme);
        }

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_theme_json_format() {
        let path = temp_path();

        let mut settings = Settings::new();
        settings.theme = Theme::Dark;
        settings.save_to(&path).unwrap();

        // Read raw JSON to verify format
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"theme\": \"dark\""));

        settings.theme = Theme::Light;
        settings.save_to(&path).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"theme\": \"light\""));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn old_tray_fields_leave_close_to_tray_off() {
        // What every settings.json written before the tray holds
        let Stored(old) = serde_json::from_str(
            r#"{"show_tray_icon": true, "minimize_to_tray": true,
                "start_minimized": true, "show_notifications": true}"#,
        )
        .unwrap();
        assert!(old.tray_icon);
        assert!(!old.close_to_tray);
        assert!(!old.start_in_tray);
        assert!(!old.hide_on_minimize);
        let saved = serde_json::to_string(&old).unwrap();
        assert!(!saved.contains("minimize_to_tray"));
    }

    #[test]
    fn test_version_field_persists() {
        let path = temp_path();

        let settings = Settings::new();
        settings.save_to(&path).unwrap();

        let loaded = Settings::load_from(&path).unwrap();
        assert_eq!(loaded.version, 1);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_mute_preserves_volume() {
        let mut settings = Settings::new();
        settings.volume = 0.7;

        settings.toggle_mute();
        assert!(settings.muted);
        assert_eq!(settings.volume, 0.7); // Volume preserved
        assert_eq!(settings.effective_volume(), 0.0); // But effective is 0

        settings.toggle_mute();
        assert!(!settings.muted);
        assert_eq!(settings.volume, 0.7); // Still preserved
        assert_eq!(settings.effective_volume(), 0.7); // Back to normal
    }

    #[test]
    fn test_optional_fields_skip_none() {
        let path = temp_path();

        // Save with defaults (None values)
        let settings = Settings::new();
        settings.save_to(&path).unwrap();

        // Read raw JSON
        let content = fs::read_to_string(&path).unwrap();

        // Optional None fields should NOT appear in JSON
        assert!(!content.contains("last_station"));
        assert!(!content.contains("window_width"));
        assert!(!content.contains("window_height"));
        assert!(!content.contains("accent_color"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_modify_and_save_multiple_times() {
        let path = temp_path();

        let mut settings = Settings::new();

        // First save
        settings.volume = 0.5;
        settings.save_to(&path).unwrap();

        // Modify and save again
        settings.volume = 0.7;
        settings.muted = true;
        settings.save_to(&path).unwrap();

        // Modify and save again
        settings.theme = Theme::Dark;
        settings.save_to(&path).unwrap();

        // Load and verify final state
        let loaded = Settings::load_from(&path).unwrap();
        assert_eq!(loaded.volume, 0.7);
        assert!(loaded.muted);
        assert_eq!(loaded.theme, Theme::Dark);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_last_station_with_logo() {
        let path = temp_path();

        let mut settings = Settings::new();
        settings.last_station = Some(
            Station::new("Example Radio", "http://stream.example.com/live")
                .with_logo("http://example.com/logo.png"),
        );
        settings.save_to(&path).unwrap();

        let loaded = Settings::load_from(&path).unwrap();
        assert!(loaded.last_station.is_some());
        let station = loaded.last_station.as_ref().unwrap();
        assert_eq!(station.url, "http://stream.example.com/live");
        assert_eq!(station.name, "Example Radio");
        assert_eq!(
            station.logo_url,
            Some("http://example.com/logo.png".to_string())
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_last_station_without_logo_skips_field() {
        let path = temp_path();

        let mut settings = Settings::new();
        settings.last_station = Some(Station::new("Radio", "http://stream.example.com"));
        settings.save_to(&path).unwrap();

        // Read raw JSON to verify logo_url is skipped
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("last_station"));
        assert!(content.contains("http://stream.example.com"));
        assert!(!content.contains("logo_url")); // Should be skipped when None

        let _ = fs::remove_file(&path);
    }

    // =========================================================================
    // Accent color tests
    // =========================================================================

    #[test]
    fn test_accent_color_rgb_valid_with_hash() {
        let mut settings = Settings::new();
        settings.accent_color = Some("#3584e4".to_string());
        assert_eq!(settings.accent_color_rgb(), Some((0x35, 0x84, 0xe4)));
    }

    #[test]
    fn test_accent_color_rgb_valid_without_hash() {
        let mut settings = Settings::new();
        settings.accent_color = Some("3584e4".to_string());
        assert_eq!(settings.accent_color_rgb(), Some((0x35, 0x84, 0xe4)));
    }

    #[test]
    fn test_accent_color_rgb_none() {
        let settings = Settings::new();
        assert_eq!(settings.accent_color_rgb(), None);
    }

    #[test]
    fn test_accent_color_rgb_too_short() {
        let mut settings = Settings::new();
        settings.accent_color = Some("#fff".to_string());
        assert_eq!(settings.accent_color_rgb(), None);
    }

    #[test]
    fn test_accent_color_rgb_too_long() {
        let mut settings = Settings::new();
        settings.accent_color = Some("#1234567".to_string());
        assert_eq!(settings.accent_color_rgb(), None);
    }

    #[test]
    fn test_accent_color_rgb_invalid_hex_chars() {
        let mut settings = Settings::new();
        settings.accent_color = Some("#zzzzzz".to_string());
        assert_eq!(settings.accent_color_rgb(), None);
    }

    #[test]
    fn test_accent_color_rgb_empty_string() {
        let mut settings = Settings::new();
        settings.accent_color = Some(String::new());
        assert_eq!(settings.accent_color_rgb(), None);
    }

    #[test]
    fn test_accent_color_rgb_boundary_values() {
        let mut settings = Settings::new();
        settings.accent_color = Some("#000000".to_string());
        assert_eq!(settings.accent_color_rgb(), Some((0, 0, 0)));

        settings.accent_color = Some("#ffffff".to_string());
        assert_eq!(settings.accent_color_rgb(), Some((255, 255, 255)));
    }

    #[test]
    fn test_accent_color_persists() {
        let path = temp_path();

        let mut settings = Settings::new();
        settings.accent_color = Some("#e62d42".to_string());
        settings.save_to(&path).unwrap();

        let loaded = Settings::load_from(&path).unwrap();
        assert_eq!(loaded.accent_color, Some("#e62d42".to_string()));
        assert_eq!(loaded.accent_color_rgb(), Some((0xe6, 0x2d, 0x42)));

        let _ = fs::remove_file(&path);
    }
}

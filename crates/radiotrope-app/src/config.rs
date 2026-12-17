//! Configuration constants for radiotrope app services

pub use radiotrope_library::config::{app, providers};

/// The application's identity on Linux desktops: the Wayland app_id and X11
/// WM_CLASS, the desktop file's and icon's name, the AppStream id and the
/// tray item's id. It must match `packaging/linux/app.radiotrope.Radiotrope.*`.
/// The config and cache folders keep the name `radiotrope`.
pub const APP_ID: &str = "app.radiotrope.Radiotrope";

/// The disk caches (API responses, logos)
pub mod caches {
    use std::time::Duration;

    /// How often the caches are trimmed while the app runs (they are also
    /// trimmed at startup)
    pub const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);

    pub use radiotrope_library::config::caches::TEMP_FILE_MAX_AGE;

    /// The cached logo of a station that isn't a favorite is kept at least
    /// this long: it may be the one playing, or about to be starred
    pub const ORPHAN_LOGO_MIN_AGE: Duration = Duration::from_secs(3600);
}

/// Station logos
pub mod logos {
    use std::time::Duration;

    /// Largest logo download. Logo URLs are user-submitted, and some point
    /// at streams, web pages or huge images.
    pub const MAX_BYTES: u64 = 2 * 1024 * 1024;

    /// Largest width or height of an image decoded as a logo
    pub const MAX_DIMENSION: u32 = 4096;

    /// Most memory one logo's decoding may take (a 4096 x 4096 RGBA image)
    pub const MAX_DECODE_BYTES: u64 = 64 * 1024 * 1024;

    /// A logo that failed for a passing reason (no network, a timeout, a
    /// server error) is tried again after this long. One the server
    /// refused, or that isn't a usable image, isn't tried again this
    /// session.
    pub const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

    /// A favorite's cached logo is downloaded again once it is this old,
    /// in case the station changed it at the same address (a new address
    /// is downloaded at once). The old one stays if the download fails.
    pub const REFRESH_AFTER: Duration = Duration::from_secs(30 * 24 * 3600);
}

/// UI-related configuration. Sizes, colours and delays the UI draws with
/// are in `ui/defaults.slint`.
pub mod ui {
    use std::time::Duration;

    /// How often the tray icon's menu and tooltip are brought up to date
    pub const TRAY_REFRESH: Duration = Duration::from_millis(250);

    /// A tray click hides the window when it was in front. Clicking the
    /// tray can take the focus from it first (Windows makes the taskbar the
    /// active window), so focus lost this recently still counts as in front.
    pub const TRAY_FRONT_GRACE: Duration = Duration::from_millis(600);

    /// How often the desktop is asked whether it has a tray (Linux: the
    /// panel, or GNOME's AppIndicator extension, can come and go)
    pub const TRAY_HOST_CHECK: Duration = Duration::from_secs(2);

    /// The Scheduler's label counts down this long before an entry starts
    pub const SCHEDULE_COUNTDOWN_SECS: i64 = 60;

    /// ... and says what started for this long after (or until clicked)
    pub const SCHEDULE_LABEL_SECS: i64 = 15;

    /// A one-off entry can be set this many days ahead (today first)
    pub const SCHEDULE_DATES: i64 = 14;

    /// The tray menu lists this many favorites
    pub const TRAY_FAVORITES: usize = 15;

    /// Station and song text in the tray menu and tooltip is cut to this
    /// many characters (Windows cuts a tooltip at 127 UTF-16 units)
    pub const TRAY_TEXT_CHARS: usize = 60;

    /// Search results page size
    pub const SEARCH_PAGE_SIZE: usize = 100;

    /// The first page of a name searched as it is typed: a few screens of
    /// rows, as the directory's paging advice has it for search as you
    /// type. The next pages are [`SEARCH_PAGE_SIZE`] long.
    pub const SEARCH_TYPED_PAGE_SIZE: usize = 20;

    /// Search Stations sends a request at most this often (4 a second),
    /// whatever comes from the window. The directory allows 10 a second
    /// and bursts of 30.
    pub const SEARCH_MIN_GAP: Duration = Duration::from_millis(250);

    /// After a quiet moment this many requests may go at once (the two
    /// pages at a page's edge, say); then [`SEARCH_MIN_GAP`] apart again.
    /// Still 4 a second over time, far under the directory's bursts of 30.
    pub const SEARCH_BURST: u32 = 3;

    /// Pages of the Search Stations list held in memory (100 rows each):
    /// the ones in view and nearest it. One let go comes back from the
    /// disk cache in well under a millisecond.
    pub const SEARCH_PAGES_KEPT: usize = 8;

    /// The list moves faster than this (rows a second; a hard flick, the
    /// thumb dragged, a free wheel): pages under the view are asked from
    /// the directory only once it has stayed for [`SEARCH_SETTLE`]. What
    /// the disk cache has is shown at any speed.
    pub const SEARCH_FAST_ROWS_PER_SEC: f32 = 300.0;

    /// How long a fast-moving list must rest before the pages under it are
    /// asked for
    pub const SEARCH_SETTLE: Duration = Duration::from_millis(120);

    /// Rows flying past faster than this (rows a second, about 8,400 px/s)
    /// get logos only from the disk cache: none is downloaded for a row
    /// gone before it could come. The rest load once the list has rested
    /// for [`SEARCH_LOGO_REST`]. Below it the logo CDN, which answers in
    /// parallel, keeps up: a 5,000 px/s fling shows every logo (LOGO-OPT).
    pub const SEARCH_LOGO_FAST_ROWS_PER_SEC: f32 = 150.0;

    /// The list's speed for its logos is measured over at least this long
    pub const SEARCH_LOGO_SPEED_SPAN: Duration = Duration::from_millis(50);

    /// How long a list that flew past must rest before the logos of its
    /// rows are downloaded
    pub const SEARCH_LOGO_REST: Duration = Duration::from_millis(120);

    /// A page that came from a directory server behind the others (an
    /// older snapshot) is asked about again no sooner than this
    pub const SEARCH_BEHIND_RECHECK: Duration = Duration::from_secs(60);

    /// The longest Search Stations waits after a key before it searches
    /// what is typed. The wait follows the typist (see
    /// `text::TypingPace`): someone whose keys come 400 ms apart is not
    /// searched between every two of them.
    pub const SEARCH_TYPING_WAIT_MAX: Duration = Duration::from_millis(600);

    /// Keys this far apart or more are a pause, not the typist's pace
    pub const SEARCH_TYPING_PAUSE: Duration = Duration::from_secs(1);

    /// The directory said it was busy (429) without saying for how long:
    /// the newest search is sent again after this
    pub const SEARCH_BUSY_WAIT: Duration = Duration::from_secs(2);

    /// The longest Search Stations waits on a busy directory before the
    /// next try, whatever its Retry-After says
    pub const SEARCH_BUSY_MAX_WAIT: Duration = Duration::from_secs(30);

    /// A busy directory is tried this many times for one search before it
    /// is said on screen (the rows stay)
    pub const SEARCH_BUSY_TRIES: u32 = 4;

    /// How often the menu bar's agents chip checks who uses the player
    pub const AGENTS_REFRESH: Duration = Duration::from_secs(1);

    /// How often the favorites file is checked for a save by another
    /// player (one an agent started with `--mcp --standalone`)
    pub const FAVORITES_FOLLOW: Duration = Duration::from_secs(1);

    /// How long "Saved ..." and the Sleep Timer's news stay on screen.
    /// Errors and missed Scheduler entries stay until they are closed.
    pub const RECORDING_NOTICE_TIME: Duration = Duration::from_secs(6);

    /// Listening shorter than this does not count (tuning through stations)
    pub const MIN_LISTEN_SECS: u64 = 30;

    /// Listening time is saved in steps of this long while a station plays
    pub const LISTEN_CREDIT_SECS: u64 = 60;

    /// Listening time added to a favorite is saved this long after, on a
    /// thread of its own
    pub const FAVORITES_SAVE_DELAY: Duration = Duration::from_secs(2);

    /// The window's settings are saved once they have stayed the same this
    /// long after a change
    pub const SETTINGS_SAVE_DELAY: Duration = Duration::from_secs(2);

    /// The most listening time one tick of the UI's poll can add. The poll
    /// runs every 200 ms; a longer gap is the computer asleep (on Windows
    /// the clock keeps counting through sleep) or a stalled UI.
    pub const LISTEN_TICK_MAX: Duration = Duration::from_secs(5);

    /// How long closing the window waits for room to tell the controller
    /// to shut down. A controller that doesn't take it in time is stuck
    /// (e.g. on an audio device that doesn't answer).
    pub const SHUTDOWN_SEND_TIMEOUT: Duration = Duration::from_secs(1);

    /// How long the window shows a picked station as starting while the
    /// controller hasn't taken its Play. It stops the old station first,
    /// and the recorder may take its whole stop timeout to finish that
    /// one's file.
    pub const PLAY_TAKE_TIMEOUT: Duration =
        radiotrope::audio::recording::STOP_TIMEOUT.saturating_add(Duration::from_secs(5));

    /// The longest wait at exit for the controller to finish: the recorder
    /// may take its whole stop timeout to finish a file on a slow drive,
    /// and the engine then shuts down
    pub const SHUTDOWN_GRACE: Duration =
        radiotrope::audio::recording::STOP_TIMEOUT.saturating_add(Duration::from_secs(2));
}

/// Agents over MCP
pub mod mcp {
    /// Where the network server listens unless the user picks another
    /// address: this computer only, on a port of our choosing
    pub const DEFAULT_ADDRESS: &str = "127.0.0.1:8765";

    /// File in the config folder holding the network token, readable by the
    /// user only
    pub const TOKEN_FILE: &str = "mcp-token";

    /// A network agent without an open event stream counts as there (the
    /// menu bar's agents chip) until this long after its last request
    pub const AGENT_IDLE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

    /// A network agent whose event stream closed is gone unless it opens
    /// another or makes a request within this long (a reconnect after a
    /// network hiccup takes a few seconds)
    pub const STREAM_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

    /// How long a network agent's session lasts without a request. rmcp
    /// ends it after 5 minutes by default, open event stream or not, and
    /// the agent's next call then fails with "session not found"; agents
    /// often sit idle much longer than that between uses. Agents that quit
    /// cleanly end their session themselves.
    pub const SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

    /// A session that has neither opened its event stream nor called a tool
    /// ends this long after its last request, so clients that only say
    /// hello don't hold a place for [`SESSION_IDLE`]
    pub const UNUSED_SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

    /// How long a 2026-07-28 client may keep the tool list (and what
    /// `server/discover` says) before it asks again. Neither changes while
    /// the player runs, so only an update of the player can make a kept
    /// copy out of date, for this long at most.
    pub const TOOL_LIST_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

    /// Most network sessions at once; one more is refused until one ends
    pub const MAX_SESSIONS: usize = 32;

    /// Most network agents the agents chip lists; the one seen longest ago
    /// makes way for a new one
    pub const MAX_NETWORK_AGENTS: usize = 32;

    /// Most connections the network server serves at once; more wait until
    /// one closes. An agent's event stream holds one.
    pub const MAX_CONNECTIONS: usize = 64;

    /// How long a connection has to send a request's headers, which is
    /// also how long an idle one stays open between requests
    pub const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// How often the network server checks that it still listens on the
    /// picked interface's address, or tries again after it could not
    /// listen (the network may not have been up yet)
    pub const NETWORK_RECHECK: std::time::Duration = std::time::Duration::from_secs(20);
}

pub mod remote {
    use std::time::Duration;

    /// The port the Remote API listens on, on every network
    pub const PORT: u16 = 8766;

    /// The mDNS service type phones look for
    pub const SERVICE_TYPE: &str = "_radiotrope._tcp.local.";

    /// The API version phones check before they talk to the player.
    /// 2: TLS, with the player's certificate pinned when a phone pairs
    pub const API_VERSION: u32 = 2;

    /// File in the config folder holding the player's id and the paired
    /// phones with their tokens, readable by the user only
    pub const FILE: &str = "remote.json";

    /// File next to it holding the certificate the player serves the
    /// Remote API with, and its private key, readable by the user only
    pub const CERT_FILE: &str = "remote-cert.pem";

    /// How long a pairing code shown on the player works
    pub const CODE_LIFETIME: Duration = Duration::from_secs(120);

    /// Wrong codes allowed before the player shows a new one
    pub const CODE_TRIES: u32 = 3;

    /// Failed pairings allowed within [`FAILED_PAIRING_WINDOW`] before
    /// pairing stops until the Remote Control dialog is opened again
    pub const MAX_FAILED_PAIRINGS: usize = 3;
    pub const FAILED_PAIRING_WINDOW: Duration = Duration::from_secs(10 * 60);

    /// Most phones paired at once
    pub const MAX_DEVICES: usize = 32;

    /// Longest phone name kept, in characters
    pub const MAX_DEVICE_NAME_CHARS: usize = 64;

    /// Most connections served at once; a phone's event stream holds one
    pub const MAX_CONNECTIONS: usize = 32;

    /// How long a connection has to send a request's headers, which is
    /// also how long an idle one stays open between requests
    pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

    /// How often the event stream looks for changes to send
    pub const EVENT_POLL: Duration = Duration::from_millis(250);

    /// A comment line this often keeps Wi-Fi and proxies from dropping an
    /// event stream that has nothing to say
    pub const EVENT_KEEP_ALIVE: Duration = Duration::from_secs(15);

    /// Largest request body read, in bytes
    pub const MAX_BODY: usize = 64 * 1024;
    /// The most a list of favorites sent to the player may take (up to
    /// 1000 stations)
    pub const MAX_IMPORT_BODY: usize = 2 * 1024 * 1024;

    /// How often a WebRTC call checks that its phone is still paired and
    /// still connected
    pub const LISTEN_CHECK: Duration = Duration::from_secs(1);

    /// UDP ports phones' WebRTC calls use, one per call (a firewall needs
    /// these open next to [`PORT`]); taken first to last
    pub const WEBRTC_PORTS: std::ops::RangeInclusive<u16> = 8767..=8770;

    /// How long a phone's WebRTC call may take to connect after the answer
    pub const WEBRTC_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
}

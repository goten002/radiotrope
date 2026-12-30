//! The command line of `radiotrope`. Kept in its own file with nothing but
//! clap and std in it: `cargo xtask` includes it to write the man page and
//! the shell completions, so the program itself carries no code for them.

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Args as Group, Parser};

/// Radiotrope, an internet radio player
#[derive(Parser)]
#[command(name = "radiotrope", version, after_help = AFTER_HELP)]
pub struct Args {
    #[command(flatten)]
    pub actions: Actions,

    #[command(flatten)]
    pub start: StartUp,

    #[cfg(feature = "ui-snapshots")]
    #[arg(long, hide = true, conflicts_with = "mcp", value_name = "OUT_DIR")]
    pub ui_snapshots: Option<std::path::PathBuf>,

    #[cfg(feature = "ui-snapshots")]
    #[arg(long, hide = true, requires = "ui_snapshots", value_enum)]
    pub theme: Option<crate::ui_snapshots::Theme>,

    #[cfg(feature = "ui-snapshots")]
    #[arg(long, hide = true, requires = "ui_snapshots", value_parser = crate::ui_snapshots::parse_scale)]
    pub scale: Option<f32>,

    /// Window size: WIDTHxHEIGHT in logical pixels, or `min`
    #[cfg(feature = "ui-snapshots")]
    #[arg(long, hide = true, requires = "ui_snapshots", value_parser = crate::ui_snapshots::parse_size)]
    pub size: Option<crate::ui_snapshots::Size>,

    /// Finger sizes in every shot, as the kiosk build has them
    #[cfg(feature = "ui-snapshots")]
    #[arg(long, hide = true, requires = "ui_snapshots")]
    pub touch: bool,

    /// Only the shots whose names start with this (comma-separated list)
    #[cfg(feature = "ui-snapshots")]
    #[arg(long, hide = true, requires = "ui_snapshots", value_name = "PREFIX")]
    pub only: Option<String>,

    /// The accent color in every shot that doesn't set its own: `#rrggbb`
    #[cfg(feature = "ui-snapshots")]
    #[arg(long, hide = true, requires = "ui_snapshots", value_name = "HEX", value_parser = crate::ui_snapshots::parse_accent)]
    pub accent: Option<(u8, u8, u8)>,
}

/// What to do instead of opening the player
#[derive(Group)]
#[command(next_help_heading = "Actions")]
pub struct Actions {
    /// Connect an AI agent over MCP on stdio. Talks to the running player,
    /// starting it first if needed, so all agents share one player.
    #[arg(long)]
    pub mcp: bool,

    /// With --mcp: run a separate player for this agent alone
    #[arg(long, requires = "mcp")]
    pub standalone: bool,

    /// Close the running player and wait for it to exit (installers use
    /// this before an update). Succeeds when none is running.
    #[arg(long, conflicts_with = "mcp")]
    pub quit: bool,

    /// macOS: turn Start at Login on or off (the LaunchAgent file) and
    /// exit, as View > System Tray > Start at Login does
    #[cfg(target_os = "macos")]
    #[arg(long, hide = true, conflicts_with_all = ["mcp", "quit"], value_parser = ["on", "off"])]
    pub start_at_login: Option<String>,
}

/// How the player starts. Each has an environment variable too; the
/// option wins over it. A player already running keeps its own.
#[derive(Group, Default)]
#[command(next_help_heading = "Start-up options")]
pub struct StartUp {
    /// The AAC decoder: audiotoolbox (macOS), mediafoundation (Windows),
    /// fdk (the system's FDK AAC library) or built-in (AAC-LC only). One
    /// this system lacks gives way to the usual choice.
    /// Also: RADIOTROPE_AAC_DECODER.
    // The library's file name is left out of this help on purpose: a build
    // without `system-fdk` (the snap) must not hold it, and
    // package-snap.yml looks for it in the programs.
    #[arg(long, value_name = "NAME", ignore_case = true, value_parser = aac_decoders())]
    pub aac_decoder: Option<String>,

    /// How the window is drawn: auto (as before; FemtoVG on OpenGL),
    /// femtovg or software. Software needs no graphics driver: use it when
    /// the window doesn't open. Also: RADIOTROPE_RENDERER.
    #[cfg_attr(
        not(feature = "embedded"),
        arg(long, value_name = "NAME", ignore_case = true, value_parser = ["auto", "femtovg", "software"])
    )]
    #[cfg_attr(
        feature = "embedded",
        arg(long, value_name = "NAME", ignore_case = true, value_parser = ["auto", "software"])
    )]
    #[cfg_attr(feature = "ui-snapshots", arg(conflicts_with = "ui_snapshots"))]
    pub renderer: Option<String>,

    /// Updates for this run, at most: off (no checks, no update rows),
    /// notify (never installs) or self. It only lowers what the build and
    /// the package allow. Also: RADIOTROPE_UPDATES.
    #[arg(long, value_name = "MODE", ignore_case = true, value_parser = ["off", "notify", "self"])]
    pub updates: Option<String>,

    /// Keep everything in this folder (made if missing): settings,
    /// favorites, the cache and the log. It runs as a player of its own,
    /// beside the usual one. Also: RADIOTROPE_DATA_DIR.
    #[arg(long, value_name = "DIR")]
    pub data_dir: Option<std::path::PathBuf>,
    /// How much to log on stderr (and in the log file): error, warn, info, debug or
    /// trace. Other libraries log their errors only.
    /// Also: RADIOTROPE_LOG_LEVEL.
    #[arg(long, value_name = "LEVEL", ignore_case = true, value_parser = ["error", "warn", "info", "debug", "trace"])]
    pub log_level: Option<String>,
}

impl StartUp {
    /// These options as arguments, `--name=value`: what the `--mcp` relay
    /// hands to the player it starts
    pub fn to_args(&self) -> Vec<std::ffi::OsString> {
        let mut args = Vec::new();
        let mut add = |name: &str, value: Option<&std::ffi::OsStr>| {
            if let Some(value) = value {
                let mut arg = std::ffi::OsString::from(format!("--{name}="));
                arg.push(value);
                args.push(arg);
            }
        };
        add("data-dir", self.data_dir.as_deref().map(|d| d.as_os_str()));
        add(
            "aac-decoder",
            self.aac_decoder.as_deref().map(std::ffi::OsStr::new),
        );
        add(
            "renderer",
            self.renderer.as_deref().map(std::ffi::OsStr::new),
        );
        add("updates", self.updates.as_deref().map(std::ffi::OsStr::new));
        add(
            "log-level",
            self.log_level.as_deref().map(std::ffi::OsStr::new),
        );
        args
    }
}

/// The names `--aac-decoder` takes, with the short ones the variable takes
/// too
pub fn aac_decoders() -> PossibleValuesParser {
    PossibleValuesParser::new([
        PossibleValue::new("audiotoolbox"),
        PossibleValue::new("mediafoundation").alias("mf"),
        PossibleValue::new("fdk"),
        PossibleValue::new("built-in").alias("builtin"),
    ])
}

/// Shown after the options in `--help`, in the same layout as the terminal
/// player's
const AFTER_HELP: &str = "\
Run without options to open the player. A second start brings the open
window forward.

Examples:
  radiotrope                  Open the player
  radiotrope --mcp            Let an AI agent use the open player
  radiotrope --quit           Close the open player
  radiotrope --renderer=software
                              If the window doesn't open (no usable OpenGL)

Environment:
  RUST_LOG=radiotrope=debug   More log output; send it to a file with 2>log.txt
  SLINT_BACKEND=winit-software
                              Slint's own choice of renderer";

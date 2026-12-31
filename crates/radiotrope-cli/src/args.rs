//! The command line of `radiotrope-cli`. Kept in its own file with nothing
//! but clap and std in it: `cargo xtask` includes it to write the man page
//! and the shell completions, so the program itself carries no code for them.

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::Parser;

/// Shown after the options in `--help`. The keys are the main ones from the
/// player's key table (a test checks they still match); `?` in the player
/// lists them all.
pub const AFTER_HELP: &str = "\
Keys:
  /          Search the station directory
  Enter      Play the highlighted station
  Space      Play or stop
  n  p       Next or previous favorite
  +  -       Volume up or down
  m          Mute or unmute
  r          Start or stop recording
  f          Add the playing station to favorites, or remove the highlighted one
  ?  F1      Show all the keys
  q          Quit

Examples:
  radiotrope-cli                    Open on your favorites
  radiotrope-cli 3                  Play favorite number 3
  radiotrope-cli jazz radio         Play the first favorite with \"jazz radio\" in its name
  radiotrope-cli https://example.com/live.mp3
                                    Play a stream address

Environment:
  NO_COLOR=1                  No colors
  RUST_LOG=radiotrope=debug   More log output; send it to a file with 2>log.txt

Favorites, the volume, the equalizer and the recording settings come from the
Radiotrope app. Volume changes made here are not saved.";

#[derive(Parser)]
#[command(
    name = "radiotrope-cli",
    about = "The Radiotrope terminal player: internet radio, station search and your Radiotrope favorites",
    after_help = AFTER_HELP,
    version
)]
pub struct Cli {
    /// A favorite's number, part of its name, or a stream address
    /// (http:// or https://) to play at start. Without it, the player opens
    /// on your favorites.
    #[arg(value_name = "STATION")]
    pub station: Vec<String>,

    /// The AAC decoder: audiotoolbox (macOS), mediafoundation (Windows),
    /// fdk (the system's FDK AAC library) or built-in (AAC-LC only). One
    /// this system lacks gives way to the usual choice.
    /// Also: RADIOTROPE_AAC_DECODER.
    // The library's file name is left out of this help on purpose: a build
    // without `system-fdk` (the snap) must not hold it, and
    // package-snap.yml looks for it in the programs.
    #[arg(long, value_name = "NAME", ignore_case = true, value_parser = aac_decoders())]
    pub aac_decoder: Option<String>,

    /// How much to log on stderr: error, warn, info, debug or
    /// trace. Other libraries log their errors only.
    /// Also: RADIOTROPE_LOG_LEVEL.
    #[arg(long, value_name = "LEVEL", ignore_case = true, value_parser = ["error", "warn", "info", "debug", "trace"])]
    pub log_level: Option<String>,

    /// The data folder of a Radiotrope app started with --data-dir: its
    /// favorites and settings. Also: RADIOTROPE_DATA_DIR.
    #[arg(long, value_name = "DIR")]
    pub data_dir: Option<std::path::PathBuf>,
}

impl Cli {
    /// The station asked for, its words joined with spaces
    pub fn station(&self) -> Option<String> {
        let joined = self.station.join(" ");
        let trimmed = joined.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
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

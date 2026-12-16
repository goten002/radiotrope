//! How much the programs log: `--log-level` and `RADIOTROPE_LOG_LEVEL`
//!
//! A level sets Radiotrope's own messages (`radiotrope=<level>`); other
//! libraries log their errors only. The order is `--log-level`, then
//! `RADIOTROPE_LOG_LEVEL`, then `RUST_LOG` (for detailed filters, as
//! env_logger reads it), then each program's default.

/// The variable that sets the level, when no option does
pub const VARIABLE: &str = "RADIOTROPE_LOG_LEVEL";

/// The levels `--log-level` and the variable take, least first
pub const LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];

/// The filter to log with, and a warning to log once logging is set up
#[derive(Debug, PartialEq, Eq)]
pub struct Filter {
    /// An env_logger filter, such as `error,radiotrope=debug`
    pub filter: String,
    pub warning: Option<String>,
}

/// The filter of the level `level`, if it is one of [`LEVELS`] (in any
/// case)
fn level_filter(level: &str) -> Option<String> {
    let level = level.trim().to_ascii_lowercase();
    LEVELS
        .contains(&level.as_str())
        .then(|| format!("error,radiotrope={level}"))
}

/// The filter from `--log-level` (`argument`, which clap has checked), the
/// variable's value, `RUST_LOG`'s, and the program's `default`. A variable
/// that names no level is warned about and left out; empty ones count as
/// unset.
pub fn filter(
    argument: Option<&str>,
    variable: Option<&str>,
    rust_log: Option<&str>,
    default: &str,
) -> Filter {
    let mut warning = None;
    if let Some(filter) = argument.and_then(level_filter) {
        return Filter { filter, warning };
    }
    if let Some(value) = variable.filter(|v| !v.trim().is_empty()) {
        match level_filter(value) {
            Some(filter) => return Filter { filter, warning },
            None => {
                warning = Some(format!(
                    "{VARIABLE}={value}: not error, warn, info, debug or trace"
                ))
            }
        }
    }
    let filter = rust_log
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(default)
        .to_string();
    Filter { filter, warning }
}

/// [`filter`] with the variables of this process
pub fn filter_from_env(argument: Option<&str>, default: &str) -> Filter {
    let variable = std::env::var(VARIABLE).ok();
    let rust_log = std::env::var("RUST_LOG").ok();
    filter(argument, variable.as_deref(), rust_log.as_deref(), default)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT: &str = "error,radiotrope=info";

    fn pick(argument: Option<&str>, variable: Option<&str>, rust_log: Option<&str>) -> String {
        filter(argument, variable, rust_log, DEFAULT).filter
    }

    #[test]
    fn the_order_is_argument_variable_rust_log_default() {
        let all = pick(Some("trace"), Some("warn"), Some("debug"));
        assert_eq!(all, "error,radiotrope=trace");
        assert_eq!(
            pick(None, Some("warn"), Some("debug")),
            "error,radiotrope=warn"
        );
        assert_eq!(
            pick(None, None, Some("radiotrope_app=debug")),
            "radiotrope_app=debug"
        );
        assert_eq!(pick(None, None, None), DEFAULT);
        // Empty means unset
        assert_eq!(pick(None, Some(""), Some("")), DEFAULT);
    }

    #[test]
    fn a_level_is_read_in_any_case() {
        assert_eq!(pick(Some("DEBUG"), None, None), "error,radiotrope=debug");
        assert_eq!(pick(None, Some(" Info "), None), "error,radiotrope=info");
    }

    #[test]
    fn a_bad_variable_warns_and_is_left_out() {
        let bad = filter(None, Some("loud"), Some("radiotrope=debug"), DEFAULT);
        assert_eq!(bad.filter, "radiotrope=debug");
        assert_eq!(
            bad.warning.as_deref(),
            Some("RADIOTROPE_LOG_LEVEL=loud: not error, warn, info, debug or trace")
        );
        let bad = filter(None, Some("loud"), None, DEFAULT);
        assert_eq!(bad.filter, DEFAULT);
        assert!(filter(None, Some("warn"), None, DEFAULT).warning.is_none());
    }

    #[test]
    fn every_level_is_taken() {
        for level in LEVELS {
            assert_eq!(
                pick(Some(level), None, None),
                format!("error,radiotrope={level}")
            );
        }
    }
}

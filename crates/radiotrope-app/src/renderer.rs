//! How the window is drawn: `--renderer` and `RADIOTROPE_RENDERER`
//!
//! - `auto`: Slint's own choice, as before these options: FemtoVG on
//!   OpenGL in the desktop build, unless `SLINT_BACKEND` says otherwise.
//! - `femtovg`: FemtoVG on OpenGL (not in the kiosk build).
//! - `software`: Slint's software renderer, which needs no graphics
//!   driver: for a computer without a usable OpenGL (a VM, a remote
//!   session, an old driver).
//!
//! The option wins over the variable, and both over `SLINT_BACKEND`'s
//! renderer. A bad option is clap's error; a bad variable is a warning, and
//! the player starts with `auto`.

/// The variable that picks the renderer, when no option does
pub const VARIABLE: &str = "RADIOTROPE_RENDERER";

/// The renderers this build has
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renderer {
    Auto,
    #[cfg(not(feature = "embedded"))]
    Femtovg,
    Software,
}

impl Renderer {
    /// `auto`, `femtovg` or `software`, in any case
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            #[cfg(not(feature = "embedded"))]
            "femtovg" => Some(Self::Femtovg),
            "software" => Some(Self::Software),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            #[cfg(not(feature = "embedded"))]
            Self::Femtovg => "femtovg",
            Self::Software => "software",
        }
    }

    /// The renderer's name for Slint; `None` leaves the choice to Slint
    fn slint_name(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            #[cfg(not(feature = "embedded"))]
            Self::Femtovg => Some("femtovg"),
            Self::Software => Some("software"),
        }
    }
}

/// Where the choice came from
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Argument,
    Variable,
    Default,
}

/// The renderer to start with, and where that came from
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub renderer: Renderer,
    pub source: Source,
}

/// The choice from `--renderer` (`argument`, which clap has checked) and
/// `RADIOTROPE_RENDERER` (`variable`). A variable that names no renderer
/// of this build is warned about and left out.
pub fn resolve(argument: Option<&str>, variable: Option<&str>) -> Choice {
    if let Some(renderer) = argument.and_then(Renderer::parse) {
        return Choice {
            renderer,
            source: Source::Argument,
        };
    }
    if let Some(name) = variable.filter(|v| !v.trim().is_empty()) {
        match Renderer::parse(name) {
            Some(renderer) => {
                return Choice {
                    renderer,
                    source: Source::Variable,
                }
            }
            None => log::warn!("{VARIABLE}={name}: not {}; using auto", names()),
        }
    }
    Choice {
        renderer: Renderer::Auto,
        source: Source::Default,
    }
}

/// The renderers of this build, for messages
fn names() -> &'static str {
    if cfg!(feature = "embedded") {
        "auto or software"
    } else {
        "auto, femtovg or software"
    }
}

/// The log line that says which renderer, and why
pub fn describe(choice: &Choice, slint_backend: Option<&str>) -> String {
    let name = choice.renderer.name();
    match (choice.source, slint_backend) {
        (Source::Argument, _) => format!("Renderer: {name} (--renderer)"),
        (Source::Variable, _) => format!("Renderer: {name} ({VARIABLE})"),
        (Source::Default, Some(backend)) => {
            format!("Renderer: {name}, Slint's choice (SLINT_BACKEND={backend})")
        }
        (Source::Default, None) => format!("Renderer: {name}, Slint's choice"),
    }
}

/// Tell Slint which renderer to use. Call it once, before anything of
/// Slint's is made (the window, a timer). `auto` changes nothing, so
/// `SLINT_BACKEND` works as it always has.
pub fn apply(choice: &Choice) -> Result<(), String> {
    let slint_backend = std::env::var("SLINT_BACKEND")
        .ok()
        .filter(|b| !b.is_empty());
    log::info!("{}", describe(choice, slint_backend.as_deref()));
    let Some(name) = choice.renderer.slint_name() else {
        return Ok(());
    };
    slint::BackendSelector::new()
        .renderer_name(name.into())
        .select()
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(renderer: Renderer, source: Source) -> Choice {
        Choice { renderer, source }
    }

    #[test]
    fn the_argument_beats_the_variable_and_the_variable_the_default() {
        assert_eq!(
            resolve(Some("software"), Some("auto")),
            choice(Renderer::Software, Source::Argument)
        );
        assert_eq!(
            resolve(None, Some("Software")),
            choice(Renderer::Software, Source::Variable)
        );
        assert_eq!(
            resolve(Some("auto"), Some("software")),
            choice(Renderer::Auto, Source::Argument)
        );
        assert_eq!(resolve(None, None), choice(Renderer::Auto, Source::Default));
    }

    #[test]
    fn a_bad_or_empty_variable_leaves_auto() {
        assert_eq!(
            resolve(None, Some("skia")),
            choice(Renderer::Auto, Source::Default)
        );
        assert_eq!(
            resolve(None, Some("")),
            choice(Renderer::Auto, Source::Default)
        );
    }

    #[test]
    fn auto_leaves_the_choice_to_slint() {
        assert_eq!(Renderer::Auto.slint_name(), None);
        assert_eq!(Renderer::Software.slint_name(), Some("software"));
        #[cfg(not(feature = "embedded"))]
        assert_eq!(Renderer::Femtovg.slint_name(), Some("femtovg"));
    }

    #[test]
    fn the_log_line_says_where_the_choice_came_from() {
        let software = |source| describe(&choice(Renderer::Software, source), None);
        assert_eq!(
            software(Source::Argument),
            "Renderer: software (--renderer)"
        );
        assert_eq!(
            software(Source::Variable),
            "Renderer: software (RADIOTROPE_RENDERER)"
        );
        let auto = choice(Renderer::Auto, Source::Default);
        assert_eq!(describe(&auto, None), "Renderer: auto, Slint's choice");
        assert_eq!(
            describe(&auto, Some("winit-software")),
            "Renderer: auto, Slint's choice (SLINT_BACKEND=winit-software)"
        );
    }

    #[test]
    fn the_names_are_the_ones_the_option_takes() {
        let names: &[&str] = if cfg!(feature = "embedded") {
            &["auto", "software"]
        } else {
            &["auto", "femtovg", "software"]
        };
        for name in names {
            assert_eq!(Renderer::parse(name).map(Renderer::name), Some(*name));
        }
        assert_eq!(Renderer::parse("skia"), None);
    }
}

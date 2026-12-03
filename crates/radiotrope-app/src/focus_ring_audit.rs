//! Focus rings as they are drawn: whole, and easy to see.
//!
//! A screen's focus is walked round with Tab and then the arrows. After
//! each key the window is drawn twice, with the rings and without
//! (`FocusMode`): what differs is the ring. Of each ring this tells
//!
//! - whether it is whole: a ring cut by a scroll area or a dialog's edge,
//!   or drawn over by what is beside it, has more of one side than of the
//!   side across;
//! - its contrast with every pixel that touches it (WCAG wants 3:1).
//!
//! The test that runs with the others looks at the screens where rings
//! used to be cut (FIX-5R). The audit of every screen, in both themes and
//! with several accents, is run by hand:
//!
//! ```sh
//! FOCUS_AUDIT_OUT=<folder> cargo test --release -p radiotrope-app --features ui-snapshots \
//!     --bin radiotrope audit_every_focus_ring -- --ignored --nocapture
//! ```
//!
//! `<folder>/rings.tsv` gets a line for each ring, `<folder>/cut` and
//! `<folder>/faint` a picture of each one to look at, and
//! `<folder>/no-ring.txt` the screens where a Tab showed none.
//! `FOCUS_AUDIT_ALL=1` keeps a picture of every ring, in `<folder>/all`.
//! `FOCUS_AUDIT_ONLY` keeps to the shots whose names start with it;
//! `FOCUS_AUDIT_ACCENTS` is a comma-separated list of hex colors in place
//! of the built-in ones. Not every ring it lists is at fault: a help
//! bubble over a ring, or a ring that crosses a line of its own color
//! (the playing row's rail, a slider's fill), also counts as cut.

use super::*;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::PathBuf;

/// Tab presses, then arrow presses, in each shot
const TABS: usize = 45;
const ARROWS: usize = 6;

/// The accents looked at: the default, a pale one, white, near-black, and
/// a blue and a green of the presets' kind
const ACCENTS: &[&str] = &["", "#ffe08a", "#ffffff", "#101010", "#3b82f6", "#22c55e"];

type Rgb = [u8; 3];

fn luminance(color: Rgb) -> f64 {
    let channel = |value: u8| {
        let value = f64::from(value) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color[0]) + 0.7152 * channel(color[1]) + 0.0722 * channel(color[2])
}

fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

struct Picture {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Picture {
    fn of(staged: &mut Staged) -> Self {
        paint(&staged.window, &mut staged.pixels);
        Self {
            width: staged.pixels.width() as usize,
            height: staged.pixels.height() as usize,
            pixels: staged.pixels.as_bytes().to_vec(),
        }
    }

    fn at(&self, x: usize, y: usize) -> Rgb {
        let start = (y * self.width + x) * 3;
        [
            self.pixels[start],
            self.pixels[start + 1],
            self.pixels[start + 2],
        ]
    }

    /// The part around a box, four times its size
    fn save_around(&self, bounds: (usize, usize, usize, usize), file: &Path) {
        let (left, top, right, bottom) = bounds;
        let margin = 16;
        let x0 = left.saturating_sub(margin);
        let y0 = top.saturating_sub(margin);
        let x1 = (right + margin).min(self.width - 1);
        let y1 = (bottom + margin).min(self.height - 1);
        let zoom = 4;
        let (w, h) = ((x1 - x0 + 1) * zoom, (y1 - y0 + 1) * zoom);
        let mut out = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let color = self.at(x0 + x / zoom, y0 + y / zoom);
                out[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&color);
            }
        }
        let _ = image::save_buffer(file, &out, w as u32, h as u32, image::ColorType::Rgb8);
    }
}

/// One ring, as the difference of two pictures
struct Ring {
    bounds: (usize, usize, usize, usize),
    color: Rgb,
    /// Pixels of the ring in the first and the last row and column of its
    /// box: top, bottom, left, right
    sides: [usize; 4],
    lowest: f64,
    /// The share of the pixels that touch the ring and are under 3:1 to it
    faint: f64,
    /// The color that touches it most among those
    faint_color: Rgb,
}

fn ring(on: &Picture, off: &Picture) -> Option<Ring> {
    let differs = |x: usize, y: usize| on.at(x, y) != off.at(x, y);
    let (mut left, mut top, mut right, mut bottom) = (usize::MAX, usize::MAX, 0, 0);
    let mut colors: HashMap<Rgb, usize> = HashMap::new();
    for y in 0..on.height {
        for x in 0..on.width {
            if differs(x, y) {
                left = left.min(x);
                right = right.max(x);
                top = top.min(y);
                bottom = bottom.max(y);
                *colors.entry(on.at(x, y)).or_default() += 1;
            }
        }
    }
    let (&color, _) = colors.iter().max_by_key(|(_, count)| **count)?;
    let row = |y: usize| (left..=right).filter(|&x| differs(x, y)).count();
    let column = |x: usize| (top..=bottom).filter(|&y| differs(x, y)).count();
    let sides = [row(top), row(bottom), column(left), column(right)];

    let mut lowest = f64::MAX;
    let (mut touching, mut faint) = (0usize, 0usize);
    let mut faint_colors: HashMap<Rgb, usize> = HashMap::new();
    for y in top..=bottom {
        for x in left..=right {
            if on.at(x, y) != color || !differs(x, y) {
                continue;
            }
            let around = [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ];
            for (nx, ny) in around {
                if nx >= on.width || ny >= on.height || differs(nx, ny) {
                    continue;
                }
                let beside = on.at(nx, ny);
                let ratio = contrast(color, beside);
                lowest = lowest.min(ratio);
                touching += 1;
                if ratio < 3.0 {
                    faint += 1;
                    *faint_colors.entry(beside).or_default() += 1;
                }
            }
        }
    }
    let faint_color = faint_colors
        .iter()
        .max_by_key(|(_, count)| **count)
        .map(|(color, _)| *color)
        .unwrap_or_default();
    Some(Ring {
        bounds: (left, top, right, bottom),
        color,
        sides,
        lowest,
        faint: if touching == 0 {
            0.0
        } else {
            faint as f64 / touching as f64
        },
        faint_color,
    })
}

/// Cut: one side has much less of the ring than the side across
fn cut(ring: &Ring) -> bool {
    let uneven = |a: usize, b: usize| a.abs_diff(b) > 3.max(a.max(b) / 6);
    uneven(ring.sides[0], ring.sides[1]) || uneven(ring.sides[2], ring.sides[3])
}

fn hex(color: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2])
}

/// Walk the focus round one shot, Tab and then the arrows, and hand each
/// ring that shows to `found` once, with the key that brought it up and the
/// window as drawn with it. The number of Tab presses that showed no ring.
fn rings_in(
    made: &Cell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
    shot: &Shot,
    theme: &str,
    options: &Options,
    mut found: impl FnMut(&str, &Ring, &Picture),
) -> usize {
    let settle = || {
        slint::platform::update_timers_and_animations();
        time.set(time.get() + Duration::from_millis(350));
        slint::platform::update_timers_and_animations();
    };
    let mut staged =
        stage(made, shot, theme, options).unwrap_or_else(|error| panic!("{}: {error}", shot.name));
    let ui = staged.ui.clone_strong();
    let mode = ui.global::<crate::FocusMode>();
    settle();
    let mut seen: HashSet<(usize, usize, usize, usize)> = HashSet::new();
    let mut first = None;
    let mut missing = 0;
    for step in 0..TABS + ARROWS {
        let tab = step < TABS;
        press(&ui, if tab { Key::Tab } else { Key::DownArrow });
        settle();
        mode.set_keyboard(true);
        let on = Picture::of(&mut staged);
        mode.set_keyboard(false);
        let off = Picture::of(&mut staged);
        mode.set_keyboard(true);
        let Some(ring) = ring(&on, &off) else {
            missing += usize::from(tab);
            continue;
        };
        // Tab has been all the way round
        if tab && step > 0 && first == Some(ring.bounds) {
            break;
        }
        first.get_or_insert(ring.bounds);
        if seen.insert(ring.bounds) {
            let key = format!("{} {}", if tab { "Tab" } else { "Down" }, step + 1);
            found(&key, &ring, &on);
        }
    }
    ui.hide().expect("the window hides");
    missing
}

/// Screens where a ring used to be cut: controls at the edge of a dialog's
/// body (Accent Color's swatches and its Restore Default, Quit's and Sleep
/// Timer's buttons, About's links), and the options of a Picker, whose
/// neighbors were drawn over the ring (the View menu, the Scheduler)
const ONCE_CUT: &[&str] = &[
    "accent-color",
    "quit",
    "sleep-idle",
    "about",
    "menu-view",
    "scheduler-edit",
];

#[test]
fn rings_at_the_edge_of_a_dialog_or_a_picker_are_whole() {
    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");
    let options = Options {
        theme: Theme::Dark,
        ..Options::default()
    };
    for name in ONCE_CUT {
        let shot = SHOTS
            .iter()
            .find(|shot| shot.name == *name)
            .unwrap_or_else(|| panic!("{name}: no such shot"));
        let mut rings = 0;
        rings_in(&made, &time, shot, "dark", &options, |key, ring, _| {
            rings += 1;
            assert!(
                !cut(ring),
                "{name}, {key}: the ring at {:?} is cut (top, bottom, left, right: {:?})",
                ring.bounds,
                ring.sides
            );
        });
        assert!(rings > 2, "{name}: {rings} rings, too few to say");
    }
}

#[test]
#[ignore = "an audit: see the top of this file"]
fn audit_every_focus_ring() {
    let out = PathBuf::from(std::env::var("FOCUS_AUDIT_OUT").unwrap_or_else(|_| ".".into()));
    let only = std::env::var("FOCUS_AUDIT_ONLY").unwrap_or_default();
    let accents: Vec<String> = match std::env::var("FOCUS_AUDIT_ACCENTS") {
        Ok(list) => list.split(',').map(str::to_owned).collect(),
        Err(_) => ACCENTS.iter().map(|accent| (*accent).to_owned()).collect(),
    };
    let all = std::env::var_os("FOCUS_AUDIT_ALL").is_some();
    for folder in ["cut", "faint", "all"] {
        std::fs::create_dir_all(out.join(folder)).expect("the folder can be made");
    }
    let mut table = std::fs::File::create(out.join("rings.tsv")).expect("the table can be made");
    writeln!(
        table,
        "theme\taccent\tshot\tkey\tleft\ttop\tright\tbottom\tring\tlowest\tfaint\tfaint_color\tcut\tsides"
    )
    .unwrap();

    let platform = HeadlessPlatform::default();
    let made = platform.window.clone();
    let time = platform.time.clone();
    slint::platform::set_platform(Box::new(platform)).expect("no other Slint platform yet");

    let (mut rings, mut cuts, mut faints) = (0usize, 0usize, 0usize);
    // Shots where a Tab press showed no ring at all, by theme and accent
    let mut no_ring: Vec<String> = Vec::new();
    for theme in ["dark", "light"] {
        for accent in &accents {
            let options = Options {
                theme: if theme == "dark" {
                    Theme::Dark
                } else {
                    Theme::Light
                },
                accent: (!accent.is_empty()).then(|| parse_accent(accent).expect("a hex color")),
                ..Options::default()
            };
            let accent_name = if accent.is_empty() { "default" } else { accent };
            for shot in SHOTS.iter().filter(|shot| shot.name.starts_with(&only)) {
                let missing = rings_in(&made, &time, shot, theme, &options, |key, ring, on| {
                    rings += 1;
                    let is_cut = cut(ring);
                    let is_faint = ring.faint > 0.1;
                    let (left, top, right, bottom) = ring.bounds;
                    writeln!(
                        table,
                        "{theme}\t{accent_name}\t{}\t{key}\t{left}\t{top}\t{right}\t{bottom}\t{}\t{:.2}\t{:.2}\t{}\t{}\t{:?}",
                        shot.name,
                        hex(ring.color),
                        ring.lowest,
                        ring.faint,
                        hex(ring.faint_color),
                        u8::from(is_cut),
                        ring.sides,
                    )
                    .unwrap();
                    let file = format!(
                        "{theme}-{}-{}-{}.png",
                        accent_name.trim_start_matches('#'),
                        shot.name,
                        key.replace(' ', "")
                    );
                    if all {
                        on.save_around(ring.bounds, &out.join("all").join(&file));
                    }
                    if is_cut {
                        cuts += 1;
                        on.save_around(ring.bounds, &out.join("cut").join(&file));
                    }
                    if is_faint {
                        faints += 1;
                        on.save_around(ring.bounds, &out.join("faint").join(&file));
                    }
                });
                if missing > 0 {
                    no_ring.push(format!("{theme} {accent_name} {}: {missing}", shot.name));
                }
            }
        }
    }
    std::fs::write(out.join("no-ring.txt"), no_ring.join("\n")).unwrap();
    println!(
        "{rings} rings, {cuts} cut, {faints} faint; see {}",
        out.display()
    );
}

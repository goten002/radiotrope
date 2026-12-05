//! The systems of the `free_desktop` cfg are listed in three places that
//! can't share one list: this crate's build.rs, the engine's build.rs, and
//! the target section of Cargo.toml (cargo can't read a build.rs cfg
//! there). A system added to one and not the others would build without
//! zbus and x11rb, or pull them where no code uses them.

use std::collections::BTreeSet;
use std::path::Path;

fn read(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The one line of `text` that has `marker`
fn line<'a>(text: &'a str, marker: &str) -> &'a str {
    let mut lines = text.lines().filter(|l| l.contains(marker));
    let line = lines
        .next()
        .unwrap_or_else(|| panic!("no line with {marker:?}"));
    assert!(lines.next().is_none(), "more than one line with {marker:?}");
    line
}

/// Every `target_os = "<name>"` of `line`
fn systems(line: &str) -> BTreeSet<String> {
    line.split("target_os = \"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().to_string())
        .collect()
}

/// A build.rs's `bsd` list, checked to be all of `free_desktop` but Linux
fn bsds(build_rs: &str) -> BTreeSet<String> {
    let text = read(build_rs);
    let free_desktop = line(&text, "free_desktop: {");
    assert_eq!(
        systems(free_desktop),
        BTreeSet::from(["linux".to_string()]),
        "{build_rs}"
    );
    assert!(
        free_desktop.contains(", bsd)"),
        "{build_rs}: {free_desktop}"
    );
    systems(line(&text, "bsd: {"))
}

#[test]
fn the_free_desktop_systems_are_the_same_everywhere() {
    let app = bsds("build.rs");
    assert!(app.contains("freebsd"), "{app:?}");
    assert_eq!(app, bsds("../radiotrope/build.rs"), "the two build.rs");

    let mut all = app;
    all.insert("linux".to_string());
    let manifest = read("Cargo.toml");
    let section = line(&manifest, "target_os = \"freebsd\"");
    assert!(section.starts_with("[target.'cfg(any("), "{section}");
    assert_eq!(systems(section), all, "Cargo.toml's target section");
}

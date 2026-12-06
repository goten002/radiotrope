//! The player started for real, in a home and runtime folder of its own:
//! what it does without OpenGL.
//!
//! These need a Wayland display (`WAYLAND_DISPLAY`): hiding OpenGL there
//! is easy (`__EGL_VENDOR_LIBRARY_DIRS=/nonexistent`), and on X11 Slint
//! falls back to software drawing by itself. CI runs them under a
//! headless Weston. Without a display they are skipped, unless
//! `RADIOTROPE_REQUIRE_WAYLAND` is set.

#![cfg(all(target_os = "linux", feature = "desktop"))]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The Wayland socket of this session, as an absolute path: the player
/// gets a runtime folder of its own, so a bare name wouldn't be found
fn wayland_socket() -> Option<PathBuf> {
    let display = std::env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty())?;
    let display = PathBuf::from(display);
    let socket = if display.is_absolute() {
        display
    } else {
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(display)
    };
    socket.exists().then_some(socket)
}

/// The display, or `None` to skip (a panic when it is required)
fn display_or_skip(test: &str) -> Option<PathBuf> {
    let socket = wayland_socket();
    if socket.is_none() {
        assert!(
            std::env::var_os("RADIOTROPE_REQUIRE_WAYLAND").is_none(),
            "{test}: no Wayland display, and RADIOTROPE_REQUIRE_WAYLAND is set"
        );
        eprintln!("{test}: skipped, no Wayland display");
    }
    socket
}

/// A home, settings, cache, state and runtime folder of the test's own,
/// removed when dropped: the player started in it touches nothing of the
/// user's, and doesn't find the user's own player running
struct Sandbox {
    root: PathBuf,
    wayland: PathBuf,
}

impl Sandbox {
    fn new(name: &str, wayland: PathBuf) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("rt-start-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["home", "run", "path"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::set_permissions(root.join("run"), std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, wayland }
    }

    /// `radiotrope` with `args`, with OpenGL hidden when `no_gl`
    fn command(&self, args: &[&str], no_gl: bool) -> Command {
        let home = self.root.join("home");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_radiotrope"));
        cmd.args(args)
            .env_clear()
            // An empty PATH: no zenity to show a message box nobody closes
            .env("PATH", self.root.join("path"))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("WAYLAND_DISPLAY", &self.wayland)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if no_gl {
            cmd.env("__EGL_VENDOR_LIBRARY_DIRS", "/nonexistent");
        }
        cmd
    }

    /// The default player's log file (stderr goes there, as it isn't a
    /// terminal)
    fn log(&self) -> String {
        let path = self
            .root
            .join("home/.local/state/radiotrope/radiotrope.log");
        std::fs::read_to_string(path).unwrap_or_default()
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // A player a failed test left running (a relay's runs on its own)
        let _ = self.command(&["--quit"], true).output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Wait up to `limit` for `child` to exit; `None` if it is still running
fn wait_for(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Wait for `child` to exit, killing it after `limit`
fn finish(mut child: Child, limit: Duration) -> Option<ExitStatus> {
    let status = wait_for(&mut child, limit);
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    status
}

#[test]
fn without_opengl_the_player_says_why_and_exits_1() {
    let Some(wayland) = display_or_skip("no OpenGL") else {
        return;
    };
    let sandbox = Sandbox::new("no-gl", wayland);
    let child = sandbox.command(&[], true).spawn().unwrap();
    let status = finish(child, Duration::from_secs(60));
    let log = sandbox.log();
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(1),
        "{status:?}\n{log}\n(in {})",
        sandbox.path().display()
    );
    assert!(log.contains("Radiotrope can't open its window"), "{log}");
    assert!(log.contains("software"), "{log}");
}

#[test]
fn the_software_renderer_needs_no_opengl() {
    let Some(wayland) = display_or_skip("software renderer") else {
        return;
    };
    let sandbox = Sandbox::new("software", wayland);
    let mut player = sandbox
        .command(&["--renderer=software"], true)
        .spawn()
        .unwrap();
    let early = wait_for(&mut player, Duration::from_secs(8));
    if early.is_some() {
        panic!("the player exited: {early:?}\n{}", sandbox.log());
    }
    let quit = sandbox.command(&["--quit"], true).output().unwrap();
    assert_eq!(quit.status.code(), Some(0), "{quit:?}");
    let status = finish(player, Duration::from_secs(30));
    assert_eq!(status.and_then(|s| s.code()), Some(0), "{}", sandbox.log());
    assert!(
        sandbox.log().contains("Renderer: software (--renderer)"),
        "{}",
        sandbox.log()
    );
}

#[test]
fn the_mcp_relay_starts_the_player_with_its_start_up_options() {
    let Some(wayland) = display_or_skip("relay") else {
        return;
    };
    let sandbox = Sandbox::new("relay", wayland);
    // Without OpenGL the player only stays up if it got the option
    let mut relay = sandbox
        .command(&["--mcp", "--renderer=software"], true)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    // The agent goes away at once: the relay exits once it has reached the
    // player, which keeps running
    drop(relay.stdin.take());
    let status = finish(relay, Duration::from_secs(30));
    assert!(status.is_some(), "the relay did not exit");
    std::thread::sleep(Duration::from_secs(2));
    let log = sandbox.log();
    assert!(log.contains("Renderer: software (--renderer)"), "{log}");
    assert!(!log.contains("can't open its window"), "{log}");
    let quit = sandbox.command(&["--quit"], true).output().unwrap();
    assert_eq!(quit.status.code(), Some(0), "{quit:?}");
}

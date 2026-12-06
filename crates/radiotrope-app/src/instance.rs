//! One player per user
//!
//! The first radiotrope to start takes an exclusive lock on `instance.lock`
//! and listens on a local socket. Everything else reaches that player through
//! the socket: `radiotrope --mcp` relays an agent's MCP session to it, and a
//! second launch asks it to show its window, then exits. The OS drops the lock
//! when the player exits or crashes, so a stale lock never blocks a restart.
//!
//! - Linux: `$XDG_RUNTIME_DIR/radiotrope/mcp.sock`, in a folder only the user
//!   can open (0700). Without `XDG_RUNTIME_DIR` (some agents, Claude Desktop
//!   among them, start `--mcp` with a trimmed environment), systemd's
//!   `/run/user/<uid>`, which is where it points anyway; failing that, a 0700
//!   folder in the temp directory. Abstract socket names are avoided: they
//!   have no permissions.
//! - macOS: `~/Library/Application Support/radiotrope/mcp.sock`, the same
//!   folder for every program of the user (the temp folder is not: it comes
//!   from `TMPDIR`, which an agent may start `--mcp` without). A socket's
//!   path holds 103 bytes there: with a longer home folder, the 0700 folder
//!   in the temp directory.
//! - Windows: the named pipe `\\.\pipe\radiotrope-<user SID>`, which
//!   refuses remote clients and is open to that user only. Anyone can make a
//!   pipe of any name, so a client talks only to a pipe whose server runs as
//!   its own user. The lock file lives in the local app data folder.
//!
//! A player started with a data folder of its own (`--data-dir`) is a
//! player apart, with its own lock and socket: on Linux and the BSDs in
//! `$XDG_RUNTIME_DIR/radiotrope-<hash of the folder>`, on macOS in the
//! folder's `local` folder (the temp folder's fallback gets the hash too),
//! on Windows in a pipe named by the hash. Without the option nothing
//! moves.
//!
//! A connection starts with one line saying what it wants ([`HELLO_MCP`],
//! [`HELLO_SHOW`] or [`HELLO_QUIT`]); an MCP session follows the first.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use interprocess::local_socket::tokio::{prelude::*, Listener, Stream};
use interprocess::local_socket::{ListenerOptions, Name};
use tokio::io::AsyncWriteExt;

/// First line of a connection that carries an MCP session
pub const HELLO_MCP: &str = "radiotrope/1 mcp";
/// First line of a connection from a second launch: show the window
pub const HELLO_SHOW: &str = "radiotrope/1 show";
/// First line of a connection from `radiotrope --quit`: exit
pub const HELLO_QUIT: &str = "radiotrope/1 quit";

/// How long a second launch keeps trying to reach a player that is still
/// starting up
const SHOW_WAIT: Duration = Duration::from_secs(5);

/// How long `--quit` waits for the player to exit. The player itself waits
/// up to about 7 seconds for a recording to be finished.
const QUIT_WAIT: Duration = Duration::from_secs(20);

/// What `radiotrope --quit` found
#[derive(Debug, PartialEq, Eq)]
pub enum Quit {
    /// No player was running
    NotRunning,
    /// The player was asked to exit and has
    Exited,
}

/// The result of trying to become the player
pub enum Acquire {
    /// We are the player; keep the guard for as long as the process runs
    Primary(Instance),
    /// Another player holds the lock
    Running,
    /// The lock could not be taken for another reason; run on our own
    Unavailable(io::Error),
}

/// Held by the player for its whole life: dropping it releases the lock
pub struct Instance {
    dir: PathBuf,
    _lock: File,
}

impl Instance {
    /// Start listening for relays and second launches. Call inside a tokio
    /// runtime.
    pub fn listen(&self) -> io::Result<Listener> {
        listen_in(&self.dir)
    }
}

/// Try to become this user's player
pub fn acquire() -> Acquire {
    match runtime_dir() {
        Ok(dir) => acquire_in(dir),
        Err(e) => Acquire::Unavailable(e),
    }
}

fn acquire_in(dir: PathBuf) -> Acquire {
    // No truncate: on Windows another process's lock would make it fail
    let file = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join("instance.lock"))
    {
        Ok(f) => f,
        Err(e) => return Acquire::Unavailable(e),
    };
    match file.try_lock() {
        Ok(()) => Acquire::Primary(Instance { dir, _lock: file }),
        Err(TryLockError::WouldBlock) => Acquire::Running,
        Err(TryLockError::Error(e)) => Acquire::Unavailable(e),
    }
}

/// Connect to the running player
pub async fn connect() -> io::Result<Stream> {
    connect_in(&runtime_dir()?).await
}

async fn connect_in(dir: &Path) -> io::Result<Stream> {
    let stream = Stream::connect(socket_name(dir)?).await?;
    // Another user could have made the pipe first, to read what agents
    // send: say nothing to one that isn't our own player's
    #[cfg(windows)]
    {
        let server = stream.peer_creds()?.pid();
        let theirs = server
            .ok_or_else(|| io::Error::other("no server process"))
            .and_then(windows_user::of_process)
            .map_err(|e| {
                io::Error::new(e.kind(), format!("can't tell who runs the player: {e}"))
            })?;
        if theirs != windows_user::ours()? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the player's pipe belongs to another user",
            ));
        }
    }
    Ok(stream)
}

/// Ask the running player to show its window (from a second launch).
/// Retries for a few seconds while that player is still starting up.
pub fn ask_to_show() -> bool {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    runtime.block_on(async {
        let Ok(dir) = runtime_dir() else {
            return false;
        };
        let deadline = Instant::now() + SHOW_WAIT;
        loop {
            if let Ok(mut conn) = connect_in(&dir).await {
                // Windows lets only the process the user just started bring
                // a window to the front: hand that right to the player, or
                // its window only flashes in the taskbar
                #[cfg(windows)]
                {
                    if let Some(pid) = conn.peer_creds().ok().and_then(|c| c.pid()) {
                        allow_to_come_forward(pid);
                    }
                }
                return conn
                    .write_all(format!("{HELLO_SHOW}\n").as_bytes())
                    .await
                    .is_ok();
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

/// Ask the running player to exit and wait until it has, so an installer
/// can replace its files. Finding no player is a success too.
pub fn ask_to_quit() -> io::Result<Quit> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let dir = runtime_dir()?;
    runtime.block_on(quit_in(&dir, QUIT_WAIT))
}

async fn quit_in(dir: &Path, wait: Duration) -> io::Result<Quit> {
    let deadline = Instant::now() + wait;
    let mut asked = false;
    loop {
        // Holding the lock, even for a moment, means no player is running
        match acquire_in(dir.to_path_buf()) {
            Acquire::Primary(_) if asked => return Ok(Quit::Exited),
            Acquire::Primary(_) => return Ok(Quit::NotRunning),
            Acquire::Unavailable(e) => return Err(e),
            Acquire::Running => {}
        }
        // A player that is still starting may not listen yet: ask until
        // one hears it
        if !asked {
            if let Ok(mut conn) = connect_in(dir).await {
                asked = conn
                    .write_all(format!("{HELLO_QUIT}\n").as_bytes())
                    .await
                    .is_ok();
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                if asked {
                    "the player was asked to quit but is still running"
                } else {
                    "the player is running but can't be reached"
                },
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Let process `pid` bring its window to the front, a right we have as the
/// process the user just started
#[cfg(windows)]
fn allow_to_come_forward(pid: u32) {
    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
    }
    // SAFETY: plain Win32 call with a process id; when we hold no such right
    // it fails and changes nothing
    unsafe { AllowSetForegroundWindow(pid) };
}

/// Start the player as its own process, detached from ours, so that it keeps
/// playing after the agent that started it has gone. `args` are the
/// start-up options (`radiotrope --mcp --renderer=software` starts the
/// player with `--renderer=software`).
pub fn spawn_player(args: &[std::ffi::OsString]) -> io::Result<()> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(player_program()?);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Not the agent's working folder, which the player would keep busy (a
    // project on a USB stick could not be ejected while it plays)
    if let Some(home) = dirs::home_dir().filter(|dir| dir.is_dir()) {
        cmd.current_dir(home);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    for (var, value) in desktop_session_env() {
        cmd.env(var, value);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A session of its own: closing the agent's terminal or process
        // group doesn't take the player with it
        // SAFETY: setsid is async-signal-safe and touches no Rust state
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        // Without this the player would attach to the agent's terminal, and
        // closing that terminal would end it; it logs to a file instead
        cmd.env(crate::windows_console::NO_CONSOLE_ENV, "1");
        keep_std_handles_to_ourselves();
    }

    cmd.spawn().map(drop)
}

/// The program to start as the player: this one, or inside an AppImage the
/// AppImage file itself. The program running is in the AppImage's
/// temporary mount, which goes away when this relay exits.
fn player_program() -> io::Result<PathBuf> {
    match std::env::var_os("APPIMAGE").filter(|path| !path.is_empty()) {
        Some(appimage) => Ok(PathBuf::from(appimage)),
        None => std::env::current_exe(),
    }
}

/// The desktop session's variables that our environment lacks, for the
/// player we start. Agents may start `--mcp` with only HOME, PATH and a few
/// others (Claude Desktop does), and the player needs the display to open
/// its window on, and the runtime folder for sound and the session bus.
#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_session_env() -> Vec<(&'static str, std::ffi::OsString)> {
    use std::process::{Command, Stdio};

    let ours = |var: &str| std::env::var_os(var).filter(|v| !v.is_empty());
    if DISPLAY_VARS.iter().any(|v| ours(v).is_some()) && ours("XDG_RUNTIME_DIR").is_some() {
        return Vec::new();
    }
    let runtime = session_runtime_dir();
    // systemd keeps the session's variables; it needs the runtime folder to
    // be reached
    let mut systemctl = Command::new("systemctl");
    systemctl
        .args(["--user", "show-environment"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = &runtime {
        systemctl.env("XDG_RUNTIME_DIR", dir);
    }
    let listed = systemctl
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let mut session: Vec<(String, String)> = parse_environment(&listed);
    // Without systemd's list: the usual places
    let has = |session: &[(String, String)], var: &str| session.iter().any(|(k, _)| k == var);
    if let Some(dir) = &runtime {
        if !has(&session, "XDG_RUNTIME_DIR") {
            session.push(("XDG_RUNTIME_DIR".into(), dir.display().to_string()));
        }
        if !DISPLAY_VARS.iter().any(|v| has(&session, v)) {
            if dir.join("wayland-0").exists() {
                session.push(("WAYLAND_DISPLAY".into(), "wayland-0".into()));
            } else if Path::new("/tmp/.X11-unix/X0").exists() {
                session.push(("DISPLAY".into(), ":0".into()));
            }
        }
    }
    missing_session_vars(ours, &session)
}

/// Any one of these says where to open a window
#[cfg(all(unix, not(target_os = "macos")))]
const DISPLAY_VARS: [&str; 3] = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"];

/// The session variables worth passing on, and whether each belongs to the
/// display (those come as a set, or not at all)
#[cfg(all(unix, not(target_os = "macos")))]
const SESSION_VARS: [(&str, bool); 8] = [
    ("XDG_RUNTIME_DIR", false),
    ("DBUS_SESSION_BUS_ADDRESS", false),
    ("XDG_SESSION_TYPE", false),
    ("XDG_CURRENT_DESKTOP", false),
    ("WAYLAND_DISPLAY", true),
    ("WAYLAND_SOCKET", true),
    ("DISPLAY", true),
    ("XAUTHORITY", true),
];

/// `NAME=value` lines, as `systemctl --user show-environment` prints them
#[cfg(all(unix, not(target_os = "macos")))]
fn parse_environment(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// Which of the session's variables to add: those we lack, and the display
/// ones only when we have no display at all, so an agent that picked X11 or
/// Wayland keeps its pick
#[cfg(all(unix, not(target_os = "macos")))]
fn missing_session_vars(
    ours: impl Fn(&str) -> Option<std::ffi::OsString>,
    session: &[(String, String)],
) -> Vec<(&'static str, std::ffi::OsString)> {
    let have_display = DISPLAY_VARS.iter().any(|v| ours(v).is_some());
    SESSION_VARS
        .iter()
        .filter(|(var, display)| !(*display && have_display) && ours(var).is_none())
        .filter_map(|(var, _)| {
            let value = session.iter().find(|(k, _)| k == var)?.1.clone();
            (!value.is_empty()).then(|| (*var, value.into()))
        })
        .collect()
}

/// The pipes the agent gave us must not leak into the player: the agent
/// would then wait for the player to exit before it sees ours
#[cfg(windows)]
fn keep_std_handles_to_ourselves() {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(std_handle: u32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain Win32 calls on our own standard handles; a null or
        // invalid handle only makes SetHandleInformation fail
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle as isize != -1 {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

fn listen_in(dir: &Path) -> io::Result<Listener> {
    // Only the lock holder gets here, so a socket file left by a crashed
    // player is safe to remove
    #[cfg(unix)]
    match std::fs::remove_file(dir.join("mcp.sock")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }

    let options = ListenerOptions::new().name(socket_name(dir)?);

    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        // Full access for this user and the system, nobody else. The default
        // descriptor lets any local user open the pipe for reading. The user
        // by SID, not as the owner: an elevated player's pipe belongs to
        // Administrators, which would keep out the user's own relays.
        let sddl = format!("D:P(A;;GA;;;{})(A;;GA;;;SY)", windows_user::ours()?);
        let sddl = widestring::U16CString::from_str(sddl).map_err(io::Error::other)?;
        options.security_descriptor(SecurityDescriptor::deserialize(&sddl)?)
    };

    options.create_tokio()
}

#[cfg(unix)]
fn socket_name(dir: &Path) -> io::Result<Name<'static>> {
    use interprocess::local_socket::{GenericFilePath, ToFsName};
    Ok(dir
        .join("mcp.sock")
        .to_fs_name::<GenericFilePath>()?
        .into_owned())
}

#[cfg(windows)]
fn socket_name(dir: &Path) -> io::Result<Name<'static>> {
    use interprocess::local_socket::{GenericNamespaced, ToNsName};
    let name = pipe_name(&windows_user::ours()?, dir);
    Ok(name.to_ns_name::<GenericNamespaced>()?.into_owned())
}

/// The pipe of the user with SID `sid`. Named pipes are machine-wide: the
/// SID keeps two people on one computer apart, where names can share a
/// spelling once made ASCII, and needs nothing from the environment. Any
/// folder but the usual `...\radiotrope` (a portable copy's, a test's) names
/// a pipe of its own, told apart by a hash of the folder's path.
#[cfg(any(windows, test))]
fn pipe_name(sid: &str, dir: &Path) -> String {
    match dir.file_name().and_then(|n| n.to_str()) {
        Some("radiotrope") | None => format!("radiotrope-{sid}"),
        Some(_) => format!("radiotrope-{sid}-{:016x}", path_hash(dir)),
    }
}

/// FNV-1a of the path. On Windows and macOS without regard to case, as
/// their file systems usually ignore it; on Linux and the BSDs `/x/Radio`
/// and `/x/radio` are two folders, so two players.
fn path_hash(dir: &Path) -> u64 {
    let text = dir.to_string_lossy();
    let text = if cfg!(any(windows, target_os = "macos")) {
        text.to_lowercase()
    } else {
        text.into_owned()
    };
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Who a process runs as: its user's SID, e.g. "S-1-5-21-...-1001"
#[cfg(windows)]
mod windows_user {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            class: u32,
            info: *mut c_void,
            length: u32,
            returned: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TOKEN_QUERY: u32 = 0x0008;
    /// `TokenUser` of TOKEN_INFORMATION_CLASS
    const TOKEN_USER: u32 = 1;

    /// This process's user
    pub fn ours() -> io::Result<String> {
        // SAFETY: no preconditions; the pseudo handle needs no closing
        token_user(unsafe { GetCurrentProcess() })
    }

    /// The user of process `pid`
    pub fn of_process(pid: u32) -> io::Result<String> {
        // SAFETY: plain Win32 call; null means it failed
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a handle we just opened, closed when this drops
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        token_user(process.as_raw_handle())
    }

    fn token_user(process: Handle) -> io::Result<String> {
        let mut token: Handle = std::ptr::null_mut();
        // SAFETY: `token` receives a handle on success
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle just received, closed when this drops
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        // TOKEN_USER: a pointer to the SID, its attributes, then the SID
        // itself (68 bytes at most); u64s keep the pointer aligned
        let mut info = [0u64; 16];
        let mut length = 0u32;
        // SAFETY: `info` is as long as said
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TOKEN_USER,
                info.as_mut_ptr().cast(),
                std::mem::size_of_val(&info) as u32,
                &mut length,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call filled in TOKEN_USER, which starts with the pointer
        let sid = unsafe { info.as_ptr().cast::<*mut c_void>().read() };
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` points into `info`, still alive; `text` receives a
        // string the system allocated
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a NUL-terminated string from the call above, freed once
        // copied
        let sid = unsafe { widestring::U16CStr::from_ptr_str(text) }.to_string_lossy();
        // SAFETY: `text` came from LocalAlloc and is not used again
        unsafe { LocalFree(text.cast()) };
        Ok(sid)
    }
}

/// The user's private folder for the lock and the socket
#[cfg(unix)]
fn runtime_dir() -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    // SAFETY: getuid has no preconditions and cannot fail
    let uid = unsafe { libc::getuid() };
    // The folder as the file system knows it: a link to it, or `..` in
    // the path, finds the same player
    let own = radiotrope_app::data::storage::data_dir_option()
        .map(|dir| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
    let own = own.as_deref();
    let temp = || std::env::temp_dir().join(temp_dir_name(uid, own));
    let dir = if cfg!(target_os = "macos") {
        let local = radiotrope_app::data::storage::local_dir().ok();
        mac_runtime_dir(local, temp)
    } else {
        match session_runtime_dir() {
            Some(base) => base.join(runtime_dir_name(own)),
            None => temp(),
        }
    };
    // Its parent is there already, except for the settings folder of a
    // first run on macOS
    match std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(cfg!(target_os = "macos"))
        .create(&dir)
    {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    // The settings folder on macOS is the user's own, inside a home folder
    // nobody else can make things in: it is used as it is (it may be a link
    // to where the user keeps it)
    if cfg!(target_os = "macos") && dir != temp() {
        return Ok(dir);
    }
    // In a shared temp folder someone else could have made it first
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", dir.display()),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// The socket's folder in the session's runtime folder: `radiotrope`, or
/// for a player with a data folder of its own (`own`),
/// `radiotrope-<hash of that folder>`
#[cfg(unix)]
fn runtime_dir_name(own: Option<&Path>) -> String {
    match own {
        None => "radiotrope".into(),
        Some(dir) => format!("radiotrope-{:016x}", path_hash(dir)),
    }
}

/// The socket's folder in the temp folder, of user `uid`
#[cfg(unix)]
fn temp_dir_name(uid: u32, own: Option<&Path>) -> String {
    match own {
        None => format!("radiotrope-{uid}"),
        Some(dir) => format!("radiotrope-{uid}-{:016x}", path_hash(dir)),
    }
}

/// The longest path of a Unix socket on macOS: `sun_path` has 104 bytes,
/// the last for the closing NUL
#[cfg(unix)]
const MAC_SOCKET_PATH_MAX: usize = 103;

/// macOS: the settings folder (`local`), where every program of the user
/// looks, whatever its environment; the temp folder when `mcp.sock` in it
/// would have too long a path, or the folder is unknown (no `HOME`)
#[cfg(unix)]
fn mac_runtime_dir(local: Option<PathBuf>, temp: impl Fn() -> PathBuf) -> PathBuf {
    local
        .filter(|dir| dir.join("mcp.sock").as_os_str().len() <= MAC_SOCKET_PATH_MAX)
        .unwrap_or_else(temp)
}

/// `$XDG_RUNTIME_DIR`, or where the session keeps it when an agent started
/// us without it: the player (started from the desktop) uses that folder.
/// systemd's `/run/user/<uid>`, and on FreeBSD pam_xdg's
/// `/var/run/xdg/<user>`.
#[cfg(unix)]
fn session_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    // SAFETY: getuid has no preconditions and cannot fail
    let uid = unsafe { libc::getuid() };
    let mut dirs = vec![PathBuf::from(format!("/run/user/{uid}"))];
    if cfg!(target_os = "freebsd") {
        let user = ["USER", "LOGNAME"]
            .iter()
            .find_map(|var| std::env::var_os(var).filter(|v| !v.is_empty()));
        if let Some(dir) = user.as_deref().and_then(pam_xdg_dir) {
            dirs.push(dir);
        }
    }
    dirs.into_iter()
        .find(|dir| std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir() && meta.uid() == uid))
}

/// FreeBSD pam_xdg's runtime folder of `user`: `/var/run/xdg/<user>`. The
/// name comes from the environment, so it must be one plain folder name:
/// `None` for a path, which would lead out of `/var/run/xdg`.
#[cfg(unix)]
fn pam_xdg_dir(user: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::path::Component;

    let mut parts = Path::new(user).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(name)), None) if name == user => {
            Some(Path::new("/var/run/xdg").join(name))
        }
        _ => None,
    }
}

/// The local app data folder, or in portable mode `data\local` beside the
/// program (which then names a pipe of its own: a portable copy is a player
/// apart from an installed one)
#[cfg(not(unix))]
fn runtime_dir() -> io::Result<PathBuf> {
    let dir = radiotrope_app::data::storage::local_dir()
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no local app data folder"))?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rt-inst-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_trimmed_environment_gets_the_desktop_session() {
        let session = parse_environment(
            "LANG=en_US.UTF-8\nXDG_RUNTIME_DIR=/run/user/1000\nWAYLAND_DISPLAY=wayland-0\n\
             DISPLAY=:0\nXAUTHORITY=/run/user/1000/xauth\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\n",
        );
        fn names(vars: Vec<(&'static str, std::ffi::OsString)>) -> Vec<&'static str> {
            vars.into_iter().map(|(k, _)| k).collect()
        }
        // Claude Desktop: HOME, PATH and the like only
        assert_eq!(
            names(missing_session_vars(|_| None, &session)),
            [
                "XDG_RUNTIME_DIR",
                "DBUS_SESSION_BUS_ADDRESS",
                "WAYLAND_DISPLAY",
                "DISPLAY",
                "XAUTHORITY"
            ]
        );
        // An agent on X11 keeps X11, and gets what else it lacks
        let on_x11 = |var: &str| (var == "DISPLAY").then(|| ":1".into());
        assert_eq!(
            names(missing_session_vars(on_x11, &session)),
            ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
        );
        // Nothing to add when nothing is known
        assert!(missing_session_vars(|_| None, &[]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_pam_xdg_folder_takes_a_plain_user_name_only() {
        use std::ffi::OsStr;

        assert_eq!(
            pam_xdg_dir(OsStr::new("anna")),
            Some(PathBuf::from("/var/run/xdg/anna"))
        );
        // A path in $USER would lead somewhere else
        for user in [
            "/home/anna/x",
            "../anna",
            "anna/x",
            "anna/",
            "./anna",
            "..",
            ".",
            "",
        ] {
            assert_eq!(pam_xdg_dir(OsStr::new(user)), None, "{user:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_data_folder_of_its_own_gets_a_socket_of_its_own() {
        // Without one, nothing moves
        assert_eq!(runtime_dir_name(None), "radiotrope");
        assert_eq!(temp_dir_name(1000, None), "radiotrope-1000");
        let a = Path::new("/home/anna/radio-test");
        let b = Path::new("/home/anna/radio-work");
        assert!(runtime_dir_name(Some(a)).starts_with("radiotrope-"));
        assert_ne!(runtime_dir_name(Some(a)), runtime_dir_name(None));
        assert_ne!(runtime_dir_name(Some(a)), runtime_dir_name(Some(b)));
        assert_eq!(runtime_dir_name(Some(a)), runtime_dir_name(Some(a)));
        assert!(temp_dir_name(1000, Some(a)).starts_with("radiotrope-1000-"));
        assert_ne!(temp_dir_name(1000, Some(a)), temp_dir_name(1000, Some(b)));
        // Case tells two folders apart where the file system does
        let upper = Path::new("/home/anna/Radio-Test");
        assert_eq!(
            runtime_dir_name(Some(a)) == runtime_dir_name(Some(upper)),
            cfg!(target_os = "macos")
        );
    }

    #[test]
    fn players_with_different_folders_each_hold_a_lock() {
        let a = scratch_dir("own-a");
        let b = scratch_dir("own-b");
        let first = acquire_in(a.clone());
        let second = acquire_in(b.clone());
        assert!(matches!(first, Acquire::Primary(_)));
        assert!(matches!(second, Acquire::Primary(_)));
        // The same folder: the second start hands over
        assert!(matches!(acquire_in(a.clone()), Acquire::Running));
        drop((first, second));
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[cfg(unix)]
    #[test]
    fn the_mac_socket_is_beside_the_settings_unless_its_path_is_too_long() {
        let temp = || PathBuf::from("/tmp/radiotrope-501");
        let local = PathBuf::from("/Users/anna/Library/Application Support/radiotrope");
        assert_eq!(mac_runtime_dir(Some(local.clone()), temp), local);
        // No home folder known
        assert_eq!(mac_runtime_dir(None, temp), temp());
        // 103 bytes fit, 104 don't (a network home, a long user name)
        let with_path_of = |len: usize| {
            let fixed = "/Users//Library/Application Support/radiotrope/mcp.sock".len();
            let dir = PathBuf::from(format!(
                "/Users/{}/Library/Application Support/radiotrope",
                "a".repeat(len - fixed)
            ));
            assert_eq!(dir.join("mcp.sock").as_os_str().len(), len);
            dir
        };
        assert_eq!(
            mac_runtime_dir(Some(with_path_of(103)), temp),
            with_path_of(103)
        );
        assert_eq!(mac_runtime_dir(Some(with_path_of(104)), temp), temp());
    }

    #[test]
    fn each_user_has_a_pipe_of_their_own() {
        let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
        assert_eq!(
            pipe_name(sid, Path::new("C:/Users/José/AppData/Local/radiotrope")),
            format!("radiotrope-{sid}")
        );
        assert_ne!(
            pipe_name(sid, Path::new("radiotrope")),
            pipe_name(
                "S-1-5-21-1004336348-1177238915-682003330-1002",
                Path::new("radiotrope")
            )
        );
        // A test's or a portable copy's folder gets a pipe of its own, and
        // two portable copies (both `data\local`) don't share one
        let portable_a = pipe_name(sid, Path::new("D:/Radiotrope/data/local"));
        let portable_b = pipe_name(sid, Path::new("E:/Apps/Radiotrope/data/local"));
        assert!(portable_a.starts_with(&format!("radiotrope-{sid}-")));
        assert_ne!(portable_a, format!("radiotrope-{sid}"));
        assert_ne!(portable_a, portable_b);
        // Windows paths ignore case (the pipe is Windows' only)
        if cfg!(windows) {
            assert_eq!(
                portable_a,
                pipe_name(sid, Path::new("d:/radiotrope/DATA/local"))
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn this_process_runs_as_its_user() {
        let ours = windows_user::ours().unwrap();
        assert!(ours.starts_with("S-1-"), "{ours}");
        assert_eq!(windows_user::of_process(std::process::id()).unwrap(), ours);
    }

    #[test]
    fn a_second_player_finds_the_lock_taken() {
        let dir = scratch_dir("lock");
        let first = acquire_in(dir.clone());
        assert!(matches!(first, Acquire::Primary(_)));
        assert!(matches!(acquire_in(dir.clone()), Acquire::Running));
        // The lock goes with the player
        drop(first);
        assert!(matches!(acquire_in(dir.clone()), Acquire::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_player_hears_what_a_client_writes() {
        let dir = scratch_dir("sock");
        let Acquire::Primary(instance) = acquire_in(dir.clone()) else {
            panic!("no lock");
        };
        let listener = instance.listen().unwrap();

        let mut client = connect_in(&dir).await.unwrap();
        client
            .write_all(format!("{HELLO_SHOW}\n").as_bytes())
            .await
            .unwrap();
        drop(client);

        let server = listener.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(server).read_line(&mut line).await.unwrap();
        assert_eq!(line.trim_end(), HELLO_SHOW);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quit_with_no_player_running_succeeds() {
        let dir = scratch_dir("quit-none");
        let found = quit_in(&dir, Duration::from_secs(1)).await.unwrap();
        assert_eq!(found, Quit::NotRunning);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quit_asks_the_player_and_waits_for_it_to_exit() {
        let dir = scratch_dir("quit");
        let Acquire::Primary(instance) = acquire_in(dir.clone()) else {
            panic!("no lock");
        };
        let listener = instance.listen().unwrap();
        // The player: hear the request, then exit (which drops the lock)
        let player = tokio::spawn(async move {
            let server = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(server).read_line(&mut line).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(instance);
            line
        });
        let found = quit_in(&dir, Duration::from_secs(10)).await.unwrap();
        assert_eq!(found, Quit::Exited);
        assert_eq!(player.await.unwrap().trim_end(), HELLO_QUIT);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quit_gives_up_on_a_player_that_stays() {
        let dir = scratch_dir("quit-stays");
        let Acquire::Primary(_instance) = acquire_in(dir.clone()) else {
            panic!("no lock");
        };
        // Holds the lock but never listens
        let error = quit_in(&dir, Duration::from_millis(300)).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_socket_left_by_a_crashed_player_is_replaced() {
        use tokio::io::AsyncReadExt;
        let dir = scratch_dir("stale");
        std::fs::write(dir.join("mcp.sock"), b"").unwrap();
        let Acquire::Primary(instance) = acquire_in(dir.clone()) else {
            panic!("no lock");
        };
        let listener = instance.listen().unwrap();
        let mut client = connect_in(&dir).await.unwrap();
        client.write_all(b"x").await.unwrap();
        let mut server = listener.accept().await.unwrap();
        let mut byte = [0u8];
        server.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_folder_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = runtime_dir().unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

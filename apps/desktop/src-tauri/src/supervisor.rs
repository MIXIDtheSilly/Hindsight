//! Runs the daemon in the background for an installed app.
//!
//! The installer puts `hindsight-daemon` next to the app. At start the app launches it (with
//! no console window on Windows) unless one is already listening, and launches it again if
//! it stops. The daemon outlives the app: quitting from the tray doesn't stop the counting.
//! The installed app also starts itself at login and connects the daemon to the tools the
//! user has (`hindsight-daemon connect`).
//!
//! A development build does none of this, so `tauri dev` never starts a stale daemon, adds
//! itself to login items or points your Claude Code hooks at `target/debug`. Its setup still
//! connects tools for real, with the installed app's daemon when there is one
//! ([`Supervisor::connect_now`]).

use std::fs::{File, OpenOptions};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 5292;

const EXE: &str = if cfg!(windows) {
    "hindsight-daemon.exe"
} else {
    "hindsight-daemon"
};

/// Don't start the daemon more often than this, so one that can't start (another program on
/// its port, say) isn't relaunched every few seconds.
const RESTART_GAP: Duration = Duration::from_secs(30);

/// Shown when the daemon holds its port but has stopped answering. Only Linux and macOS
/// tell this apart (see [`classify_connect`]), so the command is theirs.
const STUCK: &str = "The tracker is running but has stopped answering. End it \
    (pkill -f hindsight-daemon) and Hindsight starts a new one.";

/// Keep `daemon.log` around this size.
const LOG_LIMIT: u64 = 2 * 1024 * 1024;

/// True for a build made by the installer, false for `tauri dev` and plain `cargo build`.
pub fn installed() -> bool {
    !cfg!(debug_assertions) && tauri::utils::platform::bundle_type().is_some()
}

/// The daemon's local API port (`HINDSIGHT_PORT` overrides it, as for the daemon).
pub fn port() -> u16 {
    std::env::var("HINDSIGHT_PORT")
        .ok()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// What's on the daemon's port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    /// Something accepted the connection.
    Listening,
    /// Something holds the port but its queue of connections waiting to be accepted is full:
    /// a daemon that has stopped answering. Starting another would only fail on the port.
    Stuck,
    /// Nothing is listening.
    Free,
}

pub fn port_state(port: u16) -> PortState {
    let result = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        Duration::from_millis(300),
    );
    classify_connect(result.map(drop))
}

/// On Linux and macOS a free loopback port refuses at once, and one whose queue is full
/// drops the attempt, so it times out. Windows retries a refused connect for about two
/// seconds, so there a timeout most likely means nothing is listening.
fn classify_connect(result: std::io::Result<()>) -> PortState {
    match result {
        Ok(()) => PortState::Listening,
        Err(e) if cfg!(unix) && e.kind() == std::io::ErrorKind::TimedOut => PortState::Stuck,
        Err(_) => PortState::Free,
    }
}

/// Something holds the daemon's port, answering or not.
pub fn is_running(port: u16) -> bool {
    port_state(port) != PortState::Free
}

/// The daemon installed next to this app.
fn bundled_daemon() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join(EXE);
    path.is_file().then_some(path)
}

fn is_appimage() -> bool {
    matches!(
        tauri::utils::platform::bundle_type(),
        Some(tauri::utils::config::BundleType::AppImage)
    )
}

/// Where the installer puts the daemon, for a development build to connect tools with:
/// `%LOCALAPPDATA%\Hindsight` (NSIS, per user), the app bundle in `/Applications`, or the
/// AppImage's stable copy in the data directory.
fn daemon_installed_elsewhere(data_dir: Option<&Path>) -> Option<PathBuf> {
    let path = if cfg!(windows) {
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("Hindsight")
            .join(EXE)
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/Applications/Hindsight.app/Contents/MacOS").join(EXE)
    } else {
        data_dir?.join("bin").join(EXE)
    };
    path.is_file().then_some(path)
}

/// The daemon an installed app runs and connects the tools to; None in a development build.
///
/// An AppImage runs from a new `/tmp/.mount_*` directory each time, and the daemon writes
/// its own path into the Claude Code hooks, the OpenCode plugin and each repo's
/// `post-commit` hook. So an AppImage runs a copy of its daemon kept in the data directory,
/// whose path stays the same across restarts and upgrades.
fn installed_daemon(data_dir: Option<&Path>) -> Option<PathBuf> {
    let bundled = bundled_daemon().filter(|_| installed())?;
    if !is_appimage() {
        return Some(bundled);
    }
    let dir = data_dir?.join("bin");
    match stable_copy(&bundled, &dir) {
        Ok(path) => Some(path),
        Err(e) => {
            // Running it from the mount would leave the hooks pointing at a path that is
            // gone after the next restart; better not to manage the daemon at all.
            eprintln!(
                "hindsight-desktop: could not copy the daemon to {}: {e}",
                dir.display()
            );
            None
        }
    }
}

/// `dir/hindsight-daemon`, replaced by `bundled` when it differs (a new version). The new file
/// is renamed into place, so a daemon still running the old one keeps going.
fn stable_copy(bundled: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let path = dir.join(EXE);
    let new = std::fs::read(bundled)?;
    if std::fs::read(&path).is_ok_and(|old| old == new) {
        return Ok(path);
    }
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{EXE}.new"));
    // `copy` keeps the executable bit.
    std::fs::copy(bundled, &tmp)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Starts the installed daemon when nothing is listening on its port.
pub struct Supervisor {
    /// None in a development build: the developer runs the daemon themselves.
    exe: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    last_start: Mutex<Option<Instant>>,
    /// Why the daemon last failed to start or stopped, in words, for setup and the dashboard.
    problem: Arc<Mutex<Option<String>>>,
}

impl Supervisor {
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        Self {
            exe: installed_daemon(data_dir.as_deref()),
            data_dir,
            last_start: Mutex::new(None),
            problem: Arc::new(Mutex::new(None)),
        }
    }

    /// The app keeps the daemon running (it is installed).
    pub fn manages(&self) -> bool {
        self.exe.is_some()
    }

    /// How to run the daemon from a terminal, for the hints in the dashboard: the full path
    /// of the installed one (the installer doesn't change `PATH`), else whatever is on `PATH`.
    pub fn cli_command(&self) -> String {
        match &self.exe {
            // PowerShell, the default Windows terminal, needs `&` to run a quoted path.
            Some(p) if cfg!(windows) => format!("& \"{}\"", p.display()),
            Some(p) => format!("\"{}\"", p.display()),
            None => "hindsight-daemon".into(),
        }
    }

    /// Start the daemon unless it is running or was started moments ago. True if started.
    pub fn ensure_running(&self) -> Result<bool, String> {
        let Some(exe) = &self.exe else {
            return Ok(false);
        };
        match port_state(port()) {
            PortState::Listening => return Ok(false),
            PortState::Stuck => {
                // Starting another would fail on the port and hide why.
                *self.problem.lock().unwrap_or_else(|e| e.into_inner()) = Some(STUCK.into());
                return Ok(false);
            }
            PortState::Free => {}
        }
        {
            let mut last = self.last_start.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < RESTART_GAP) {
                return Ok(false);
            }
            *last = Some(Instant::now());
        }
        let dir = self.data_dir.as_deref().ok_or("no home directory")?;
        let problem = self.problem.clone();
        if let Err(e) = spawn_daemon(exe, dir, problem.clone()) {
            let why = format!("The tracker couldn't be started: {e}");
            *problem.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
            return Err(why);
        }
        Ok(true)
    }

    /// Start the daemon now, even if it was started moments ago (setup's "Try again").
    pub fn start_now(&self) -> Result<bool, String> {
        *self.last_start.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.ensure_running()
    }

    /// Why the daemon last failed to start or stopped, if it did. Kept after a later start,
    /// so it doesn't flicker away between retries; only shown while the daemon is down.
    pub fn problem(&self) -> Option<String> {
        self.problem
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `hindsight-daemon connect`, in the background; what it did goes to `connect.log`.
    /// Run `hindsight-daemon connect` now and wait for it: what it printed, one line per tool
    /// (also kept in `connect.log`). Setup's tools step shows each line as it comes back. None
    /// in a development build, which has no daemon of its own to point the tools at.
    pub fn connect_now(&self, vsix: Option<PathBuf>) -> Result<Option<String>, String> {
        // A development build borrows the installed daemon, so the hooks point at that and
        // never at `target/debug`; with no app installed there's nothing to connect with.
        let Some(exe) = self
            .exe
            .clone()
            .or_else(|| daemon_installed_elsewhere(self.data_dir.as_deref()))
        else {
            return Ok(None);
        };
        // The extension ships next to the daemon in an install; a development build has
        // none of its own.
        let vsix = vsix
            .filter(|v| v.is_file())
            .or_else(|| Some(exe.parent()?.join("hindsight-vscode.vsix")));
        let mut cmd = Command::new(&exe);
        cmd.arg("connect").stdin(Stdio::null());
        if let Some(vsix) = vsix.filter(|v| v.is_file()) {
            cmd.arg("--vscode-extension").arg(vsix);
        }
        in_background(&mut cmd);
        let out = cmd
            .output()
            .map_err(|e| format!("could not run the daemon: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr);
        if let Some(dir) = &self.data_dir {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(dir.join("connect.log"), format!("{stdout}{stderr}"));
        }
        // A tool that failed still prints its line; only a run that printed nothing failed.
        if stdout.trim().is_empty() && !out.status.success() {
            return Err(stderr.trim().to_string());
        }
        Ok(Some(stdout))
    }

    pub fn connect_tools(&self, vsix: Option<PathBuf>) {
        let (Some(exe), Some(dir)) = (self.exe.clone(), self.data_dir.clone()) else {
            return;
        };
        std::thread::spawn(move || {
            let _ = std::fs::create_dir_all(&dir);
            let Ok(log) = File::create(dir.join("connect.log")) else {
                return;
            };
            let mut cmd = Command::new(&exe);
            cmd.arg("connect");
            if let Some(vsix) = vsix.filter(|v| v.is_file()) {
                cmd.arg("--vscode-extension").arg(vsix);
            }
            let Ok(err) = log.try_clone() else { return };
            cmd.stdin(Stdio::null()).stdout(log).stderr(err);
            in_background(&mut cmd);
            if let Ok(mut child) = cmd.spawn() {
                let _ = child.wait();
            }
        });
    }
}

/// `hindsight-daemon run`, detached, logging to `daemon.log` in the data directory. If it
/// stops while the app runs, why goes into `problem` and the log.
fn spawn_daemon(
    exe: &Path,
    data_dir: &Path,
    problem: Arc<Mutex<Option<String>>>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let log_path = data_dir.join("daemon.log");
    if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let _ = std::fs::rename(&log_path, data_dir.join("daemon.old.log"));
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let mut cmd = Command::new(exe);
    cmd.arg("run")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        // Plain text in the log file, no colour codes.
        .env("NO_COLOR", "1")
        // The daemon outlives the app, so it must not keep the app's working directory: an
        // AppImage's can be inside its mount at `/tmp/.mount_*`, which goes away when the app
        // quits, and a daemon still working from there gets stuck. On Windows it would keep
        // the install folder in use, so it couldn't be removed.
        .current_dir(data_dir);
    in_background(&mut cmd);
    let mut child = cmd.spawn()?;
    // Collect its exit status if it stops while the app runs (it keeps running after the
    // app quits), and say why: a daemon that can't start prints nothing itself.
    std::thread::spawn(move || {
        let Ok(status) = child.wait() else { return };
        let why = exit_reason(status.code());
        let mut log = log;
        let _ = std::io::Write::write_all(
            &mut log,
            format!(
                "hindsight-desktop: {why}
"
            )
            .as_bytes(),
        );
        *problem.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
    });
    Ok(())
}

/// Why a daemon that stopped stopped, in words.
fn exit_reason(code: Option<i32>) -> String {
    // Windows reports a process that couldn't load as an NTSTATUS exit code.
    match code.map(|c| c as u32) {
        Some(0xC000_0135) => {
            "The tracker couldn't start: a file it needs is missing from Windows.".into()
        }
        Some(0xC000_007B) | Some(0xC000_0142) => {
            "The tracker couldn't start: Windows couldn't load it.".into()
        }
        Some(0xC000_0005) => "The tracker crashed.".into(),
        // `watchdog::EXIT_STUCK` in the daemon.
        Some(75) => "The tracker got stuck and stopped itself; Hindsight starts it again.".into(),
        Some(0) => "The tracker stopped.".into(),
        Some(c) => format!("The tracker stopped with code {c:#x}."),
        None => "The tracker was stopped.".into(),
    }
}

/// No console window, and out of the app's process group so nothing meant for the app
/// (Ctrl+C in a terminal, the app quitting) reaches the daemon.
#[cfg(windows)]
fn in_background(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

#[cfg(unix)]
fn in_background(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(any(windows, unix)))]
fn in_background(_cmd: &mut Command) {}

// ---- start at login -------------------------------------------------------------------------

/// Remembers whether the user turned "Start at login" off, so the app doesn't turn it back on.
fn login_pref(data_dir: &Path) -> PathBuf {
    data_dir.join("start-at-login")
}

pub fn login_disabled_by_user(data_dir: &Path) -> bool {
    std::fs::read_to_string(login_pref(data_dir)).is_ok_and(|s| s.trim() == "off")
}

pub fn remember_login_choice(data_dir: &Path, on: bool) {
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(login_pref(data_dir), if on { "on" } else { "off" });
}

/// Whether the app is registered to start at login at all, even if switched off in Task
/// Manager's Startup tab. Enabling resets that switch, so the app only registers itself
/// when it isn't: after installing, or after an upgrade that uninstalled the old version.
#[cfg(windows)]
pub fn login_registered(name: &str, _enabled: impl FnOnce() -> bool) -> bool {
    windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Run")
        .and_then(|key| key.get_string(name))
        .is_ok()
}

/// macOS and Linux register a file (a LaunchAgent, an autostart entry), which turning it off
/// in system settings leaves in place.
#[cfg(not(windows))]
pub fn login_registered(_name: &str, enabled: impl FnOnce() -> bool) -> bool {
    enabled()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_that_cannot_load_says_so() {
        // STATUS_DLL_NOT_FOUND, as a daemon missing VCRUNTIME140.dll exits.
        assert!(exit_reason(Some(0xC000_0135_u32 as i32)).contains("file it needs is missing"));
        assert_eq!(exit_reason(Some(0)), "The tracker stopped.");
        assert_eq!(exit_reason(Some(3)), "The tracker stopped with code 0x3.");
        assert_eq!(exit_reason(None), "The tracker was stopped.");
    }

    #[test]
    fn a_daemon_that_stopped_answering_is_not_started_twice() {
        use std::io::{Error, ErrorKind};
        assert_eq!(classify_connect(Ok(())), PortState::Listening);
        assert_eq!(
            classify_connect(Err(Error::from(ErrorKind::ConnectionRefused))),
            PortState::Free
        );
        let timed_out = classify_connect(Err(Error::from(ErrorKind::TimedOut)));
        if cfg!(unix) {
            assert_eq!(timed_out, PortState::Stuck);
        } else {
            assert_eq!(timed_out, PortState::Free);
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hindsight-supervisor-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stable_copy_is_made_kept_and_replaced_by_a_new_version() {
        let dir = temp_dir("copy");
        let bundled = dir.join("mount").join(EXE);
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(&bundled, b"v1").unwrap();
        let bin = dir.join("data").join("bin");

        let path = stable_copy(&bundled, &bin).unwrap();
        assert_eq!(path, bin.join(EXE));
        assert_eq!(std::fs::read(&path).unwrap(), b"v1");

        // The same version: left alone.
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        stable_copy(&bundled, &bin).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );

        std::fs::write(&bundled, b"v2").unwrap();
        stable_copy(&bundled, &bin).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"v2");
        assert!(!bin.join(format!("{EXE}.new")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stable_copy_stays_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("exec");
        let bundled = dir.join(EXE);
        std::fs::write(&bundled, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bundled, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = stable_copy(&bundled, &dir.join("bin")).unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o111,
            0o111
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

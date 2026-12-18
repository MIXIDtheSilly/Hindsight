//! Presence: turns "you are looking at the agent" into `UserActive` / `FocusLost` events.
//!
//! Hooks only fire when Claude Code does something, so reading the agent's output or
//! reviewing what it wrote leaves no trace. Every [`SAMPLE_SECS`] seconds we ask the OS two
//! things:
//!
//! 1. Which app owns the focused window, and is it an *agent app* (a terminal, an editor or
//!    the Claude, OpenCode or Codex app; see [`DEFAULT_AGENT_APPS`])? A minimized app is
//!    never the focused one.
//! 2. How long ago the last keyboard or mouse input was.
//!
//! Input while an agent app is focused is recorded as `UserActive`, at most every
//! [`RECORD_EVERY_SECS`] seconds. When the agent app stops being focused we record
//! `FocusLost`, which closes the attention window right there, unless you're back within
//! a few seconds (see `hindsight_core::attention::GLANCE_SECS`). Input in other apps is
//! ignored. Hindsight's own app (Byte) counts as an agent app: answering Byte isn't
//! leaving.
//!
//! Each event says which agent app it was (`VS Code`, `Zed`, `Terminal`...), so the
//! dashboard can say where the time went.
//!
//! **Privacy:** the app's name is compared against the list and thrown away. Only the
//! yes/no answer, the app's name as the dashboard shows it (one of a fixed list, see
//! `hindsight_core::app`, and only for agent apps) and the time since the last input are
//! used. Which keys, which window and what is on screen never leave the OS, and the name of
//! any other app is never stored.
//!
//! It can't be turned off: without it nobody's prompts count (see
//! `hindsight_core::attention`). `HINDSIGHT_AGENT_APPS` (comma separated executable or app
//! names) replaces the default list.
//!
//! Windows and macOS answer both questions. On Linux it depends on the desktop (see
//! `presence/linux/mod.rs`); where the focused app can't be known, any input counts, and
//! where the idle time can't be known, nothing is recorded. Other systems record nothing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use hindsight_core::{app, Event, EventKind, Source};

use crate::api::PROJECT_LOOKBACK_MIN;
use crate::db::Db;

/// How often focus and the idle timer are read.
pub const SAMPLE_SECS: u64 = 5;

/// While you keep working in the agent app, write at most one `UserActive` per this many
/// seconds (the newest input wins). Well under the attention window, so it never gaps:
/// with sampling every [`SAMPLE_SECS`], two writes are at most 20s apart.
const RECORD_EVERY_SECS: i64 = 15;

/// Input older than this at sample time happened while the daemon was not running, so it
/// is not recorded.
const FRESH_SECS: u64 = SAMPLE_SECS + 15;

/// Apps that host an agent, matched case-insensitively against the executable name
/// (without `.exe`) or the app's display name.
pub const DEFAULT_AGENT_APPS: &[&str] = &[
    // Claude, and the OpenCode and Codex desktop apps (their terminal UIs run in a
    // terminal, below)
    "claude",
    "opencode",
    "codex",
    // T3 Code, which runs those agents here or on another computer
    "t3 code",
    "t3 code (beta)",
    "t3 code (nightly)",
    "t3code",
    // Editors
    "code",
    "code - insiders",
    "visual studio code",
    "vscodium",
    "codium",
    "cursor",
    "antigravity ide",
    "antigravity-ide",
    "antigravity",
    "windsurf",
    "zed",
    "sublime_text",
    "sublime text",
    "idea",
    "idea64",
    "pycharm",
    "pycharm64",
    "webstorm",
    "webstorm64",
    "rustrover",
    "rustrover64",
    "goland",
    "goland64",
    "clion",
    "clion64",
    "zed-editor",
    // JetBrains IDEs on Linux run as `java`; their window class names the IDE.
    "jetbrains-idea",
    "jetbrains-idea-ce",
    "jetbrains-pycharm",
    "jetbrains-pycharm-ce",
    "jetbrains-webstorm",
    "jetbrains-rustrover",
    "jetbrains-goland",
    "jetbrains-clion",
    // Terminals
    "windowsterminal",
    "openconsole",
    "conhost",
    "cmd",
    "powershell",
    "pwsh",
    "mintty",
    "wezterm",
    "wezterm-gui",
    "alacritty",
    "kitty",
    "hyper",
    "tabby",
    "warp",
    "ghostty",
    "terminal",
    "iterm2",
    // Linux terminals. Reverse-DNS app ids (`org.gnome.Ptyxis`) match by their last part.
    "gnome-terminal",
    "gnome-terminal-server",
    "ptyxis",
    "kgx",
    "console",
    "konsole",
    "yakuake",
    "xfce4-terminal",
    "mate-terminal",
    "lxterminal",
    "qterminal",
    "tilix",
    "terminator",
    "terminology",
    "guake",
    "xterm",
    "uxterm",
    "urxvt",
    "foot",
    "footclient",
    "st",
    "st-256color",
];

/// Hindsight's own app: Byte's popup and the dashboard window. Answering Byte isn't leaving
/// your work, so input there counts like input in an agent app, which isn't named (it's not
/// an app you work in). Always on, whatever `HINDSIGHT_AGENT_APPS` says. On Linux its app
/// id is `org.hackclub.hindsight`, which matches by its last part.
const OWN_APP: &[&str] = &["hindsight", "hindsight-desktop"];

fn normalize(name: &str) -> String {
    let name = name.trim().to_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    name.strip_suffix(".desktop").unwrap_or(name).to_string()
}

/// The agent app list: `HINDSIGHT_AGENT_APPS` if set, otherwise [`DEFAULT_AGENT_APPS`].
pub fn agent_apps() -> Vec<String> {
    parse_agent_apps(std::env::var("HINDSIGHT_AGENT_APPS").ok().as_deref())
}

fn parse_agent_apps(var: Option<&str>) -> Vec<String> {
    let custom: Vec<String> = var
        .unwrap_or_default()
        .split(',')
        .map(normalize)
        .filter(|s| !s.is_empty())
        .collect();
    if custom.is_empty() {
        DEFAULT_AGENT_APPS.iter().map(|s| s.to_string()).collect()
    } else {
        custom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// An agent app owns the focused window, named as the dashboard shows it when it's one
    /// Hindsight knows (an app added through `HINDSIGHT_AGENT_APPS` may not be).
    Agent(Option<&'static str>),
    /// Some other app is focused, or nothing is (locked screen, all minimized).
    Other,
    /// This platform can't tell. Any input counts, as before focus tracking existed.
    Unknown,
}

/// What the OS reports about the focused window, before it is compared with the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Window {
    /// A window is focused. These are the names its app goes by: executable, display name,
    /// window class, app id... Any of them may be empty.
    App(Vec<String>),
    /// Nothing is focused: the screen is locked or everything is minimized.
    Nothing,
    /// This platform or desktop can't tell.
    #[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
    Unknown,
}

/// Whether the focused window belongs to one of `apps`, given the names its app goes by.
/// A reverse-DNS name (`org.gnome.Ptyxis`) also matches by its last part.
fn classify<S: AsRef<str>>(names: &[S], apps: &[String]) -> Focus {
    let any_of = |list: &[&str]| {
        names.iter().any(|name| {
            let name = normalize(name.as_ref());
            let last = name.rsplit('.').next().unwrap_or_default();
            !name.is_empty() && list.iter().any(|a| *a == name || *a == last)
        })
    };
    let apps: Vec<&str> = apps.iter().map(String::as_str).collect();
    if any_of(&apps) {
        Focus::Agent(app::from_names(names))
    } else if any_of(OWN_APP) {
        Focus::Agent(None)
    } else {
        Focus::Other
    }
}

fn focus_of(window: Window, apps: &[String]) -> Focus {
    match window {
        Window::App(names) => classify(&names, apps),
        Window::Nothing => Focus::Other,
        Window::Unknown => Focus::Unknown,
    }
}

#[cfg(windows)]
mod os {
    use super::Window;
    use std::time::Duration;

    pub struct Probe;

    impl Probe {
        pub async fn new() -> Self {
            Probe
        }

        pub async fn window(&mut self) -> Window {
            match active_win_pos_rs::get_active_window() {
                Ok(w) => {
                    let exe = w
                        .process_path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    Window::App(vec![exe, w.app_name])
                }
                // No foreground window: the screen is locked or everything is minimized.
                Err(()) => Window::Nothing,
            }
        }

        pub async fn idle(&mut self) -> Option<Duration> {
            let idle = user_idle::UserIdle::get_time().ok()?;
            Some(Duration::from_millis(
                u64::try_from(idle.as_milliseconds()).ok()?,
            ))
        }
    }
}

// macOS reads the window server's list itself: see `presence/macos.rs` for why.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod front;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as os;

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
use linux as os;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod os {
    use super::Window;
    use std::time::Duration;

    pub struct Probe;

    impl Probe {
        pub async fn new() -> Self {
            Probe
        }

        pub async fn window(&mut self) -> Window {
            Window::Unknown
        }

        pub async fn idle(&mut self) -> Option<Duration> {
            None
        }
    }
}

/// When the user last gave input, if it is newer than `seen` and recent enough.
fn new_input(
    now: DateTime<Utc>,
    idle: Duration,
    seen: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if idle > Duration::from_secs(FRESH_SECS) {
        return None;
    }
    let last_input = now - chrono::Duration::from_std(idle).ok()?;
    match seen {
        Some(prev) if last_input <= prev => None,
        _ => Some(last_input),
    }
}

/// A held-back input is written within [`RECORD_EVERY_SECS`] and a sample of happening. One
/// older than this was held across a stretch with no samples: the computer slept (or the OS
/// stopped answering) right after it. Written on waking, its id would be minted hours after
/// its time, which is what backdated activity looks like, so it's dropped instead: at most
/// [`RECORD_EVERY_SECS`] of input, from just before the stretch.
const STALE_PENDING_SECS: i64 = 60;

/// An event to write: when, what, and in which agent app.
type Sampled = (DateTime<Utc>, EventKind, Option<&'static str>);

/// Turns a stream of (time, idle, focus) samples into events.
#[derive(Debug, Default)]
struct Sampler {
    /// Newest input already looked at, whether recorded, pending or ignored.
    seen: Option<DateTime<Utc>>,
    /// Newest input in the agent app that hasn't been written yet, and that app.
    pending: Option<(DateTime<Utc>, Option<&'static str>)>,
    last_recorded: Option<DateTime<Utc>>,
    focus: Option<Focus>,
    /// Focus just came back to the agent app: write the next input right away.
    returned: bool,
}

impl Sampler {
    fn step(&mut self, now: DateTime<Utc>, idle: Option<Duration>, focus: Focus) -> Vec<Sampled> {
        let mut out = Vec::new();
        if self
            .pending
            .is_some_and(|(t, _)| (now - t).num_seconds() > STALE_PENDING_SECS)
        {
            self.pending = None;
        }
        let input = idle.and_then(|idle| new_input(now, idle, self.seen));
        if input.is_some() {
            self.seen = input;
        }
        let previous = self.focus.replace(focus);

        match focus {
            Focus::Other => {
                if let Some(Focus::Agent(app)) = previous {
                    // Keep the last input from the agent app, then close the window.
                    if let Some((t, in_app)) = self.pending.take() {
                        out.push((t, EventKind::UserActive, in_app));
                        self.last_recorded = Some(t);
                    }
                    out.push((now, EventKind::FocusLost, app));
                }
                // Input in another app (including the click that switched to it) is ignored.
                self.pending = None;
            }
            Focus::Agent(_) | Focus::Unknown => {
                let app = match focus {
                    Focus::Agent(app) => app,
                    _ => None,
                };
                if previous == Some(Focus::Other) {
                    self.returned = true;
                }
                if let Some(t) = input {
                    self.pending = Some((t, app));
                }
                if let Some((t, in_app)) = self.pending {
                    let due = self.returned
                        || self
                            .last_recorded
                            .is_none_or(|l| (now - l).num_seconds() >= RECORD_EVERY_SECS);
                    if due {
                        out.push((t, EventKind::UserActive, in_app));
                        self.last_recorded = Some(t);
                        self.pending = None;
                        self.returned = false;
                    }
                }
            }
        }
        out
    }
}

/// Store the sampler's events, tagged with the project of recent work.
fn write(db: &Db, now: DateTime<Utc>, events: &[Sampled]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let project = db.recent_project(now - chrono::Duration::minutes(PROJECT_LOOKBACK_MIN))?;
    for &(at, kind, app) in events {
        let mut e = Event::new(at, Source::Daemon, kind).with_project(project.clone());
        e.meta.app = app.map(str::to_string);
        db.insert_event(&e)?;
    }
    Ok(())
}

/// Checks of [`watch_for_stalls`], 30s apart, without a sample before presence counts as
/// stuck: two minutes.
const STALL_CHECKS: u32 = 4;

/// Samples taken, for [`watch_for_stalls`]. A count, not a time, so waking from sleep
/// doesn't look like a stall.
static SAMPLES: AtomicU64 = AtomicU64::new(0);

/// Start presence on a thread of its own. Asking the OS what's focused and how long since
/// the last input can block (an X server, a D-Bus service or a compositor socket that stops
/// answering), and the daemon's runtime has one thread: on it, one stuck call would stop
/// the local API too, so the app would think the daemon was gone. Here it only stops
/// presence, which [`watch_for_stalls`] reports in the log.
///
/// Call from inside the daemon's runtime (the watch runs there).
pub fn spawn(db: Db) {
    let started = std::thread::Builder::new()
        .name("presence".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(run_loop(db)),
                Err(e) => tracing::warn!(error = %e, "presence: can't start its runtime"),
            }
        });
    match started {
        Ok(_) => {
            tokio::spawn(watch_for_stalls());
        }
        Err(e) => tracing::warn!(error = %e, "presence: can't start its thread"),
    }
}

/// Logs once when presence stops sampling, and again when it's back.
async fn watch_for_stalls() {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    let mut last = SAMPLES.load(Ordering::Relaxed);
    let mut still = 0;
    loop {
        tick.tick().await;
        let samples = SAMPLES.load(Ordering::Relaxed);
        if samples != last {
            if still >= STALL_CHECKS {
                tracing::info!("presence: answering again");
            }
            (last, still) = (samples, 0);
            continue;
        }
        still += 1;
        if still == STALL_CHECKS {
            tracing::warn!(
                "presence: stuck waiting for the OS to say what's focused or how long since \
                 the last input; nothing is recorded until it answers"
            );
        }
    }
}

async fn run_loop(db: Db) {
    let apps = agent_apps();
    tracing::info!(
        apps = apps.join(","),
        "presence: counting input only while one of these apps is focused"
    );
    let mut tick = tokio::time::interval(Duration::from_secs(SAMPLE_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sampler = Sampler::default();
    let mut probe = os::Probe::new().await;
    loop {
        tick.tick().await;
        // `now` is read right after the idle time, so `now - idle` is when the input was.
        let idle = probe.idle().await;
        let now = Utc::now();
        let focus = focus_of(probe.window().await, &apps);
        let events = sampler.step(now, idle, focus);
        if let Err(e) = write(&db, now, &events) {
            tracing::warn!(error = %e, "recording presence failed");
        }
        SAMPLES.fetch_add(1, Ordering::Relaxed);
    }
}

/// `hindsight-daemon presence`: print what the OS reports every second, recording nothing.
/// Unlike the daemon, this shows the app's names, so you can see why it does or doesn't
/// count; they only go to your terminal.
pub async fn check() -> Result<()> {
    let apps = agent_apps();
    let mut probe = os::Probe::new().await;
    println!("Watching focus and input every second; Ctrl+C stops.");
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick.tick().await;
        let idle = match probe.idle().await {
            Some(d) => format!("{:.1}s", d.as_secs_f64()),
            None => "unknown".into(),
        };
        let window = probe.window().await;
        let seen = match &window {
            Window::App(names) => names.join(" / "),
            Window::Nothing => "nothing focused".into(),
            Window::Unknown => "unknown".into(),
        };
        let verdict = match focus_of(window, &apps) {
            Focus::Agent(Some(app)) => format!("agent app ({app}): input counts"),
            Focus::Agent(None) => "agent app: input counts".into(),
            Focus::Other => "other app: input ignored".into(),
            Focus::Unknown => "can't tell: any input counts".into(),
        };
        println!("idle {idle:>8}  |  {verdict}  |  {seen}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use Focus::{Other, Unknown};

    const VS: Option<&str> = Some("VS Code");
    /// VS Code is focused.
    const AGENT: Focus = Focus::Agent(VS);
    const UA: EventKind = EventKind::UserActive;
    const FL: EventKind = EventKind::FocusLost;

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }

    fn secs(s: u64) -> Option<Duration> {
        Some(Duration::from_secs(s))
    }

    #[test]
    fn recent_input_is_stamped_when_it_happened() {
        assert_eq!(
            new_input(ts(1000), Duration::from_secs(4), None),
            Some(ts(996))
        );
    }

    #[test]
    fn a_long_idle_period_records_nothing() {
        assert_eq!(new_input(ts(1000), Duration::from_secs(600), None), None);
    }

    #[test]
    fn input_in_the_agent_app_is_recorded() {
        let mut s = Sampler::default();
        assert_eq!(s.step(ts(1000), secs(2), AGENT), [(ts(998), UA, VS)]);
    }

    #[test]
    fn input_in_other_apps_is_ignored() {
        let mut s = Sampler::default();
        assert!(s.step(ts(1000), secs(1), Other).is_empty());
        assert!(s.step(ts(1005), secs(1), Other).is_empty());
    }

    #[test]
    fn continuous_input_is_written_every_fifteen_seconds_newest_first() {
        let mut s = Sampler::default();
        let mut out = Vec::new();
        for t in (1000..=1035).step_by(5) {
            out.extend(s.step(ts(t), secs(1), AGENT));
        }
        // First input right away, then the newest input once 15s have passed, twice.
        assert_eq!(
            out,
            [(ts(999), UA, VS), (ts(1014), UA, VS), (ts(1029), UA, VS)]
        );
    }

    #[test]
    fn a_held_back_input_is_written_once_its_turn_comes() {
        let mut s = Sampler::default();
        assert_eq!(s.step(ts(1000), secs(0), AGENT).len(), 1);
        assert!(s.step(ts(1005), secs(0), AGENT).is_empty()); // input at 1005, held back
        assert!(s.step(ts(1010), secs(5), AGENT).is_empty()); // no new input
        assert_eq!(s.step(ts(1015), secs(10), AGENT), [(ts(1005), UA, VS)]);
    }

    #[test]
    fn input_held_back_across_a_sleep_is_dropped() {
        let mut s = Sampler::default();
        assert_eq!(s.step(ts(1000), secs(0), Unknown).len(), 1);
        // Input at 1005, held back. Then the computer sleeps for ten hours and wakes with no
        // new input: the held input would be dated ten hours before it was written.
        assert!(s.step(ts(1005), secs(0), Unknown).is_empty());
        assert!(s.step(ts(37_000), secs(3600), Unknown).is_empty());
        // Nor is it flushed by switching away after waking.
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), AGENT);
        s.step(ts(1005), secs(0), AGENT);
        assert_eq!(
            s.step(ts(37_000), secs(3600), Other),
            [(ts(37_000), FL, VS)]
        );
        // Input after waking is recorded as usual.
        assert_eq!(s.step(ts(37_005), secs(1), AGENT), [(ts(37_004), UA, VS)]);
    }

    #[test]
    fn switching_away_flushes_the_last_input_and_marks_focus_lost() {
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), AGENT);
        s.step(ts(1005), secs(1), AGENT); // 1004, held back
        assert_eq!(
            s.step(ts(1010), secs(1), Other),
            [(ts(1004), UA, VS), (ts(1010), FL, VS)]
        );
        // Still away: nothing more.
        assert!(s.step(ts(1015), secs(1), Other).is_empty());
    }

    #[test]
    fn minimizing_with_no_input_still_marks_focus_lost() {
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), AGENT);
        assert_eq!(s.step(ts(1005), secs(60), Other), [(ts(1005), FL, VS)]);
    }

    #[test]
    fn held_back_input_keeps_the_app_it_happened_in() {
        let zed = Focus::Agent(Some("Zed"));
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), AGENT);
        s.step(ts(1005), secs(1), AGENT); // 1004 in VS Code, held back
        s.step(ts(1010), secs(30), zed); // switched to Zed, no new input
        assert_eq!(s.step(ts(1015), secs(30), zed), [(ts(1004), UA, VS)]);
        assert_eq!(
            s.step(ts(1020), secs(1), Other),
            [(ts(1020), FL, Some("Zed"))]
        );
    }

    #[test]
    fn coming_back_records_the_first_input_immediately() {
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), AGENT);
        s.step(ts(1005), secs(0), Other);
        assert_eq!(s.step(ts(1010), secs(1), AGENT), [(ts(1009), UA, VS)]);
    }

    #[test]
    fn unknown_focus_counts_any_input() {
        let mut s = Sampler::default();
        assert_eq!(s.step(ts(1000), secs(1), Unknown), [(ts(999), UA, None)]);
        // No FocusLost ever comes from an unknown platform.
        assert!(s.step(ts(1005), secs(100), Unknown).is_empty());
    }

    /// An agent app, named as the dashboard shows it.
    fn agent(app: &'static str) -> Focus {
        Focus::Agent(Some(app))
    }

    #[test]
    fn agent_apps_are_matched_by_exe_or_display_name() {
        let apps = parse_agent_apps(None);
        assert_eq!(classify(&["Code", "Visual Studio Code"], &apps), AGENT);
        assert_eq!(classify(&["WindowsTerminal", ""], &apps), agent("Terminal"));
        assert_eq!(classify(&["Electron", "iTerm2"], &apps), agent("Terminal"));
        assert_eq!(classify(&["chrome", "Google Chrome"], &apps), Other);
        assert_eq!(classify(&["", ""], &apps), Other);
        assert_eq!(classify::<&str>(&[], &apps), Other);
    }

    #[test]
    fn linux_app_ids_and_window_classes_match() {
        let apps = parse_agent_apps(None);
        // Wayland app ids and GNOME's desktop file ids are reverse-DNS.
        assert_eq!(classify(&["org.gnome.Ptyxis"], &apps), agent("Terminal"));
        assert_eq!(
            classify(&["org.kde.konsole.desktop"], &apps),
            agent("Terminal")
        );
        assert_eq!(
            classify(&["com.mitchellh.ghostty"], &apps),
            agent("Terminal")
        );
        assert_eq!(classify(&["code.desktop"], &apps), AGENT);
        // JetBrains runs as java; the window class names the IDE.
        assert_eq!(
            classify(&["java", "jetbrains-rustrover"], &apps),
            agent("RustRover")
        );
        assert_eq!(classify(&["firefox", "org.mozilla.firefox"], &apps), Other);
        // A trailing dot leaves an empty last part, which matches nothing.
        assert_eq!(classify(&["code."], &apps), Other);
    }

    #[test]
    fn what_the_os_reports_becomes_a_focus() {
        let apps = parse_agent_apps(None);
        assert_eq!(
            focus_of(Window::App(vec!["kitty".into()]), &apps),
            agent("Terminal")
        );
        assert_eq!(focus_of(Window::App(vec!["slack".into()]), &apps), Other);
        assert_eq!(focus_of(Window::Nothing, &apps), Other);
        assert_eq!(focus_of(Window::Unknown, &apps), Unknown);
    }

    #[test]
    fn every_default_agent_app_has_a_name_to_show() {
        for name in DEFAULT_AGENT_APPS {
            assert!(app::from_name(name).is_some(), "{name}");
        }
        assert_eq!(
            classify(&["Codex", "Codex"], &parse_agent_apps(None)),
            Focus::Agent(Some("Codex"))
        );
    }

    #[test]
    fn answering_byte_is_not_leaving() {
        let apps = parse_agent_apps(None);
        assert_eq!(
            classify(&["Hindsight", "Hindsight"], &apps),
            Focus::Agent(None)
        );
        assert_eq!(
            classify(&["hindsight-desktop", ""], &apps),
            Focus::Agent(None)
        );
        assert_eq!(
            classify(&["org.hackclub.hindsight"], &apps),
            Focus::Agent(None)
        );
        // Even with a custom list.
        let custom = parse_agent_apps(Some("foo"));
        assert_eq!(classify(&["Hindsight", ""], &custom), Focus::Agent(None));
    }

    #[test]
    fn the_agent_app_list_can_be_replaced() {
        let apps = parse_agent_apps(Some(" Foo.exe , bar,, "));
        assert_eq!(apps, ["foo", "bar"]);
        assert_eq!(classify(&["code", ""], &apps), Other);
        // An app Hindsight doesn't know counts, but isn't named.
        assert_eq!(classify(&["FOO", ""], &apps), Focus::Agent(None));
        assert_eq!(parse_agent_apps(Some("  ")), parse_agent_apps(None));
    }

    #[test]
    fn presence_takes_the_project_of_recent_work_and_does_not_extend_it() {
        let db = Db::open_in_memory().unwrap();
        let now = Utc::now();
        let mut work = Event::new(
            now - chrono::Duration::minutes(40),
            Source::ClaudeCode,
            EventKind::PromptSubmitted,
        );
        work.project = Some("old".into());
        db.insert_event(&work).unwrap();

        // 40 minutes after the last real project event, presence has no project to claim,
        // and its own events must not keep "old" alive afterwards.
        let at = now - chrono::Duration::seconds(1);
        write(&db, now, &[(at, UA, VS)]).unwrap();
        let evs = db.events_since(now - chrono::Duration::minutes(1)).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].kind, UA);
        assert_eq!(evs[0].project, None);
        assert_eq!(evs[0].meta.app.as_deref(), VS);

        // Within the lookback it inherits the project.
        let db = Db::open_in_memory().unwrap();
        work.ts = now - chrono::Duration::minutes(5);
        work.id = uuid::Uuid::now_v7();
        db.insert_event(&work).unwrap();
        write(&db, now, &[(at, UA, VS)]).unwrap();
        let evs = db.events_since(now - chrono::Duration::minutes(1)).unwrap();
        assert_eq!(evs[0].project.as_deref(), Some("old"));
    }
}

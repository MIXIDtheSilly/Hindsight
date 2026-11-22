//! Presence: turns "you are looking at the agent" into `UserActive` / `FocusLost` events.
//!
//! Hooks only fire when Claude Code does something, so reading the agent's output or
//! reviewing what it wrote leaves no trace. Every [`SAMPLE_SECS`] seconds we ask the OS two
//! things:
//!
//! 1. Which app owns the focused window, and is it an *agent app* (a terminal, an editor or
//!    Claude or the OpenCode app itself; see [`DEFAULT_AGENT_APPS`])? A minimized app is
//!    never the focused one.
//! 2. How long ago the last keyboard or mouse input was.
//!
//! Input while an agent app is focused is recorded as `UserActive`, at most every
//! [`RECORD_EVERY_SECS`] seconds. When the agent app stops being focused we record
//! `FocusLost`, which closes the attention window right there. Input in other apps is
//! ignored.
//!
//! **Privacy:** the app's name is compared against the list and thrown away. Only the
//! yes/no answer and the time since the last input are used. Which keys, which window and
//! what is on screen never leave the OS, and the app name is never stored.
//!
//! Set `HINDSIGHT_PRESENCE=off` to disable it. `HINDSIGHT_AGENT_APPS` (comma separated
//! executable or app names) replaces the default list.
//!
//! Windows and macOS answer both questions. On Linux it depends on the desktop (see
//! `presence/linux/mod.rs`); where the focused app can't be known, any input counts, and
//! where the idle time can't be known, nothing is recorded. Other systems record nothing.

use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use hindsight_core::{Event, EventKind, Source};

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
    // Claude, and the OpenCode desktop app (its terminal UI runs in a terminal, below)
    "claude",
    "opencode",
    // Editors
    "code",
    "code - insiders",
    "visual studio code",
    "vscodium",
    "codium",
    "cursor",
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

pub fn enabled() -> bool {
    !matches!(
        std::env::var("HINDSIGHT_PRESENCE").as_deref(),
        Ok("off" | "0" | "false")
    )
}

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
    /// An agent app owns the focused window.
    Agent,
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
    let matches = |name: &S| {
        let name = normalize(name.as_ref());
        let last = name.rsplit('.').next().unwrap_or_default();
        !name.is_empty() && apps.iter().any(|a| *a == name || *a == last)
    };
    if names.iter().any(matches) {
        Focus::Agent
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

#[cfg(any(windows, target_os = "macos"))]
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

/// Turns a stream of (time, idle, focus) samples into events.
#[derive(Debug, Default)]
struct Sampler {
    /// Newest input already looked at, whether recorded, pending or ignored.
    seen: Option<DateTime<Utc>>,
    /// Newest input in the agent app that hasn't been written yet.
    pending: Option<DateTime<Utc>>,
    last_recorded: Option<DateTime<Utc>>,
    focus: Option<Focus>,
    /// Focus just came back to the agent app: write the next input right away.
    returned: bool,
}

impl Sampler {
    fn step(
        &mut self,
        now: DateTime<Utc>,
        idle: Option<Duration>,
        focus: Focus,
    ) -> Vec<(DateTime<Utc>, EventKind)> {
        let mut out = Vec::new();
        let input = idle.and_then(|idle| new_input(now, idle, self.seen));
        if input.is_some() {
            self.seen = input;
        }
        let previous = self.focus.replace(focus);

        match focus {
            Focus::Other => {
                if previous == Some(Focus::Agent) {
                    // Keep the last input from the agent app, then close the window.
                    if let Some(t) = self.pending.take() {
                        out.push((t, EventKind::UserActive));
                        self.last_recorded = Some(t);
                    }
                    out.push((now, EventKind::FocusLost));
                }
                // Input in another app (including the click that switched to it) is ignored.
                self.pending = None;
            }
            Focus::Agent | Focus::Unknown => {
                if previous == Some(Focus::Other) {
                    self.returned = true;
                }
                if input.is_some() {
                    self.pending = input;
                }
                if let Some(t) = self.pending {
                    let due = self.returned
                        || self
                            .last_recorded
                            .is_none_or(|l| (now - l).num_seconds() >= RECORD_EVERY_SECS);
                    if due {
                        out.push((t, EventKind::UserActive));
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
fn write(db: &Db, now: DateTime<Utc>, events: &[(DateTime<Utc>, EventKind)]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let project = db.recent_project(now - chrono::Duration::minutes(PROJECT_LOOKBACK_MIN))?;
    for &(at, kind) in events {
        db.insert_event(&Event::new(at, Source::Daemon, kind).with_project(project.clone()))?;
    }
    Ok(())
}

pub async fn run_loop(db: Db) {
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
            Focus::Agent => "agent app: input counts",
            Focus::Other => "other app: input ignored",
            Focus::Unknown => "can't tell: any input counts",
        };
        println!("idle {idle:>8}  |  {verdict}  |  {seen}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use EventKind::{FocusLost, UserActive};
    use Focus::{Agent, Other, Unknown};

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
        assert_eq!(s.step(ts(1000), secs(2), Agent), [(ts(998), UserActive)]);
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
            out.extend(s.step(ts(t), secs(1), Agent));
        }
        // First input right away, then the newest input once 15s have passed, twice.
        assert_eq!(
            out,
            [
                (ts(999), UserActive),
                (ts(1014), UserActive),
                (ts(1029), UserActive)
            ]
        );
    }

    #[test]
    fn a_held_back_input_is_written_once_its_turn_comes() {
        let mut s = Sampler::default();
        assert_eq!(s.step(ts(1000), secs(0), Agent).len(), 1);
        assert!(s.step(ts(1005), secs(0), Agent).is_empty()); // input at 1005, held back
        assert!(s.step(ts(1010), secs(5), Agent).is_empty()); // no new input
        assert_eq!(s.step(ts(1015), secs(10), Agent), [(ts(1005), UserActive)]);
    }

    #[test]
    fn switching_away_flushes_the_last_input_and_marks_focus_lost() {
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), Agent);
        s.step(ts(1005), secs(1), Agent); // 1004, held back
        assert_eq!(
            s.step(ts(1010), secs(1), Other),
            [(ts(1004), UserActive), (ts(1010), FocusLost)]
        );
        // Still away: nothing more.
        assert!(s.step(ts(1015), secs(1), Other).is_empty());
    }

    #[test]
    fn minimizing_with_no_input_still_marks_focus_lost() {
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), Agent);
        assert_eq!(s.step(ts(1005), secs(60), Other), [(ts(1005), FocusLost)]);
    }

    #[test]
    fn coming_back_records_the_first_input_immediately() {
        let mut s = Sampler::default();
        s.step(ts(1000), secs(0), Agent);
        s.step(ts(1005), secs(0), Other);
        assert_eq!(s.step(ts(1010), secs(1), Agent), [(ts(1009), UserActive)]);
    }

    #[test]
    fn unknown_focus_counts_any_input() {
        let mut s = Sampler::default();
        assert_eq!(s.step(ts(1000), secs(1), Unknown), [(ts(999), UserActive)]);
        // No FocusLost ever comes from an unknown platform.
        assert!(s.step(ts(1005), secs(100), Unknown).is_empty());
    }

    #[test]
    fn agent_apps_are_matched_by_exe_or_display_name() {
        let apps = parse_agent_apps(None);
        assert_eq!(classify(&["Code", "Visual Studio Code"], &apps), Agent);
        assert_eq!(classify(&["WindowsTerminal", ""], &apps), Agent);
        assert_eq!(classify(&["Electron", "iTerm2"], &apps), Agent);
        assert_eq!(classify(&["chrome", "Google Chrome"], &apps), Other);
        assert_eq!(classify(&["", ""], &apps), Other);
        assert_eq!(classify::<&str>(&[], &apps), Other);
    }

    #[test]
    fn linux_app_ids_and_window_classes_match() {
        let apps = parse_agent_apps(None);
        // Wayland app ids and GNOME's desktop file ids are reverse-DNS.
        assert_eq!(classify(&["org.gnome.Ptyxis"], &apps), Agent);
        assert_eq!(classify(&["org.kde.konsole.desktop"], &apps), Agent);
        assert_eq!(classify(&["com.mitchellh.ghostty"], &apps), Agent);
        assert_eq!(classify(&["code.desktop"], &apps), Agent);
        // JetBrains runs as java; the window class names the IDE.
        assert_eq!(classify(&["java", "jetbrains-rustrover"], &apps), Agent);
        assert_eq!(classify(&["firefox", "org.mozilla.firefox"], &apps), Other);
        // A trailing dot leaves an empty last part, which matches nothing.
        assert_eq!(classify(&["code."], &apps), Other);
    }

    #[test]
    fn what_the_os_reports_becomes_a_focus() {
        let apps = parse_agent_apps(None);
        assert_eq!(focus_of(Window::App(vec!["kitty".into()]), &apps), Agent);
        assert_eq!(focus_of(Window::App(vec!["slack".into()]), &apps), Other);
        assert_eq!(focus_of(Window::Nothing, &apps), Other);
        assert_eq!(focus_of(Window::Unknown, &apps), Unknown);
    }

    #[test]
    fn the_agent_app_list_can_be_replaced() {
        let apps = parse_agent_apps(Some(" Foo.exe , bar,, "));
        assert_eq!(apps, ["foo", "bar"]);
        assert_eq!(classify(&["code", ""], &apps), Other);
        assert_eq!(classify(&["FOO", ""], &apps), Agent);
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
        write(&db, now, &[(at, UserActive)]).unwrap();
        let evs = db.events_since(now - chrono::Duration::minutes(1)).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].kind, UserActive);
        assert_eq!(evs[0].project, None);

        // Within the lookback it inherits the project.
        let db = Db::open_in_memory().unwrap();
        work.ts = now - chrono::Duration::minutes(5);
        work.id = uuid::Uuid::now_v7();
        db.insert_event(&work).unwrap();
        write(&db, now, &[(at, UserActive)]).unwrap();
        let evs = db.events_since(now - chrono::Duration::minutes(1)).unwrap();
        assert_eq!(evs[0].project.as_deref(), Some("old"));
    }
}

//! The apps you work in, by the names the dashboard shows ("VS Code", "Zed", "Terminal").
//!
//! An event's [`crate::EventMeta::app`] may only hold one of [`APPS`], so it can't carry
//! anything else (a window title, a custom app name). The daemon gets these names from the
//! focused window (presence) and from the editor extensions, through [`from_name`].

/// Every terminal is shown as this. Time spent typing in one goes to the agent working
/// there when there is one (see `crate::rollup`).
pub const TERMINAL: &str = "Terminal";

/// Shown names, and the lowercase names each app goes by: executable (without `.exe`),
/// display name, window class, app id, or VS Code's `env.appName`.
const TABLE: &[(&str, &[&str])] = &[
    ("Claude", &["claude"]),
    ("OpenCode", &["opencode"]),
    // The desktop app's window is `Codex.exe`. The CLI's and the editor extension's
    // `codex.exe` have no window, so they're never the focused app.
    ("Codex", &["codex"]),
    // T3 Code, a desktop client for Codex, Claude and other agents, which can also drive
    // them on another computer. Its window is `T3 Code (Beta).exe` (product name "T3 Code
    // (Beta)"); its package is `t3code`.
    (
        "T3 Code",
        &["t3 code", "t3 code (beta)", "t3 code (nightly)", "t3code"],
    ),
    (
        "VS Code",
        &[
            "code",
            "code - insiders",
            "code-insiders",
            "visual studio code",
            "visual studio code - insiders",
        ],
    ),
    ("VSCodium", &["vscodium", "codium"]),
    ("Cursor", &["cursor"]),
    // The IDE's window is `Antigravity IDE.exe` and its `env.appName` "Antigravity IDE";
    // the separate Antigravity app (the agent manager) is `Antigravity`.
    (
        "Antigravity",
        &["antigravity ide", "antigravity-ide", "antigravity"],
    ),
    ("Windsurf", &["windsurf"]),
    ("Zed", &["zed", "zed-editor", "zed editor"]),
    ("Sublime Text", &["sublime_text", "sublime text"]),
    (
        "IntelliJ IDEA",
        &[
            "idea",
            "idea64",
            "jetbrains-idea",
            "jetbrains-idea-ce",
            "intellij idea",
        ],
    ),
    (
        "PyCharm",
        &[
            "pycharm",
            "pycharm64",
            "jetbrains-pycharm",
            "jetbrains-pycharm-ce",
        ],
    ),
    (
        "WebStorm",
        &["webstorm", "webstorm64", "jetbrains-webstorm"],
    ),
    (
        "RustRover",
        &["rustrover", "rustrover64", "jetbrains-rustrover"],
    ),
    ("GoLand", &["goland", "goland64", "jetbrains-goland"]),
    ("CLion", &["clion", "clion64", "jetbrains-clion"]),
    (
        TERMINAL,
        &[
            "windowsterminal",
            "windows terminal",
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
        ],
    ),
];

/// Every name [`crate::EventMeta::app`] may hold.
pub fn is_known(app: &str) -> bool {
    TABLE.iter().any(|(shown, _)| *shown == app)
}

/// The app a name belongs to, as the dashboard shows it. Case and a trailing `.exe` or
/// `.desktop` don't matter, and a reverse-DNS app id (`org.gnome.Ptyxis`) also matches by
/// its last part. `None` for anything not in the list.
pub fn from_name(name: &str) -> Option<&'static str> {
    let name = name.trim().to_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let name = name.strip_suffix(".desktop").unwrap_or(name);
    let last = name.rsplit('.').next().unwrap_or_default();
    TABLE
        .iter()
        .find(|(_, names)| {
            names
                .iter()
                .any(|n| *n == name || (!last.is_empty() && *n == last))
        })
        .map(|(shown, _)| *shown)
}

/// The app of the first of `names` that is in the list.
pub fn from_names<S: AsRef<str>>(names: &[S]) -> Option<&'static str> {
    names.iter().find_map(|n| from_name(n.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_map_to_what_the_dashboard_shows() {
        assert_eq!(from_name("Code.exe"), Some("VS Code"));
        assert_eq!(from_name("Visual Studio Code - Insiders"), Some("VS Code"));
        assert_eq!(from_name("Cursor"), Some("Cursor"));
        assert_eq!(from_name("Antigravity IDE.exe"), Some("Antigravity"));
        assert_eq!(from_name("T3 Code (Beta).exe"), Some("T3 Code"));
        assert_eq!(from_name("t3code"), Some("T3 Code"));
        assert_eq!(from_name("zed-editor"), Some("Zed"));
        assert_eq!(from_name("WindowsTerminal"), Some(TERMINAL));
        assert_eq!(from_name("org.gnome.Ptyxis"), Some(TERMINAL));
        assert_eq!(from_name("dev.zed.Zed"), Some("Zed"));
        assert_eq!(from_name("code.desktop"), Some("VS Code"));
        assert_eq!(from_name("jetbrains-rustrover"), Some("RustRover"));
        assert_eq!(from_name("chrome"), None);
        assert_eq!(from_name(""), None);
        assert_eq!(from_name("code."), None);
    }

    #[test]
    fn the_first_known_name_wins() {
        assert_eq!(from_names(&["java", "jetbrains-pycharm"]), Some("PyCharm"));
        assert_eq!(from_names(&["Electron", "iTerm2"]), Some(TERMINAL));
        assert_eq!(from_names::<&str>(&[]), None);
    }

    #[test]
    fn only_shown_names_are_known() {
        assert!(is_known("VS Code"));
        assert!(is_known(TERMINAL));
        assert!(!is_known("code"));
        assert!(!is_known("my secret window"));
    }
}

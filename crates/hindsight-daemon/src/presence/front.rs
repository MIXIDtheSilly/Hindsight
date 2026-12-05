//! Finding the focused app in the window server's list of windows (macOS). Kept apart from
//! the system calls in `macos.rs` so it's tested on every platform.

use std::path::Path;

/// One on-screen window, as the window server lists them: front to back.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ListedWindow {
    /// The window's layer: 0 for ordinary app windows. The menu bar, the Dock, menus,
    /// floating panels and system overlays sit higher.
    pub layer: i64,
    /// How opaque the window is, 0 to 1.
    pub alpha: f64,
    /// The process that owns the window.
    pub pid: i64,
    /// The owning app's name, as the system shows it (`Code`, `T3 Code (Beta)`).
    pub owner: String,
}

/// The window you're in: the frontmost ordinary window you can see. A fully transparent
/// window (some utilities keep one over everything) is never it.
pub(crate) fn front(windows: impl IntoIterator<Item = ListedWindow>) -> Option<ListedWindow> {
    windows.into_iter().find(|w| w.layer == 0 && w.alpha > 0.0)
}

/// The names an app goes by: the name of its app bundle, then the name the system shows,
/// the same pair the daemon read before (`NSRunningApplication`'s bundle and window owner).
/// The bundle's name matters where the two differ: VS Code's window belongs to `Code`, from
/// `Visual Studio Code.app`. A program outside any bundle goes by its file name.
pub(crate) fn app_names(owner: String, exe: Option<&Path>) -> Vec<String> {
    let bundle = exe.and_then(|exe| {
        exe.ancestors()
            .filter_map(|p| p.file_name()?.to_str())
            .find_map(|name| name.strip_suffix(".app"))
            .or_else(|| exe.file_stem()?.to_str())
            .map(String::from)
    });
    bundle
        .into_iter()
        .chain([owner])
        .filter(|n| !n.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(layer: i64, alpha: f64, pid: i64, owner: &str) -> ListedWindow {
        ListedWindow {
            layer,
            alpha,
            pid,
            owner: owner.into(),
        }
    }

    #[test]
    fn the_frontmost_ordinary_window_is_the_focused_one() {
        let list = [
            window(25, 1.0, 1, "Control Centre"),
            window(0, 0.0, 2, "Overlay"),
            window(0, 1.0, 3, "T3 Code (Beta)"),
            window(0, 1.0, 4, "Ghostty"),
        ];
        assert_eq!(front(list).map(|w| w.pid), Some(3));
        assert_eq!(front([window(20, 1.0, 1, "Dock")]), None);
        assert_eq!(front([]), None);
    }

    #[test]
    fn an_app_goes_by_its_bundle_then_its_shown_name() {
        let exe = Path::new("/Applications/T3 Code (Beta).app/Contents/MacOS/T3 Code (Beta)");
        assert_eq!(
            app_names("T3 Code (Beta)".into(), Some(exe)),
            ["T3 Code (Beta)", "T3 Code (Beta)"]
        );
        let exe = Path::new("/Applications/Visual Studio Code.app/Contents/MacOS/Electron");
        assert_eq!(
            app_names("Code".into(), Some(exe)),
            ["Visual Studio Code", "Code"]
        );
        // A helper app inside another goes by its own bundle.
        let exe = Path::new("/Applications/Xcode.app/Contents/Developer/Applications/Simulator.app/Contents/MacOS/Simulator");
        assert_eq!(app_names(String::new(), Some(exe)), ["Simulator"]);
        // Outside a bundle: the program's file name.
        assert_eq!(
            app_names("nvim".into(), Some(Path::new("/opt/homebrew/bin/nvim"))),
            ["nvim", "nvim"]
        );
        // Its path couldn't be read: the shown name alone.
        assert_eq!(app_names("Ghostty".into(), None), ["Ghostty"]);
        assert!(app_names(String::new(), None).is_empty());
    }
}

//! `hindsight-daemon connect` / `disconnect`: hook this daemon into the tools it records.
//!
//! The installer runs `connect` after installing and the desktop app runs it at every start,
//! so a tool installed later is picked up; the uninstaller runs `disconnect`. Only tools that
//! are installed are touched, and `connect` writes nothing when a tool is already connected.
//!
//! * **Claude Code**: the hooks from `adapters/claude-code/hooks.json`, merged into
//!   `~/.claude/settings.json` with this binary's full path (so nothing has to be on `PATH`).
//! * **Codex**: the hooks from `adapters/codex/hooks.json`, merged into Codex's
//!   `hooks.json` (`$CODEX_HOME` or `~/.codex`). Codex runs them only once you trust them.
//! * **OpenCode**: the plugin from `adapters/opencode`, written to its global plugins
//!   directory, with a `daemon-path` file naming this binary.
//! * **VS Code and Cursor**: the extension package given with `--vscode-extension`, through
//!   the editor's own `--install-extension`.
//! * **Cursor's agent and Tab**: the hooks from `adapters/cursor/hooks.json`, merged into
//!   `~/.cursor/hooks.json`.
//! * **Copilot's agent** (VS Code's agent mode and the Copilot CLI): the hooks from
//!   `adapters/copilot/hooks.json`, written to `hooks/hindsight.json` in Copilot's folder
//!   (`$COPILOT_HOME` or `~/.copilot`), a file of ours that nobody else's config is merged into.
//! * **Antigravity's agent**: the `hindsight` entry of `adapters/antigravity/hooks.json`,
//!   put into `~/.gemini/config/hooks.json`.
//! * **Gemini CLI**: the hooks from `adapters/gemini-cli/hooks.json`, merged into its
//!   `settings.json` (`$GEMINI_CLI_HOME/.gemini` or `~/.gemini`), each named `hindsight`.
//!   Antigravity keeps its hooks in the same folder, in `config/hooks.json`: neither touches
//!   the other's file.
//! * **Zed**: a `daemon-path` file naming this binary, in the work directory of Zed's
//!   Hindsight extension (`adapters/zed`), the one place the extension can read from. It
//!   runs that binary as its language server (`hindsight-daemon lsp`).

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};

/// What happened to one tool.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Connected(String),
    AlreadyConnected,
    Disconnected(String),
    NotConnected,
    NotInstalled,
    /// Installed, but left alone; says why.
    Skipped(String),
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Connected(how) => write!(f, "connected: {how}"),
            Outcome::AlreadyConnected => f.write_str("already connected"),
            Outcome::Disconnected(how) => write!(f, "disconnected: {how}"),
            Outcome::NotConnected => f.write_str("not connected"),
            Outcome::NotInstalled => f.write_str("not installed"),
            Outcome::Skipped(why) => write!(f, "skipped: {why}"),
        }
    }
}

/// Where each tool keeps its configuration.
struct Places {
    home: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    gemini_cli: PathBuf,
    opencode: PathBuf,
}

impl Places {
    fn detect() -> Result<Self> {
        let home = directories::BaseDirs::new()
            .context("could not determine a home directory")?
            .home_dir()
            .to_path_buf();
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        // OpenCode follows XDG on every OS, Windows included.
        let opencode = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("opencode");
        Ok(Places {
            codex: codex_home(&home),
            gemini_cli: gemini_cli_dir(&home),
            home,
            claude,
            opencode,
        })
    }
}

/// `hindsight-daemon connect`. Returns false when a tool failed.
pub fn connect(exe: &Path, vsix: Option<&Path>) -> Result<bool> {
    let places = Places::detect()?;
    let mut steps = vec![
        ("Claude Code", connect_claude(&places.claude, exe)),
        ("Codex", connect_codex(&places.codex, exe)),
        ("OpenCode", connect_opencode(&places.opencode, exe)),
    ];
    for editor in &EDITORS {
        steps.push((editor.name, connect_editor(editor, &places.home, vsix)));
    }
    let cursor = places.home.join(".cursor");
    let cursor_installed = cursor_installed(&cursor, &places.home);
    steps.push((
        "Cursor agent",
        connect_cursor_hooks(&cursor, cursor_installed, exe),
    ));
    let gemini_cli = gemini_cli_installed(
        &places.gemini_cli,
        find_cli("gemini", &places.home).is_some(),
    );
    steps.push((
        "Gemini CLI",
        connect_gemini_cli_hooks(&places.gemini_cli, gemini_cli, exe),
    ));
    steps.push((
        "Copilot",
        connect_copilot_hooks(
            &crate::copilot::copilot_home(&places.home),
            crate::copilot::installed(&places.home),
            exe,
        ),
    ));
    let gemini = places.home.join(".gemini");
    let antigravity_installed =
        antigravity_installed(&gemini, find_cli("antigravity-ide", &places.home).is_some());
    steps.push((
        "Antigravity agent",
        connect_antigravity_hooks(&gemini, antigravity_installed, exe),
    ));
    steps.push(("Zed", connect_zed(&zed_data_dirs(&places.home), exe)));
    Ok(report(&steps))
}

/// `hindsight-daemon disconnect`. Returns false when a tool failed.
pub fn disconnect() -> Result<bool> {
    let places = Places::detect()?;
    let mut steps = vec![
        ("Claude Code", disconnect_claude(&places.claude)),
        ("Codex", disconnect_codex(&places.codex)),
        ("OpenCode", disconnect_opencode(&places.opencode)),
    ];
    for editor in &EDITORS {
        steps.push((editor.name, disconnect_editor(editor, &places.home)));
    }
    let cursor = places.home.join(".cursor");
    let cursor_installed = cursor_installed(&cursor, &places.home);
    steps.push((
        "Cursor agent",
        disconnect_cursor_hooks(&cursor, cursor_installed),
    ));
    let gemini_cli = gemini_cli_installed(
        &places.gemini_cli,
        find_cli("gemini", &places.home).is_some(),
    );
    steps.push((
        "Gemini CLI",
        disconnect_gemini_cli_hooks(&places.gemini_cli, gemini_cli),
    ));
    steps.push((
        "Copilot",
        disconnect_copilot_hooks(
            &crate::copilot::copilot_home(&places.home),
            crate::copilot::installed(&places.home),
        ),
    ));
    let gemini = places.home.join(".gemini");
    let antigravity_installed =
        antigravity_installed(&gemini, find_cli("antigravity-ide", &places.home).is_some());
    steps.push((
        "Antigravity agent",
        disconnect_antigravity_hooks(&gemini, antigravity_installed),
    ));
    steps.push(("Zed", disconnect_zed(&zed_data_dirs(&places.home))));
    Ok(report(&steps))
}

fn report(steps: &[(&str, Result<Outcome>)]) -> bool {
    let mut ok = true;
    for (tool, result) in steps {
        match result {
            Ok(outcome) => println!("{tool:<17} {outcome}"),
            Err(e) => {
                ok = false;
                println!("{tool:<17} failed: {e:#}");
            }
        }
    }
    ok
}

/// Replace `path` in one step, so a crash never leaves half a file.
fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    let tmp = path.with_extension("hindsight-tmp");
    std::fs::write(&tmp, contents).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

// ---- Claude Code --------------------------------------------------------------------------

const CLAUDE_HOOKS: &str = include_str!("../../../adapters/claude-code/hooks.json");

/// The hook command for this binary. Claude Code runs hooks in a POSIX shell (Git Bash on
/// Windows), where forward slashes work and backslashes would need escaping.
pub fn hook_command(exe: &Path) -> String {
    let exe = exe.to_string_lossy().replace('\\', "/");
    format!("\"{exe}\" emit --source claude-code")
}

/// A hook that runs some `hindsight-daemon emit`: ours, from this binary, an older install or
/// a hand-written `hindsight-daemon emit` on `PATH`. Connecting replaces them all, so no
/// prompt is ever recorded twice.
fn is_our_hook(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains("hindsight-daemon") && c.contains(" emit"))
}

/// Remove our hooks, and the groups and events they leave empty. True if any were removed.
fn strip_claude_hooks(settings: &mut Map<String, Value>) -> bool {
    strip_hooks(settings, is_our_hook)
}

/// Remove the hooks `is_ours` says are ours from a `{"hooks": {event: [group]}}` settings
/// file, and the groups and events they leave empty. True if any were removed.
fn strip_hooks(settings: &mut Map<String, Value>, is_ours: impl Fn(&Value) -> bool) -> bool {
    let Some(Value::Object(hooks)) = settings.get_mut("hooks") else {
        return false;
    };
    let mut removed = false;
    hooks.retain(|_, groups| {
        let Value::Array(groups) = groups else {
            return true;
        };
        let had = groups.len();
        groups.retain_mut(|group| {
            let Some(Value::Array(list)) = group.get_mut("hooks") else {
                return true;
            };
            let before = list.len();
            list.retain(|h| !is_ours(h));
            removed |= list.len() != before;
            !(before > 0 && list.is_empty())
        });
        !(had > 0 && groups.is_empty())
    });
    if removed && hooks.is_empty() {
        settings.remove("hooks");
    }
    removed
}

fn add_claude_hooks(settings: &mut Map<String, Value>, command: &str) -> Result<()> {
    add_hooks(
        settings,
        CLAUDE_HOOKS,
        "settings.json",
        &[("command", command)],
    )
}

/// Add the hooks of `template` (a `{"hooks": {event: [group]}}` file, the shape Claude Code
/// and Codex share) to `settings`, setting each hook's `fields` (its command) to ours.
fn add_hooks(
    settings: &mut Map<String, Value>,
    template: &str,
    file: &str,
    fields: &[(&str, &str)],
) -> Result<()> {
    let template: Value = serde_json::from_str(template).context("hooks template")?;
    let Some(events) = template.get("hooks").and_then(Value::as_object) else {
        bail!("the hooks template has no hooks");
    };
    let hooks = settings
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(hooks) = hooks else {
        bail!("\"hooks\" in {file} is not an object; left it alone");
    };
    for (event, groups) in events {
        let list = hooks
            .entry(event.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(list) = list else {
            bail!("hooks.{event} in {file} is not a list; left it alone");
        };
        for group in groups.as_array().into_iter().flatten() {
            let mut group = group.clone();
            if let Some(Value::Array(inner)) = group.get_mut("hooks") {
                for hook in inner {
                    for (key, value) in fields {
                        hook[*key] = Value::String((*value).to_string());
                    }
                }
            }
            list.push(group);
        }
    }
    Ok(())
}

fn parse_settings(raw: &str, path: &Path) -> Result<Map<String, Value>> {
    // Editors on Windows sometimes save a byte order mark; JSON parsers reject it.
    let raw = raw.trim_start_matches('\u{feff}');
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str(raw) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => bail!("{} is not a JSON object; left it alone", path.display()),
        Err(e) => bail!("{} is not valid JSON ({e}); left it alone", path.display()),
    }
}

fn write_settings(path: &Path, settings: &Map<String, Value>) -> Result<()> {
    let mut out = serde_json::to_string_pretty(settings)?;
    out.push('\n');
    write_atomic(path, &out)
}

fn connect_claude(dir: &Path, exe: &Path) -> Result<Outcome> {
    if !dir.is_dir() {
        return Ok(Outcome::NotInstalled);
    }
    let path = dir.join("settings.json");
    let original = read_optional(&path)?;
    let mut settings = match &original {
        Some(raw) => parse_settings(raw, &path)?,
        None => Map::new(),
    };
    let before = settings.clone();
    strip_claude_hooks(&mut settings);
    add_claude_hooks(&mut settings, &hook_command(exe))?;
    if settings == before {
        return Ok(Outcome::AlreadyConnected);
    }
    // Keep the file as it was before Hindsight first touched it.
    if let Some(raw) = &original {
        let backup = dir.join("settings.json.before-hindsight");
        if !backup.exists() {
            std::fs::write(&backup, raw)
                .with_context(|| format!("writing {}", backup.display()))?;
        }
    }
    write_settings(&path, &settings)?;
    Ok(Outcome::Connected(format!(
        "hooks added to {}",
        path.display()
    )))
}

fn disconnect_claude(dir: &Path) -> Result<Outcome> {
    let path = dir.join("settings.json");
    let Some(raw) = read_optional(&path)? else {
        return Ok(if dir.is_dir() {
            Outcome::NotConnected
        } else {
            Outcome::NotInstalled
        });
    };
    let mut settings = parse_settings(&raw, &path)?;
    if !strip_claude_hooks(&mut settings) {
        return Ok(Outcome::NotConnected);
    }
    write_settings(&path, &settings)?;
    Ok(Outcome::Disconnected(format!(
        "hooks removed from {}",
        path.display()
    )))
}

// ---- Codex --------------------------------------------------------------------------------

const CODEX_HOOKS: &str = include_str!("../../../adapters/codex/hooks.json");

/// Codex's hook commands for this binary: `command` for a POSIX shell, and
/// `commandWindows`, which Codex runs instead on Windows as `powershell.exe -NoProfile
/// -Command "<it>"` (seen in Codex 0.172). In PowerShell a quoted path followed by arguments
/// is a parse error, so the path is called with `&`, in single quotes (a `'` in it doubled).
fn codex_hook_commands(exe: &Path) -> (String, String) {
    let unix = exe.to_string_lossy().replace('\\', "/");
    let windows = exe.to_string_lossy().replace('\'', "''");
    (
        format!("\"{unix}\" emit --source codex"),
        format!("& '{windows}' emit --source codex"),
    )
}

/// Codex's home: `$CODEX_HOME`, or `~/.codex`.
fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"))
}

/// Put the hooks of `template` into `settings` without moving any that are already there.
///
/// Codex records your trust per position: `hooks.json:<event>:<group>:<hook>` in its
/// `config.toml`, with the hook's hash (seen in Codex 0.172). A hook that moves lands on a
/// position trusted for something else and is silently skipped. So an existing hook of ours
/// is updated where it is, a missing one is appended after everything else, and duplicates
/// further down are dropped (which moves nothing before them).
fn place_hooks_in_place(
    settings: &mut Map<String, Value>,
    template: &str,
    fields: &[(&str, &str)],
) -> Result<()> {
    let template: Value = serde_json::from_str(template).context("hooks template")?;
    let Some(events) = template.get("hooks").and_then(Value::as_object) else {
        bail!("the hooks template has no hooks");
    };
    let hooks = settings
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(hooks) = hooks else {
        bail!("\"hooks\" in hooks.json is not an object; left it alone");
    };
    // Events we no longer use lose our hooks.
    for (event, groups) in hooks.iter_mut() {
        if events.contains_key(event) {
            continue;
        }
        if let Value::Array(groups) = groups {
            for group in groups.iter_mut() {
                if let Some(Value::Array(list)) = group.get_mut("hooks") {
                    list.retain(|h| !is_our_hook(h));
                }
            }
            groups.retain(|g| !g["hooks"].as_array().is_some_and(Vec::is_empty));
        }
    }
    hooks.retain(|_, groups| !groups.as_array().is_some_and(Vec::is_empty));

    for (event, wanted) in events {
        let Some(wanted) = wanted.as_array().and_then(|g| g.first()) else {
            continue;
        };
        let mut wanted = wanted.clone();
        let mut handler = wanted["hooks"][0].clone();
        for (key, value) in fields {
            handler[*key] = Value::String((*value).to_string());
        }
        wanted["hooks"] = Value::Array(vec![handler.clone()]);

        let list = hooks
            .entry(event.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(list) = list else {
            bail!("hooks.{event} in hooks.json is not a list; left it alone");
        };
        let mut placed = false;
        for group in list.iter_mut() {
            let Some(Value::Array(inner)) = group.get_mut("hooks") else {
                continue;
            };
            if !inner.iter().any(is_our_hook) {
                continue;
            }
            if placed {
                inner.retain(|h| !is_our_hook(h));
                continue;
            }
            // The first of ours: keep its place, and its index within the group.
            let mut first = true;
            inner.retain_mut(|h| {
                if !is_our_hook(h) {
                    return true;
                }
                if std::mem::take(&mut first) {
                    *h = handler.clone();
                    return true;
                }
                false
            });
            if let Some(m) = wanted.get("matcher") {
                group["matcher"] = m.clone();
            }
            placed = true;
        }
        list.retain(|g| !g["hooks"].as_array().is_some_and(Vec::is_empty));
        if !placed {
            list.push(wanted);
        }
    }
    Ok(())
}

/// Codex skips a hook until you trust it (`/hooks` in the CLI, Settings > Hooks in the app),
/// and trust is tied to the hook and its place in the file, so this writes nothing when ours
/// are already there, and never moves them (see [`place_hooks_in_place`]).
fn connect_codex(dir: &Path, exe: &Path) -> Result<Outcome> {
    if !dir.is_dir() {
        return Ok(Outcome::NotInstalled);
    }
    let path = dir.join("hooks.json");
    let mut settings = match read_optional(&path)? {
        Some(raw) => parse_settings(&raw, &path)?,
        None => Map::new(),
    };
    let before = settings.clone();
    let (command, windows) = codex_hook_commands(exe);
    place_hooks_in_place(
        &mut settings,
        CODEX_HOOKS,
        &[("command", &command), ("commandWindows", &windows)],
    )?;
    if settings == before {
        return Ok(Outcome::AlreadyConnected);
    }
    write_settings(&path, &settings)?;
    Ok(Outcome::Connected(format!(
        "hooks added to {}; trust them in Codex (Settings > Hooks, or /hooks)",
        path.display()
    )))
}

fn disconnect_codex(dir: &Path) -> Result<Outcome> {
    let path = dir.join("hooks.json");
    let Some(raw) = read_optional(&path)? else {
        return Ok(if dir.is_dir() {
            Outcome::NotConnected
        } else {
            Outcome::NotInstalled
        });
    };
    let mut settings = parse_settings(&raw, &path)?;
    if !strip_claude_hooks(&mut settings) {
        return Ok(Outcome::NotConnected);
    }
    // A file holding nothing but our hooks goes with them.
    if settings.is_empty() {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    } else {
        write_settings(&path, &settings)?;
    }
    Ok(Outcome::Disconnected(format!(
        "hooks removed from {}",
        path.display()
    )))
}

// ---- GitHub Copilot's agent ---------------------------------------------------------------

const COPILOT_HOOKS: &str = include_str!("../../../adapters/copilot/hooks.json");

/// The file of ours in Copilot's user hooks folder. Copilot runs every `*.json` there, so
/// Hindsight owns this one whole and never edits anyone else's.
const COPILOT_HOOKS_FILE: &str = "hindsight.json";

/// Copilot's hook commands for this binary: one for a POSIX shell (`bash`) and one for
/// PowerShell. In PowerShell a quoted path followed by arguments is a parse error, so the
/// path is called with `&`, in single quotes (a `'` in it doubled).
fn copilot_hook_commands(exe: &Path) -> (String, String) {
    let ps = exe.to_string_lossy().replace('\'', "''");
    let sh = exe.to_string_lossy().replace('\\', "/");
    (
        format!("\"{sh}\" emit --source copilot"),
        format!("& '{ps}' emit --source copilot"),
    )
}

/// The hooks file for this binary: the template with each hook's commands filled in.
fn copilot_hooks_file(exe: &Path) -> Result<String> {
    let mut template: Value = serde_json::from_str(COPILOT_HOOKS).context("hooks template")?;
    let (bash, powershell) = copilot_hook_commands(exe);
    let Some(events) = template.get_mut("hooks").and_then(Value::as_object_mut) else {
        bail!("the hooks template has no hooks");
    };
    for hook in events
        .values_mut()
        .filter_map(Value::as_array_mut)
        .flatten()
    {
        hook["bash"] = Value::String(bash.clone());
        hook["powershell"] = Value::String(powershell.clone());
    }
    let mut out = serde_json::to_string_pretty(&template)?;
    out.push('\n');
    Ok(out)
}

fn is_our_copilot_file(contents: &str) -> bool {
    contents.contains("hindsight-daemon") && contents.contains("emit --source copilot")
}

/// Copilot's agent (VS Code's agent mode and the CLI), through `hooks/hindsight.json` in
/// Copilot's folder. Copilot reads the folder when a session starts; nothing is trusted or
/// approved. Nothing is written if Copilot isn't there, or if a file of that name is
/// someone else's.
fn connect_copilot_hooks(dir: &Path, installed: bool, exe: &Path) -> Result<Outcome> {
    if !installed {
        return Ok(Outcome::NotInstalled);
    }
    let path = dir.join("hooks").join(COPILOT_HOOKS_FILE);
    let wanted = copilot_hooks_file(exe)?;
    match read_optional(&path)? {
        Some(current) if current == wanted => return Ok(Outcome::AlreadyConnected),
        Some(current) if !is_our_copilot_file(&current) => {
            return Ok(Outcome::Skipped(format!(
                "{} already exists and isn't Hindsight's",
                path.display()
            )));
        }
        _ => {}
    }
    std::fs::create_dir_all(path.parent().unwrap_or(dir))
        .with_context(|| format!("creating {}", dir.display()))?;
    write_atomic(&path, &wanted)?;
    Ok(Outcome::Connected(format!(
        "hooks added to {}",
        path.display()
    )))
}

fn disconnect_copilot_hooks(dir: &Path, installed: bool) -> Result<Outcome> {
    let path = dir.join("hooks").join(COPILOT_HOOKS_FILE);
    match read_optional(&path)? {
        Some(current) if is_our_copilot_file(&current) => {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            // The folder goes too if it was made for this and is empty; Copilot's own
            // folder stays.
            let _ = std::fs::remove_dir(dir.join("hooks"));
            Ok(Outcome::Disconnected(format!(
                "hooks removed from {}",
                path.display()
            )))
        }
        Some(_) => Ok(Outcome::NotConnected),
        None if installed => Ok(Outcome::NotConnected),
        None => Ok(Outcome::NotInstalled),
    }
}

// ---- Cursor's agent -----------------------------------------------------------------------

const CURSOR_HOOKS: &str = include_str!("../../../adapters/cursor/hooks.json");

/// Cursor's hook command for this binary. Cursor runs hooks through PowerShell on Windows
/// (seen in Cursor 3.32), where a quoted path followed by arguments is a parse error, so the
/// path is called with `&`, in single quotes (a `'` in it doubled). Elsewhere it's a shell.
fn cursor_hook_command(exe: &Path, windows: bool) -> String {
    if windows {
        let exe = exe.to_string_lossy().replace('\'', "''");
        format!("& '{exe}' emit --source cursor-agent")
    } else {
        let exe = exe.to_string_lossy().replace('\\', "/");
        format!("\"{exe}\" emit --source cursor-agent")
    }
}

/// Put the hooks of Cursor's `template` (`{"version": 1, "hooks": {event: [hook]}}`) into
/// `settings` with `command`, beside the hooks already there. One of ours that's there is
/// updated in place, a missing one goes last, and duplicates and hooks on events we no
/// longer use go.
fn place_cursor_hooks(settings: &mut Map<String, Value>, command: &str) -> Result<()> {
    let template: Value = serde_json::from_str(CURSOR_HOOKS).context("hooks template")?;
    let Some(events) = template.get("hooks").and_then(Value::as_object) else {
        bail!("the hooks template has no hooks");
    };
    settings
        .entry("version")
        .or_insert_with(|| template["version"].clone());
    let hooks = settings
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(hooks) = hooks else {
        bail!("\"hooks\" in hooks.json is not an object; left it alone");
    };
    for (event, list) in hooks.iter_mut() {
        if !events.contains_key(event) {
            if let Value::Array(list) = list {
                list.retain(|h| !is_our_hook(h));
            }
        }
    }
    hooks.retain(|_, list| !list.as_array().is_some_and(Vec::is_empty));

    for (event, wanted) in events {
        let Some(wanted) = wanted.as_array().and_then(|l| l.first()) else {
            continue;
        };
        let mut wanted = wanted.clone();
        wanted["command"] = Value::String(command.to_string());
        let list = hooks
            .entry(event.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(list) = list else {
            bail!("hooks.{event} in hooks.json is not a list; left it alone");
        };
        let mut placed = false;
        list.retain_mut(|h| {
            if !is_our_hook(h) {
                return true;
            }
            if std::mem::replace(&mut placed, true) {
                return false;
            }
            *h = wanted.clone();
            true
        });
        if !placed {
            list.push(wanted);
        }
    }
    Ok(())
}

/// Remove our hooks from Cursor's `settings`, and the events they leave empty. True if any
/// were removed.
fn strip_cursor_hooks(settings: &mut Map<String, Value>) -> bool {
    let Some(Value::Object(hooks)) = settings.get_mut("hooks") else {
        return false;
    };
    let mut removed = false;
    hooks.retain(|_, list| {
        let Value::Array(list) = list else {
            return true;
        };
        let before = list.len();
        list.retain(|h| !is_our_hook(h));
        removed |= list.len() != before;
        !(before > 0 && list.is_empty())
    });
    removed
}

/// Cursor counts as installed once it has run (`~/.cursor`) or when its command-line tool is
/// there: right after installing, the folder doesn't exist yet.
fn cursor_installed(dir: &Path, home: &Path) -> bool {
    dir.is_dir() || find_cli("cursor", home).is_some()
}

/// Cursor's agent and Tab, through `~/.cursor/hooks.json`. Cursor reloads the file when it
/// changes; nothing has to be trusted.
fn connect_cursor_hooks(dir: &Path, installed: bool, exe: &Path) -> Result<Outcome> {
    if !installed {
        return Ok(Outcome::NotInstalled);
    }
    let path = dir.join("hooks.json");
    let mut settings = match read_optional(&path)? {
        Some(raw) => parse_settings(&raw, &path)?,
        None => Map::new(),
    };
    let before = settings.clone();
    place_cursor_hooks(&mut settings, &cursor_hook_command(exe, cfg!(windows)))?;
    if settings == before {
        return Ok(Outcome::AlreadyConnected);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    write_settings(&path, &settings)?;
    Ok(Outcome::Connected(format!(
        "hooks added to {}",
        path.display()
    )))
}

fn disconnect_cursor_hooks(dir: &Path, installed: bool) -> Result<Outcome> {
    let path = dir.join("hooks.json");
    let Some(raw) = read_optional(&path)? else {
        return Ok(if installed {
            Outcome::NotConnected
        } else {
            Outcome::NotInstalled
        });
    };
    let mut settings = parse_settings(&raw, &path)?;
    if !strip_cursor_hooks(&mut settings) {
        return Ok(Outcome::NotConnected);
    }
    // A file left with nothing but its version goes.
    let empty = settings
        .get("hooks")
        .and_then(Value::as_object)
        .is_none_or(Map::is_empty)
        && settings.keys().all(|k| k == "hooks" || k == "version");
    if empty {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    } else {
        write_settings(&path, &settings)?;
    }
    Ok(Outcome::Disconnected(format!(
        "hooks removed from {}",
        path.display()
    )))
}

// ---- Antigravity's agent ------------------------------------------------------------------

const ANTIGRAVITY_HOOKS: &str = include_str!("../../../adapters/antigravity/hooks.json");

/// The name our hooks go by in Antigravity's `hooks.json`, whose top-level keys are hook
/// names. The whole entry is ours.
const ANTIGRAVITY_HOOK_NAME: &str = "hindsight";

/// Antigravity's hook command for this binary. It runs hooks through `cmd /s /c "..."` on
/// Windows (seen in `agy` 1.5.20), which keeps a quoted path as it is, and `sh -c`
/// elsewhere.
fn antigravity_hook_command(exe: &Path, windows: bool) -> String {
    let exe = exe.to_string_lossy();
    let exe = if windows {
        exe.into_owned()
    } else {
        exe.replace('\\', "/")
    };
    format!("\"{exe}\" emit --source antigravity-agent")
}

/// Every `command` in `v` set to `command`.
fn set_commands(v: &mut Value, command: &str) {
    match v {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if key == "command" && value.is_string() {
                    *value = Value::String(command.to_string());
                } else {
                    set_commands(value, command);
                }
            }
        }
        Value::Array(list) => list.iter_mut().for_each(|v| set_commands(v, command)),
        _ => {}
    }
}

/// Antigravity (the IDE, the app or the `agy` CLI) counts as installed once one of them has
/// run: each keeps its data in `~/.gemini/antigravity*`, and the CLI lives in
/// `~/.gemini/bin`. `~/.gemini` alone may be Gemini CLI's. `ide_cli`: the IDE's
/// command-line tool was found, so it's installed, though it may not have run yet.
fn antigravity_installed(gemini: &Path, ide_cli: bool) -> bool {
    let ran = std::fs::read_dir(gemini).is_ok_and(|dir| {
        dir.flatten().any(|e| {
            e.file_name().to_string_lossy().starts_with("antigravity") && e.path().is_dir()
        })
    });
    let agy = if cfg!(windows) { "agy.exe" } else { "agy" };
    ran || gemini.join("bin").join(agy).is_file() || ide_cli
}

/// Antigravity's agent, through `~/.gemini/config/hooks.json`, which the IDE, the app and
/// the CLI all read. Nothing has to be trusted.
fn connect_antigravity_hooks(gemini: &Path, installed: bool, exe: &Path) -> Result<Outcome> {
    if !installed {
        return Ok(Outcome::NotInstalled);
    }
    let dir = gemini.join("config");
    let path = dir.join("hooks.json");
    let mut settings = match read_optional(&path)? {
        Some(raw) => parse_settings(&raw, &path)?,
        None => Map::new(),
    };
    let template: Value = serde_json::from_str(ANTIGRAVITY_HOOKS).context("hooks template")?;
    let Some(ours) = template.get(ANTIGRAVITY_HOOK_NAME) else {
        bail!("the hooks template has no {ANTIGRAVITY_HOOK_NAME} entry");
    };
    let mut ours = ours.clone();
    set_commands(&mut ours, &antigravity_hook_command(exe, cfg!(windows)));
    if settings.get(ANTIGRAVITY_HOOK_NAME) == Some(&ours) {
        return Ok(Outcome::AlreadyConnected);
    }
    settings.insert(ANTIGRAVITY_HOOK_NAME.to_string(), ours);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    write_settings(&path, &settings)?;
    Ok(Outcome::Connected(format!(
        "hooks added to {}",
        path.display()
    )))
}

fn disconnect_antigravity_hooks(gemini: &Path, installed: bool) -> Result<Outcome> {
    let path = gemini.join("config").join("hooks.json");
    let Some(raw) = read_optional(&path)? else {
        return Ok(if installed {
            Outcome::NotConnected
        } else {
            Outcome::NotInstalled
        });
    };
    let mut settings = parse_settings(&raw, &path)?;
    if settings.remove(ANTIGRAVITY_HOOK_NAME).is_none() {
        return Ok(Outcome::NotConnected);
    }
    if settings.is_empty() {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    } else {
        write_settings(&path, &settings)?;
    }
    Ok(Outcome::Disconnected(format!(
        "hooks removed from {}",
        path.display()
    )))
}

// ---- Gemini CLI ---------------------------------------------------------------------------

const GEMINI_CLI_HOOKS: &str = include_str!("../../../adapters/gemini-cli/hooks.json");

/// What our hooks are called in Gemini CLI's `/hooks panel`, and what marks them as ours.
const GEMINI_CLI_HOOK_NAME: &str = "hindsight";

/// Gemini CLI's hook command for this binary. Gemini CLI always runs hooks through PowerShell
/// on Windows (`-NoProfile -NonInteractive -Command`, seen in 0.4x), where a quoted path
/// followed by arguments is a parse error, so the path is called with `&`, in single quotes
/// (a `'` in it doubled). Elsewhere it's `bash -c`.
fn gemini_cli_hook_command(exe: &Path, windows: bool) -> String {
    if windows {
        let exe = exe.to_string_lossy().replace('\'', "''");
        format!("& '{exe}' emit --source gemini-cli")
    } else {
        let exe = exe.to_string_lossy().replace('\\', "/");
        format!("\"{exe}\" emit --source gemini-cli")
    }
}

/// Gemini CLI's folder: `.gemini` in `$GEMINI_CLI_HOME` (which stands in for your home), or
/// in your home. This is also where Antigravity keeps its files, so being there says nothing.
fn gemini_cli_dir(home: &Path) -> PathBuf {
    std::env::var_os("GEMINI_CLI_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.to_path_buf())
        .join(".gemini")
}

/// A hook of ours: one named `hindsight` that runs the daemon, or any that runs
/// `hindsight-daemon emit --source gemini-cli`, such as one from an older install. Yours stay,
/// whatever they're called.
fn is_gemini_cli_hook(hook: &Value) -> bool {
    let command = hook.get("command").and_then(Value::as_str).unwrap_or("");
    let ours = command.contains("hindsight-daemon");
    let named = hook.get("name").and_then(Value::as_str) == Some(GEMINI_CLI_HOOK_NAME);
    ours && (named || (command.contains(" emit") && command.contains("gemini-cli")))
}

/// Gemini CLI counts as installed once it has left something in its folder (`settings.json`,
/// its saved chats in `tmp`, a login) or its command is found (`cli_found`). The folder alone isn't enough:
/// Antigravity makes it too, with its own `antigravity*` folders, `bin` and `config`.
fn gemini_cli_installed(dir: &Path, cli_found: bool) -> bool {
    [
        "settings.json",
        "tmp",
        "oauth_creds.json",
        "google_accounts.json",
    ]
    .iter()
    .any(|f| dir.join(f).exists())
        || cli_found
}

/// Gemini CLI's hooks, through `settings.json`. It reads them on start, and hooks you wrote
/// yourself in that file stay as they are, in front of ours. A `settings.json` Gemini CLI
/// reads but this can't (comments, say) is left alone.
fn connect_gemini_cli_hooks(dir: &Path, installed: bool, exe: &Path) -> Result<Outcome> {
    if !installed {
        return Ok(Outcome::NotInstalled);
    }
    let path = dir.join("settings.json");
    let original = read_optional(&path)?;
    let mut settings = match &original {
        Some(raw) => parse_settings(raw, &path)?,
        None => Map::new(),
    };
    let before = settings.clone();
    strip_hooks(&mut settings, is_gemini_cli_hook);
    add_hooks(
        &mut settings,
        GEMINI_CLI_HOOKS,
        "settings.json",
        &[(
            "command",
            gemini_cli_hook_command(exe, cfg!(windows)).as_str(),
        )],
    )?;
    if settings == before {
        return Ok(Outcome::AlreadyConnected);
    }
    // Keep the file as it was before Hindsight first touched it.
    if let Some(raw) = &original {
        let backup = dir.join("settings.json.before-hindsight");
        if !backup.exists() {
            std::fs::write(&backup, raw)
                .with_context(|| format!("writing {}", backup.display()))?;
        }
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    write_settings(&path, &settings)?;
    Ok(Outcome::Connected(format!(
        "hooks added to {}",
        path.display()
    )))
}

fn disconnect_gemini_cli_hooks(dir: &Path, installed: bool) -> Result<Outcome> {
    let path = dir.join("settings.json");
    let Some(raw) = read_optional(&path)? else {
        return Ok(if installed {
            Outcome::NotConnected
        } else {
            Outcome::NotInstalled
        });
    };
    let mut settings = parse_settings(&raw, &path)?;
    if !strip_hooks(&mut settings, is_gemini_cli_hook) {
        return Ok(Outcome::NotConnected);
    }
    // A file holding nothing but our hooks goes with them.
    if settings.is_empty() {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    } else {
        write_settings(&path, &settings)?;
    }
    Ok(Outcome::Disconnected(format!(
        "hooks removed from {}",
        path.display()
    )))
}

// ---- OpenCode -----------------------------------------------------------------------------

const OPENCODE_PLUGIN_NAME: &str = "opencode-hindsight";

/// The plugin's files, as `adapters/opencode` has them. OpenCode runs the TypeScript itself.
const OPENCODE_FILES: [(&str, &str); 5] = [
    (
        "package.json",
        include_str!("../../../adapters/opencode/package.json"),
    ),
    (
        "src/index.ts",
        include_str!("../../../adapters/opencode/src/index.ts"),
    ),
    (
        "src/emit.ts",
        include_str!("../../../adapters/opencode/src/emit.ts"),
    ),
    (
        "src/payload.ts",
        include_str!("../../../adapters/opencode/src/payload.ts"),
    ),
    (
        "src/opencode.ts",
        include_str!("../../../adapters/opencode/src/opencode.ts"),
    ),
];

/// Read by the plugin (`src/index.ts`) to find this binary.
const OPENCODE_DAEMON_PATH: &str = "daemon-path";

fn is_our_plugin(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|v| v["name"] == OPENCODE_PLUGIN_NAME)
}

/// A link someone made by hand (the development setup in `adapters/opencode/README.md`).
fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn connect_opencode(config: &Path, exe: &Path) -> Result<Outcome> {
    if !config.is_dir() {
        return Ok(Outcome::NotInstalled);
    }
    let dir = config.join("plugins").join("hindsight");
    if is_link(&dir) {
        return Ok(Outcome::Skipped(format!(
            "{} is a link you made; left it alone",
            dir.display()
        )));
    }
    if dir.exists() && !is_our_plugin(&dir) {
        return Ok(Outcome::Skipped(format!(
            "{} holds another plugin; left it alone",
            dir.display()
        )));
    }
    let exe = exe.to_string_lossy().into_owned();
    let files = OPENCODE_FILES
        .iter()
        .map(|(name, contents)| (*name, *contents))
        .chain([(OPENCODE_DAEMON_PATH, exe.as_str())]);
    let mut changed = false;
    for (name, contents) in files {
        let path = dir.join(name);
        if read_optional(&path)?.as_deref() == Some(contents) {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        write_atomic(&path, contents)?;
        changed = true;
    }
    Ok(if changed {
        Outcome::Connected(format!("plugin written to {}", dir.display()))
    } else {
        Outcome::AlreadyConnected
    })
}

fn disconnect_opencode(config: &Path) -> Result<Outcome> {
    let dir = config.join("plugins").join("hindsight");
    if !config.is_dir() {
        return Ok(Outcome::NotInstalled);
    }
    if is_link(&dir) || !is_our_plugin(&dir) {
        return Ok(Outcome::NotConnected);
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    Ok(Outcome::Disconnected(format!("removed {}", dir.display())))
}

// ---- VS Code and Cursor -------------------------------------------------------------------

const VSCODE_PACKAGE: &str = include_str!("../../../adapters/vscode/package.json");

/// Editors that run the VS Code extension.
struct Editor {
    name: &'static str,
    /// In the home directory; exists once the editor has run.
    data_dir: &'static str,
    /// Its command-line tool.
    cli: &'static str,
}

const EDITORS: [Editor; 3] = [
    Editor {
        name: "VS Code",
        data_dir: ".vscode",
        cli: "code",
    },
    Editor {
        name: "Cursor",
        data_dir: ".cursor",
        cli: "cursor",
    },
    Editor {
        name: "Antigravity",
        data_dir: ".antigravity-ide",
        cli: "antigravity-ide",
    },
];

/// Whether one of the editors that run the VS Code extension has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditorExtension {
    /// The editor isn't on this computer.
    NoEditor,
    /// The editor is, the extension isn't.
    Missing,
    Installed,
}

/// Each editor's id in `/v1/connections`, its name, and whether it has Hindsight's
/// extension, read from its extensions folder without starting the editor (setup asks every
/// couple of seconds).
pub(crate) fn editor_extensions(home: &Path) -> Vec<(&'static str, &'static str, EditorExtension)> {
    let id = extension_id_version().map(|(id, _)| id).unwrap_or_default();
    EDITORS
        .iter()
        .map(|editor| {
            let data = home.join(editor.data_dir);
            let state = if !data.is_dir() && find_cli(editor.cli, home).is_none() {
                EditorExtension::NoEditor
            } else if has_extension(&data.join("extensions"), &id) {
                EditorExtension::Installed
            } else {
                EditorExtension::Missing
            };
            let conn = match editor.cli {
                "code" => "vscode",
                "cursor" => "cursor_editor",
                _ => "antigravity_editor",
            };
            (conn, editor.name, state)
        })
        .collect()
}

/// A `<id>-<version>` folder in an editor's `extensions` folder that the editor hasn't
/// marked as uninstalled (it lists those in `.obsolete` until it deletes them).
fn has_extension(dir: &Path, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let obsolete: Map<String, Value> = std::fs::read_to_string(dir.join(".obsolete"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let prefix = format!("{}-", id.to_ascii_lowercase());
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.to_ascii_lowercase().starts_with(&prefix)
                && !obsolete.contains_key(&name)
                && e.path().is_dir()
        })
    })
}

/// `("hackclub.hindsight", "0.2.0")`: the id and version of the extension this daemon was
/// built with. The installer packages the extension from the same sources.
fn extension_id_version() -> Result<(String, String)> {
    let v: Value = serde_json::from_str(VSCODE_PACKAGE).context("vscode package.json")?;
    match (
        v["publisher"].as_str(),
        v["name"].as_str(),
        v["version"].as_str(),
    ) {
        (Some(p), Some(n), Some(ver)) => Ok((format!("{p}.{n}"), ver.to_string())),
        _ => bail!("vscode package.json lacks publisher, name or version"),
    }
}

/// The version of `id` in `--list-extensions --show-versions` output, if installed.
fn installed_version(listing: &str, id: &str) -> Option<String> {
    listing.lines().find_map(|line| {
        let (name, version) = line.trim().split_once('@')?;
        name.eq_ignore_ascii_case(id).then(|| version.to_string())
    })
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// Where the editors put their command-line tool when it isn't on `PATH` (an app started at
/// login, especially on macOS, doesn't see the shell's `PATH`).
fn cli_fallbacks(cli: &str, home: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        let program_files = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        match cli {
            "code" => vec![
                local.join(r"Programs\Microsoft VS Code\bin\code.cmd"),
                program_files.join(r"Microsoft VS Code\bin\code.cmd"),
            ],
            "cursor" => vec![local.join(r"Programs\cursor\resources\app\bin\cursor.cmd")],
            // Directly under the install folder, unlike Cursor's.
            "antigravity-ide" => {
                vec![local.join(r"Programs\Antigravity IDE\bin\antigravity-ide.cmd")]
            }
            _ => Vec::new(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let app = match cli {
            "code" => "Visual Studio Code.app",
            "cursor" => "Cursor.app",
            "antigravity-ide" => "Antigravity IDE.app",
            _ => return Vec::new(),
        };
        let bin = format!("{app}/Contents/Resources/app/bin/{cli}");
        vec![
            Path::new("/Applications").join(&bin),
            home.join("Applications").join(&bin),
            PathBuf::from("/usr/local/bin").join(cli),
            PathBuf::from("/opt/homebrew/bin").join(cli),
        ]
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = home;
        vec![
            PathBuf::from("/usr/bin").join(cli),
            PathBuf::from("/snap/bin").join(cli),
            PathBuf::from("/usr/local/bin").join(cli),
        ]
    }
}

fn find_cli(cli: &str, home: &Path) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{cli}.cmd")
    } else {
        cli.to_string()
    };
    on_path(&file).or_else(|| cli_fallbacks(cli, home).into_iter().find(|p| p.is_file()))
}

/// Run an editor's CLI and return what it printed. Gives up after two minutes.
fn run_cli(cli: &Path, args: &[&OsStr]) -> Result<String> {
    let mut child = Command::new(cli)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("running {}", cli.display()))?;
    let mut stdout = child.stdout.take().context("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait()? {
            let out = reader.join().unwrap_or_default();
            if !status.success() {
                bail!("{} exited with {status}", cli.display());
            }
            return Ok(out);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            bail!("{} did not finish in time", cli.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn connect_editor(editor: &Editor, home: &Path, vsix: Option<&Path>) -> Result<Outcome> {
    connect_editor_with(editor, home, vsix, find_cli(editor.cli, home))
}

/// `cli`: the editor's command-line tool, if found. The editor counts as installed once it
/// has run (its data folder) or when its tool is there: right after installing, the folder
/// doesn't exist yet (seen with Cursor).
fn connect_editor_with(
    editor: &Editor,
    home: &Path,
    vsix: Option<&Path>,
    cli: Option<PathBuf>,
) -> Result<Outcome> {
    if !home.join(editor.data_dir).is_dir() && cli.is_none() {
        return Ok(Outcome::NotInstalled);
    }
    let Some(vsix) = vsix else {
        return Ok(Outcome::Skipped(
            "pass --vscode-extension <file.vsix> to install the extension".into(),
        ));
    };
    if !vsix.is_file() {
        bail!("no extension package at {}", vsix.display());
    }
    let Some(cli) = cli else {
        return Ok(Outcome::Skipped(format!(
            "can't find its `{}` command",
            editor.cli
        )));
    };
    let (id, version) = extension_id_version()?;
    let listing = run_cli(
        &cli,
        &[
            OsStr::new("--list-extensions"),
            OsStr::new("--show-versions"),
        ],
    )?;
    if installed_version(&listing, &id).as_deref() == Some(version.as_str()) {
        return Ok(Outcome::AlreadyConnected);
    }
    run_cli(
        &cli,
        &[
            OsStr::new("--install-extension"),
            vsix.as_os_str(),
            OsStr::new("--force"),
        ],
    )?;
    Ok(Outcome::Connected(format!(
        "extension {id} {version} installed"
    )))
}

fn disconnect_editor(editor: &Editor, home: &Path) -> Result<Outcome> {
    disconnect_editor_with(editor, home, find_cli(editor.cli, home))
}

fn disconnect_editor_with(editor: &Editor, home: &Path, cli: Option<PathBuf>) -> Result<Outcome> {
    if !home.join(editor.data_dir).is_dir() && cli.is_none() {
        return Ok(Outcome::NotInstalled);
    }
    let Some(cli) = cli else {
        return Ok(Outcome::Skipped(format!(
            "can't find its `{}` command",
            editor.cli
        )));
    };
    let (id, _) = extension_id_version()?;
    let listing = run_cli(
        &cli,
        &[
            OsStr::new("--list-extensions"),
            OsStr::new("--show-versions"),
        ],
    )?;
    if installed_version(&listing, &id).is_none() {
        return Ok(Outcome::NotConnected);
    }
    run_cli(
        &cli,
        &[OsStr::new("--uninstall-extension"), OsStr::new(&id)],
    )?;
    Ok(Outcome::Disconnected(format!("extension {id} removed")))
}

// ---- Zed ----------------------------------------------------------------------------------

/// The Zed extension's id, from `adapters/zed/extension.toml`.
const ZED_EXTENSION_ID: &str = "hindsight";
/// Read by the extension (`adapters/zed/src/lib.rs`) to find this binary.
const ZED_DAEMON_PATH: &str = "daemon-path";

/// Where Zed keeps its data (extensions, and its agent's threads): every copy installed,
/// native and Flatpak.
pub(crate) fn zed_data_dirs(home: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        vec![local.join("Zed")]
    }
    #[cfg(target_os = "macos")]
    {
        vec![home.join("Library").join("Application Support").join("Zed")]
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"));
        vec![data.join("zed"), home.join(".var/app/dev.zed.Zed/data/zed")]
    }
}

/// The extension's work directory in one Zed data directory.
fn zed_work_dir(data: &Path) -> PathBuf {
    data.join("extensions").join("work").join(ZED_EXTENSION_ID)
}

fn connect_zed(data_dirs: &[PathBuf], exe: &Path) -> Result<Outcome> {
    let zeds: Vec<&PathBuf> = data_dirs
        .iter()
        .filter(|d| d.join("extensions").is_dir())
        .collect();
    if zeds.is_empty() {
        return Ok(Outcome::NotInstalled);
    }
    let exe = exe.to_string_lossy();
    let mut written = Vec::new();
    let mut missing_extension = false;
    for data in zeds {
        let extensions = data.join("extensions");
        missing_extension |= !extensions.join("installed").join(ZED_EXTENSION_ID).exists();
        let work = zed_work_dir(data);
        let path = work.join(ZED_DAEMON_PATH);
        if read_optional(&path)?.as_deref() == Some(exe.as_ref()) {
            continue;
        }
        std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
        write_atomic(&path, &exe)?;
        written.push(path.display().to_string());
    }
    let hint = if missing_extension {
        "; add the Hindsight extension in Zed (see adapters/zed/README.md)"
    } else {
        ""
    };
    Ok(match (written.is_empty(), missing_extension) {
        (true, false) => Outcome::AlreadyConnected,
        (true, true) => Outcome::Skipped(format!("daemon path already written{hint}")),
        (false, _) => Outcome::Connected(format!(
            "daemon path written to {}{hint}",
            written.join(", ")
        )),
    })
}

fn disconnect_zed(data_dirs: &[PathBuf]) -> Result<Outcome> {
    if !data_dirs.iter().any(|d| d.join("extensions").is_dir()) {
        return Ok(Outcome::NotInstalled);
    }
    let mut removed = Vec::new();
    for data in data_dirs {
        let work = zed_work_dir(data);
        let path = work.join(ZED_DAEMON_PATH);
        if path.is_file() {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            // Gone only if nothing else is in it.
            let _ = std::fs::remove_dir(&work);
            removed.push(path.display().to_string());
        }
    }
    Ok(if removed.is_empty() {
        Outcome::NotConnected
    } else {
        Outcome::Disconnected(format!("removed {}", removed.join(", ")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extension_counts_once_its_folder_is_there_and_not_marked_obsolete() {
        let dir = temp_dir("extensions");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!has_extension(&dir, "hackclub.hindsight"));

        // Another extension whose id only starts the same doesn't count.
        std::fs::create_dir_all(dir.join("hackclub.hindsightx-1.0.0")).unwrap();
        assert!(!has_extension(&dir, "hackclub.hindsight"));

        std::fs::create_dir_all(dir.join("hackclub.hindsight-0.2.0")).unwrap();
        assert!(has_extension(&dir, "hackclub.hindsight"));

        // Uninstalled but not yet deleted by the editor.
        std::fs::write(
            dir.join(".obsolete"),
            r#"{"hackclub.hindsight-0.2.0":true}"#,
        )
        .unwrap();
        assert!(!has_extension(&dir, "hackclub.hindsight"));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hindsight-connect-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn exe() -> PathBuf {
        PathBuf::from(r"C:\Users\Some One\AppData\Local\Hindsight\hindsight-daemon.exe")
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Every hook command in the settings, by event.
    fn commands(settings: &Value) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (event, groups) in settings["hooks"].as_object().into_iter().flatten() {
            for group in groups.as_array().unwrap() {
                for hook in group["hooks"].as_array().unwrap() {
                    out.push((event.clone(), hook["command"].as_str().unwrap().to_string()));
                }
            }
        }
        out
    }

    #[test]
    fn copilot_hooks_are_a_file_of_ours_and_leave_without_a_trace() {
        let dir = temp_dir("copilot");
        let hooks = dir.join("hooks");
        let ours = hooks.join("hindsight.json");

        // Not installed: nothing is made.
        let absent = dir.join("absent");
        assert_eq!(
            connect_copilot_hooks(&absent, false, &exe()).unwrap(),
            Outcome::NotInstalled
        );
        assert!(!absent.exists());
        assert_eq!(
            disconnect_copilot_hooks(&absent, false).unwrap(),
            Outcome::NotInstalled
        );

        assert!(matches!(
            connect_copilot_hooks(&dir, true, &exe()).unwrap(),
            Outcome::Connected(_)
        ));
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&ours).unwrap()).unwrap();
        assert_eq!(written["version"], 1);
        let events = written["hooks"].as_object().unwrap();
        let (bash, powershell) = copilot_hook_commands(&exe());
        assert_eq!(
            bash,
            "\"C:/Users/Some One/AppData/Local/Hindsight/hindsight-daemon.exe\" emit --source copilot"
        );
        assert_eq!(
            powershell,
            r"& 'C:\Users\Some One\AppData\Local\Hindsight\hindsight-daemon.exe' emit --source copilot"
        );
        for (event, list) in events {
            let hook = &list[0];
            assert_eq!(hook["type"], "command", "{event}");
            assert_eq!(hook["bash"], bash.as_str(), "{event}");
            assert_eq!(hook["powershell"], powershell.as_str(), "{event}");
            assert!(
                hook["timeoutSec"].as_u64().is_some_and(|t| t <= 10),
                "{event}"
            );
            // Every event we ask Copilot for is one the daemon turns into something.
            let payload = serde_json::json!({"hook_event_name": event,
                "prompt": "x", "tool_name": "t", "session_id": "s"});
            assert!(
                crate::copilot::translate(&payload)
                    .hook_event_name
                    .is_some(),
                "{event}"
            );
        }
        assert_eq!(events.len(), 4);

        assert_eq!(
            connect_copilot_hooks(&dir, true, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );
        // The daemon moved: the file follows it.
        let moved = PathBuf::from("/home/me/.local/bin/hindsight-daemon");
        assert!(matches!(
            connect_copilot_hooks(&dir, true, &moved).unwrap(),
            Outcome::Connected(_)
        ));
        assert!(std::fs::read_to_string(&ours)
            .unwrap()
            .contains("/home/me/.local/bin/hindsight-daemon"));

        // Hooks of yours in the same folder are never touched.
        let yours = hooks.join("lint.json");
        std::fs::write(&yours, r#"{"version":1,"hooks":{}}"#).unwrap();
        assert!(matches!(
            disconnect_copilot_hooks(&dir, true).unwrap(),
            Outcome::Disconnected(_)
        ));
        assert!(!ours.exists());
        assert!(yours.exists());
        assert_eq!(
            disconnect_copilot_hooks(&dir, true).unwrap(),
            Outcome::NotConnected
        );

        // A file of that name that isn't ours is left alone, both ways.
        std::fs::write(&ours, r#"{"version":1,"hooks":{}}"#).unwrap();
        assert!(matches!(
            connect_copilot_hooks(&dir, true, &exe()).unwrap(),
            Outcome::Skipped(_)
        ));
        assert_eq!(
            disconnect_copilot_hooks(&dir, true).unwrap(),
            Outcome::NotConnected
        );
        assert_eq!(
            std::fs::read_to_string(&ours).unwrap(),
            r#"{"version":1,"hooks":{}}"#
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_hooks_sit_beside_yours_and_leave_without_a_trace() {
        let dir = temp_dir("cursor");
        assert_eq!(
            connect_cursor_hooks(&dir, false, &exe()).unwrap(),
            Outcome::NotInstalled
        );
        // Installed but never run: there's no `~/.cursor` yet, and connecting makes it.
        let fresh = dir.join("fresh");
        let outcome = connect_cursor_hooks(&fresh, true, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");
        assert!(fresh.join("hooks.json").is_file());

        let path = dir.join("hooks.json");
        let theirs = serde_json::json!({
            "version": 1,
            "hooks": {
                "stop": [{ "command": "./hooks/audit.sh" }],
                "afterShellExecution": [{ "command": "./hooks/log.sh" }],
                // An old hook of ours on an event we don't use any more.
                "afterAgentThought": [{ "command": "hindsight-daemon emit --source cursor-agent" }]
            }
        });
        std::fs::write(&path, theirs.to_string()).unwrap();
        let outcome = connect_cursor_hooks(&dir, true, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");

        // Cursor runs hooks through PowerShell on Windows.
        let ours = cursor_hook_command(&exe(), true);
        assert_eq!(
            ours,
            r"& 'C:\Users\Some One\AppData\Local\Hindsight\hindsight-daemon.exe' emit --source cursor-agent"
        );
        assert_eq!(
            cursor_hook_command(Path::new("/home/me/.local/bin/hindsight-daemon"), false),
            "\"/home/me/.local/bin/hindsight-daemon\" emit --source cursor-agent"
        );
        // What `connect` wrote on this machine.
        let ours = cursor_hook_command(&exe(), cfg!(windows));
        let settings = read_json(&path);
        let cmds = |s: &Value, event: &str| -> Vec<String> {
            s["hooks"][event]
                .as_array()
                .map(|l| {
                    l.iter()
                        .map(|h| h["command"].as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        for event in [
            "sessionStart",
            "beforeSubmitPrompt",
            "postToolUse",
            "postToolUseFailure",
            "afterFileEdit",
            "afterAgentResponse",
            "afterTabFileEdit",
        ] {
            assert_eq!(
                cmds(&settings, event),
                std::slice::from_ref(&ours),
                "{event}"
            );
        }
        // Yours stay first, ours after.
        assert_eq!(
            cmds(&settings, "stop"),
            ["./hooks/audit.sh".to_string(), ours.clone()]
        );
        assert_eq!(cmds(&settings, "afterShellExecution"), ["./hooks/log.sh"]);
        assert!(settings["hooks"].get("afterAgentThought").is_none());
        assert_eq!(settings["version"], 1);
        assert_eq!(
            connect_cursor_hooks(&dir, true, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );

        // A moved daemon is updated where its hooks are.
        let moved = PathBuf::from(r"D:\Hindsight\hindsight-daemon.exe");
        connect_cursor_hooks(&dir, true, &moved).unwrap();
        let settings = read_json(&path);
        assert_eq!(
            cmds(&settings, "stop"),
            [
                "./hooks/audit.sh".to_string(),
                cursor_hook_command(&moved, cfg!(windows))
            ]
        );

        let outcome = disconnect_cursor_hooks(&dir, true).unwrap();
        assert!(matches!(outcome, Outcome::Disconnected(_)), "{outcome:?}");
        assert_eq!(
            read_json(&path),
            serde_json::json!({
                "version": 1,
                "hooks": {
                    "stop": [{ "command": "./hooks/audit.sh" }],
                    "afterShellExecution": [{ "command": "./hooks/log.sh" }]
                }
            })
        );
        assert_eq!(
            disconnect_cursor_hooks(&dir, true).unwrap(),
            Outcome::NotConnected
        );
        // A file that held only ours goes.
        disconnect_cursor_hooks(&fresh, true).unwrap();
        assert!(!fresh.join("hooks.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_hooks_are_one_entry_of_their_own() {
        let gemini = temp_dir("antigravity");
        assert!(!antigravity_installed(&gemini, false));
        assert!(antigravity_installed(&gemini, true));
        assert_eq!(
            connect_antigravity_hooks(&gemini, false, &exe()).unwrap(),
            Outcome::NotInstalled
        );
        // Gemini CLI's folder alone isn't Antigravity; one that has run is.
        std::fs::create_dir_all(gemini.join("antigravity-ide")).unwrap();
        assert!(antigravity_installed(&gemini, false));

        let path = gemini.join("config").join("hooks.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let theirs = serde_json::json!({
            "lint-checker": {
                "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "command": "./lint.sh" }] }]
            }
        });
        std::fs::write(&path, theirs.to_string()).unwrap();
        let outcome = connect_antigravity_hooks(&gemini, true, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");

        // `cmd /s /c "..."` keeps the quotes, and so does `sh -c`.
        assert_eq!(
            antigravity_hook_command(&exe(), true),
            r#""C:\Users\Some One\AppData\Local\Hindsight\hindsight-daemon.exe" emit --source antigravity-agent"#
        );
        assert_eq!(
            antigravity_hook_command(Path::new("/home/me/.local/bin/hindsight-daemon"), false),
            "\"/home/me/.local/bin/hindsight-daemon\" emit --source antigravity-agent"
        );
        let ours = antigravity_hook_command(&exe(), cfg!(windows));
        let settings = read_json(&path);
        assert_eq!(settings["lint-checker"], theirs["lint-checker"]);
        let hooks = &settings["hindsight"];
        assert_eq!(hooks["PreInvocation"][0]["command"], ours.as_str());
        assert_eq!(hooks["PostToolUse"][0]["matcher"], "*");
        assert_eq!(
            hooks["PostToolUse"][0]["hooks"][0]["command"],
            ours.as_str()
        );
        assert_eq!(hooks["Stop"][0]["command"], ours.as_str());
        assert_eq!(
            connect_antigravity_hooks(&gemini, true, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );

        // A moved daemon is updated.
        let moved = PathBuf::from(r"D:\Hindsight\hindsight-daemon.exe");
        connect_antigravity_hooks(&gemini, true, &moved).unwrap();
        assert_eq!(
            read_json(&path)["hindsight"]["Stop"][0]["command"],
            antigravity_hook_command(&moved, cfg!(windows)).as_str()
        );

        let outcome = disconnect_antigravity_hooks(&gemini, true).unwrap();
        assert!(matches!(outcome, Outcome::Disconnected(_)), "{outcome:?}");
        assert_eq!(read_json(&path), theirs);
        assert_eq!(
            disconnect_antigravity_hooks(&gemini, true).unwrap(),
            Outcome::NotConnected
        );
        // A file that held only ours goes.
        std::fs::remove_file(&path).unwrap();
        connect_antigravity_hooks(&gemini, true, &exe()).unwrap();
        disconnect_antigravity_hooks(&gemini, true).unwrap();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&gemini);
    }

    #[test]
    fn gemini_cli_hooks_sit_beside_yours_and_leave_without_a_trace() {
        let dir = temp_dir("gemini-cli");
        assert_eq!(
            connect_gemini_cli_hooks(&dir, false, &exe()).unwrap(),
            Outcome::NotInstalled
        );
        assert_eq!(
            disconnect_gemini_cli_hooks(&dir, false).unwrap(),
            Outcome::NotInstalled
        );
        // Installed but never run: there's no settings file yet, and connecting makes it.
        let fresh = dir.join("fresh");
        let outcome = connect_gemini_cli_hooks(&fresh, true, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");
        assert!(fresh.join("settings.json").is_file());
        // ... and a file that held only ours goes again.
        let outcome = disconnect_gemini_cli_hooks(&fresh, true).unwrap();
        assert!(matches!(outcome, Outcome::Disconnected(_)), "{outcome:?}");
        assert!(!fresh.join("settings.json").exists());

        let path = dir.join("settings.json");
        let theirs = serde_json::json!({
            "theme": "Dracula",
            "mcpServers": { "docs": { "command": "docs-mcp" } },
            "hooks": {
                "BeforeTool": [{ "matcher": "run_shell_command", "hooks": [
                    { "name": "security-check", "type": "command", "command": "./security.sh" }
                ] }],
                "AfterAgent": [{ "hooks": [
                    { "type": "command", "command": "./notify.sh" },
                    // Named like ours, but it isn't Hindsight's.
                    { "name": "hindsight-notes", "type": "command", "command": "./notes.sh" }
                ] }],
                "SessionEnd": [{ "hooks": [{ "type": "command", "command": "./bye.sh" }] }]
            }
        });
        std::fs::write(&path, theirs.to_string()).unwrap();
        let outcome = connect_gemini_cli_hooks(&dir, true, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");

        // Gemini CLI runs hooks through PowerShell on Windows, and `bash -c` elsewhere.
        assert_eq!(
            gemini_cli_hook_command(&exe(), true),
            r"& 'C:\Users\Some One\AppData\Local\Hindsight\hindsight-daemon.exe' emit --source gemini-cli"
        );
        assert_eq!(
            gemini_cli_hook_command(Path::new("/home/me/.local/bin/hindsight-daemon"), false),
            "\"/home/me/.local/bin/hindsight-daemon\" emit --source gemini-cli"
        );
        let ours = gemini_cli_hook_command(&exe(), cfg!(windows));
        let settings = read_json(&path);
        let hooks_of = |s: &Value, event: &str| -> Vec<Value> {
            s["hooks"][event]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|g| g["hooks"].as_array().unwrap().clone())
                .collect()
        };
        for event in ["BeforeAgent", "BeforeTool", "AfterTool", "AfterAgent"] {
            let mine: Vec<_> = hooks_of(&settings, event)
                .into_iter()
                .filter(is_gemini_cli_hook)
                .collect();
            assert_eq!(mine.len(), 1, "{event}");
            assert_eq!(mine[0]["command"], ours.as_str(), "{event}");
            assert_eq!(mine[0]["name"], "hindsight", "{event}");
            assert_eq!(mine[0]["type"], "command", "{event}");
        }
        // Yours stay, first; the rest of the file is as it was.
        assert_eq!(
            hooks_of(&settings, "BeforeTool")[0]["command"],
            "./security.sh"
        );
        let after_agent = hooks_of(&settings, "AfterAgent");
        assert_eq!(after_agent[0]["command"], "./notify.sh");
        assert_eq!(after_agent[1]["command"], "./notes.sh");
        assert_eq!(
            settings["hooks"]["SessionEnd"],
            theirs["hooks"]["SessionEnd"]
        );
        assert_eq!(settings["theme"], "Dracula");
        assert_eq!(settings["mcpServers"], theirs["mcpServers"]);
        // The file as it was before Hindsight is kept, once.
        assert_eq!(
            std::fs::read_to_string(dir.join("settings.json.before-hindsight")).unwrap(),
            theirs.to_string()
        );

        // Connecting again changes nothing, not even the file's bytes.
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            connect_gemini_cli_hooks(&dir, true, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        // A moved daemon is updated in place, with no second copy.
        let moved = PathBuf::from(r"D:\Hindsight\hindsight-daemon.exe");
        connect_gemini_cli_hooks(&dir, true, &moved).unwrap();
        let settings = read_json(&path);
        let moved_command = gemini_cli_hook_command(&moved, cfg!(windows));
        for event in ["BeforeAgent", "BeforeTool", "AfterTool", "AfterAgent"] {
            let mine: Vec<_> = hooks_of(&settings, event)
                .into_iter()
                .filter(is_gemini_cli_hook)
                .collect();
            assert_eq!(mine.len(), 1, "{event}");
            assert_eq!(mine[0]["command"], moved_command.as_str(), "{event}");
        }

        // An older hook of ours without a name is replaced too, not doubled.
        let mut old = read_json(&path);
        old["hooks"]["AfterTool"][0]["hooks"][0]
            .as_object_mut()
            .unwrap()
            .remove("name");
        std::fs::write(&path, old.to_string()).unwrap();
        connect_gemini_cli_hooks(&dir, true, &moved).unwrap();
        assert_eq!(
            hooks_of(&read_json(&path), "AfterTool")
                .iter()
                .filter(|h| is_gemini_cli_hook(h))
                .count(),
            1
        );

        // Disconnecting takes ours and nothing else, and does it twice without complaint.
        let outcome = disconnect_gemini_cli_hooks(&dir, true).unwrap();
        assert!(matches!(outcome, Outcome::Disconnected(_)), "{outcome:?}");
        assert_eq!(read_json(&path), theirs);
        assert_eq!(
            disconnect_gemini_cli_hooks(&dir, true).unwrap(),
            Outcome::NotConnected
        );

        // A settings file we can't read (Gemini CLI allows comments in it) is left alone.
        let commented = "{\n  // my theme\n  \"theme\": \"Dracula\"\n}\n";
        std::fs::write(&path, commented).unwrap();
        assert!(connect_gemini_cli_hooks(&dir, true, &exe()).is_err());
        assert!(disconnect_gemini_cli_hooks(&dir, true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), commented);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gemini_cli_and_antigravity_share_a_folder_and_leave_each_others_files_alone() {
        let all = ["BeforeAgent", "BeforeTool", "AfterTool", "AfterAgent"];
        let gemini = temp_dir("both");
        let settings = gemini.join("settings.json");
        let config = gemini.join("config");
        let agy_hooks = config.join("hooks.json");
        let cli_installed = |dir: &Path| gemini_cli_installed(dir, false);

        // Antigravity alone: its folders are there, and that isn't Gemini CLI.
        std::fs::create_dir_all(gemini.join("antigravity-ide")).unwrap();
        std::fs::create_dir_all(gemini.join("antigravity-cli")).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(gemini.join("bin")).unwrap();
        assert!(antigravity_installed(&gemini, false));
        assert!(!cli_installed(&gemini));
        assert_eq!(
            connect_gemini_cli_hooks(&gemini, cli_installed(&gemini), &exe()).unwrap(),
            Outcome::NotInstalled
        );
        assert!(
            !settings.exists(),
            "Gemini CLI's file made for Antigravity alone"
        );
        let theirs_agy = serde_json::json!({
            "lint-checker": { "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "command": "./lint.sh" }] }] }
        });
        std::fs::write(&agy_hooks, theirs_agy.to_string()).unwrap();
        let outcome = connect_antigravity_hooks(&gemini, true, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");
        let agy_after_connect = std::fs::read(&agy_hooks).unwrap();
        // Disconnecting Gemini CLI from an Antigravity-only folder touches nothing.
        assert_eq!(
            disconnect_gemini_cli_hooks(&gemini, false).unwrap(),
            Outcome::NotInstalled
        );
        assert_eq!(std::fs::read(&agy_hooks).unwrap(), agy_after_connect);

        // Both: Gemini CLI has run too, and has hooks of its own.
        let theirs_cli = serde_json::json!({
            "theme": "Dracula",
            "hooks": { "AfterTool": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "./audit.sh" }] }] }
        });
        std::fs::write(&settings, theirs_cli.to_string()).unwrap();
        assert!(cli_installed(&gemini));
        assert!(antigravity_installed(&gemini, false));
        let outcome = connect_gemini_cli_hooks(&gemini, true, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");
        // Antigravity's file didn't change a byte, and Gemini CLI's names only its events.
        assert_eq!(std::fs::read(&agy_hooks).unwrap(), agy_after_connect);
        let cli = read_json(&settings);
        assert!(cli.get("hindsight").is_none());
        assert_eq!(cli["hooks"].as_object().unwrap().len(), all.len());
        let agy = read_json(&agy_hooks);
        assert_eq!(agy["lint-checker"], theirs_agy["lint-checker"]);
        assert!(agy["hindsight"]["Stop"][0]["command"]
            .as_str()
            .unwrap()
            .contains("antigravity-agent"));
        // Each reconnects without touching the other.
        let cli_bytes = std::fs::read(&settings).unwrap();
        assert_eq!(
            connect_antigravity_hooks(&gemini, true, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );
        assert_eq!(
            connect_gemini_cli_hooks(&gemini, true, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );
        assert_eq!(std::fs::read(&settings).unwrap(), cli_bytes);
        assert_eq!(std::fs::read(&agy_hooks).unwrap(), agy_after_connect);

        // Disconnecting one leaves the other exactly as it was.
        let outcome = disconnect_gemini_cli_hooks(&gemini, true).unwrap();
        assert!(matches!(outcome, Outcome::Disconnected(_)), "{outcome:?}");
        assert_eq!(read_json(&settings), theirs_cli);
        assert_eq!(std::fs::read(&agy_hooks).unwrap(), agy_after_connect);
        connect_gemini_cli_hooks(&gemini, true, &exe()).unwrap();
        let cli_bytes = std::fs::read(&settings).unwrap();
        let outcome = disconnect_antigravity_hooks(&gemini, true).unwrap();
        assert!(matches!(outcome, Outcome::Disconnected(_)), "{outcome:?}");
        assert_eq!(read_json(&agy_hooks), theirs_agy);
        assert_eq!(std::fs::read(&settings).unwrap(), cli_bytes);

        // Gemini CLI alone: nothing of Antigravity's is there, and none is made.
        let alone = temp_dir("cli-alone");
        std::fs::write(alone.join("settings.json"), "{}").unwrap();
        assert!(gemini_cli_installed(&alone, false));
        assert!(!antigravity_installed(&alone, false));
        connect_gemini_cli_hooks(&alone, true, &exe()).unwrap();
        assert!(!antigravity_installed(&alone, false));
        assert!(!alone.join("config").exists());
        assert_eq!(
            connect_antigravity_hooks(&alone, antigravity_installed(&alone, false), &exe())
                .unwrap(),
            Outcome::NotInstalled
        );
        // Its command alone, before it has ever run, is enough.
        assert!(gemini_cli_installed(&temp_dir("empty"), true));
        let _ = std::fs::remove_dir_all(&gemini);
        let _ = std::fs::remove_dir_all(&alone);
    }

    #[test]
    fn hook_command_quotes_and_uses_forward_slashes() {
        assert_eq!(
            hook_command(&exe()),
            "\"C:/Users/Some One/AppData/Local/Hindsight/hindsight-daemon.exe\" emit --source claude-code"
        );
        assert!(is_our_hook(
            &serde_json::json!({ "command": hook_command(&exe()) })
        ));
        assert!(is_our_hook(
            &serde_json::json!({ "command": "hindsight-daemon emit --source claude-code" })
        ));
        assert!(!is_our_hook(
            &serde_json::json!({ "command": "npx prettier --write" })
        ));
    }

    #[test]
    fn claude_hooks_are_merged_replaced_and_removed() {
        let dir = temp_dir("claude");
        let path = dir.join("settings.json");
        // Someone's settings: their own options, their own hook on an event we also use, and
        // the hand-installed `hindsight-daemon` hooks from the adapter README.
        let original = serde_json::json!({
            "model": "opus",
            "hooks": {
                "PostToolUse": [
                    { "matcher": "Edit", "hooks": [{ "type": "command", "command": "npx prettier --write" }] },
                    { "matcher": "*", "hooks": [{ "type": "command", "command": "hindsight-daemon emit --source claude-code", "timeout": 5 }] }
                ],
                "Stop": [
                    { "hooks": [{ "type": "command", "command": "hindsight-daemon emit --source claude-code", "timeout": 5 }] }
                ]
            }
        });
        std::fs::write(&path, serde_json::to_string_pretty(&original).unwrap()).unwrap();

        let outcome = connect_claude(&dir, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");
        let settings = read_json(&path);
        assert_eq!(settings["model"], "opus");
        let cmds = commands(&settings);
        let ours = hook_command(&exe());
        for event in [
            "UserPromptSubmit",
            "PostToolUse",
            "PostToolUseFailure",
            "Stop",
            "SessionStart",
        ] {
            let n = cmds
                .iter()
                .filter(|(e, c)| e == event && *c == ours)
                .count();
            assert_eq!(n, 1, "{event}: {cmds:?}");
        }
        assert!(cmds
            .iter()
            .any(|(e, c)| e == "PostToolUse" && c == "npx prettier --write"));
        assert!(!cmds.iter().any(|(_, c)| c.starts_with("hindsight-daemon")));
        // The file as it was is kept once.
        let backup = dir.join("settings.json.before-hindsight");
        assert_eq!(read_json(&backup), original);

        assert_eq!(
            connect_claude(&dir, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );

        let outcome = disconnect_claude(&dir).unwrap();
        assert!(matches!(outcome, Outcome::Disconnected(_)), "{outcome:?}");
        let settings = read_json(&path);
        assert_eq!(
            settings,
            serde_json::json!({
                "model": "opus",
                "hooks": {
                    "PostToolUse": [
                        { "matcher": "Edit", "hooks": [{ "type": "command", "command": "npx prettier --write" }] }
                    ]
                }
            })
        );
        assert_eq!(disconnect_claude(&dir).unwrap(), Outcome::NotConnected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_hooks_sit_beside_yours_and_leave_without_a_trace() {
        let dir = temp_dir("codex");
        assert_eq!(
            connect_codex(&dir.join("nope"), &exe()).unwrap(),
            Outcome::NotInstalled
        );
        let path = dir.join("hooks.json");
        let theirs = serde_json::json!({
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "notify-send done" }] }]
            }
        });
        std::fs::write(&path, theirs.to_string()).unwrap();

        let outcome = connect_codex(&dir, &exe()).unwrap();
        assert!(matches!(outcome, Outcome::Connected(_)), "{outcome:?}");
        let settings = read_json(&path);
        let (ours, ours_windows) = codex_hook_commands(&exe());
        // Codex hands `commandWindows` to `powershell.exe -Command`.
        assert_eq!(
            ours_windows,
            r"& 'C:\Users\Some One\AppData\Local\Hindsight\hindsight-daemon.exe' emit --source codex"
        );
        assert_eq!(
            codex_hook_commands(Path::new(r"C:\Users\O'Neil\hindsight-daemon.exe")).1,
            r"& 'C:\Users\O''Neil\hindsight-daemon.exe' emit --source codex"
        );
        let cmds = commands(&settings);
        for event in [
            "UserPromptSubmit",
            "PostToolUse",
            "PostModelRequest",
            "Stop",
            "Interrupt",
        ] {
            assert_eq!(
                cmds.iter()
                    .filter(|(e, c)| e == event && *c == ours)
                    .count(),
                1,
                "{event}: {cmds:?}"
            );
        }
        assert!(cmds
            .iter()
            .any(|(e, c)| e == "Stop" && c == "notify-send done"));
        for group in settings["hooks"]["PostToolUse"].as_array().unwrap() {
            assert_eq!(group["hooks"][0]["commandWindows"], ours_windows.as_str());
        }

        // Unchanged hooks keep the trust Codex gave them, so nothing is rewritten.
        assert_eq!(
            connect_codex(&dir, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );
        assert!(matches!(
            disconnect_codex(&dir).unwrap(),
            Outcome::Disconnected(_)
        ));
        assert_eq!(read_json(&path), theirs);
        assert_eq!(disconnect_codex(&dir).unwrap(), Outcome::NotConnected);

        // A file that held only ours is removed.
        std::fs::remove_file(&path).unwrap();
        connect_codex(&dir, &exe()).unwrap();
        disconnect_codex(&dir).unwrap();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_hooks_never_move_so_codex_keeps_trusting_them() {
        let dir = temp_dir("codex-place");
        let path = dir.join("hooks.json");
        // Ours from an older install at group 1 of `Stop`, behind one of yours, with one of
        // yours added after it since, and a stray duplicate of ours further down.
        let old = r"C:\Old\hindsight-daemon.exe";
        let file = serde_json::json!({
            "hooks": {
                "Stop": [
                    { "hooks": [{ "type": "command", "command": "notify-send done" }] },
                    { "hooks": [{ "type": "command", "command": format!("\"{old}\" emit --source codex") }] },
                    { "hooks": [{ "type": "command", "command": "say finished" }] },
                    { "hooks": [{ "type": "command", "command": "hindsight-daemon emit --source codex" }] }
                ],
                "SessionStart": [
                    { "hooks": [{ "type": "command", "command": "hindsight-daemon emit --source codex" }] }
                ]
            }
        });
        std::fs::write(&path, file.to_string()).unwrap();

        connect_codex(&dir, &exe()).unwrap();
        let settings = read_json(&path);
        let stop = settings["hooks"]["Stop"].as_array().unwrap();
        let (ours, ours_windows) = codex_hook_commands(&exe());
        assert_eq!(stop.len(), 3, "{stop:?}");
        assert_eq!(stop[0]["hooks"][0]["command"], "notify-send done");
        // Still group 1, now with this install's commands.
        assert_eq!(stop[1]["hooks"][0]["command"], ours.as_str());
        assert_eq!(stop[1]["hooks"][0]["commandWindows"], ours_windows.as_str());
        assert_eq!(stop[2]["hooks"][0]["command"], "say finished");
        // An event we don't use any more loses ours.
        assert!(settings["hooks"].get("SessionStart").is_none());
        // Events we hadn't hooked yet get ours at the end.
        assert_eq!(
            settings["hooks"]["Interrupt"][0]["hooks"][0]["command"],
            ours.as_str()
        );
        assert_eq!(
            connect_codex(&dir, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_without_settings_gets_a_new_file_and_loses_it_cleanly() {
        let dir = temp_dir("claude-empty");
        assert!(matches!(
            connect_claude(&dir, &exe()).unwrap(),
            Outcome::Connected(_)
        ));
        assert!(!dir.join("settings.json.before-hindsight").exists());
        disconnect_claude(&dir).unwrap();
        assert_eq!(read_json(&dir.join("settings.json")), serde_json::json!({}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_is_left_alone_when_missing_or_unreadable() {
        let dir = temp_dir("claude-bad");
        let missing = dir.join("nope");
        assert_eq!(
            connect_claude(&missing, &exe()).unwrap(),
            Outcome::NotInstalled
        );
        assert_eq!(disconnect_claude(&missing).unwrap(), Outcome::NotInstalled);

        let path = dir.join("settings.json");
        std::fs::write(&path, "{ \"model\": \"opus\", // a comment\n }").unwrap();
        assert!(connect_claude(&dir, &exe()).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ \"model\": \"opus\", // a comment\n }"
        );

        // A byte order mark is fine.
        std::fs::write(&path, "\u{feff}{\"model\": \"opus\"}").unwrap();
        assert!(matches!(
            connect_claude(&dir, &exe()).unwrap(),
            Outcome::Connected(_)
        ));
        assert_eq!(read_json(&path)["model"], "opus");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_plugin_is_written_once_and_removed() {
        let config = temp_dir("opencode");
        assert!(matches!(
            connect_opencode(&config, &exe()).unwrap(),
            Outcome::Connected(_)
        ));
        let dir = config.join("plugins").join("hindsight");
        assert!(is_our_plugin(&dir));
        assert!(dir.join("src").join("index.ts").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join(OPENCODE_DAEMON_PATH)).unwrap(),
            exe().to_string_lossy()
        );
        assert_eq!(
            connect_opencode(&config, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );
        // A new install location is picked up.
        let moved = PathBuf::from("/opt/hindsight/hindsight-daemon");
        assert!(matches!(
            connect_opencode(&config, &moved).unwrap(),
            Outcome::Connected(_)
        ));

        assert!(matches!(
            disconnect_opencode(&config).unwrap(),
            Outcome::Disconnected(_)
        ));
        assert!(!dir.exists());
        assert_eq!(disconnect_opencode(&config).unwrap(), Outcome::NotConnected);
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn opencode_leaves_other_plugins_and_missing_installs_alone() {
        let config = temp_dir("opencode-other");
        assert_eq!(
            connect_opencode(&config.join("nope"), &exe()).unwrap(),
            Outcome::NotInstalled
        );
        let dir = config.join("plugins").join("hindsight");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"someone-else"}"#).unwrap();
        assert!(matches!(
            connect_opencode(&config, &exe()).unwrap(),
            Outcome::Skipped(_)
        ));
        assert_eq!(disconnect_opencode(&config).unwrap(), Outcome::NotConnected);
        assert!(dir.join("package.json").exists());
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn extension_version_comes_from_its_package_and_listing() {
        let (id, version) = extension_id_version().unwrap();
        assert_eq!(id, "hackclub.hindsight");
        assert!(!version.is_empty());
        let listing = "ms-python.python@2026.1.0\nHackClub.Hindsight@0.2.0\n";
        assert_eq!(
            installed_version(listing, "hackclub.hindsight").as_deref(),
            Some("0.2.0")
        );
        assert_eq!(installed_version("ms-python.python@1.0\n", &id), None);
    }

    #[test]
    fn editors_that_are_not_installed_are_not_touched() {
        let home = temp_dir("editors");
        for editor in &EDITORS {
            // Neither its data folder nor its command-line tool.
            assert_eq!(
                connect_editor_with(editor, &home, Some(Path::new("x.vsix")), None).unwrap(),
                Outcome::NotInstalled
            );
            assert_eq!(
                disconnect_editor_with(editor, &home, None).unwrap(),
                Outcome::NotInstalled
            );
            // Installed but never run: its tool is there, so it's connected.
            let err = connect_editor_with(
                editor,
                &home,
                Some(Path::new("x.vsix")),
                Some(PathBuf::from("cursor.cmd")),
            )
            .unwrap_err();
            assert!(err.to_string().contains("no extension package"), "{err}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zed_gets_a_daemon_path_its_extension_can_read() {
        let home = temp_dir("zed");
        let zed = home.join("zed");
        let dirs = vec![zed.clone(), home.join("flatpak-zed")];
        assert_eq!(connect_zed(&dirs, &exe()).unwrap(), Outcome::NotInstalled);

        std::fs::create_dir_all(zed.join("extensions").join("installed").join("hindsight"))
            .unwrap();
        assert!(matches!(
            connect_zed(&dirs, &exe()).unwrap(),
            Outcome::Connected(_)
        ));
        let path = zed.join("extensions/work/hindsight/daemon-path");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            exe().to_string_lossy()
        );
        assert_eq!(
            connect_zed(&dirs, &exe()).unwrap(),
            Outcome::AlreadyConnected
        );

        assert!(matches!(
            disconnect_zed(&dirs).unwrap(),
            Outcome::Disconnected(_)
        ));
        assert!(!path.exists());
        assert_eq!(disconnect_zed(&dirs).unwrap(), Outcome::NotConnected);
        let _ = std::fs::remove_dir_all(&home);
    }
}

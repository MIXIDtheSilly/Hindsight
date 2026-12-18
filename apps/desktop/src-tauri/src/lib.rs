//! Hindsight desktop app: tray icon, the Byte popup and the dashboard window.
//!
//! The app is a thin client of the local daemon (`hindsight-daemon run`). It reads the
//! daemon's token file and talks to `127.0.0.1` itself, so the webview never sees the token.
//! An installed app also keeps the daemon running and starts at login (see `supervisor`),
//! and updates itself in the background (see `updates`).

mod focus;
mod pictures;
mod supervisor;
mod updates;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use hindsight_core::api::{
    ByteNextResponse, CheckinRequest, DaemonStatus, NoteRequest, Recap, SnoozeRequest,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tauri::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, State, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use uuid::Uuid;

use crate::supervisor::Supervisor;

/// The name the app starts at login under (Windows' `Run` key). The uninstaller removes the
/// value of this name, so it must stay the product name.
const LOGIN_NAME: &str = "Hindsight";
/// Passed when the app starts at login: it goes straight to the tray.
const AUTOSTART_ARG: &str = "--autostart";
const POLL_INTERVAL: Duration = Duration::from_secs(20);
/// A question takes the keyboard so you can just type the answer, but only once you've
/// stopped typing (and moving the mouse) for this long, so it doesn't catch what you were
/// typing somewhere else.
const TYPING_PAUSE: Duration = Duration::from_millis(1500);
/// How often to look for that pause.
const PAUSE_CHECK: Duration = Duration::from_millis(250);
/// How long to wait for one. The answer is due within minutes, so after this the question
/// shows anyway, without taking the keyboard: click it to answer.
const PAUSE_WAIT: Duration = Duration::from_secs(30);
const WINDOW_MARGIN: i32 = 16;

// ---- Byte prompt ------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// One of Byte's questions: Send records a check-in, Skip records nothing.
    Question,
    /// A note the user chose to write from the tray.
    Note,
    /// A short message with no input (confirmations and errors).
    Info,
}

/// What the Byte window is currently showing. Mirrors `BytePrompt` in `src/lib/api.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BytePrompt {
    pub mode: Mode,
    pub id: Option<Uuid>,
    pub text: String,
    /// `wave`, `happy`, `nerd` or `dumb` (matches `static/byte/byte-<mood>.png`).
    pub mood: String,
    pub project: Option<String>,
}

impl BytePrompt {
    fn info(text: impl Into<String>, mood: &str) -> Self {
        Self {
            mode: Mode::Info,
            id: None,
            text: text.into(),
            mood: mood.into(),
            project: None,
        }
    }

    fn note() -> Self {
        Self {
            mode: Mode::Note,
            id: None,
            text: "What do you want to note?".into(),
            mood: "wave".into(),
            project: None,
        }
    }
}

struct AppState {
    prompt: Mutex<Option<BytePrompt>>,
    client: reqwest::Client,
    /// For requests that can take a while: the first history request rolls up every day.
    slow_client: reqwest::Client,
    supervisor: Supervisor,
}

impl AppState {
    fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        let slow_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_default();
        Self {
            prompt: Mutex::new(None),
            supervisor: Supervisor::new(data_dir()),
            client,
            slow_client,
        }
    }

    fn prompt(&self) -> Option<BytePrompt> {
        self.prompt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_prompt(&self, p: Option<BytePrompt>) {
        *self.prompt.lock().unwrap_or_else(|e| e.into_inner()) = p;
    }
}

// ---- daemon client ------------------------------------------------------------------------

/// Same directory logic as the daemon (`HINDSIGHT_DATA_DIR` overrides the default).
fn data_dir() -> Option<PathBuf> {
    match std::env::var_os("HINDSIGHT_DATA_DIR") {
        Some(p) => Some(PathBuf::from(p)),
        None => directories::ProjectDirs::from("org", "hackclub", "hindsight")
            .map(|d| d.data_local_dir().to_path_buf()),
    }
}

struct Daemon {
    base: String,
    token: String,
}

impl Daemon {
    /// Read the token each time so a daemon restart or token rotation is picked up.
    fn connect() -> Result<Self, String> {
        let dir = data_dir().ok_or("no home directory")?;
        let token = std::fs::read_to_string(dir.join("local-token"))
            .map_err(|_| "the Hindsight daemon has not run yet (start `hindsight-daemon run`)")?;
        Ok(Self {
            base: format!("http://127.0.0.1:{}", supervisor::port()),
            token: token.trim().to_string(),
        })
    }
}

async fn get_json<T: DeserializeOwned>(client: &reqwest::Client, path: &str) -> Result<T, String> {
    let d = Daemon::connect()?;
    client
        .get(format!("{}{path}", d.base))
        .bearer_auth(&d.token)
        .send()
        .await
        .map_err(|_| "cannot reach the Hindsight daemon".to_string())?
        .error_for_status()
        .map_err(|e| format!("daemon error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("bad daemon response: {e}"))
}

async fn post_json<B: Serialize + Sync>(
    client: &reqwest::Client,
    path: &str,
    body: Option<&B>,
) -> Result<(), String> {
    post(client, path, body).await.map(drop)
}

/// POST and read the JSON answer.
async fn post_for<T: DeserializeOwned, B: Serialize + Sync>(
    client: &reqwest::Client,
    path: &str,
    body: Option<&B>,
) -> Result<T, String> {
    post(client, path, body)
        .await?
        .json()
        .await
        .map_err(|e| format!("bad daemon response: {e}"))
}

async fn post<B: Serialize + Sync>(
    client: &reqwest::Client,
    path: &str,
    body: Option<&B>,
) -> Result<reqwest::Response, String> {
    let d = Daemon::connect()?;
    let mut req = client
        .post(format!("{}{path}", d.base))
        .bearer_auth(&d.token);
    if let Some(b) = body {
        req = req.json(b);
    } else {
        req = req.header("content-type", "application/json").body("{}");
    }
    send(req).await
}

/// POST raw bytes (a picture) to the daemon.
async fn post_bytes(
    client: &reqwest::Client,
    path: &str,
    content_type: &str,
    body: Vec<u8>,
) -> Result<reqwest::Response, String> {
    let d = Daemon::connect()?;
    let req = client
        .post(format!("{}{path}", d.base))
        .bearer_auth(&d.token)
        .header("content-type", content_type)
        .body(body);
    send(req).await
}

async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
    let resp = req
        .send()
        .await
        .map_err(|_| "cannot reach the Hindsight daemon".to_string())?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    // The daemon says what went wrong in `{"error": "..."}`; pass that on in its words.
    let status = resp.status();
    let said = resp
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| v["error"].as_str().map(String::from));
    Err(said.unwrap_or_else(|| format!("daemon error: HTTP {status}")))
}

// ---- windows ----------------------------------------------------------------------------------

/// Park the Byte window in the bottom-right corner of the monitor's usable area.
fn position_bottom_right(w: &WebviewWindow) {
    let Ok(Some(monitor)) = w.current_monitor().or_else(|_| w.primary_monitor()) else {
        return;
    };
    let Ok(size) = w.outer_size() else { return };
    let area = monitor.work_area();
    let x = area.position.x + i32::try_from(area.size.width).unwrap_or(0)
        - i32::try_from(size.width).unwrap_or(0)
        - WINDOW_MARGIN;
    let y = area.position.y + i32::try_from(area.size.height).unwrap_or(0)
        - i32::try_from(size.height).unwrap_or(0)
        - WINDOW_MARGIN;
    let _ = w.set_position(PhysicalPosition::new(x, y));
}

/// Byte is a layer-shell surface that the compositor keeps in the corner (`anchor_byte`).
static BYTE_ANCHORED: AtomicBool = AtomicBool::new(false);
/// The anchored Byte has been shown before (`show_again_later`).
static BYTE_SHOWN_ONCE: AtomicBool = AtomicBool::new(false);

/// The first time the anchored Byte is shown, GTK maps it but never paints it, so it stays
/// invisible; every later show paints. (A plain GTK layer window doesn't do this; something
/// in how Tauri sets its windows up does.) So the first time, show it once more, after the
/// compositor has answered. Nothing was drawn, so nothing flickers.
#[cfg(target_os = "linux")]
fn show_again_later(w: WebviewWindow, focus: bool) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let target = w.clone();
        let _ = w.run_on_main_thread(move || {
            use gtk::prelude::{GtkWindowExt, WidgetExt};
            // Dismissed meanwhile: leave it hidden.
            let Some(gtk) = target.gtk_window().ok().filter(|g| g.is_visible()) else {
                return;
            };
            gtk.hide();
            gtk.show_all();
            if focus {
                gtk.present();
            }
        });
    });
}

#[cfg(not(target_os = "linux"))]
fn show_again_later(_w: WebviewWindow, _focus: bool) {}

/// Wayland doesn't let a window move itself, so `position_bottom_right` does nothing there
/// and the compositor centres Byte. Where it supports layer shell (KDE, Sway, Hyprland; not
/// GNOME), Byte becomes a layer surface anchored to the bottom-right corner instead, above
/// other windows and clear of panels. Must run before Byte is first shown. True if it did.
#[cfg(target_os = "linux")]
fn anchor_byte(w: &WebviewWindow) -> bool {
    use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
    if !gtk_layer_shell::is_supported() {
        return false;
    }
    let Ok(gtk) = w.gtk_window() else {
        return false;
    };
    gtk.init_layer_shell();
    gtk.set_namespace("hindsight-byte");
    gtk.set_layer(Layer::Overlay);
    for edge in [Edge::Right, Edge::Bottom] {
        gtk.set_anchor(edge, true);
        gtk.set_layer_shell_margin(edge, WINDOW_MARGIN);
    }
    // Answering needs the keyboard; Byte gets it when shown or clicked, like a window.
    gtk.set_keyboard_mode(KeyboardMode::OnDemand);
    true
}

#[cfg(not(target_os = "linux"))]
fn anchor_byte(_w: &WebviewWindow) -> bool {
    false
}

/// Show Byte. Notes and questions take the keyboard; confirmations must not steal it.
fn show_byte(app: &AppHandle, prompt: BytePrompt) {
    let focus = prompt.mode != Mode::Info;
    present_byte(app, prompt, focus);
}

/// Show Byte, taking the keyboard if `focus`.
fn present_byte(app: &AppHandle, prompt: BytePrompt, focus: bool) {
    app.state::<AppState>().set_prompt(Some(prompt.clone()));
    let Some(w) = app.get_webview_window("byte") else {
        return;
    };
    if !BYTE_ANCHORED.load(Ordering::Relaxed) {
        position_bottom_right(&w);
    }
    let _ = app.emit_to("byte", "byte:prompt", &prompt);
    focus::remember();
    let _ = w.show();
    if focus {
        let _ = w.set_focus();
    }
    if BYTE_ANCHORED.load(Ordering::Relaxed) && !BYTE_SHOWN_ONCE.swap(true, Ordering::Relaxed) {
        show_again_later(w, focus);
    }
}

fn hide_byte(app: &AppHandle) {
    app.state::<AppState>().set_prompt(None);
    // Before hiding: hiding first would hand the keyboard to the dashboard (if it's open),
    // which could flash to the front before focus goes back.
    focus::give_back();
    if let Some(w) = app.get_webview_window("byte") {
        let _ = w.hide();
    }
}

/// How long since the last key press or mouse move, where the OS can say.
#[cfg(any(windows, target_os = "macos"))]
fn idle_time() -> Option<Duration> {
    let idle = user_idle::UserIdle::get_time().ok()?;
    Some(Duration::from_millis(
        u64::try_from(idle.as_milliseconds()).ok()?,
    ))
}

/// Linux has no one way to read it (X11, and each Wayland desktop its own), so Byte asks
/// straight away there, as it always has.
#[cfg(not(any(windows, target_os = "macos")))]
fn idle_time() -> Option<Duration> {
    None
}

/// Wait until Byte can ask: nothing else is showing (a note being written) and you've paused
/// for `TYPING_PAUSE`. True if it may take the keyboard; false if you were still busy after
/// `PAUSE_WAIT`, so it should show without.
async fn wait_to_ask(app: &AppHandle) -> bool {
    let start = tokio::time::Instant::now();
    loop {
        let free = app.state::<AppState>().prompt().is_none();
        let paused = idle_time().is_none_or(|idle| idle >= TYPING_PAUSE);
        if free && paused {
            return true;
        }
        if free && start.elapsed() >= PAUSE_WAIT {
            return false;
        }
        tokio::time::sleep(PAUSE_CHECK).await;
    }
}

/// macOS: whether the app is in the Dock now. It launches as a regular app, so it starts in.
#[cfg(target_os = "macos")]
static IN_DOCK: AtomicBool = AtomicBool::new(true);

/// macOS: while the dashboard is open the app is a regular one (Dock icon, Cmd-Tab, menu bar);
/// with only the tray and Byte it keeps out of the Dock. Only real changes go through: taking
/// the app out and putting it straight back (as an ordinary launch would) leaves the Dock with
/// a tile of no width, so the app looks missing from it.
#[cfg(target_os = "macos")]
fn set_in_dock(app: &AppHandle, on: bool) {
    if IN_DOCK.swap(on, Ordering::Relaxed) == on {
        return;
    }
    let policy = if on {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    };
    let _ = app.set_activation_policy(policy);
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        #[cfg(target_os = "macos")]
        set_in_dock(app, true);
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

// ---- commands (called from the webview) ----------------------------------------------------------

#[tauri::command]
fn get_byte_prompt(state: State<'_, AppState>) -> Option<BytePrompt> {
    state.prompt()
}

/// Send the user's text: records a check-in (question) or a note, then hides Byte.
#[tauri::command]
async fn byte_submit(
    app: AppHandle,
    state: State<'_, AppState>,
    text: String,
) -> Result<(), String> {
    let Some(prompt) = state.prompt() else {
        return Ok(());
    };
    let result = match prompt.mode {
        Mode::Question => {
            let body = CheckinRequest {
                question_id: prompt.id,
                skipped: false,
                answer: text,
            };
            post_json(&state.client, "/v1/checkins", Some(&body)).await
        }
        Mode::Note => post_json(&state.client, "/v1/notes", Some(&NoteRequest { text })).await,
        Mode::Info => Ok(()),
    };
    match result {
        Ok(()) => hide_byte(&app),
        // Keep the user informed instead of silently dropping what they wrote.
        Err(e) => show_byte(
            &app,
            BytePrompt::info(format!("Could not save that: {e}"), "dumb"),
        ),
    }
    Ok(())
}

/// Skip a question. A skip earns no time but stops Byte from asking again this window.
#[tauri::command]
async fn byte_skip(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if let Some(prompt) = state.prompt() {
        if prompt.mode == Mode::Question {
            let body = CheckinRequest {
                question_id: prompt.id,
                skipped: true,
                answer: String::new(),
            };
            // Best effort: a failed skip must never trap the user in the popup.
            let _ = post_json(&state.client, "/v1/checkins", Some(&body)).await;
        }
    }
    hide_byte(&app);
    Ok(())
}

#[tauri::command]
fn byte_dismiss(app: AppHandle) {
    hide_byte(&app);
}

#[tauri::command]
async fn get_recap(state: State<'_, AppState>) -> Result<Recap, String> {
    get_json(&state.client, "/v1/recap/today").await
}

/// Every day since tracking started, rolled up by the daemon. Passed through untouched;
/// its shape is `History` in `src/lib/api.ts`.
#[tauri::command]
async fn get_history(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    get_json(&state.slow_client, "/v1/history").await
}

/// What feeds Hindsight and whether it's working (`Connection[]` in `src/lib/api.ts`).
#[tauri::command]
async fn get_connections(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    get_json(&state.slow_client, "/v1/connections").await
}

/// The agents that can write day summaries on this computer (`SummaryAgents` in
/// `src/lib/api.ts`). Slow the first time: each CLI is started once to see it's there.
#[tauri::command]
async fn get_summary_agents(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    get_json(&state.slow_client, "/v1/summary-agents").await
}

/// Mirrors `Settings` in the daemon and `src/lib/api.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashboardSettings {
    pub plan_monthly_usd: Option<f64>,
    pub summaries: bool,
    pub upload_pictures: bool,
    /// Which agent writes the summaries; `None` (sent as `null`) is the one you use most.
    #[serde(default)]
    pub summary_agent: Option<String>,
}

#[tauri::command]
async fn set_settings(
    state: State<'_, AppState>,
    settings: DashboardSettings,
) -> Result<(), String> {
    post_json(&state.client, "/v1/settings", Some(&settings)).await
}

// ---- profile and computers (daemon `profile.rs`, which asks the server) --------------------

/// Send a request to the daemon and read its JSON answer (null for an empty one).
async fn request(
    client: &reqwest::Client,
    method: reqwest::Method,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let d = Daemon::connect()?;
    let mut req = client
        .request(method, format!("{}{path}", d.base))
        .bearer_auth(&d.token);
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = send(req).await?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("bad daemon response: {e}"))?;
    if bytes.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("bad daemon response: {e}"))
}

/// Your profile (`Profile` in `src/lib/api.ts`).
#[tauri::command]
async fn get_profile(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    request(
        &state.slow_client,
        reqwest::Method::GET,
        "/v1/profile",
        None,
    )
    .await
}

/// Change what `change` names (`ProfileChange`); answers with the new profile.
#[tauri::command]
async fn set_profile(
    state: State<'_, AppState>,
    change: serde_json::Value,
) -> Result<serde_json::Value, String> {
    request(
        &state.slow_client,
        reqwest::Method::PATCH,
        "/v1/profile",
        Some(&change),
    )
    .await
}

/// Copy the Slack name and picture onto the profile again.
#[tauri::command]
async fn refresh_slack(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    request(
        &state.slow_client,
        reqwest::Method::POST,
        "/v1/profile/slack",
        None,
    )
    .await
}

/// Every computer signed in to the account (`Device[]`).
#[tauri::command]
async fn get_devices(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    request(
        &state.slow_client,
        reqwest::Method::GET,
        "/v1/devices",
        None,
    )
    .await
}

#[tauri::command]
async fn rename_device(state: State<'_, AppState>, id: String, name: String) -> Result<(), String> {
    let path = format!("/v1/devices/{}", uuid_part(&id)?);
    let body = serde_json::json!({ "name": name });
    request(
        &state.slow_client,
        reqwest::Method::PATCH,
        &path,
        Some(&body),
    )
    .await
    .map(drop)
}

/// Sign another computer out.
#[tauri::command]
async fn revoke_device(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let path = format!("/v1/devices/{}", uuid_part(&id)?);
    request(&state.slow_client, reqwest::Method::DELETE, &path, None)
        .await
        .map(drop)
}

/// Where the app is downloaded: the GitHub releases, for every platform.
const DOWNLOAD_URL: &str = "https://github.com/hackclub/Hindsight/releases";

/// Open the download page in the browser (Settings > Setup). Only this one address, so the
/// page can't open anything else through it.
#[tauri::command]
fn open_download() -> Result<(), String> {
    open::that_detached(DOWNLOAD_URL).map_err(|e| format!("couldn’t open the browser: {e}"))
}

/// A device id, checked before it goes into a path.
fn uuid_part(id: &str) -> Result<&str, String> {
    let ok = id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    ok.then_some(id)
        .ok_or_else(|| "not a device id".to_string())
}

#[tauri::command]
async fn get_status(state: State<'_, AppState>) -> Result<DaemonStatus, String> {
    get_json(&state.client, "/v1/status").await
}

/// Mirrors `DaemonInfo` in `src/lib/api.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    /// The app keeps the daemon running (an installed app).
    pub managed: bool,
    /// How to run the daemon in a terminal, e.g. for `login`.
    pub command: String,
    /// Why the daemon last failed to start or stopped, if it did.
    pub problem: Option<String>,
}

#[tauri::command]
fn daemon_info(state: State<'_, AppState>) -> DaemonInfo {
    DaemonInfo {
        managed: state.supervisor.manages(),
        command: state.supervisor.cli_command(),
        problem: state.supervisor.problem(),
    }
}

/// Start the daemon now if the app manages it and it isn't running, even if it was started
/// moments ago. True if it was started.
#[tauri::command]
fn start_daemon(state: State<'_, AppState>) -> Result<bool, String> {
    state.supervisor.start_now()
}

/// Open Byte in note mode (the dashboard's "Write a note").
#[tauri::command]
fn open_note(app: AppHandle) {
    show_byte(&app, BytePrompt::note());
}

/// The dashboard's "Take snapshot": the page shows the result itself, so Byte stays quiet.
#[tauri::command]
async fn take_snapshot(app: AppHandle) -> Result<SnapshotTaken, String> {
    snapshot(&app).await
}

/// Upload one snapshot's picture and have the server verify it against the commitment its
/// snapshot carries: how a picture kept on this computer is shown.
#[tauri::command]
async fn verify_snapshot_picture(state: State<'_, AppState>, ts: i64) -> Result<(), String> {
    // A full-size picture goes to the server on the way, so the slow client.
    post_json::<()>(
        &state.slow_client,
        &format!("/v1/snapshots/{ts}/reveal"),
        None,
    )
    .await
}

/// The times of the snapshots that have a picture on this computer.
#[tauri::command]
fn snapshot_pictures() -> Vec<i64> {
    pictures::list()
}

#[tauri::command]
fn delete_snapshot_picture(ts: i64) -> Result<(), String> {
    pictures::delete(ts)
}

#[tauri::command]
async fn snooze_byte(app: AppHandle, minutes: u32) {
    snooze(&app, minutes).await;
}

// ---- account: Settings' sign in, sign out and sync now (daemon `account.rs`) -------------

/// Ask the server for a sign-in code; the daemon opens its page in the browser. Returns
/// `LoginState` in `src/lib/api.ts`.
#[tauri::command]
async fn login_start(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    post_for(
        &state.slow_client,
        "/v1/login",
        Some(&serde_json::json!({ "open_browser": true })),
    )
    .await
}

#[tauri::command]
async fn login_state(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    get_json(&state.client, "/v1/login").await
}

/// Open the approval page of the sign in under way again.
#[tauri::command]
async fn login_open(state: State<'_, AppState>) -> Result<(), String> {
    post_json::<()>(&state.client, "/v1/login/open", None).await
}

#[tauri::command]
async fn login_cancel(state: State<'_, AppState>) -> Result<(), String> {
    post_json::<()>(&state.client, "/v1/login/cancel", None).await
}

/// Upload what's waiting, end this computer's key and forget it. Returns `SignedOut`.
#[tauri::command]
async fn logout(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    post_for::<serde_json::Value, ()>(&state.slow_client, "/v1/logout", None).await
}

/// Upload now. Returns `SyncResult`.
#[tauri::command]
async fn sync_now(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    post_for::<serde_json::Value, ()>(&state.slow_client, "/v1/sync", None).await
}

/// Whether the app starts at login; `None` when it can't (a development build).
/// One tool's line from `hindsight-daemon connect` (`ToolSetup` in `src/lib/api.ts`).
#[derive(Debug, Clone, PartialEq, Serialize)]
struct ToolSetup {
    /// As `connect` names it: `Claude Code`, `Cursor agent`, `VS Code`, ...
    tool: String,
    /// `connected`, `missing` (not installed), `skipped` (left alone, says why) or `failed`.
    state: &'static str,
    detail: Option<String>,
}

/// The tools `connect` prints, longest first so `Cursor agent` isn't read as `Cursor`.
const CONNECT_TOOLS: [&str; 11] = [
    "Copilot",
    "Antigravity agent",
    "Cursor agent",
    "Antigravity",
    "Claude Code",
    "Gemini CLI",
    "OpenCode",
    "VS Code",
    "Cursor",
    "Codex",
    "Zed",
];

/// `connect` prints `{tool:<17} {outcome}` per tool (`report` in the daemon's connect.rs).
fn parse_connect(out: &str) -> Vec<ToolSetup> {
    out.lines()
        .filter_map(|line| {
            let tool = CONNECT_TOOLS.iter().find(|t| {
                line.strip_prefix(**t)
                    .is_some_and(|rest| rest.starts_with(' '))
            })?;
            let outcome = line[tool.len()..].trim();
            let (state, detail) =
                if outcome == "already connected" || outcome.starts_with("connected") {
                    ("connected", None)
                } else if outcome == "not installed" {
                    ("missing", None)
                } else if let Some(why) = outcome.strip_prefix("skipped: ") {
                    ("skipped", Some(why.to_string()))
                } else {
                    let why = outcome.strip_prefix("failed: ").unwrap_or(outcome);
                    ("failed", Some(why.to_string()))
                };
            Some(ToolSetup {
                tool: (*tool).to_string(),
                state,
                detail,
            })
        })
        .collect()
}

/// Connect every installed tool now (setup's tools step) and say how each went. None in a
/// development build on a computer without the app installed.
#[tauri::command]
async fn connect_tools(app: AppHandle) -> Result<Option<Vec<ToolSetup>>, String> {
    let vsix = app
        .path()
        .resource_dir()
        .ok()
        .map(|d| d.join("hindsight-vscode.vsix"));
    let handle = app.clone();
    let out = tauri::async_runtime::spawn_blocking(move || {
        handle.state::<AppState>().supervisor.connect_now(vsix)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(out.map(|o| parse_connect(&o)))
}

#[tauri::command]
fn get_start_at_login(app: AppHandle) -> Option<bool> {
    supervisor::installed().then(|| app.autolaunch().is_enabled().unwrap_or(false))
}

/// Turn starting at login on or off; returns the state it ended in.
#[tauri::command]
fn set_start_at_login(app: AppHandle, on: bool) -> Result<bool, String> {
    if !supervisor::installed() {
        return Err("only the installed app can start at login".into());
    }
    Ok(set_login_item(&app, on))
}

/// Mirrors `SnapshotTaken` in `src/lib/api.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotTaken {
    /// The snapshot's time (ms), which names its picture.
    pub ts: i64,
    /// Why there is no picture, when the capture or the save failed.
    pub picture_error: Option<String>,
}

#[derive(Deserialize)]
struct SnapshotRecorded {
    /// Missing from a daemon older than the app; the dashboard matches a picture to its
    /// snapshot within a few seconds, so the app's own clock stands in.
    ts: Option<i64>,
}

/// Capture the screen, then record the snapshot and keep the picture under its time. The
/// daemon gets the full picture with the snapshot and puts a commitment to it on the event,
/// so the picture can be shown later to prove it is the one taken then; the app then saves
/// exactly those bytes. A failed capture still records the snapshot, and says why it has
/// no picture.
async fn snapshot(app: &AppHandle) -> Result<SnapshotTaken, String> {
    let encoded = match pictures::capture(app).await {
        Ok(img) => tauri::async_runtime::spawn_blocking(move || pictures::encode(img))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r),
        Err(e) => Err(e),
    };
    let client = app.state::<AppState>().client.clone();
    let full = encoded.as_ref().map(|p| p.full.clone()).unwrap_or_default();
    let recorded: SnapshotRecorded = post_bytes(&client, "/v1/snapshot", "image/jpeg", full)
        .await?
        .json()
        .await
        .map_err(|e| format!("bad daemon response: {e}"))?;
    let ts = recorded.ts.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    });
    let saved = match encoded {
        Ok(p) => tauri::async_runtime::spawn_blocking(move || pictures::save(ts, &p))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r),
        Err(e) => Err(e),
    };
    Ok(SnapshotTaken {
        ts,
        picture_error: saved.err(),
    })
}

/// The tray's "Add snapshot": Byte confirms or explains the failure.
async fn snapshot_from_tray(app: &AppHandle) {
    let prompt = match snapshot(app).await {
        Ok(SnapshotTaken {
            picture_error: None,
            ..
        }) => BytePrompt::info("Snapshot saved, picture and all.", "happy"),
        Ok(SnapshotTaken {
            picture_error: Some(e),
            ..
        }) => BytePrompt::info(
            format!("Snapshot saved, but without a picture: {e}"),
            "dumb",
        ),
        Err(e) => BytePrompt::info(format!("Could not save snapshot: {e}"), "dumb"),
    };
    let _ = app.emit_to("main", "snapshot:taken", ());
    show_byte(app, prompt);
}

/// Silence Byte for a while; Byte confirms or explains the failure.
async fn snooze(app: &AppHandle, minutes: u32) {
    let client = app.state::<AppState>().client.clone();
    let body = SnoozeRequest { minutes };
    let prompt = match post_json(&client, "/v1/snooze", Some(&body)).await {
        Ok(()) => BytePrompt::info(
            format!("Okay, quiet for {}.", snooze_label(minutes)),
            "wave",
        ),
        Err(e) => BytePrompt::info(format!("Could not snooze: {e}"), "dumb"),
    };
    show_byte(app, prompt);
}

// ---- tray ---------------------------------------------------------------------------------------

fn snooze_label(minutes: u32) -> String {
    match minutes {
        m if m < 60 => format!("{m} minutes"),
        60 => "1 hour".to_string(),
        m => format!("{} hours", m / 60),
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let snapshot = MenuItem::with_id(app, "snapshot", "Take snapshot", true, None::<&str>)?;
    let note = MenuItem::with_id(app, "note", "Write a note", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open Hindsight", true, None::<&str>)?;

    let snooze_items = [30u32, 60, 120]
        .iter()
        .map(|m| {
            MenuItem::with_id(
                app,
                format!("snooze:{m}"),
                snooze_label(*m),
                true,
                None::<&str>,
            )
        })
        .collect::<tauri::Result<Vec<_>>>()?;
    let snooze_refs: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = snooze_items
        .iter()
        .map(|i| i as &dyn tauri::menu::IsMenuItem<tauri::Wry>)
        .collect();
    let snooze = Submenu::with_items(app, "Snooze Byte", true, &snooze_refs)?;

    let quit = MenuItem::with_id(app, "quit", "Quit Hindsight", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&open, &sep, &snapshot, &note, &snooze, &sep2])?;
    // Only an installed app starts at login; a development build would register target/debug.
    if supervisor::installed() {
        let on = app.autolaunch().is_enabled().unwrap_or(false);
        let login =
            CheckMenuItem::with_id(app, "autostart", "Start at login", true, on, None::<&str>)?;
        menu.append(&login)?;
        app.manage(LoginItem(login));
    }
    menu.append(&quit)?;

    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("Hindsight")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(handle_menu);
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn handle_menu(app: &AppHandle, event: MenuEvent) {
    let id = event.id().as_ref().to_string();
    match id.as_str() {
        "snapshot" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move { snapshot_from_tray(&app).await });
        }
        "note" => show_byte(app, BytePrompt::note()),
        "open" => show_main(app),
        "autostart" => toggle_start_at_login(app),
        "quit" => app.exit(0),
        other => {
            let Some(minutes) = other
                .strip_prefix("snooze:")
                .and_then(|m| m.parse::<u32>().ok())
            else {
                return;
            };
            let app = app.clone();
            tauri::async_runtime::spawn(async move { snooze(&app, minutes).await });
        }
    }
}

/// The tray's "Start at login" item.
struct LoginItem(CheckMenuItem<tauri::Wry>);

fn toggle_start_at_login(app: &AppHandle) {
    let on = !app.autolaunch().is_enabled().unwrap_or(false);
    set_login_item(app, on);
}

/// Start at login, or stop; the tray's check and Settings' switch both come here. Returns
/// the state it ended in.
fn set_login_item(app: &AppHandle, on: bool) -> bool {
    let autolaunch = app.autolaunch();
    let result = if on {
        autolaunch.enable()
    } else {
        autolaunch.disable()
    };
    if result.is_ok() {
        if let Some(dir) = data_dir() {
            supervisor::remember_login_choice(&dir, on);
        }
    }
    // Show the real state, whether or not the change worked.
    let now = autolaunch.is_enabled().unwrap_or(false);
    if let Some(item) = app.try_state::<LoginItem>() {
        let _ = item.0.set_checked(now);
    }
    now
}

/// An installed app starts at login unless the user turned that off.
fn ensure_start_at_login(app: &AppHandle) {
    if !supervisor::installed() {
        return;
    }
    let Some(dir) = data_dir() else { return };
    if supervisor::login_disabled_by_user(&dir) {
        return;
    }
    let autolaunch = app.autolaunch();
    if !supervisor::login_registered(LOGIN_NAME, || autolaunch.is_enabled().unwrap_or(false)) {
        if let Err(e) = autolaunch.enable() {
            eprintln!("hindsight-desktop: could not start at login: {e}");
        }
    }
}

// ---- background poller --------------------------------------------------------------------------

/// Ask the daemon every few seconds whether Byte has a question. The daemon decides
/// (snooze, attention window, rate limit); the app just displays.
fn spawn_poller(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut warned = false;
        loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            let state = app.state::<AppState>();
            if state.prompt().is_some() {
                continue; // already showing something
            }
            match get_json::<ByteNextResponse>(&state.client, "/v1/byte/next").await {
                Ok(ByteNextResponse { question: Some(q) }) => {
                    warned = false;
                    // Fetching a question counts as asking it, so it is shown either way.
                    let focus = wait_to_ask(&app).await;
                    present_byte(
                        &app,
                        BytePrompt {
                            mode: Mode::Question,
                            id: Some(q.id),
                            text: q.text,
                            mood: q.mood,
                            project: q.project,
                        },
                        focus,
                    );
                }
                Ok(_) => warned = false,
                Err(e) => {
                    // An installed app restarts a daemon that stopped.
                    if let Err(e) = state.supervisor.ensure_running() {
                        eprintln!("hindsight-desktop: {e}");
                    }
                    if !warned {
                        eprintln!("hindsight-desktop: daemon not reachable yet: {e}");
                        warned = true;
                    }
                }
            }
        }
    });
}

/// After an update the old version's daemon can still be running: macOS and Linux leave it
/// be (the Windows installer stops it). Stop it and start this version's when it is older.
/// Never touches a newer one, such as a developer's own build.
async fn restart_old_daemon(app: AppHandle) {
    let state = app.state::<AppState>();
    if !state.supervisor.manages() {
        return;
    }
    let Ok(status) = get_json::<DaemonStatus>(&state.client, "/v1/status").await else {
        return;
    };
    let ours = env!("CARGO_PKG_VERSION");
    if !updates::is_older(&status.version, ours) {
        return;
    }
    eprintln!(
        "hindsight-desktop: replacing daemon {} with {ours}",
        status.version
    );
    if let Err(e) = post_json(&state.client, "/v1/shutdown", None::<&()>).await {
        eprintln!("hindsight-desktop: the old daemon wouldn't stop: {e}");
        return;
    }
    // Wait for it to let go of its port, then start ours.
    for _ in 0..50 {
        if !supervisor::is_running(supervisor::port()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if let Err(e) = state.supervisor.start_now() {
        eprintln!("hindsight-desktop: {e}");
    }
}

// ---- entry point ----------------------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Opening Hindsight again (Start menu, a shortcut) shows the running one's dashboard
        // instead of starting a second tray icon.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name(LOGIN_NAME)
                .arg(AUTOSTART_ARG)
                .build(),
        )
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(AppState::new())
        .register_uri_scheme_protocol("snapshot", |_ctx, request| {
            pictures::serve(request.uri().path())
        })
        .invoke_handler(tauri::generate_handler![
            get_byte_prompt,
            byte_submit,
            byte_skip,
            byte_dismiss,
            get_recap,
            get_history,
            get_connections,
            get_summary_agents,
            set_settings,
            get_status,
            get_profile,
            set_profile,
            refresh_slack,
            get_devices,
            rename_device,
            revoke_device,
            open_download,
            open_note,
            take_snapshot,
            snapshot_pictures,
            delete_snapshot_picture,
            verify_snapshot_picture,
            snooze_byte,
            daemon_info,
            start_daemon,
            login_start,
            login_state,
            login_open,
            login_cancel,
            logout,
            sync_now,
            get_start_at_login,
            set_start_at_login,
            connect_tools
        ])
        // Closing a window only hides it: the app lives in the tray until "Quit".
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                if window.label() == "byte" {
                    window.app_handle().state::<AppState>().set_prompt(None);
                    focus::give_back(); // before hiding, as in `hide_byte`
                }
                let _ = window.hide();
                #[cfg(target_os = "macos")]
                if window.label() == "main" {
                    set_in_dock(window.app_handle(), false);
                }
            }
        })
        .setup(|app| {
            // The main window is made here rather than from tauri.conf.json so that it can be
            // transparent on Linux only: the frame is off, and nothing there rounds a frameless
            // window's corners, so the page rounds itself (`.frame.rounded`). Windows and
            // macOS round it already.
            let mut main = app
                .config()
                .app
                .windows
                .iter()
                .find(|w| w.label == "main")
                .cloned()
                .ok_or("no main window in tauri.conf.json")?;
            main.transparent = cfg!(target_os = "linux");
            tauri::WebviewWindowBuilder::from_config(app.handle(), &main)?.build()?;
            if let Some(byte) = app.get_webview_window("byte") {
                BYTE_ANCHORED.store(anchor_byte(&byte), Ordering::Relaxed);
            }
            // Started at login, or again after updating itself: stay in the tray. Opened by
            // hand: show the dashboard. (`just_updated` counts once, so ask it only here.)
            let quiet = std::env::args().any(|a| a == AUTOSTART_ARG)
                || data_dir().is_some_and(|d| updates::just_updated(&d));
            // A quiet start is out of the Dock until the dashboard shows (`show_main` puts it
            // back). Opened by hand it stays in, as it launched.
            #[cfg(target_os = "macos")]
            if quiet {
                IN_DOCK.store(false, Ordering::Relaxed);
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
            // The dashboard draws its own title bar. On macOS keep the native traffic lights
            // by bringing the frame back as a transparent overlay instead of going frameless.
            #[cfg(target_os = "macos")]
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_decorations(true);
                let _ = w.set_title_bar_style(tauri::TitleBarStyle::Overlay);
                let _ = w.set_title("");
            }
            if !quiet {
                show_main(app.handle());
            }
            ensure_start_at_login(app.handle());
            let state = app.state::<AppState>();
            if let Err(e) = state.supervisor.ensure_running() {
                eprintln!("hindsight-desktop: {e}");
            }
            let vsix = app
                .path()
                .resource_dir()
                .ok()
                .map(|d| d.join("hindsight-vscode.vsix"));
            state.supervisor.connect_tools(vsix);
            build_tray(app.handle())?;
            spawn_poller(app.handle().clone());
            tauri::async_runtime::spawn(restart_old_daemon(app.handle().clone()));
            updates::spawn(app.handle().clone(), data_dir());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building the Hindsight desktop app")
        .run(|_app, _event| {
            // Clicking the Dock icon (or opening the app from Finder again) shows the dashboard.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event {
                show_main(_app);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_json_matches_the_frontend_contract() {
        let v = serde_json::to_value(BytePrompt::note()).unwrap();
        assert_eq!(v["mode"], "note");
        assert_eq!(v["mood"], "wave");
        assert!(v["id"].is_null());
        assert!(v["project"].is_null());
        assert_eq!(serde_json::to_value(Mode::Question).unwrap(), "question");
        assert_eq!(serde_json::to_value(Mode::Info).unwrap(), "info");
    }

    #[test]
    fn device_ids_are_checked_before_they_go_in_a_path() {
        assert!(uuid_part("0b8f6f1e-6c1e-4b8a-9d3a-2f1c0e7a9b10").is_ok());
        assert!(uuid_part("../../v1/logout").is_err());
        assert!(uuid_part("").is_err());
    }

    #[test]
    fn connect_lines_are_read_per_tool() {
        let out = [
            "Claude Code       already connected",
            r"Codex             connected: hooks added to C:\Users\x\.codex\hooks.json",
            "OpenCode          skipped: ~/.config/opencode/plugins/hindsight holds another plugin; left it alone",
            "VS Code           already connected",
            "Cursor            not installed",
            "Cursor agent      not installed",
            "Antigravity agent failed: permission denied",
            "Gemini CLI        already connected",
            r"Copilot           connected: hooks added to C:\Users\x\.copilot\hooks\hindsight.json",
            "something else",
        ]
        .join("\n");
        let out = out.as_str();
        let got = parse_connect(out);
        let states: Vec<_> = got.iter().map(|t| (t.tool.as_str(), t.state)).collect();
        assert_eq!(
            states,
            [
                ("Claude Code", "connected"),
                ("Codex", "connected"),
                ("OpenCode", "skipped"),
                ("VS Code", "connected"),
                ("Cursor", "missing"),
                ("Cursor agent", "missing"),
                ("Antigravity agent", "failed"),
                ("Gemini CLI", "connected"),
                ("Copilot", "connected"),
            ]
        );
        assert_eq!(got[6].detail.as_deref(), Some("permission denied"));
    }

    #[test]
    fn snooze_labels() {
        assert_eq!(snooze_label(30), "30 minutes");
        assert_eq!(snooze_label(60), "1 hour");
        assert_eq!(snooze_label(120), "2 hours");
    }

    #[test]
    fn prompt_state_roundtrip() {
        let s = AppState::new();
        assert!(s.prompt().is_none());
        s.set_prompt(Some(BytePrompt::info("hi", "happy")));
        assert_eq!(s.prompt().unwrap().text, "hi");
        s.set_prompt(None);
        assert!(s.prompt().is_none());
    }
}

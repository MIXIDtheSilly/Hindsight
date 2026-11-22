//! Local HTTP API. Bound to 127.0.0.1 only and protected by the token file.
//!
//! Native routes live under `/v1`; the WakaTime-compatible routes live under
//! `/api/v1/users/current/...` so editor plugins can use `api_url = http://127.0.0.1:5292/api`
//! and the contents of `local-token` as their API key.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{Duration, Utc};
use hindsight_core::api::{
    ByteNextResponse, ByteQuestion, CheckinRequest, DaemonStatus, NoteRequest, Recap, SnoozeRequest,
};
use hindsight_core::event::CheckinKind;
use hindsight_core::{Event, EventKind, EventMeta, Source};
use uuid::Uuid;

use crate::config::{Config, Device};
use crate::db::Db;
use crate::history::{self, HistoryPayload, Settings};
use crate::{byte, editor, git, recap, sync, wakatime};

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub token: Arc<str>,
    pub cfg: Arc<Config>,
    pub started: Instant,
    pub today: Arc<recap::Today>,
    pub history: Arc<history::History>,
}

/// Errors surfaced to API clients. Internal details are logged, not returned.
pub struct ApiError(pub StatusCode, pub String);

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        ApiError(StatusCode::BAD_REQUEST, msg.into())
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("internal error: {e:#}");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/events", post(post_events))
        .route("/v1/editor", post(editor::post))
        .route("/v1/checkins", post(post_checkin))
        .route("/v1/notes", post(post_note))
        .route("/v1/snapshot", post(post_snapshot))
        .route("/v1/snooze", post(post_snooze))
        .route("/v1/recap/today", get(get_recap))
        .route("/v1/history", get(get_history))
        .route("/v1/connections", get(get_connections))
        .route("/v1/settings", get(get_settings).post(post_settings))
        .route("/v1/byte/next", get(byte_next))
        .merge(wakatime::routes())
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

// ---- auth -----------------------------------------------------------------------

fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Accepts `Authorization: Bearer <token>` and WakaTime's `Authorization: Basic base64(<token>)`.
pub fn check_auth(header_value: &str, token: &str) -> bool {
    if let Some(t) = header_value.strip_prefix("Bearer ") {
        return ct_eq(t.trim(), token);
    }
    if let Some(b) = header_value.strip_prefix("Basic ") {
        let Ok(raw) = STANDARD.decode(b.trim()) else {
            return false;
        };
        let Ok(decoded) = String::from_utf8(raw) else {
            return false;
        };
        // wakatime-cli sends the bare key; generic clients may send `user:key` or `key:`.
        let candidate = match decoded.split_once(':') {
            Some((_, pass)) if !pass.is_empty() => pass,
            Some((user, _)) => user,
            None => decoded.as_str(),
        };
        return ct_eq(candidate, token);
    }
    false
}

async fn auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| check_auth(v, &state.token));
    if ok {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response()
    }
}

// ---- handlers ---------------------------------------------------------------------

async fn status(State(s): State<AppState>) -> ApiResult<DaemonStatus> {
    Ok(Json(build_status(
        &s.db,
        &s.cfg,
        s.started.elapsed().as_secs(),
    )?))
}

pub fn build_status(db: &Db, cfg: &Config, uptime_s: u64) -> anyhow::Result<DaemonStatus> {
    let device = Device::load(cfg);
    let rules = sync::stored_rules(db);
    Ok(DaemonStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_s,
        event_count: db.event_count()?,
        pending_events: db.pending_count()?,
        chain_head: db.chain_head()?,
        last_sync_at: db.last_sync_at()?,
        logged_in: device.is_some(),
        slack_id: device.as_ref().and_then(|d| d.slack_id.clone()),
        username: device.map(|d| d.username),
        snoozed_until: db.kv_get_ms("snoozed_until")?.filter(|s| *s > Utc::now()),
        attention_window_s: rules.window_s,
        confirm_window_s: rules.confirm_s,
    })
}

/// Accept externally produced events (other adapters). Validated against the schema:
/// the privacy-safe `EventMeta` rejects unknown fields.
async fn post_events(
    State(s): State<AppState>,
    Json(events): Json<Vec<Event>>,
) -> ApiResult<serde_json::Value> {
    if events.len() > 1000 {
        return Err(ApiError::bad_request(
            "too many events in one request (max 1000)",
        ));
    }
    // Check everything first so a bad event doesn't leave half the request stored. An
    // event the server would refuse must never enter the chain.
    for e in &events {
        e.check_text().map_err(ApiError::bad_request)?;
    }
    for e in &events {
        s.db.insert_event(e)?;
    }
    Ok(Json(serde_json::json!({ "accepted": events.len() })))
}

/// How far back a check-in looks for the project you were last working in.
pub const PROJECT_LOOKBACK_MIN: i64 = 30;

/// A check-in event. Answers and notes carry their text (uploaded, readable only by you);
/// a snapshot carries none.
fn checkin_event(db: &Db, kind: CheckinKind, text: &str) -> Result<Event, ApiError> {
    let hasher = db.hasher()?;
    let mut meta: EventMeta = hasher.prompt_meta(text, None);
    meta.checkin_kind = Some(kind);
    if matches!(kind, CheckinKind::Question | CheckinKind::Note) && !text.trim().is_empty() {
        meta.checkin_text = Some(text.to_string());
    }
    let now = Utc::now();
    // The desktop app has no notion of a project, so attribute the check-in to the most
    // recent one. Otherwise time earned by answering Byte would show as "Unknown project".
    let project = db.recent_project(now - Duration::minutes(PROJECT_LOOKBACK_MIN))?;
    let event = Event::new(now, Source::Desktop, EventKind::CheckinAnswered)
        .with_project(project)
        .with_meta(meta);
    event.check_text().map_err(ApiError::bad_request)?;
    Ok(event)
}

/// Answer (or skip) one of Byte's questions. A skip earns no time: it is recorded only
/// so Byte does not ask again within the same window.
async fn post_checkin(
    State(s): State<AppState>,
    Json(req): Json<CheckinRequest>,
) -> ApiResult<serde_json::Value> {
    s.db.kv_set_ms("last_asked_at", Utc::now())?;
    if req.skipped || req.answer.trim().is_empty() {
        return Ok(Json(serde_json::json!({ "recorded": false })));
    }
    let event = checkin_event(&s.db, CheckinKind::Question, &req.answer)?;
    s.db.insert_event(&event)?;
    Ok(Json(serde_json::json!({ "recorded": true })))
}

async fn post_note(
    State(s): State<AppState>,
    Json(req): Json<NoteRequest>,
) -> ApiResult<serde_json::Value> {
    if req.text.trim().is_empty() {
        return Err(ApiError::bad_request("note is empty"));
    }
    s.db.insert_event(&checkin_event(&s.db, CheckinKind::Note, &req.text)?)?;
    Ok(Json(serde_json::json!({ "recorded": true })))
}

/// A manual marker that says "I am here and working". No screen capture, ever. When the
/// project's repo is known it also notes the branch, commit and how many files are changed.
async fn post_snapshot(State(s): State<AppState>) -> ApiResult<serde_json::Value> {
    let mut event = checkin_event(&s.db, CheckinKind::Snapshot, "")?;
    let root = match &event.project {
        Some(p) => s.db.repo_root(p)?,
        None => None,
    };
    if let Some(root) = root.map(std::path::PathBuf::from).filter(|r| r.is_dir()) {
        let (branch, commit, dirty) = tokio::task::spawn_blocking(move || {
            let (b, c) = git::head(&root);
            (b, c, git::dirty_files(&root))
        })
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
        event.meta.git_branch = branch.map(|b| {
            b.chars()
                .take(hindsight_core::event::MAX_BRANCH_CHARS)
                .collect()
        });
        event.meta.commit_hash = commit;
        event.meta.files_changed = dirty;
        event.check_text().map_err(ApiError::bad_request)?;
    }
    s.db.insert_event(&event)?;
    s.history.invalidate();
    Ok(Json(serde_json::json!({ "recorded": true })))
}

async fn post_snooze(
    State(s): State<AppState>,
    Json(req): Json<SnoozeRequest>,
) -> ApiResult<serde_json::Value> {
    let minutes = i64::from(req.minutes.min(24 * 60));
    let until = Utc::now() + Duration::minutes(minutes);
    s.db.kv_set_ms("snoozed_until", until)?;
    Ok(Json(serde_json::json!({ "snoozed_until": until })))
}

async fn get_recap(State(s): State<AppState>) -> ApiResult<Recap> {
    Ok(Json(s.today.get(&s.db, &s.cfg).await?))
}

async fn get_history(State(s): State<AppState>) -> Result<Json<Arc<HistoryPayload>>, ApiError> {
    Ok(Json(s.history.get(&s.db, &s.cfg).await?))
}

async fn get_settings(State(s): State<AppState>) -> ApiResult<Settings> {
    Ok(Json(Settings::load(&s.db)?))
}

async fn post_settings(
    State(s): State<AppState>,
    Json(req): Json<Settings>,
) -> ApiResult<Settings> {
    if req
        .plan_monthly_usd
        .is_some_and(|v| !v.is_finite() || !(0.0..=10_000.0).contains(&v))
    {
        return Err(ApiError::bad_request(
            "plan price must be between 0 and 10000",
        ));
    }
    req.save(&s.db)?;
    s.history.invalidate();
    Ok(Json(Settings::load(&s.db)?))
}

/// One thing that feeds Hindsight, and whether it is working.
#[derive(Debug, serde::Serialize)]
pub struct Connection {
    pub id: &'static str,
    pub name: &'static str,
    pub detail: String,
    pub connected: bool,
    pub last_seen: Option<chrono::DateTime<Utc>>,
}

/// Whether Claude Code's settings run our hooks.
fn claude_hooks_installed() -> bool {
    let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) else {
        return false;
    };
    ["settings.json", "settings.local.json"].iter().any(|f| {
        std::fs::read_to_string(home.join(".claude").join(f))
            .is_ok_and(|s| s.contains("hindsight-daemon emit"))
    })
}

/// The plugin's package name (`adapters/opencode/package.json`).
const OPENCODE_PLUGIN: &str = "opencode-hindsight";

/// OpenCode's global config directories: `$XDG_CONFIG_HOME/opencode` and `~/.config/opencode`.
fn opencode_config_dirs() -> Vec<std::path::PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(|d| std::path::PathBuf::from(d).join("opencode"))
        .into_iter()
        .chain(directories::BaseDirs::new().map(|d| d.home_dir().join(".config").join("opencode")))
        .collect()
}

/// Whether OpenCode loads our plugin: the plugin linked or copied into a global plugins
/// directory, or its package listed in a global config's `plugins`. A plugin added to a
/// single project isn't seen. Reads files: call it off the async runtime.
fn opencode_plugin_installed(dirs: &[std::path::PathBuf]) -> bool {
    dirs.iter().any(|dir| {
        let linked = std::fs::read_dir(dir.join("plugins"))
            .is_ok_and(|entries| entries.flatten().any(|e| is_our_plugin(&e.path())));
        linked
            || ["opencode.jsonc", "opencode.json"].iter().any(|f| {
                std::fs::read_to_string(dir.join(f)).is_ok_and(|s| config_lists_plugin(&s))
            })
    })
}

/// A plugins-directory entry that is this plugin: its directory (followed through a link),
/// with our `package.json`. A broken link or an unrelated file with a similar name isn't.
fn is_our_plugin(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .is_some_and(|v| v.get("name").and_then(|n| n.as_str()) == Some(OPENCODE_PLUGIN))
}

/// Whether an OpenCode config (JSON with comments) lists our package under `plugins`, as a
/// name or as `{"package": ...}`. Comments and other keys that mention it don't count.
fn config_lists_plugin(text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(text)) else {
        return false;
    };
    let Some(plugins) = v.get("plugins").and_then(|p| p.as_array()) else {
        return false;
    };
    plugins.iter().any(|p| {
        let name = p
            .as_str()
            .or_else(|| p.get("package").and_then(|n| n.as_str()))
            .unwrap_or("");
        // `opencode-hindsight`, `opencode-hindsight@0.1.0` or a path ending in it.
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        base == OPENCODE_PLUGIN || base.starts_with(&format!("{OPENCODE_PLUGIN}@"))
    })
}

/// JSON with comments to JSON: drops `//` and `/* */` comments outside strings and commas
/// before a closing bracket.
fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let (mut in_string, mut escaped) = (false, false);
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => while chars.next_if(|&n| n != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            (']' | '}', _) => {
                let trimmed = out.trim_end().len();
                if out[..trimmed].ends_with(',') {
                    out.truncate(trimmed - 1);
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

async fn get_connections(State(s): State<AppState>) -> ApiResult<Vec<Connection>> {
    let recent =
        |t: Option<chrono::DateTime<Utc>>| t.is_some_and(|t| Utc::now() - t < Duration::days(7));
    let cc_seen = s.db.last_event_ts(
        &["prompt_submitted", "tool_used"],
        Some(&Source::ClaudeCode),
    )?;
    let hooks = claude_hooks_installed();
    let oc_seen = s.db.last_event_ts(
        &["prompt_submitted", "tool_used"],
        Some(&Source::opencode()),
    )?;
    // From the Hindsight extension, or a WakaTime plugin (whose heartbeats that aren't
    // edits are stored as presence, see `wakatime`).
    let editor_seen = s.db.last_event_ts(
        &["editor_activity", "diff_reviewed", "user_active"],
        Some(&Source::Editor),
    )?;
    let browser_seen = s.db.last_event_ts(&["browser_research"], None)?;
    let commit_seen = s.db.last_event_ts(&["commit"], None)?;

    let repos = s.db.repos()?;
    let (states, oc_plugin) = tokio::task::spawn_blocking(move || {
        let states = repos
            .iter()
            .map(|(_, root)| git::hook_state(std::path::Path::new(root)))
            .collect::<Vec<_>>();
        (states, opencode_plugin_installed(&opencode_config_dirs()))
    })
    .await
    .map_err(|e| anyhow::anyhow!(e))?;
    let installed = states
        .iter()
        .filter(|st| **st == git::HookState::Installed)
        .count();
    let foreign = states
        .iter()
        .filter(|st| **st == git::HookState::Foreign)
        .count();
    let settings = Settings::load(&s.db)?;
    let claude_cli = history::claude_available().await;

    Ok(Json(vec![
        Connection {
            id: "claude_code",
            name: "Claude Code",
            detail: match (hooks, recent(cc_seen)) {
                (_, true) => "Hooks installed, prompts arriving".into(),
                (true, false) => "Hooks installed, nothing this week".into(),
                (false, _) => "Hooks not found in ~/.claude/settings.json".into(),
            },
            connected: hooks || recent(cc_seen),
            last_seen: cc_seen,
        },
        Connection {
            id: "opencode",
            name: "OpenCode",
            detail: match (oc_plugin, recent(oc_seen)) {
                (_, true) => "Prompts and tool use arriving".into(),
                (true, false) => "Plugin installed, nothing this week".into(),
                (false, _) => "Plugin not found in ~/.config/opencode".into(),
            },
            connected: oc_plugin || recent(oc_seen),
            last_seen: oc_seen,
        },
        Connection {
            id: "editor",
            name: "Editor plugin",
            detail: if recent(editor_seen) {
                "Editor activity arriving".into()
            } else {
                "Install the Hindsight extension for VS Code".into()
            },
            connected: recent(editor_seen),
            last_seen: editor_seen,
        },
        Connection {
            id: "git",
            name: "Git commits",
            detail: if states.is_empty() {
                "Installed in each repo the agent works in".into()
            } else if foreign > 0 {
                format!(
                    "Hook in {installed} of {} repos ({foreign} have their own hook)",
                    states.len()
                )
            } else {
                format!("Hook in {installed} of {} repos", states.len())
            },
            connected: installed > 0,
            last_seen: commit_seen,
        },
        Connection {
            id: "summaries",
            name: "Day summaries",
            detail: match (settings.summaries, claude_cli) {
                (false, _) => "Turned off".into(),
                (true, true) => "Written by your Claude Code each morning".into(),
                (true, false) => "Needs the claude CLI on PATH".into(),
            },
            connected: settings.summaries && claude_cli,
            last_seen: None,
        },
        Connection {
            id: "browser",
            name: "Browser research",
            detail: if recent(browser_seen) {
                "Research on allowlisted dev sites".into()
            } else {
                "No browser extension yet".into()
            },
            connected: recent(browser_seen),
            last_seen: browser_seen,
        },
    ]))
}

async fn byte_next(State(s): State<AppState>) -> ApiResult<ByteNextResponse> {
    let now = Utc::now();
    // Ask before time stops counting for lack of a contribution.
    let window = crate::sync::rules(&s.db)
        .contribution_within
        .unwrap_or_else(byte::ask_window);
    let recent = s.db.events_since(now - Duration::hours(1))?;
    let ctx = byte::Context {
        now,
        credit: byte::credit(&recent, window),
        run_active: byte::run_active(&recent, now, byte::ask_window()),
        snoozed_until: s.db.kv_get_ms("snoozed_until")?,
        last_asked: s.db.kv_get_ms("last_asked_at")?,
    };
    if !byte::should_ask(&ctx) {
        return Ok(Json(ByteNextResponse { question: None }));
    }

    let counter: u64 =
        s.db.kv_get("question_counter")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
    s.db.kv_set("question_counter", &(counter + 1).to_string())?;
    s.db.kv_set_ms("last_asked_at", now)?;
    let doing = byte::activity(&recent, ctx.credit.map(|c| c.last));
    let (text, mood) = byte::pick_question(counter, doing);
    let project = recent.iter().rev().find_map(|e| e.project.clone());
    Ok(Json(ByteNextResponse {
        question: Some(ByteQuestion {
            id: Uuid::now_v7(),
            text: text.to_string(),
            mood: mood.to_string(),
            project,
        }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn app() -> Router {
        app_with_db().0
    }

    fn app_with_db() -> (Router, Db) {
        let cfg = Config {
            data_dir: std::env::temp_dir(),
            port: 0,
            server_url: "http://localhost".into(),
        };
        let db = Db::open_in_memory().unwrap();
        let router = router(AppState {
            db: db.clone(),
            token: Arc::from(TOKEN),
            cfg: Arc::new(cfg),
            started: Instant::now(),
            today: Arc::new(recap::Today::new().unwrap()),
            history: Arc::new(history::History::new().unwrap()),
        });
        (router, db)
    }

    fn req(method: &str, uri: &str, auth: Option<&str>, body: &str) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(a) = auth {
            b = b.header(header::AUTHORIZATION, a);
        }
        b.header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[test]
    fn auth_accepts_bearer_and_basic() {
        assert!(check_auth(&format!("Bearer {TOKEN}"), TOKEN));
        assert!(check_auth(
            &format!("Basic {}", STANDARD.encode(TOKEN)),
            TOKEN
        ));
        assert!(check_auth(
            &format!("Basic {}", STANDARD.encode(format!("{TOKEN}:"))),
            TOKEN
        ));
        assert!(check_auth(
            &format!("Basic {}", STANDARD.encode(format!("u:{TOKEN}"))),
            TOKEN
        ));
        assert!(!check_auth("Bearer nope", TOKEN));
        assert!(!check_auth(
            &format!("Basic {}", STANDARD.encode("nope")),
            TOKEN
        ));
        assert!(!check_auth("Basic !!!", TOKEN));
        assert!(!check_auth("", TOKEN));
    }

    #[tokio::test]
    async fn rejects_missing_or_wrong_token() {
        let r = app()
            .oneshot(req("GET", "/v1/status", None, ""))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = app()
            .oneshot(req("GET", "/v1/status", Some("Bearer wrong"), ""))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn status_works_with_token() {
        let r = app()
            .oneshot(req(
                "GET",
                "/v1/status",
                Some(&format!("Bearer {TOKEN}")),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn wakatime_routes_are_authenticated() {
        let r = app()
            .oneshot(req("POST", "/api/v1/users/current/heartbeats", None, "{}"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn checkin_creates_event_but_skip_does_not() {
        let app = app();
        let auth = format!("Bearer {TOKEN}");
        let r = app
            .clone()
            .oneshot(req(
                "POST",
                "/v1/checkins",
                Some(&auth),
                r#"{"skipped":true,"question_id":null}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .clone()
            .oneshot(req(
                "POST",
                "/v1/checkins",
                Some(&auth),
                r#"{"skipped":false,"question_id":null,"answer":"shipping the parser"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .oneshot(req("GET", "/v1/recap/today", Some(&auth), ""))
            .await
            .unwrap();
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        let recap: Recap = serde_json::from_slice(&body).unwrap();
        assert_eq!(recap.checkins, 1);
    }

    #[tokio::test]
    async fn events_endpoint_rejects_content_fields() {
        let app = app();
        let auth = format!("Bearer {TOKEN}");
        let bad = r#"[{"schema_version":1,"id":"0191a2b3-0000-7000-8000-000000000000","ts":1,
            "source":"claude_code","kind":"tool_used","meta":{"prompt":"leak"}}]"#;
        let r = app
            .oneshot(req("POST", "/v1/events", Some(&auth), bad))
            .await
            .unwrap();
        assert!(r.status().is_client_error());
    }

    #[tokio::test]
    async fn note_and_snooze() {
        let app = app();
        let auth = format!("Bearer {TOKEN}");
        let r = app
            .clone()
            .oneshot(req("POST", "/v1/notes", Some(&auth), r#"{"text":"  "}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = app
            .oneshot(req("POST", "/v1/snooze", Some(&auth), r#"{"minutes":30}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }
}

#[cfg(test)]
mod project_attribution_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn state() -> AppState {
        AppState {
            db: Db::open_in_memory().unwrap(),
            token: Arc::from(TOKEN),
            cfg: Arc::new(Config {
                data_dir: std::env::temp_dir(),
                port: 0,
                server_url: "http://localhost".into(),
            }),
            started: Instant::now(),
            today: Arc::new(recap::Today::new().unwrap()),
            history: Arc::new(history::History::new().unwrap()),
        }
    }

    async fn post(state: &AppState, uri: &str, body: &str) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        router(state.clone()).oneshot(req).await.unwrap().status()
    }

    fn checkin_projects(db: &Db) -> Vec<Option<String>> {
        db.events_since(Utc::now() - Duration::hours(1))
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EventKind::CheckinAnswered)
            .map(|e| e.project)
            .collect()
    }

    #[tokio::test]
    async fn byte_answers_and_notes_keep_their_text_and_snapshots_have_none() {
        let s = state();
        let answer = r#"{"question_id":null,"skipped":false,"answer":"fixing sync"}"#;
        assert_eq!(post(&s, "/v1/checkins", answer).await, StatusCode::OK);
        assert_eq!(
            post(&s, "/v1/notes", r#"{"text":"tired"}"#).await,
            StatusCode::OK
        );
        assert_eq!(post(&s, "/v1/snapshot", "{}").await, StatusCode::OK);

        let texts: Vec<Option<String>> =
            s.db.events_since(Utc::now() - Duration::hours(1))
                .unwrap()
                .into_iter()
                .map(|e| e.meta.checkin_text)
                .collect();
        assert_eq!(
            texts,
            vec![Some("fixing sync".into()), Some("tired".into()), None]
        );
    }

    #[tokio::test]
    async fn overlong_notes_are_refused() {
        let s = state();
        let body = serde_json::json!({ "text": "x".repeat(4_001) }).to_string();
        assert_eq!(post(&s, "/v1/notes", &body).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn external_events_cannot_carry_text() {
        let s = state();
        let mut e = Event::new(Utc::now(), Source::ClaudeCode, EventKind::PromptSubmitted);
        e.meta.checkin_text = Some("my secret prompt".into());
        let body = serde_json::to_string(&vec![e]).unwrap();
        assert_eq!(post(&s, "/v1/events", &body).await, StatusCode::BAD_REQUEST);
        assert_eq!(s.db.event_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn checkins_inherit_the_most_recent_project() {
        let s = state();
        // Earlier activity in some project...
        let tool = Event::new(
            Utc::now() - Duration::minutes(3),
            Source::ClaudeCode,
            EventKind::ToolUsed,
        )
        .with_project(Some("my-project".into()));
        s.db.insert_event(&tool).unwrap();

        // ...a note and a snapshot taken from the tray afterwards.
        assert_eq!(
            post(&s, "/v1/notes", r#"{"text":"thinking"}"#).await,
            StatusCode::OK
        );
        assert_eq!(post(&s, "/v1/snapshot", "{}").await, StatusCode::OK);

        assert_eq!(
            checkin_projects(&s.db),
            vec![
                Some("my-project".to_string()),
                Some("my-project".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn checkins_stay_unattributed_without_recent_activity() {
        let s = state();
        // Activity from long ago must not be picked up.
        let old = Event::new(
            Utc::now() - Duration::hours(3),
            Source::ClaudeCode,
            EventKind::ToolUsed,
        )
        .with_project(Some("stale".into()));
        s.db.insert_event(&old).unwrap();
        assert_eq!(post(&s, "/v1/snapshot", "{}").await, StatusCode::OK);
        assert_eq!(checkin_projects(&s.db), vec![None]);
    }

    #[test]
    fn an_opencode_config_lists_the_plugin_only_under_plugins() {
        let listed = r#"{
            // our plugin
            "plugins": ["other", "opencode-hindsight",],
        }"#;
        assert!(config_lists_plugin(listed));
        assert!(config_lists_plugin(
            r#"{"plugins": [{"package": "opencode-hindsight@0.1.0", "options": {}}]}"#
        ));
        assert!(config_lists_plugin(
            r#"{"plugins": ["/home/me/Hindsight/adapters/opencode-hindsight"]}"#
        ));
        // Mentions that don't load it.
        for text in [
            r#"{ /* opencode-hindsight */ "plugins": [] }"#,
            r#"{"mcp": {"hindsight": {"url": "http://x"}}, "plugins": ["opencode-hindsightish"]}"#,
            r#"{"plugins": ["-opencode-hindsight-off"], "x": "// opencode-hindsight"}"#,
            "not json",
        ] {
            assert!(!config_lists_plugin(text), "{text}");
        }
        // A `//` inside a string isn't a comment.
        assert_eq!(
            strip_jsonc(r#"{"u": "http://a/*b*/", "v": "\"//\""} // c"#).trim(),
            r#"{"u": "http://a/*b*/", "v": "\"//\""}"#
        );
    }

    #[test]
    fn the_opencode_plugin_is_found_by_its_package_not_its_name() {
        let dir = std::env::temp_dir().join(format!("hindsight-oc-{}", Uuid::now_v7()));
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(plugins.join("hindsight")).unwrap();
        // A folder named like it, without our package, isn't the plugin.
        assert!(!opencode_plugin_installed(std::slice::from_ref(&dir)));
        std::fs::write(
            plugins.join("hindsight").join("package.json"),
            r#"{"name": "opencode-hindsight"}"#,
        )
        .unwrap();
        assert!(opencode_plugin_installed(std::slice::from_ref(&dir)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! The Review API, `/api/review/v1`: how YSWS programs and review tools (Sidekick, Ari) read
//! anyone's tracked time with an API key an admin promoted, the way they read Hackatime's
//! admin API. See https://hindsight.hackclub.com/docs/developers/api/review-api for every endpoint.
//!
//! - Each endpoint needs its own elevated scope ([`crate::apikeys::SCOPES`]).
//! - A user is named by id, Hack Club id (`ident!...`), Slack id or username; an email only
//!   in the body of `POST /users/lookup`, so addresses stay out of URLs and logs.
//! - Every answer about a user carries `user_id` and `held`: held accounts are read like
//!   any other, marked `held: true`.
//! - Every read about a user is written to `review_access_log`, for the review panel.

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use hindsight_core::api::{FlagSummary, ReviewUser, TimelineEvent};
use hindsight_core::Event;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::types::Json as SqlJson;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{ApiAuth, Credential};
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::timedata::{self, Window};

/// A user, as an endpoint about them found them.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub id: Uuid,
    pub held: bool,
}

/// An answer about a user: who, whether they're held, and what was asked for.
#[derive(Debug, Serialize)]
pub struct About<T> {
    pub user_id: Uuid,
    pub held: bool,
    #[serde(flatten)]
    pub data: T,
}

impl<T> About<T> {
    pub fn new(t: Target, data: T) -> Self {
        About {
            user_id: t.id,
            held: t.held,
            data,
        }
    }
}

/// Slack ids look like `U062UG485EE`.
fn slack_like(s: &str) -> bool {
    (9..=12).contains(&s.len())
        && s.starts_with(['U', 'W'])
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// The user `raw` names: an id, `ident!...`, a Slack id, or a username.
pub async fn target(pool: &PgPool, raw: &str) -> AppResult<Target> {
    let raw = raw.trim();
    if raw.contains('@') {
        return Err(AppError::bad_request(
            "look users up by email with POST /api/review/v1/users/lookup",
        ));
    }
    let (column, value) = if let Ok(id) = Uuid::parse_str(raw) {
        ("id::text", id.to_string())
    } else if raw.starts_with("ident!") {
        ("hca_id", raw.to_string())
    } else if slack_like(raw) {
        ("slack_id", raw.to_string())
    } else {
        ("lower(username)", raw.to_lowercase())
    };
    find(pool, column, &value)
        .await?
        .ok_or_else(|| AppError::not_found("no user matches"))
}

/// The newest account whose `column` is `value`. `column` is one of a fixed few.
async fn find(pool: &PgPool, column: &str, value: &str) -> AppResult<Option<Target>> {
    debug_assert!(matches!(
        column,
        "id::text" | "hca_id" | "slack_id" | "lower(username)" | "lower(email)"
    ));
    let row: Option<(Uuid, bool)> = sqlx::query_as(&format!(
        "SELECT id, held_at IS NOT NULL FROM users
         WHERE {column} = $1 ORDER BY updated_at DESC LIMIT 1"
    ))
    .bind(value)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, held)| Target { id, held }))
}

/// Writes the read to `review_access_log`, which the review panel shows admins.
pub async fn log(
    pool: &PgPool,
    auth: &ApiAuth,
    user_id: Uuid,
    endpoint: &str,
    params: Value,
) -> AppResult<()> {
    let (key, token) = match auth.credential {
        Credential::ApiKey(id) => (Some(id), None),
        Credential::OAuth(id) => (None, Some(id)),
    };
    sqlx::query(
        "INSERT INTO review_access_log (user_id, api_key_id, oauth_token_id, endpoint, params)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(user_id)
    .bind(key)
    .bind(token)
    .bind(endpoint)
    .bind(params)
    .execute(pool)
    .await?;
    Ok(())
}

fn bad(e: String) -> AppError {
    AppError::bad_request(e)
}

fn window_params(w: &Window) -> Value {
    json!({ "start": w.start, "end": w.end })
}

/// JSON with an `ETag`, answering `If-None-Match` with 304; cacheable for a day once `final`.
pub fn cached_json<T: Serialize>(headers: &HeaderMap, is_final: bool, body: &T) -> Response {
    let bytes = match serde_json::to_vec(body) {
        Ok(b) => b,
        Err(e) => return AppError::internal(e).into_response(),
    };
    let tag = format!("\"{}\"", &blake3::hash(&bytes).to_hex()[..32]);
    let cache = if is_final {
        "private, max-age=86400"
    } else {
        "private, no-cache"
    };
    let matched = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == tag || t.trim() == "*"));
    let mut res = if matched {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            bytes,
        )
            .into_response()
    };
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&tag) {
        h.insert(header::ETAG, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    res
}

// ---- endpoints ------------------------------------------------------------------------------

/// `GET /check`: what this key is and can do.
pub async fn check(auth: ApiAuth) -> Json<Value> {
    let kind = match auth.credential {
        Credential::ApiKey(_) => "api_key",
        Credential::OAuth(_) => "oauth_token",
    };
    Json(json!({
        "kind": kind,
        "name": auth.name,
        "owner": { "id": auth.user_id, "username": auth.username },
        "scopes": auth.scopes,
        "expires_at": auth.expires_at,
        "owner_held": auth.held,
        "rate_limit_per_minute": crate::ratelimit::PER_MINUTE,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct LookupRequest {
    pub email: Option<String>,
    pub hca_id: Option<String>,
    pub slack_id: Option<String>,
    pub username: Option<String>,
}

/// Whether the panel's tables exist on this server (they live in the same database).
async fn has_table(pool: &PgPool, name: &str) -> AppResult<bool> {
    Ok(sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(name)
        .fetch_one(pool)
        .await?)
}

/// `POST /users/lookup` (`users:lookup`): find an account by exactly one of email,
/// Hack Club id, Slack id or username.
pub async fn lookup(
    State(s): State<AppState>,
    auth: ApiAuth,
    Json(req): Json<LookupRequest>,
) -> AppResult<Json<About<ReviewUser>>> {
    auth.require("users:lookup")?;
    fn given(v: &Option<String>) -> Option<&str> {
        v.as_deref().map(str::trim).filter(|v| !v.is_empty())
    }
    let asked: Vec<(&str, &str, String)> = [
        (
            "email",
            "lower(email)",
            given(&req.email).map(str::to_lowercase),
        ),
        ("hca_id", "hca_id", given(&req.hca_id).map(String::from)),
        (
            "slack_id",
            "slack_id",
            given(&req.slack_id).map(String::from),
        ),
        (
            "username",
            "lower(username)",
            given(&req.username).map(str::to_lowercase),
        ),
    ]
    .into_iter()
    .filter_map(|(by, col, v)| v.map(|v| (by, col, v)))
    .collect();
    let [(by, column, value)] = asked.as_slice() else {
        return Err(AppError::bad_request(
            "send exactly one of email, hca_id, slack_id or username",
        ));
    };
    let t = find(&s.pool, column, value)
        .await?
        .ok_or_else(|| AppError::not_found("no user matches"))?;
    // How they were found, never what was looked up.
    log(&s.pool, &auth, t.id, "users/lookup", json!({ "by": by })).await?;

    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        DateTime<Utc>,
        i64,
    );
    let (username, hca_id, slack_id, timezone, created_at, devices): Row = sqlx::query_as(
        "SELECT u.username, u.hca_id, u.slack_id, u.timezone, u.created_at,
                (SELECT count(*) FROM devices d WHERE d.user_id = u.id AND d.revoked_at IS NULL)
         FROM users u WHERE u.id = $1",
    )
    .bind(t.id)
    .fetch_one(&s.pool)
    .await?;
    let sources: Vec<(SqlJson<Value>,)> = sqlx::query_as(
        "SELECT DISTINCT body->'source' FROM events
         WHERE user_id = $1 AND ts > now() - interval '90 days'",
    )
    .bind(t.id)
    .fetch_all(&s.pool)
    .await?;
    let mut tools_seen: Vec<String> = sources
        .into_iter()
        .filter_map(|(SqlJson(v),)| match v {
            Value::String(s) => Some(s),
            Value::Object(o) => o.get("other").and_then(|v| v.as_str()).map(String::from),
            _ => None,
        })
        .collect();
    tools_seen.sort();
    tools_seen.dedup();
    let open_flag_count = if has_table(&s.pool, "fraud_flags").await? {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM fraud_flags WHERE user_id = $1 AND status = 'open'",
        )
        .bind(t.id)
        .fetch_one(&s.pool)
        .await?;
        Some(n.max(0) as u64)
    } else {
        None
    };
    Ok(Json(About::new(
        t,
        ReviewUser {
            id: t.id,
            username,
            hca_id,
            slack_id,
            timezone,
            created_at,
            devices: devices.max(0) as u64,
            tools_seen,
            open_flag_count,
        },
    )))
}

#[derive(Debug, Serialize)]
pub struct Projects {
    pub projects: Vec<hindsight_core::api::ProjectSummary>,
}

/// `GET /users/{id}/projects` (`review:time`): every project, all time.
pub async fn projects(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
) -> AppResult<Json<About<Projects>>> {
    auth.require("review:time")?;
    let t = target(&s.pool, &id).await?;
    log(&s.pool, &auth, t.id, "projects", json!({})).await?;
    let projects = timedata::projects(&s.pool, t.id).await?;
    Ok(Json(About::new(t, Projects { projects })))
}

#[derive(Debug, Default, Deserialize)]
pub struct WindowQuery {
    pub projects: Option<String>,
    pub project: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub granularity: Option<String>,
    pub tz: Option<String>,
}

/// How far back `/time` looks without a `start`.
pub const TIME_DEFAULT_DAYS: i64 = 366;
/// How far back spans, days and commits look without a `start`.
pub const DETAIL_DEFAULT_DAYS: i64 = 7;

/// `GET /users/{id}/time` (`review:time`).
pub async fn time(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
    Query(q): Query<WindowQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    auth.require("review:time")?;
    let w = timedata::window(
        q.start.as_deref(),
        q.end.as_deref(),
        TIME_DEFAULT_DAYS,
        Utc::now(),
    )
    .map_err(bad)?;
    let wanted = timedata::project_list(q.projects.as_deref()).map_err(bad)?;
    let t = target(&s.pool, &id).await?;
    let mut params = window_params(&w);
    params["projects"] = json!(wanted);
    log(&s.pool, &auth, t.id, "time", params).await?;
    let report = timedata::time_report(&s, t.id, &w, &wanted).await?;
    let is_final = report.is_final;
    Ok(cached_json(&headers, is_final, &About::new(t, report)))
}

#[derive(Debug, Serialize)]
pub struct Spans {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub spans: Vec<hindsight_core::api::Span>,
}

/// `GET /users/{id}/spans` (`review:timeline`).
pub async fn spans(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
    Query(q): Query<WindowQuery>,
) -> AppResult<Json<About<Spans>>> {
    auth.require("review:timeline")?;
    let w = timedata::window(
        q.start.as_deref(),
        q.end.as_deref(),
        DETAIL_DEFAULT_DAYS,
        Utc::now(),
    )
    .map_err(bad)?;
    let project = timedata::one_project(q.project.as_deref()).map_err(bad)?;
    let t = target(&s.pool, &id).await?;
    let mut params = window_params(&w);
    params["project"] = json!(project);
    log(&s.pool, &auth, t.id, "spans", params).await?;
    let spans = timedata::spans(&s.pool, t.id, &w, project.as_deref()).await?;
    Ok(Json(About::new(
        t,
        Spans {
            start: w.start,
            end: w.end,
            spans,
        },
    )))
}

#[derive(Debug, Serialize)]
pub struct Days {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub granularity: &'static str,
    pub tz: String,
    pub buckets: Vec<hindsight_core::api::TimeBucket>,
}

/// `day` or `hour`.
pub fn granularity(raw: Option<&str>) -> AppResult<bool> {
    match raw.unwrap_or("day") {
        "day" => Ok(false),
        "hour" => Ok(true),
        _ => Err(AppError::bad_request("granularity is day or hour")),
    }
}

/// `GET /users/{id}/days` (`review:timeline`).
pub async fn days(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
    Query(q): Query<WindowQuery>,
) -> AppResult<Json<About<Days>>> {
    auth.require("review:timeline")?;
    let hourly = granularity(q.granularity.as_deref())?;
    let w = timedata::window(
        q.start.as_deref(),
        q.end.as_deref(),
        DETAIL_DEFAULT_DAYS,
        Utc::now(),
    )
    .map_err(bad)?;
    let wanted = timedata::project_list(q.projects.as_deref()).map_err(bad)?;
    let tz = timedata::zone(&s.pool, q.tz.as_deref()).await?;
    let t = target(&s.pool, &id).await?;
    let mut params = window_params(&w);
    params["projects"] = json!(wanted);
    params["granularity"] = json!(if hourly { "hour" } else { "day" });
    log(&s.pool, &auth, t.id, "days", params).await?;
    let mut buckets = timedata::buckets(&s.pool, t.id, &w, hourly, &tz, &wanted).await?;
    if !hourly {
        timedata::add_languages(&s, t.id, &w, &tz, &mut buckets).await?;
    }
    Ok(Json(About::new(
        t,
        Days {
            start: w.start,
            end: w.end,
            granularity: if hourly { "hour" } else { "day" },
            tz,
            buckets,
        },
    )))
}

/// Longest window `/files` covers: it's worked out from the events when asked.
pub const FILES_MAX_DAYS: i64 = 31;

#[derive(Debug, Serialize)]
pub struct Files {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub files: Vec<hindsight_core::files::FileTime>,
}

/// `GET /users/{id}/files` (`review:timeline`): credited time per file, each named relative
/// to its project. A `path` of `null` is the project's time with no file touched recently.
pub async fn files(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
    Query(q): Query<WindowQuery>,
) -> AppResult<Json<About<Files>>> {
    auth.require("review:timeline")?;
    let now = Utc::now();
    let w = timedata::window(
        q.start.as_deref(),
        q.end.as_deref(),
        DETAIL_DEFAULT_DAYS,
        now,
    )
    .map_err(bad)?;
    if w.end - w.start > Duration::days(FILES_MAX_DAYS) {
        return Err(AppError::bad_request(format!(
            "range too large for files (max {FILES_MAX_DAYS} days)"
        )));
    }
    let project = timedata::one_project(q.project.as_deref()).map_err(bad)?;
    let t = target(&s.pool, &id).await?;
    let mut params = window_params(&w);
    params["project"] = json!(project);
    log(&s.pool, &auth, t.id, "files", params).await?;
    let mut files =
        crate::credit::file_time(&s.pool, t.id, (w.start, w.end), &s.cfg.attention(), now).await?;
    if let Some(wanted) = &project {
        let key = |name: &str| name.trim().to_lowercase();
        files.retain(|f| f.project.as_deref().is_some_and(|p| key(p) == key(wanted)));
    }
    Ok(Json(About::new(
        t,
        Files {
            start: w.start,
            end: w.end,
            files,
        },
    )))
}

#[derive(Debug, Serialize)]
pub struct Commits {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub commits: Vec<hindsight_core::api::CommitMarker>,
}

/// `GET /users/{id}/commits` (`review:timeline`).
pub async fn commits(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
    Query(q): Query<WindowQuery>,
) -> AppResult<Json<About<Commits>>> {
    auth.require("review:timeline")?;
    let w = timedata::window(
        q.start.as_deref(),
        q.end.as_deref(),
        DETAIL_DEFAULT_DAYS,
        Utc::now(),
    )
    .map_err(bad)?;
    let project = timedata::one_project(q.project.as_deref()).map_err(bad)?;
    let t = target(&s.pool, &id).await?;
    let mut params = window_params(&w);
    params["project"] = json!(project);
    log(&s.pool, &auth, t.id, "commits", params).await?;
    let commits = timedata::commits(&s.pool, t.id, &w, project.as_deref()).await?;
    Ok(Json(About::new(
        t,
        Commits {
            start: w.start,
            end: w.end,
            commits,
        },
    )))
}

/// `GET /users/{id}/flags` (`review:flags`): held, and flag counts by category.
pub async fn flags(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
) -> AppResult<Json<About<FlagSummary>>> {
    auth.require("review:flags")?;
    let t = target(&s.pool, &id).await?;
    log(&s.pool, &auth, t.id, "flags", json!({})).await?;
    let mut summary = FlagSummary::default();
    if has_table(&s.pool, "fraud_flags").await? {
        let rows: Vec<(String, bool, i64)> = sqlx::query_as(
            "SELECT kind, status = 'open', count(*) FROM fraud_flags
             WHERE user_id = $1 GROUP BY 1, 2",
        )
        .bind(t.id)
        .fetch_all(&s.pool)
        .await?;
        for (kind, open, n) in rows {
            let into = if open {
                &mut summary.open
            } else {
                &mut summary.resolved
            };
            into.insert(kind, n.max(0) as u64);
        }
    }
    Ok(Json(About::new(t, summary)))
}

#[derive(Debug, Default, Deserialize)]
pub struct TimelineQuery {
    pub date: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct Timeline {
    pub date: NaiveDate,
    pub limit: i64,
    pub offset: i64,
    pub has_more: bool,
    pub events: Vec<TimelineEvent>,
}

const TIMELINE_DEFAULT: i64 = 500;
const TIMELINE_MAX: i64 = 2000;

/// `GET /users/{id}/timeline?date=` (`review:events`): one UTC day's events, without text.
pub async fn timeline(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<String>,
    Query(q): Query<TimelineQuery>,
) -> AppResult<Json<About<Timeline>>> {
    auth.require("review:events")?;
    let date = q
        .date
        .as_deref()
        .and_then(|d| NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d").ok())
        .ok_or_else(|| AppError::bad_request("date is a UTC day, like 2026-11-30"))?;
    let limit = q.limit.unwrap_or(TIMELINE_DEFAULT);
    let offset = q.offset.unwrap_or(0);
    if !(1..=TIMELINE_MAX).contains(&limit) || !(0..=1_000_000).contains(&offset) {
        return Err(AppError::bad_request(format!(
            "limit is 1 to {TIMELINE_MAX}; offset 0 or more"
        )));
    }
    let t = target(&s.pool, &id).await?;
    log(
        &s.pool,
        &auth,
        t.id,
        "timeline",
        json!({ "date": date, "limit": limit, "offset": offset }),
    )
    .await?;
    let start = date.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc();
    let rows: Vec<(SqlJson<Event>,)> = sqlx::query_as(
        "SELECT body FROM (
             SELECT DISTINCT ON (id) id, ts, body FROM events
             WHERE user_id = $1 AND ts >= $2 AND ts < $3 AND body->>'kind' <> 'receipt'
             ORDER BY id, device_id
         ) e
         ORDER BY ts, id LIMIT $4 OFFSET $5",
    )
    .bind(t.id)
    .bind(start)
    .bind(start + Duration::days(1))
    .bind(limit + 1)
    .bind(offset)
    .fetch_all(&s.pool)
    .await?;
    let has_more = rows.len() as i64 > limit;
    let events = rows
        .iter()
        .take(limit as usize)
        .map(|(SqlJson(e),)| TimelineEvent::from_event(e))
        .collect();
    Ok(Json(About::new(
        t,
        Timeline {
            date,
            limit,
            offset,
            has_more,
            events,
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_ids_are_told_apart_from_usernames() {
        assert!(slack_like("U062UG485EE"));
        assert!(!slack_like("orpheus"));
        assert!(!slack_like("UNDERSCORE_"));
    }

    #[test]
    fn answers_say_who_and_whether_held() {
        let t = Target {
            id: Uuid::nil(),
            held: true,
        };
        let on = serde_json::to_value(About::new(t, json!({ "x": 1 }))).unwrap();
        assert_eq!(on, json!({ "user_id": Uuid::nil(), "held": true, "x": 1 }));
    }
}

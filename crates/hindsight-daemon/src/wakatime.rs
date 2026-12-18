//! WakaTime-compatible heartbeat endpoints, so existing WakaTime / Hackatime editor
//! plugins can point at the daemon. Legacy: the Hindsight editor extension (`editor`)
//! reports what was typed, which heartbeats can't, and doesn't take over the user's real
//! WakaTime tracking.
//!
//! ```ini
//! # ~/.wakatime.cfg
//! [settings]
//! api_url = http://127.0.0.1:5292/api
//! api_key = <contents of the daemon's local-token file>
//! ```
//!
//! A heartbeat for an edit (a save, or lines you changed) becomes an `EditorActivity` event,
//! which is a contribution. Plugins also send heartbeats when you only open a file or move
//! the cursor: those become `UserActive`, presence like scrolling, so clicking through files
//! doesn't earn time on its own. Heartbeats for the editor's AI writing code are dropped.
//! The entity (file path / domain) is hashed; the raw path is never stored.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, TimeZone, Utc};
use hindsight_core::api::human_readable;
use hindsight_core::{Event, EventKind, EventMeta, Source};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::api::{ApiError, AppState};
use crate::hook;

#[derive(Debug, Deserialize)]
pub struct Heartbeat {
    pub entity: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// Unix seconds, fractional.
    pub time: Option<f64>,
    pub project: Option<String>,
    pub language: Option<String>,
    pub category: Option<String>,
    /// The file was saved.
    pub is_write: Option<bool>,
    /// Lines a person changed since the last heartbeat (newer plugins, which tell them
    /// apart from lines an AI changed).
    pub human_line_changes: Option<i64>,
}

impl Heartbeat {
    /// Whether this heartbeat is for an edit, rather than opening a file or moving around
    /// in it.
    fn is_edit(&self) -> bool {
        self.is_write == Some(true) || self.human_line_changes.is_some_and(|n| n != 0)
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    Many(Vec<Heartbeat>),
    One(Heartbeat),
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/users/current/heartbeats", post(single))
        .route("/api/v1/users/current/heartbeats.bulk", post(bulk))
        .route(
            "/api/v1/users/current/statusbar/today",
            get(statusbar_today),
        )
}

/// Map a heartbeat to an event (`None`: accepted, but not worth storing), or explain why it
/// was rejected.
pub fn to_event(
    hb: &Heartbeat,
    now: DateTime<Utc>,
    hasher: &hindsight_core::privacy::Hasher,
) -> Result<Option<Event>, &'static str> {
    let ts = match hb.time {
        Some(t) if t.is_finite() => {
            let ms = (t * 1000.0) as i64;
            Utc.timestamp_millis_opt(ms)
                .single()
                .ok_or("invalid time")?
        }
        Some(_) => return Err("invalid time"),
        None => now,
    };
    if ts > now + Duration::minutes(5) {
        return Err("time is in the future");
    }
    if ts < now - Duration::days(7) {
        return Err("time is too old");
    }

    let category = hb.category.as_deref().unwrap_or("coding");
    if category == "ai coding" {
        // The editor's AI wrote it: not a sign of a person at all.
        return Ok(None);
    }
    if hb.kind.as_deref() == Some("domain")
        || matches!(category, "browsing" | "researching" | "learning")
    {
        // A browser plugin's: visiting a site says nothing about working on the project.
        return Ok(None);
    }
    let kind = if category == "code reviewing" {
        EventKind::DiffReviewed
    } else if hb.is_edit() {
        EventKind::EditorActivity
    } else {
        EventKind::UserActive
    };

    let mut meta = EventMeta::default();
    if let Some(entity) = hb.entity.as_deref() {
        meta.entity_hash = Some(hasher.hash(entity));
        meta.language = hb
            .language
            .clone()
            .or_else(|| hook::language_from_path(entity).map(str::to_string));
    }
    Ok(Some(
        Event::new(ts, Source::Editor, kind)
            .with_project(hb.project.clone())
            .with_meta(meta),
    ))
}

/// Store `event` (if any) and return the id to report: plugins expect one either way.
fn store(s: &AppState, event: Option<Event>) -> Result<Uuid, ApiError> {
    match event {
        Some(event) => {
            s.db.insert_event(&event)?;
            Ok(event.id)
        }
        None => Ok(Uuid::now_v7()),
    }
}

fn accepted_body(hb: &Heartbeat, id: Uuid) -> Value {
    json!({
        "data": {
            "id": id,
            "entity": hb.entity.as_deref().map(|_| "[hashed]"),
            "type": hb.kind,
            "time": hb.time,
        }
    })
}

async fn single(
    State(s): State<AppState>,
    Json(body): Json<OneOrMany>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let hasher = s.db.hasher()?;
    let now = Utc::now();
    match body {
        OneOrMany::One(hb) => {
            let event = to_event(&hb, now, &hasher).map_err(ApiError::bad_request)?;
            let id = store(&s, event)?;
            Ok((StatusCode::CREATED, Json(accepted_body(&hb, id))))
        }
        OneOrMany::Many(list) => bulk_inner(&s, &list, now, &hasher),
    }
}

async fn bulk(
    State(s): State<AppState>,
    Json(list): Json<Vec<Heartbeat>>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let hasher = s.db.hasher()?;
    bulk_inner(&s, &list, Utc::now(), &hasher)
}

fn bulk_inner(
    s: &AppState,
    list: &[Heartbeat],
    now: DateTime<Utc>,
    hasher: &hindsight_core::privacy::Hasher,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if list.len() > 1000 {
        return Err(ApiError::bad_request("too many heartbeats (max 1000)"));
    }
    let mut responses = Vec::with_capacity(list.len());
    for hb in list {
        match to_event(hb, now, hasher) {
            Ok(event) => {
                let id = store(s, event)?;
                responses.push(json!([accepted_body(hb, id), 201]));
            }
            Err(msg) => responses.push(json!([{ "error": msg }, 400])),
        }
    }
    Ok((StatusCode::CREATED, Json(json!({ "responses": responses }))))
}

async fn statusbar_today(State(s): State<AppState>) -> Result<Json<Value>, ApiError> {
    let r = s.today.get(&s.db, &s.cfg).await?;
    let total = (r.human_seconds + r.ai_assisted_seconds) as f64;
    let (h, m) = (
        (total / 3600.0).floor() as u64,
        ((total % 3600.0) / 60.0).floor() as u64,
    );
    Ok(Json(json!({
        "data": {
            "grand_total": {
                "decimal": format!("{:.2}", total / 3600.0),
                "digital": format!("{h}:{m:02}"),
                "hours": h,
                "minutes": m,
                "text": human_readable(total),
                "total_seconds": total,
                "human_seconds": r.human_seconds,
                "ai_assisted_seconds": r.ai_assisted_seconds,
            },
            "range": { "date": r.date, "text": "Today", "timezone": "local" },
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hindsight_core::privacy::Hasher;

    fn hasher() -> Hasher {
        Hasher::new([3; 32])
    }

    fn hb(v: Value) -> Heartbeat {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn file_heartbeat_becomes_editor_activity_with_hashed_entity() {
        let now = Utc::now();
        let e = to_event(
            &hb(json!({
                "entity": "/home/me/proj/src/lib.rs", "type": "file",
                "time": now.timestamp() as f64, "project": "proj", "is_write": true,
                "branch": "main", "lines": 120
            })),
            now,
            &hasher(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(e.kind, EventKind::EditorActivity);
        assert_eq!(e.source, Source::Editor);
        assert_eq!(e.project.as_deref(), Some("proj"));
        assert_eq!(e.meta.language.as_deref(), Some("Rust"));
        let json = serde_json::to_string(&e).unwrap();
        assert!(!json.contains("lib.rs") && !json.contains("/home/me"));
    }

    /// The kind a heartbeat becomes, if it is stored at all.
    fn kind_of(v: Value) -> Option<EventKind> {
        to_event(&hb(v), Utc::now(), &hasher())
            .unwrap()
            .map(|e| e.kind)
    }

    #[test]
    fn opening_a_file_or_moving_around_in_it_is_only_presence() {
        let file = json!({"entity": "src/lib.rs", "type": "file", "lineno": 40});
        assert_eq!(kind_of(file.clone()), Some(EventKind::UserActive));
        let mut not_saved = file.clone();
        not_saved["is_write"] = json!(false);
        assert_eq!(kind_of(not_saved), Some(EventKind::UserActive));
        let mut typed = file.clone();
        typed["human_line_changes"] = json!(3);
        assert_eq!(kind_of(typed), Some(EventKind::EditorActivity));
        let mut untouched = file;
        untouched["human_line_changes"] = json!(0);
        assert_eq!(kind_of(untouched), Some(EventKind::UserActive));
    }

    #[test]
    fn presence_from_the_editor_keeps_its_project_and_language() {
        let e = to_event(
            &hb(json!({"entity": "src/lib.rs", "type": "file", "project": "proj"})),
            Utc::now(),
            &hasher(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(e.source, Source::Editor);
        assert_eq!(e.project.as_deref(), Some("proj"));
        assert_eq!(e.meta.language.as_deref(), Some("Rust"));
        assert!(!e.is_contribution());
    }

    #[test]
    fn the_editors_ai_writing_code_is_not_stored() {
        let ai = json!({"entity": "a.rs", "category": "ai coding", "is_write": true});
        assert_eq!(kind_of(ai), None);
    }

    #[test]
    fn browser_heartbeats_are_not_stored() {
        let domain = json!({"entity": "docs.rs", "type": "domain"});
        assert_eq!(kind_of(domain), None);
        for category in ["browsing", "researching", "learning"] {
            let page = json!({"entity": "https://docs.rs", "type": "url", "category": category});
            assert_eq!(kind_of(page), None, "{category}");
        }
    }

    #[test]
    fn code_reviewing_is_diff_reviewed() {
        let e = to_event(
            &hb(json!({"entity": "x.rs", "type": "file", "category": "code reviewing"})),
            Utc::now(),
            &hasher(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(e.kind, EventKind::DiffReviewed);
    }

    #[test]
    fn rejects_future_and_ancient_times() {
        let now = Utc::now();
        let future = (now + Duration::hours(1)).timestamp() as f64;
        let old = (now - Duration::days(30)).timestamp() as f64;
        assert!(to_event(&hb(json!({"entity": "a", "time": future})), now, &hasher()).is_err());
        assert!(to_event(&hb(json!({"entity": "a", "time": old})), now, &hasher()).is_err());
    }

    #[test]
    fn missing_time_defaults_to_now() {
        let now = Utc::now();
        let e = to_event(&hb(json!({"entity": "a"})), now, &hasher())
            .unwrap()
            .unwrap();
        assert_eq!(e.ts, now);
    }

    #[test]
    fn body_accepts_object_or_array() {
        let one: OneOrMany = serde_json::from_value(json!({"entity": "a"})).unwrap();
        assert!(matches!(one, OneOrMany::One(_)));
        let many: OneOrMany = serde_json::from_value(json!([{"entity": "a"}])).unwrap();
        assert!(matches!(many, OneOrMany::Many(_)));
    }
}

//! `POST /v1/editor`: what the Hindsight editor extension saw, in its own terms. The Zed
//! language server (`hindsight-daemon lsp`) makes the same reports and stores them with
//! [`record`] without going through HTTP.
//!
//! Unlike a WakaTime heartbeat, which fires when you open a file or move the cursor, the
//! extension only reports two things, and says exactly how much happened:
//!
//! * `edit`: you changed a file. It counts the characters you typed (keystroke-sized
//!   changes, key auto-repeat left out) apart from everything else (pastes, completions,
//!   snippets, the agent rewriting an open file). The event carries the total as `text_len`
//!   and the typed share as `typed_permille`, so an edit is judged like a prompt: a few
//!   typed characters reach only a minute (see `hindsight_core::attention`).
//! * `review`: you spent a while looking at a diff you hadn't looked at yet.
//! * `read`: you spent a while reading a file, scrolling or clicking in it. A review only
//!   if an agent edited the file since you last reviewed it (see `crate::review`), so
//!   reviewing an agent's work counts wherever it showed you the change; otherwise nothing
//!   is recorded.
//! * `lines`: the text of lines you typed (mostly keystrokes, not pasted, completed or
//!   written by the agent). Not an event: each line is key-hashed into the local
//!   `typed_lines` table and the text dropped, so a commit can count which of its lines
//!   are yours (see `claim_typed_lines` in `crate::db`). Nothing about them is uploaded but
//!   that count.
//!
//! The extension sends the file's path so the daemon can name the project and language and
//! key-hash the path. The path itself is never stored. It also says which editor it runs
//! in, so the dashboard can say VS Code or Cursor rather than "Editor".

use std::path::Path;

use axum::extract::State;
use axum::Json;
use chrono::{DateTime, Duration, TimeZone, Utc};
use hindsight_core::privacy::{typed_permille, Hasher};
use hindsight_core::{app, Event, EventKind, EventMeta, Source};
use serde::Deserialize;

use crate::api::PROJECT_LOOKBACK_MIN;
use crate::api::{ApiError, AppState};
use crate::db::Db;
use crate::{git, hook, review};

/// Most reports in one request.
pub const MAX_REPORTS: usize = 200;
/// How late a report may arrive: the extension batches edits for a few seconds, and holds
/// them while the daemon is restarting.
const MAX_AGE_MIN: i64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    Edit,
    Review,
    Read,
    Lines,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditorReport {
    pub kind: ReportKind,
    /// When it happened (for an edit, the last change in the batch), unix milliseconds.
    /// Defaults to now.
    pub ts: Option<i64>,
    /// Absolute path of the file. Stored hashed, and relative to its project (never a path
    /// outside it).
    pub file: Option<String>,
    /// The editor's workspace folder holding the file, used to name the project when the
    /// file isn't in a git repo. Never stored.
    pub workspace: Option<String>,
    /// Characters you typed.
    #[serde(default)]
    pub typed_chars: u32,
    /// Characters changed some other way: pasted, completed, or rewritten from outside.
    #[serde(default)]
    pub other_chars: u32,
    /// Of `typed_chars`, the keystrokes that only deleted (Backspace, Delete). `edit`
    /// reports only; absent from extensions that predate it.
    #[serde(default)]
    pub deleted_keys: Option<u32>,
    /// The editor, by its own name (VS Code's `env.appName`: `Visual Studio Code`,
    /// `Cursor`...). Stored only as one of the names in `hindsight_core::app`; any other
    /// name is dropped.
    #[serde(default)]
    pub app: Option<String>,
    /// `lines` reports only: the lines you typed, as they read now. Hashed, never stored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
}

/// Most lines in one `lines` report.
pub const MAX_LINES: usize = 2_000;

/// The keyed hashes of the lines a `lines` report says you typed (short lines left out, as
/// commits leave them out), or why it was rejected.
fn typed_line_hashes(
    r: &EditorReport,
    now: DateTime<Utc>,
    hasher: &Hasher,
) -> Result<(DateTime<Utc>, Vec<String>), &'static str> {
    let ts = report_ts(r, now)?;
    if r.typed_chars != 0 || r.other_chars != 0 || r.deleted_keys.is_some() {
        return Err("a lines report has no character counts");
    }
    if r.lines.len() > MAX_LINES {
        return Err("too many lines in one report");
    }
    let hashes = r
        .lines
        .iter()
        .filter_map(|l| hook::tracked_line(l))
        .filter(|l| l.chars().count() <= crate::typing::MAX_TYPED_LINE_CHARS)
        .map(|l| hook::line_hash(hasher, l))
        .collect();
    Ok((ts, hashes))
}

fn report_ts(r: &EditorReport, now: DateTime<Utc>) -> Result<DateTime<Utc>, &'static str> {
    let ts = match r.ts {
        Some(ms) => Utc.timestamp_millis_opt(ms).single().ok_or("invalid ts")?,
        None => now,
    };
    if ts > now + Duration::minutes(1) {
        return Err("ts is in the future");
    }
    if ts < now - Duration::minutes(MAX_AGE_MIN) {
        return Err("ts is too old");
    }
    Ok(ts)
}

/// The project a report belongs to: the file's git repo, else its workspace folder, else
/// the folder it's in.
fn project(r: &EditorReport) -> Option<String> {
    let dir = r.file.as_deref().map(Path::new).and_then(Path::parent);
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    if let Some(root) = dir.and_then(git::repo_root) {
        // Typed lines are matched to commits by project name: a worktree's must be its
        // repo's, as the commit's is.
        return git::main_repo(&root).name;
    }
    r.workspace
        .as_deref()
        .map(Path::new)
        .and_then(name)
        .or_else(|| dir.and_then(name))
}

/// The folder the file's path in the event is relative to: the file's git checkout (the
/// worktree it's in, not the main repo), else its workspace folder, else the folder it's in.
fn project_root(r: &EditorReport) -> Option<std::path::PathBuf> {
    let dir = r.file.as_deref().map(Path::new).and_then(Path::parent);
    dir.and_then(git::repo_root)
        .or_else(|| r.workspace.as_deref().map(std::path::PathBuf::from))
        .or_else(|| dir.map(Path::to_path_buf))
}

/// Map an `edit` or `review` report to an event, or explain why it was rejected.
pub fn to_event(
    r: &EditorReport,
    now: DateTime<Utc>,
    hasher: &Hasher,
) -> Result<Event, &'static str> {
    let ts = report_ts(r, now)?;
    if !r.lines.is_empty() {
        return Err("only a lines report carries lines");
    }

    let mut meta = EventMeta::default();
    let kind = match r.kind {
        ReportKind::Edit => {
            let total = r.typed_chars.saturating_add(r.other_chars);
            if total == 0 {
                return Err("an edit must change something");
            }
            if r.deleted_keys.is_some_and(|d| d > r.typed_chars) {
                return Err("more deletions than keystrokes");
            }
            meta.text_len = Some(total);
            meta.typed_permille = typed_permille(r.typed_chars, total);
            meta.deleted_keys = r.deleted_keys;
            EventKind::EditorActivity
        }
        ReportKind::Review | ReportKind::Read => {
            if r.typed_chars != 0 || r.other_chars != 0 || r.deleted_keys.is_some() {
                return Err("a review has no character counts");
            }
            if r.kind == ReportKind::Read && r.file.is_none() {
                return Err("a read report names its file");
            }
            EventKind::DiffReviewed
        }
        ReportKind::Lines => return Err("a lines report is not an event"),
    };
    meta.app = r
        .app
        .as_deref()
        .and_then(app::from_name)
        .map(str::to_string);
    if let Some(file) = r.file.as_deref() {
        meta.entity_hash = Some(hasher.hash(file));
        meta.language = hook::language_from_path(file).map(str::to_string);
        meta.file_path = project_root(r).and_then(|root| git::project_path(&root, &root, file));
    }
    Ok(Event::new(ts, Source::Editor, kind)
        .with_project(project(r))
        .with_meta(meta))
}

pub async fn post(
    State(s): State<AppState>,
    Json(reports): Json<Vec<EditorReport>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let accepted = record(&s.db, &reports, Utc::now())?;
    Ok(Json(serde_json::json!({ "accepted": accepted })))
}

/// Store reports as events: the VS Code extension's, through `post`, and the Zed language
/// server's (`crate::lsp`), directly. All or nothing, like `/v1/events`: the sender retries
/// the whole batch. A rejected batch is a 400, which retrying won't fix.
pub fn record(db: &Db, reports: &[EditorReport], now: DateTime<Utc>) -> Result<usize, ApiError> {
    if reports.len() > MAX_REPORTS {
        return Err(ApiError::bad_request(format!(
            "too many reports in one request (max {MAX_REPORTS})"
        )));
    }
    let hasher = db.hasher()?;
    let (line_reports, event_reports): (Vec<_>, Vec<_>) =
        reports.iter().partition(|r| r.kind == ReportKind::Lines);
    let checked = event_reports
        .iter()
        .map(|r| Ok((*r, to_event(r, now, &hasher)?)))
        .collect::<Result<Vec<_>, &'static str>>()
        .map_err(ApiError::bad_request)?;
    // A file you read is a review only if an agent edited it since you last reviewed it.
    // A diff you reviewed is a review either way, and reviews the agent's edit with it.
    let mut events = Vec::with_capacity(checked.len());
    for (r, e) in checked {
        let agent_edit = match (r.kind, r.file.as_deref()) {
            (ReportKind::Review | ReportKind::Read, Some(file)) => {
                review::take_agent_edit(db, &hasher, file, now)?
            }
            _ => false,
        };
        if r.kind != ReportKind::Read || agent_edit {
            events.push(e);
        }
    }
    let typed = line_reports
        .iter()
        .map(|r| Ok((project(r), typed_line_hashes(r, now, &hasher)?)))
        .collect::<Result<Vec<_>, &'static str>>()
        .map_err(ApiError::bad_request)?;
    // An untitled buffer, or a file outside any folder: the project you were last in.
    let recent =
        if events.iter().any(|e| e.project.is_none()) || typed.iter().any(|(p, _)| p.is_none()) {
            db.recent_project(now - Duration::minutes(PROJECT_LOOKBACK_MIN))?
        } else {
            None
        };
    for e in events.iter_mut().filter(|e| e.project.is_none()) {
        e.project = recent.clone();
    }
    for e in &events {
        db.insert_event(e)?;
    }
    for (p, (ts, hashes)) in &typed {
        if let Some(p) = p.as_ref().or(recent.as_ref()) {
            if !hashes.is_empty() {
                db.add_typed_lines(p, hashes, *ts)?;
            }
        }
    }
    Ok(events.len() + typed.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn hasher() -> Hasher {
        Hasher::new([5; 32])
    }

    fn report(v: Value) -> EditorReport {
        serde_json::from_value(v).unwrap()
    }

    fn event(v: Value) -> Result<Event, &'static str> {
        to_event(&report(v), Utc::now(), &hasher())
    }

    #[test]
    fn an_edit_says_how_much_was_typed() {
        let e = event(json!({
            "kind": "edit", "file": "/home/me/notes/src/lib.rs",
            "typed_chars": 30, "other_chars": 90
        }))
        .unwrap();
        assert_eq!(e.kind, EventKind::EditorActivity);
        assert_eq!(e.source, Source::Editor);
        assert_eq!(e.meta.text_len, Some(120));
        assert_eq!(e.meta.typed_permille, Some(250));
        assert_eq!(e.meta.language.as_deref(), Some("Rust"));
        assert!(e.meta.entity_hash.is_some());
        // Not in a git repo or a workspace: the project is the file's folder.
        assert_eq!(e.meta.file_path.as_deref(), Some("lib.rs"));
        let json = serde_json::to_string(&e).unwrap();
        assert!(!json.contains("/home/me"));
    }

    #[test]
    fn an_edit_says_how_many_keystrokes_deleted() {
        let e = event(json!({"kind": "edit", "typed_chars": 40, "deleted_keys": 6})).unwrap();
        assert_eq!(e.meta.deleted_keys, Some(6));
        let none = event(json!({"kind": "edit", "typed_chars": 40, "deleted_keys": 0})).unwrap();
        assert_eq!(none.meta.deleted_keys, Some(0));
        // An extension from before deletions were counted.
        let old = event(json!({"kind": "edit", "typed_chars": 40})).unwrap();
        assert_eq!(old.meta.deleted_keys, None);
        // Deletions are some of the keystrokes, and only on an edit.
        assert!(event(
            json!({"kind": "edit", "typed_chars": 4, "other_chars": 90, "deleted_keys": 5})
        )
        .is_err());
        assert!(event(json!({"kind": "review", "deleted_keys": 0})).is_err());
    }

    #[test]
    fn the_editor_is_named_only_from_the_known_list() {
        let named = |app: &str| {
            event(json!({"kind": "edit", "typed_chars": 1, "app": app}))
                .unwrap()
                .meta
                .app
        };
        assert_eq!(named("Visual Studio Code").as_deref(), Some("VS Code"));
        assert_eq!(named("Cursor").as_deref(), Some("Cursor"));
        // An editor Hindsight doesn't know still counts, just unnamed.
        assert_eq!(named("My Fork of Code"), None);
        let old = event(json!({"kind": "edit", "typed_chars": 1})).unwrap();
        assert_eq!(old.meta.app, None);
    }

    #[test]
    fn an_edit_that_changes_nothing_is_rejected() {
        assert!(event(json!({"kind": "edit", "file": "a.rs"})).is_err());
    }

    #[test]
    fn a_review_is_diff_reviewed_without_counts() {
        let e = event(json!({"kind": "review", "file": "a.rs"})).unwrap();
        assert_eq!(e.kind, EventKind::DiffReviewed);
        assert_eq!(e.meta.text_len, None);
        assert!(event(json!({"kind": "review", "typed_chars": 5})).is_err());
    }

    #[test]
    fn reading_a_file_is_a_review_only_after_an_agent_edited_it() {
        let db = Db::open_in_memory().unwrap();
        let now = Utc::now();
        let dir = std::env::temp_dir().join(format!("hs-editor-{}", uuid::Uuid::now_v7()));
        let file = dir.join("a.rs").to_string_lossy().into_owned();
        let read = || {
            let r = report(json!({"kind": "read", "file": file}));
            record(&db, &[r], now).map_err(|e| e.1).unwrap()
        };
        let reviews = || {
            db.events_between(now - Duration::minutes(1), now + Duration::minutes(1))
                .unwrap()
                .iter()
                .filter(|e| e.kind == EventKind::DiffReviewed)
                .count()
        };
        assert_eq!(read(), 0);
        let hasher = db.hasher().unwrap();
        review::note_agent_edit(&db, &hasher, "a.rs", Some(&dir.to_string_lossy()), now).unwrap();
        assert_eq!(read(), 1);
        assert_eq!(reviews(), 1);
        // Already reviewed.
        assert_eq!(read(), 0);
        // A diff review always counts, and reviews the agent's edit too.
        review::note_agent_edit(&db, &hasher, &file, None, now).unwrap();
        let diff = report(json!({"kind": "review", "file": file}));
        assert_eq!(record(&db, &[diff], now).map_err(|e| e.1).unwrap(), 1);
        assert_eq!(read(), 0);
        assert_eq!(reviews(), 2);
        assert!(event(json!({"kind": "read"})).is_err());
    }

    #[test]
    fn the_project_is_the_workspace_folder_outside_a_repo() {
        let dir = std::env::temp_dir().join(format!("hs-editor-{}", uuid::Uuid::now_v7()));
        let file = dir.join("deep").join("x.py");
        let r = report(json!({
            "kind": "edit", "typed_chars": 1,
            "file": file.to_string_lossy(), "workspace": dir.to_string_lossy()
        }));
        assert_eq!(
            project(&r),
            dir.file_name().map(|n| n.to_string_lossy().into_owned())
        );
        let bare =
            report(json!({"kind": "edit", "typed_chars": 1, "file": file.to_string_lossy()}));
        assert_eq!(project(&bare).as_deref(), Some("deep"));
    }

    #[test]
    fn the_project_is_the_repo_when_there_is_one() {
        let dir = std::env::temp_dir().join(format!("hs-editor-{}", uuid::Uuid::now_v7()));
        let repo = dir.join("myrepo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let r = report(json!({
            "kind": "edit", "typed_chars": 1,
            "file": repo.join("src").join("a.rs").to_string_lossy(),
            "workspace": dir.to_string_lossy()
        }));
        assert_eq!(project(&r).as_deref(), Some("myrepo"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_lines_are_hashed_into_the_project_and_claimed_by_a_commit() {
        let db = Db::open_in_memory().unwrap();
        let dir = std::env::temp_dir().join(format!("hs-lines-{}", uuid::Uuid::now_v7()));
        let repo = dir.join("myrepo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let file = repo.join("src").join("a.rs");
        let r = report(json!({
            "kind": "lines", "file": file.to_string_lossy(),
            "lines": ["let typed_by_hand = 42;", "short", "    let also_typed = true;"]
        }));
        assert_eq!(record(&db, &[r], Utc::now()).ok(), Some(1));
        // Not an event: nothing to upload.
        assert!(db
            .recent_project(Utc::now() - Duration::hours(1))
            .unwrap()
            .is_none());
        let hasher = db.hasher().unwrap();
        let h = |l: &str| hook::line_hash(&hasher, l);
        let commit = [
            h("let typed_by_hand = 42;"),
            h("let also_typed = true;"),
            h("let the_agent_wrote_this = 1;"),
        ];
        assert_eq!(db.claim_typed_lines("myrepo", &commit).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_only_travel_in_lines_reports() {
        let db = Db::open_in_memory().unwrap();
        let bad = [
            json!({"kind": "edit", "typed_chars": 1, "lines": ["let x = something();"]}),
            json!({"kind": "lines", "typed_chars": 1, "lines": ["let x = something();"]}),
        ];
        for b in bad {
            assert!(record(&db, &[report(b)], Utc::now()).is_err());
        }
        let many: Vec<String> = (0..=MAX_LINES)
            .map(|i| format!("let line_{i} = 0;"))
            .collect();
        let r = report(json!({"kind": "lines", "lines": many}));
        assert!(record(&db, &[r], Utc::now()).is_err());
    }

    #[test]
    fn rejects_unknown_fields_and_odd_times() {
        assert!(serde_json::from_value::<EditorReport>(
            json!({"kind": "edit", "typed_chars": 1, "text": "fn main() {}"})
        )
        .is_err());
        let now = Utc::now();
        let late = (now - Duration::minutes(30)).timestamp_millis();
        let soon = (now + Duration::minutes(5)).timestamp_millis();
        assert!(event(json!({"kind": "edit", "typed_chars": 1, "ts": late})).is_err());
        assert!(event(json!({"kind": "edit", "typed_chars": 1, "ts": soon})).is_err());
        let recent = (now - Duration::seconds(20)).timestamp_millis();
        let e = event(json!({"kind": "edit", "typed_chars": 1, "ts": recent})).unwrap();
        assert_eq!(e.ts.timestamp_millis(), recent);
    }
}

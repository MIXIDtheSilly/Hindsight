//! Wire types shared by the daemon, the server and the desktop app.
//!
//! Devices upload their hash-chained event batches and the server computes all credited
//! time itself, so a modified client cannot report hours it didn't earn. Events carry no
//! content: only kinds, timestamps, lengths and keyed hashes (see [`crate::event`]).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::attention::AttentionConfig;
pub use crate::attention::MinuteBucket;
use crate::chain::{self, Batch, ChainError};
use crate::event::Event;
use crate::rollup::DayRollup;

// ---------------------------------------------------------------------------
// Upload (daemon -> server)
// ---------------------------------------------------------------------------

/// Most batches the server accepts in one upload.
pub const MAX_UPLOAD_BATCHES: usize = 500;
/// Most events the server accepts in one upload. A single batch may be this large (a
/// daemon that sealed a long offline stretch at once); otherwise the daemon sends batches
/// in chunks of about [`UPLOAD_CHUNK_EVENTS`].
pub const MAX_UPLOAD_EVENTS: usize = 50_000;
/// How many events the daemon aims to put in one upload request.
pub const UPLOAD_CHUNK_EVENTS: usize = 2_000;

/// A sealed batch as it travels over the wire. Hashes are lowercase hex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireBatch {
    pub seq: u64,
    pub prev_hash: String,
    pub hash: String,
    pub events: Vec<Event>,
}

impl From<&Batch> for WireBatch {
    fn from(b: &Batch) -> Self {
        WireBatch {
            seq: b.seq,
            prev_hash: chain::to_hex(&b.prev_hash),
            hash: chain::to_hex(&b.hash),
            events: b.events.clone(),
        }
    }
}

impl WireBatch {
    /// Parse the hex hashes. Verifies nothing; see [`chain::verify_link`].
    pub fn decode(self) -> Result<Batch, ChainError> {
        Ok(Batch {
            seq: self.seq,
            prev_hash: chain::from_hex(&self.prev_hash)?,
            hash: chain::from_hex(&self.hash)?,
            events: self.events,
        })
    }
}

/// `POST /api/v1/batches`: the next batches of this device's chain, in order. The first
/// one must follow the server's head (see [`ServerHead`]). Batches the server already has
/// are accepted again if they are identical, so retries are safe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadRequest {
    pub schema_version: u16,
    pub batches: Vec<WireBatch>,
}

/// The rules the server credits time with. The daemon uses them for its offline estimate
/// so it matches what the server computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditRules {
    /// Attention window in seconds.
    pub window_s: i64,
    /// Seconds you have to react for Watching to count.
    pub confirm_s: i64,
    /// Credited time must lie within this many seconds of a contribution; 0 means no limit.
    /// Missing (an older server) means the default.
    #[serde(default = "default_contribution_s")]
    pub contribution_s: i64,
}

fn default_contribution_s() -> i64 {
    crate::attention::DEFAULT_CONTRIBUTION_SECS
}

impl CreditRules {
    pub fn attention(&self) -> AttentionConfig {
        let mut cfg = AttentionConfig::with_seconds(self.window_s)
            .with_contribution_secs(self.contribution_s);
        cfg.confirm_within = Some(chrono::Duration::seconds(self.confirm_s.max(0)));
        cfg
    }
}

impl Default for CreditRules {
    fn default() -> Self {
        AttentionConfig::default().into()
    }
}

impl From<AttentionConfig> for CreditRules {
    fn from(cfg: AttentionConfig) -> Self {
        CreditRules {
            window_s: cfg.window.num_seconds(),
            confirm_s: cfg.confirm_within.map_or(0, |d| d.num_seconds()),
            contribution_s: cfg.contribution_within.map_or(0, |d| d.num_seconds()),
        }
    }
}

/// `GET /api/v1/batches/head`: the newest batch the server holds for this device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHead {
    /// 0 when nothing has been uploaded yet.
    pub seq: u64,
    /// Hex hash of batch `seq`; `None` when `seq` is 0.
    pub hash: Option<String>,
    pub rules: CreditRules,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadResponse {
    /// Server clock when the upload was received (stored with every batch).
    pub received_at: DateTime<Utc>,
    /// The server's head after this upload.
    pub head: ServerHead,
    /// Batches newly stored by this upload (re-sent ones don't count).
    pub accepted_batches: u32,
    pub accepted_events: u32,
    /// The server's receipt for this upload, for the daemon to record as an event right
    /// away (see [`crate::receipt`]). Missing from servers that predate receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
}

/// Latest hash-chain head of a device (local status).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainHead {
    /// Sequence number of the newest sealed batch.
    pub seq: u64,
    /// Hex blake3 hash of that batch.
    pub hash: String,
    /// Total number of events sealed into the chain so far.
    pub event_count: u64,
    #[serde(default, with = "chrono::serde::ts_milliseconds_option")]
    pub last_event_ts: Option<DateTime<Utc>>,
}

// ---------------------------------------------------------------------------
// Device-code login (RFC 8628 style)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceCodeRequest {
    /// Human-friendly device name, e.g. the hostname.
    pub device_name: String,
    pub platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceTokenRequest {
    pub device_code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceTokenResponse {
    /// Per-device API key. Shown once; the server stores only a hash.
    pub api_key: String,
    pub device_id: Uuid,
    pub username: String,
    /// The user's Slack ID from Hack Club Auth, for showing their Slack profile picture.
    #[serde(default)]
    pub slack_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTokenError {
    AuthorizationPending,
    SlowDown,
    ExpiredToken,
    AccessDenied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceErrorBody {
    pub error: DeviceTokenError,
}

// ---------------------------------------------------------------------------
// Stats (WakaTime / Hackatime compatible, plus Hindsight extras)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsProject {
    pub name: String,
    pub total_seconds: f64,
    pub percent: f64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsData {
    pub username: String,
    pub range: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub total_seconds: f64,
    pub human_readable_total: String,
    pub daily_average: f64,
    pub human_readable_daily_average: String,
    pub projects: Vec<StatsProject>,
    pub languages: Vec<StatsProject>,
    pub editors: Vec<StatsProject>,
    pub status: String,
    pub is_up_to_date: bool,
    // Hindsight extras. `total_seconds` is Effort: Hands-on + Watching.
    /// Hands-on.
    pub human_seconds: f64,
    /// Watching.
    pub ai_assisted_seconds: f64,
    /// Unattended: agent time nobody was watching. Not part of the total.
    #[serde(default)]
    pub unattended_seconds: f64,
    pub checkin_count: u64,
}

/// WakaTime wraps stats in `{ "data": { ... } }`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsResponse {
    pub data: StatsData,
}

/// `1 hr 5 mins` style, as WakaTime prints it.
pub fn human_readable(seconds: f64) -> String {
    let total_min = (seconds.max(0.0) / 60.0).floor() as u64;
    let (h, m) = (total_min / 60, total_min % 60);
    match (h, m) {
        (0, 0) => "0 mins".to_string(),
        (0, m) => format!("{m} min{}", if m == 1 { "" } else { "s" }),
        (h, 0) => format!("{h} hr{}", if h == 1 { "" } else { "s" }),
        (h, m) => format!(
            "{h} hr{} {m} min{}",
            if h == 1 { "" } else { "s" },
            if m == 1 { "" } else { "s" }
        ),
    }
}

// ---------------------------------------------------------------------------
// Local daemon API (desktop app / CLI -> daemon)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub uptime_s: u64,
    pub event_count: u64,
    pub pending_events: u64,
    pub chain_head: Option<ChainHead>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub logged_in: bool,
    /// The Hindsight username this computer is signed in as.
    #[serde(default)]
    pub username: Option<String>,
    /// Slack ID of the signed-in user, when Hack Club Auth shared it.
    #[serde(default)]
    pub slack_id: Option<String>,
    pub snoozed_until: Option<DateTime<Utc>>,
    /// Attention window length in seconds, as set by the server.
    pub attention_window_s: i64,
    /// Seconds you have to react for Watching to count, as set by the server.
    #[serde(default)]
    pub confirm_window_s: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByteQuestion {
    pub id: Uuid,
    pub text: String,
    /// Which Byte sprite to show: `wave`, `happy` or `nerd`.
    pub mood: String,
    pub project: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByteNextResponse {
    pub question: Option<ByteQuestion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckinRequest {
    /// `None` when skipped.
    pub question_id: Option<Uuid>,
    pub skipped: bool,
    /// The answer. Only its length and hash are ever stored.
    #[serde(default)]
    pub answer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteRequest {
    /// Only its length and hash are ever stored.
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnoozeRequest {
    pub minutes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecapProject {
    pub project: Option<String>,
    /// Hands-on: prompting, reviewing, editing, answering check-ins, or any input at the
    /// computer. (Field name kept for wire compatibility.)
    pub human_seconds: u64,
    /// Watching: an agent was working while you were there, hands off, and you reacted
    /// within 20s afterwards. Counts toward effort. (Field name kept for wire compatibility.)
    pub ai_assisted_seconds: u64,
    /// Unattended: an agent was running with no one there. Not effort.
    #[serde(default)]
    pub unattended_seconds: u64,
}

/// `GET /api/v1/checkins`: your own Byte answers, notes and snapshots. Only the devices of
/// the user who wrote them can read them; they never appear in public stats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckinEntry {
    pub ts: DateTime<Utc>,
    pub kind: Option<crate::event::CheckinKind>,
    pub project: Option<String>,
    /// `None` for snapshots, and for check-ins recorded before text was uploaded.
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckinsResponse {
    pub checkins: Vec<CheckinEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recap {
    pub date: String,
    pub human_seconds: u64,
    pub ai_assisted_seconds: u64,
    #[serde(default)]
    pub unattended_seconds: u64,
    pub checkins: u64,
    pub projects: Vec<RecapProject>,
    /// True when the server couldn't be reached and the daemon counted locally instead.
    /// The server's number is the official one.
    #[serde(default)]
    pub estimated: bool,
}

impl Recap {
    /// Everything that counts: Hands-on plus Watching.
    pub fn effort_seconds(&self) -> u64 {
        self.human_seconds + self.ai_assisted_seconds
    }

    /// Effort plus Unattended. The two never overlap.
    pub fn total_seconds(&self) -> u64 {
        self.effort_seconds() + self.unattended_seconds
    }
}

// ---------------------------------------------------------------------------
// History (daemon -> server): official per-day time, all devices
// ---------------------------------------------------------------------------

/// Longest span `GET /api/v1/history` answers in one request.
pub const MAX_HISTORY_DAYS: i64 = 400;

/// One project's credited time on one local day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryProject {
    pub project: Option<String>,
    pub human_seconds: u64,
    pub ai_assisted_seconds: u64,
    pub unattended_seconds: u64,
    pub checkins: u64,
}

/// A local calendar day (`YYYY-MM-DD` in the time zone the request named).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryDay {
    pub date: String,
    pub projects: Vec<HistoryProject>,
}

/// Agent-written lines from one local day and project that were checked a week later, and
/// how many were still in the repo. All devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptDay {
    pub date: String,
    pub project: Option<String>,
    pub lines: u64,
    pub kept: u64,
}

/// `GET /api/v1/history?start=<ms>&end=<ms>&tz=<IANA name>`: days with any credited time,
/// oldest first. Days without time are left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryResponse {
    pub days: Vec<HistoryDay>,
    /// Kept agent code per day and project. `None` from servers older than
    /// `PUT /api/v1/extras`, which don't know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<Vec<KeptDay>>,
    /// Day summaries in the range, from whichever device wrote them first.
    #[serde(default)]
    pub summaries: Vec<DaySummary>,
}

/// `GET /api/v1/rollups?start=<ms>&end=<ms>&tz=<IANA name>`: your *other* devices' days,
/// rolled up by the server from their uploaded events the same way the daemon rolls up its
/// own, and merged across those devices. The daemon adds them to its own days. Days with
/// nothing on them are left out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RollupsResponse {
    pub days: Vec<DayRollup>,
}

// ---------------------------------------------------------------------------
// Dashboard extras (daemon -> server): what the dashboard shows that isn't in events
// ---------------------------------------------------------------------------

/// Longest day summary, in characters.
pub const MAX_SUMMARY_CHARS: usize = 400;
/// Most kept-code rows one device may hold on the server.
pub const MAX_KEPT_ROWS: usize = 50_000;
/// Most day summaries in one upload.
pub const MAX_SUMMARIES: usize = 2_000;

/// Agent-written lines from one hour on one project, checked a week later: how many, and
/// how many were still in the repo. Counts only: the line hashes and the repo's location
/// stay on the computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptHour {
    pub project: Option<String>,
    /// Start of the hour, serialized as unix milliseconds.
    #[serde(with = "chrono::serde::ts_milliseconds")]
    pub hour: DateTime<Utc>,
    pub lines: u64,
    pub kept: u64,
}

/// The one-line summary your own Claude wrote of a finished local day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaySummary {
    /// `YYYY-MM-DD`.
    pub date: String,
    pub text: String,
}

/// `POST /api/v1/evidence/reveal` (device): show the server a snapshot's picture and the
/// salt it was committed with ([`crate::evidence`]). The server recomputes the hash and,
/// when it matches the one on the event, keeps the picture marked as verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceReveal {
    /// The snapshot's event ([`crate::Event::id`]).
    pub event_id: Uuid,
    /// The salt, hex.
    pub salt: String,
    /// The full picture (JPEG), base64.
    pub image: String,
}

/// The dashboard's settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashboardSettings {
    /// What your AI subscriptions (Claude, ChatGPT, Cursor, ...) cost per month together.
    pub plan_monthly_usd: Option<f64>,
    /// Whether your own Claude writes day summaries.
    pub summaries: bool,
    /// Whether snapshot pictures go up to the server. Off, a snapshot's event still carries
    /// the picture's commitment ([`crate::EventMeta::evidence_hash`]) and the picture stays
    /// on your computer until you choose to show it. A daemon that predates the setting
    /// always uploaded them.
    #[serde(default = "uploads_on")]
    pub upload_pictures: bool,
    /// When they were last changed on this device (unix ms); `None` if never. The server
    /// keeps the most recently changed settings across devices.
    #[serde(default, with = "chrono::serde::ts_milliseconds_option")]
    pub changed_at: Option<DateTime<Utc>>,
}

fn uploads_on() -> bool {
    true
}

/// `PUT /api/v1/extras`: everything the dashboard shows that events don't carry. The
/// daemon sends it whole whenever any of it changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtrasRequest {
    /// Every checked hour this device has. Replaces what the server held for the device.
    pub kept: Vec<KeptHour>,
    /// Day summaries. A day the server already has a summary for keeps the one it has.
    pub summaries: Vec<DaySummary>,
    pub settings: DashboardSettings,
}

// ---------------------------------------------------------------------------
// Review API (`/api/review/v1`) and your own data (`/api/v1/my/*`). See https://hindsight.hackclub.com/docs/developers/api/review-api.
// Times are UTC; durations are whole seconds.
// ---------------------------------------------------------------------------

/// Credited time, from the server's own `credited_minutes`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeFigures {
    pub hands_on_s: u64,
    pub watching_s: u64,
    /// Hands-on plus Watching: what counts.
    pub effort_s: u64,
    /// Shown, never counted.
    pub unattended_s: u64,
    pub checkins: u64,
}

impl TimeFigures {
    pub fn new(hands_on_s: u64, watching_s: u64, unattended_s: u64, checkins: u64) -> Self {
        TimeFigures {
            hands_on_s,
            watching_s,
            effort_s: hands_on_s + watching_s,
            unattended_s,
            checkins,
        }
    }

    pub fn add(&mut self, o: &TimeFigures) {
        *self = TimeFigures::new(
            self.hands_on_s + o.hands_on_s,
            self.watching_s + o.watching_s,
            self.unattended_s + o.unattended_s,
            self.checkins + o.checkins,
        );
    }
}

/// Agent-written lines checked a week later, and how many were still in the repo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptFigures {
    pub checked: u64,
    pub kept: u64,
    /// `kept` as a share of `checked`, 0-100; none before anything was checked.
    pub pct: Option<u64>,
}

/// How the work went, from the rollups of whole UTC days touching the window (the same
/// numbers the dashboard shows). Shown next to the time; none of it changes the time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFigures {
    /// Of the lines commits added to code files, the share typed by hand, 0-100; none when
    /// no commit counted lines.
    pub code_by_you_pct: Option<u64>,
    pub lines_typed: u64,
    pub lines_not_typed: u64,
    pub rework_rounds: u64,
    pub failures_steered: u64,
    pub ai_code_kept: KeptFigures,
    /// Estimated seconds of effort per language.
    pub languages: std::collections::BTreeMap<String, u64>,
    pub commits: u64,
}

/// One project's figures in a [`TimeReport`]. `name` is spelled as the caller asked for it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTime {
    pub name: String,
    /// Whether the user has a project by that name (matched ignoring case).
    pub found: bool,
    #[serde(flatten)]
    pub time: TimeFigures,
    #[serde(flatten)]
    pub work: WorkFigures,
}

/// Totals over the projects in a [`TimeReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeTotals {
    #[serde(flatten)]
    pub time: TimeFigures,
    #[serde(flatten)]
    pub work: WorkFigures,
}

/// `GET /users/{id}/time` and `GET /api/v1/my/time`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeReport {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    /// The crediting rules the time was computed with.
    pub rules_version: String,
    /// When the newest minute in the window was computed; none when it has no time.
    pub computed_at: Option<DateTime<Utc>>,
    /// True once every device of the user has an upload receipt late enough that no event
    /// can still change the window's time (see https://hindsight.hackclub.com/docs/developers/api/review-api).
    #[serde(rename = "final")]
    pub is_final: bool,
    pub total: TimeTotals,
    pub projects: Vec<ProjectTime>,
}

/// A project in `GET /users/{id}/projects` (all time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    /// None for time with no project.
    pub name: Option<String>,
    pub repo_url: Option<String>,
    pub first_minute: DateTime<Utc>,
    pub last_minute: DateTime<Utc>,
    #[serde(flatten)]
    pub time: TimeFigures,
}

/// Contiguous credited minutes of one project, named like Hackatime's spans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start_time: DateTime<Utc>,
    pub end_time: DateTime<Utc>,
    /// Credited seconds inside the span (Hands-on plus Watching).
    pub duration: u64,
    pub hands_on_s: u64,
    pub watching_s: u64,
    pub project: Option<String>,
}

/// One project's time in a [`TimeBucket`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketProject {
    pub name: Option<String>,
    #[serde(flatten)]
    pub time: TimeFigures,
    /// Estimated seconds of effort per language, from the day's rollup as the dashboard
    /// shows it. Days only; hours have no rollup and leave it empty.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub languages: std::collections::BTreeMap<String, u64>,
}

/// A day or an hour of time, in `GET /users/{id}/days`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeBucket {
    /// `YYYY-MM-DD`, or `YYYY-MM-DDTHH:00` for hours, in the zone asked for.
    pub date: String,
    pub start: DateTime<Utc>,
    pub total: TimeFigures,
    pub projects: Vec<BucketProject>,
}

/// A commit marker: never its message or diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMarker {
    pub time: DateTime<Utc>,
    pub project: Option<String>,
    pub branch: Option<String>,
    /// Abbreviated hash.
    pub hash: Option<String>,
    pub files_changed: Option<u32>,
    pub lines_added: Option<u32>,
    pub lines_removed: Option<u32>,
    /// Added lines typed by hand in an editor with the Hindsight extension.
    pub lines_typed: Option<u32>,
    /// Made by an agent (from inside Claude Code, Codex...).
    pub by_agent: bool,
}

/// An account, as `POST /users/lookup` finds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewUser {
    pub id: Uuid,
    pub username: String,
    pub hca_id: String,
    pub slack_id: Option<String>,
    pub timezone: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Computers signed in now.
    pub devices: u64,
    /// Where events came from in the last 90 days (`claude_code`, `editor`, `codex`...).
    pub tools_seen: Vec<String>,
    /// None when this server has no review panel.
    pub open_flag_count: Option<u64>,
}

/// `GET /users/{id}/flags`: counts by category, never the checks behind them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlagSummary {
    pub open: std::collections::BTreeMap<String, u64>,
    pub resolved: std::collections::BTreeMap<String, u64>,
}

/// One event in `GET /users/{id}/timeline`: what happened and how much, never any text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEvent {
    pub id: Uuid,
    pub time: DateTime<Utc>,
    /// The event kind (`prompt_submitted`, `tool_used`...).
    #[serde(rename = "type")]
    pub kind: String,
    /// Where it came from (`claude_code`, `editor`, `codex`...).
    pub tool: String,
    /// The source is a coding agent.
    pub agent: bool,
    /// The app in focus, from a fixed list (`VS Code`, `Terminal`...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// The file it touched, relative to its project (`src/lib.rs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_len: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typed_permille: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_keys: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_added: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_removed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_typed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_failed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupts: Option<u32>,
    /// `question`, `note` or `snapshot`, for check-ins: never what was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkin_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_len: Option<u32>,
}

/// A serde unit enum's name (`prompt_submitted`), or empty.
fn snake_name<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

impl TimelineEvent {
    /// The parts of `e` a reviewer may see. Built field by field, so a field added to
    /// [`crate::event::EventMeta`] later never shows up here by accident.
    pub fn from_event(e: &Event) -> Self {
        let tool = match &e.source {
            crate::event::Source::Other(name) => name.clone(),
            s => snake_name(s),
        };
        let m = &e.meta;
        TimelineEvent {
            id: e.id,
            time: e.ts,
            kind: snake_name(&e.kind),
            agent: e.source.is_agent(),
            tool,
            app: m.app.clone(),
            project: e.project.clone(),
            tool_name: m.tool_name.clone(),
            file_path: m.file_path.clone(),
            language: m.language.clone(),
            text_len: m.text_len,
            typed_permille: m.typed_permille,
            deleted_keys: m.deleted_keys,
            lines_added: m.lines_added,
            lines_removed: m.lines_removed,
            files_changed: m.files_changed,
            lines_typed: m.typed_lines,
            duration_ms: m.duration_ms,
            tool_failed: m.tool_failed,
            interrupts: m.interrupts,
            checkin_kind: m.checkin_kind.map(|k| snake_name(&k)),
            model: m.model.clone(),
            output_tokens: m.output_tokens,
            reply_len: m.reply_len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_readable_formats() {
        assert_eq!(human_readable(0.0), "0 mins");
        assert_eq!(human_readable(60.0), "1 min");
        assert_eq!(human_readable(3600.0), "1 hr");
        assert_eq!(human_readable(3900.0), "1 hr 5 mins");
        assert_eq!(human_readable(7320.0), "2 hrs 2 mins");
    }

    #[test]
    fn wire_batch_roundtrips_and_still_verifies() {
        use crate::event::{EventKind, Source};
        use chrono::TimeZone;
        let ts = Utc.timestamp_millis_opt(1_800_000_000_123).unwrap();
        let events = vec![Event::new(ts, Source::ClaudeCode, EventKind::Commit)];
        let batch = Batch::seal(1, chain::GENESIS, events);
        let req = UploadRequest {
            schema_version: 1,
            batches: vec![WireBatch::from(&batch)],
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: UploadRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
        let decoded = back.batches.into_iter().next().unwrap().decode().unwrap();
        assert_eq!(decoded, batch);
        assert_eq!(chain::verify_link(0, &chain::GENESIS, &decoded), Ok(()));
    }

    #[test]
    fn wire_batch_rejects_bad_hex() {
        let b = WireBatch {
            seq: 1,
            prev_hash: "zz".into(),
            hash: "00".repeat(32),
            events: vec![],
        };
        assert!(b.decode().is_err());
    }

    #[test]
    fn credit_rules_roundtrip_the_attention_config() {
        let rules = CreditRules::default();
        assert_eq!(rules.window_s, crate::attention::DEFAULT_WINDOW_SECS);
        assert_eq!(rules.confirm_s, crate::attention::CONFIRM_SECS);
        assert_eq!(rules.attention(), AttentionConfig::default());
        assert_eq!(
            rules.contribution_s,
            crate::attention::DEFAULT_CONTRIBUTION_SECS
        );

        // Rules saved before the contribution rule existed get the default.
        let old: CreditRules = serde_json::from_str(r#"{"window_s":35,"confirm_s":20}"#).unwrap();
        assert_eq!(old, rules);
        // 0 turns it off.
        let off = CreditRules {
            contribution_s: 0,
            ..rules
        };
        assert_eq!(off.attention().contribution_within, None);
        assert_eq!(CreditRules::from(off.attention()), off);
    }

    #[test]
    fn device_error_is_snake_case() {
        let s = serde_json::to_string(&DeviceErrorBody {
            error: DeviceTokenError::SlowDown,
        })
        .unwrap();
        assert_eq!(s, r#"{"error":"slow_down"}"#);
    }

    #[test]
    fn a_timeline_event_never_carries_text_or_hashes() {
        use crate::event::{CheckinKind, EventKind, Source};
        let mut e = Event::new(Utc::now(), Source::Desktop, EventKind::CheckinAnswered)
            .with_project(Some("hindsight".into()));
        e.meta.checkin_kind = Some(CheckinKind::Note);
        e.meta.checkin_text = Some("my secret note".into());
        e.meta.content_hash = Some("ab".repeat(32));
        e.meta.git_branch = Some("secret-branch".into());
        e.meta.text_len = Some(14);
        let json = serde_json::to_string(&TimelineEvent::from_event(&e)).unwrap();
        assert!(!json.contains("secret"), "{json}");
        assert!(!json.contains(&"ab".repeat(32)), "{json}");
        assert!(json.contains(r#""type":"checkin_answered""#), "{json}");
        assert!(json.contains(r#""checkin_kind":"note""#), "{json}");
        assert!(json.contains(r#""tool":"desktop""#), "{json}");

        let codex = Event::new(Utc::now(), Source::codex(), EventKind::ToolUsed);
        let t = TimelineEvent::from_event(&codex);
        assert_eq!((t.tool.as_str(), t.agent), ("codex", true));
    }

    #[test]
    fn time_figures_add_up_effort() {
        let mut a = TimeFigures::new(60, 30, 10, 1);
        assert_eq!(a.effort_s, 90);
        a.add(&TimeFigures::new(1, 2, 3, 4));
        assert_eq!(a, TimeFigures::new(61, 32, 13, 5));
        let json = serde_json::to_value(TimeReport {
            start: Utc::now(),
            end: Utc::now(),
            rules_version: "v".into(),
            computed_at: None,
            is_final: true,
            total: TimeTotals::default(),
            projects: vec![],
        })
        .unwrap();
        assert_eq!(json["final"], true);
        assert_eq!(json["total"]["effort_s"], 0);
    }
}

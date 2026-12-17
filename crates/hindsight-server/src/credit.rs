//! Server-side crediting: turns stored events into per-minute Hands-on, Watching and
//! Unattended time, and answers recap requests (`GET /api/v1/recap`).
//!
//! All of a user's devices are counted together, so two computers can't double count and
//! "one agent at a time" holds across machines. The rules come from the server's config
//! ([`crate::config::Config::attention`]); clients have no say in them.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::extract::{Query, State};
use axum::Json;
use chrono::{DateTime, Duration, DurationRound, Utc};
use hindsight_core::api::{MinuteBucket, Recap};
use hindsight_core::attention::{self, AttentionConfig, Device};
use hindsight_core::files::{self, FileTime};
use hindsight_core::{recap, Event};
use serde::Deserialize;
use sqlx::types::Json as SqlJson;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::DeviceAuth;
use crate::error::{AppError, AppResult};
use crate::state::AppState;

/// How far ahead of its batch's arrival an event may be dated and still be credited: room
/// for a clock that is a little fast. A real event can only be reported after it happens, so
/// anything later earns nothing (it is still stored).
pub const CLOCK_TOLERANCE: Duration = Duration::minutes(5);

/// Events loaded from before a span, so agent runs that started earlier are complete. It is
/// also how far back a new event can change credit (by ending a run that began earlier).
pub const LOOKBEHIND: Duration = Duration::hours(6);
/// Events loaded from after a span: run endings and Watching confirmations.
const LOOKAHEAD: Duration = Duration::hours(1);
/// How far forward a new event can change credit: its attention window, the agent run it
/// opens (closed after [`attention::RUN_IDLE_TIMEOUT_SECS`] without activity), or how far a
/// contribution lets time count (at most [`crate::config::CONTRIBUTION_RANGE_SECS`]). A
/// contribution also reaches as far back, well inside [`LOOKBEHIND`].
const REACH_FORWARD: Duration = Duration::minutes(30);
/// Recomputed on every upload, even an empty one, so open runs close and pending Watching
/// settles as time passes.
const RECENT: Duration = Duration::minutes(30);

type Range = (DateTime<Utc>, DateTime<Utc>);

/// The time ranges whose credit may change because of `events` arriving at `now`.
pub fn affected_ranges<'a>(
    events: impl Iterator<Item = &'a Event>,
    now: DateTime<Utc>,
) -> Vec<Range> {
    let mut ranges = vec![(now - RECENT, now)];
    let bounds = events.fold(None, |acc: Option<Range>, e| match acc {
        None => Some((e.ts, e.ts)),
        Some((lo, hi)) => Some((lo.min(e.ts), hi.max(e.ts))),
    });
    if let Some((lo, hi)) = bounds {
        ranges.push((lo - LOOKBEHIND, (hi + REACH_FORWARD).min(now)));
    }
    merge_ranges(ranges)
}

fn merge_ranges(mut v: Vec<Range>) -> Vec<Range> {
    v.retain(|(s, e)| e > s);
    v.sort();
    let mut out: Vec<Range> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// Split `[start, end)` at UTC midnights so each recompute loads at most a day of events.
fn day_spans((start, end): Range) -> Vec<Range> {
    let minute = Duration::minutes(1);
    let start = start.duration_trunc(minute).unwrap_or(start);
    let end = match end.duration_trunc(minute) {
        Ok(t) if t < end => t + minute,
        Ok(t) => t,
        Err(_) => end,
    };
    let mut out = Vec::new();
    let mut s = start;
    while s < end {
        let midnight = s.duration_trunc(Duration::days(1)).unwrap_or(s) + Duration::days(1);
        let e = midnight.min(end);
        out.push((s, e));
        s = e;
    }
    out
}

pub fn project_name(raw: Option<&str>) -> String {
    let name: String = raw
        .map(str::trim)
        .unwrap_or_default()
        .chars()
        .take(100)
        .collect();
    if name.is_empty() {
        "unknown".to_string()
    } else {
        name
    }
}

/// Seconds per (project name, minute). Raw names that normalize to the same project are
/// combined, still respecting the 60-second minute.
type Row = (u32, u32, u32, u32);

fn combine(buckets: Vec<MinuteBucket>) -> BTreeMap<(String, i64), Row> {
    let mut out: BTreeMap<(String, i64), Row> = BTreeMap::new();
    for b in buckets {
        let r = out
            .entry((project_name(b.project.as_deref()), b.minute))
            .or_default();
        r.0 = (r.0 + b.human_s).min(60);
        r.1 = (r.1 + b.ai_s).min(60 - r.0);
        r.2 = (r.2 + b.unattended_s).min(60);
        r.3 += b.checkins;
    }
    out
}

/// A user's events in `[from, to)` from all their devices, each tagged with its device.
struct DeviceEvents(Vec<(Device, Event)>);

impl DeviceEvents {
    fn tagged(&self) -> Vec<(Device, &Event)> {
        self.0.iter().map(|(d, e)| (*d, e)).collect()
    }
}

async fn load_events(
    conn: &mut sqlx::PgConnection,
    user_id: Uuid,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<DeviceEvents> {
    let rows: Vec<(Uuid, SqlJson<Event>)> = sqlx::query_as(
        // An event two devices uploaded (a re-login re-uploads the whole history, a copied
        // data folder uploads it again from another device) counts once, on the device that
        // registered first. An event that reached the server before it happened earns
        // nothing (see [`CLOCK_TOLERANCE`]).
        "SELECT device_id, body FROM (
             SELECT DISTINCT ON (e.id) e.device_id, e.body, e.ts FROM events e
             JOIN chain_batches b ON b.device_id = e.device_id AND b.seq = e.batch_seq
             WHERE e.user_id = $1 AND e.ts >= $2 AND e.ts < $3
               AND e.ts <= b.received_at + make_interval(secs => $4)
             ORDER BY e.id, e.device_id
         ) e
         ORDER BY ts",
    )
    .bind(user_id)
    .bind(from)
    .bind(to)
    .bind(CLOCK_TOLERANCE.num_seconds() as f64)
    .fetch_all(conn)
    .await?;
    // Number the devices in this result; only "same device or not" matters.
    let mut ids: HashMap<Uuid, Device> = HashMap::new();
    Ok(DeviceEvents(
        rows.into_iter()
            .map(|(device, SqlJson(e))| {
                let next = ids.len() as Device;
                (*ids.entry(device).or_insert(next), e)
            })
            .collect(),
    ))
}

/// The events of `user_id` in `[from, to)` that crediting counts, from all their devices,
/// in time order.
pub async fn credited_events(
    pool: &PgPool,
    user_id: Uuid,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<Vec<Event>> {
    let mut conn = pool.acquire().await?;
    let events = load_events(&mut conn, user_id, from, to).await?;
    Ok(events.0.into_iter().map(|(_, e)| e).collect())
}

/// Credited time per file for `user_id` in `[from, to)` (see [`hindsight_core::files`]),
/// worked out from their events the way the stored minutes are. Not stored: computed when
/// asked, so keep the window short. Raw project names that are one project once normalized
/// ([`project_name`]) are added together; time with no project has `project: None`.
pub async fn file_time(
    pool: &PgPool,
    user_id: Uuid,
    (from, to): Range,
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<FileTime>> {
    let mut conn = pool.acquire().await?;
    let events = load_events(&mut conn, user_id, from - LOOKBEHIND, to + LOOKAHEAD).await?;
    let (credited, _) = attention::breakdown_devices(&events.tagged(), cfg, now);
    let files = files::file_time(events.0.iter().map(|(_, e)| e), &credited, (from, to));
    let mut merged: BTreeMap<(String, Option<String>), (u64, u64)> = BTreeMap::new();
    for f in files {
        let slot = merged
            .entry((project_name(f.project.as_deref()), f.path))
            .or_default();
        slot.0 += f.hands_on_s;
        slot.1 += f.watching_s;
    }
    let mut out: Vec<FileTime> = merged
        .into_iter()
        .map(|((project, path), (h, w))| FileTime {
            project: (project != "unknown").then_some(project),
            path,
            hands_on_s: h,
            watching_s: w,
        })
        .collect();
    out.sort_by(|a, b| {
        a.project
            .cmp(&b.project)
            .then(b.total_s().cmp(&a.total_s()))
            .then(a.path.cmp(&b.path))
    });
    Ok(out)
}

/// Recompute and replace the stored minutes of `user_id` in `ranges`.
pub async fn recompute(
    pool: &PgPool,
    user_id: Uuid,
    ranges: &[Range],
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> AppResult<()> {
    for &range in ranges {
        for span in day_spans(range) {
            recompute_span(pool, user_id, span, cfg, now).await?;
        }
    }
    Ok(())
}

/// The id of each of the user's projects named in `names` (already normalized with
/// [`project_name`]), creating the ones that don't exist yet. Sorted names, so concurrent
/// transactions lock rows in the same order.
pub async fn project_ids(
    tx: &mut sqlx::PgConnection,
    user_id: Uuid,
    names: BTreeSet<String>,
) -> AppResult<HashMap<String, Uuid>> {
    let mut ids = HashMap::new();
    for name in names {
        let (id,): (Uuid,) = sqlx::query_as(
            "INSERT INTO projects (user_id, name) VALUES ($1, $2)
             ON CONFLICT (user_id, name) DO UPDATE SET name = EXCLUDED.name
             RETURNING id",
        )
        .bind(user_id)
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
        ids.insert(name, id);
    }
    Ok(ids)
}

async fn recompute_span(
    pool: &PgPool,
    user_id: Uuid,
    (start, end): Range,
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    // One recompute per user at a time: two devices uploading together must not interleave
    // their delete-and-insert.
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    let events = load_events(&mut tx, user_id, start - LOOKBEHIND, end + LOOKAHEAD).await?;
    let (lo, hi) = (start.timestamp(), end.timestamp());
    let rows = combine(
        attention::build_buckets_devices(&events.tagged(), cfg, now)
            .into_iter()
            .filter(|b| b.minute >= lo && b.minute < hi)
            .collect(),
    );

    sqlx::query("DELETE FROM credited_minutes WHERE user_id = $1 AND minute >= $2 AND minute < $3")
        .bind(user_id)
        .bind(start)
        .bind(end)
        .execute(&mut *tx)
        .await?;
    if rows.is_empty() {
        tx.commit().await?;
        return Ok(());
    }

    let names = rows.keys().map(|(p, _)| p.clone()).collect::<BTreeSet<_>>();
    let project_ids = project_ids(&mut tx, user_id, names).await?;

    let (mut pids, mut minutes) = (Vec::new(), Vec::new());
    let (mut hs, mut ws, mut us, mut cs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for ((project, minute), (h, w, u, c)) in &rows {
        pids.push(project_ids[project]);
        minutes.push(*minute);
        hs.push(*h as i32);
        ws.push(*w as i32);
        us.push(*u as i32);
        cs.push((*c).min(i16::MAX as u32) as i32);
    }
    sqlx::query(
        "INSERT INTO credited_minutes
             (user_id, project_id, minute, hands_on_s, watching_s, unattended_s, checkins)
         SELECT $1, t.p, to_timestamp(t.m::double precision), t.h::smallint, t.w::smallint,
                t.u::smallint, t.c::smallint
         FROM UNNEST($2::uuid[], $3::bigint[], $4::int[], $5::int[], $6::int[], $7::int[])
              AS t(p, m, h, w, u, c)",
    )
    .bind(user_id)
    .bind(&pids)
    .bind(&minutes)
    .bind(&hs)
    .bind(&ws)
    .bind(&us)
    .bind(&cs)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// How the server picks the events it credits, on top of [`attention::RULES_VERSION`].
/// 2: an event uploaded by two devices counts once.
/// 3: an event that reached the server before it happened earns nothing.
const SERVER_LOGIC_VERSION: u32 = 3;

/// The rules stored minutes are credited with: the logic versions and the configured
/// windows. Any difference means stored minutes may be wrong.
pub fn rules_fingerprint(cfg: &AttentionConfig) -> String {
    let r = hindsight_core::api::CreditRules::from(*cfg);
    format!(
        "v{}.{SERVER_LOGIC_VERSION} window={} confirm={} contribution={}",
        attention::RULES_VERSION,
        r.window_s,
        r.confirm_s,
        r.contribution_s
    )
}

const RULES_KEY: &str = "credit_rules";

/// Recompute every user's whole history when the rules differ from the ones the stored
/// minutes were computed with (a new release changed the logic, or the windows were
/// reconfigured). Uploads only recompute the hours around new events, so without this,
/// older minutes would keep the old rules forever. The new rules are recorded only once
/// everything is recomputed, so an interrupted run starts over on the next start.
/// Returns how many users were recomputed (0 when the rules were unchanged).
pub async fn recompute_if_rules_changed(pool: &PgPool, cfg: &AttentionConfig) -> AppResult<usize> {
    let current = rules_fingerprint(cfg);
    let stored: Option<(String,)> = sqlx::query_as("SELECT value FROM server_state WHERE key = $1")
        .bind(RULES_KEY)
        .fetch_optional(pool)
        .await?;
    if stored.as_ref().map(|(v,)| v.as_str()) == Some(current.as_str()) {
        return Ok(0);
    }
    let users: Vec<(Uuid, DateTime<Utc>)> =
        sqlx::query_as("SELECT user_id, min(ts) FROM events GROUP BY user_id")
            .fetch_all(pool)
            .await?;
    tracing::info!(
        from = stored.as_ref().map_or("none", |(v,)| v.as_str()),
        to = %current,
        users = users.len(),
        "credit rules changed; recomputing stored time"
    );
    let now = Utc::now();
    for &(user_id, first) in &users {
        let from = first.duration_trunc(Duration::minutes(1)).unwrap_or(first);
        recompute(pool, user_id, &[(from, now)], cfg, now).await?;
    }
    sqlx::query(
        "INSERT INTO server_state (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(RULES_KEY)
    .bind(&current)
    .execute(pool)
    .await?;
    Ok(users.len())
}

#[derive(Debug, Deserialize)]
pub struct RecapQuery {
    /// Start of the range, unix milliseconds (usually local midnight).
    pub start: i64,
    /// End of the range, unix milliseconds. Defaults to now.
    pub end: Option<i64>,
    /// Label to put in the response, e.g. the local date `2026-11-21`.
    pub date: Option<String>,
}

const MAX_RECAP_RANGE: Duration = Duration::days(7);

/// Resolve and check a recap range. Returns `(start, end, label)`.
pub fn resolve_recap(
    q: &RecapQuery,
    now: DateTime<Utc>,
) -> Result<(DateTime<Utc>, DateTime<Utc>, String), &'static str> {
    let start = DateTime::from_timestamp_millis(q.start).ok_or("start is out of range")?;
    let end = match q.end {
        Some(ms) => DateTime::from_timestamp_millis(ms).ok_or("end is out of range")?,
        None => now,
    }
    .min(now);
    if end <= start {
        return Err("end must be after start");
    }
    if end - start > MAX_RECAP_RANGE {
        return Err("range too large (max 7 days)");
    }
    let label = match &q.date {
        Some(d) if d.len() <= 32 => d.clone(),
        Some(_) => return Err("date label too long"),
        None => start.date_naive().to_string(),
    };
    Ok((start, end, label))
}

/// `GET /api/v1/recap?start=..&end=..&date=..`: the official recap for the signed-in
/// device's user, from all of their devices.
pub async fn get_recap(
    State(s): State<AppState>,
    auth: DeviceAuth,
    Query(q): Query<RecapQuery>,
) -> AppResult<Json<Recap>> {
    let now = Utc::now();
    let (start, end, label) = resolve_recap(&q, now).map_err(AppError::bad_request)?;
    let mut conn = s.pool.acquire().await?;
    let events = load_events(
        &mut conn,
        auth.user_id,
        start - LOOKBEHIND,
        (end + LOOKAHEAD).min(now + Duration::seconds(1)),
    )
    .await?;
    Ok(Json(recap::compute_devices(
        &events.tagged(),
        &s.cfg.attention(),
        start,
        end,
        label,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hindsight_core::event::{EventKind, Source};

    fn t(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 21, h, m, 0).unwrap()
    }
    fn ev(ts: DateTime<Utc>) -> Event {
        Event::new(ts, Source::ClaudeCode, EventKind::UserActive)
    }

    #[test]
    fn an_empty_upload_recomputes_only_the_recent_past() {
        let now = t(12, 0);
        assert_eq!(
            affected_ranges(std::iter::empty(), now),
            vec![(t(11, 30), now)]
        );
    }

    #[test]
    fn new_events_reach_back_to_runs_that_started_earlier() {
        let now = t(12, 0);
        let events = [ev(t(9, 0)), ev(t(9, 10))];
        assert_eq!(
            affected_ranges(events.iter(), now),
            vec![(t(3, 0), t(9, 40)), (t(11, 30), now)]
        );
    }

    #[test]
    fn overlapping_ranges_merge_and_never_pass_now() {
        let now = t(12, 0);
        let events = [ev(t(11, 50))];
        assert_eq!(affected_ranges(events.iter(), now), vec![(t(5, 50), now)]);
    }

    #[test]
    fn day_spans_split_at_utc_midnight_and_round_to_minutes() {
        let start = Utc.with_ymd_and_hms(2026, 11, 20, 23, 0, 30).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 11, 21, 1, 0, 10).unwrap();
        let spans = day_spans((start, end));
        assert_eq!(
            spans,
            vec![
                (
                    Utc.with_ymd_and_hms(2026, 11, 20, 23, 0, 0).unwrap(),
                    Utc.with_ymd_and_hms(2026, 11, 21, 0, 0, 0).unwrap()
                ),
                (
                    Utc.with_ymd_and_hms(2026, 11, 21, 0, 0, 0).unwrap(),
                    Utc.with_ymd_and_hms(2026, 11, 21, 1, 1, 0).unwrap()
                ),
            ]
        );
    }

    #[test]
    fn projects_that_normalize_to_the_same_name_are_combined_within_a_minute() {
        let b = |project: Option<&str>, h, w| MinuteBucket {
            minute: 60,
            project: project.map(String::from),
            human_s: h,
            ai_s: w,
            unattended_s: 0,
            checkins: 1,
        };
        let rows = combine(vec![b(None, 31, 0), b(Some("  "), 30, 5)]);
        assert_eq!(rows.len(), 1);
        // Rounding can make two halves add up to 61; a minute still holds 60.
        assert_eq!(rows[&("unknown".to_string(), 60)], (60, 0, 0, 2));
    }

    #[test]
    fn recap_ranges_are_checked() {
        let now = t(12, 0);
        let q = |start: DateTime<Utc>, end: Option<DateTime<Utc>>| RecapQuery {
            start: start.timestamp_millis(),
            end: end.map(|e| e.timestamp_millis()),
            date: None,
        };
        let (s, e, label) = resolve_recap(&q(t(0, 0), None), now).unwrap();
        assert_eq!((s, e, label.as_str()), (t(0, 0), now, "2026-11-21"));
        // An end in the future is clamped to now.
        assert_eq!(
            resolve_recap(&q(t(0, 0), Some(t(23, 0))), now).unwrap().1,
            now
        );
        assert!(resolve_recap(&q(t(12, 0), Some(t(11, 0))), now).is_err());
        assert!(resolve_recap(&q(t(0, 0) - Duration::days(8), None), now).is_err());
    }
}

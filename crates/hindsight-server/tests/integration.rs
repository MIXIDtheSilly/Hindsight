//! End-to-end test against a real Postgres. Runs only when `DATABASE_URL` is set (CI and
//! `docker compose up -d` provide one); otherwise it prints a notice and passes.
//!
//! Each run creates a throwaway database, so it never touches your dev data.

use std::str::FromStr;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use chrono::{Duration, Utc};
use hindsight_core::api::WireBatch;
use hindsight_core::chain::{Batch, GENESIS};
use hindsight_core::event::CheckinKind;
use hindsight_core::{Event, EventKind, Source};
use hindsight_server::config::Config;
use hindsight_server::state::AppState;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgPool};
use tower::ServiceExt;
use uuid::Uuid;

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(b) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {b}"));
    }
    let req = match body {
        Some(v) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

struct TestDb {
    admin: PgConnectOptions,
    name: String,
    pool: PgPool,
    url: String,
}

impl TestDb {
    async fn create(base_url: &str) -> TestDb {
        let base = PgConnectOptions::from_str(base_url).expect("valid DATABASE_URL");
        let admin = base.clone().database("postgres");
        let name = format!("hindsight_test_{}", Uuid::new_v4().simple());
        let mut conn = admin.connect().await.expect("connect to postgres");
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut conn)
            .await
            .expect("create test database");
        let opts = base.database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(opts.clone())
            .await
            .expect("connect to test database");
        let url = base_url
            .rsplit_once('/')
            .map(|(head, _)| format!("{head}/{name}"))
            .unwrap_or_else(|| base_url.to_string());
        TestDb {
            admin,
            name,
            pool,
            url,
        }
    }

    async fn drop(self) {
        self.pool.close().await;
        if let Ok(mut conn) = self.admin.connect().await {
            let _ = sqlx::query(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.name
            ))
            .execute(&mut conn)
            .await;
        }
    }
}

fn minute_ago(mins: i64) -> i64 {
    let t = (Utc::now() - Duration::minutes(mins)).timestamp();
    t - t % 60
}

#[tokio::test]
async fn opencode_events_upload_and_keep_their_source() {
    let Ok(base_url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; skipping Postgres integration test");
        return;
    };
    let db = TestDb::create(&base_url).await;
    hindsight_server::prepare_database(&db.pool)
        .await
        .expect("migrations");
    let state = AppState::new(db.pool.clone(), Config::for_tests(db.url.clone())).unwrap();
    let app = hindsight_server::router(state);

    let (user_id,): (Uuid,) = sqlx::query_as(
        "INSERT INTO users (hca_id, username, slack_id, verification_status)
         VALUES ('ident!oc', 'opencoder', 'U456', 'verified') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let key = "hsd_opencode_device_key";
    sqlx::query("INSERT INTO devices (user_id, name, api_key_hash) VALUES ($1, 'mac', $2)")
        .bind(user_id)
        .bind(blake3::hash(key.as_bytes()).as_bytes().to_vec())
        .execute(&db.pool)
        .await
        .unwrap();

    let t0 = chrono::DateTime::from_timestamp(minute_ago(30), 0).unwrap();
    let at = |secs: i64, kind: EventKind| {
        Event::new(t0 + Duration::seconds(secs), Source::opencode(), kind)
            .with_project(Some("hindsight".into()))
    };
    let mut finished = at(45, EventKind::AgentRunFinished);
    finished.meta.model = Some("claude-sonnet-5-5".into());
    finished.meta.input_tokens = Some(10);
    finished.meta.output_tokens = Some(20);
    let batch = Batch::seal(
        1,
        GENESIS,
        vec![
            at(0, EventKind::PromptSubmitted),
            at(0, EventKind::AgentRunStarted),
            at(20, EventKind::ToolUsed),
            at(30, EventKind::Commit),
            finished,
        ],
    );
    let body = json!({"schema_version": 1, "batches": [WireBatch::from(&batch)]});
    let (st, resp) = call(&app, "POST", "/api/v1/batches", Some(key), Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["accepted_events"], 5);
    assert_eq!(resp["head"]["seq"], 1);

    let (sources,): (Vec<String>,) = sqlx::query_as(
        "SELECT array_agg(DISTINCT (body->'source')::text) FROM events WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(sources, vec![r#"{"other": "opencode"}"#.to_string()]);
    db.drop().await;
}

#[tokio::test]
async fn migrations_device_flow_uploads_and_stats() {
    let Ok(base_url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; skipping Postgres integration test");
        return;
    };
    let db = TestDb::create(&base_url).await;

    // --- migrations (and idempotence of the startup partition step) -------------------
    hindsight_server::prepare_database(&db.pool)
        .await
        .expect("migrations");
    hindsight_server::prepare_database(&db.pool)
        .await
        .expect("migrations are re-runnable");
    let (tables,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM information_schema.tables
         WHERE table_schema = 'public' AND table_name IN
         ('users','devices','projects','minute_buckets','chain_heads','submissions','evidence',
          'chain_batches','events','credited_minutes')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(tables, 10);
    let (parts,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM pg_inherits WHERE inhparent = 'minute_buckets'::regclass",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(
        parts >= 2,
        "current and next month partitions exist, got {parts}"
    );

    let state = AppState::new(db.pool.clone(), Config::for_tests(db.url.clone())).unwrap();
    let app = hindsight_server::router(state);

    // --- health -----------------------------------------------------------------------
    let (st, body) = call(&app, "GET", "/health", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["status"], "ok");

    // --- a user (normally created by the Hack Club Auth callback) ------------------------
    let (user_id,): (Uuid,) = sqlx::query_as(
        "INSERT INTO users (hca_id, username, slack_id, verification_status)
         VALUES ('ident!test', 'orpheus', 'U123', 'verified') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();

    // --- device-code flow ------------------------------------------------------------------
    let (st, code) = call(
        &app,
        "POST",
        "/device/code",
        None,
        Some(json!({"device_name": "test laptop", "platform": "linux"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let device_code = code["device_code"].as_str().unwrap().to_string();
    let user_code = code["user_code"].as_str().unwrap().to_string();
    assert_eq!(code["interval"], 5);

    let (st, body) = call(
        &app,
        "POST",
        "/device/token",
        None,
        Some(json!({"device_code": device_code})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "authorization_pending");

    // Polling again immediately is rate limited.
    let (_, body) = call(
        &app,
        "POST",
        "/device/token",
        None,
        Some(json!({"device_code": device_code})),
    )
    .await;
    assert_eq!(body["error"], "slow_down");

    // The human approves in the browser (simulated).
    sqlx::query("UPDATE device_codes SET status = 'approved', user_id = $1, last_polled_at = NULL WHERE user_code = $2")
        .bind(user_id)
        .bind(&user_code)
        .execute(&db.pool)
        .await
        .unwrap();

    let (st, tok) = call(
        &app,
        "POST",
        "/device/token",
        None,
        Some(json!({"device_code": device_code})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tok}");
    let api_key = tok["api_key"].as_str().unwrap().to_string();
    assert!(api_key.starts_with("hsd_"));
    assert_eq!(tok["username"], "orpheus");

    // The key is shown once and stored hashed.
    let (stored,): (i64,) = sqlx::query_as("SELECT count(*) FROM devices WHERE api_key_hash = $1")
        .bind(blake3::hash(api_key.as_bytes()).as_bytes().to_vec())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stored, 1);
    sqlx::query("UPDATE device_codes SET last_polled_at = NULL")
        .execute(&db.pool)
        .await
        .unwrap();
    let (st, body) = call(
        &app,
        "POST",
        "/device/token",
        None,
        Some(json!({"device_code": device_code})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"], "expired_token",
        "a code can only be redeemed once"
    );

    // --- uploads ---------------------------------------------------------------------------
    // One session, 30 minutes ago, on a whole minute so the seconds add up exactly:
    //   0    prompt, the agent starts
    //   35   the window closes
    //   45   the agent finishes
    //   50   you scroll (15s after the window closed: confirms 0..35 as Watching)
    //   80   you answer Byte
    // => Hands-on 50..80 = 30, Watching 0..35 = 35, Unattended 35..45 = 10, 1 check-in.
    let t0 = chrono::DateTime::from_timestamp(minute_ago(30), 0).unwrap();
    let at = |secs: i64, kind: EventKind| {
        Event::new(t0 + Duration::seconds(secs), Source::ClaudeCode, kind)
            .with_project(Some("hindsight".into()))
    };
    let batch1 = Batch::seal(
        1,
        GENESIS,
        vec![
            at(0, EventKind::PromptSubmitted),
            at(0, EventKind::AgentRunStarted),
            at(45, EventKind::AgentRunFinished),
        ],
    );
    // The answer to Byte carries its text: it's uploaded, readable only by you.
    let mut answer = at(80, EventKind::CheckinAnswered);
    answer.meta.checkin_kind = Some(CheckinKind::Question);
    answer.meta.checkin_text = Some("fixing the sync loop".into());
    let batch2 = Batch::seal(2, batch1.hash, vec![at(50, EventKind::UserActive), answer]);
    let upload = |batches: &[&Batch]| {
        json!({
            "schema_version": 1,
            "batches": batches.iter().map(|b| WireBatch::from(*b)).collect::<Vec<_>>(),
        })
    };

    let (st, _) = call(&app, "GET", "/api/v1/batches/head", None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some("hsd_wrong"),
        Some(upload(&[&batch1])),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st, head) = call(&app, "GET", "/api/v1/batches/head", Some(&api_key), None).await;
    assert_eq!(st, StatusCode::OK, "{head}");
    assert_eq!(head["seq"], 0);
    assert!(head["hash"].is_null());
    assert_eq!(
        head["rules"],
        json!({"window_s": 35, "confirm_s": 20, "contribution_s": 300})
    );

    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&batch1])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["accepted_batches"], 1);
    assert_eq!(resp["accepted_events"], 3);
    assert_eq!(resp["head"]["seq"], 1);
    assert!(resp["received_at"].is_string());

    // Retrying the same batch is harmless.
    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&batch1])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["accepted_batches"], 0);

    // Until you react, the agent's run counts as Unattended.
    let totals = |db: PgPool| async move {
        let row: (i64, i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(hands_on_s), 0)::bigint, COALESCE(SUM(watching_s), 0)::bigint,
                    COALESCE(SUM(unattended_s), 0)::bigint FROM credited_minutes",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        row
    };
    assert_eq!(totals(db.pool.clone()).await, (0, 0, 45));

    // A batch that skips one is refused, so the chain has no gaps.
    let batch3 = Batch::seal(3, batch2.hash, vec![at(120, EventKind::UserActive)]);
    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&batch3])),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");

    // A batch whose hash doesn't match its events is refused.
    let mut tampered = batch2.clone();
    tampered.events[0] = at(71, EventKind::UserActive);
    let (st, _) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&tampered])),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Content can't be smuggled in: unknown event fields are rejected while parsing.
    let mut smuggled = upload(&[&batch2]);
    smuggled["batches"][0]["events"][0]["meta"]["prompt"] = json!("my secret prompt");
    let (st, _) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(smuggled),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // Text is only allowed on Byte answers and notes, never on other events.
    let mut texty = at(50, EventKind::UserActive);
    texty.meta.checkin_text = Some("my secret prompt".into());
    let wrong_place = Batch::seal(2, batch1.hash, vec![texty]);
    let (st, _) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&wrong_place])),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&batch2])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["head"]["seq"], 2);
    assert_eq!(totals(db.pool.clone()).await, (30, 35, 10));

    // History can't be rewritten: a different batch 2 is refused once one is stored.
    let fork = Batch::seal(2, batch1.hash, vec![at(120, EventKind::Commit)]);
    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&fork])),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{resp}");

    let (events, batches): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM events), (SELECT count(*) FROM chain_batches)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!((events, batches), (5, 2));

    // A second computer of the same user, active during the same stretch: counted once.
    let second_key = "hsd_second_device_key";
    sqlx::query("INSERT INTO devices (user_id, name, api_key_hash) VALUES ($1, 'desktop', $2)")
        .bind(user_id)
        .bind(blake3::hash(second_key.as_bytes()).as_bytes().to_vec())
        .execute(&db.pool)
        .await
        .unwrap();
    // It even switches apps halfway, which must not cut off the first computer's stretch.
    let other = Batch::seal(
        1,
        GENESIS,
        vec![
            at(55, EventKind::UserActive),
            at(65, EventKind::FocusLost),
            at(75, EventKind::UserActive),
        ],
    );
    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(second_key),
        Some(upload(&[&other])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["head"]["seq"], 1, "each device has its own chain");
    assert_eq!(totals(db.pool.clone()).await, (30, 35, 10));

    // --- stored time follows rule changes ---------------------------------------------------
    // Minutes credited under rules that no longer apply (here: a stale row) are redone when
    // the server starts with rules it hasn't recomputed under yet, and only then.
    let rules = Config::for_tests(db.url.clone()).attention();
    sqlx::query("UPDATE credited_minutes SET hands_on_s = 0, watching_s = 0")
        .execute(&db.pool)
        .await
        .unwrap();
    let n = hindsight_server::credit::recompute_if_rules_changed(&db.pool, &rules)
        .await
        .unwrap();
    assert_eq!(n, 1, "no rules recorded yet: everyone is recomputed");
    assert_eq!(totals(db.pool.clone()).await, (30, 35, 10));
    let n = hindsight_server::credit::recompute_if_rules_changed(&db.pool, &rules)
        .await
        .unwrap();
    assert_eq!(n, 0, "same rules: nothing to redo");
    sqlx::query("UPDATE server_state SET value = 'v1 window=45 confirm=30 contribution=0'")
        .execute(&db.pool)
        .await
        .unwrap();
    let n = hindsight_server::credit::recompute_if_rules_changed(&db.pool, &rules)
        .await
        .unwrap();
    assert_eq!(n, 1, "older rules recorded: recomputed again");
    assert_eq!(totals(db.pool.clone()).await, (30, 35, 10));

    // --- recap ------------------------------------------------------------------------------
    let start = (t0 - Duration::minutes(1)).timestamp_millis();
    let (st, recap) = call(
        &app,
        "GET",
        &format!("/api/v1/recap?start={start}&date=today"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{recap}");
    assert_eq!(recap["date"], "today");
    assert_eq!(recap["human_seconds"], 30);
    assert_eq!(recap["ai_assisted_seconds"], 35);
    assert_eq!(recap["unattended_seconds"], 10);
    assert_eq!(recap["checkins"], 1);
    assert_eq!(recap["estimated"], false);
    let (st, _) = call(
        &app,
        "GET",
        &format!("/api/v1/recap?start={start}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // --- your own check-ins -------------------------------------------------------------------
    let (st, list) = call(
        &app,
        "GET",
        &format!("/api/v1/checkins?start={start}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{list}");
    let checkins = list["checkins"].as_array().unwrap();
    assert_eq!(checkins.len(), 1);
    assert_eq!(checkins[0]["text"], "fixing the sync loop");
    assert_eq!(checkins[0]["kind"], "question");
    assert_eq!(checkins[0]["project"], "hindsight");
    // Your other computer can read them too; nobody without a key can.
    let (st, _) = call(
        &app,
        "GET",
        &format!("/api/v1/checkins?start={start}"),
        Some(second_key),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(
        &app,
        "GET",
        &format!("/api/v1/checkins?start={start}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // --- dashboard extras: kept code, summaries, settings ----------------------------------------
    let hour_ms = (Utc::now() - Duration::days(8)).timestamp_millis() / 3_600_000 * 3_600_000;
    let day = chrono::DateTime::from_timestamp_millis(hour_ms)
        .unwrap()
        .format("%Y-%m-%d")
        .to_string();
    let extras = |kept: Value, summary: &str, plan: f64, changed_at: i64| {
        json!({
            "kept": kept,
            "summaries": [{ "date": day, "text": summary }],
            "settings": { "plan_monthly_usd": plan, "summaries": true, "changed_at": changed_at },
        })
    };
    let put = |key: String, body: Value| {
        let app = app.clone();
        async move { call(&app, "PUT", "/api/v1/extras", Some(&key), Some(body)).await }
    };
    let changed = Utc::now().timestamp_millis();
    let (st, body) = put(
        api_key.clone(),
        extras(
            json!([{ "project": "hindsight", "hour": hour_ms, "lines": 10, "kept": 8 }]),
            "You fixed the sync loop.",
            20.0,
            changed,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{body}");
    // The other computer: its kept code adds up, but the first summary and the newer
    // settings stay.
    let (st, body) = put(
        second_key.to_string(),
        extras(
            json!([{ "project": " hindsight ", "hour": hour_ms, "lines": 5, "kept": 1 }]),
            "Another take on the day.",
            200.0,
            changed - 60_000,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{body}");

    let history = |key: String| {
        let app = app.clone();
        let (start, end) = (hour_ms - 86_400_000, hour_ms + 86_400_000);
        async move {
            call(
                &app,
                "GET",
                &format!("/api/v1/history?start={start}&end={end}&tz=UTC"),
                Some(&key),
                None,
            )
            .await
        }
    };
    let (st, h) = history(second_key.to_string()).await;
    assert_eq!(st, StatusCode::OK, "{h}");
    assert_eq!(
        h["kept"],
        json!([{ "date": day, "project": "hindsight", "lines": 15, "kept": 9 }])
    );
    assert_eq!(
        h["summaries"],
        json!([{ "date": day, "text": "You fixed the sync loop." }])
    );
    let (plan,): (Option<f64>,) =
        sqlx::query_as("SELECT plan_monthly_usd FROM user_settings WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        plan,
        Some(20.0),
        "older settings don't overwrite newer ones"
    );

    // A device's upload replaces its own kept rows, not the other device's.
    let (st, _) = put(api_key.clone(), extras(json!([]), "x", 20.0, changed)).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (_, h) = history(api_key.clone()).await;
    assert_eq!(h["kept"][0]["lines"], 5);

    let (st, _) = put(
        api_key.clone(),
        extras(
            json!([{ "project": "p", "hour": hour_ms, "lines": 1, "kept": 2 }]),
            "x",
            20.0,
            changed,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = call(
        &app,
        "PUT",
        "/api/v1/extras",
        None,
        Some(extras(json!([]), "x", 20.0, changed)),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // --- other devices' days for the dashboard -----------------------------------------------
    // The first computer also committed ten days ago: a finished day, so it gets cached.
    let old = Utc::now() - Duration::days(10);
    let old_commit =
        Event::new(old, Source::Git, EventKind::Commit).with_project(Some("hindsight".into()));
    let batch3 = Batch::seal(3, batch2.hash, vec![old_commit]);
    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(&api_key),
        Some(upload(&[&batch3])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");

    let rollups = |key: String| {
        let app = app.clone();
        let end = (Utc::now() + Duration::days(1)).timestamp_millis();
        let start = end - 30 * 86_400_000;
        async move {
            call(
                &app,
                "GET",
                &format!("/api/v1/rollups?start={start}&end={end}&tz=UTC"),
                Some(&key),
                None,
            )
            .await
        }
    };
    let date = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%d").to_string();
    let (st, r) = rollups(second_key.to_string()).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let days = r["days"].as_array().unwrap();
    let find = |d: &str| days.iter().find(|x| x["date"] == d).cloned();
    let recent = find(&date(t0)).expect("the first computer's session");
    assert_eq!(recent["prompts"], 1);
    assert!(recent["markers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["text"] == "fixing the sync loop"));
    assert_eq!(recent["projects"][0]["project"], "hindsight");
    assert_eq!(find(&date(old)).expect("the old commit")["commits"], 1);
    // A computer never gets its own days back: it rolls those up itself.
    let (_, mine) = rollups(api_key.clone()).await;
    assert!(mine["days"]
        .as_array()
        .unwrap()
        .iter()
        .all(|d| d["prompts"] == 0 && d["commits"] == 0));
    // The finished day is cached and served from the cache from then on.
    sqlx::query(
        "UPDATE device_day_rollups SET body = jsonb_set(body, '{commits}', '7')
         WHERE day = $1::date",
    )
    .bind(date(old))
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, again) = rollups(second_key.to_string()).await;
    let cached = again["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["date"] == date(old).as_str())
        .cloned()
        .unwrap();
    assert_eq!(cached["commits"], 7);
    let (st, _) = call(
        &app,
        "GET",
        "/api/v1/rollups?start=0&end=1&tz=UTC",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Logging in again on the first computer registers a new device, which uploads the same
    // history again. Every event still counts once.
    let relogin_key = "hsd_relogin_device_key";
    sqlx::query("INSERT INTO devices (user_id, name, api_key_hash) VALUES ($1, 'laptop', $2)")
        .bind(user_id)
        .bind(blake3::hash(relogin_key.as_bytes()).as_bytes().to_vec())
        .execute(&db.pool)
        .await
        .unwrap();
    let (st, resp) = call(
        &app,
        "POST",
        "/api/v1/batches",
        Some(relogin_key),
        Some(upload(&[&batch1, &batch2, &batch3])),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    let (_, r) = rollups(second_key.to_string()).await;
    let days = r["days"].as_array().unwrap();
    let find = |d: &str| days.iter().find(|x| x["date"] == d).cloned().unwrap();
    assert_eq!(
        find(&date(t0))["prompts"],
        1,
        "the copy isn't counted again"
    );
    assert_eq!(
        find(&date(old))["commits"],
        1,
        "old uploads drop the cached days (the 7 above)"
    );
    for key in [api_key.as_str(), relogin_key] {
        let (_, r) = rollups(key.to_string()).await;
        assert!(
            r["days"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["prompts"] == 0 && d["commits"] == 0),
            "a device never gets back copies of what it has itself: {r}"
        );
    }
    let (_, list) = call(
        &app,
        "GET",
        &format!("/api/v1/checkins?start={start}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(list["checkins"].as_array().unwrap().len(), 1);
    let (_, recap) = call(
        &app,
        "GET",
        &format!("/api/v1/recap?start={start}&date=today"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(recap["checkins"], 1, "{recap}");
    assert_eq!(recap["human_seconds"], 30);

    // --- stats --------------------------------------------------------------------------------
    // Private profile: indistinguishable from a missing user.
    let (st, _) = call(&app, "GET", "/api/v1/users/orpheus/stats", None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call(&app, "GET", "/api/v1/users/nobody/stats", None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    sqlx::query("UPDATE users SET public_profile = true WHERE id = $1")
        .bind(user_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let (st, stats) = call(&app, "GET", "/api/v1/users/Orpheus/stats", None, None).await;
    assert_eq!(st, StatusCode::OK, "{stats}");
    assert!(
        !stats.to_string().contains("fixing the sync loop"),
        "Byte answers never appear in public stats"
    );
    let d = &stats["data"];
    assert_eq!(d["username"], "orpheus");
    assert_eq!(d["human_seconds"], 30.0);
    assert_eq!(d["ai_assisted_seconds"], 35.0);
    assert_eq!(d["unattended_seconds"], 10.0);
    assert_eq!(d["total_seconds"], 65.0, "Effort: Hands-on + Watching");
    assert_eq!(d["checkin_count"], 1);
    assert_eq!(d["status"], "ok");
    let names: Vec<&str> = d["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["hindsight"]);

    // The legacy client-reported table is no longer written.
    let (legacy,): (i64,) = sqlx::query_as("SELECT count(*) FROM minute_buckets")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(legacy, 0);

    db.drop().await;
}

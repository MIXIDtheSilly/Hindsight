//! Hindsight central API.

pub mod admin_proxy;
pub mod apikeys;
pub mod auth;
pub mod batches;
pub mod checkins;
pub mod claims;
pub mod config;
pub mod credit;
pub mod dashboard;
pub mod device;
pub mod error;
pub mod evidence;
pub mod extras;
pub mod health;
pub mod history;
pub mod my;
pub mod oauth;
pub mod profile;
pub mod ratelimit;
pub mod receipts;
pub mod review;
pub mod rollups;
pub mod site;
pub mod slack_channels;
pub mod snapshots;
pub mod state;
pub mod stats;
pub mod timedata;
pub mod ws;

use axum::extract::DefaultBodyLimit;
use axum::routing::{any, delete, get, patch, post, put};
use axum::Router;
use tower_http::trace::TraceLayer;

use crate::state::AppState;

/// Largest accepted upload body. A batch of [`hindsight_core::api::MAX_UPLOAD_EVENTS`]
/// events is about 15 MB of JSON.
const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
/// Largest accepted `PUT /api/v1/extras` body: room for
/// [`hindsight_core::api::MAX_KEPT_ROWS`] kept-code rows.
const MAX_EXTRAS_BYTES: usize = 8 * 1024 * 1024;

/// Run embedded migrations.
pub async fn prepare_database(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("./migrations").run(pool).await?;
    Ok(())
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health::health))
        .route("/auth/login", get(auth::login))
        .route("/auth/callback", get(auth::callback))
        .route("/auth/logout", post(auth::logout))
        .route("/api/v1/me", get(profile::get).patch(profile::patch))
        .route("/api/v1/me/slack", post(profile::refresh_slack))
        .route("/api/v1/devices", get(profile::devices))
        .route("/api/v1/api-keys", get(apikeys::list).post(apikeys::create))
        .route("/api/v1/api-keys/{id}", delete(apikeys::revoke))
        // Your own data, for your API keys and the apps you connected.
        .route("/api/v1/my/projects", get(my::projects))
        .route("/api/v1/my/time", get(my::time))
        .route("/api/v1/my/spans", get(my::spans))
        .route("/api/v1/my/days", get(my::days))
        // Hindsight as an OAuth provider (see https://hindsight.hackclub.com/docs/developers/api/oauth).
        .route(
            "/oauth/authorize",
            get(oauth::authorize).post(oauth::decide),
        )
        .route("/oauth/token", post(oauth::token))
        .route("/oauth/revoke", post(oauth::revoke))
        .route("/oauth/userinfo", get(oauth::userinfo))
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::metadata),
        )
        .route(
            "/api/v1/oauth/apps",
            get(oauth::list_apps).post(oauth::create_app),
        )
        .route(
            "/api/v1/oauth/apps/{id}",
            delete(oauth::delete_app).patch(oauth::edit_app),
        )
        .route("/api/v1/oauth/apps/{id}/secret", post(oauth::rotate_secret))
        .route(
            "/api/v1/oauth/apps/{id}/logo",
            put(oauth::put_logo)
                .delete(oauth::delete_logo)
                .layer(DefaultBodyLimit::max(oauth::MAX_LOGO_BYTES)),
        )
        .route("/oauth/apps/{client_id}/logo", get(oauth::logo))
        .route("/api/v1/oauth/grants", get(oauth::list_grants))
        .route("/api/v1/oauth/grants/{id}", delete(oauth::revoke_grant))
        .route(
            "/api/v1/devices/{id}",
            patch(profile::rename_device).delete(profile::revoke_device),
        )
        .route("/device/code", post(device::code))
        .route("/device/token", post(device::token))
        .route("/device", get(device::page))
        .route("/device/approve", post(device::approve))
        .route("/api/v1/device/revoke", post(device::revoke))
        .route("/api/v1/batches/head", get(batches::head))
        .route(
            "/api/v1/batches",
            post(batches::upload).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/api/v1/recap", get(credit::get_recap))
        .route("/api/v1/checkins", get(checkins::list))
        .route("/api/v1/history", get(history::get_history))
        .route("/api/v1/rollups", get(rollups::get_rollups))
        .route(
            "/api/v1/extras",
            put(extras::put).layer(DefaultBodyLimit::max(MAX_EXTRAS_BYTES)),
        )
        .route(
            "/api/v1/evidence/reveal",
            post(evidence::reveal).layer(DefaultBodyLimit::max(evidence::MAX_REVEAL_BYTES)),
        )
        .route("/api/v1/snapshots", get(snapshots::list))
        .route("/api/v1/snapshots/{ts}", delete(snapshots::delete))
        .route(
            "/api/v1/snapshots/{ts}/{file}",
            get(snapshots::get)
                .put(snapshots::put)
                .layer(DefaultBodyLimit::max(snapshots::MAX_FULL_BYTES)),
        )
        .route("/api/v1/users/{username}/stats", get(stats::stats))
        // The Review API, for keys an admin promoted (see https://hindsight.hackclub.com/docs/developers/api/review-api).
        .route("/api/review/v1/check", get(review::check))
        .route("/api/review/v1/users/lookup", post(review::lookup))
        .route("/api/review/v1/users/{id}/projects", get(review::projects))
        .route("/api/review/v1/users/{id}/time", get(review::time))
        .route("/api/review/v1/users/{id}/spans", get(review::spans))
        .route("/api/review/v1/users/{id}/days", get(review::days))
        .route("/api/review/v1/users/{id}/files", get(review::files))
        .route("/api/review/v1/users/{id}/commits", get(review::commits))
        .route("/api/review/v1/users/{id}/flags", get(review::flags))
        .route("/api/review/v1/users/{id}/timeline", get(review::timeline))
        .route("/api/review/v1/claims", post(claims::create))
        .route("/api/review/v1/claims/{id}", get(claims::get))
        .route("/.well-known/hindsight-claims.pub", get(claims::public_key))
        .route("/ws", get(ws::ws))
        // The dashboard, a page per tab; signed out, `/` is the landing page.
        .route("/", get(dashboard::home))
        .route("/today", get(dashboard::today))
        .route("/projects", get(dashboard::projects))
        .route("/projects/{name}", get(dashboard::project))
        .route("/usage", get(dashboard::usage))
        .route("/recaps", get(dashboard::recaps))
        .route("/snapshots", get(dashboard::snapshots))
        .route("/settings", get(dashboard::settings))
        // The private admin panel, on this same address when `ADMIN_UPSTREAM` names it.
        .route(
            "/admin",
            any(admin_proxy::forward).layer(DefaultBodyLimit::max(admin_proxy::MAX_BODY_BYTES)),
        )
        .route(
            "/admin/{*rest}",
            any(admin_proxy::forward).layer(DefaultBodyLimit::max(admin_proxy::MAX_BODY_BYTES)),
        )
        .fallback(site::serve)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

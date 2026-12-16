//! Hindsight as an OAuth 2.0 provider ("Sign in with Hindsight"), so program sites can let
//! someone connect their account and pick projects, like Hackatime's authenticated API.
//! See https://hindsight.mixidthesilly.dev/docs/developers/api/oauth.
//!
//! - `GET /oauth/authorize`: asks the signed-in person to approve the app (skipped when they
//!   already granted the same scopes); `POST /oauth/authorize` is their answer.
//! - `POST /oauth/token`: `authorization_code` (PKCE S256, required for public apps) and
//!   `refresh_token` (rotated on every use; a refresh token used twice revokes the family).
//! - `POST /oauth/revoke` (RFC 7009), `GET /oauth/userinfo`,
//!   `GET /.well-known/oauth-authorization-server` (RFC 8414).
//! - Settings: `/api/v1/oauth/apps` (apps you made) and `/api/v1/oauth/grants` (apps you let
//!   in), with the website's session.
//!
//! Only blake3 hashes of client secrets, codes and tokens are kept.

use axum::body::Bytes;
use axum::extract::{Form, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::Json;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Digest;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::auth::{hash_token, random_hex, ApiAuth, Credential, OptionalSession, UserAuth};
use crate::error::{AppError, AppResult};
use crate::state::AppState;

pub const CLIENT_PREFIX: &str = "hsc_";
pub const SECRET_PREFIX: &str = "hss_";
pub const ACCESS_PREFIX: &str = "hso_";
pub const REFRESH_PREFIX: &str = "hsr_";

const CODE_TTL: Duration = Duration::seconds(60);
pub const ACCESS_TTL: Duration = Duration::hours(1);
pub const REFRESH_TTL: Duration = Duration::days(90);
const MAX_APPS: i64 = 10;
const MAX_REDIRECTS: usize = 10;

/// A scope a person can grant an app, as the consent page shows it: what, then in more words.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct OAuthScope {
    pub name: &'static str,
    pub label: &'static str,
    pub consent: &'static str,
}

pub const OAUTH_SCOPES: &[OAuthScope] = &[
    OAuthScope {
        name: "profile",
        label: "Your profile",
        consent: "Your username, display name and picture",
    },
    OAuthScope {
        name: "email",
        label: "Your email address",
        consent: "The one on your Hack Club account",
    },
    OAuthScope {
        name: "projects:read",
        label: "Your projects",
        consent: "Their names and the total time on each",
    },
    OAuthScope {
        name: "time:read",
        label: "Your tracked time",
        consent: "Work sessions and time per day",
    },
    OAuthScope {
        name: "admin",
        label: "Everyone’s tracked time",
        consent: "As a Hack Club reviewer: anyone’s projects, time and commits",
    },
];

/// What an app someone makes in Settings may ask for: everything but `admin`, which only an
/// admin adds, to a confidential app they verified.
pub const USER_APP_SCOPES: &[&str] = &["profile", "email", "projects:read", "time:read"];

fn oauth_scope(name: &str) -> Option<&'static OAuthScope> {
    OAUTH_SCOPES.iter().find(|s| s.name == name)
}

/// A registered app.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct App {
    pub id: Uuid,
    pub client_id: String,
    pub client_secret_hash: Option<Vec<u8>>,
    pub name: String,
    pub homepage_url: Option<String>,
    pub logo_url: Option<String>,
    pub redirect_uris: Vec<String>,
    pub allowed_scopes: Vec<String>,
    pub confidential: bool,
    pub verified: bool,
    pub admin_scopes: Vec<String>,
}

const APP_COLUMNS: &str = "id, client_id, client_secret_hash, name, homepage_url, logo_url,
    redirect_uris, allowed_scopes, confidential, verified, admin_scopes";

async fn app_by_client(pool: &PgPool, client_id: &str) -> AppResult<Option<App>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {APP_COLUMNS} FROM oauth_apps WHERE client_id = $1 AND revoked_at IS NULL"
    ))
    .bind(client_id)
    .fetch_optional(pool)
    .await?)
}

impl App {
    fn may_be_admin(&self) -> bool {
        self.confidential && self.verified
    }

    /// Why this app can't be granted `scopes`, if it can't.
    fn scope_problem(&self, scopes: &[String]) -> Option<String> {
        for s in scopes {
            if oauth_scope(s).is_none() {
                return Some(format!("unknown scope `{s}`"));
            }
            if !self.allowed_scopes.iter().any(|a| a == s) {
                return Some(format!("this app may not ask for `{s}`"));
            }
            if s == "admin" && !self.may_be_admin() {
                return Some(
                    "`admin` is only for confidential apps a Hindsight admin verified".into(),
                );
            }
        }
        None
    }

    /// Checks a presented secret against this app's.
    fn secret_matches(&self, secret: &str) -> bool {
        let Some(stored) = self.client_secret_hash.as_deref() else {
            return false;
        };
        let (Ok(a), Ok(b)) = (
            <[u8; 32]>::try_from(stored),
            <[u8; 32]>::try_from(hash_token(secret).as_slice()),
        ) else {
            return false;
        };
        // blake3::Hash compares in constant time.
        blake3::Hash::from(a) == blake3::Hash::from(b)
    }
}

/// `profile email` → `["profile", "email"]`, without repeats; `profile` when empty.
pub fn parse_scopes(raw: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in raw.unwrap_or_default().split_whitespace() {
        if !out.iter().any(|o| o == s) {
            out.push(s.to_string());
        }
    }
    if out.is_empty() {
        out.push("profile".into());
    }
    out
}

/// What a token can do: its granted scopes, with `admin` turned into the review scopes an
/// admin set on the app (only while the app stays confidential and verified).
pub fn effective_scopes(
    granted: &[String],
    app_confidential: bool,
    app_verified: bool,
    admin: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = granted.iter().filter(|s| *s != "admin").cloned().collect();
    if granted.iter().any(|s| s == "admin") && app_confidential && app_verified {
        for s in admin {
            let review = s.starts_with("review:") || s == "users:lookup";
            if review && crate::apikeys::scope(s).is_some() && !out.contains(s) {
                out.push(s.clone());
            }
        }
    }
    out
}

/// base64url(sha256(verifier)), as PKCE's S256.
pub fn s256(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()))
}

fn valid_verifier(v: &str) -> bool {
    (43..=128).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// The working access token `token`, marking it used, for [`ApiAuth`].
pub async fn access_token(pool: &PgPool, token: &str) -> AppResult<Option<ApiAuth>> {
    type Row = (
        Uuid,
        Uuid,
        String,
        String,
        Vec<String>,
        bool,
        bool,
        bool,
        Vec<String>,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT t.id, t.user_id, u.username, a.name, t.scopes, u.held_at IS NOT NULL,
                a.confidential, a.verified, a.admin_scopes, t.access_expires_at, t.last_used_at
         FROM oauth_tokens t
         JOIN oauth_apps a ON a.id = t.app_id
         JOIN users u ON u.id = t.user_id
         WHERE t.access_hash = $1 AND t.revoked_at IS NULL AND t.access_expires_at > now()
           AND a.revoked_at IS NULL",
    )
    .bind(hash_token(token))
    .fetch_optional(pool)
    .await?;
    let Some((id, user_id, username, name, scopes, held, conf, verified, admin, expires, last)) =
        row
    else {
        return Ok(None);
    };
    if last.is_none_or(|t| Utc::now() - t >= Duration::minutes(1)) {
        sqlx::query("UPDATE oauth_tokens SET last_used_at = now() WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(Some(ApiAuth {
        credential: Credential::OAuth(id),
        user_id,
        username,
        name,
        scopes: effective_scopes(&scopes, conf, verified, &admin),
        held,
        expires_at: Some(expires),
    }))
}

// ---- authorize ------------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Deserialize)]
pub struct AuthorizeParams {
    pub client_id: Option<String>,
    pub redirect_uri: Option<String>,
    pub response_type: Option<String>,
    pub scope: Option<String>,
    pub state: Option<String>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    /// `1`: the app's maker trying it from Settings. The consent page shows as anyone would see
    /// it, but Allow makes no grant and no code, and nothing goes to the app: Hindsight shows
    /// what the app would have got instead.
    pub test: Option<String>,
}

impl AuthorizeParams {
    fn is_test(&self) -> bool {
        self.test.as_deref() == Some("1")
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ConsentForm {
    #[serde(flatten)]
    pub params: AuthorizeParams,
    /// `approve` or `deny`.
    pub decision: Option<String>,
}

/// A request that checked out.
struct Valid {
    app: App,
    redirect_uri: String,
    scopes: Vec<String>,
    state: Option<String>,
    challenge: Option<String>,
}

enum Refusal {
    /// The app or its redirect can't be trusted: say so here, never redirect.
    Page(String),
    /// Tell the app, at its redirect.
    Redirect(String, &'static str, String, Option<String>),
}

/// `redirect_uri` with `pairs` added to its query.
fn with_query(uri: &str, pairs: &[(&str, &str)]) -> String {
    match reqwest::Url::parse(uri) {
        Ok(mut u) => {
            {
                let mut q = u.query_pairs_mut();
                for (k, v) in pairs {
                    q.append_pair(k, v);
                }
            }
            u.to_string()
        }
        Err(_) => uri.to_string(),
    }
}

async fn validate(pool: &PgPool, p: &AuthorizeParams) -> AppResult<Result<Valid, Refusal>> {
    let Some(client_id) = p.client_id.as_deref() else {
        return Ok(Err(Refusal::Page(
            "The app didn’t say who it is (no client_id).".into(),
        )));
    };
    let Some(app) = app_by_client(pool, client_id).await? else {
        return Ok(Err(Refusal::Page(
            "This app isn’t registered with Hindsight, or was removed.".into(),
        )));
    };
    let Some(redirect_uri) = p
        .redirect_uri
        .clone()
        .filter(|r| app.redirect_uris.contains(r))
    else {
        return Ok(Err(Refusal::Page(
            "This app asked to send you somewhere it didn’t register (redirect_uri).".into(),
        )));
    };
    let state = p.state.clone();
    let refuse = |error: &'static str, why: String| {
        Ok(Err(Refusal::Redirect(
            redirect_uri.clone(),
            error,
            why,
            state.clone(),
        )))
    };
    if p.response_type.as_deref() != Some("code") {
        return refuse(
            "unsupported_response_type",
            "response_type must be code".into(),
        );
    }
    let scopes = parse_scopes(p.scope.as_deref());
    if let Some(why) = app.scope_problem(&scopes) {
        return refuse("invalid_scope", why);
    }
    let challenge = p.code_challenge.clone().filter(|c| !c.is_empty());
    match (&challenge, p.code_challenge_method.as_deref()) {
        // A test sends nothing to the app, so there's no code for PKCE to guard.
        (None, _) if !app.confidential && !p.is_test() => {
            return refuse(
                "invalid_request",
                "public apps must use PKCE (code_challenge, S256)".into(),
            );
        }
        (Some(c), Some("S256")) if c.len() == 43 => {}
        (Some(_), _) => {
            return refuse(
                "invalid_request",
                "code_challenge must be S256 (43 characters, code_challenge_method=S256)".into(),
            );
        }
        (None, _) => {}
    }
    Ok(Ok(Valid {
        redirect_uri: redirect_uri.clone(),
        app,
        scopes,
        state,
        challenge,
    }))
}

fn refused(r: Refusal) -> Response {
    match r {
        Refusal::Page(why) => (StatusCode::BAD_REQUEST, page(&error_body(&why))).into_response(),
        Refusal::Redirect(uri, error, why, state) => {
            let mut pairs = vec![("error", error), ("error_description", why.as_str())];
            if let Some(s) = state.as_deref() {
                pairs.push(("state", s));
            }
            Redirect::to(&with_query(&uri, &pairs)).into_response()
        }
    }
}

/// The signed-in person, if their account exists.
/// Who's signed in, as the consent page shows them.
#[derive(Debug, sqlx::FromRow)]
struct Who {
    id: Uuid,
    username: String,
    display_name: Option<String>,
    avatar_url: Option<String>,
}

async fn signed_in(pool: &PgPool, session: Option<Uuid>) -> AppResult<Option<Who>> {
    let Some(id) = session else { return Ok(None) };
    Ok(
        sqlx::query_as("SELECT id, username, display_name, avatar_url FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Whether `user_id` made the app (only they may test it).
async fn owns(pool: &PgPool, app_id: Uuid, user_id: Uuid) -> AppResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM oauth_apps WHERE id = $1 AND owner_user_id = $2)",
    )
    .bind(app_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?)
}

const NOT_YOURS: &str = "Only the person who made this app can test it.";

/// Makes a one-use code for `v` and sends the browser back to the app with it.
async fn grant_code(pool: &PgPool, user_id: Uuid, v: &Valid) -> AppResult<Response> {
    // Codes last a minute; a day later nothing needs them, not even to spot a reused one.
    sqlx::query("DELETE FROM oauth_codes WHERE expires_at < now() - interval '1 day'")
        .execute(pool)
        .await?;
    let code = random_hex(32);
    sqlx::query(
        "INSERT INTO oauth_codes (code_hash, app_id, user_id, scopes, redirect_uri, code_challenge,
                                  expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(hash_token(&code))
    .bind(v.app.id)
    .bind(user_id)
    .bind(&v.scopes)
    .bind(&v.redirect_uri)
    .bind(&v.challenge)
    .bind(Utc::now() + CODE_TTL)
    .execute(pool)
    .await?;
    let mut pairs = vec![("code", code.as_str())];
    if let Some(s) = v.state.as_deref() {
        pairs.push(("state", s));
    }
    Ok(Redirect::to(&with_query(&v.redirect_uri, &pairs)).into_response())
}

/// `GET /oauth/authorize`
pub async fn authorize(
    State(s): State<AppState>,
    OptionalSession(session): OptionalSession,
    Query(p): Query<AuthorizeParams>,
    uri: axum::http::Uri,
) -> AppResult<Response> {
    let Some(who) = signed_in(&s.pool, session).await? else {
        let back = uri
            .path_and_query()
            .map_or("/oauth/authorize", |p| p.as_str());
        let url = reqwest::Url::parse_with_params("http://x/auth/login", &[("return_to", back)])
            .map_err(AppError::internal)?;
        return Ok(
            Redirect::to(&format!("/auth/login?{}", url.query().unwrap_or_default()))
                .into_response(),
        );
    };
    let v = match validate(&s.pool, &p).await? {
        Ok(v) => v,
        Err(r) => return Ok(refused(r)),
    };
    if p.is_test() {
        if !owns(&s.pool, v.app.id, who.id).await? {
            return Ok(refused(Refusal::Page(NOT_YOURS.into())));
        }
        // Always the consent page, even when the maker already allowed their own app.
        return Ok(page(&consent_body(&v, &p, &who)).into_response());
    }
    let granted: Option<Vec<String>> =
        sqlx::query_scalar("SELECT scopes FROM oauth_grants WHERE app_id = $1 AND user_id = $2")
            .bind(v.app.id)
            .bind(who.id)
            .fetch_optional(&s.pool)
            .await?;
    if granted.is_some_and(|g| v.scopes.iter().all(|s| g.contains(s))) {
        return grant_code(&s.pool, who.id, &v).await;
    }
    Ok(page(&consent_body(&v, &p, &who)).into_response())
}

/// A form post from one of this site's own pages (as the review panel checks its own).
pub fn same_origin(headers: &HeaderMap) -> bool {
    let get = |name| {
        headers
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
    };
    let (Some(origin), Some(host)) = (get(header::ORIGIN), get(header::HOST)) else {
        return false;
    };
    origin
        .split_once("://")
        .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host))
}

/// `POST /oauth/authorize`: the person's answer.
pub async fn decide(
    State(s): State<AppState>,
    OptionalSession(session): OptionalSession,
    headers: HeaderMap,
    Form(f): Form<ConsentForm>,
) -> AppResult<Response> {
    if !same_origin(&headers) {
        return Err(AppError::forbidden(
            "This form must be sent from Hindsight’s own page.",
        ));
    }
    let Some(Who { id: user_id, .. }) = signed_in(&s.pool, session).await? else {
        return Err(AppError::unauthorized("sign in first"));
    };
    let v = match validate(&s.pool, &f.params).await? {
        Ok(v) => v,
        Err(r) => return Ok(refused(r)),
    };
    if f.params.is_test() {
        if !owns(&s.pool, v.app.id, user_id).await? {
            return Ok(refused(Refusal::Page(NOT_YOURS.into())));
        }
        let approved = f.decision.as_deref() == Some("approve");
        let info = if approved {
            Some(userinfo_of(&s.pool, user_id, &v.scopes).await?)
        } else {
            None
        };
        return Ok(page(&test_body(&v, info.as_ref())).into_response());
    }
    if f.decision.as_deref() != Some("approve") {
        let mut pairs = vec![("error", "access_denied")];
        if let Some(st) = v.state.as_deref() {
            pairs.push(("state", st));
        }
        return Ok(Redirect::to(&with_query(&v.redirect_uri, &pairs)).into_response());
    }
    sqlx::query(
        "INSERT INTO oauth_grants (app_id, user_id, scopes) VALUES ($1, $2, $3)
         ON CONFLICT (app_id, user_id) DO UPDATE
         SET scopes = ARRAY(SELECT DISTINCT unnest(oauth_grants.scopes || EXCLUDED.scopes)),
             granted_at = now()",
    )
    .bind(v.app.id)
    .bind(user_id)
    .bind(&v.scopes)
    .execute(&s.pool)
    .await?;
    grant_code(&s.pool, user_id, &v).await
}

// ---- pages ----------------------------------------------------------------------------------

fn esc(s: &str) -> String {
    crate::dashboard::esc(s)
}

fn page(body: &str) -> Html<String> {
    Html(crate::dashboard::solo_page("Connect an app", body))
}

fn error_body(why: &str) -> String {
    format!(
        r#"<div class="ds-oauth ds-oauth--error" role="region" aria-labelledby="oauth-title">
<img class="ds-oauth-byte" src="/img/byte-dumb.png" alt="" width="120" height="115">
<header class="ds-oauth-head"><h1 id="oauth-title" class="ds-oauth-title">This link doesn’t work</h1><p class="ds-oauth-lede">{}</p></header>
<div class="ds-oauth-foot"><a class="btn btn--primary" href="/">Go to Hindsight</a></div>
</div>"#,
        esc(why)
    )
}

// What each scope looks like on the consent page: Lucide's user-round, mail, shield-alert and
// triangle-alert (lucide.dev, ISC licence); projects and time take the dashboard's own tab icons.
const ICON_USER: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="8" r="5"/><path d="M20 21a8 8 0 0 0-16 0"/></svg>"#;
const ICON_MAIL: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="16" x="2" y="4" rx="2"/><path d="m22 7-8.97 5.7a1.94 1.94 0 0 1-2.06 0L2 7"/></svg>"#;
const ICON_REVIEW: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z"/><path d="M12 8v4"/><path d="M12 16h.01"/></svg>"#;
const ICON_WARN: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3"/><path d="M12 9v4"/><path d="M12 17h.01"/></svg>"#;

fn scope_icon(name: &str) -> &'static str {
    match name {
        "profile" => ICON_USER,
        "email" => ICON_MAIL,
        "projects:read" => crate::dashboard::ICON_PROJECTS,
        "time:read" => crate::dashboard::ICON_TODAY,
        _ => ICON_REVIEW,
    }
}

/// "localhost:3000" from "http://localhost:3000/": the app's homepage, shortened.
fn host_of(uri: &str) -> String {
    reqwest::Url::parse(uri)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| u.port().map_or(h.to_string(), |p| format!("{h}:{p}")))
        })
        .unwrap_or_else(|| uri.to_string())
}

fn consent_body(v: &Valid, p: &AuthorizeParams, who: &Who) -> String {
    let app = esc(&v.app.name);
    let initial = v
        .app
        .name
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into());
    let tile = match v.app.logo_url.as_deref() {
        Some(u) => format!(r#"<img src="{}" alt="" width="64" height="64">"#, esc(u)),
        None => format!(r#"<span>{}</span>"#, esc(&initial)),
    };
    let verified = if v.app.verified {
        r#"<span class="ds-st-pill ds-st-pill--accent">Verified</span>"#
    } else {
        ""
    };
    let home = v
        .app
        .homepage_url
        .as_deref()
        .map(|u| {
            format!(
                r#"<a href="{}" rel="noopener noreferrer" target="_blank">{}</a>"#,
                esc(u),
                esc(&host_of(u))
            )
        })
        .unwrap_or_default();
    let lede = match (home.is_empty(), verified.is_empty()) {
        (true, true) => String::new(),
        _ => format!(r#"<p class="ds-oauth-lede">{home}{verified}</p>"#),
    };
    let warn = if v.app.verified {
        String::new()
    } else {
        format!(
            r#"<div class="ds-oauth-warn" role="note">{ICON_WARN}<p><strong>Unverified app.</strong> Only allow it if you trust it.</p></div>"#
        )
    };
    let scopes: String = v
        .scopes
        .iter()
        .filter_map(|s| oauth_scope(s))
        .map(|s| {
            format!(
                r#"<li><span class="ds-st-glyph">{}</span><span class="ds-oauth-scope"><span class="ds-oauth-scope__name">{}</span><span class="ds-sub">{}</span></span></li>"#,
                scope_icon(s.name),
                esc(s.label),
                esc(s.consent)
            )
        })
        .collect();
    let name = who.display_name.as_deref().unwrap_or(&who.username);
    let avatar = match who.avatar_url.as_deref() {
        Some(u) => format!(
            r#"<span class="ds-avatar" aria-hidden="true"><img src="{}" alt="" width="32" height="32" referrerpolicy="no-referrer"></span>"#,
            esc(u)
        ),
        None => format!(
            r#"<span class="ds-avatar" aria-hidden="true">{}</span>"#,
            esc(&name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default())
        ),
    };
    let hidden = |name: &str, value: Option<&str>| {
        value
            .map(|v| format!(r#"<input type="hidden" name="{name}" value="{}">"#, esc(v)))
            .unwrap_or_default()
    };
    let fields = [
        hidden("client_id", p.client_id.as_deref()),
        hidden("redirect_uri", p.redirect_uri.as_deref()),
        hidden("response_type", p.response_type.as_deref()),
        hidden("scope", Some(&v.scopes.join(" "))),
        hidden("state", p.state.as_deref()),
        hidden("code_challenge", p.code_challenge.as_deref()),
        hidden("code_challenge_method", p.code_challenge_method.as_deref()),
        hidden("test", p.is_test().then_some("1")),
    ]
    .concat();
    format!(
        r#"<div class="ds-oauth" role="region" aria-labelledby="oauth-title">
<div class="ds-oauth-link" aria-hidden="true"><span class="ds-oauth-tile ds-oauth-tile--app">{tile}</span><span class="ds-oauth-dots"><i></i><i></i><i></i></span><span class="ds-oauth-tile ds-oauth-tile--hs"><img src="/img/byte-pfp.png" alt="" width="64" height="64"></span></div>
<header class="ds-oauth-head">
  <h1 id="oauth-title" class="ds-oauth-title">{app} wants to see your Hindsight</h1>
  {lede}
</header>
{warn}
<div class="ds-card ds-oauth-card">
  <div class="ds-oauth-who">{avatar}<span>Allowing as <strong>{name}</strong></span></div>
  <ul class="ds-oauth-scopes">{scopes}</ul>
</div>
<form method="post" action="/oauth/authorize" class="ds-oauth-foot">{fields}
<button type="submit" name="decision" value="approve" class="btn btn--primary">Allow</button>
<button type="submit" name="decision" value="deny" class="btn ds-oauth-cancel">Cancel</button>
</form>
</div>"#,
        name = esc(name),
    )
}

/// After a test sign-in: what the app would have got, at its redirect and from the API. `info`
/// is what `/oauth/userinfo` would answer; none when the maker pressed Cancel.
fn test_body(v: &Valid, info: Option<&serde_json::Value>) -> String {
    let app = esc(&v.app.name);
    let sep = if v.redirect_uri.contains('?') {
        '&'
    } else {
        '?'
    };
    let back = esc(&v.redirect_uri);
    let settings = format!("/settings?tab=apps&amp;app={}", v.app.id);
    let again = format!(
        "/oauth/authorize?client_id={}&amp;redirect_uri={}&amp;response_type=code&amp;scope={}&amp;test=1",
        crate::dashboard::url_part(&v.app.client_id),
        crate::dashboard::url_part(&v.redirect_uri),
        crate::dashboard::url_part(&v.scopes.join(" ")),
    );
    let foot = format!(
        r#"<div class="ds-oauth-foot"><a class="btn btn--primary" href="{settings}">Back to {app}</a><a class="btn ds-oauth-cancel" href="{again}">Test again</a></div>"#
    );
    let Some(info) = info else {
        return format!(
            r#"<div class="ds-oauth" role="region" aria-labelledby="oauth-title">
<img class="ds-oauth-byte" src="/img/byte-dumb.png" alt="" width="120" height="115">
<header class="ds-oauth-head"><h1 id="oauth-title" class="ds-oauth-title">You pressed Cancel</h1><p class="ds-oauth-lede">For a real person, {app} would be sent back with an error.</p></header>
<div class="ds-card ds-oauth-card"><div class="ds-oauth-out"><span class="ds-oauth-out__label">Your redirect gets</span><code class="ds-oauth-url">{back}{sep}<b>error</b>=access_denied</code></div></div>
{foot}
</div>"#
        );
    };
    let json = serde_json::to_string_pretty(info).unwrap_or_default();
    let mut reads = String::new();
    if v.scopes.iter().any(|s| s == "profile" || s == "email") {
        reads.push_str(&format!(
            r#"<div class="ds-oauth-out"><span class="ds-oauth-out__label"><code>GET /oauth/userinfo</code> answers</span><pre class="ds-oauth-json">{}</pre></div>"#,
            esc(&json)
        ));
    }
    let api: String = v
        .scopes
        .iter()
        .filter_map(|s| match s.as_str() {
            "projects:read" => Some(("projects:read", "/api/v1/my/projects")),
            "time:read" => Some(("time:read", "/api/v1/my/time, /spans, /days")),
            _ => None,
        })
        .filter_map(|(name, path)| oauth_scope(name).map(|sc| (sc, path)))
        .map(|(sc, path)| {
            format!(
                r#"<li><span class="ds-st-glyph">{}</span><span class="ds-oauth-scope"><span class="ds-oauth-scope__name">{}</span><code class="ds-sub">GET {}</code></span></li>"#,
                scope_icon(sc.name),
                esc(sc.label),
                esc(path)
            )
        })
        .collect();
    if !api.is_empty() {
        reads.push_str(&format!(
            r#"<div class="ds-oauth-out"><span class="ds-oauth-out__label">It can also read</span><ul class="ds-oauth-scopes">{api}</ul></div>"#
        ));
    }
    format!(
        r#"<div class="ds-oauth" role="region" aria-labelledby="oauth-title">
<img class="ds-oauth-byte ds-oauth-byte--sm" src="/img/byte-happy.png" alt="" width="88" height="84">
<header class="ds-oauth-head"><h1 id="oauth-title" class="ds-oauth-title">Sign-in works</h1><p class="ds-oauth-lede">Nothing was sent. For a real person, {app} would get this.</p></header>
<div class="ds-card ds-oauth-card">
<div class="ds-oauth-out"><span class="ds-oauth-out__label">Your redirect gets</span><code class="ds-oauth-url">{back}{sep}<b>code</b>=<i>a one-use code</i></code></div>
{reads}
</div>
{foot}
</div>"#
    )
}

// ---- token ----------------------------------------------------------------------------------

/// An RFC 6749 error.
#[derive(Debug)]
pub struct OAuthError {
    status: StatusCode,
    error: &'static str,
    description: String,
}

impl OAuthError {
    fn new(error: &'static str, description: impl Into<String>) -> Self {
        let status = if error == "invalid_client" {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::BAD_REQUEST
        };
        OAuthError {
            status,
            error,
            description: description.into(),
        }
    }
}

impl From<AppError> for OAuthError {
    fn from(e: AppError) -> Self {
        OAuthError {
            status: e.status,
            error: "server_error",
            description: e.message,
        }
    }
}

impl From<sqlx::Error> for OAuthError {
    fn from(e: sqlx::Error) -> Self {
        AppError::from(e).into()
    }
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        let mut res = (
            self.status,
            Json(json!({ "error": self.error, "error_description": self.description })),
        )
            .into_response();
        let h = res.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if self.status == StatusCode::UNAUTHORIZED {
            h.insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"hindsight\""),
            );
        }
        res
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct TokenRequest {
    pub grant_type: Option<String>,
    pub code: Option<String>,
    pub redirect_uri: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub code_verifier: Option<String>,
    pub refresh_token: Option<String>,
    pub scope: Option<String>,
    /// For `/oauth/revoke`.
    pub token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: i64,
    pub refresh_token: String,
    pub scope: String,
}

/// The app calling, authenticated: by `client_secret_basic` or `client_secret_post` for a
/// confidential app; a public app names itself (it has no secret, and proves itself with
/// PKCE or its refresh token).
async fn client(pool: &PgPool, headers: &HeaderMap, r: &TokenRequest) -> Result<App, OAuthError> {
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b| {
            base64::engine::general_purpose::STANDARD
                .decode(b.trim())
                .ok()
        })
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| {
            s.split_once(':')
                .map(|(a, b)| (a.to_string(), b.to_string()))
        });
    let (id, secret) = match basic {
        Some((id, secret)) => (Some(id), Some(secret)),
        None => (r.client_id.clone(), r.client_secret.clone()),
    };
    let id = id.ok_or_else(|| OAuthError::new("invalid_client", "name the client"))?;
    let app = app_by_client(pool, &id)
        .await?
        .ok_or_else(|| OAuthError::new("invalid_client", "unknown client"))?;
    if app.confidential {
        let ok = secret.as_deref().is_some_and(|s| app.secret_matches(s));
        if !ok {
            return Err(OAuthError::new(
                "invalid_client",
                "wrong or missing client secret",
            ));
        }
    }
    Ok(app)
}

async fn revoke_family(conn: &mut PgConnection, family: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE oauth_tokens SET revoked_at = COALESCE(revoked_at, now()) WHERE family_id = $1",
    )
    .bind(family)
    .execute(conn)
    .await?;
    Ok(())
}

async fn issue(
    conn: &mut PgConnection,
    app_id: Uuid,
    user_id: Uuid,
    scopes: &[String],
    family: Uuid,
    code_hash: Option<&[u8]>,
) -> sqlx::Result<TokenResponse> {
    let access = format!("{ACCESS_PREFIX}{}", random_hex(32));
    let refresh = format!("{REFRESH_PREFIX}{}", random_hex(32));
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO oauth_tokens (family_id, app_id, user_id, code_hash, access_hash, refresh_hash,
                                   scopes, access_expires_at, refresh_expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(family)
    .bind(app_id)
    .bind(user_id)
    .bind(code_hash)
    .bind(hash_token(&access))
    .bind(hash_token(&refresh))
    .bind(scopes)
    .bind(now + ACCESS_TTL)
    .bind(now + REFRESH_TTL)
    .execute(conn)
    .await?;
    Ok(TokenResponse {
        access_token: access,
        token_type: "Bearer".into(),
        expires_in: ACCESS_TTL.num_seconds(),
        refresh_token: refresh,
        scope: scopes.join(" "),
    })
}

/// `POST /oauth/token`
pub async fn token(
    State(s): State<AppState>,
    headers: HeaderMap,
    Form(r): Form<TokenRequest>,
) -> Result<Response, OAuthError> {
    let app = client(&s.pool, &headers, &r).await?;
    let issued = match r.grant_type.as_deref() {
        Some("authorization_code") => by_code(&s.pool, &app, &r).await?,
        Some("refresh_token") => by_refresh(&s.pool, &app, &r).await?,
        _ => {
            return Err(OAuthError::new(
                "unsupported_grant_type",
                "grant_type is authorization_code or refresh_token",
            ))
        }
    };
    let mut res = Json(issued).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

async fn by_code(pool: &PgPool, app: &App, r: &TokenRequest) -> Result<TokenResponse, OAuthError> {
    let code = r
        .code
        .as_deref()
        .ok_or_else(|| OAuthError::new("invalid_request", "code is missing"))?;
    let code_hash = hash_token(code);
    let mut tx = pool.begin().await?;
    type Row = (
        Uuid,
        Uuid,
        Vec<String>,
        String,
        Option<String>,
        DateTime<Utc>,
    );
    let row: Option<Row> = sqlx::query_as(
        "UPDATE oauth_codes SET used_at = now()
         WHERE code_hash = $1 AND used_at IS NULL
         RETURNING app_id, user_id, scopes, redirect_uri, code_challenge, expires_at",
    )
    .bind(&code_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((app_id, user_id, scopes, redirect_uri, challenge, expires_at)) = row else {
        // Used before: whatever it was exchanged for is revoked too (RFC 6749 4.1.2).
        let families: Vec<Uuid> =
            sqlx::query_scalar("SELECT DISTINCT family_id FROM oauth_tokens WHERE code_hash = $1")
                .bind(&code_hash)
                .fetch_all(&mut *tx)
                .await?;
        for f in families {
            revoke_family(&mut tx, f).await?;
        }
        tx.commit().await?;
        return Err(OAuthError::new(
            "invalid_grant",
            "the code is unknown or was already used",
        ));
    };
    if app_id != app.id || expires_at <= Utc::now() {
        tx.commit().await?;
        return Err(OAuthError::new(
            "invalid_grant",
            "the code expired or is for another client",
        ));
    }
    if r.redirect_uri.as_deref() != Some(redirect_uri.as_str()) {
        tx.commit().await?;
        return Err(OAuthError::new(
            "invalid_grant",
            "redirect_uri doesn’t match the authorization",
        ));
    }
    match (challenge.as_deref(), r.code_verifier.as_deref()) {
        (Some(c), Some(v)) if valid_verifier(v) && s256(v) == c => {}
        (Some(_), _) => {
            tx.commit().await?;
            return Err(OAuthError::new(
                "invalid_grant",
                "code_verifier doesn’t match",
            ));
        }
        (None, _) if !app.confidential => {
            tx.commit().await?;
            return Err(OAuthError::new(
                "invalid_grant",
                "public clients must use PKCE",
            ));
        }
        (None, _) => {}
    }
    let issued = issue(
        &mut tx,
        app.id,
        user_id,
        &scopes,
        Uuid::new_v4(),
        Some(&code_hash),
    )
    .await?;
    tx.commit().await?;
    Ok(issued)
}

async fn by_refresh(
    pool: &PgPool,
    app: &App,
    r: &TokenRequest,
) -> Result<TokenResponse, OAuthError> {
    let token = r
        .refresh_token
        .as_deref()
        .ok_or_else(|| OAuthError::new("invalid_request", "refresh_token is missing"))?;
    let mut tx = pool.begin().await?;
    type Row = (
        Uuid,
        Uuid,
        Uuid,
        Uuid,
        Vec<String>,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, family_id, app_id, user_id, scopes, refresh_expires_at, refreshed_at, revoked_at
         FROM oauth_tokens WHERE refresh_hash = $1 FOR UPDATE",
    )
    .bind(hash_token(token))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, family, app_id, user_id, scopes, expires, refreshed, revoked)) = row else {
        return Err(OAuthError::new("invalid_grant", "unknown refresh token"));
    };
    if app_id != app.id {
        return Err(OAuthError::new(
            "invalid_grant",
            "the refresh token is for another client",
        ));
    }
    if refreshed.is_some() {
        // Used twice: someone else may hold a copy. Revoke everything it led to.
        revoke_family(&mut tx, family).await?;
        tx.commit().await?;
        return Err(OAuthError::new(
            "invalid_grant",
            "the refresh token was already used; sign in again",
        ));
    }
    if revoked.is_some() || expires <= Utc::now() {
        return Err(OAuthError::new(
            "invalid_grant",
            "the refresh token expired or was revoked",
        ));
    }
    let scopes = match r.scope.as_deref() {
        None => scopes,
        Some(raw) => {
            let asked = parse_scopes(Some(raw));
            if !asked.iter().all(|s| scopes.contains(s)) {
                return Err(OAuthError::new(
                    "invalid_scope",
                    "can only narrow the granted scopes",
                ));
            }
            asked
        }
    };
    sqlx::query(
        "UPDATE oauth_tokens SET refreshed_at = now(), revoked_at = COALESCE(revoked_at, now())
         WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let issued = issue(&mut tx, app.id, user_id, &scopes, family, None).await?;
    tx.commit().await?;
    Ok(issued)
}

/// `POST /oauth/revoke` (RFC 7009): always 200, whether or not the token was known.
pub async fn revoke(
    State(s): State<AppState>,
    headers: HeaderMap,
    Form(r): Form<TokenRequest>,
) -> Result<StatusCode, OAuthError> {
    let app = client(&s.pool, &headers, &r).await?;
    let Some(token) = r.token.as_deref() else {
        return Err(OAuthError::new("invalid_request", "token is missing"));
    };
    let h = hash_token(token);
    let family: Option<Uuid> = sqlx::query_scalar(
        "SELECT family_id FROM oauth_tokens
         WHERE app_id = $1 AND (access_hash = $2 OR refresh_hash = $2)",
    )
    .bind(app.id)
    .bind(&h)
    .fetch_optional(&s.pool)
    .await?;
    if let Some(f) = family {
        let mut conn = s.pool.acquire().await?;
        revoke_family(&mut conn, f).await?;
    }
    Ok(StatusCode::OK)
}

/// `GET /oauth/userinfo` (`profile` and/or `email`).
pub async fn userinfo(
    State(s): State<AppState>,
    auth: ApiAuth,
) -> AppResult<Json<serde_json::Value>> {
    auth.require_any(&["profile", "email"])?;
    Ok(Json(
        userinfo_of(&s.pool, auth.user_id, &auth.scopes).await?,
    ))
}

/// What `/oauth/userinfo` says about `user_id` to a token with `scopes`.
async fn userinfo_of(
    pool: &PgPool,
    user_id: Uuid,
    scopes: &[String],
) -> AppResult<serde_json::Value> {
    let (username, display, avatar, email): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as("SELECT username, display_name, avatar_url, email FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    let has = |s: &str| scopes.iter().any(|g| g == s);
    let mut out = json!({ "sub": user_id });
    if has("profile") {
        out["id"] = json!(user_id);
        out["username"] = json!(username);
        out["preferred_username"] = json!(username);
        out["name"] = json!(display.unwrap_or_else(|| username.clone()));
        out["picture"] = json!(avatar);
    }
    if has("email") {
        out["email"] = json!(email);
    }
    Ok(out)
}

/// `GET /.well-known/oauth-authorization-server` (RFC 8414).
pub async fn metadata(State(s): State<AppState>) -> Json<serde_json::Value> {
    let base = &s.cfg.public_url;
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "revocation_endpoint": format!("{base}/oauth/revoke"),
        "userinfo_endpoint": format!("{base}/oauth/userinfo"),
        "scopes_supported": OAUTH_SCOPES.iter().map(|s| s.name).collect::<Vec<_>>(),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post", "none"],
        "revocation_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post", "none"],
        "code_challenge_methods_supported": ["S256"],
        "service_documentation": "https://hindsight.mixidthesilly.dev/docs/developers/api/oauth",
    }))
}

// ---- Settings: your apps, and the apps you let in -------------------------------------------

fn website(auth: &UserAuth) -> AppResult<Uuid> {
    match auth.device_id {
        None => Ok(auth.user_id),
        Some(_) => Err(AppError::forbidden(
            "Apps are managed on the website, in Settings.",
        )),
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AppRow {
    pub id: Uuid,
    pub client_id: String,
    pub name: String,
    pub homepage_url: Option<String>,
    pub logo_url: Option<String>,
    pub redirect_uris: Vec<String>,
    pub allowed_scopes: Vec<String>,
    pub confidential: bool,
    pub verified: bool,
    pub created_at: DateTime<Utc>,
}

pub async fn apps_of(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<AppRow>> {
    Ok(sqlx::query_as(
        "SELECT id, client_id, name, homepage_url, logo_url, redirect_uris, allowed_scopes,
                confidential, verified, created_at
         FROM oauth_apps WHERE owner_user_id = $1 AND revoked_at IS NULL ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// `GET /api/v1/oauth/apps`
pub async fn list_apps(State(s): State<AppState>, auth: UserAuth) -> AppResult<Json<Vec<AppRow>>> {
    Ok(Json(apps_of(&s.pool, website(&auth)?).await?))
}

#[derive(Debug, Deserialize)]
pub struct NewApp {
    pub name: String,
    pub homepage_url: Option<String>,
    pub logo_url: Option<String>,
    pub redirect_uris: Vec<String>,
    /// Keeps a client secret on its own server. Settings always makes these; a public app (in a
    /// browser or on a phone, using PKCE instead) is asked for with `"confidential": false`.
    #[serde(default = "yes")]
    pub confidential: bool,
}

fn yes() -> bool {
    true
}

/// A redirect URI an app may register: https, or http on this computer for development; no
/// fragment.
pub fn redirect_problem(uri: &str) -> Option<&'static str> {
    let Ok(u) = reqwest::Url::parse(uri) else {
        return Some("Redirect URIs must be full URLs.");
    };
    if uri.len() > 512 {
        return Some("Redirect URIs are at most 512 characters.");
    }
    if u.fragment().is_some() {
        return Some("Redirect URIs can’t have a #fragment.");
    }
    let local = matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match u.scheme() {
        "https" => None,
        "http" if local => None,
        _ => Some("Redirect URIs must use https (or http://localhost while developing)."),
    }
}

fn app_name(raw: &str) -> AppResult<&str> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(AppError::bad_request(
            "Give the app a name of up to 64 characters.",
        ));
    }
    Ok(name)
}

fn app_redirects(raw: &[String]) -> AppResult<Vec<String>> {
    let mut uris: Vec<String> = Vec::new();
    for u in raw.iter().map(|u| u.trim()).filter(|u| !u.is_empty()) {
        if !uris.iter().any(|o| o == u) {
            uris.push(u.to_string());
        }
    }
    if uris.is_empty() || uris.len() > MAX_REDIRECTS {
        return Err(AppError::bad_request("Add 1 to 10 redirect URIs."));
    }
    if let Some(why) = uris.iter().find_map(|u| redirect_problem(u)) {
        return Err(AppError::bad_request(why));
    }
    Ok(uris)
}

fn optional_url(raw: Option<&str>, what: &str) -> AppResult<Option<String>> {
    let Some(v) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let ok = v.len() <= 512
        && reqwest::Url::parse(v).is_ok()
        && (v.starts_with("https://") || (what == "homepage" && v.starts_with("http://localhost")));
    if !ok {
        return Err(AppError::bad_request(format!(
            "The {what} URL must be an https URL."
        )));
    }
    Ok(Some(v.to_string()))
}

#[derive(Debug, Serialize)]
pub struct CreatedApp {
    pub app: AppRow,
    /// Shown this once; none for a public app.
    pub client_secret: Option<String>,
}

/// `POST /api/v1/oauth/apps`
pub async fn create_app(
    State(s): State<AppState>,
    auth: UserAuth,
    Json(req): Json<NewApp>,
) -> AppResult<(StatusCode, Json<CreatedApp>)> {
    let user = website(&auth)?;
    let name = app_name(&req.name)?;
    let uris = app_redirects(&req.redirect_uris)?;
    let homepage = optional_url(req.homepage_url.as_deref(), "homepage")?;
    let logo = optional_url(req.logo_url.as_deref(), "logo")?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM oauth_apps WHERE owner_user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user)
    .fetch_one(&s.pool)
    .await?;
    if count >= MAX_APPS {
        return Err(AppError::conflict(
            "You have 10 apps. Delete one to make another.",
        ));
    }
    let client_id = format!("{CLIENT_PREFIX}{}", random_hex(16));
    let secret = req
        .confidential
        .then(|| format!("{SECRET_PREFIX}{}", random_hex(32)));
    let app: AppRow = sqlx::query_as(
        "INSERT INTO oauth_apps (client_id, client_secret_hash, name, homepage_url, logo_url,
                                 redirect_uris, allowed_scopes, confidential, owner_user_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING id, client_id, name, homepage_url, logo_url, redirect_uris, allowed_scopes,
                   confidential, verified, created_at",
    )
    .bind(&client_id)
    .bind(secret.as_deref().map(hash_token))
    .bind(name)
    .bind(homepage)
    .bind(logo)
    .bind(&uris)
    .bind(USER_APP_SCOPES)
    .bind(req.confidential)
    .bind(user)
    .fetch_one(&s.pool)
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedApp {
            app,
            client_secret: secret,
        }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct EditApp {
    pub name: String,
    pub homepage_url: Option<String>,
    pub redirect_uris: Vec<String>,
}

/// `PATCH /api/v1/oauth/apps/{id}`: a new name, homepage or redirect URIs. A verified app keeps
/// the name and homepage an admin checked; only its redirect URIs change.
pub async fn edit_app(
    State(s): State<AppState>,
    auth: UserAuth,
    Path(id): Path<Uuid>,
    Json(req): Json<EditApp>,
) -> AppResult<Json<AppRow>> {
    let user = website(&auth)?;
    let name = app_name(&req.name)?;
    let uris = app_redirects(&req.redirect_uris)?;
    let homepage = optional_url(req.homepage_url.as_deref(), "homepage")?;
    let now: Option<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT name, homepage_url, verified FROM oauth_apps
         WHERE id = $1 AND owner_user_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(&s.pool)
    .await?;
    let Some((old_name, old_home, verified)) = now else {
        return Err(AppError::not_found("No app of yours by that id."));
    };
    if verified && (old_name != name || old_home != homepage) {
        return Err(AppError::bad_request(
            "A verified app keeps its name and homepage. Ask a Hindsight admin to change them.",
        ));
    }
    let app: AppRow = sqlx::query_as(
        "UPDATE oauth_apps SET name = $3, homepage_url = $4, redirect_uris = $5
         WHERE id = $1 AND owner_user_id = $2 AND revoked_at IS NULL
         RETURNING id, client_id, name, homepage_url, logo_url, redirect_uris, allowed_scopes,
                   confidential, verified, created_at",
    )
    .bind(id)
    .bind(user)
    .bind(name)
    .bind(homepage)
    .bind(&uris)
    .fetch_one(&s.pool)
    .await?;
    Ok(Json(app))
}

/// `POST /api/v1/oauth/apps/{id}/secret`: a new secret; the old one stops working.
pub async fn rotate_secret(
    State(s): State<AppState>,
    auth: UserAuth,
    Path(id): Path<Uuid>,
) -> AppResult<Json<serde_json::Value>> {
    let user = website(&auth)?;
    let secret = format!("{SECRET_PREFIX}{}", random_hex(32));
    let done = sqlx::query(
        "UPDATE oauth_apps SET client_secret_hash = $3
         WHERE id = $1 AND owner_user_id = $2 AND revoked_at IS NULL AND confidential",
    )
    .bind(id)
    .bind(user)
    .bind(hash_token(&secret))
    .execute(&s.pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(AppError::not_found(
            "No confidential app of yours by that id.",
        ));
    }
    Ok(Json(json!({ "client_secret": secret })))
}

/// `DELETE /api/v1/oauth/apps/{id}`: the app stops working and its tokens with it.
pub async fn delete_app(
    State(s): State<AppState>,
    auth: UserAuth,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let user = website(&auth)?;
    let mut tx = s.pool.begin().await?;
    let done = sqlx::query(
        "UPDATE oauth_apps SET revoked_at = now()
         WHERE id = $1 AND owner_user_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(user)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Err(AppError::not_found("No app of yours by that id."));
    }
    sqlx::query(
        "UPDATE oauth_tokens SET revoked_at = COALESCE(revoked_at, now()) WHERE app_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- an app's picture -------------------------------------------------------------------------

/// The biggest picture an app may have (the migration holds the database to it too).
pub const MAX_LOGO_BYTES: usize = 256 * 1024;

/// What a picture is, from its first bytes: PNG, JPEG or WebP, never SVG (it can carry script).
pub fn picture_type(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// `PUT /api/v1/oauth/apps/{id}/logo`: the app's picture, as the request's body.
pub async fn put_logo(
    State(s): State<AppState>,
    auth: UserAuth,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> AppResult<Json<serde_json::Value>> {
    let user = website(&auth)?;
    if body.len() > MAX_LOGO_BYTES {
        return Err(AppError::bad_request("Pictures are 256 KB at most."));
    }
    let Some(kind) = picture_type(&body) else {
        return Err(AppError::bad_request("Use a PNG, JPEG or WebP picture."));
    };
    let url: Option<Option<String>> = sqlx::query_scalar(
        "UPDATE oauth_apps SET logo = $3, logo_type = $4,
             logo_url = '/oauth/apps/' || client_id || '/logo?v='
                        || floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
         WHERE id = $1 AND owner_user_id = $2 AND revoked_at IS NULL
         RETURNING logo_url",
    )
    .bind(id)
    .bind(user)
    .bind(body.as_ref())
    .bind(kind)
    .fetch_optional(&s.pool)
    .await?;
    let url = url.ok_or_else(|| AppError::not_found("No app of yours by that id."))?;
    Ok(Json(json!({ "logo_url": url })))
}

/// `DELETE /api/v1/oauth/apps/{id}/logo`: back to the app's initial.
pub async fn delete_logo(
    State(s): State<AppState>,
    auth: UserAuth,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let user = website(&auth)?;
    let done = sqlx::query(
        "UPDATE oauth_apps SET logo = NULL, logo_type = NULL, logo_url = NULL
         WHERE id = $1 AND owner_user_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(user)
    .execute(&s.pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(AppError::not_found("No app of yours by that id."));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /oauth/apps/{client_id}/logo`: public, as the consent page shows it to whoever opens
/// the app's sign-in link. Its address changes with each new picture, so it caches for good.
pub async fn logo(State(s): State<AppState>, Path(client_id): Path<String>) -> AppResult<Response> {
    let found: Option<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT logo, logo_type FROM oauth_apps
         WHERE client_id = $1 AND revoked_at IS NULL AND logo IS NOT NULL",
    )
    .bind(&client_id)
    .fetch_optional(&s.pool)
    .await?;
    let (bytes, kind) = found.ok_or_else(|| AppError::not_found("no such picture"))?;
    Ok((
        [
            (header::CONTENT_TYPE, kind),
            (
                header::CACHE_CONTROL,
                "public, max-age=31536000, immutable".to_string(),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox".to_string(),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct GrantRow {
    pub app_id: Uuid,
    pub name: String,
    pub homepage_url: Option<String>,
    pub logo_url: Option<String>,
    pub verified: bool,
    pub scopes: Vec<String>,
    pub granted_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

pub async fn grants_of(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<GrantRow>> {
    Ok(sqlx::query_as(
        "SELECT g.app_id, a.name, a.homepage_url, a.logo_url, a.verified, g.scopes, g.granted_at,
                (SELECT max(t.last_used_at) FROM oauth_tokens t
                 WHERE t.app_id = g.app_id AND t.user_id = g.user_id) AS last_used_at
         FROM oauth_grants g JOIN oauth_apps a ON a.id = g.app_id
         WHERE g.user_id = $1 AND a.revoked_at IS NULL
         ORDER BY g.granted_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// `GET /api/v1/oauth/grants`
pub async fn list_grants(
    State(s): State<AppState>,
    auth: UserAuth,
) -> AppResult<Json<Vec<GrantRow>>> {
    Ok(Json(grants_of(&s.pool, website(&auth)?).await?))
}

/// `DELETE /api/v1/oauth/grants/{app_id}`: disconnect an app; its tokens stop working.
pub async fn revoke_grant(
    State(s): State<AppState>,
    auth: UserAuth,
    Path(app_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let user = website(&auth)?;
    let mut tx = s.pool.begin().await?;
    let done = sqlx::query("DELETE FROM oauth_grants WHERE app_id = $1 AND user_id = $2")
        .bind(app_id)
        .bind(user)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() == 0 {
        return Err(AppError::not_found("That app isn’t connected."));
    }
    sqlx::query(
        "UPDATE oauth_tokens SET revoked_at = COALESCE(revoked_at, now())
         WHERE app_id = $1 AND user_id = $2",
    )
    .bind(app_id)
    .bind(user)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_the_rfc_example() {
        // RFC 7636, appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            s256(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert!(valid_verifier(verifier));
        assert!(!valid_verifier("short"));
    }

    #[test]
    fn pictures_are_known_by_their_bytes() {
        assert_eq!(
            picture_type(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0]),
            Some("image/png")
        );
        assert_eq!(picture_type(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(picture_type(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(
            picture_type(b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            None
        );
        assert_eq!(picture_type(b"GIF89a"), None);
        assert_eq!(picture_type(b""), None);
    }

    #[test]
    fn admin_becomes_review_scopes_only_for_verified_confidential_apps() {
        let granted = vec!["profile".to_string(), "admin".to_string()];
        let admin = vec![
            "review:time".to_string(),
            "self:read".to_string(),
            "bogus".to_string(),
        ];
        assert_eq!(
            effective_scopes(&granted, true, true, &admin),
            ["profile", "review:time"]
        );
        assert_eq!(effective_scopes(&granted, true, false, &admin), ["profile"]);
        assert_eq!(effective_scopes(&granted, false, true, &admin), ["profile"]);
    }

    #[test]
    fn scopes_parse_once_and_default_to_profile() {
        assert_eq!(
            parse_scopes(Some("email  profile email")),
            ["email", "profile"]
        );
        assert_eq!(parse_scopes(None), ["profile"]);
    }

    #[test]
    fn redirect_uris_are_https_or_local() {
        assert_eq!(redirect_problem("https://sidekick.hackclub.com/cb"), None);
        assert_eq!(redirect_problem("http://localhost:3000/cb"), None);
        assert!(redirect_problem("http://example.com/cb").is_some());
        assert!(redirect_problem("https://x.dev/cb#frag").is_some());
        assert!(redirect_problem("javascript:alert(1)").is_some());
        assert!(redirect_problem("/relative").is_some());
    }
}

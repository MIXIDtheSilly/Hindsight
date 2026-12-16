//! Claims: a frozen, signed record of the time behind a ship (see https://hindsight.mixidthesilly.dev/docs/developers/api/review-api#claims).
//!
//! - `POST /api/review/v1/claims` (`review:claims`) freezes a user's `/time` answer for some
//!   projects and a window, with each device's chain head, and signs it with the server's
//!   ed25519 key (`CLAIM_SIGNING_KEY`).
//! - `GET /api/review/v1/claims/{id}` (`review:claims`) returns it, with `still_matches`:
//!   whether working the time out again now gives the same figures.
//! - `GET /.well-known/hindsight-claims.pub` is the public key, as PEM.
//!
//! What is signed is `payload`, the claim as JSON with its keys sorted and no whitespace,
//! exactly as returned. The owner sees their claims on the project's page.

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use base64::Engine;
use chrono::{DateTime, Duration, DurationRound, Utc};
use ed25519_dalek::{Signer, SigningKey};
use hindsight_core::api::TimeReport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{ApiAuth, Credential};
use crate::error::{AppError, AppResult};
use crate::review::{self, About};
use crate::state::AppState;
use crate::timedata;

/// The version of the payload's shape.
pub const PAYLOAD_VERSION: u32 = 1;

/// The signing key from `CLAIM_SIGNING_KEY` (64 hex characters, the ed25519 seed).
pub fn signing_key(seed_hex: &str) -> anyhow::Result<SigningKey> {
    let bytes = hex::decode(seed_hex.trim())?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("CLAIM_SIGNING_KEY must be 32 bytes (64 hex characters)"))?;
    Ok(SigningKey::from_bytes(&seed))
}

/// The public key as PEM (SubjectPublicKeyInfo), which most libraries read directly.
pub fn public_pem(key: &SigningKey) -> String {
    // The DER prefix of an ed25519 SubjectPublicKeyInfo (RFC 8410), then the 32-byte key.
    let mut der = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    der.extend_from_slice(key.verifying_key().as_bytes());
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")
}

/// `GET /.well-known/hindsight-claims.pub`
pub async fn public_key(State(s): State<AppState>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/x-pem-file")],
        public_pem(&s.claim_key),
    )
}

#[derive(Debug, Deserialize)]
pub struct NewClaim {
    /// Who: an id, `ident!...`, a Slack id or a username.
    pub user: String,
    /// The program's own id for the ship.
    pub external_ref: Option<String>,
    pub projects: Vec<String>,
    pub start: String,
    pub end: String,
    /// The hours the person claimed, for the record.
    pub hours_claimed: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct ClaimOut {
    pub id: Uuid,
    /// The signed claim.
    pub claim: Value,
    /// The exact bytes signed: `claim` with keys sorted and no whitespace.
    pub payload: String,
    /// ed25519 over `payload`, base64.
    pub signature: String,
    pub public_key_url: String,
    /// Whether working the time out again now gives the same figures. Only on reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub still_matches: Option<bool>,
}

/// The newest batch of each of `user_id`'s devices: `{device_id: {seq, hash}}`.
async fn chain_heads(pool: &PgPool, user_id: Uuid) -> AppResult<Value> {
    let rows: Vec<(Uuid, i64, Vec<u8>)> = sqlx::query_as(
        "SELECT DISTINCT ON (b.device_id) b.device_id, b.seq, b.hash
         FROM chain_batches b JOIN devices d ON d.id = b.device_id
         WHERE d.user_id = $1
         ORDER BY b.device_id, b.seq DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut out = serde_json::Map::new();
    for (device, seq, hash) in rows {
        out.insert(
            device.to_string(),
            json!({ "seq": seq, "hash": hex::encode(hash) }),
        );
    }
    Ok(Value::Object(out))
}

/// The figures a later recompute must reproduce: every project's and the total's numbers,
/// without when or whether they were final.
fn figures(r: &TimeReport) -> Value {
    json!({ "total": r.total, "projects": r.projects, "rules_version": r.rules_version })
}

/// `POST /api/review/v1/claims` (`review:claims`)
pub async fn create(
    State(s): State<AppState>,
    auth: ApiAuth,
    Json(req): Json<NewClaim>,
) -> AppResult<(StatusCode, Json<About<ClaimOut>>)> {
    auth.require("review:claims")?;
    let w = timedata::window(Some(&req.start), Some(&req.end), 0, Utc::now())
        .map_err(AppError::bad_request)?;
    let projects =
        timedata::project_list(Some(&req.projects.join(","))).map_err(AppError::bad_request)?;
    if projects.is_empty() {
        return Err(AppError::bad_request("name the projects the claim covers"));
    }
    let external_ref = req
        .external_ref
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(String::from);
    if external_ref
        .as_deref()
        .is_some_and(|r| r.chars().count() > 200)
    {
        return Err(AppError::bad_request(
            "external_ref is at most 200 characters",
        ));
    }
    if req
        .hours_claimed
        .is_some_and(|h| !h.is_finite() || !(0.0..=10_000.0).contains(&h))
    {
        return Err(AppError::bad_request("hours_claimed is 0 to 10000"));
    }
    let t = review::target(&s.pool, &req.user).await?;
    review::log(
        &s.pool,
        &auth,
        t.id,
        "claims",
        json!({ "projects": projects, "start": w.start, "end": w.end }),
    )
    .await?;
    if let Some(r) = &external_ref {
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM claims WHERE user_id = $1 AND external_ref = $2")
                .bind(t.id)
                .bind(r)
                .fetch_optional(&s.pool)
                .await?;
        if let Some(id) = existing {
            return Err(AppError::conflict(format!(
                "this ship already has a claim: {id}"
            )));
        }
    }

    let report = timedata::time_report(&s, t.id, &w, &projects).await?;
    let heads = chain_heads(&s.pool, t.id).await?;
    let id = Uuid::new_v4();
    let created_at = Utc::now()
        .duration_trunc(Duration::microseconds(1))
        .unwrap_or_else(|_| Utc::now());
    let (key_id, app_id, kind): (Option<Uuid>, Option<Uuid>, &str) = match auth.credential {
        Credential::ApiKey(id) => (Some(id), None, "api_key"),
        Credential::OAuth(token) => (
            None,
            sqlx::query_scalar("SELECT app_id FROM oauth_tokens WHERE id = $1")
                .bind(token)
                .fetch_optional(&s.pool)
                .await?,
            "oauth_app",
        ),
    };
    let claim = json!({
        "version": PAYLOAD_VERSION,
        "issuer": s.cfg.public_url,
        "claim_id": id,
        "user_id": t.id,
        "external_ref": external_ref,
        "projects": projects,
        "period_start": w.start,
        "period_end": w.end,
        "hours_claimed": req.hours_claimed,
        "totals": report,
        "rules_version": report.rules_version,
        "chain_heads": heads,
        "created_at": created_at,
        "created_by": { "kind": kind, "name": auth.name },
    });
    // serde_json's maps keep keys sorted, so this is the canonical form.
    let payload = serde_json::to_string(&claim).map_err(AppError::internal)?;
    let signature = base64::engine::general_purpose::STANDARD
        .encode(s.claim_key.sign(payload.as_bytes()).to_bytes());

    let inserted = sqlx::query(
        "INSERT INTO claims (id, user_id, created_by_key, created_by_app, created_by_name,
                             external_ref, projects, period_start, period_end, hours_claimed,
                             totals, rules_version, chain_heads, payload, signature, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
    )
    .bind(id)
    .bind(t.id)
    .bind(key_id)
    .bind(app_id)
    .bind(&auth.name)
    .bind(&external_ref)
    .bind(&projects)
    .bind(w.start)
    .bind(w.end)
    .bind(req.hours_claimed)
    .bind(serde_json::to_value(&report).map_err(AppError::internal)?)
    .bind(&report.rules_version)
    .bind(&heads)
    .bind(&payload)
    .bind(&signature)
    .bind(created_at)
    .execute(&s.pool)
    .await;
    match inserted {
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(AppError::conflict("this ship already has a claim"));
        }
        Err(e) => return Err(e.into()),
    }
    Ok((
        StatusCode::CREATED,
        Json(About::new(
            t,
            ClaimOut {
                id,
                claim,
                payload,
                signature,
                public_key_url: format!("{}/.well-known/hindsight-claims.pub", s.cfg.public_url),
                still_matches: None,
            },
        )),
    ))
}

/// `GET /api/review/v1/claims/{id}` (`review:claims`)
pub async fn get(
    State(s): State<AppState>,
    auth: ApiAuth,
    Path(id): Path<Uuid>,
) -> AppResult<Json<About<ClaimOut>>> {
    auth.require("review:claims")?;
    type Row = (
        Uuid,
        Vec<String>,
        DateTime<Utc>,
        DateTime<Utc>,
        Value,
        String,
        String,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT user_id, projects, period_start, period_end, totals, payload, signature
         FROM claims WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&s.pool)
    .await?;
    let (user_id, projects, start, end, totals, payload, signature) =
        row.ok_or_else(|| AppError::not_found("no claim by that id"))?;
    let t = review::target(&s.pool, &user_id.to_string()).await?;
    review::log(&s.pool, &auth, t.id, "claims", json!({ "claim": id })).await?;
    let frozen: TimeReport = serde_json::from_value(totals).map_err(AppError::internal)?;
    let now =
        timedata::time_report(&s, user_id, &timedata::Window { start, end }, &projects).await?;
    let claim: Value = serde_json::from_str(&payload).map_err(AppError::internal)?;
    Ok(Json(About::new(
        t,
        ClaimOut {
            id,
            claim,
            payload,
            signature,
            public_key_url: format!("{}/.well-known/hindsight-claims.pub", s.cfg.public_url),
            still_matches: Some(figures(&frozen) == figures(&now)),
        },
    )))
}

/// A ship, as the owner's project page shows it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Shipped {
    /// The key's or app's name: the program.
    pub program: String,
    pub effort_s: i64,
    pub created_at: DateTime<Utc>,
}

/// `user_id`'s claims that cover `project`, newest first.
pub async fn shipped(pool: &PgPool, user_id: Uuid, project: &str) -> AppResult<Vec<Shipped>> {
    Ok(sqlx::query_as(
        "SELECT created_by_name AS program,
                COALESCE((totals->'total'->>'effort_s')::bigint, 0) AS effort_s, created_at
         FROM claims
         WHERE user_id = $1
           AND EXISTS (SELECT 1 FROM unnest(projects) p WHERE lower(trim(p)) = lower(trim($2)))
         ORDER BY created_at DESC",
    )
    .bind(user_id)
    .bind(project)
    .fetch_all(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};

    #[test]
    fn keys_load_from_hex_and_signatures_verify() {
        let key = signing_key(&"01".repeat(32)).unwrap();
        assert!(signing_key("abcd").is_err());
        assert!(signing_key(&"zz".repeat(32)).is_err());
        let sig = key.sign(b"payload");
        assert!(key
            .verifying_key()
            .verify(b"payload", &Signature::from_bytes(&sig.to_bytes()))
            .is_ok());
        let pem = public_pem(&key);
        assert!(
            pem.starts_with("-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA"),
            "{pem}"
        );
    }
}

//! API keys: made in Settings to read your own time, promotable by an admin to read other
//! people's for Hack Club reviews (see `migrations/0015_api_keys.sql`).
//!
//! - `GET /api/v1/api-keys`: your keys.
//! - `POST /api/v1/api-keys`: make one, with self scopes only. The key is in the response
//!   once and never again; only its blake3 hash is kept.
//! - `DELETE /api/v1/api-keys/{id}`: revoke one.
//!
//! These need the website's session: a key can't make or revoke keys. Promotion (adding the
//! elevated scopes) happens only in the review panel, which writes to `api_keys` and
//! `api_key_audit` itself; this server only enforces what the scopes allow
//! ([`crate::auth::ApiAuth`]).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{hash_token, random_hex, UserAuth};
use crate::error::{AppError, AppResult};
use crate::state::AppState;

/// What a scope lets a key do.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Scope {
    pub name: &'static str,
    pub description: &'static str,
    /// Only an admin can add it, by promoting the key in the review panel.
    pub elevated: bool,
}

/// Every scope an API key can hold, like Hackatime's `AdminApiKey::SCOPES`. The review
/// panel reads this list (through the crate) to offer the elevated ones.
pub const SCOPES: &[Scope] = &[
    Scope {
        name: "self:read",
        description: "Your own projects, time, spans and days (/api/v1/my/*).",
        elevated: false,
    },
    Scope {
        name: "users:lookup",
        description: "Find any account by email, Hack Club id, Slack id or username.",
        elevated: true,
    },
    Scope {
        name: "review:time",
        description: "Anyone's projects and credited time per project and window.",
        elevated: true,
    },
    Scope {
        name: "review:timeline",
        description:
            "Anyone's spans, per-day and per-hour time, time per file, and commit markers.",
        elevated: true,
    },
    Scope {
        name: "review:flags",
        description: "Whether an account is held, and how many flags it has by category.",
        elevated: true,
    },
    Scope {
        name: "review:claims",
        description: "Freeze a ship's time into a signed claim, and read claims back.",
        elevated: true,
    },
    Scope {
        name: "review:events",
        description: "Anyone's event-level timeline, without any text (fraud team only).",
        elevated: true,
    },
];

pub fn scope(name: &str) -> Option<&'static Scope> {
    SCOPES.iter().find(|s| s.name == name)
}

/// Whether only an admin can grant `name`. Unknown names count as elevated, so a typo in
/// the panel never widens what an owner can do.
pub fn is_elevated(name: &str) -> bool {
    scope(name).is_none_or(|s| s.elevated)
}

/// The prefix of every API key.
pub const KEY_PREFIX: &str = "hsk_";
/// Most keys one person can have at once.
const MAX_KEYS: i64 = 20;
const NAME_MAX: usize = 64;

/// A new key: `hsk_` and 64 hex characters.
pub fn new_key() -> String {
    format!("{KEY_PREFIX}{}", random_hex(32))
}

/// What a key looks like in a list: its prefix, first and last four characters.
pub fn preview(token: &str) -> String {
    let body = token.strip_prefix(KEY_PREFIX).unwrap_or(token);
    let n = body.chars().count();
    let head: String = body.chars().take(4).collect();
    let tail: String = body.chars().skip(n.saturating_sub(4)).collect();
    format!("{KEY_PREFIX}{head}…{tail}")
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct KeyRow {
    pub id: Uuid,
    pub name: String,
    pub token_preview: String,
    pub scopes: Vec<String>,
    pub promoted_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// `user_id`'s keys that still work, newest first.
pub async fn list_for(pool: &sqlx::PgPool, user_id: Uuid) -> AppResult<Vec<KeyRow>> {
    Ok(sqlx::query_as(
        "SELECT id, name, token_preview, scopes, promoted_at, expires_at, last_used_at, created_at
         FROM api_keys
         WHERE user_id = $1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())
         ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// The website, signed in: keys are made and revoked only there.
fn website(auth: &UserAuth) -> AppResult<Uuid> {
    match auth.device_id {
        None => Ok(auth.user_id),
        Some(_) => Err(AppError::forbidden(
            "API keys are managed on the website, in Settings.",
        )),
    }
}

/// `GET /api/v1/api-keys`
pub async fn list(State(s): State<AppState>, auth: UserAuth) -> AppResult<Json<Vec<KeyRow>>> {
    let user = website(&auth)?;
    Ok(Json(list_for(&s.pool, user).await?))
}

#[derive(Debug, Deserialize)]
pub struct NewKey {
    pub name: String,
    /// Days until it stops working; none for never.
    pub expires_in_days: Option<u32>,
    /// Defaults to `self:read`, the only scope an owner can give.
    pub scopes: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct Created {
    pub key: KeyRow,
    /// The key itself, shown this once.
    pub token: String,
}

/// `POST /api/v1/api-keys`
pub async fn create(
    State(s): State<AppState>,
    auth: UserAuth,
    Json(req): Json<NewKey>,
) -> AppResult<(StatusCode, Json<Created>)> {
    let user = website(&auth)?;
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > NAME_MAX || name.chars().any(char::is_control) {
        return Err(AppError::bad_request(
            "Give the key a name of up to 64 characters.",
        ));
    }
    let mut scopes = req.scopes.unwrap_or_else(|| vec!["self:read".into()]);
    scopes.sort();
    scopes.dedup();
    if scopes.is_empty() {
        return Err(AppError::bad_request("A key needs at least one scope."));
    }
    if let Some(bad) = scopes.iter().find(|s| is_elevated(s)) {
        return Err(AppError::forbidden(format!(
            "Only a Hindsight admin can give a key `{bad}`."
        )));
    }
    let expires_at = match req.expires_in_days {
        None => None,
        Some(d @ 1..=3650) => Some(Utc::now() + Duration::days(i64::from(d))),
        Some(_) => {
            return Err(AppError::bad_request(
                "A key lasts from 1 to 3650 days, or forever.",
            ))
        }
    };

    let mut tx = s.pool.begin().await?;
    // One request at a time per person, so the count below can't be raced past.
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *tx)
        .await?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM api_keys WHERE user_id = $1 AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await?;
    if active >= MAX_KEYS {
        return Err(AppError::conflict(
            "You have 20 keys. Revoke one to make another.",
        ));
    }
    let token = new_key();
    let inserted = sqlx::query_as::<_, KeyRow>(
        "INSERT INTO api_keys (user_id, name, token_hash, token_preview, scopes, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, name, token_preview, scopes, promoted_at, expires_at, last_used_at,
                   created_at",
    )
    .bind(user)
    .bind(name)
    .bind(hash_token(&token))
    .bind(preview(&token))
    .bind(&scopes)
    .bind(expires_at)
    .fetch_one(&mut *tx)
    .await;
    let key = match inserted {
        Ok(k) => k,
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(AppError::conflict("You already have a key with that name."));
        }
        Err(e) => return Err(e.into()),
    };
    sqlx::query(
        "INSERT INTO api_key_audit (api_key_id, action, actor, scopes_after)
         VALUES ($1, 'created', 'owner', $2)",
    )
    .bind(key.id)
    .bind(&scopes)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(Created { key, token })))
}

/// `DELETE /api/v1/api-keys/{id}`
pub async fn revoke(
    State(s): State<AppState>,
    auth: UserAuth,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let user = website(&auth)?;
    let mut tx = s.pool.begin().await?;
    let scopes: Option<Vec<String>> = sqlx::query_scalar(
        "UPDATE api_keys SET revoked_at = now()
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL RETURNING scopes",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(scopes) = scopes else {
        return Err(AppError::not_found("That key doesn’t exist or is revoked."));
    };
    sqlx::query(
        "INSERT INTO api_key_audit (api_key_id, action, actor, scopes_before)
         VALUES ($1, 'revoked', 'owner', $2)",
    )
    .bind(id)
    .bind(&scopes)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_look_right_and_previews_hide_the_middle() {
        let k = new_key();
        assert!(k.starts_with("hsk_"));
        assert_eq!(k.len(), 4 + 64);
        assert!(k[4..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(new_key(), k);
        let p = preview(&k);
        assert!(
            p.starts_with(&k[..8]) && p.ends_with(&k[k.len() - 4..]),
            "{p}"
        );
        assert!(!p.contains(&k[8..k.len() - 4]));
    }

    #[test]
    fn only_self_read_is_for_owners() {
        assert!(!is_elevated("self:read"));
        for s in SCOPES.iter().filter(|s| s.name != "self:read") {
            assert!(is_elevated(s.name), "{}", s.name);
        }
        assert!(is_elevated("review:everything"), "unknown means elevated");
    }
}

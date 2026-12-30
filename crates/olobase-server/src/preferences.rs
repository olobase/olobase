//! What people chose for themselves in a client, such as the theme of the
//! control panel, so that it is the same on every computer they sign in on
//! (API reference: authentication). The server keeps the values and does not
//! interpret them.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::api::{parse_json, require_actor};
use crate::error::ApiError;

/// Preferences of one person.
const MAX: i64 = 50;
const NAME_MAX: usize = 64;
/// Bytes of a value as JSON.
const VALUE_MAX: usize = 2_000;

/// `GET /auth/preferences`: the caller's own.
pub async fn list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let rows: Vec<(String, Value)> =
        sqlx::query_as("SELECT name, value FROM preference WHERE actor = $1")
            .bind(&actor.id)
            .fetch_all(&state.pool)
            .await?;
    let all: BTreeMap<String, Value> = rows.into_iter().collect();
    Ok(Json(json!({ "preferences": all })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    /// `null` removes the preference.
    value: Value,
}

/// `PUT /auth/preferences/{name}`: one at a time, so that two clients do not
/// overwrite each other's.
pub async fn put(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
    if name.is_empty() || name.len() > NAME_MAX || !name.chars().all(allowed) {
        return Err(ApiError::BadRequest(format!(
            "the name of a preference has 1 to {NAME_MAX} characters: a-z, 0-9, `.`, `_`, `-`"
        )));
    }
    let Input { value } = parse_json(&body)?;
    if value.is_null() {
        sqlx::query("DELETE FROM preference WHERE actor = $1 AND name = $2")
            .bind(&actor.id)
            .bind(&name)
            .execute(&state.pool)
            .await?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    // PostgreSQL cannot store U+0000 in jsonb.
    let text = value.to_string();
    if text.len() > VALUE_MAX || text.contains("\\u0000") {
        return Err(ApiError::BadRequest(format!(
            "`value` must have at most {VALUE_MAX} bytes as JSON, without U+0000"
        )));
    }
    let done = sqlx::query(
        "INSERT INTO preference (actor, name, value)
         SELECT $1, $2, $3
         WHERE EXISTS (SELECT FROM preference WHERE actor = $1 AND name = $2)
            OR (SELECT count(*) FROM preference WHERE actor = $1) < $4
         ON CONFLICT (actor, name) DO UPDATE SET value = excluded.value, updated_at = now()",
    )
    .bind(&actor.id)
    .bind(&name)
    .bind(&value)
    .bind(MAX)
    .execute(&state.pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(ApiError::BadRequest(format!(
            "there are {MAX} preferences already; remove one first"
        )));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Forgets the preferences of a user who is being deleted.
pub(crate) async fn forget(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: &str,
) -> Result<(), ApiError> {
    sqlx::query("DELETE FROM preference WHERE actor = $1")
        .bind(actor)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

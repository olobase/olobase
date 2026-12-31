//! REST API routes (API reference in olobase-docs).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use olobase_core::lang::{fallback_chain, pick};
use olobase_core::rdf::{RdfContext, entity_triples, to_jsonld, to_ntriples, to_rdfxml, to_turtle};
use olobase_core::{
    Entity, EntityDoc, EntityId, EntityKind, LangTag, PropertyId, ValidationConfig,
    ValidationError, referenced_ids,
};
use serde::Deserialize;
use serde_json::json;

use crate::AppState;
use crate::ai;
use crate::auth::{Actor, AuthError};
use crate::batch;
use crate::error::ApiError;
use crate::keys::{self, NewProperty, OnUnknown, ResolvedKeys};
use crate::preferences;
use crate::report;
use crate::store::{self, NewProperties, WriteInput};

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/openapi.json", get(openapi))
        .route("/auth/login", post(login))
        .route("/auth/password", put(change_password))
        .route("/auth/whoami", get(whoami))
        .route("/auth/config", get(auth_config))
        .route("/auth/oidc/{id}/start", get(oidc_start))
        .route("/auth/oidc/callback", get(oidc_callback))
        .route("/auth/preferences", get(preferences::list))
        .route(
            "/auth/preferences/{name}",
            axum::routing::put(preferences::put),
        )
        .route(
            "/admin/oidc-providers",
            get(list_providers).post(create_provider),
        )
        .route("/admin/members", get(list_members))
        .route(
            "/admin/members/{id}",
            axum::routing::put(update_member).delete(delete_member),
        )
        .route(
            "/admin/api-tokens",
            get(list_api_tokens).post(create_api_token),
        )
        .route(
            "/admin/api-tokens/{id}",
            axum::routing::delete(delete_api_token),
        )
        .route(
            "/admin/ai-providers",
            get(ai::list_providers).post(ai::create_provider),
        )
        .route("/admin/ai-providers/available", post(ai::available_models))
        .route("/admin/ai-providers/test", post(ai::test_provider))
        .route(
            "/admin/ai-providers/{id}",
            axum::routing::put(ai::update_provider).delete(ai::delete_provider),
        )
        .route("/admin/oidc-providers/test", post(test_provider))
        .route(
            "/admin/oidc-providers/{id}",
            axum::routing::put(update_provider).delete(delete_provider),
        )
        .route("/entities", post(create).get(list))
        .route(
            "/entities/batch",
            post(write_batch).layer(DefaultBodyLimit::max(batch::MAX_BODY)),
        )
        .route("/entities/export", get(export))
        .route("/entities/delete-all", post(delete_all))
        .route("/entities/{id}", get(read).put(update).delete(delete))
        .route("/entities/{id}/restore", post(restore))
        .route("/entities/{id}/revert", post(revert))
        .route("/entities/{id}/history", get(history))
        .route("/entities/{id}/revisions/{rev}", get(revision))
        .route("/entities/{id}/diff", get(diff))
        .route("/entities/{id}/links", get(links))
        .route("/entities/{id}/report", get(report::read).post(report::run))
        .route("/entities/{id}/report/items", get(report::items))
        .route("/supertypes", get(supertypes))
        .route("/recent-changes", get(recent_changes))
        .route("/search", get(search))
        .route("/search/complete", get(complete))
        .route("/validate", post(validate))
        .route("/sparql", get(sparql_get).post(sparql_post))
        .route("/sparql/prefixes", get(sparql_prefixes))
        .route("/sparql/model", get(sparql_model))
        .route("/labels", get(labels))
        .route("/ai/providers", get(ai::providers))
        .route("/ai/providers/{id}/models", get(ai::provider_models))
        .route(
            "/ai/keys",
            get(ai::list_keys).put(ai::put_key).delete(ai::delete_key),
        )
        .route("/ai/keys/test", post(ai::test_key))
        .route("/ai/sparql", post(ai::sparql))
        .route("/ai/chat", post(ai::chat))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Request helpers
// ---------------------------------------------------------------------------

/// Write body: envelope fields (`id`, `base_rev`, `comment`) plus the entity
/// document. A document as read (`GET`) or as written (`POST`/`PUT` response)
/// can be sent back unchanged: `rev` counts as `base_rev`, and fields the
/// server adds to responses are ignored ([`RESPONSE_ONLY`]). Parsed by hand because `#[serde(flatten)]` would silently disable
/// `deny_unknown_fields` on `EntityDoc`, letting typos like `"lables"` through.
struct WriteRequest {
    /// Optional; must match the path on `PUT`.
    id: Option<EntityId>,
    /// Required on `PUT` (optimistic locking).
    base_rev: Option<u64>,
    comment: Option<String>,
    doc: EntityDoc,
}

pub(crate) fn parse_json<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(body)
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))
}

/// Fields the server adds to responses; ignored in a request body, so that a
/// response can be sent back as it is.
const RESPONSE_ONLY: [&str; 3] = ["referenced_labels", "created_properties", "warnings"];

/// Attempts of a write that lost a race for a new property key. Each retry
/// finds the key that the other write created.
pub(crate) const KEY_CONFLICT_ATTEMPTS: usize = 5;

/// The fields of a write body that are not part of the document.
pub(crate) struct Envelope {
    pub id: Option<String>,
    pub base_rev: Option<u64>,
    pub comment: Option<String>,
}

/// Takes the envelope out of a write body and drops [`RESPONSE_ONLY`]
/// fields; the document remains.
pub(crate) fn take_envelope(
    obj: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<Envelope, ApiError> {
    fn take<T: for<'de> Deserialize<'de>>(
        obj: &mut serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> Result<Option<T>, ApiError> {
        match obj.remove(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(v) => serde_json::from_value(v)
                .map(Some)
                .map_err(|e| ApiError::BadRequest(format!("invalid request body: `{key}`: {e}"))),
        }
    }
    let id: Option<String> = take(obj, "id")?;
    let base_rev: Option<u64> = take(obj, "base_rev")?;
    let rev: Option<u64> = take(obj, "rev")?;
    let base_rev = match (base_rev, rev) {
        (Some(b), Some(r)) if b != r => {
            return Err(ApiError::violation(
                "base_rev",
                "rev_mismatch",
                format!("`rev` ({r}) and `base_rev` ({b}) differ; send one of them"),
            ));
        }
        (b, r) => b.or(r),
    };
    for field in RESPONSE_ONLY {
        obj.remove(field);
    }
    let comment = take(obj, "comment")?;
    Ok(Envelope {
        id,
        base_rev,
        comment,
    })
}

/// `on_unknown`, unless the installation does not create properties.
pub(crate) fn allowed(state: &AppState, on_unknown: OnUnknown) -> OnUnknown {
    if state.create_properties {
        on_unknown
    } else {
        OnUnknown::Reject
    }
}

/// Parses a write body and resolves property keys to IDs. The returned
/// [`ResolvedKeys`] put the client's names back into error paths and list the
/// properties to create.
async fn parse_write(
    state: &AppState,
    body: &Bytes,
    on_unknown: OnUnknown,
) -> Result<(WriteRequest, ResolvedKeys), ApiError> {
    let mut obj: serde_json::Map<String, serde_json::Value> = parse_json(body)?;
    let Envelope {
        id,
        base_rev,
        comment,
    } = take_envelope(&mut obj)?;
    let id = id
        .map(|id| id.parse())
        .transpose()
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: `id`: {e}")))?;
    let on_unknown = allowed(state, on_unknown);
    let resolved = keys::resolve(&state.pool, &state.catalog, &mut obj, on_unknown).await?;
    let doc = serde_json::from_value(serde_json::Value::Object(obj))
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    Ok((
        WriteRequest {
            id,
            base_rev,
            comment,
            doc,
        },
        resolved,
    ))
}

/// The language of labels made from keys: the first fallback language the
/// installation accepts.
pub(crate) fn key_label_lang(validation: &ValidationConfig, fallback: &[LangTag]) -> LangTag {
    let accepted = &validation.languages;
    fallback
        .iter()
        .find(|l| accepted.is_empty() || accepted.contains(l))
        .or_else(|| accepted.iter().next())
        .cloned()
        .unwrap_or_else(|| "en".parse().expect("valid language tag"))
}

pub(crate) fn parse_id(s: &str) -> Result<EntityId, ApiError> {
    s.parse().map_err(|_| ApiError::NotFound(s.to_owned()))
}

pub(crate) fn require_actor(state: &AppState, headers: &HeaderMap) -> Result<Actor, ApiError> {
    match state.auth.authenticate(headers) {
        Ok(Some(actor)) => Ok(actor),
        Ok(None) => Err(ApiError::Unauthorized),
        Err(AuthError::Invalid) => Err(ApiError::InvalidCredentials),
        Err(AuthError::Pending) => Err(ApiError::MembershipPending),
        Err(AuthError::Suspended) => Err(ApiError::MemberSuspended),
    }
}

fn parse_langs(s: &Option<String>) -> Result<Option<Vec<LangTag>>, ApiError> {
    s.as_deref()
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| {
                    t.parse()
                        .map_err(|e: olobase_core::ParseError| ApiError::BadRequest(e.to_string()))
                })
                .collect()
        })
        .transpose()
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Database and QLever reachability plus the sync lag (`change_log` rows
/// not yet in QLever). Only the database decides the status code: QLever is
/// a derived index and the API works without it.
#[derive(Deserialize)]
struct LoginInput {
    username: String,
    password: String,
}

/// `POST /auth/login`: the admin's user name and password → a session token
/// for `Authorization: Bearer` (API reference: authentication).
async fn login(
    State(state): State<Arc<AppState>>,
    addr: Peer,
    headers: HeaderMap,
    Json(input): Json<LoginInput>,
) -> Result<Response, ApiError> {
    let admin = state.admin.clone().ok_or(ApiError::LoginDisabled)?;
    let hash = check_password(&state, addr, &headers, input.username, input.password)
        .await?
        .ok_or(ApiError::InvalidCredentials)?;
    Ok(session(admin.issue(&hash)))
}

/// The address of the connection, when the server knows it.
type Peer = Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>;

/// Checks the admin's password within the login limits; the password hash if
/// it is right.
async fn check_password(
    state: &AppState,
    addr: Peer,
    headers: &HeaderMap,
    username: String,
    password: String,
) -> Result<Option<String>, ApiError> {
    let admin = state.admin.clone().ok_or(ApiError::LoginDisabled)?;
    // Without connection info (tests, unusual setups) all clients share one slot.
    let peer = addr.map_or(std::net::IpAddr::from([0, 0, 0, 0]), |a| a.0.0.ip());
    // Behind a reverse proxy every connection comes from the proxy.
    let ip = crate::proxy::client_ip(peer, headers, &state.trusted_proxies);
    state
        .login_throttle
        .attempt(ip)
        .map_err(ApiError::TooManyAttempts)?;
    let hash = tokio::task::spawn_blocking(move || admin.check_password(&username, &password))
        .await
        .unwrap_or(None);
    if hash.is_some() {
        state.login_throttle.succeeded(ip);
    } else {
        state.login_throttle.failed(ip);
        tracing::warn!(%ip, "wrong admin password");
    }
    Ok(hash)
}

/// An admin session as the API returns it.
fn session((token, expires): (String, u64)) -> Response {
    let expires_at = chrono::DateTime::from_timestamp(expires as i64, 0).map(|t| t.to_rfc3339());
    Json(json!({ "token": token, "expires_at": expires_at, "username": crate::auth::ADMIN_USER }))
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordInput {
    current_password: String,
    new_password: String,
}

/// `PUT /auth/password`: a new password for the built-in admin, who must be
/// signed in and know the current one. Ends every admin session; the answer
/// is a new one.
async fn change_password(
    State(state): State<Arc<AppState>>,
    addr: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    if actor.id != crate::auth::ADMIN_USER {
        return Err(ApiError::NoPassword);
    }
    let admin = state.admin.clone().ok_or(ApiError::LoginDisabled)?;
    let input: PasswordInput = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    let min = crate::auth::MIN_PASSWORD;
    if input.new_password.chars().count() < min {
        return Err(ApiError::violation(
            "new_password",
            "invalid_value",
            format!("the password must be at least {min} characters"),
        ));
    }
    check_password(&state, addr, &headers, actor.id, input.current_password)
        .await?
        .ok_or(ApiError::WrongPassword)?;
    let hash = tokio::task::spawn_blocking(move || crate::auth::hash_password(&input.new_password))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
        .map_err(|e| ApiError::Unavailable(format!("the password could not be hashed: {e}")))?;
    admin.change_password(&state.pool, &hash).await?;
    tracing::info!("admin password changed");
    Ok(session(admin.issue(&hash)))
}

/// `GET /auth/whoami`: who the credentials belong to; 401 without valid ones.
async fn whoami(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let admin = is_admin(&state, &actor);
    Ok(Json(json!({ "id": actor.id, "name": actor.name, "admin": admin })).into_response())
}

/// The built-in admin, or an error: managing sign-in providers is theirs
/// alone, since whoever adds a provider decides who can write.
pub(crate) fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<Actor, ApiError> {
    let actor = require_actor(state, headers)?;
    if is_admin(state, &actor) {
        Ok(actor)
    } else {
        Err(ApiError::AdminOnly)
    }
}

/// The built-in admin, or a member with the admin role.
fn is_admin(state: &AppState, actor: &Actor) -> bool {
    actor.id == crate::auth::ADMIN_USER || state.oidc.members.is_admin(&actor.id)
}

/// `GET /auth/config`: how to sign in here, for clients such as the panel.
/// Public: only what a sign-in page shows.
async fn auth_config(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let rows: Vec<crate::oidc::Provider> =
        sqlx::query_as("SELECT * FROM oidc_provider WHERE enabled ORDER BY name")
            .fetch_all(&state.pool)
            .await?;
    let oidc: Vec<_> = rows
        .iter()
        // Offering a sign-in that can only fail helps nobody.
        .filter(|p| state.can_sign_in(p))
        .map(|p| {
            json!({ "id": p.id, "name": p.name, "kind": p.kind, "flow": p.flow,
                    "issuer": p.issuer, "client_id": p.client_id, "scopes": p.scopes })
        })
        .collect();
    Ok(Json(json!({ "password_login": state.admin.is_some(), "oidc": oidc })).into_response())
}

/// `GET /admin/oidc-providers`: every provider, with the state of its keys
/// (`null` for disabled ones).
async fn list_providers(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let rows: Vec<crate::oidc::Provider> =
        sqlx::query_as("SELECT * FROM oidc_provider ORDER BY name")
            .fetch_all(&state.pool)
            .await?;
    let status = state.oidc.status();
    let list: Vec<_> = rows
        .into_iter()
        .map(|p| {
            let keys = p.enabled.then(|| status.get(&p.issuer).cloned()).flatten();
            let has_secret = state.client_secret(&p).is_some();
            let mut v = json!(p);
            v["keys"] = json!(keys);
            v["has_secret"] = json!(has_secret);
            v
        })
        .collect();
    Ok(Json(json!({
        "providers": list,
        // To register at providers that sign in through the server.
        "callback_url": callback_url(&state, &headers),
        "server_sign_in": state.sessions.is_some(),
        "secrets": state.secret_box.is_some(),
    }))
    .into_response())
}

/// What a save does with the stored client secret.
enum SecretChange {
    Keep,
    Set(Vec<u8>),
    Clear,
}

/// Checks a provider before it is saved: its settings, and that its
/// discovery document and keys can be fetched (enabled OpenID Connect
/// providers only).
async fn checked_provider(
    state: &AppState,
    id: uuid::Uuid,
    body: &Bytes,
    insert: bool,
) -> Result<(crate::oidc::Provider, SecretChange), ApiError> {
    let mut input: crate::oidc::ProviderInput = serde_json::from_slice(body)
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    let secret = input.client_secret.take().map(|s| s.trim().to_owned());
    let invalid = |errors: Vec<(&'static str, String)>| {
        ApiError::Validation(
            errors
                .into_iter()
                .map(|(field, message)| ValidationError {
                    path: field.into(),
                    statement_id: None,
                    code: "invalid_value",
                    message,
                    params: Default::default(),
                })
                .collect(),
        )
    };
    let p = input.into_provider(id).map_err(invalid)?;
    let change = match secret.as_deref() {
        None => SecretChange::Keep,
        Some("") => SecretChange::Clear,
        Some(plain) => match &state.secret_box {
            Some(b) => SecretChange::Set(b.seal(plain, id.as_bytes())),
            None => {
                return Err(invalid(vec![(
                    "client_secret",
                    "the server cannot store client secrets: set OLOBASE_SECRET_KEY".into(),
                )]));
            }
        },
    };
    if p.server_flow() && state.sessions.is_none() {
        return Err(invalid(vec![(
            "flow",
            "signing in through the server needs OLOBASE_SESSION_SECRET".into(),
        )]));
    }
    if p.is_github() {
        let has = match &change {
            SecretChange::Set(_) => true,
            SecretChange::Clear => false,
            SecretChange::Keep if insert => false,
            SecretChange::Keep => sqlx::query_scalar::<_, bool>(
                "SELECT client_secret IS NOT NULL FROM oidc_provider WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&state.pool)
            .await?
            .unwrap_or(false),
        };
        if !has {
            return Err(invalid(vec![(
                "client_secret",
                "GitHub needs the OAuth app's client secret".into(),
            )]));
        }
    }
    if p.enabled && !p.is_github() {
        let fetched = state
            .oidc
            .fetch(&p.issuer)
            .await
            .map_err(|e| ApiError::violation("issuer", "provider_unreachable", e))?;
        if fetched.tenants.is_some() && p.id_claim != "sub" {
            let message = crate::oidc::TENANTS_ID_CLAIM.into();
            return Err(invalid(vec![("id_claim", message)]));
        }
    }
    Ok((p, change))
}

/// Stores a provider and tells every server copy.
async fn save_provider(
    state: &AppState,
    p: &crate::oidc::Provider,
    secret: &SecretChange,
    insert: bool,
) -> Result<bool, ApiError> {
    // $12: keep the stored secret; $13: the new one (NULL removes it).
    let sql = if insert {
        "INSERT INTO oidc_provider
           (id, name, issuer, audience, client_id, scopes, id_claim, name_claim, enabled,
            kind, flow, client_secret, signup)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, CASE WHEN $12 THEN NULL ELSE $13 END, $14)"
    } else {
        "UPDATE oidc_provider SET name = $2, issuer = $3, audience = $4, client_id = $5,
           scopes = $6, id_claim = $7, name_claim = $8, enabled = $9, kind = $10, flow = $11,
           client_secret = CASE WHEN $12 THEN client_secret ELSE $13 END, signup = $14,
           updated_at = now()
         WHERE id = $1"
    };
    let (keep, new_secret) = match secret {
        SecretChange::Keep => (true, None),
        SecretChange::Set(b) => (false, Some(b.clone())),
        SecretChange::Clear => (false, None),
    };
    let mut tx = state.pool.begin().await?;
    let done = sqlx::query(sql)
        .bind(p.id)
        .bind(&p.name)
        .bind(&p.issuer)
        .bind(&p.audience)
        .bind(&p.client_id)
        .bind(&p.scopes)
        .bind(&p.id_claim)
        .bind(&p.name_claim)
        .bind(p.enabled)
        .bind(&p.kind)
        .bind(&p.flow)
        .bind(keep)
        .bind(new_secret)
        .bind(&p.signup)
        .execute(&mut *tx)
        .await;
    let done = match done {
        Ok(r) => r.rows_affected() > 0,
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(ApiError::violation(
                "issuer",
                "duplicate_issuer",
                "another provider has this issuer",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    notify_oidc(&mut tx).await?;
    tx.commit().await?;
    state.oidc.reload(&state.pool).await?;
    Ok(done)
}

async fn notify_oidc(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<(), ApiError> {
    sqlx::query("SELECT pg_notify($1, '')")
        .bind(crate::oidc::CHANNEL)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// `POST /admin/oidc-providers`.
async fn create_provider(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let (p, secret) = checked_provider(&state, uuid::Uuid::new_v4(), &body, true).await?;
    save_provider(&state, &p, &secret, true).await?;
    Ok((
        StatusCode::CREATED,
        Json(provider_json(&state, p.id).await?),
    )
        .into_response())
}

/// `PUT /admin/oidc-providers/{id}`.
async fn update_provider(
    State(state): State<Arc<AppState>>,
    Path(id): Path<uuid::Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let (p, secret) = checked_provider(&state, id, &body, false).await?;
    if !save_provider(&state, &p, &secret, false).await? {
        return Err(ApiError::NotFound(format!("provider {id}")));
    }
    Ok(Json(provider_json(&state, id).await?).into_response())
}

/// `DELETE /admin/oidc-providers/{id}`: its tokens stop working at once.
async fn delete_provider(
    State(state): State<Arc<AppState>>,
    Path(id): Path<uuid::Uuid>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let mut tx = state.pool.begin().await?;
    let n = sqlx::query("DELETE FROM oidc_provider WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::NotFound(format!("provider {id}")));
    }
    notify_oidc(&mut tx).await?;
    tx.commit().await?;
    state.oidc.reload(&state.pool).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A stored provider as the admin sees it (no secret, only whether there is one).
async fn provider_json(state: &AppState, id: uuid::Uuid) -> Result<serde_json::Value, ApiError> {
    let p: crate::oidc::Provider = sqlx::query_as("SELECT * FROM oidc_provider WHERE id = $1")
        .bind(id)
        .fetch_one(&state.pool)
        .await?;
    let has_secret = state.client_secret(&p).is_some();
    let mut v = json!(p);
    v["has_secret"] = json!(has_secret);
    Ok(v)
}

/// This server as browsers reach it: `OLOBASE_PUBLIC_URL`, else the `Host`
/// header (plain http; set the variable behind an https proxy).
fn public_base(state: &AppState, headers: &HeaderMap) -> String {
    if let Some(u) = &state.public_url {
        return u.clone();
    }
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost");
    format!("http://{host}")
}

fn callback_url(state: &AppState, headers: &HeaderMap) -> String {
    format!("{}/auth/oidc/callback", public_base(state, headers))
}

/// The path of an address, without a slash at the end: `/api` of
/// `https://example.org/api/`, empty for `https://example.org`.
fn url_path(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.find('/')
        .map_or("", |i| rest[i..].trim_end_matches('/'))
}

/// The path browsers see before this server's own paths, behind a proxy that
/// serves it under one (`OLOBASE_PUBLIC_URL`).
fn public_path(state: &AppState) -> &str {
    state.public_url.as_deref().map_or("", url_path)
}

const LOGIN_COOKIE: &str = "olobase_login";
const NO_SESSIONS: &str = "signing in through the server is not set up: it needs \
    OLOBASE_ADMIN_PASSWORD_HASH and OLOBASE_SESSION_SECRET (./setup.sh admin-password)";

#[derive(Deserialize)]
struct StartParams {
    return_to: String,
}

/// `GET /auth/oidc/{id}/start?return_to=…`: sends the browser to the
/// provider. `return_to` must be on an origin in `OLOBASE_CORS_ORIGINS`
/// (the session token is handed to it).
async fn oidc_start(
    State(state): State<Arc<AppState>>,
    Path(id): Path<uuid::Uuid>,
    Query(params): Query<StartParams>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let sessions = state
        .sessions
        .clone()
        .ok_or_else(|| ApiError::Unavailable(NO_SESSIONS.into()))?;
    let return_to = reqwest::Url::parse(&params.return_to)
        .ok()
        .filter(|u| {
            let origin = u.origin().ascii_serialization();
            state.cors_origins.contains(&origin)
        })
        .ok_or_else(|| {
            ApiError::BadRequest(
                "`return_to` must be a page on an origin listed in OLOBASE_CORS_ORIGINS".into(),
            )
        })?;
    let redirect_uri = callback_url(&state, &headers);
    let (url, cookie) = state
        .oidc
        .start(id, &redirect_uri, return_to.as_str(), &sessions)
        .map_err(ApiError::NotFound)?;
    let secure = if redirect_uri.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{LOGIN_COOKIE}={cookie}; Path={}/auth/oidc; HttpOnly; SameSite=Lax; Max-Age=600{secure}",
        public_path(&state)
    );
    Ok((
        StatusCode::FOUND,
        [
            (header::LOCATION, url),
            (header::SET_COOKIE, cookie),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response())
}

#[derive(Deserialize)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// `GET /auth/oidc/callback`: where providers send the browser back. Ends
/// at `return_to` with `#token=…&expires_at=…`, or `#error=…`; a fragment
/// never reaches a server.
async fn oidc_callback(
    State(state): State<Arc<AppState>>,
    Query(params): Query<CallbackParams>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let sessions = state
        .sessions
        .clone()
        .ok_or_else(|| ApiError::Unavailable(NO_SESSIONS.into()))?;
    let login = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().strip_prefix(LOGIN_COOKIE)?.strip_prefix('='))
        .find_map(|c| state.oidc.pending(c, &sessions))
        .ok_or_else(|| {
            ApiError::BadRequest(
                "this sign-in was not started here, took longer than 10 minutes, or was already \
                 used; start it again"
                    .into(),
            )
        })?;
    let result = match (&params.error, &params.code, &params.state) {
        (Some(e), _, _) => Err(params
            .error_description
            .clone()
            .unwrap_or_else(|| format!("the provider refused the sign-in ({e})"))),
        (None, Some(code), Some(st)) => {
            let secret = sqlx::query_scalar::<_, Option<Vec<u8>>>(
                "SELECT client_secret FROM oidc_provider WHERE id = $1",
            )
            .bind(login.provider())
            .fetch_optional(&state.pool)
            .await?
            .flatten();
            let secret = match (secret, &state.secret_box) {
                (None, _) => Ok(None),
                (Some(sealed), Some(b)) => b
                    .open(&sealed, login.provider().as_bytes())
                    .map(Some)
                    .ok_or_else(|| "the client secret cannot be read: OLOBASE_SECRET_KEY changed? Enter it again".to_owned()),
                (Some(_), None) => Err("OLOBASE_SECRET_KEY is not set".to_owned()),
            };
            match secret {
                Ok(secret) => state.oidc.finish(&login, st, code, secret).await,
                Err(e) => Err(e),
            }
        }
        _ => Err("the provider sent neither a code nor an error".into()),
    };
    // Only active members get a session; others learn why.
    let result = match result {
        Ok(signed) => {
            let status = state
                .oidc
                .members
                .sign_in(crate::members::SignIn {
                    identity: &signed.actor.id,
                    name: &signed.actor.name,
                    email: signed.email.as_deref(),
                    provider: signed.provider,
                    signup: &signed.signup,
                })
                .await?;
            match status.as_str() {
                "active" => Ok(signed),
                "pending" => Err(format!(
                    "Welcome, {}. Your membership is waiting for an admin's approval; \
                     you can sign in to edit once it is approved.",
                    signed.actor.name
                )),
                _ => Err("Your membership is suspended. Ask an admin.".into()),
            }
        }
        Err(e) => Err(e),
    };
    let fragment = match result {
        Ok(signed) => {
            let (token, expires) = sessions.issue(&signed.subject);
            tracing::info!(actor = %signed.actor.id, "signed in through a provider");
            // `Z`, not `+00:00`: a `+` in a fragment may come back as a space.
            let expires_at = chrono::DateTime::from_timestamp(expires as i64, 0)
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                .unwrap_or_default();
            format!("token={}&expires_at={}", pct(&token), pct(&expires_at))
        }
        Err(e) => {
            tracing::warn!(error = %e, "sign-in through a provider ended without a session");
            format!("error={}", pct(&e))
        }
    };
    let target = format!(
        "{}#{fragment}",
        login.r.split('#').next().unwrap_or(&login.r)
    );
    let clear = format!(
        "{LOGIN_COOKIE}=; Path={}/auth/oidc; HttpOnly; SameSite=Lax; Max-Age=0",
        public_path(&state)
    );
    Ok((
        StatusCode::FOUND,
        [
            (header::LOCATION, target),
            (header::SET_COOKIE, clear),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response())
}

/// Percent-encodes everything but unreserved characters (RFC 3986).
fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Deserialize)]
struct MemberParams {
    status: Option<String>,
}

/// `GET /admin/members?status=pending`: the members, most recent first.
async fn list_members(
    State(state): State<Arc<AppState>>,
    Query(params): Query<MemberParams>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let rows: Vec<crate::members::Member> = sqlx::query_as(
        "SELECT * FROM member WHERE $1::text IS NULL OR status = $1 ORDER BY created_at DESC",
    )
    .bind(params.status)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(json!({ "members": rows })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberChange {
    status: Option<String>,
    role: Option<String>,
}

/// `PUT /admin/members/{id}` `{ status?, role? }`: approve, suspend, make admin.
async fn update_member(
    State(state): State<Arc<AppState>>,
    Path(id): Path<uuid::Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let me = require_admin(&state, &headers)?;
    let change: MemberChange = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    if let Some(s) = &change.status
        && !matches!(s.as_str(), "active" | "pending" | "disabled")
    {
        return Err(ApiError::violation(
            "status",
            "invalid_value",
            "`status` must be `active`, `pending` or `disabled`",
        ));
    }
    if let Some(r) = &change.role
        && !matches!(r.as_str(), "editor" | "admin")
    {
        return Err(ApiError::violation(
            "role",
            "invalid_value",
            "`role` must be `editor` or `admin`",
        ));
    }
    let mut tx = state.pool.begin().await?;
    let row: Option<crate::members::Member> = sqlx::query_as(
        "UPDATE member SET status = COALESCE($2, status), role = COALESCE($3, role)
         WHERE id = $1 RETURNING *",
    )
    .bind(id)
    .bind(&change.status)
    .bind(&change.role)
    .fetch_optional(&mut *tx)
    .await?;
    let row = row.ok_or_else(|| ApiError::NotFound(format!("member {id}")))?;
    notify(&mut tx, crate::members::CHANNEL).await?;
    tx.commit().await?;
    state.oidc.members.reload().await?;
    tracing::info!(by = %me.id, member = %row.identity, status = %row.status, role = %row.role, "member changed");
    Ok(Json(json!(row)).into_response())
}

/// `DELETE /admin/members/{id}`: forgets a member. Their revisions stay;
/// signing in again makes them a new member (pending under `approval`).
async fn delete_member(
    State(state): State<Arc<AppState>>,
    Path(id): Path<uuid::Uuid>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let mut tx = state.pool.begin().await?;
    let identity: String =
        sqlx::query_scalar("DELETE FROM member WHERE id = $1 RETURNING identity")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("member {id}")))?;
    ai::forget_keys(&mut tx, &identity).await?;
    preferences::forget(&mut tx, &identity).await?;
    notify(&mut tx, crate::members::CHANNEL).await?;
    tx.commit().await?;
    state.oidc.members.reload().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn notify(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    channel: &str,
) -> Result<(), ApiError> {
    sqlx::query("SELECT pg_notify($1, '')")
        .bind(channel)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewApiToken {
    name: String,
    /// RFC 3339; absent or null: never.
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// `GET /admin/api-tokens`: the keys, never the keys themselves.
async fn list_api_tokens(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let rows: Vec<crate::api_tokens::ApiToken> = sqlx::query_as(
        "SELECT id, name, prefix, expires_at, last_used_at, created_at FROM api_token ORDER BY name",
    )
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(json!({ "tokens": rows })).into_response())
}

/// `POST /admin/api-tokens` `{ name, expires_at? }`: a new key, shown once.
async fn create_api_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let input: NewApiToken = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    let name = input.name.trim().to_owned();
    if !crate::api_tokens::valid_name(&name) {
        return Err(ApiError::violation(
            "name",
            "invalid_value",
            "a name of letters, digits, `-`, `_` or `.`, at most 64 characters",
        ));
    }
    if input.expires_at.is_some_and(|t| t <= chrono::Utc::now()) {
        return Err(ApiError::violation(
            "expires_at",
            "invalid_value",
            "the expiry must be in the future",
        ));
    }
    let (token, _) = crate::auth::new_static_token();
    let id = uuid::Uuid::new_v4();
    let prefix: String = token.chars().take(12).collect();
    let mut tx = state.pool.begin().await?;
    let row = sqlx::query_as::<_, crate::api_tokens::ApiToken>(
        "INSERT INTO api_token (id, name, digest, prefix, expires_at) VALUES ($1, $2, $3, $4, $5)
         RETURNING id, name, prefix, expires_at, last_used_at, created_at",
    )
    .bind(id)
    .bind(&name)
    .bind(crate::api_tokens::digest(&token).as_slice())
    .bind(&prefix)
    .bind(input.expires_at)
    .fetch_one(&mut *tx)
    .await;
    let row = match row {
        Ok(r) => r,
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(ApiError::violation(
                "name",
                "duplicate_name",
                "another API key has this name",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    sqlx::query("SELECT pg_notify($1, '')")
        .bind(crate::api_tokens::CHANNEL)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    state.api_tokens.reload().await?;
    let mut v = json!(row);
    v["token"] = json!(token);
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

/// `DELETE /admin/api-tokens/{id}`: the key stops working at once.
async fn delete_api_token(
    State(state): State<Arc<AppState>>,
    Path(id): Path<uuid::Uuid>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let mut tx = state.pool.begin().await?;
    let name: String = sqlx::query_scalar("DELETE FROM api_token WHERE id = $1 RETURNING name")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("API key {id}")))?;
    // Another key of this name would otherwise inherit them.
    let actor = format!("token:{name}");
    ai::forget_keys(&mut tx, &actor).await?;
    preferences::forget(&mut tx, &actor).await?;
    sqlx::query("SELECT pg_notify($1, '')")
        .bind(crate::api_tokens::CHANNEL)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    state.api_tokens.reload().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /admin/oidc-providers/test` `{ "issuer" }`: can the provider's
/// discovery document and keys be fetched? Saves nothing.
async fn test_provider(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let issuer = body["issuer"]
        .as_str()
        .ok_or_else(|| ApiError::BadRequest("expected `{ \"issuer\": … }`".into()))?
        .trim();
    crate::oidc::check_issuer(issuer).map_err(ApiError::BadRequest)?;
    Ok(Json(match state.oidc.fetch(issuer).await {
        Ok(f) => json!({ "ok": true, "keys": f.keys.keys.len() }),
        Err(e) => json!({ "ok": false, "error": e }),
    })
    .into_response())
}

/// The OpenAPI document of this API (checked against the routes by a test).
pub const OPENAPI: &str = include_str!("../openapi.json");

async fn openapi() -> Response {
    ([(header::CONTENT_TYPE, "application/json")], OPENAPI).into_response()
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    let db = sqlx::query("SELECT 1").execute(&state.pool).await.is_ok();
    let lag = if db {
        crate::sync::lag(&state.pool).await.ok().flatten()
    } else {
        None
    };
    let qlever = match &state.qlever {
        Some(q) => json!(q.ping().await),
        None => json!(null),
    };
    let (engine, consumer) = &state.search_engine;
    let search_lag = match (db, consumer) {
        (true, Some(c)) => crate::sync::lag_of(&state.pool, c).await.ok().flatten(),
        _ => None,
    };
    let status = if db {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "status": if db { "ok" } else { "degraded" },
            "database": db,
            "qlever": qlever,
            "sync_lag": lag,
            "search": { "engine": engine, "lag": search_lag },
            "login": state.admin.is_some(),
        })),
    )
        .into_response()
}

async fn create(
    State(state): State<Arc<AppState>>,
    Query(params): Query<KeysParam>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let (entity, created, warnings) = write(&state, None, &actor, &body).await?;
    let mut res = (
        StatusCode::CREATED,
        Json(entity_body(&entity, &created, warnings, &state, &params)?),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("{}/entities/{}", public_path(&state), entity.id))
    {
        res.headers_mut().insert(header::LOCATION, v);
    }
    Ok(res)
}

async fn update(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<KeysParam>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let id = parse_id(&id)?;
    let (entity, created, warnings) = write(&state, Some(id), &actor, &body).await?;
    Ok(Json(entity_body(
        &entity, &created, warnings, &state, &params,
    )?))
}

/// Creates an entity (`id` is `None`) or updates one, together with the
/// properties it needs. Returns the entity, the properties created and the
/// schema warnings.
async fn write(
    state: &AppState,
    id: Option<EntityId>,
    actor: &Actor,
    body: &Bytes,
) -> Result<Written, ApiError> {
    let mut attempt = 1;
    let (entity, created, warnings) = loop {
        match try_write(state, id, actor, body).await {
            Err(ApiError::KeyConflict(_)) if attempt < KEY_CONFLICT_ATTEMPTS => attempt += 1,
            result => break result?,
        }
    };
    // A property or schema write changes the cache: reload this replica's
    // catalog now, so the response and the next request see it (other
    // replicas follow through NOTIFY).
    if entity.doc.kind != EntityKind::Item || !created.is_empty() {
        state.catalog.reload(&state.pool).await?;
    }
    Ok((entity, created, warnings))
}

type Written = (Entity, Vec<NewProperty>, Vec<ValidationError>);

async fn try_write(
    state: &AppState,
    id: Option<EntityId>,
    actor: &Actor,
    body: &Bytes,
) -> Result<Written, ApiError> {
    let (req, resolved) = parse_write(state, body, OnUnknown::Create).await?;
    let lang = key_label_lang(&state.validation, &state.fallback);
    let input = WriteInput {
        doc: req.doc,
        comment: req.comment,
        actor,
        new_properties: NewProperties {
            list: &resolved.new,
            lang: &lang,
        },
    };
    let (pool, catalog, validation) = (&state.pool, &state.catalog, &state.validation);
    let result = match id {
        None => {
            if req.id.is_some() || req.base_rev.is_some() {
                return Err(ApiError::violation(
                    "id",
                    "unexpected_field",
                    "id, rev and base_rev are assigned by the server on create",
                ));
            }
            store::create_entity(pool, catalog, validation, input).await
        }
        Some(id) => {
            if req.id.is_some_and(|body_id| body_id != id) {
                return Err(ApiError::violation(
                    "id",
                    "id_mismatch",
                    "the id in the body does not match the URL",
                ));
            }
            store::update_entity(pool, catalog, validation, id, req.base_rev, input).await
        }
    };
    let (entity, warnings) = result.map_err(|e| resolved.written.rewrite(e))?;
    Ok((entity, resolved.new, warnings))
}

/// `DELETE /entities/{id}` and `POST /entities/{id}/restore`.
#[derive(Deserialize)]
struct LifecycleParams {
    base_rev: Option<u64>,
    comment: Option<String>,
    #[serde(default = "yes")]
    keys: bool,
}

/// `DELETE /entities/{id}?base_rev=3&comment=…`: adds a deletion revision.
async fn delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<LifecycleParams>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let id = parse_id(&id)?;
    let rev =
        store::delete_entity(&state.pool, id, params.base_rev, params.comment, &actor).await?;
    if id.kind() != EntityKind::Item {
        state.catalog.reload(&state.pool).await?;
    }
    Ok(Json(json!({ "id": id, "rev": rev, "deleted": true })))
}

#[derive(Deserialize)]
struct BatchParams {
    #[serde(default = "yes")]
    keys: bool,
    /// Check everything, write nothing.
    #[serde(default)]
    dry_run: bool,
}

/// `POST /entities/batch`: creates and updates many entities in one
/// transaction, all or none of them.
async fn write_batch(
    State(state): State<Arc<AppState>>,
    Query(params): Query<BatchParams>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let body = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::TooLarge(format!(
                "the request body is larger than {} MB; split it into several batches",
                batch::MAX_BODY / (1024 * 1024)
            ))
        } else {
            ApiError::BadRequest(e.body_text())
        }
    })?;
    let mut done = batch::write(&state, &actor, &body, params.dry_run).await?;
    if params.keys {
        keys::apply_paths(&mut done.warnings, &state.catalog);
    }
    Ok(Json(serde_json::to_value(done)?))
}

/// Body of `POST /entities/delete-all`.
#[derive(Deserialize)]
struct DeleteAllBody {
    kind: EntityKind,
    /// Must be `"delete all items"` (or properties / schemas), so a stray
    /// request cannot empty the database.
    confirm: String,
    comment: Option<String>,
}

/// `POST /entities/delete-all`: deletes every entity of one kind; each gets
/// a deletion revision and can be restored.
async fn delete_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<DeleteAllBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let plural = match body.kind {
        EntityKind::Item => "items",
        EntityKind::Property => "properties",
        EntityKind::Schema => "schemas",
    };
    let phrase = format!("delete all {plural}");
    if body.confirm != phrase {
        return Err(ApiError::Rejected {
            code: "confirmation_required",
            message: format!("set \"confirm\" to \"{phrase}\""),
        });
    }
    let deleted = store::delete_all(&state.pool, body.kind, body.comment, &actor).await?;
    if body.kind != EntityKind::Item && deleted > 0 {
        state.catalog.reload(&state.pool).await?;
    }
    Ok(Json(json!({ "kind": body.kind, "deleted": deleted })))
}

/// `POST /entities/{id}/restore?base_rev=4&comment=…`: brings a deleted
/// entity back as a new revision.
async fn restore(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<LifecycleParams>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let id = parse_id(&id)?;
    let (entity, warnings) = store::restore_entity(
        &state.pool,
        &state.catalog,
        &state.validation,
        id,
        params.base_rev,
        params.comment,
        &actor,
    )
    .await?;
    if id.kind() != EntityKind::Item {
        state.catalog.reload(&state.pool).await?;
    }
    let keys = KeysParam { keys: params.keys };
    Ok(Json(entity_body(&entity, &[], warnings, &state, &keys)?))
}

/// Body of `POST /entities/{id}/revert`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevertBody {
    /// The revision whose content comes back.
    to_rev: u64,
    base_rev: Option<u64>,
    comment: Option<String>,
}

/// `POST /entities/{id}/revert`: the content of an earlier revision as a new
/// revision.
async fn revert(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<KeysParam>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let id = parse_id(&id)?;
    let body: RevertBody = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    let (entity, warnings) = store::revert_entity(
        &state.pool,
        &state.catalog,
        &state.validation,
        id,
        body.to_rev,
        body.base_rev,
        body.comment,
        &actor,
    )
    .await?;
    if id.kind() != EntityKind::Item {
        state.catalog.reload(&state.pool).await?;
    }
    Ok(Json(entity_body(&entity, &[], warnings, &state, &params)?))
}

#[derive(Deserialize)]
struct ReadParams {
    /// `tr,en`: only these languages' terms.
    languages: Option<String>,
    /// `tr`: one term per kind, chosen along the fallback chain.
    lang: Option<String>,
    /// Add the labels of referenced entities.
    #[serde(default)]
    resolve_labels: bool,
    /// Name properties by their key (`instance_of`); `keys=false` gives IDs.
    #[serde(default = "yes")]
    keys: bool,
    /// Add `warnings`: the item checked against the schemas that apply to it.
    #[serde(default)]
    check: bool,
}

#[derive(Deserialize)]
struct KeysParam {
    #[serde(default = "yes")]
    keys: bool,
}

fn yes() -> bool {
    true
}

/// Serializes a written entity, naming properties by key unless `keys=false`.
/// `created_properties` lists the properties the write created, `warnings`
/// what the schemas expected but did not find, if any.
fn entity_body(
    entity: &Entity,
    created: &[NewProperty],
    warnings: Vec<ValidationError>,
    state: &AppState,
    params: &KeysParam,
) -> Result<serde_json::Value, ApiError> {
    let mut body = serde_json::to_value(entity)?;
    if params.keys {
        keys::apply(&mut body, &state.catalog);
    }
    if !created.is_empty() {
        body["created_properties"] = json!(created);
    }
    add_warnings(&mut body, warnings, state, params.keys);
    Ok(body)
}

/// Adds `warnings` (only if there are any), paths named like the body.
fn add_warnings(
    body: &mut serde_json::Value,
    mut warnings: Vec<ValidationError>,
    state: &AppState,
    keys: bool,
) {
    if warnings.is_empty() {
        return;
    }
    if keys {
        keys::apply_paths(&mut warnings, &state.catalog);
    }
    body["warnings"] = json!(warnings);
}

/// RDF serializations of an entity, by file extension and media type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RdfFormat {
    Turtle,
    NTriples,
    RdfXml,
    JsonLd,
}

impl RdfFormat {
    const ALL: [(RdfFormat, &'static str, &'static str); 4] = [
        (RdfFormat::Turtle, "ttl", "text/turtle"),
        (RdfFormat::NTriples, "nt", "application/n-triples"),
        (RdfFormat::RdfXml, "rdf", "application/rdf+xml"),
        (RdfFormat::JsonLd, "jsonld", "application/ld+json"),
    ];

    fn media_type(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(f, ..)| *f == self)
            .map(|(_, _, m)| *m)
            .unwrap_or_default()
    }

    /// `E1.ttl` → (`E1`, Turtle).
    fn from_path(raw: &str) -> Option<(&str, RdfFormat)> {
        let (id, ext) = raw.rsplit_once('.')?;
        Self::ALL
            .iter()
            .find(|(_, e, _)| *e == ext)
            .map(|(f, ..)| (id, *f))
    }

    /// The first RDF media type in `Accept` with a higher (or equal) quality
    /// than JSON. `None`: JSON (also for `*/*` or no header).
    fn from_accept(headers: &HeaderMap) -> Option<RdfFormat> {
        let accept = headers.get(header::ACCEPT)?.to_str().ok()?;
        let mut best: Option<(RdfFormat, f32)> = None;
        let mut json_q = 0.0f32;
        for part in accept.split(',') {
            let mut fields = part.split(';').map(str::trim);
            let media = fields.next().unwrap_or_default().to_ascii_lowercase();
            let q = fields
                .find_map(|f| f.strip_prefix("q="))
                .and_then(|q| q.parse().ok())
                .unwrap_or(1.0);
            if media == "application/json" {
                json_q = json_q.max(q);
            } else if let Some((f, ..)) = Self::ALL.iter().find(|(_, _, m)| *m == media)
                && q > 0.0
                && best.is_none_or(|(_, bq)| q > bq)
            {
                best = Some((*f, q));
            }
        }
        best.filter(|(_, q)| *q >= json_q).map(|(f, _)| f)
    }
}

/// `GET /entities/{id}`: JSON, or RDF by extension (`.ttl`, `.nt`, `.rdf`,
/// `.jsonld`) or by `Accept`.
async fn read(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
    Query(params): Query<ReadParams>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some((id, format)) = RdfFormat::from_path(&raw) {
        return rdf(&state, parse_id(id)?, format).await;
    }
    if let Some(format) = RdfFormat::from_accept(&headers) {
        return rdf(&state, parse_id(&raw)?, format).await;
    }
    let id = parse_id(&raw)?;
    let mut entity = store::get_entity(&state.pool, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(raw.clone()))?;
    let warnings = if params.check {
        store::stored_warnings(&state.pool, &state.catalog, &entity).await?
    } else {
        Vec::new()
    };

    let lang: Option<LangTag> = parse_langs(&params.lang)?.and_then(|v| v.into_iter().next());
    let chain = match &lang {
        Some(l) => fallback_chain(l, &state.fallback),
        None => state.fallback.clone(),
    };
    if let Some(langs) = parse_langs(&params.languages)? {
        let keep = |l: &LangTag| langs.contains(l);
        entity.doc.labels.retain(|l, _| keep(l));
        entity.doc.descriptions.retain(|l, _| keep(l));
        entity.doc.aliases.retain(|l, _| keep(l));
    }
    if lang.is_some() {
        entity.doc.labels = single(&entity.doc.labels, &chain);
        entity.doc.descriptions = single(&entity.doc.descriptions, &chain);
        entity.doc.aliases = single(&entity.doc.aliases, &chain);
    }

    let mut body = serde_json::to_value(&entity)?;
    if params.resolve_labels {
        let ids: Vec<String> = referenced_ids(&entity.doc)
            .all()
            .iter()
            .map(ToString::to_string)
            .collect();
        body["referenced_labels"] = json!(labels_in(&state, &ids, &chain).await?);
    }
    if params.keys {
        keys::apply(&mut body, &state.catalog);
    }
    add_warnings(&mut body, warnings, &state, params.keys);
    Ok(Json(body).into_response())
}

#[derive(Deserialize)]
struct LabelsParams {
    ids: Option<String>,
    lang: Option<String>,
}

const LABELS_MAX: usize = 500;

/// `GET /labels?ids=E1,P2&lang=de`: one label per entity, for tools that show
/// many IDs at once (query results). Unknown IDs are left out.
async fn labels(
    State(state): State<Arc<AppState>>,
    Query(p): Query<LabelsParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let list = p.ids.unwrap_or_default();
    let mut ids = Vec::new();
    for raw in list.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let id: EntityId = raw
            .parse()
            .map_err(|e| ApiError::BadRequest(format!("`ids`: {e}")))?;
        ids.push(id.to_string());
    }
    ids.sort();
    ids.dedup();
    if ids.len() > LABELS_MAX {
        return Err(ApiError::BadRequest(format!(
            "at most {LABELS_MAX} IDs per request"
        )));
    }
    let chain = lang_chain(&state, &p.lang)?;
    Ok(Json(
        json!({ "labels": labels_in(&state, &ids, &chain).await? }),
    ))
}

/// `GET /sparql/prefixes`: the prefixes every query may use without
/// declaring them.
async fn sparql_prefixes(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let ns = olobase_core::rdf::Namespaces::new(&state.base_iri);
    let mut p: Vec<_> = ns
        .prefixes()
        .into_iter()
        .map(|(prefix, iri)| json!({ "prefix": prefix, "iri": iri }))
        .collect();
    p.sort_by(|a, b| a["prefix"].as_str().cmp(&b["prefix"].as_str()));
    Json(json!({ "prefixes": p }))
}

#[derive(Deserialize)]
struct ModelParams {
    lang: Option<String>,
}

/// `GET /sparql/model`: what a query editor needs to know about the data
/// model: every property (key, datatype, label) and every schema (where it
/// applies, its fields). IDs throughout, no keys in place of IDs.
async fn sparql_model(
    State(state): State<Arc<AppState>>,
    Query(p): Query<ModelParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let chain = lang_chain(&state, &p.lang)?;
    let props = state.catalog.snapshot();
    let schemas = state.catalog.schemas();
    let ids: Vec<String> = props
        .keys()
        .map(|p| p.to_string())
        .chain(schemas.iter().map(|s| s.id.to_string()))
        .collect();
    let labels = labels_in(&state, &ids, &chain).await?;
    let mut properties: Vec<_> = props
        .iter()
        .map(|(id, info)| {
            let id = id.to_string();
            let mut v = json!({ "id": id, "datatype": info.datatype });
            if let Some(k) = &info.key {
                v["key"] = json!(k);
            }
            if let Some(l) = labels.get(&id) {
                v["label"] = l.clone();
            }
            v
        })
        .collect();
    properties.sort_by_key(|v| {
        let id = v["id"].as_str().unwrap_or_default();
        id[1..].parse::<u64>().unwrap_or(u64::MAX)
    });
    let schemas: Vec<_> = schemas
        .iter()
        .map(|s| {
            let id = s.id.to_string();
            let mut v = json!({
                "id": id,
                "applies_to": s.doc.applies_to,
                "fields": s.doc.fields,
            });
            if s.doc.include_subtypes {
                v["include_subtypes"] = json!(true);
            }
            if let Some(k) = &s.doc.key {
                v["key"] = json!(k);
            }
            if let Some(l) = labels.get(&id) {
                v["label"] = l.clone();
            }
            v
        })
        .collect();
    let mut model = json!({ "properties": properties, "schemas": schemas });
    if let Some(p) = state.catalog.subtype_property() {
        model["subtype_property"] = json!(p);
    }
    Ok(Json(model))
}

/// One label per entity, chosen along `chain`: `{ "E5": { "lang", "value" } }`.
pub(crate) async fn labels_in(
    state: &AppState,
    ids: &[String],
    chain: &[LangTag],
) -> Result<BTreeMap<String, serde_json::Value>, ApiError> {
    let labels = store::labels(&state.pool, ids).await?;
    Ok(labels
        .iter()
        .filter_map(|(id, map)| {
            pick(map, chain).map(|(l, v)| (id.clone(), json!({ "lang": l, "value": v })))
        })
        .collect())
}

fn single<V: Clone>(map: &BTreeMap<LangTag, V>, chain: &[LangTag]) -> BTreeMap<LangTag, V> {
    pick(map, chain)
        .map(|(l, v)| (l.clone(), v.clone()))
        .into_iter()
        .collect()
}

async fn rdf(state: &AppState, id: EntityId, format: RdfFormat) -> Result<Response, ApiError> {
    let entity = store::get_entity(&state.pool, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(id.to_string()))?;
    let mut ctx = RdfContext::new(&state.base_iri);
    ctx.equivalent_iris = state
        .catalog
        .snapshot()
        .iter()
        .filter_map(|(p, info)| info.equivalent_iri.clone().map(|t| (*p, t)))
        .collect();
    let triples = entity_triples(&entity, &ctx);
    let body = match format {
        RdfFormat::Turtle => to_turtle(&triples, &ctx.ns),
        RdfFormat::NTriples => to_ntriples(&triples),
        RdfFormat::RdfXml => to_rdfxml(&triples, &ctx.ns),
        RdfFormat::JsonLd => serde_json::to_string_pretty(&to_jsonld(&triples, &ctx.ns))?,
    };
    let content_type = format!("{}; charset=utf-8", format.media_type());
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::VARY, "Accept".to_owned()),
        ],
        body,
    )
        .into_response())
}

async fn history(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let eid = parse_id(&id)?;
    let revisions = store::history(&state.pool, eid).await?;
    if revisions.is_empty() {
        return Err(ApiError::NotFound(id));
    }
    Ok(Json(json!({ "id": id, "revisions": revisions })).into_response())
}

async fn revision(
    State(state): State<Arc<AppState>>,
    Path((id, rev)): Path<(String, u64)>,
    Query(params): Query<KeysParam>,
) -> Result<Response, ApiError> {
    let eid = parse_id(&id)?;
    let (entity, info) = store::revision(&state.pool, eid, rev)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("{id} revision {rev}")))?;
    let mut body = serde_json::to_value(&entity)?;
    if params.keys {
        keys::apply(&mut body, &state.catalog);
    }
    body["revision"] = serde_json::to_value(&info)?;
    Ok(Json(body).into_response())
}

#[derive(Deserialize)]
struct DiffParams {
    /// The revision compared to.
    to: u64,
    /// The revision compared from; defaults to the one before `to`. May be
    /// newer than `to`: then the diff shows what a revert to `to` changes.
    /// `0` compares with nothing, so `to` shows as all additions.
    from: Option<u64>,
    /// `tr`: language of `referenced_labels`.
    lang: Option<String>,
}

/// `GET /entities/{id}/diff?from=&to=`: what changed between two revisions.
/// Property IDs are kept as IDs (paths name them); `referenced_labels` names
/// every property and entity either side mentions.
async fn diff(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<DiffParams>,
) -> Result<Response, ApiError> {
    let eid = parse_id(&id)?;
    let to = params.to;
    let from = params.from.unwrap_or(to.saturating_sub(1));
    let load = |rev: u64| {
        let pool = state.pool.clone();
        async move {
            store::revision(&pool, eid, rev)
                .await?
                .ok_or_else(|| ApiError::NotFound(format!("{eid} revision {rev}")))
        }
    };
    let (after, after_info) = load(to).await?;
    let before = if from == 0 {
        None
    } else {
        Some(load(from).await?)
    };

    let changes = olobase_core::diff(before.as_ref().map(|(e, _)| &e.doc), &after.doc);

    let lang: Option<LangTag> = parse_langs(&params.lang)?.and_then(|v| v.into_iter().next());
    let chain = match &lang {
        Some(l) => fallback_chain(l, &state.fallback),
        None => state.fallback.clone(),
    };
    let mut ids: BTreeSet<String> = referenced_ids(&after.doc)
        .all()
        .iter()
        .map(ToString::to_string)
        .collect();
    if let Some((b, _)) = &before {
        ids.extend(referenced_ids(&b.doc).all().iter().map(ToString::to_string));
    }
    let ids: Vec<String> = ids.into_iter().collect();

    Ok(Json(json!({
        "id": id,
        "from": before.as_ref().map(|(_, info)| info),
        "to": after_info,
        "changes": changes,
        "referenced_labels": labels_in(&state, &ids, &chain).await?,
    }))
    .into_response())
}

async fn links(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let eid = parse_id(&id)?;
    if store::get_entity(&state.pool, eid).await?.is_none() {
        return Err(ApiError::NotFound(id));
    }
    let from = store::incoming_links(&state.pool, eid).await?;
    Ok(Json(json!({ "id": id, "linked_from": from })).into_response())
}

#[derive(Deserialize)]
struct ListParams {
    /// `P5:Q42` or `wikidata_id:Q42`: find by external id instead of listing.
    external: Option<String>,
    /// `item`, `property` or `schema`.
    kind: Option<String>,
    /// Items of this type: `type=E5` (by the type property).
    #[serde(rename = "type")]
    type_id: Option<String>,
    /// Cursor: the `next` of the previous page.
    after: Option<String>,
    limit: Option<i64>,
    /// Language of `label` and `description`, along the fallback chain.
    lang: Option<String>,
    /// `id`, `label`, `description`, `key` or `datatype`.
    sort: Option<String>,
    /// `asc` or `desc`.
    order: Option<String>,
}

/// The order asked for with `sort` and `order`; `None`: by ID.
fn list_sort(params: &ListParams, chain: &[LangTag]) -> Result<Option<store::Sort>, ApiError> {
    let by = match params.sort.as_deref() {
        None => store::SortBy::Id,
        Some(s) => serde_json::from_value(json!(s)).map_err(|_| {
            ApiError::BadRequest(format!(
                "unknown sort `{s}`: expected id, label, description, key or datatype"
            ))
        })?,
    };
    let descending = match params.order.as_deref() {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(o) => {
            return Err(ApiError::BadRequest(format!(
                "unknown order `{o}`: expected asc or desc"
            )));
        }
    };
    Ok(
        (by != store::SortBy::Id || descending).then(|| store::Sort {
            by,
            descending,
            chain: chain.to_vec(),
        }),
    )
}

const LIST_LIMIT: i64 = 50;
const LIST_MAX: i64 = 500;

/// The filters `GET /entities` and the export share. `None`: nothing can
/// match (a type is asked for, but there is no type property yet).
fn list_query(
    state: &AppState,
    kind: &Option<String>,
    type_id: &Option<String>,
    after: &Option<String>,
    limit: i64,
) -> Result<Option<store::ListQuery>, ApiError> {
    let bad = |e: olobase_core::ParseError| ApiError::BadRequest(e.to_string());
    let kind = parse_kind(kind.as_deref())?;
    let after = after
        .as_deref()
        .map(|a| a.parse::<EntityId>().map_err(bad))
        .transpose()?;
    let type_filter = match type_id.as_deref() {
        None => None,
        Some(t) => {
            let item = t.parse().map_err(bad)?;
            match state.catalog.type_property() {
                Some(p) => Some((p, item)),
                None => return Ok(None),
            }
        }
    };
    Ok(Some(store::ListQuery {
        kind,
        type_filter,
        after,
        limit,
    }))
}

#[derive(Deserialize)]
struct ExportParams {
    kind: Option<String>,
    #[serde(rename = "type")]
    type_id: Option<String>,
    /// Go on after this entity (the last one of an interrupted export).
    after: Option<String>,
    #[serde(default = "yes")]
    keys: bool,
}

/// Entities read at once by the export.
const EXPORT_PAGE: i64 = 500;

/// `GET /entities/export`: whole entities as NDJSON, one per line, in the
/// order of the list.
///
/// Read and sent page by page, as fast as the client takes it: memory stays
/// the same however many there are. Each page is a query of its own, so a
/// slow client holds no database connection or snapshot; entities written
/// meanwhile appear in the old or the new version.
async fn export(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ExportParams>,
) -> Result<Response, ApiError> {
    let ExportParams {
        kind,
        type_id,
        after,
        keys,
    } = params;
    let query = list_query(&state, &kind, &type_id, &after, EXPORT_PAGE)?;
    // The first page before the status line: an error there is still a 500.
    let first = match &query {
        Some(q) => store::entity_page(&state.pool, q).await?,
        None => Vec::new(),
    };
    let start = query.map(|q| (q, Some(first)));
    let pages = futures_util::stream::try_unfold(start, move |next| {
        let state = state.clone();
        async move {
            let Some((mut query, loaded)) = next else {
                return Ok(None);
            };
            let page = match loaded {
                Some(page) => page,
                None => store::entity_page(&state.pool, &query).await?,
            };
            let Some(last) = page.last() else {
                return Ok(None);
            };
            query.after = Some(last.id);
            let mut lines = Vec::new();
            for entity in &page {
                let mut body = serde_json::to_value(entity)?;
                if keys {
                    keys::apply(&mut body, &state.catalog);
                }
                serde_json::to_writer(&mut lines, &body)?;
                lines.push(b'\n');
            }
            let more = page.len() as i64 == EXPORT_PAGE;
            Ok(Some((Bytes::from(lines), more.then_some((query, None)))))
        }
    });
    let pages = futures_util::TryStreamExt::inspect_err(pages, |e: &ApiError| {
        // The status is sent already: the connection is cut, so the client
        // notices that the export is not complete.
        tracing::error!(error = ?e, "export interrupted");
    });
    Ok((
        [(header::CONTENT_TYPE, "application/x-ndjson")],
        Body::from_stream(pages),
    )
        .into_response())
}

/// `GET /entities`: lists entities (not deleted) in kind and ID order or
/// sorted (`sort`, `order`), one
/// label and description each; `?external=` finds by external id.
async fn list(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ListParams>,
) -> Result<Response, ApiError> {
    if let Some(external) = &params.external {
        return find_external(&state, external).await;
    }
    let limit = parse_limit(params.limit)?;
    let chain = lang_chain(&state, &params.lang)?;
    let sort = list_sort(&params, &chain)?;
    let Some(query) = list_query(&state, &params.kind, &params.type_id, &params.after, limit)?
    else {
        return Ok(Json(json!({ "entities": [], "next": null })).into_response());
    };
    let rows = store::list_entities(&state.pool, &query, sort.as_ref()).await?;

    let term = |map: &BTreeMap<LangTag, String>| {
        pick(map, &chain).map(|(l, v)| json!({ "lang": l, "value": v }))
    };
    let next = (rows.len() as i64 == limit)
        .then(|| rows.last().map(|r| r.id.to_string()))
        .flatten();
    let entities: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let mut e = json!({ "id": r.id, "kind": r.kind, "rev": r.rev });
            if let Some(k) = &r.key {
                e["key"] = json!(k);
            }
            if let Some(d) = r.datatype {
                e["datatype"] = json!(d);
            }
            if let Some(l) = term(&r.labels) {
                e["label"] = l;
            }
            if let Some(d) = term(&r.descriptions) {
                e["description"] = d;
            }
            e
        })
        .collect();
    Ok(Json(json!({ "entities": entities, "next": next })).into_response())
}

#[derive(Deserialize)]
struct ChangesParams {
    kind: Option<String>,
    /// Cursor: the `next` of the previous page.
    before: Option<i64>,
    limit: Option<i64>,
    lang: Option<String>,
}

/// `GET /recent-changes`: the newest revisions of all entities first.
async fn recent_changes(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ChangesParams>,
) -> Result<Response, ApiError> {
    let kind = parse_kind(params.kind.as_deref())?;
    let limit = parse_limit(params.limit)?;
    let changes = store::recent_changes(&state.pool, kind, params.before, limit).await?;
    let chain = lang_chain(&state, &params.lang)?;
    let next = (changes.len() as i64 == limit)
        .then(|| changes.last().map(|c| c.seq))
        .flatten();
    let entries: Vec<serde_json::Value> = changes
        .iter()
        .map(|c| {
            let mut e = json!({
                "seq": c.seq, "id": c.id, "kind": c.id.kind(), "rev": c.rev, "action": c.action,
                "author": c.info.author, "created_at": c.info.created_at,
            });
            if let Some(n) = &c.info.author_name {
                e["author_name"] = json!(n);
            }
            if let Some(m) = &c.info.comment {
                e["comment"] = json!(m);
            }
            if let Some((l, v)) = pick(&c.labels, &chain) {
                e["label"] = json!({ "lang": l, "value": v });
            }
            e
        })
        .collect();
    Ok(Json(json!({ "changes": entries, "next": next })).into_response())
}

fn parse_kind(kind: Option<&str>) -> Result<Option<EntityKind>, ApiError> {
    kind.map(|k| {
        serde_json::from_value::<EntityKind>(json!(k)).map_err(|_| {
            ApiError::BadRequest(format!(
                "unknown kind `{k}`: expected item, property or schema"
            ))
        })
    })
    .transpose()
}

fn parse_limit(limit: Option<i64>) -> Result<i64, ApiError> {
    let limit = limit.unwrap_or(LIST_LIMIT);
    if (1..=LIST_MAX).contains(&limit) {
        Ok(limit)
    } else {
        Err(ApiError::BadRequest(format!(
            "`limit` must be 1 to {LIST_MAX}"
        )))
    }
}

/// `?lang=` along the fallback chain, or the installation's chain.
pub(crate) fn lang_chain(
    state: &AppState,
    lang: &Option<String>,
) -> Result<Vec<LangTag>, ApiError> {
    let lang: Option<LangTag> = parse_langs(lang)?.and_then(|v| v.into_iter().next());
    Ok(match &lang {
        Some(l) => fallback_chain(l, &state.fallback),
        None => state.fallback.clone(),
    })
}

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    kind: Option<String>,
    /// `E4,E5`: only items of these types (by the type property).
    #[serde(rename = "type")]
    type_ids: Option<String>,
    /// With `type`: also items of their subtypes.
    #[serde(default)]
    subtypes: bool,
    lang: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    /// `kind,type`: counts of all matches by these fields.
    facets: Option<String>,
}

const SEARCH_LIMIT: i64 = 20;
const SEARCH_MAX: i64 = 100;
const COMPLETE_LIMIT: i64 = 10;
const COMPLETE_MAX: i64 = 50;

/// The required `q` parameter.
fn search_text(q: Option<String>) -> Result<String, ApiError> {
    let text = q
        .filter(|q| !q.trim().is_empty())
        .ok_or_else(|| ApiError::BadRequest("expected `?q=` with the text to search".into()))?;
    if text.chars().count() > 250 {
        return Err(ApiError::BadRequest(
            "`q` is longer than 250 characters".into(),
        ));
    }
    Ok(text)
}

/// The `type` parameter: `E4,E5`.
fn item_ids(list: &str, param: &str) -> Result<Vec<String>, ApiError> {
    list.split(',')
        .map(|t| {
            t.trim()
                .parse::<olobase_core::ItemId>()
                .map(|i| i.to_string())
        })
        .collect::<Result<_, _>>()
        .map_err(|e| ApiError::BadRequest(format!("`{param}`: {e}")))
}

#[derive(Deserialize)]
struct SupertypesParams {
    /// `E4,E5`; none: only the property.
    ids: Option<String>,
}

/// `GET /supertypes?ids=E4,E5`: what these types are subtypes of, directly
/// or not, by the subtype property. Types without any are left out.
async fn supertypes(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SupertypesParams>,
) -> Result<Response, ApiError> {
    let list = params.ids.unwrap_or_default();
    let ids = match list.trim() {
        "" => Vec::new(),
        list => item_ids(list, "ids")?,
    };
    if ids.len() > LABELS_MAX {
        return Err(ApiError::BadRequest(format!(
            "at most {LABELS_MAX} IDs per request"
        )));
    }
    let mut out = BTreeMap::new();
    if let (Some(p), false) = (state.catalog.subtype_property(), ids.is_empty()) {
        let types = ids.iter().filter_map(|i| i.parse().ok()).collect();
        out = store::supertypes_of(&state.pool, p, types).await?;
    }
    Ok(Json(json!({
        "property": state.catalog.subtype_key(),
        "type_property": state.catalog.type_key(),
        "supertypes": out,
    }))
    .into_response())
}

#[derive(Deserialize)]
struct CompleteParams {
    q: Option<String>,
    kind: Option<String>,
    #[serde(rename = "type")]
    type_ids: Option<String>,
    lang: Option<String>,
    limit: Option<i64>,
}

/// `GET /search/complete?q=…`: texts that complete the last word of `q`, the
/// most used first. Empty with search engines that cannot do it.
async fn complete(
    State(state): State<Arc<AppState>>,
    Query(params): Query<CompleteParams>,
) -> Result<Response, ApiError> {
    let text = search_text(params.q)?;
    let limit = params.limit.unwrap_or(COMPLETE_LIMIT);
    if !(1..=COMPLETE_MAX).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "`limit` must be 1 to {COMPLETE_MAX}"
        )));
    }
    let ids = params
        .type_ids
        .as_deref()
        .map(|t| item_ids(t, "type"))
        .transpose()?;
    let type_property = state.catalog.type_property().map(|p| p.to_string());
    let query = crate::search::SearchQuery {
        kind: parse_kind(params.kind.as_deref())?,
        langs: lang_chain(&state, &params.lang)?,
        limit,
        offset: 0,
        types: match (ids, &type_property) {
            (None, _) => None,
            (Some(ids), Some(p)) => Some((p.clone(), ids)),
            // No type property yet: nothing has a type.
            (Some(_), None) => return Ok(Json(json!({ "completions": [] })).into_response()),
        },
        exclude: Vec::new(),
        type_property,
        facets: Vec::new(),
        text,
    };
    // What was typed stays as it is, up to the unfinished word.
    let typed = query
        .text
        .trim_end_matches(olobase_core::lang::is_word_char);
    let completions: Vec<_> = state
        .search
        .complete(&query)
        .await?
        .into_iter()
        .map(|c| json!({ "text": format!("{typed}{}", c.word), "word": c.word, "count": c.count }))
        .collect();
    Ok(Json(json!({ "completions": completions })).into_response())
}

/// `GET /search?q=…`: entities by label, alias, ID or key, best first, each
/// with one label and description.
async fn search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchParams>,
) -> Result<Response, ApiError> {
    let text = search_text(params.q)?;
    let limit = params.limit.unwrap_or(SEARCH_LIMIT);
    if !(1..=SEARCH_MAX).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "`limit` must be 1 to {SEARCH_MAX}"
        )));
    }
    let offset = params.offset.unwrap_or(0);
    if offset < 0 {
        return Err(ApiError::BadRequest("`offset` must not be negative".into()));
    }
    let types = match params.type_ids.as_deref() {
        None => None,
        Some(list) => {
            let mut ids = item_ids(list, "type")?;
            if let (true, Some(p)) = (params.subtypes, state.catalog.subtype_property()) {
                ids = store::with_subtypes(&state.pool, p, &ids).await?;
            }
            match state.catalog.type_property() {
                Some(p) => Some((p.to_string(), ids)),
                // No type property yet: nothing has a type.
                None => {
                    return Ok(Json(json!({
                        "results": [], "next_offset": null,
                        "total": { "value": 0, "exact": true },
                    }))
                    .into_response());
                }
            }
        }
    };
    let mut facets = Vec::new();
    for f in params.facets.as_deref().unwrap_or_default().split(',') {
        let f = match f.trim() {
            "" => continue,
            "kind" => crate::search::Facet::Kind,
            "type" => crate::search::Facet::Type,
            other => {
                return Err(ApiError::BadRequest(format!(
                    "`facets`: unknown facet `{other}`; expected `kind` and/or `type`"
                )));
            }
        };
        if !facets.contains(&f) {
            facets.push(f);
        }
    }
    let chain = lang_chain(&state, &params.lang)?;
    let query = || -> Result<_, ApiError> {
        Ok(crate::search::SearchQuery {
            text: text.clone(),
            kind: parse_kind(params.kind.as_deref())?,
            langs: chain.clone(),
            limit,
            offset,
            types: types.clone(),
            exclude: Vec::new(),
            type_property: state.catalog.type_property().map(|p| p.to_string()),
            facets: facets.clone(),
        })
    };
    let found = crate::search::search(&state.pool, state.search.as_ref(), query()?).await?;
    let suggestion = if found.hits.is_empty() && offset == 0 {
        match crate::suggest::suggest(&state.pool, state.search.as_ref(), &query()?).await {
            // Only an extra: the search itself has succeeded.
            Err(ApiError::SearchTimeout) => None,
            other => other?,
        }
    } else {
        None
    };
    let hits = &found.hits;
    let mut ids: Vec<String> = hits.iter().map(|h| h.id.to_string()).collect();
    let type_ids: Vec<String> = found
        .facets
        .types
        .iter()
        .flatten()
        .map(|(t, _)| t.clone())
        .collect();
    ids.extend(type_ids.iter().cloned());
    let descriptions = store::terms(&state.pool, &ids, "description").await?;
    ids.extend(hits.iter().filter_map(|h| h.matched.property.clone()));
    let labels = store::terms(&state.pool, &ids, "label").await?;
    let term = |map: Option<&BTreeMap<LangTag, String>>| {
        map.and_then(|m| pick(m, &chain))
            .map(|(l, v)| json!({ "lang": l, "value": v }))
    };
    let results: Vec<serde_json::Value> = hits
        .iter()
        .map(|h| {
            let id = h.id.to_string();
            let mut r = json!({ "id": id, "kind": h.id.kind(), "match": h.matched });
            if let Some(p) = &h.matched.property
                && let Some(l) = term(labels.get(p))
            {
                r["match"]["property_label"] = l;
            }
            if let Some(l) = term(labels.get(&id)) {
                r["label"] = l;
            }
            if let Some(d) = term(descriptions.get(&id)) {
                r["description"] = d;
            }
            r
        })
        .collect();
    let more = match found.total {
        Some(t) if t.exact => ((offset + limit) as u64) < t.value,
        _ => hits.len() as i64 == limit,
    };
    let next_offset = (more && hits.len() as i64 == limit).then_some(offset + limit);
    let mut body = json!({ "results": results, "next_offset": next_offset });
    if let Some(t) = found.total {
        body["total"] = json!(t);
    }
    let mut facet_body = serde_json::Map::new();
    if let Some(kinds) = &found.facets.kind {
        let list: Vec<_> = kinds
            .iter()
            .map(|(k, n)| json!({ "value": k, "count": n }))
            .collect();
        facet_body.insert("kind".into(), json!(list));
    }
    if let Some(types) = &found.facets.types {
        let list: Vec<_> = types
            .iter()
            .map(|(t, n)| {
                let mut v = json!({ "id": t, "count": n });
                if let Some(l) = term(labels.get(t)) {
                    v["label"] = l;
                }
                v
            })
            .collect();
        facet_body.insert("type".into(), json!(list));
    }
    if !facet_body.is_empty() {
        body["facets"] = serde_json::Value::Object(facet_body);
    }
    if let Some(s) = suggestion {
        body["suggestion"] = json!(s);
    }
    Ok(Json(body).into_response())
}

/// `GET /entities?external=P5:Q42` (the property by ID or key).
async fn find_external(state: &AppState, external: &str) -> Result<Response, ApiError> {
    let usage = || ApiError::BadRequest("expected `?external={property}:{value}`".into());
    let (p, value) = external.split_once(':').ok_or_else(usage)?;
    let property: PropertyId = match p.parse() {
        Ok(id) => id,
        Err(e) => state.catalog.resolve_key(p).ok_or_else(|| {
            ApiError::BadRequest(format!("{e}, and no property has the key `{p}`"))
        })?,
    };
    let ids = store::find_by_external_id(&state.pool, property, value).await?;
    Ok(Json(json!({ "property": property, "value": value, "entities": ids })).into_response())
}

#[derive(Deserialize)]
struct ValidateParams {
    /// Validate as an update of this entity (statement ids are checked against it).
    #[serde(rename = "for")]
    for_id: Option<String>,
}

/// `POST /validate`: validates without writing; same 422 shape as writes.
async fn validate(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ValidateParams>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let (req, resolved) = parse_write(&state, &body, OnUnknown::Preview).await?;
    let existing = params.for_id.as_deref().map(parse_id).transpose()?;
    let warnings = store::check(
        &state.pool,
        &state.catalog,
        &state.validation,
        &req.doc,
        existing,
        NewProperties {
            list: &resolved.new,
            lang: &key_label_lang(&state.validation, &state.fallback),
        },
    )
    .await
    .map_err(|e| resolved.written.rewrite(e))?;
    let mut res = json!({ "valid": true });
    // Paths as the client wrote them.
    let warnings: Vec<ValidationError> =
        match resolved.written.rewrite(ApiError::Validation(warnings)) {
            ApiError::Validation(w) => w,
            _ => Vec::new(),
        };
    if !warnings.is_empty() {
        res["warnings"] = json!(warnings);
    }
    if !resolved.new.is_empty() {
        // No IDs: they are assigned when the properties are created.
        res["new_properties"] = resolved
            .new
            .iter()
            .map(|p| json!({ "key": p.key, "datatype": p.datatype }))
            .collect();
    }
    Ok(Json(res).into_response())
}

// ---------------------------------------------------------------------------
// SPARQL (read-only proxy to QLever)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SparqlParams {
    query: Option<String>,
    update: Option<String>,
}

/// `GET /sparql?query=…` (SPARQL 1.1 Protocol).
async fn sparql_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(p): Query<SparqlParams>,
) -> Result<Response, ApiError> {
    if p.update.is_some() {
        return Err(update_not_allowed());
    }
    let query = p
        .query
        .ok_or_else(|| ApiError::BadRequest("missing `query` parameter".into()))?;
    run_sparql(&state, &headers, &query).await
}

/// `POST /sparql` with `application/x-www-form-urlencoded` (`query=…`) or
/// `application/sparql-query` (the query as body). Updates are refused.
async fn sparql_post(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let ctype = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let query = match ctype.as_str() {
        "application/sparql-query" => String::from_utf8(body.to_vec())
            .map_err(|_| ApiError::BadRequest("query is not UTF-8".into()))?,
        "application/x-www-form-urlencoded" => {
            let p: SparqlParams = serde_urlencoded_form(&body)?;
            if p.update.is_some() {
                return Err(update_not_allowed());
            }
            p.query
                .ok_or_else(|| ApiError::BadRequest("missing `query` parameter".into()))?
        }
        "application/sparql-update" => return Err(update_not_allowed()),
        _ => {
            return Err(ApiError::BadRequest(
                "use application/x-www-form-urlencoded or application/sparql-query".into(),
            ));
        }
    };
    run_sparql(&state, &headers, &query).await
}

fn serde_urlencoded_form(body: &Bytes) -> Result<SparqlParams, ApiError> {
    axum::extract::Query::<SparqlParams>::try_from_uri(
        &format!("/?{}", String::from_utf8_lossy(body))
            .parse()
            .map_err(|_| ApiError::BadRequest("malformed form body".into()))?,
    )
    .map(|q| q.0)
    .map_err(|e| ApiError::BadRequest(format!("malformed form body: {e}")))
}

fn update_not_allowed() -> ApiError {
    ApiError::Rejected {
        code: "update_not_allowed",
        message: "this endpoint is read-only; write through the REST API".into(),
    }
}

async fn run_sparql(
    state: &AppState,
    headers: &HeaderMap,
    query: &str,
) -> Result<Response, ApiError> {
    let qlever = state
        .qlever
        .as_ref()
        .ok_or_else(|| ApiError::Unavailable("SPARQL is not configured on this server".into()))?;
    if crate::sparql::uses_service(query) {
        return Err(ApiError::Rejected {
            code: "service_not_allowed",
            message: "federated queries (SERVICE) are disabled".into(),
        });
    }
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .filter(|a| !a.is_empty() && *a != "*/*")
        .unwrap_or("application/sparql-results+json");
    let ns = olobase_core::rdf::Namespaces::new(&state.base_iri);
    let full = format!("{}{query}", crate::sparql::prologue(&ns));
    let res = qlever.query(&full, accept).await.map_err(|e| {
        tracing::warn!(error = %e, "sparql: QLever request failed");
        ApiError::Unavailable("the SPARQL backend is not reachable".into())
    })?;
    let status = StatusCode::from_u16(res.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut out = (status, res.body).into_response();
    if let Some(ct) = res
        .content_type
        .and_then(|c| HeaderValue::from_str(&c).ok())
    {
        out.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    Ok(out)
}

#[cfg(test)]
mod path_tests {
    use super::url_path;

    #[test]
    fn path_of_an_address() {
        for (url, path) in [
            ("https://example.org", ""),
            ("https://example.org/", ""),
            ("https://example.org/api", "/api"),
            ("https://example.org/a/api/", "/a/api"),
        ] {
            assert_eq!(url_path(url), path, "{url}");
        }
    }
}

#[cfg(test)]
mod openapi_tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::OPENAPI;

    /// `(METHOD, path)` of every route in [`router`](super::router), read
    /// from this file's source.
    fn routes() -> BTreeSet<(String, String)> {
        let src = include_str!("api.rs");
        let start = src.find("pub fn router(").expect("router");
        let body = &src[start..start + src[start..].find("\n}\n").expect("router end")];
        let mut out = BTreeSet::new();
        for part in body.split(".route(").skip(1) {
            let path = part.split('"').nth(1).expect("route path");
            // The route's method handlers: up to the next `.route(` or the end.
            for method in ["get", "post", "put", "delete"] {
                let call = format!("{method}(");
                let found = part.match_indices(&call).any(|(i, _)| {
                    let before = part[..i].chars().last().unwrap_or(' ');
                    !before.is_alphanumeric() && before != '_'
                });
                if found {
                    out.insert((method.to_uppercase(), path.to_owned()));
                }
            }
        }
        out
    }

    fn spec() -> Value {
        serde_json::from_str(OPENAPI).expect("openapi.json is JSON")
    }

    #[test]
    fn documents_exactly_the_routes() {
        let spec = spec();
        let mut documented = BTreeSet::new();
        for (path, item) in spec["paths"].as_object().unwrap() {
            for method in ["get", "post", "put", "delete", "patch"] {
                if item.get(method).is_some() {
                    documented.insert((method.to_uppercase(), path.clone()));
                }
            }
        }
        let routes = routes();
        assert!(routes.len() > 30, "router not parsed: {routes:?}");
        let missing: Vec<_> = routes.difference(&documented).collect();
        let extra: Vec<_> = documented.difference(&routes).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "undocumented routes: {missing:?}; documented but not routed: {extra:?}"
        );
    }

    #[test]
    fn version_and_references() {
        let spec = spec();
        assert_eq!(spec["info"]["version"], env!("CARGO_PKG_VERSION"));
        // Every `$ref` points to something; operation IDs are unique.
        fn walk(v: &Value, spec: &Value, ids: &mut BTreeSet<String>) {
            match v {
                Value::Object(m) => {
                    if let Some(Value::String(r)) = m.get("$ref") {
                        let target = r
                            .trim_start_matches("#/")
                            .split('/')
                            .fold(spec, |v, k| &v[k]);
                        assert!(!target.is_null(), "dangling $ref {r}");
                    }
                    if let Some(Value::String(id)) = m.get("operationId") {
                        assert!(ids.insert(id.clone()), "duplicate operationId {id}");
                    }
                    m.values().for_each(|v| walk(v, spec, ids));
                }
                Value::Array(a) => a.iter().for_each(|v| walk(v, spec, ids)),
                _ => {}
            }
        }
        walk(&spec, &spec, &mut BTreeSet::new());
    }
}

//! Help with SPARQL from a language model: writes a query from a question,
//! corrects one, or explains it; and answers about the control panel (`chat`).
//! API reference: ai.
//!
//! The admin chooses the providers; everyone chooses a model there and uses it
//! with an API key of their own, encrypted in the database and never given back. The model gets the RDF
//! vocabulary, the properties and schemas, and the entities it asks for by
//! name, not the data. What it writes is only text for the user to look at:
//! `/sparql` stays read-only and nothing is run on the user's behalf except
//! a check that the query engine accepts the query and finds something.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use olobase_core::{EntityId, LangTag, PropertyId, ValidationError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::AppState;
use crate::api::{labels_in, lang_chain, parse_json, require_actor, require_admin};
use crate::auth::Actor;
use crate::error::ApiError;
use crate::store;

mod chat;
pub use chat::chat;

// ---------------------------------------------------------------------------
// Model providers
// ---------------------------------------------------------------------------

/// How long a model may take for one answer.
const MODEL_TIMEOUT: Duration = Duration::from_secs(180);
/// How long to wait before asking a busy provider again.
const BUSY_WAITS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];
/// How long a provider may take to list its models.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// Room for the answer, including what a model thinks before it.
const MAX_TOKENS: u32 = 16_000;
/// The Anthropic API version this code is written for.
const ANTHROPIC_VERSION: &str = "2026-10-21";

#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
pub struct AiProvider {
    pub id: Uuid,
    pub name: String,
    pub api: String,
    pub base_url: String,
    /// The one used unless the user picks another; empty: they have to.
    pub model: String,
    /// The models users may choose, `model` among them; `None`: all.
    pub models: Option<Vec<String>>,
    /// Everyone needs an API key of their own to use it.
    pub needs_key: bool,
    pub enabled: bool,
    pub is_default: bool,
}

/// One message of the exchange with a model.
struct Turn {
    /// `user` or `assistant`.
    role: &'static str,
    text: String,
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
}

#[derive(Debug, thiserror::Error)]
enum ModelError {
    #[error("the model provider cannot be reached: {0}")]
    Unreachable(String),
    #[error("the model provider answered {status}: {message}")]
    Status { status: u16, message: String },
    #[error("the model declined to answer")]
    Refused,
    #[error("the model's answer was cut off because it became too long")]
    CutOff,
    #[error("the model gave an empty answer")]
    Empty,
}

impl ModelError {
    /// For users: what they can do, without the provider's own words (they
    /// may be about the account or the key). `own_key`: the request used the
    /// user's API key.
    fn public(&self, own_key: bool) -> ApiError {
        let message = match self {
            ModelError::Unreachable(_) => "the model provider cannot be reached".to_owned(),
            ModelError::Status { status, .. } => match status {
                401 | 403 if own_key => {
                    "the model provider refused your API key; check it in Settings".into()
                }
                401 | 403 => "the model provider asks for an API key; tell an admin".into(),
                402 if own_key => "your account at the model provider has no credit left".into(),
                402 => "the account at the model provider has no credit left; tell an admin".into(),
                429 if own_key => {
                    "the model provider is busy, or the limit of your API key is reached; try again later".into()
                }
                404 => "the model provider does not offer this model; choose another".into(),
                429 | 503 | 529 => {
                    "the model provider is busy or its limit is reached; try again later".into()
                }
                400 => "the model provider refused the request; this model may not be made for it: choose another".into(),
                _ => format!("the model provider answered with an error ({status})"),
            },
            other => other.to_string(),
        };
        ApiError::Model(message)
    }
}

/// What happened while a provider was asked, for the admin who tries a model
/// out. Never the key, and of answers only what the server reads from them.
struct Log {
    started: Instant,
    lines: Mutex<Vec<Value>>,
    /// Gets each line at once, instead of `lines`.
    live: Option<mpsc::UnboundedSender<Value>>,
}

impl Log {
    fn new() -> Log {
        Log {
            started: Instant::now(),
            lines: Mutex::default(),
            live: None,
        }
    }

    fn live(to: mpsc::UnboundedSender<Value>) -> Log {
        Log {
            live: Some(to),
            ..Log::new()
        }
    }

    fn add(&self, text: String) {
        tracing::debug!("{text}");
        let ms = self.started.elapsed().as_millis() as u64;
        let line = json!({ "ms": ms, "text": text });
        match &self.live {
            // Nobody listens any more: the request is about to be dropped.
            Some(to) => drop(to.send(line)),
            None => self.lines.lock().expect("log lock poisoned").push(line),
        }
    }

    fn lines(self) -> Vec<Value> {
        self.lines.into_inner().expect("log lock poisoned")
    }
}

/// Calls models over HTTP.
pub struct AiClient {
    http: reqwest::Client,
    /// How the data is connected, and when that was asked.
    shape: tokio::sync::Mutex<Option<(Instant, Arc<Shape>)>>,
}

impl Default for AiClient {
    fn default() -> Self {
        AiClient {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                // A redirect must not carry the key to another address.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("HTTP client"),
            shape: tokio::sync::Mutex::new(None),
        }
    }
}

impl AiClient {
    async fn ask(
        &self,
        m: &AiProvider,
        key: Option<&str>,
        system: &str,
        turns: &[Turn],
        log: &Log,
    ) -> Result<(String, Usage), ModelError> {
        let messages: Vec<Value> = turns
            .iter()
            .map(|t| json!({ "role": t.role, "content": t.text }))
            .collect();
        let request = if m.api == "anthropic" {
            let mut r = self
                .http
                .post(format!("{}/v1/messages", m.base_url))
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&json!({
                    "model": m.model,
                    "max_tokens": MAX_TOKENS,
                    // The same for every question in a language: read from
                    // the provider's cache when asked again soon.
                    "system": [{ "type": "text", "text": system,
                                 "cache_control": { "type": "ephemeral" } }],
                    "messages": messages,
                }));
            if let Some(k) = key {
                r = r.header("x-api-key", k);
            }
            r
        } else {
            let mut all = vec![json!({ "role": "system", "content": system })];
            all.extend(messages);
            // No token limit: servers disagree on the parameter's name.
            let mut r = self
                .http
                .post(format!("{}/chat/completions", m.base_url))
                .json(&json!({ "model": m.model, "messages": all }));
            if let Some(k) = key {
                r = r.bearer_auth(k);
            }
            r
        };
        let v = self.send(request, MODEL_TIMEOUT, key, log).await?;
        if m.api == "anthropic" {
            read_anthropic(&v)
        } else {
            read_openai(&v)
        }
    }

    /// The names of the models the provider offers for this key.
    async fn available(
        &self,
        m: &AiProvider,
        key: Option<&str>,
        log: &Log,
    ) -> Result<Vec<String>, ModelError> {
        let request = if m.api == "anthropic" {
            let r = self
                .http
                .get(format!("{}/v1/models?limit=1000", m.base_url))
                .header("anthropic-version", ANTHROPIC_VERSION);
            match key {
                Some(k) => r.header("x-api-key", k),
                None => r,
            }
        } else {
            let r = self.http.get(format!("{}/models", m.base_url));
            match key {
                Some(k) => r.bearer_auth(k),
                None => r,
            }
        };
        let v = self.send(request, LIST_TIMEOUT, key, log).await?;
        let mut names: Vec<String> = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["id"].as_str())
            // Gemini lists `models/gemini-…` but is asked for `gemini-…`.
            .map(|id| id.strip_prefix("models/").unwrap_or(id).to_owned())
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        timeout: Duration,
        key: Option<&str>,
        log: &Log,
    ) -> Result<Value, ModelError> {
        let mut request = request.timeout(timeout);
        if let Some(Ok(r)) = request.try_clone().map(|r| r.build()) {
            log.add(format!("→ {} {}", r.method(), r.url()));
        }
        log.add(match key {
            Some(k) => format!("  with an API key of {} characters", k.chars().count()),
            None => "  without an API key".to_owned(),
        });
        log.add(format!(
            "  waiting up to {} s for the answer",
            timeout.as_secs()
        ));
        let unreachable = |e: reqwest::Error| {
            ModelError::Unreachable(if e.is_timeout() {
                format!("no answer within {} s", timeout.as_secs())
            } else {
                source_message(&e)
            })
        };
        // Busy for a moment (503; Anthropic: 529): worth another try. Not
        // 429: that is the account's own limit.
        let mut waits = BUSY_WAITS.iter();
        let res = loop {
            let again = request.try_clone();
            let res = request.send().await.map_err(unreachable)?;
            log.add(format!("← {}", res.status()));
            match (res.status().as_u16(), again, waits.next()) {
                (503 | 529, Some(r), Some(wait)) => {
                    log.add(format!(
                        "  the provider is busy; trying again in {} s",
                        wait.as_secs()
                    ));
                    tokio::time::sleep(*wait).await;
                    log.add("→ the same request again".to_owned());
                    request = r;
                }
                _ => break res,
            }
        };
        let status = res.status();
        let body = res.bytes().await.map_err(unreachable)?;
        log.add(format!("  {} bytes received", body.len()));
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if !status.is_success() {
            let mut message = provider_message(&v)
                .unwrap_or_else(|| String::from_utf8_lossy(&body).chars().take(300).collect());
            // Some providers repeat the key they got.
            if let Some(k) = key {
                message = message.replace(k, "…");
            }
            return Err(ModelError::Status {
                status: status.as_u16(),
                message,
            });
        }
        Ok(v)
    }
}

/// The innermost cause: "connection refused" rather than "error sending request".
fn source_message(e: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = e;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

fn provider_message(v: &Value) -> Option<String> {
    // Gemini puts the error into a list.
    let v = v.get(0).unwrap_or(v);
    let e = &v["error"];
    e["message"]
        .as_str()
        .or(e.as_str())
        .or(v["message"].as_str())
        .map(str::to_owned)
}

fn read_anthropic(v: &Value) -> Result<(String, Usage), ModelError> {
    let u = &v["usage"];
    let count = |k: &str| u[k].as_u64().unwrap_or(0);
    let usage = Usage {
        input_tokens: count("input_tokens")
            + count("cache_read_input_tokens")
            + count("cache_creation_input_tokens"),
        output_tokens: count("output_tokens"),
    };
    match v["stop_reason"].as_str() {
        Some("refusal") => return Err(ModelError::Refused),
        Some("max_tokens") => return Err(ModelError::CutOff),
        _ => {}
    }
    let text: String = v["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect();
    finished(text, usage)
}

fn read_openai(v: &Value) -> Result<(String, Usage), ModelError> {
    let usage = Usage {
        input_tokens: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
        output_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
    };
    let choice = &v["choices"][0];
    match choice["finish_reason"].as_str() {
        Some("length") => return Err(ModelError::CutOff),
        Some("content_filter") => return Err(ModelError::Refused),
        _ => {}
    }
    let text = choice["message"]["content"].as_str().unwrap_or_default();
    // Some open models write their reasoning into the answer.
    let text = match text.split_once("</think>") {
        Some((_, answer)) => answer,
        None => text,
    };
    finished(text.to_owned(), usage)
}

fn finished(text: String, usage: Usage) -> Result<(String, Usage), ModelError> {
    if text.trim().is_empty() {
        Err(ModelError::Empty)
    } else {
        Ok((text, usage))
    }
}

// ---------------------------------------------------------------------------
// Limit per user
// ---------------------------------------------------------------------------

/// Counts each user's requests of the last hour: every one costs money or
/// computing time.
/// Per server process, like the login throttle.
pub struct AiLimit {
    per_hour: usize,
    users: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl AiLimit {
    const HOUR: Duration = Duration::from_secs(3600);

    pub fn new(per_hour: usize) -> Self {
        AiLimit {
            per_hour,
            users: Mutex::default(),
        }
    }

    /// Counts a request, or says in how many seconds the next one is allowed.
    fn take(&self, user: &str, now: Instant) -> Result<(), u64> {
        let mut users = self.users.lock().expect("limit lock poisoned");
        users.retain(|_, times| {
            while times
                .front()
                .is_some_and(|t| now.duration_since(*t) >= Self::HOUR)
            {
                times.pop_front();
            }
            !times.is_empty()
        });
        let times = users.entry(user.to_owned()).or_default();
        if times.len() >= self.per_hour {
            let oldest = times.front().map_or(now, |t| *t);
            return Err((Self::HOUR - now.duration_since(oldest)).as_secs() + 1);
        }
        times.push_back(now);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Setting up models (admins)
// ---------------------------------------------------------------------------

const COLUMNS: &str = "id, name, api, base_url, model, models, needs_key, enabled, is_default";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderInput {
    name: String,
    api: String,
    /// Empty or absent: the provider's own address.
    #[serde(default)]
    base_url: String,
    /// May be missing where people use their own keys: the names are only
    /// listed for those who have one.
    #[serde(default)]
    model: String,
    /// Absent: all the provider offers.
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default = "yes")]
    needs_key: bool,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    is_default: bool,
}

fn yes() -> bool {
    true
}

fn invalid(errors: Vec<(&'static str, String)>) -> ApiError {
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
}

fn model_name_ok(m: &str) -> bool {
    !m.is_empty() && m.chars().count() <= 200 && !m.chars().any(char::is_control)
}

/// The provider as it would be stored, or everything that is wrong with it.
fn checked(id: Uuid, input: ProviderInput) -> Result<AiProvider, ApiError> {
    let mut errors = Vec::new();
    let name = input.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 100 {
        errors.push(("name", "a name of 1 to 100 characters".to_owned()));
    }
    let default_url = match input.api.as_str() {
        "anthropic" => "https://api.anthropic.com",
        "openai" => "https://api.openai.com/v1",
        _ => {
            errors.push(("api", "expected `anthropic` or `openai`".to_owned()));
            ""
        }
    };
    let mut base_url = input.base_url.trim().trim_end_matches('/').to_owned();
    if base_url.is_empty() {
        base_url = default_url.to_owned();
    }
    let url_ok = reqwest::Url::parse(&base_url).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.has_host()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()
    });
    if !url_ok && !default_url.is_empty() {
        errors.push((
            "base_url",
            "expected an address like https://api.example.org/v1".to_owned(),
        ));
    }
    let model = input.model.trim().to_owned();
    if !model_name_ok(&model) && !(model.is_empty() && input.needs_key) {
        errors.push(("model", "the model's name at the provider".to_owned()));
    }
    let models = input.models.map(|list| {
        // The default one is always among them, and first.
        let mut models: Vec<String> = Some(model.clone())
            .filter(|m| !m.is_empty())
            .into_iter()
            .collect();
        for m in list.iter().map(|m| m.trim()).filter(|m| !m.is_empty()) {
            if !models.iter().any(|x| x == m) {
                models.push(m.to_owned());
            }
        }
        models
    });
    if let Some(list) = &models
        && (list.is_empty()
            || list.len() > 200
            || !list.iter().all(|m| m == &model || model_name_ok(m)))
    {
        errors.push(("models", "1 to 200 names of models".to_owned()));
    }

    if !errors.is_empty() {
        return Err(invalid(errors));
    }
    Ok(AiProvider {
        id,
        name,
        api: input.api,
        base_url,
        model,
        models,
        needs_key: input.needs_key,
        enabled: input.enabled,
        is_default: input.is_default,
    })
}

/// `GET /admin/ai-providers`: every provider. Whose keys are stored is
/// nobody else's business, so it is not told here.
pub async fn list_providers(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let rows: Vec<AiProvider> =
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM ai_provider ORDER BY name"))
            .fetch_all(&state.pool)
            .await?;
    Ok(Json(json!({ "providers": rows, "secrets": state.secret_box.is_some() })).into_response())
}

/// `POST /admin/ai-providers`.
pub async fn create_provider(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let m = checked(Uuid::new_v4(), parse_json(&body)?)?;
    save_provider(&state, &m, true).await?;
    Ok((StatusCode::CREATED, Json(json!(m))).into_response())
}

/// `PUT /admin/ai-providers/{id}`.
pub async fn update_provider(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let m = checked(id, parse_json(&body)?)?;
    save_provider(&state, &m, false).await?;
    Ok(Json(json!(m)).into_response())
}

async fn save_provider(state: &AppState, m: &AiProvider, insert: bool) -> Result<(), ApiError> {
    let mut tx = state.pool.begin().await?;
    if m.is_default {
        sqlx::query("UPDATE ai_provider SET is_default = false WHERE is_default AND id <> $1")
            .bind(m.id)
            .execute(&mut *tx)
            .await?;
    }
    let sql = if insert {
        "INSERT INTO ai_provider (id, name, api, base_url, model, needs_key, enabled, is_default, models)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
    } else {
        "UPDATE ai_provider SET name = $2, api = $3, base_url = $4, model = $5, needs_key = $6,
           enabled = $7, is_default = $8, models = $9, updated_at = now()
         WHERE id = $1"
    };
    let done = sqlx::query(sql)
        .bind(m.id)
        .bind(&m.name)
        .bind(&m.api)
        .bind(&m.base_url)
        .bind(&m.model)
        .bind(m.needs_key)
        .bind(m.enabled)
        .bind(m.is_default)
        .bind(&m.models)
        .execute(&mut *tx)
        .await;
    match done {
        Ok(r) if r.rows_affected() == 0 => {
            return Err(ApiError::NotFound(format!("model provider {}", m.id)));
        }
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.constraint() == Some("ai_provider_name_key") => {
            return Err(ApiError::violation(
                "name",
                "duplicate_name",
                "another provider has this name",
            ));
        }
        Err(e) => return Err(e.into()),
    }
    tx.commit().await?;
    Ok(())
}

/// `DELETE /admin/ai-providers/{id}`. The users' keys stay theirs to delete.
pub async fn delete_provider(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_admin(&state, &headers)?;
    let n = sqlx::query("DELETE FROM ai_provider WHERE id = $1")
        .bind(id)
        .execute(&state.pool)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::NotFound(format!("model provider {id}")));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /admin/ai-providers/test`: the settings of a provider, and optionally an
/// `api_key` for this one request. Asks its default model for one word; saves nothing.
///
/// With `Accept: application/x-ndjson` each line of the log is sent when it
/// is written, and the result last: a slow model can take minutes.
pub async fn test_provider(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_admin(&state, &headers)?;
    let (m, key) = unsaved(&state, &actor, parse_json(&body)?).await?;
    if m.model.is_empty() {
        return Err(invalid(vec![("model", "name a model to test".to_owned())]));
    }
    let live = headers
        .get(header::ACCEPT)
        .and_then(|a| a.to_str().ok())
        .is_some_and(|a| a.contains(NDJSON));
    if !live {
        let log = Log::new();
        let mut v = try_out(&state, &m, key.as_deref(), &log).await;
        v["log"] = json!(log.lines());
        return Ok(Json(v).into_response());
    }

    let (to, lines) = mpsc::unbounded_channel();
    let result = Box::pin(async move {
        let log = Log::live(to);
        try_out(&state, &m, key.as_deref(), &log).await
    });
    // Not a task of its own: when the client goes away, the stream is
    // dropped and with it the request to the provider.
    let stream = futures_util::stream::unfold(Some((lines, result)), |running| async {
        let (mut lines, mut result) = running?;
        let (text, next) = tokio::select! {
            biased;
            Some(line) = lines.recv() => (format!("{line}\n"), Some((lines, result))),
            v = &mut result => {
                // Its last lines may still be waiting.
                let mut text = String::new();
                while let Ok(line) = lines.try_recv() {
                    text += &format!("{line}\n");
                }
                (text + &format!("{v}\n"), None)
            }
        };
        Some((Ok::<_, std::convert::Infallible>(text), next))
    });
    Ok((
        [
            (header::CONTENT_TYPE.as_str(), NDJSON),
            // Compression or a proxy's buffer would hold the lines back.
            (header::CACHE_CONTROL.as_str(), "no-cache, no-transform"),
            ("x-accel-buffering", "no"),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

const NDJSON: &str = "application/x-ndjson";

/// Asks the model one short question: `{ok, ms}` or `{ok, error}`.
async fn try_out(state: &AppState, m: &AiProvider, key: Option<&str>, log: &Log) -> Value {
    let turns = [Turn {
        role: "user",
        text: "Answer with the word: ready".into(),
    }];
    log.add(format!("model {} ({} API)", m.model, m.api));
    log.add(format!("question: {}", turns[0].text));
    let result = state
        .ai
        .ask(m, key, "You answer briefly.", &turns, log)
        .await;
    let ms = log.started.elapsed().as_millis() as u64;
    match result {
        Ok((text, usage)) => {
            log.add(format!("answer: {}", quoted(text.trim())));
            log.add(format!(
                "{} tokens in, {} tokens out",
                usage.input_tokens, usage.output_tokens
            ));
            json!({ "ok": true, "ms": ms })
        }
        Err(e) => {
            log.add(format!("failed: {e}"));
            json!({ "ok": false, "error": e.to_string() })
        }
    }
}

/// `POST /admin/ai-providers/available`: the names of the models a provider
/// offers. Takes what `test` takes; `name` and `model` may be missing.
pub async fn available_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_admin(&state, &headers)?;
    let mut v: Value = parse_json(&body)?;
    if let Some(o) = v.as_object_mut() {
        // Not needed to ask for the list, so not an error here.
        o.insert("name".into(), json!("-"));
        o.insert("model".into(), json!("-"));
    }
    let (m, key) = unsaved(&state, &actor, v).await?;
    let log = Log::new();
    let mut v = match state.ai.available(&m, key.as_deref(), &log).await {
        Ok(models) => {
            log.add(format!("{} models", models.len()));
            json!({ "ok": true, "models": models })
        }
        Err(e) => {
            log.add(format!("failed: {e}"));
            json!({ "ok": false, "error": e.to_string() })
        }
    };
    v["log"] = json!(log.lines());
    Ok(Json(v).into_response())
}

/// Settings that are only tried out, with the key in them, or else the
/// admin's own one for this address.
async fn unsaved(
    state: &AppState,
    actor: &Actor,
    mut v: Value,
) -> Result<(AiProvider, Option<String>), ApiError> {
    let typed = match v.as_object_mut().and_then(|o| o.remove("api_key")) {
        None | Some(Value::Null) => None,
        Some(Value::String(k)) => Some(k.trim().to_owned()).filter(|k| !k.is_empty()),
        Some(_) => return Err(ApiError::BadRequest("`api_key` is not a text".into())),
    };
    let input: ProviderInput = serde_json::from_value(v)
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    let m = checked(Uuid::new_v4(), input)?;
    let key = match typed {
        _ if !m.needs_key => None,
        Some(k) => {
            check_key(&k)?;
            Some(k)
        }
        None => own_key(state, actor, &m.base_url).await?,
    };
    Ok((m, key))
}

// ---------------------------------------------------------------------------
// Everyone's own keys
// ---------------------------------------------------------------------------

/// Bound to the ciphertext: a key works for this user and address only.
fn key_context(actor: &str, base_url: &str) -> Vec<u8> {
    format!("ai_key\0{actor}\0{base_url}").into_bytes()
}

fn check_key(k: &str) -> Result<(), ApiError> {
    let problem = if k.is_empty() {
        "enter the API key"
    } else if k.len() > 1_000 {
        "the key is too long"
    } else if !k.chars().all(|c| c.is_ascii_graphic()) {
        "the key has characters that no key has"
    } else {
        return Ok(());
    };
    Err(invalid(vec![("api_key", problem.to_owned())]))
}

/// The user's key for an address, in plain text; `None`: they have none.
async fn own_key(
    state: &AppState,
    actor: &Actor,
    base_url: &str,
) -> Result<Option<String>, ApiError> {
    let sealed: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT api_key FROM ai_key WHERE actor = $1 AND base_url = $2")
            .bind(&actor.id)
            .bind(base_url)
            .fetch_optional(&state.pool)
            .await?;
    let Some(sealed) = sealed else {
        return Ok(None);
    };
    let opened = state
        .secret_box
        .as_ref()
        .and_then(|b| b.open(&sealed, &key_context(&actor.id, base_url)));
    if opened.is_none() {
        tracing::error!(actor = %actor.id, "a user's API key cannot be read: OLOBASE_SECRET_KEY changed?");
        return Err(ApiError::AiKey(
            "your stored API key cannot be read any more; enter it again in Settings".into(),
        ));
    }
    Ok(opened)
}

/// The key to use `m` with: the user's own, never anybody else's.
async fn key_for(
    state: &AppState,
    actor: &Actor,
    m: &AiProvider,
) -> Result<Option<String>, ApiError> {
    if !m.needs_key {
        return Ok(None);
    }
    match own_key(state, actor, &m.base_url).await? {
        Some(k) => Ok(Some(k)),
        None => Err(ApiError::AiKey(format!(
            "{} needs an API key of your own; add it in Settings",
            m.name
        ))),
    }
}

/// Forgets the keys of a user who is being deleted.
pub(crate) async fn forget_keys(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: &str,
) -> Result<(), ApiError> {
    sqlx::query("DELETE FROM ai_key WHERE actor = $1")
        .bind(actor)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// `GET /ai/keys`: the addresses that take a key, with the providers there and
/// whether the user has stored one. Never the keys.
pub async fn list_keys(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let providers: Vec<(String, Uuid, String)> = sqlx::query_as(
        "SELECT base_url, id, name FROM ai_provider WHERE enabled AND needs_key
         ORDER BY is_default DESC, name",
    )
    .fetch_all(&state.pool)
    .await?;
    let keys: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT base_url, key_hint FROM ai_key WHERE actor = $1 ORDER BY base_url")
            .bind(&actor.id)
            .fetch_all(&state.pool)
            .await?;
    let mut list: Vec<Value> = Vec::new();
    let empty =
        |url: &str| json!({ "base_url": url, "providers": [], "has_key": false, "key_hint": null });
    for (url, id, name) in &providers {
        let at = list.iter().position(|e| e["base_url"] == **url);
        let at = at.unwrap_or_else(|| {
            list.push(empty(url));
            list.len() - 1
        });
        let there = list[at]["providers"].as_array_mut().expect("an array");
        there.push(json!({ "id": id, "name": name }));
    }
    for (url, hint) in &keys {
        // Also those no provider uses any more: the user may want them gone.
        let at = list.iter().position(|e| e["base_url"] == **url);
        let at = at.unwrap_or_else(|| {
            list.push(empty(url));
            list.len() - 1
        });
        list[at]["has_key"] = json!(true);
        list[at]["key_hint"] = json!(hint);
    }
    Ok(Json(json!({ "keys": list, "secrets": state.secret_box.is_some() })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyInput {
    base_url: String,
    api_key: String,
}

/// `PUT /ai/keys`: stores the user's key for an address. Only for addresses
/// an admin chose: the server sends requests there. The address and not a
/// provider is named, so the key goes where the user saw it would go.
pub async fn put_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let input: KeyInput = parse_json(&body)?;
    let key = input.api_key.trim();
    check_key(key)?;
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_provider WHERE base_url = $1 AND needs_key)",
    )
    .bind(&input.base_url)
    .fetch_one(&state.pool)
    .await?;
    if !known {
        return Err(ApiError::NotFound(format!(
            "a model provider at {} that needs a key",
            input.base_url
        )));
    }
    let Some(b) = &state.secret_box else {
        return Err(ApiError::Unavailable(
            "the server cannot store API keys: an admin must set OLOBASE_SECRET_KEY".into(),
        ));
    };
    let hint = (key.len() >= 12).then(|| key[key.len() - 4..].to_owned());
    sqlx::query(
        "INSERT INTO ai_key (actor, base_url, api_key, key_hint) VALUES ($1, $2, $3, $4)
         ON CONFLICT (actor, base_url) DO UPDATE
         SET api_key = excluded.api_key, key_hint = excluded.key_hint, updated_at = now()",
    )
    .bind(&actor.id)
    .bind(&input.base_url)
    .bind(b.seal(key, &key_context(&actor.id, &input.base_url)))
    .bind(&hint)
    .execute(&state.pool)
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyAddress {
    base_url: String,
}

/// `DELETE /ai/keys?base_url=…`.
pub async fn delete_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<KeyAddress>,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let n = sqlx::query("DELETE FROM ai_key WHERE actor = $1 AND base_url = $2")
        .bind(&actor.id)
        .bind(&q.base_url)
        .execute(&state.pool)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::NotFound(format!("your key for {}", q.base_url)));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyTest {
    provider: Uuid,
}

/// `POST /ai/keys/test` `{ "provider" }`: one short question to its default model with
/// the user's stored key. Counts as a request.
pub async fn test_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let input: KeyTest = parse_json(&body)?;
    let m: AiProvider = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM ai_provider WHERE id = $1 AND enabled AND needs_key"
    ))
    .bind(input.provider)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| {
        ApiError::NotFound(format!(
            "model provider {} that needs a key",
            input.provider
        ))
    })?;
    let key = key_for(&state, &actor, &m).await?;
    state
        .ai_limit
        .take(&actor.id, Instant::now())
        .map_err(ApiError::TooManyRequests)?;
    // The provider's words are about the user's own account: they may see
    // them. The log is for admins, who set the provider up.
    let log = Log::new();
    let v = if m.model.is_empty() {
        // Without a default model: does the provider take the key at all?
        match state.ai.available(&m, key.as_deref(), &log).await {
            Ok(_) => json!({ "ok": true, "ms": log.started.elapsed().as_millis() as u64 }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        }
    } else {
        try_out(&state, &m, key.as_deref(), &log).await
    };
    Ok(Json(v).into_response())
}

// ---------------------------------------------------------------------------
// Using models
// ---------------------------------------------------------------------------

/// `GET /ai/providers`: where models can be chosen, the default first.
/// Public, so that a query editor knows whether to offer help at all.
pub async fn providers(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let rows: Vec<AiProvider> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM ai_provider WHERE enabled ORDER BY is_default DESC, name"
    ))
    .fetch_all(&state.pool)
    .await?;
    let list: Vec<_> = rows
        .iter()
        .map(|p| json!({ "id": p.id, "name": p.name, "needs_key": p.needs_key, "model": p.model }))
        .collect();
    Ok(Json(json!({ "providers": list })).into_response())
}

/// `GET /ai/providers/{id}/models`: the models the user may choose there:
/// those the admin listed, or else what the provider offers for the user's
/// own key.
pub async fn provider_models(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let p = enabled_provider(&state, Some(id)).await?;
    let models = match &p.models {
        Some(m) => m.clone(),
        None => {
            let key = key_for(&state, &actor, &p).await?;
            let found = state.ai.available(&p, key.as_deref(), &Log::new()).await;
            found.map_err(|e| {
                tracing::warn!(provider = %p.name, error = %e, "models cannot be listed");
                e.public(key.is_some())
            })?
        }
    };
    Ok(Json(json!({ "models": models, "default": p.model })).into_response())
}

/// The provider `id`, or the default one.
async fn enabled_provider(state: &AppState, id: Option<Uuid>) -> Result<AiProvider, ApiError> {
    let found: Option<AiProvider> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM ai_provider WHERE enabled AND ($1::uuid IS NULL OR id = $1)
         ORDER BY is_default DESC, name LIMIT 1"
    ))
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    match (found, id) {
        (Some(p), _) => Ok(p),
        (None, Some(id)) => Err(ApiError::NotFound(format!("model provider {id}"))),
        (None, None) => Err(ApiError::Unavailable(
            "no language model is set up on this server".into(),
        )),
    }
}

/// The provider `id` (or the default one), set to the model the user named, if
/// the admin allows it.
async fn provider_with_model(
    state: &AppState,
    id: Option<Uuid>,
    model: Option<&str>,
) -> Result<AiProvider, ApiError> {
    let mut provider = enabled_provider(state, id).await?;
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
        let allowed = provider
            .models
            .as_ref()
            .is_none_or(|l| l.iter().any(|x| x == m));
        if !allowed || !model_name_ok(m) {
            return Err(ApiError::BadRequest(format!(
                "the model `{}` is not available here; choose another",
                m.chars().take(200).collect::<String>()
            )));
        }
        provider.model = m.to_owned();
    }
    if provider.model.is_empty() {
        return Err(ApiError::BadRequest(format!(
            "{} has no default model: choose one",
            provider.name
        )));
    }
    Ok(provider)
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum Task {
    /// A query from a question, or a change to `query`.
    Write,
    /// Corrects `query`; `error` is what the engine said.
    Fix,
    /// Says in plain words what `query` does.
    Explain,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SparqlHelp {
    task: Task,
    question: Option<String>,
    query: Option<String>,
    error: Option<String>,
    /// Language of the explanation and of the labels.
    lang: Option<String>,
    /// Absent: the default provider.
    provider: Option<Uuid>,
    /// Its name at the provider. Absent: the provider's default model.
    model: Option<String>,
}

const QUESTION_MAX: usize = 2_000;
const QUERY_MAX: usize = 20_000;
/// How often a model may look names up before it has to answer.
const LOOKUP_ROUNDS: usize = 2;
/// Names looked up per round.
const LOOKUPS: usize = 8;
/// More properties than this are not all listed; the model looks them up.
const PROPERTIES_LISTED: usize = 300;

/// `POST /ai/sparql`: a query, or an explanation of one. Needs a sign-in:
/// each request costs money or computing time, and is paid with the user's
/// own key unless the model needs none.
pub async fn sparql(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let input: SparqlHelp = parse_json(&body)?;
    let given = |s: &Option<String>| {
        s.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let (question, query) = (given(&input.question), given(&input.query));
    if input.task == Task::Write && question.is_none() {
        return Err(ApiError::BadRequest("`write` needs a `question`".into()));
    }
    if input.task != Task::Write && query.is_none() {
        return Err(ApiError::BadRequest("this task needs a `query`".into()));
    }
    for (name, text, max) in [
        ("question", &question, QUESTION_MAX),
        ("query", &query, QUERY_MAX),
    ] {
        if text.as_ref().is_some_and(|t| t.chars().count() > max) {
            return Err(ApiError::BadRequest(format!(
                "`{name}` is longer than {max} characters"
            )));
        }
    }
    let chain = lang_chain(&state, &input.lang)?;

    let provider = provider_with_model(&state, input.provider, input.model.as_deref()).await?;
    let key = key_for(&state, &actor, &provider).await?;
    state
        .ai_limit
        .take(&actor.id, Instant::now())
        .map_err(ApiError::TooManyRequests)?;

    let system = system_prompt(&state, &chain).await?;
    let mut request = String::new();
    match input.task {
        Task::Write => {
            if let Some(q) = &query {
                request += &format!(
                    "The current query:\n```sparql\n{q}\n```\nChange it, or write a new one if the request is about something else.\n\n"
                );
            }
            request += &format!(
                "Write the SPARQL query for this request:\n{}",
                question.as_deref().unwrap_or_default()
            );
        }
        Task::Fix => {
            request += &format!(
                "Correct this query:\n```sparql\n{}\n```\n",
                query.as_deref().unwrap_or_default()
            );
            match given(&input.error) {
                Some(e) => {
                    request += &format!(
                        "The query engine says:\n{}\n",
                        e.chars().take(3_000).collect::<String>()
                    )
                }
                None => request += "It runs, but does not give the expected result.\n",
            }
            if let Some(q) = &question {
                request += &format!("What it should find: {q}\n");
            }
            request += "Change only what is needed, and say what was wrong.";
        }
        Task::Explain => {
            request += &format!(
                "Explain what this query finds, for someone who does not know SPARQL, in a few sentences. Use the names of properties and items, not only their IDs. If it has a mistake, say so. Do not write a query.\n```sparql\n{}\n```",
                query.as_deref().unwrap_or_default()
            );
        }
    }
    if let Some(q) = &query {
        request += &mentioned(&state, q, &chain).await?;
    }
    request += &format!("\n\nWrite the explanation in the language `{}`.", chain[0]);

    let mut chat = Chat {
        state: &state,
        provider: &provider,
        key: key.as_deref(),
        system,
        turns: Vec::new(),
        usage: Usage::default(),
    };
    let answer = chat.answer(request, &chain).await;
    let (mut answer, mut check) = match answer {
        Ok(a) if input.task == Task::Explain => (
            Answer {
                query: None,
                text: a.whole,
            },
            None,
        ),
        Ok(a) => {
            let checked = match &a.query {
                Some(q) => check_query(&state, q).await?,
                None => None,
            };
            (
                Answer {
                    query: a.query,
                    text: a.text,
                },
                checked,
            )
        }
        Err(e) => return Err(chat.failed(e)),
    };
    // One more try when the query cannot work, and one when it finds nothing.
    let (mut refused, mut empty) = (false, false);
    while let (Some(query), Some(result)) = (&answer.query, &check) {
        let again = match result {
            Err(problem) if !refused => {
                refused = true;
                format!("That query does not work: {problem}\nCorrect it.")
            }
            Ok(Found::Nothing) if !empty => {
                empty = true;
                format!(
                    "That query runs, but finds nothing.{}\nCheck it against the data model: the IDs, the direction of each property, whether a value is the type of an item or the value of another property, and whether a detail is a qualifier on the statement. If you find a mistake, correct it. If the query is right and there is just nothing to find, repeat it unchanged; never drop a condition of the request only to find something.",
                    why_empty(&state, query, &chain).await?
                )
            }
            _ => break,
        };
        let again = format!(
            "{again}\nAnswer in the same form. The user sees only your next answer: do not mention this message or your earlier query."
        );
        // Without a better query, the earlier one is still worth showing.
        let Ok(a) = chat.answer(again, &chain).await else {
            break;
        };
        let Some(q) = a.query else { break };
        let new = check_query(&state, &q).await?;
        if result.is_ok() && !matches!(new, Some(Ok(Found::Something))) {
            break;
        }
        check = new;
        answer = Answer {
            query: Some(q),
            text: a.text,
        };
    }
    tracing::info!(
        actor = %actor.id, provider = %provider.name, model = %provider.model, task = ?input.task,
        input_tokens = chat.usage.input_tokens, output_tokens = chat.usage.output_tokens,
        "sparql help"
    );
    Ok(Json(json!({
        "query": answer.query,
        "explanation": answer.text,
        // `null`: not checked, or the engine was still busy with it.
        "check": check.map(|c| match c {
            Ok(_) => json!({ "ok": true }),
            Err(e) => json!({ "ok": false, "error": e }),
        }),
        "provider": { "id": provider.id, "name": provider.name },
        "model": provider.model,
        "usage": chat.usage,
    }))
    .into_response())
}

struct Answer {
    query: Option<String>,
    text: String,
}

/// A model's answer taken apart.
#[derive(Debug, PartialEq)]
struct Reply {
    query: Option<String>,
    /// The answer without the query.
    text: String,
    whole: String,
    /// Names the model wants to look up.
    lookups: Vec<String>,
}

fn read_reply(whole: &str) -> Reply {
    let whole = whole.trim();
    let mut query = None;
    let mut rest = String::new();
    let mut block: Option<Vec<&str>> = None;
    for line in whole.lines() {
        let fence = line.trim_start().starts_with("```");
        match (&mut block, fence) {
            (None, true) => block = Some(Vec::new()),
            (None, false) => {
                rest += line;
                rest.push('\n');
            }
            (Some(b), true) => {
                // The first block is the query; further ones are examples.
                let text = b.join("\n").trim().to_owned();
                if query.is_none() && !text.is_empty() {
                    query = Some(text + "\n");
                }
                block = None;
            }
            (Some(b), false) => b.push(line),
        }
    }
    let mut lookups = Vec::new();
    if query.is_none() {
        for line in whole.lines() {
            let line = line.trim().trim_start_matches(['-', '*', ' ']);
            if let Some(name) = line.strip_prefix("LOOKUP:") {
                let name: String = name
                    .trim()
                    .trim_matches(['"', '`'])
                    .chars()
                    .take(100)
                    .collect();
                if !name.is_empty() && !lookups.contains(&name) && lookups.len() < LOOKUPS {
                    lookups.push(name);
                }
            }
        }
    }
    Reply {
        query,
        text: rest.trim().to_owned(),
        whole: whole.to_owned(),
        lookups,
    }
}

/// An exchange with one model.
struct Chat<'a> {
    state: &'a AppState,
    provider: &'a AiProvider,
    key: Option<&'a str>,
    system: String,
    turns: Vec<Turn>,
    usage: Usage,
}

/// Why there is no answer.
enum ChatError {
    Model(ModelError),
    Api(ApiError),
}

impl Chat<'_> {
    /// Asks, and looks up the names the model wants to know.
    async fn answer(&mut self, request: String, chain: &[LangTag]) -> Result<Reply, ChatError> {
        self.turns.push(Turn {
            role: "user",
            text: request,
        });
        for round in 0.. {
            let (text, usage) = self
                .state
                .ai
                .ask(
                    self.provider,
                    self.key,
                    &self.system,
                    &self.turns,
                    &Log::new(),
                )
                .await
                .map_err(ChatError::Model)?;
            self.usage.input_tokens += usage.input_tokens;
            self.usage.output_tokens += usage.output_tokens;
            let reply = read_reply(&text);
            self.turns.push(Turn {
                role: "assistant",
                text,
            });
            if reply.lookups.is_empty() || round >= LOOKUP_ROUNDS {
                return Ok(reply);
            }
            let mut found = look_up(self.state, &reply.lookups, chain)
                .await
                .map_err(ChatError::Api)?;
            if round + 1 == LOOKUP_ROUNDS {
                found += "\nNo more lookups: answer now with what you know. If something needed does not exist here, say so.";
            }
            self.turns.push(Turn {
                role: "user",
                text: found,
            });
        }
        unreachable!("the loop returns")
    }

    fn failed(&self, e: ChatError) -> ApiError {
        match e {
            ChatError::Api(e) => e,
            ChatError::Model(e) => {
                tracing::warn!(provider = %self.provider.name, model = %self.provider.model, error = %e, "language model failed");
                e.public(self.key.is_some())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// What the model is told
// ---------------------------------------------------------------------------

const VOCABULARY: &str = r#"You help people query an Olobase knowledge graph with SPARQL.

# Rules
- Standard SPARQL 1.1 SELECT, ASK or CONSTRUCT queries only. No updates, no SERVICE (there is no label service), no extensions of a particular engine.
- This is not Wikidata: never use wd:, wdt:, p:, ps:, pq: or Wikidata IDs from memory. Use only IDs listed below, given in the conversation or looked up.
- These prefixes are predefined; write no PREFIX lines for them: ob, obe, obd, obp, obv, obq, obr, obs, obno, obvn, obqn, obrn, rdf, rdfs, xsd, skos, schema, owl, geo.
- Give variables speaking names. Put LIMIT 100 on queries that can return many rows, unless the request asks for all or for a number.
- A condition of the request is required. A detail only to be shown may be missing for some items: put it in OPTIONAL, so that no item is lost.
- Return the items themselves (?item); the user sees their labels anyway. Add rdfs:label only when the query filters or sorts by it.

# Vocabulary
- obe:E5 is an item, obe:P1 a property, obe:S1 a schema. Classes: ob:Item, ob:Property, ob:Schema, ob:Statement.
- Items are always written with obe: (never ob:E5). Between subject and value a property is written with obd: or obp: (never obe:P1), also in paths: obd:P1+.
- rdfs:label, skos:altLabel (aliases) and schema:description have a language tag.
- obd:P1 goes from an entity straight to its best-ranked values. Use this unless qualifiers, references or ranks matter.
- obp:P1 goes to the statement node. On that node: obv:P1 main value, obq:P2 qualifier value, ob:rank (ob:PreferredRank, ob:NormalRank, ob:DeprecatedRank), ob:reference to a node with obr:P3 values, obvn:P1 to a quantity's node with ob:amount, ob:unit (an item), ob:lowerBound, ob:upperBound. The numbers belong together: `?item obp:P1 ?s . ?s obv:P1 ?value`.
- A property goes from the items of the schemas that list it to the value, not back. For what is true "at", "in" or "as" something (a date, a role), look for a qualifier.
- Languages. Showing a name in a language is not a condition: `OPTIONAL { ?item rdfs:label ?name . FILTER(LANG(?name) = "fr") }` keeps items without a French name. "Items with a French name" is a condition: the same without OPTIONAL. "Without a French name": FILTER NOT EXISTS. For "French, else English", put one OPTIONAL after the other with the same variable. Without a language in the request, do not filter by language.
- To search in a name, look at rdfs:label and skos:altLabel in all languages and ignore case: `FILTER(CONTAINS(LCASE(STR(?name)), "text in small letters"))`. Use SELECT DISTINCT then, as an item has several names.
- Only what is listed as a type is a type. A word like "doctor" may instead be the value of another property, such as an occupation.
- An unknown value is a blank node.
- Missing and "no value" are different. Missing, the usual case: nobody has entered anything. Find it with `FILTER NOT EXISTS { ?item obp:P1 ?s }`. "No value", rare: someone recorded that there is none, as the class obno: with the ID of the property that has none, on the entity and on its statement node. `?item a obno:P7, ob:Item` finds the entities without a P7.

# Values by datatype
- item, property: IRI (obe:E5). url: IRI. string, external_id: plain string. text: string with a language tag; compare with STR().
- quantity: xsd:decimal, without the unit.
- time: xsd:date, xsd:gYear, xsd:gYearMonth or xsd:dateTime, by precision, mixed in one property. For years use YEAR(?date).
- globe_coordinate: geo:wktLiteral "POINT(longitude latitude)".

# Examples
They come from another database, about films, where P901 is "instance of", P902 "director", P903 "length", P904 "filmed in", P905 "located in", P906 "cast member", P907 "character", P908 "start date", P909 "end date", P910 "head of studio", P911 "release date", E901 "film", E902 "Norway", E903 "Hamlet", E904 "a studio". Never use these IDs; take the way they are put together.
- Films released since 2010, with their length if known. The length is only shown, so it is OPTIONAL:
SELECT ?film ?length { ?film obd:P901 obe:E901 ; obd:P911 ?date . FILTER(YEAR(?date) >= 2010) OPTIONAL { ?film obd:P903 ?length } }
- Films shot in Norway. Places are inside other places, so follow "located in" any number of steps:
SELECT DISTINCT ?film { ?film obd:P904/obd:P905* obe:E902 }
- Who played Hamlet, and in which film? The character is a qualifier of the cast member:
SELECT ?actor ?film { ?film obp:P906 ?s . ?s obv:P906 ?actor ; obq:P907 obe:E903 }
- Films with a French title, showing it:
SELECT ?film ?title { ?film obd:P901 obe:E901 ; rdfs:label ?title . FILTER(LANG(?title) = "fr") }
- Who headed the studio in 1995? Former values are statements with dates:
SELECT ?person { obe:E904 obp:P910 ?s . ?s obv:P910 ?person ; obq:P908 ?from . FILTER(YEAR(?from) <= 1995) OPTIONAL { ?s obq:P909 ?to } FILTER(!BOUND(?to) || YEAR(?to) >= 1995) }
- Films with no director in the data, then films recorded as having none:
SELECT ?film { ?film obd:P901 obe:E901 . FILTER NOT EXISTS { ?film obp:P902 ?s } }
SELECT ?film { ?film obd:P901 obe:E901 ; a obno:P902 }
- Directors of more than five films, most films first:
SELECT ?director (COUNT(DISTINCT ?film) AS ?films) { ?film obd:P901 obe:E901 ; obd:P902 ?director } GROUP BY ?director HAVING(COUNT(DISTINCT ?film) > 5) ORDER BY DESC(?films)

# Looking names up
If the request names an item or property whose ID you do not know, answer with nothing but lines of this form, and you will get what was found:
LOOKUP: Istanbul
Use the plain dictionary form of the name, one per line, in the languages of the labels. Look up a type or class ("city" for "cities") unless it is listed below.

# Your answer
First the query in one ```sparql block, then a short explanation in plain words, one to three sentences, without headings. If the data model cannot answer the request, write no query and say what is missing."#;

fn quoted(s: &str) -> String {
    // Labels are data: keep them on one line and short.
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(120)
        .collect();
    format!("\"{}\"", s.replace('"', "'"))
}

fn label_of(labels: &BTreeMap<String, Value>, id: &str) -> String {
    labels
        .get(id)
        .and_then(|l| l["value"].as_str())
        .map(|l| format!(" {}", quoted(l)))
        .unwrap_or_default()
}

/// The vocabulary, the data model and the most used types. The same text for
/// the same data and language, so that providers can cache it.
async fn system_prompt(state: &AppState, chain: &[LangTag]) -> Result<String, ApiError> {
    let props = state.catalog.snapshot();
    let schemas = state.catalog.schemas();
    let type_property = state.catalog.type_property();
    let in_schemas: BTreeSet<PropertyId> = schemas
        .iter()
        .flat_map(|s| s.doc.fields.iter())
        .flat_map(|f| std::iter::once(f).chain(f.qualifiers.iter()))
        .filter_map(|f| f.property.to_string().parse().ok())
        .collect();
    let mut listed: Vec<PropertyId> = props.keys().copied().collect();
    // With too many: the type property and those in schemas, then the oldest.
    listed.sort_by_key(|p| {
        (
            Some(*p) != type_property,
            !in_schemas.contains(p),
            number(p),
        )
    });
    listed.truncate(PROPERTIES_LISTED);
    listed.sort_by_key(number);

    let types = match type_property {
        Some(p) => used_types(state, p).await,
        None => Vec::new(),
    };
    let shape = match type_property {
        Some(p) => shape(state, p, &listed).await,
        None => Arc::default(),
    };
    let subtype_property = state.catalog.subtype_property();
    let supertypes = match subtype_property {
        Some(p) => {
            let types = types.iter().filter_map(|t| t.parse().ok()).collect();
            store::supertypes_of(&state.pool, p, types).await?
        }
        None => BTreeMap::new(),
    };
    let supertypes: BTreeMap<String, Vec<String>> = supertypes
        .into_iter()
        .map(|(t, up)| (t.to_string(), up.iter().map(ToString::to_string).collect()))
        .collect();
    let mut ids: Vec<String> = listed.iter().map(ToString::to_string).collect();
    ids.extend(types.iter().cloned());
    ids.extend(supertypes.values().flatten().cloned());
    ids.extend(shape.types().map(str::to_owned));
    for s in schemas.iter() {
        ids.push(s.id.to_string());
        for items in s.doc.applies_to.iter().flat_map(|a| a.values()) {
            ids.extend(items.iter().map(ToString::to_string));
        }
    }
    let labels = labels_in(state, &ids, chain).await?;

    let mut out = VOCABULARY.to_owned();
    out += "\n\n# Properties (ID, key, label, datatype; write P1 as obd:P1)\n";
    for p in &listed {
        let info = &props[p];
        let id = p.to_string();
        out += &format!(
            "{id} {}{} {}\n",
            info.key.as_deref().unwrap_or("-"),
            label_of(&labels, &id),
            json!(info.datatype).as_str().unwrap_or_default(),
        );
    }
    if props.len() > listed.len() {
        out += &format!("… and {} more: look them up.\n", props.len() - listed.len());
    }
    if let Some(p) = type_property {
        out += &format!("\nThe type of an item is given by {p}: `?item obd:{p} obe:E…`.\n");
        if !types.is_empty() {
            out += "Types in use, most used first:";
            for t in &types {
                out += &format!(" obe:{t}{}", label_of(&labels, t));
                for (i, up) in supertypes.get(t).into_iter().flatten().enumerate() {
                    out += if i == 0 { " (subtype of" } else { "," };
                    out += &format!(" obe:{up}{}", label_of(&labels, up));
                }
                out += if supertypes.contains_key(t) {
                    ");"
                } else {
                    ";"
                };
            }
            out.push('\n');
        }
        // Said only where it matters: a longer path costs time.
        if let Some(sub) = subtype_property
            && (!supertypes.is_empty() || schemas.iter().any(|s| s.doc.include_subtypes))
        {
            out += &format!(
                "A type can be a subtype of others: obd:{sub} goes from the type to the more general one. An item of a subtype usually has only the subtype as its type. So for items of a type that has subtypes, write `?item obd:{p}/obd:{sub}* obe:E…`, with SELECT DISTINCT or COUNT(DISTINCT ?item), unless the request wants only the exact type.\n"
            );
        }
    }
    out += &shape.text(&labels);
    if !schemas.is_empty() {
        out += "\n# Schemas (which properties items of a type have)\n";
        for s in schemas.iter().take(50) {
            let id = s.id.to_string();
            out += &format!("{id}{}: items with", label_of(&labels, &id));
            for (p, items) in s.doc.applies_to.iter().flatten() {
                for e in items {
                    let e = e.to_string();
                    let path = match subtype_property.filter(|_| s.doc.include_subtypes) {
                        Some(sub) => format!("/obd:{sub}*"),
                        None => String::new(),
                    };
                    out += &format!(" obd:{p}{path} obe:{e}{}", label_of(&labels, &e));
                }
            }
            out += "; fields";
            for f in &s.doc.fields {
                out += &format!(" {}", f.property);
                if !f.qualifiers.is_empty() {
                    let q: Vec<_> = f
                        .qualifiers
                        .iter()
                        .map(|q| q.property.to_string())
                        .collect();
                    out += &format!(" (qualifiers {})", q.join(", "));
                }
            }
            out.push('\n');
        }
    }
    Ok(out)
}

/// How the data is connected: only IDs of types and properties, no items
/// and no values.
#[derive(Debug, Default)]
struct Shape {
    /// Type, property, type of the value (none: not an item with a type);
    /// most used first.
    links: Vec<(String, String, Option<String>)>,
    /// Property, and a qualifier on its statements; most used first.
    qualifiers: Vec<(String, String)>,
}

impl Shape {
    const TYPES: usize = 25;
    const PROPERTIES: usize = 15;
    const TARGETS: usize = 4;

    /// The types it mentions.
    fn types(&self) -> impl Iterator<Item = &str> {
        self.links
            .iter()
            .flat_map(|(a, _, b)| std::iter::once(a.as_str()).chain(b.as_deref()))
    }

    /// Properties that lead from a value on to the next, like "located in".
    fn chains(&self) -> BTreeSet<&str> {
        let starts: BTreeSet<(&str, &str)> = self
            .links
            .iter()
            .map(|(a, p, _)| (a.as_str(), p.as_str()))
            .collect();
        self.links
            .iter()
            .filter(|(_, p, b)| b.as_deref().is_some_and(|b| starts.contains(&(b, p))))
            .map(|(_, p, _)| p.as_str())
            .collect()
    }

    fn text(&self, labels: &BTreeMap<String, Value>) -> String {
        /// A property and the types of its values.
        type Link<'a> = (&'a str, Vec<&'a str>);
        let mut types: Vec<(&str, Vec<Link>)> = Vec::new();
        for (a, p, b) in &self.links {
            let i = types.iter().position(|(t, _)| t == a).unwrap_or_else(|| {
                types.push((a, Vec::new()));
                types.len() - 1
            });
            let properties = &mut types[i].1;
            let j = properties
                .iter()
                .position(|(q, _)| q == p)
                .unwrap_or_else(|| {
                    properties.push((p, Vec::new()));
                    properties.len() - 1
                });
            let targets = &mut properties[j].1;
            targets.extend(b.as_deref());
        }
        if types.is_empty() {
            return String::new();
        }
        let named = |prefix: &str, id: &str| format!("{prefix}:{id}{}", label_of(labels, id));
        let mut out = "\n# How the data is connected (the properties that items of a type really have, → the types of their values)\n".to_owned();
        types.truncate(Self::TYPES);
        for (t, mut properties) in types {
            properties.truncate(Self::PROPERTIES);
            // Counts change all the time; the text should not.
            properties.sort_by_key(|(p, _)| p[1..].parse::<u64>().unwrap_or(u64::MAX));
            let list: Vec<String> = properties
                .into_iter()
                .map(|(p, mut targets)| {
                    targets.truncate(Self::TARGETS);
                    targets.sort_unstable();
                    let targets: Vec<String> = targets.iter().map(|b| named("obe", b)).collect();
                    let arrow = if targets.is_empty() { "" } else { " → " };
                    format!("{}{arrow}{}", named("obd", p), targets.join(" or "))
                })
                .collect();
            out += &format!("{}: {}\n", named("obe", t), list.join("; "));
        }
        let mut qualifiers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (p, q) in &self.qualifiers {
            qualifiers.entry(p).or_default().push(q);
        }
        if !qualifiers.is_empty() {
            out += "Qualifiers in use, on the statements of:\n";
            for (p, mut list) in qualifiers {
                list.truncate(Self::PROPERTIES);
                list.sort_unstable();
                let list: Vec<String> = list.iter().map(|q| named("obq", q)).collect();
                out += &format!("{}: {}\n", named("obp", p), list.join(", "));
            }
        }
        for p in self.chains() {
            out += &format!(
                "{} goes on from value to value: obd:{p}+ also finds what is several steps away. Use it unless only the next step is meant.\n",
                named("obd", p)
            );
        }
        out
    }
}

/// The shape of the data, asked again every few minutes. Empty when the
/// engine cannot say in time; the model then works without it.
async fn shape(state: &AppState, type_property: PropertyId, listed: &[PropertyId]) -> Arc<Shape> {
    const KEEP: Duration = Duration::from_secs(600);
    const LIMIT: Duration = Duration::from_secs(10);
    let mut kept = state.ai.shape.lock().await;
    if let Some((at, shape)) = &*kept
        && at.elapsed() < KEEP
    {
        return shape.clone();
    }
    let values =
        |prefix: &str| -> String { listed.iter().map(|p| format!(" {prefix}:{p}")).collect() };
    let links = format!(
        "SELECT ?a ?p ?b (COUNT(?s) AS ?n) WHERE {{ VALUES ?p {{{} }} ?s ?p ?o . ?s obd:{type_property} ?a . OPTIONAL {{ ?o obd:{type_property} ?b }} }} GROUP BY ?a ?p ?b ORDER BY DESC(?n) ?a ?p ?b LIMIT 1500",
        values("obd")
    );
    let qualifiers = format!(
        "SELECT ?a ?b (COUNT(?s) AS ?n) WHERE {{ VALUES ?b {{{} }} ?s ?b ?v . ?x ?a ?s }} GROUP BY ?a ?b ORDER BY DESC(?n) ?a ?b LIMIT 500",
        values("obq")
    );
    let (links, qualifiers) =
        tokio::join!(run(state, &links, LIMIT), pairs(state, &qualifiers, LIMIT));
    let ns = olobase_core::rdf::Namespaces::new(&state.base_iri);
    let id = |iri: &str, ns: &str| {
        let id = iri.strip_prefix(ns)?;
        id.parse::<EntityId>().ok().map(|_| id.to_owned())
    };
    let rows = match &links {
        Some(Ok(v)) => v["results"]["bindings"].as_array(),
        _ => None,
    };
    let type_property = type_property.to_string();
    let shape = Arc::new(Shape {
        links: rows
            .into_iter()
            .flatten()
            .filter_map(|r| {
                let value = |v: &str, ns: &str| id(r[v]["value"].as_str()?, ns);
                let b = value("b", &ns.entity);
                Some((value("a", &ns.entity)?, value("p", &ns.direct)?, b))
            })
            .filter(|(_, p, _)| *p != type_property)
            .collect(),
        qualifiers: qualifiers
            .iter()
            .filter_map(|(p, q)| Some((id(p, &ns.prop)?, id(q, &ns.qualifier)?)))
            .collect(),
    });
    // Still empty: there may be data in a moment. No answer in time: do not
    // let every question wait for it.
    if !shape.links.is_empty() || rows.is_none() {
        *kept = Some((Instant::now(), shape.clone()));
    }
    shape
}

fn number(p: &PropertyId) -> u64 {
    p.to_string()[1..].parse().unwrap_or(u64::MAX)
}

/// The items most used as types. A help, not a must: without an answer in
/// time the model looks types up.
async fn used_types(state: &AppState, type_property: PropertyId) -> Vec<String> {
    let query = format!(
        "SELECT ?type (COUNT(?item) AS ?n) WHERE {{ ?item obd:{type_property} ?type }} GROUP BY ?type ORDER BY DESC(?n) ?type LIMIT 40"
    );
    let Some(Ok(body)) = run(state, &query, Duration::from_secs(5)).await else {
        return Vec::new();
    };
    let entity = olobase_core::rdf::Namespaces::new(&state.base_iri).entity;
    body["results"]["bindings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| {
            b["type"]["value"]
                .as_str()?
                .strip_prefix(&entity)
                .map(str::to_owned)
        })
        .collect()
}

/// The entities a query mentions (`obe:E5`, `obd:P1` …), without doubles.
fn entities_in(query: &str) -> BTreeSet<EntityId> {
    query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '_'))
        .filter_map(|t| t.split_once(':'))
        .filter(|(prefix, _)| prefix.starts_with("ob"))
        .filter_map(|(_, id)| id.parse().ok())
        .collect()
}

/// The names of the items a query mentions (properties may be listed
/// already, but not all of them always are).
async fn mentioned(state: &AppState, query: &str, chain: &[LangTag]) -> Result<String, ApiError> {
    let ids: Vec<String> = entities_in(query)
        .iter()
        .map(ToString::to_string)
        .take(200)
        .collect();
    if ids.is_empty() {
        return Ok(String::new());
    }
    let labels = labels_in(state, &ids, chain).await?;
    let mut out = "\n\nIn this query:".to_owned();
    for id in &ids {
        out += &format!(" {id}{};", label_of(&labels, id));
    }
    Ok(out)
}

/// What the search finds for each name.
async fn look_up(
    state: &AppState,
    names: &[String],
    chain: &[LangTag],
) -> Result<String, ApiError> {
    let mut out = "Found:\n".to_owned();
    for name in names {
        let found = crate::search::search(
            &state.pool,
            state.search.as_ref(),
            crate::search::SearchQuery {
                text: name.clone(),
                kind: None,
                langs: chain.to_vec(),
                limit: 6,
                offset: 0,
                types: None,
                exclude: Vec::new(),
                type_property: None,
                facets: Vec::new(),
            },
        )
        .await?;
        out += &format!("{}:", quoted(name));
        if found.hits.is_empty() {
            out += " nothing\n";
            continue;
        }
        let ids: Vec<String> = found.hits.iter().map(|h| h.id.to_string()).collect();
        let labels = labels_in(state, &ids, chain).await?;
        let descriptions = crate::store::terms(&state.pool, &ids, "description").await?;
        for id in &ids {
            // Properties without: which prefix is right depends on the use.
            let prefix = if id.starts_with('E') { "obe:" } else { "" };
            out += &format!(" {prefix}{id}{}", label_of(&labels, id));
            if let Some((_, d)) = descriptions
                .get(id)
                .and_then(|m| olobase_core::lang::pick(m, chain))
            {
                out += &format!(" ({})", quoted(d));
            }
            out.push(';');
        }
        out.push('\n');
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Checking a query
// ---------------------------------------------------------------------------

/// What a query that works gives.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Found {
    Something,
    /// No rows. An `ASK` that says no is an answer.
    Nothing,
}

/// Whether the query can work: `Some(Err(problem))` if not, `None` if that
/// is not known (no engine, or it needs longer than a check may take).
async fn check_query(
    state: &AppState,
    query: &str,
) -> Result<Option<Result<Found, String>>, ApiError> {
    if crate::sparql::uses_service(query) {
        return Ok(Some(Err("SERVICE is not allowed here".into())));
    }
    if let Some(problem) = misused_names(query, state.catalog.type_property()) {
        return Ok(Some(Err(problem)));
    }
    let ids: Vec<String> = entities_in(query).iter().map(ToString::to_string).collect();
    let known: Vec<String> = sqlx::query_scalar("SELECT id FROM entity WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_all(&state.pool)
        .await?;
    let unknown: Vec<&str> = ids
        .iter()
        .filter(|id| !known.contains(id))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Ok(Some(Err(format!("{} does not exist", unknown.join(", ")))));
    }
    Ok(run(state, query, Duration::from_secs(10)).await.map(|r| {
        r.map(|v| match v["results"]["bindings"].as_array() {
            Some(rows) if rows.is_empty() => Found::Nothing,
            _ => Found::Something,
        })
    }))
}

/// The query without strings, full IRIs and comments, which may contain
/// anything.
fn names_only(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(c) = rest.chars().next() {
        let skip = match c {
            '#' => rest.find('\n').unwrap_or(rest.len()),
            '"' | '\'' => string_length(rest, c),
            // Also "less than", which no `>` follows without a space or quote.
            '<' => rest
                .find(|c: char| c == '>' || c.is_whitespace() || c == '"')
                .filter(|i| rest[*i..].starts_with('>'))
                .map_or(0, |i| i + 1),
            _ => 0,
        };
        if skip > 0 {
            out.push(' ');
            rest = &rest[skip..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// The bytes of the string literal that `s` starts with, quotes included.
fn string_length(s: &str, quote: char) -> usize {
    let long: String = [quote; 3].iter().collect();
    let end = if s.starts_with(&long) {
        &long[..]
    } else {
        &long[..1]
    };
    let mut i = end.len();
    while i < s.len() {
        if s[i..].starts_with(end) {
            return i + end.len();
        }
        let mut chars = s[i..].chars();
        let c = chars.next().unwrap_or_default();
        i += c.len_utf8();
        if c == '\\' {
            i += chars.next().map_or(0, char::len_utf8);
        }
    }
    s.len()
}

/// The prefixes that take a property ID.
const PROPERTY_PREFIXES: [&str; 9] = [
    "obd", "obp", "obv", "obq", "obr", "obno", "obvn", "obqn", "obrn",
];

/// The names with a prefix in a query, with the text around them.
fn prefixed(names: &str) -> impl Iterator<Item = (&str, &str, &str, &str)> {
    let part = |c: char| c.is_alphanumeric() || matches!(c, ':' | '_' | '-');
    let mut end = 0;
    std::iter::from_fn(move || {
        let start = end + names[end..].find(part)?;
        end = names[start..]
            .find(|c| !part(c))
            .map_or(names.len(), |i| start + i);
        Some((start, end))
    })
    .filter_map(move |(start, end)| {
        let (prefix, local) = names[start..end].split_once(':')?;
        Some((&names[..start], prefix, local, &names[end..]))
    })
}

/// Whether the text ends with `a` or `rdf:type` in the place of a property.
fn after_type(before: &str) -> bool {
    let trimmed = before.trim_end();
    trimmed.len() < before.len()
        && trimmed
            .rsplit(char::is_whitespace)
            .next()
            .is_some_and(|word| word == "a" || word == "rdf:type")
}

/// Names no data can have, such as `ob:E5` for `obe:E5`. The engine accepts
/// them and finds nothing.
fn misused_names(query: &str, type_property: Option<PropertyId>) -> Option<String> {
    let names = names_only(query);
    // Prefixes of the query's own may mean something else.
    if names.to_ascii_lowercase().contains("prefix ob") {
        return None;
    }
    let mut problems: Vec<String> = Vec::new();
    for (before, prefix, local, after) in prefixed(&names) {
        let entity = local.parse::<EntityId>().is_ok();
        let property = local.parse::<PropertyId>().is_ok();
        let problem = if prefix == "ob" && property {
            format!("ob:{local} does not exist: write obd:{local} between subject and value")
        } else if prefix == "ob" && entity {
            format!("ob:{local} does not exist: write obe:{local}")
        } else if prefix == "obe" && !entity {
            format!("obe:{local} is not an ID: obe: takes one ID, as in obe:E5")
        } else if prefix == "obe"
            && property
            && (before.ends_with(['^', '/', '|']) || after.starts_with(['+', '*', '/', '|']))
        {
            format!("obe:{local} cannot stand in a path: write obd:{local}")
        } else if prefix == "obe" && local.starts_with('E') && after_type(before) {
            format!(
                "`a obe:{local}` finds nothing: `a` is only for classes such as ob:Item; the type of an item is the value of a property{}",
                type_property.map_or(String::new(), |p| format!(", so write obd:{p} obe:{local}"))
            )
        } else if PROPERTY_PREFIXES.contains(&prefix) && !property {
            format!(
                "{prefix}:{local} is not a property: {prefix}: takes one property ID, as in {prefix}:P1; items are written obe:E5"
            )
        } else {
            continue;
        };
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }
    problems.truncate(8);
    (!problems.is_empty()).then(|| problems.join(". "))
}

/// Facts about the data that can explain why a query finds nothing: where
/// its items are used as values, which types have its properties, and which
/// qualifiers their statements have. What the engine does not say in time
/// is left out.
async fn why_empty(state: &AppState, query: &str, chain: &[LangTag]) -> Result<String, ApiError> {
    const EACH: usize = 6;
    const LIMIT: Duration = Duration::from_secs(4);
    let names = names_only(query);
    let mut used: BTreeMap<&str, BTreeSet<PropertyId>> = BTreeMap::new();
    let mut items = BTreeSet::new();
    for (_, prefix, local, _) in prefixed(&names) {
        if let Ok(p) = local.parse::<PropertyId>() {
            used.entry(prefix).or_default().insert(p);
        } else if prefix == "obe" && local.starts_with('E') {
            items.insert(local.to_owned());
        }
    }
    let of = |prefix: &str| used.get(prefix).cloned().unwrap_or_default();
    let (direct, statements) = (of("obd"), of("obp"));
    let type_property = state.catalog.type_property();

    let mut out = String::new();
    // With a variable for the property, any statement can be meant.
    if !statements.is_empty() {
        for prefix in ["obv", "obvn", "obno"] {
            for p in of(prefix).difference(&statements) {
                out += &format!(
                    "\n- {prefix}:{p} is only on the statements that obp:{p} leads to, and the query has no obp:{p}."
                );
            }
        }
    }

    if used.contains_key("obno") {
        out += "\n- obno: finds only what someone recorded as having no value. Where the information is just missing, use FILTER NOT EXISTS { ?item obp:P1 ?s } with the property's ID.";
    }

    let values = |prefix: &str, ids: Vec<String>| -> String {
        ids.iter().map(|id| format!(" {prefix}:{id}")).collect()
    };
    let items: Vec<String> = items.into_iter().take(EACH).collect();
    let used_as = async {
        if items.is_empty() {
            return Vec::new();
        }
        let q = format!(
            "SELECT DISTINCT ?a ?b WHERE {{ VALUES ?a {{{} }} ?s ?b ?a }}",
            values("obe", items.clone())
        );
        pairs(state, &q, LIMIT).await
    };
    let properties: Vec<String> = direct
        .union(&statements)
        .filter(|p| Some(**p) != type_property)
        .take(EACH)
        .map(ToString::to_string)
        .collect();
    let types = async {
        let Some(t) = type_property.filter(|_| !properties.is_empty()) else {
            return Vec::new();
        };
        let q = format!(
            "SELECT ?a ?b (COUNT(?s) AS ?n) WHERE {{ VALUES ?a {{{} }} ?s ?a ?v . ?s obd:{t} ?b }} GROUP BY ?a ?b ORDER BY DESC(?n) LIMIT 30",
            values("obd", properties.clone())
        );
        pairs(state, &q, LIMIT).await
    };
    let qualifiers = async {
        if statements.is_empty() {
            return Vec::new();
        }
        let ids = statements.iter().take(EACH).map(ToString::to_string);
        let q = format!(
            "SELECT DISTINCT ?a ?b WHERE {{ VALUES ?a {{{} }} ?s ?a ?statement . ?statement ?b ?v }}",
            values("obp", ids.collect())
        );
        pairs(state, &q, LIMIT).await
    };
    let (used_as, types, qualifiers) = tokio::join!(used_as, types, qualifiers);

    let ns = olobase_core::rdf::Namespaces::new(&state.base_iri);
    // Pairs of IDs, for the IRIs that are in these namespaces.
    let ids = |found: Vec<(String, String)>, a: &str, b: &str| -> Vec<(String, String)> {
        let id = |iri: &str, ns: &str| {
            let id = iri.strip_prefix(ns)?;
            id.parse::<EntityId>().ok().map(|_| id.to_owned())
        };
        let both = |(x, y): (String, String)| Some((id(&x, a)?, id(&y, b)?));
        found.into_iter().filter_map(both).collect()
    };
    let types_of = ids(types, &ns.direct, &ns.entity);
    // Only when the engine has answered, with all there is.
    if !types_of.is_empty() && types_of.len() < 30 {
        for p in properties
            .iter()
            .filter(|p| types_of.iter().all(|(a, _)| a != *p))
        {
            out += &format!(
                "\n- No item of any type has a value for obd:{p}. If the request asks for it only \"if known\", put it in OPTIONAL."
            );
        }
    }
    let sections = [
        (
            "obe",
            "is the value of",
            "obd",
            ids(used_as, &ns.entity, &ns.direct),
        ),
        ("obd", "is a property of items of the type", "obe", types_of),
        (
            "obp",
            "has statements with the qualifiers",
            "obq",
            ids(qualifiers, &ns.prop, &ns.qualifier),
        ),
    ];
    let all: BTreeSet<String> = sections
        .iter()
        .flat_map(|s| &s.3)
        .flat_map(|(a, b)| [a.clone(), b.clone()])
        .collect();
    let labels = labels_in(state, &all.into_iter().collect::<Vec<_>>(), chain).await?;
    for (prefix, says, other, found) in &sections {
        let mut by_first: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (a, b) in found {
            by_first.entry(a).or_default().push(b);
        }
        for (a, list) in by_first {
            out += &format!("\n- {prefix}:{a}{} {says}", label_of(&labels, a));
            for b in list.iter().take(8) {
                out += &format!(" {other}:{b}{};", label_of(&labels, b));
            }
        }
    }
    if !out.is_empty() {
        out.insert_str(0, " In the data:");
    }
    Ok(out)
}

/// The IRIs `?a` and `?b` of each row; none without an answer in time.
async fn pairs(state: &AppState, query: &str, limit: Duration) -> Vec<(String, String)> {
    let Some(Ok(body)) = run(state, query, limit).await else {
        return Vec::new();
    };
    let rows = body["results"]["bindings"].as_array();
    rows.into_iter()
        .flatten()
        .filter_map(|r| {
            let iri = |v: &str| r[v]["value"].as_str().map(str::to_owned);
            Some((iri("a")?, iri("b")?))
        })
        .collect()
}

/// Runs a query for the server's own use. `None`: no engine, not reachable
/// or not done in time. The result is `null` when it is large or not JSON.
async fn run(state: &AppState, query: &str, limit: Duration) -> Option<Result<Value, String>> {
    let qlever = state.qlever.as_ref()?;
    let ns = olobase_core::rdf::Namespaces::new(&state.base_iri);
    let full = format!("{}{query}", crate::sparql::prologue(&ns));
    // CONSTRUCT has no JSON results; the engine then picks its own format.
    let accept = "application/sparql-results+json, text/turtle;q=0.5";
    let work = async {
        let res = qlever.query(&full, accept).await.ok()?;
        let ok = (200..300).contains(&res.status);
        let client_error = (400..500).contains(&res.status);
        let body = axum::body::to_bytes(res.body, 1 << 20)
            .await
            .unwrap_or_default();
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if ok {
            Some(Ok(v))
        } else if client_error {
            let message = v["exception"].as_str().map(str::to_owned);
            Some(Err(
                message.unwrap_or_else(|| "the query engine refused it".into())
            ))
        } else {
            None
        }
    };
    tokio::time::timeout(limit, work).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies() {
        let r = read_reply("```sparql\nSELECT * {}\n```\nAll of it.\n```\nother\n```");
        assert_eq!(r.query.as_deref(), Some("SELECT * {}\n"));
        assert_eq!(r.text, "All of it.");
        let r = read_reply("I need names.\n- LOOKUP: Istanbul\nLOOKUP: \"city\"\nLOOKUP: city");
        assert_eq!(r.query, None);
        assert_eq!(r.lookups, ["Istanbul", "city"]);
        // An unfinished block is no query.
        assert_eq!(read_reply("```sparql\nSELECT").query, None);
        // A query wins over lookups.
        assert!(read_reply("LOOKUP: x\n```\nASK {}\n```").lookups.is_empty());
    }

    #[test]
    fn anthropic_answers() {
        let v = json!({ "stop_reason": "end_turn",
            "content": [{ "type": "thinking", "thinking": "" }, { "type": "text", "text": "hi" }],
            "usage": { "input_tokens": 3, "cache_read_input_tokens": 100, "output_tokens": 5 } });
        let (text, usage) = read_anthropic(&v).unwrap();
        assert_eq!(
            (text.as_str(), usage.input_tokens, usage.output_tokens),
            ("hi", 103, 5)
        );
        let stopped = |r: &str| read_anthropic(&json!({ "stop_reason": r, "content": [] }));
        assert!(matches!(stopped("refusal"), Err(ModelError::Refused)));
        assert!(matches!(stopped("max_tokens"), Err(ModelError::CutOff)));
        assert!(matches!(stopped("end_turn"), Err(ModelError::Empty)));
    }

    #[test]
    fn openai_answers() {
        let answer = |text: &str, why: &str| {
            read_openai(
                &json!({ "choices": [{ "finish_reason": why, "message": { "content": text } }],
                                 "usage": { "prompt_tokens": 7, "completion_tokens": 2 } }),
            )
        };
        assert_eq!(answer("<think>hm</think>hi", "stop").unwrap().0, "hi");
        assert!(matches!(answer("hi", "length"), Err(ModelError::CutOff)));
    }

    #[test]
    fn finds_entities() {
        let ids: Vec<String> = entities_in(
            "?x obd:P1/obd:P2 obe:E5 ; rdfs:label ?l . ?x obv:P1 ob:Item . FILTER(?x!=obe:E5)",
        )
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(ids.len(), 3, "{ids:?}");
    }

    #[test]
    fn describes_the_shape_of_the_data() {
        let link = |a: &str, p: &str, b: &str| {
            let b = (!b.is_empty()).then(|| b.to_owned());
            (a.to_owned(), p.to_owned(), b)
        };
        let shape = Shape {
            links: vec![
                link("E1", "P10", "E2"),
                link("E1", "P3", ""),
                link("E2", "P10", "E3"),
                link("E1", "P10", "E4"),
            ],
            qualifiers: vec![("P10".into(), "P5".into())],
        };
        let labels = BTreeMap::from([("P10".to_owned(), json!({ "value": "located in" }))]);
        let text = shape.text(&labels);
        for line in [
            "obe:E1: obd:P3; obd:P10 \"located in\" → obe:E2 or obe:E4\n",
            "obe:E2: obd:P10 \"located in\" → obe:E3\n",
            "obp:P10 \"located in\": obq:P5\n",
            "obd:P10 \"located in\" goes on from value to value: obd:P10+",
        ] {
            assert!(text.contains(line), "{line}: {text}");
        }
        assert_eq!(shape.chains().len(), 1);
        assert_eq!(Shape::default().text(&labels), "");
    }

    #[test]
    fn finds_misused_names() {
        let p1 = "P1".parse().ok();
        let problem = |q: &str| misused_names(q, p1).unwrap_or_default();
        for a in ["a", "rdf:type"] {
            assert!(
                problem(&format!("{{ ?i {a} obe:E3 ; obd:P2 ?x }}"))
                    .contains("write obd:P1 obe:E3")
            );
        }
        assert!(problem("{ ?i obd:P1 ob:E6 }").contains("write obe:E6"));
        assert!(problem("{ ?i ob:P1 ?x }").contains("write obd:P1"));
        assert!(problem("{ ?i obd:E6 ?x }").contains("obd:E6 is not a property"));
        assert!(problem("{ ?i obd:P16obe:E36 }").contains("obd:P16obe:E36"));
        for path in ["obe:P2*", "obd:P1/obe:P2", "^obe:P2", "obe:P2+"] {
            assert!(
                problem(&format!("{{ ?i {path} obe:E1 }}")).contains("write obd:P2"),
                "{path}"
            );
        }
        for fine in [
            "{ ?i ?a obe:E3 . ?i a ?t }",
            "{ ?i obd:P1/obd:P2* obe:E5; a ob:Item, obno:P3 . ?s ob:rank ob:NormalRank; obv:P1 ?v; obq:P2 ?q }",
            "{ obe:P2 rdfs:label ?l . ?i ?p ?v } VALUES ?p { obd:P1 obd:P2 }",
            "{ ?i rdfs:label \"ob:E5 \\\" ob:E6\" ; skos:altLabel '''it's ob:E7''' } # ob:E8",
            "{ ?i ?p <https://x.org/ob:E5> . FILTER(?n < 5 && ?n>3) }",
            "PREFIX ob: <https://other.example/> SELECT * { ?i a ob:E5 }",
            "{ ?i rdfs:label \"unfinished ob:E5",
        ] {
            assert_eq!(misused_names(fine, p1), None, "{fine}");
        }
        // What follows a comparison is still read.
        assert!(misused_names("{ FILTER(?a<?b) ?i obd:P1 ob:E6 }", p1).is_some());
    }

    #[test]
    fn limits_each_user() {
        let l = AiLimit::new(2);
        let now = Instant::now();
        assert_eq!(l.take("a", now), Ok(()));
        assert_eq!(l.take("a", now), Ok(()));
        assert!(
            l.take("a", now + Duration::from_secs(600))
                .is_err_and(|s| s > 2990 && s <= 3001)
        );
        assert_eq!(l.take("b", now), Ok(()));
        assert_eq!(l.take("a", now + AiLimit::HOUR), Ok(()));
    }
}

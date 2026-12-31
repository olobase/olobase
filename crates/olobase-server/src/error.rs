//! HTTP error responses: `{ "error": { "code", "message", … } }`.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use olobase_core::ValidationError;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    /// 400 with a specific error code (e.g. `update_not_allowed`).
    #[error("{message}")]
    Rejected { code: &'static str, message: String },
    /// 503: an optional backend (QLever) is not configured or not reachable.
    #[error("{0}")]
    Unavailable(String),
    /// 503: PostgreSQL search was stopped at `OLOBASE_SEARCH_TIMEOUT`.
    #[error("the search took too long and was stopped; try a longer or less common word")]
    SearchTimeout,
    /// 503: sorting a list was stopped after its time limit.
    #[error(
        "there are too many entries to sort in time; list them without sorting, or use the search"
    )]
    SortTimeout,
    #[error("authentication required")]
    Unauthorized,
    #[error("invalid credentials")]
    InvalidCredentials,
    /// 429: too many failed logins from this address.
    #[error("too many failed attempts; try again in {0} seconds")]
    TooManyAttempts(u64),
    /// 429: this user's requests to language models are used up for now.
    #[error("too many requests; try again in {0} seconds")]
    TooManyRequests(u64),
    /// 502: the language model failed.
    #[error("{0}")]
    Model(String),
    /// 403: this model needs an API key of the user's own, and there is none
    /// (that can be read).
    #[error("{0}")]
    AiKey(String),
    /// 403: signed in, but this needs the built-in admin.
    #[error("only an admin may do this")]
    AdminOnly,
    /// 403: only the built-in admin account has a password here.
    #[error("only the built-in admin account has a password here")]
    NoPassword,
    /// 403: the current password sent with a new one is wrong. Not a 401:
    /// the session itself is fine.
    #[error("the current password is wrong")]
    WrongPassword,
    /// 403: signed in, but the membership awaits an admin's approval.
    #[error("your membership is waiting for an admin's approval")]
    MembershipPending,
    /// 403: signed in, but the member is suspended.
    #[error("your membership is suspended")]
    MemberSuspended,
    /// 404: no admin password is configured.
    #[error("password login is not enabled on this server")]
    LoginDisabled,
    #[error("{0} not found")]
    NotFound(String),
    /// 410: the entity was deleted; its history can still be read.
    #[error("{id} was deleted in revision {rev}")]
    Gone {
        id: String,
        rev: u64,
        deleted_by: Option<String>,
        deleted_at: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// 409: other entities link to the entity being deleted.
    #[error("{id} is used by {} other entities; remove those links first", .linked_from.len())]
    EntityInUse {
        id: String,
        linked_from: Vec<String>,
    },
    /// 409: restore of an entity that is not deleted.
    #[error("{0} is not deleted")]
    NotDeleted(String),
    #[error("document has {}", validation_count(.0.len()))]
    Validation(Vec<ValidationError>),
    #[error("the entity changed since revision {base_rev}; current revision is {current_rev}")]
    EditConflict { base_rev: u64, current_rev: u64 },
    /// 409: an update based on an older revision could not be merged with
    /// the current one: both changed the same parts differently.
    #[error("{} changed both here and in the current revision {current_rev}", parts(.conflicts.len()))]
    MergeConflict {
        current_rev: u64,
        conflicts: Vec<olobase_core::Conflict>,
        /// Merged so far; our side in each conflicting part.
        merged: Box<olobase_core::EntityDoc>,
    },
    /// 409: updates in a batch that could not be merged.
    #[error("{} of the batch changed since their base revision and could not be merged", entities(.0.len()))]
    BatchConflict(Vec<EntryConflict>),
    /// 413: the request body is larger than the server reads.
    #[error("{0}")]
    TooLarge(String),
    /// 409: a concurrent write created the same new property key. The API
    /// retries, so clients see this only if it keeps happening.
    #[error("the property key `{0}` was created by another write; try again")]
    KeyConflict(String),
    /// 409: one schema report is made at a time.
    #[error("another check of all items is running; try again when it is done")]
    ReportRunning,
    #[error("internal error")]
    Internal(#[from] InternalError),
}

/// One update of a batch that conflicts with the current revision.
#[derive(Debug, serde::Serialize)]
pub struct EntryConflict {
    /// Position in the request's `entities`.
    pub index: usize,
    pub id: olobase_core::EntityId,
    pub current_rev: u64,
    pub conflicts: Vec<olobase_core::Conflict>,
}

/// Errors that are logged but not shown to clients.
#[derive(Debug, thiserror::Error)]
pub enum InternalError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        ApiError::Internal(e.into())
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError::Internal(e.into())
    }
}

impl ApiError {
    /// A single validation error not tied to a document path.
    pub fn violation(path: &str, code: &'static str, message: impl Into<String>) -> Self {
        ApiError::Validation(vec![ValidationError {
            path: path.into(),
            statement_id: None,
            code,
            message: message.into(),
            params: Default::default(),
        }])
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        let (status, body) = match self {
            ApiError::BadRequest(_) => (
                StatusCode::BAD_REQUEST,
                json!({ "code": "bad_request", "message": message }),
            ),
            ApiError::Rejected { code, .. } => (
                StatusCode::BAD_REQUEST,
                json!({ "code": code, "message": message }),
            ),
            ApiError::Unavailable(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "code": "unavailable", "message": message }),
            ),
            ApiError::SearchTimeout => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "code": "search_timeout", "message": message }),
            ),
            ApiError::SortTimeout => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "code": "sort_timeout", "message": message }),
            ),
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                json!({ "code": "unauthorized", "message": message }),
            ),
            ApiError::InvalidCredentials => (
                StatusCode::UNAUTHORIZED,
                json!({ "code": "invalid_credentials", "message": message }),
            ),
            ApiError::TooManyAttempts(secs) => (
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "code": "too_many_attempts", "message": message, "retry_after": secs }),
            ),
            ApiError::TooManyRequests(secs) => (
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "code": "too_many_requests", "message": message, "retry_after": secs }),
            ),
            ApiError::Model(_) => (
                StatusCode::BAD_GATEWAY,
                json!({ "code": "model_error", "message": message }),
            ),
            ApiError::AiKey(_) => (
                StatusCode::FORBIDDEN,
                json!({ "code": "ai_key_required", "message": message }),
            ),
            ApiError::NoPassword => (
                StatusCode::FORBIDDEN,
                json!({ "code": "admin_only", "message": message }),
            ),
            ApiError::WrongPassword => (
                StatusCode::FORBIDDEN,
                json!({ "code": "wrong_password", "message": message }),
            ),
            ApiError::AdminOnly => (
                StatusCode::FORBIDDEN,
                json!({ "code": "admin_only", "message": message }),
            ),
            ApiError::MembershipPending => (
                StatusCode::FORBIDDEN,
                json!({ "code": "membership_pending", "message": message }),
            ),
            ApiError::MemberSuspended => (
                StatusCode::FORBIDDEN,
                json!({ "code": "member_suspended", "message": message }),
            ),
            ApiError::LoginDisabled => (
                StatusCode::NOT_FOUND,
                json!({ "code": "login_disabled", "message": message }),
            ),
            ApiError::NotFound(_) => (
                StatusCode::NOT_FOUND,
                json!({ "code": "not_found", "message": message }),
            ),
            ApiError::Gone {
                id,
                rev,
                deleted_by,
                deleted_at,
            } => (
                StatusCode::GONE,
                json!({ "code": "entity_deleted", "message": message, "id": id, "rev": rev,
                        "deleted_by": deleted_by, "deleted_at": deleted_at }),
            ),
            ApiError::EntityInUse { linked_from, .. } => (
                StatusCode::CONFLICT,
                json!({ "code": "entity_in_use", "message": message, "linked_from": linked_from }),
            ),
            ApiError::NotDeleted(_) => (
                StatusCode::CONFLICT,
                json!({ "code": "not_deleted", "message": message }),
            ),
            ApiError::Validation(violations) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "code": "validation_failed", "message": message, "violations": violations }),
            ),
            ApiError::EditConflict { current_rev, .. } => (
                StatusCode::CONFLICT,
                json!({ "code": "edit_conflict", "message": message, "current_rev": current_rev, "conflicts": [] }),
            ),
            ApiError::MergeConflict {
                current_rev,
                conflicts,
                merged,
            } => (
                StatusCode::CONFLICT,
                json!({ "code": "edit_conflict", "message": message, "current_rev": current_rev,
                        "conflicts": conflicts, "merged": merged }),
            ),
            ApiError::BatchConflict(entries) => (
                StatusCode::CONFLICT,
                json!({ "code": "edit_conflict", "message": message, "entries": entries }),
            ),
            ApiError::TooLarge(_) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "code": "too_large", "message": message }),
            ),
            ApiError::ReportRunning => (
                StatusCode::CONFLICT,
                json!({ "code": "report_running", "message": message }),
            ),
            ApiError::KeyConflict(_) => (
                StatusCode::CONFLICT,
                json!({ "code": "key_conflict", "message": message }),
            ),
            ApiError::Internal(e) => {
                tracing::error!(error = %e, "internal error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "code": "internal", "message": message }),
                )
            }
        };
        (status, Json(json!({ "error": body }))).into_response()
    }
}

/// "1 validation error", "2 validation errors".
fn parts(n: usize) -> String {
    if n == 1 {
        "1 part was".into()
    } else {
        format!("{n} parts were")
    }
}

fn entities(n: usize) -> String {
    if n == 1 {
        "1 entity".into()
    } else {
        format!("{n} entities")
    }
}

fn validation_count(n: usize) -> String {
    if n == 1 {
        "1 validation error".into()
    } else {
        format!("{n} validation errors")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_message_counts_errors() {
        assert_eq!(validation_count(1), "1 validation error");
        assert_eq!(validation_count(2), "2 validation errors");
    }
}

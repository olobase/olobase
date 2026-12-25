//! API keys managed by the built-in admin (API reference: authentication).
//!
//! Like the static tokens of the configuration, but created and revoked in
//! the control panel without a restart. Only SHA-256 digests are stored. Every
//! server copy keeps them in memory and reloads on `NOTIFY olobase_api_tokens`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{Actor, AuthError, Authenticator};

/// Channel announcing changes.
pub const CHANNEL: &str = "olobase_api_tokens";
/// `last_used_at` is written at most this often per key.
const USE_RECORD_INTERVAL: Duration = Duration::from_secs(60);

/// An API key as the admin sees it: never the key itself.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ApiToken {
    pub id: Uuid,
    pub name: String,
    pub prefix: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// A stored key: id, name, digest, expiry.
type Row = (Uuid, String, Vec<u8>, Option<DateTime<Utc>>);

#[derive(Clone)]
struct Entry {
    id: Uuid,
    name: String,
    expires_at: Option<DateTime<Utc>>,
}

pub struct ApiTokens {
    pool: PgPool,
    by_digest: RwLock<Arc<HashMap<[u8; 32], Entry>>>,
    recorded: Mutex<HashMap<Uuid, Instant>>,
}

/// Whether a name can be an API key's name: letters, digits, `-`, `_`, `.`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl ApiTokens {
    pub fn new(pool: PgPool) -> Arc<Self> {
        Arc::new(Self {
            pool,
            by_digest: RwLock::new(Arc::new(HashMap::new())),
            recorded: Mutex::new(HashMap::new()),
        })
    }

    pub async fn reload(&self) -> Result<usize, sqlx::Error> {
        let rows: Vec<Row> = sqlx::query_as("SELECT id, name, digest, expires_at FROM api_token")
            .fetch_all(&self.pool)
            .await?;
        let map: HashMap<_, _> = rows
            .into_iter()
            .filter_map(|(id, name, digest, expires_at)| {
                let digest: [u8; 32] = digest.try_into().ok()?;
                Some((
                    digest,
                    Entry {
                        id,
                        name,
                        expires_at,
                    },
                ))
            })
            .collect();
        let n = map.len();
        *self.by_digest.write().expect("api token lock poisoned") = Arc::new(map);
        Ok(n)
    }

    /// Notes when a key was last used, in the background and not on every request.
    fn record_use(&self, id: Uuid) {
        {
            let mut last = self.recorded.lock().expect("api token lock poisoned");
            if last
                .get(&id)
                .is_some_and(|t| t.elapsed() < USE_RECORD_INTERVAL)
            {
                return;
            }
            last.insert(id, Instant::now());
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        rt.spawn(async move {
            if let Err(e) = sqlx::query("UPDATE api_token SET last_used_at = now() WHERE id = $1")
                .bind(id)
                .execute(&pool)
                .await
            {
                tracing::debug!(error = %e, "could not record API key use");
            }
        });
    }
}

impl Authenticator for Arc<ApiTokens> {
    /// `Ok(None)` for tokens it does not know, so that the static tokens of
    /// the configuration are tried next. An expired key is refused.
    fn authenticate(&self, headers: &HeaderMap) -> Result<Option<Actor>, AuthError> {
        let Some(token) = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return Ok(None);
        };
        let map = self
            .by_digest
            .read()
            .expect("api token lock poisoned")
            .clone();
        // A hash map lookup by digest: comparing digests of secrets does not
        // reveal the secrets themselves.
        let Some(e) = map.get(&digest(token)) else {
            return Ok(None);
        };
        if e.expires_at.is_some_and(|t| t <= Utc::now()) {
            return Err(AuthError::Invalid);
        }
        self.record_use(e.id);
        Ok(Some(Actor {
            id: format!("token:{}", e.name),
            name: e.name.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("import-bot"));
        assert!(valid_name("wikidata_sync.v2"));
        assert!(!valid_name(""));
        assert!(!valid_name("two words"));
        assert!(!valid_name("bot:1"));
    }
}

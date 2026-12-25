//! Members: people who signed in through a sign-in provider (API reference:
//! authentication). No passwords: who someone is stays with the provider;
//! this keeps only whether they may write here, and their role.
//!
//! Every server copy keeps the members in memory and reloads on
//! `NOTIFY olobase_members`, so that suspending someone ends their sessions
//! at once everywhere.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::AuthError;

/// Channel announcing changes.
pub const CHANNEL: &str = "olobase_members";
/// `last_seen_at` is written at most this often per member.
const SEEN_INTERVAL: Duration = Duration::from_secs(300);

/// A member as the admin sees it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Member {
    pub id: Uuid,
    pub identity: String,
    pub display_name: String,
    pub email: Option<String>,
    pub provider_id: Option<Uuid>,
    pub role: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
struct Entry {
    id: Uuid,
    role: String,
    status: String,
}

/// What a sign-in found out about a person, to make or update their membership.
pub struct SignIn<'a> {
    pub identity: &'a str,
    pub name: &'a str,
    pub email: Option<&'a str>,
    pub provider: Uuid,
    /// The provider's `signup`: `open` or `approval`.
    pub signup: &'a str,
}

pub struct Members {
    pool: PgPool,
    by_identity: RwLock<Arc<HashMap<String, Entry>>>,
    seen: Mutex<HashMap<Uuid, Instant>>,
}

impl Members {
    pub fn new(pool: PgPool) -> Arc<Self> {
        Arc::new(Self {
            pool,
            by_identity: RwLock::new(Arc::new(HashMap::new())),
            seen: Mutex::new(HashMap::new()),
        })
    }

    pub async fn reload(&self) -> Result<usize, sqlx::Error> {
        let rows: Vec<(Uuid, String, String, String)> =
            sqlx::query_as("SELECT id, identity, role, status FROM member")
                .fetch_all(&self.pool)
                .await?;
        let map: HashMap<_, _> = rows
            .into_iter()
            .map(|(id, identity, role, status)| (identity, Entry { id, role, status }))
            .collect();
        let n = map.len();
        *self.by_identity.write().expect("members lock poisoned") = Arc::new(map);
        Ok(n)
    }

    fn get(&self, identity: &str) -> Option<Entry> {
        self.by_identity
            .read()
            .expect("members lock poisoned")
            .get(identity)
            .cloned()
    }

    /// Whether this identity may write: `Ok(true)` for an active member,
    /// `Ok(false)` if it is not a member (yet), an error if pending or
    /// suspended.
    pub fn check(&self, identity: &str) -> Result<bool, AuthError> {
        match self.get(identity) {
            None => Ok(false),
            Some(e) => match e.status.as_str() {
                "active" => {
                    self.seen(e.id);
                    Ok(true)
                }
                "pending" => Err(AuthError::Pending),
                _ => Err(AuthError::Suspended),
            },
        }
    }

    /// Whether this identity is an active member with the admin role.
    pub fn is_admin(&self, identity: &str) -> bool {
        self.get(identity)
            .is_some_and(|e| e.status == "active" && e.role == "admin")
    }

    /// Makes someone a member on their first sign-in (active or pending, by
    /// the provider's `signup`), or updates their name; returns the status.
    pub async fn sign_in(&self, s: SignIn<'_>) -> Result<String, sqlx::Error> {
        let status = if s.signup == "open" {
            "active"
        } else {
            "pending"
        };
        let mut tx = self.pool.begin().await?;
        let (status, inserted): (String, bool) = sqlx::query_as(
            "INSERT INTO member (id, identity, display_name, email, provider_id, status)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (identity) DO UPDATE
               SET display_name = EXCLUDED.display_name,
                   email = COALESCE(EXCLUDED.email, member.email),
                   last_seen_at = now()
             RETURNING status, (xmax = 0)",
        )
        .bind(Uuid::new_v4())
        .bind(s.identity)
        .bind(s.name)
        .bind(s.email)
        .bind(s.provider)
        .bind(status)
        .fetch_one(&mut *tx)
        .await?;
        if inserted {
            sqlx::query("SELECT pg_notify($1, '')")
                .bind(CHANNEL)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if inserted {
            self.reload().await?;
            tracing::info!(identity = %s.identity, %status, "new member");
        }
        Ok(status)
    }

    /// The same, in the background, for sign-ins checked without waiting
    /// (access tokens from the browser).
    pub fn sign_in_later(
        self: &Arc<Self>,
        identity: String,
        name: String,
        email: Option<String>,
        provider: Uuid,
        signup: String,
    ) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.clone();
        rt.spawn(async move {
            let s = SignIn {
                identity: &identity,
                name: &name,
                email: email.as_deref(),
                provider,
                signup: &signup,
            };
            if let Err(e) = me.sign_in(s).await {
                tracing::warn!(error = %e, "could not record a new member");
            }
        });
    }

    fn seen(&self, id: Uuid) {
        {
            let mut last = self.seen.lock().expect("members lock poisoned");
            if last.get(&id).is_some_and(|t| t.elapsed() < SEEN_INTERVAL) {
                return;
            }
            last.insert(id, Instant::now());
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        rt.spawn(async move {
            let _ = sqlx::query("UPDATE member SET last_seen_at = now() WHERE id = $1")
                .bind(id)
                .execute(&pool)
                .await;
        });
    }
}

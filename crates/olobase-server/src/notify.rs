//! One PostgreSQL `LISTEN` connection for every in-memory cache: properties,
//! sign-in providers, API keys, members and the admin password. Each change is announced with
//! `NOTIFY` on its own channel in the transaction that makes it; every server
//! copy reloads the matching cache. After a lost connection everything is
//! reloaded, since notifications may have been missed.

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgListener;

use crate::api_tokens::ApiTokens;
use crate::auth::Admin;
use crate::catalog::Catalog;
use crate::members::Members;
use crate::oidc::Oidc;

/// Provider keys are fetched again this often anyway.
const KEY_REFRESH: Duration = Duration::from_secs(3600);

pub struct Caches {
    pub catalog: Arc<Catalog>,
    pub oidc: Arc<Oidc>,
    pub api_tokens: Arc<ApiTokens>,
    pub members: Arc<Members>,
    pub admin: Option<Arc<Admin>>,
}

impl Caches {
    async fn reload(&self, pool: &PgPool, channel: Option<&str>) {
        let all = channel.is_none();
        let is = |c: &str| all || channel == Some(c);
        if is(crate::catalog::CHANNEL) {
            log("properties", self.catalog.reload(pool).await);
        }
        if is(crate::oidc::CHANNEL) {
            log("sign-in providers", self.oidc.reload(pool).await);
        }
        if is(crate::api_tokens::CHANNEL) {
            log("API keys", self.api_tokens.reload().await);
        }
        if is(crate::members::CHANNEL) {
            log("members", self.members.reload().await);
        }
        if is(crate::auth::ADMIN_CHANNEL)
            && let Some(admin) = &self.admin
        {
            log("admin password", admin.reload(pool).await);
        }
    }
}

fn log(what: &str, r: Result<usize, sqlx::Error>) {
    match r {
        Ok(n) => tracing::debug!(n, "{what} reloaded"),
        Err(e) => tracing::warn!(error = %e, "{what}: reload failed"),
    }
}

pub async fn listen(pool: PgPool, caches: Caches) {
    let channels = [
        crate::catalog::CHANNEL,
        crate::oidc::CHANNEL,
        crate::api_tokens::CHANNEL,
        crate::members::CHANNEL,
        crate::auth::ADMIN_CHANNEL,
    ];
    loop {
        let mut listener = match PgListener::connect_with(&pool).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "listener: cannot connect, retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        if let Err(e) = listener.listen_all(channels).await {
            tracing::warn!(error = %e, "listener: LISTEN failed, retrying");
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        // Catch up on anything missed while not listening.
        caches.reload(&pool, None).await;
        let mut tick = tokio::time::interval(KEY_REFRESH);
        tick.tick().await; // the first tick is immediate
        loop {
            tokio::select! {
                msg = listener.try_recv() => match msg {
                    Ok(Some(n)) => caches.reload(&pool, Some(n.channel())).await,
                    // Connection lost; `PgListener` reconnects on the next call.
                    Ok(None) => caches.reload(&pool, None).await,
                    Err(e) => {
                        tracing::warn!(error = %e, "listener failed, reconnecting");
                        break;
                    }
                },
                _ = tick.tick() => caches.reload(&pool, Some(crate::oidc::CHANNEL)).await,
            }
        }
    }
}

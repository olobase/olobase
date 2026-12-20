//! Property cache.
//!
//! Properties are few and change rarely. Every server copy loads all of them at
//! start; a property write sends `NOTIFY olobase_property` in its transaction
//! (delivered on commit) and every copy reloads its cache.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use olobase_core::{Datatype, PropertyId};
use sqlx::PgPool;
use sqlx::postgres::PgListener;

/// The notification channel for property changes.
pub const CHANNEL: &str = "olobase_property";

#[derive(Debug, Clone)]
pub struct PropertyInfo {
    pub datatype: Datatype,
    /// `equivalent_iri` template (external-id properties), for `owl:sameAs`.
    pub equivalent_iri: Option<String>,
}

#[derive(Default)]
pub struct Catalog {
    properties: RwLock<Arc<HashMap<PropertyId, PropertyInfo>>>,
}

impl Catalog {
    pub fn get(&self, id: PropertyId) -> Option<PropertyInfo> {
        self.snapshot().get(&id).cloned()
    }

    pub fn snapshot(&self) -> Arc<HashMap<PropertyId, PropertyInfo>> {
        self.properties
            .read()
            .expect("catalog lock poisoned")
            .clone()
    }

    /// Loads every property from the database, replacing the cache.
    pub async fn reload(&self, pool: &PgPool) -> Result<usize, sqlx::Error> {
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, datatype, doc->>'equivalent_iri' FROM entity WHERE kind = 'property'",
        )
        .fetch_all(pool)
        .await?;
        let mut map = HashMap::with_capacity(rows.len());
        for (id, datatype, equivalent_iri) in rows {
            let (Ok(id), Some(datatype)) = (id.parse(), datatype) else {
                continue;
            };
            let Ok(datatype) = serde_json::from_value(serde_json::Value::String(datatype)) else {
                continue;
            };
            map.insert(
                id,
                PropertyInfo {
                    datatype,
                    equivalent_iri,
                },
            );
        }
        let n = map.len();
        *self.properties.write().expect("catalog lock poisoned") = Arc::new(map);
        Ok(n)
    }
}

/// Keeps the cache up to date: reloads on every notification and after the
/// listener reconnects (notifications may have been missed meanwhile).
pub async fn listen(pool: PgPool, catalog: Arc<Catalog>) {
    loop {
        let mut listener = match PgListener::connect_with(&pool).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "property listener: cannot connect, retrying");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
        };
        if let Err(e) = listener.listen(CHANNEL).await {
            tracing::warn!(error = %e, "property listener: LISTEN failed, retrying");
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            continue;
        }
        // Catch up on anything missed while not listening.
        reload_logged(&pool, &catalog).await;
        loop {
            match listener.try_recv().await {
                Ok(Some(_)) => reload_logged(&pool, &catalog).await,
                // Connection lost; `PgListener` reconnects on the next call.
                Ok(None) => reload_logged(&pool, &catalog).await,
                Err(e) => {
                    tracing::warn!(error = %e, "property listener failed, reconnecting");
                    break;
                }
            }
        }
    }
}

async fn reload_logged(pool: &PgPool, catalog: &Catalog) {
    match catalog.reload(pool).await {
        Ok(n) => tracing::debug!(properties = n, "property cache reloaded"),
        Err(e) => tracing::warn!(error = %e, "property cache reload failed"),
    }
}

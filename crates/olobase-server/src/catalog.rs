//! Property and schema cache.
//!
//! Properties and schemas are few and change rarely. Every server copy loads
//! all of them at start; a property or schema write sends
//! `NOTIFY olobase_property` in its transaction (delivered on commit) and
//! every copy reloads its cache.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use olobase_core::{Datatype, Entity, EntityId, PropertyId};
use sqlx::PgPool;
use sqlx::postgres::PgListener;

/// The notification channel for property changes.
pub const CHANNEL: &str = "olobase_property";

#[derive(Debug, Clone)]
pub struct PropertyInfo {
    pub datatype: Datatype,
    /// `equivalent_iri` template (external-id properties), for `owl:sameAs`.
    pub equivalent_iri: Option<String>,
    /// The current key (`instance_of`), if any.
    pub key: Option<String>,
}

pub struct Catalog {
    properties: RwLock<Arc<HashMap<PropertyId, PropertyInfo>>>,
    /// Every key ever given to a property, current and former (`property_key`).
    keys: RwLock<Arc<HashMap<String, PropertyId>>>,
    /// Every schema, by id.
    schemas: RwLock<Arc<Vec<Entity>>>,
    /// Key of the type property (`OLOBASE_TYPE_PROPERTY`).
    type_key: String,
}

impl Catalog {
    pub fn new(type_key: &str) -> Self {
        Self {
            properties: Default::default(),
            keys: Default::default(),
            schemas: Default::default(),
            type_key: type_key.to_owned(),
        }
    }

    /// Key of the type property, e.g. `instance_of`.
    pub fn type_key(&self) -> &str {
        &self.type_key
    }

    /// The type property, if it exists (in this copy's cache).
    pub fn type_property(&self) -> Option<PropertyId> {
        self.resolve_key(&self.type_key)
    }

    pub fn schemas(&self) -> Arc<Vec<Entity>> {
        self.schemas.read().expect("catalog lock poisoned").clone()
    }

    /// The property a key names (current or former key).
    pub fn resolve_key(&self, key: &str) -> Option<PropertyId> {
        self.keys
            .read()
            .expect("catalog lock poisoned")
            .get(key)
            .copied()
    }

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
        // (id, datatype, equivalent_iri, key)
        type Row = (String, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, datatype, doc->>'equivalent_iri', doc->>'key' FROM entity WHERE kind = 'property' AND NOT deleted",
        )
        .fetch_all(pool)
        .await?;
        let mut map = HashMap::with_capacity(rows.len());
        for (id, datatype, equivalent_iri, key) in rows {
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
                    key,
                },
            );
        }
        let key_rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key, property_id FROM property_key")
                .fetch_all(pool)
                .await?;
        let keys: HashMap<String, PropertyId> = key_rows
            .into_iter()
            .filter_map(|(k, id)| id.parse().ok().map(|id| (k, id)))
            .collect();
        let schema_rows: Vec<(String, i64, serde_json::Value)> = sqlx::query_as(
            "SELECT id, rev, doc FROM entity WHERE kind = 'schema' AND NOT deleted ORDER BY id",
        )
        .fetch_all(pool)
        .await?;
        let schemas: Vec<Entity> = schema_rows
            .into_iter()
            .filter_map(|(id, rev, doc)| {
                Some(Entity {
                    id: id.parse::<EntityId>().ok()?,
                    rev: rev as u64,
                    doc: serde_json::from_value(doc).ok()?,
                })
            })
            .collect();
        let n = map.len();
        *self.properties.write().expect("catalog lock poisoned") = Arc::new(map);
        *self.keys.write().expect("catalog lock poisoned") = Arc::new(keys);
        *self.schemas.write().expect("catalog lock poisoned") = Arc::new(schemas);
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

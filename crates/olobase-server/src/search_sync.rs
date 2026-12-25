//! Search worker: applies `change_log` to an external search engine.
//!
//! Works like the QLever worker (`sync`): its own `sync_state` row, taken
//! with `FOR UPDATE SKIP LOCKED` so one replica works at a time; each pass
//! rebuilds the [`SearchDoc`] of every changed entity from its current
//! document, hands them to the [`SearchIndexer`], and only then advances
//! `last_seq`. Replaying is harmless.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use olobase_core::{EntityId, PropertyId, SearchDoc, search_doc};
use sqlx::{PgConnection, PgPool};

use crate::error::ApiError;
use crate::search::SearchIndexer;
use crate::sync::{Pass, connect_listener, load_entities, wait_for_change};

/// `change_log` rows per pass.
const BATCH_ROWS: i64 = 1000;

#[derive(Debug, thiserror::Error)]
pub enum SearchSyncError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Engine(#[from] ApiError),
    #[error(transparent)]
    Sync(#[from] crate::sync::SyncError),
}

/// Runs forever: prepares the index, then a pass whenever something changed.
pub async fn run(pool: PgPool, indexer: Arc<dyn SearchIndexer>, type_key: String) {
    if let Err(e) = ensure_consumer(&pool, indexer.consumer()).await {
        tracing::error!(error = %e, "search sync: cannot create the sync_state row");
    }
    let mut backoff = Duration::from_secs(1);
    while let Err(e) = indexer.prepare().await {
        tracing::warn!(error = %e, retry_in = ?backoff, "search sync: cannot prepare the index");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
    let mut listener = connect_listener(&pool).await;
    let mut backoff = Duration::from_secs(1);
    loop {
        match pass(&pool, indexer.as_ref(), &type_key).await {
            Ok(Pass::Applied { rows, last_seq }) => {
                tracing::info!(
                    rows,
                    last_seq,
                    consumer = indexer.consumer(),
                    "search sync: applied changes"
                );
                backoff = Duration::from_secs(1);
                continue;
            }
            Ok(Pass::Idle | Pass::Busy) => backoff = Duration::from_secs(1),
            Err(e) => {
                tracing::warn!(error = %e, retry_in = ?backoff, "search sync: pass failed");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        }
        wait_for_change(&pool, &mut listener).await;
    }
}

pub async fn ensure_consumer(pool: &PgPool, consumer: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO sync_state (consumer, last_seq) VALUES ($1, 0) ON CONFLICT DO NOTHING",
    )
    .bind(consumer)
    .execute(pool)
    .await?;
    Ok(())
}

/// One pass: up to [`BATCH_ROWS`] change rows.
pub async fn pass(
    pool: &PgPool,
    indexer: &dyn SearchIndexer,
    type_key: &str,
) -> Result<Pass, SearchSyncError> {
    let mut tx = pool.begin().await?;
    let Some((last_seq,)): Option<(i64,)> = sqlx::query_as(
        "SELECT last_seq FROM sync_state WHERE consumer = $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(indexer.consumer())
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Pass::Busy);
    };
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, entity_id FROM change_log WHERE seq > $1 ORDER BY seq LIMIT $2",
    )
    .bind(last_seq)
    .bind(BATCH_ROWS)
    .fetch_all(&mut *tx)
    .await?;
    let Some(&(new_last, _)) = rows.last() else {
        return Ok(Pass::Idle);
    };

    let ids: Vec<String> = rows
        .iter()
        .map(|(_, id)| id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let type_property = type_property(&mut tx, type_key).await?;
    let entities = load_entities(&mut tx, &ids).await?;
    let mut docs: Vec<SearchDoc> = Vec::new();
    let mut gone: Vec<EntityId> = Vec::new();
    for id in &ids {
        match entities.get(id) {
            Some(e) => docs.push(search_doc(e, type_property)),
            None => {
                if let Ok(id) = id.parse() {
                    gone.push(id);
                }
            }
        }
    }
    indexer.upsert(&docs).await?;
    indexer.delete(&gone).await?;

    sqlx::query("UPDATE sync_state SET last_seq = $2 WHERE consumer = $1")
        .bind(indexer.consumer())
        .bind(new_last)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Pass::Applied {
        rows: rows.len(),
        last_seq: new_last,
    })
}

/// The property that currently has the type key, straight from the
/// database (not the cache).
async fn type_property(
    conn: &mut PgConnection,
    type_key: &str,
) -> Result<Option<PropertyId>, sqlx::Error> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM entity WHERE kind = 'property' AND NOT deleted AND doc->>'key' = $1",
    )
    .bind(type_key)
    .fetch_optional(conn)
    .await?;
    Ok(row.and_then(|(id,)| id.parse().ok()))
}

/// Empties the index and replays everything into it.
pub async fn reset(pool: &PgPool, indexer: &dyn SearchIndexer) -> Result<(), SearchSyncError> {
    indexer.reset().await?;
    sqlx::query(
        "INSERT INTO sync_state (consumer, last_seq) VALUES ($1, 0)
         ON CONFLICT (consumer) DO UPDATE SET last_seq = 0",
    )
    .bind(indexer.consumer())
    .execute(pool)
    .await?;
    Ok(())
}

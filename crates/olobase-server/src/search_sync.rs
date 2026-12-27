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
    #[error("cannot write the file: {0}")]
    Io(#[from] std::io::Error),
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
    // Rows of the same engine and index for older document versions.
    if let Some((base, _)) = consumer.rsplit_once(":v") {
        sqlx::query(
            "DELETE FROM sync_state
              WHERE consumer <> $1
                AND (consumer = $2 OR left(consumer, length($2) + 2) = $2 || ':v')",
        )
        .bind(consumer)
        .bind(base)
        .execute(pool)
        .await?;
    }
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

/// What [`index_entities`] did.
#[derive(Debug, Default)]
pub struct Indexed {
    /// Sent to the index again.
    pub upserted: Vec<EntityId>,
    /// Deleted entities, removed from the index.
    pub removed: Vec<EntityId>,
    /// IDs no entity ever had.
    pub unknown: Vec<EntityId>,
}

/// Sends these entities to the index again (deleted ones are removed),
/// whatever the worker's position: `olobase search reindex E12`. Creates
/// the index if needed; does not touch `sync_state`.
pub async fn index_entities(
    pool: &PgPool,
    indexer: &dyn SearchIndexer,
    type_key: &str,
    ids: &[EntityId],
) -> Result<Indexed, SearchSyncError> {
    indexer.prepare().await?;
    let mut conn = pool.acquire().await?;
    let names: Vec<String> = ids.iter().map(ToString::to_string).collect();
    let known: Vec<(String,)> = sqlx::query_as("SELECT id FROM entity WHERE id = ANY($1)")
        .bind(&names)
        .fetch_all(&mut *conn)
        .await?;
    let type_property = type_property(&mut conn, type_key).await?;
    let entities = load_entities(&mut conn, &names).await?;
    let mut out = Indexed::default();
    let mut docs = Vec::new();
    for id in ids {
        let name = id.to_string();
        if let Some(e) = entities.get(&name) {
            docs.push(search_doc(e, type_property));
            out.upserted.push(*id);
        } else if known.iter().any(|(k,)| *k == name) {
            out.removed.push(*id);
        } else {
            out.unknown.push(*id);
        }
    }
    indexer.upsert(&docs).await?;
    indexer.delete(&out.removed).await?;
    Ok(out)
}

/// What `olobase search status` shows.
#[derive(Debug)]
pub struct Status {
    pub describe: String,
    pub consumer: String,
    /// Documents in the index; `None` if it does not exist.
    pub documents: Option<u64>,
    /// Entities in PostgreSQL that are not deleted: what a complete index holds.
    pub entities: i64,
    /// Changes not indexed yet; `None` if the worker never ran.
    pub lag: Option<i64>,
}

pub async fn status(pool: &PgPool, indexer: &dyn SearchIndexer) -> Result<Status, SearchSyncError> {
    let (entities,): (i64,) = sqlx::query_as("SELECT count(*) FROM entity WHERE NOT deleted")
        .fetch_one(pool)
        .await?;
    Ok(Status {
        describe: indexer.describe(),
        consumer: indexer.consumer().to_owned(),
        documents: indexer.count().await?,
        entities,
        lag: crate::sync::lag_of(pool, indexer.consumer()).await?,
    })
}

/// Creates the index and its settings if needed, and the worker's position
/// (a new position replays everything).
pub async fn create(pool: &PgPool, indexer: &dyn SearchIndexer) -> Result<(), SearchSyncError> {
    indexer.prepare().await?;
    ensure_consumer(pool, indexer.consumer()).await?;
    Ok(())
}

/// Empties the index and fills it again from PostgreSQL, until every change
/// is in. Works without a running server; if a server's worker holds the
/// position, waits for it to finish. `progress` gets the rows applied so far.
pub async fn reindex(
    pool: &PgPool,
    indexer: &dyn SearchIndexer,
    type_key: &str,
    mut progress: impl FnMut(usize),
) -> Result<(), SearchSyncError> {
    indexer.reset().await?;
    set_position(pool, indexer, 0).await?;
    let mut done = 0;
    loop {
        match pass(pool, indexer, type_key).await? {
            Pass::Applied { rows, .. } => {
                done += rows;
                progress(done);
            }
            Pass::Idle => return Ok(()),
            Pass::Busy => {
                // Another worker is indexing: wait until it caught up.
                if crate::sync::lag_of(pool, indexer.consumer()).await? == Some(0) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Writes the whole index as a file for the engine's bulk loader, from one
/// consistent snapshot. Returns the `change_log` position it corresponds to
/// (for [`set_position`]); `None` if the engine has no such loader.
pub async fn dump(
    pool: &PgPool,
    indexer: &dyn SearchIndexer,
    type_key: &str,
    out: &mut impl std::io::Write,
) -> Result<Option<i64>, SearchSyncError> {
    let Some(start) = indexer.bulk_text(&[]) else {
        return Ok(None);
    };
    out.write_all(start?.as_bytes())?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let (seq,): (i64,) = sqlx::query_as("SELECT COALESCE(MAX(seq), 0) FROM change_log")
        .fetch_one(&mut *tx)
        .await?;
    let type_property = type_property(&mut tx, type_key).await?;
    let mut after = String::new();
    loop {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM entity WHERE id > $1 AND NOT deleted ORDER BY id LIMIT 1000",
        )
        .bind(&after)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = ids.last() else {
            break;
        };
        after = last.clone();
        let docs: Vec<SearchDoc> = load_entities(&mut tx, &ids)
            .await?
            .values()
            .map(|e| search_doc(e, type_property))
            .collect();
        if let Some(text) = indexer.bulk_text(&docs) {
            out.write_all(text?.as_bytes())?;
        }
    }
    tx.commit().await?;
    Ok(Some(seq))
}

/// Sets the worker's position, e.g. to the one of a [`dump`].
pub async fn set_position(
    pool: &PgPool,
    indexer: &dyn SearchIndexer,
    seq: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO sync_state (consumer, last_seq) VALUES ($1, $2)
         ON CONFLICT (consumer) DO UPDATE SET last_seq = EXCLUDED.last_seq",
    )
    .bind(indexer.consumer())
    .bind(seq)
    .execute(pool)
    .await?;
    Ok(())
}

/// Deletes the index and the worker's position. Running servers stop
/// indexing into it (their worker finds no position) until they restart.
pub async fn drop(pool: &PgPool, indexer: &dyn SearchIndexer) -> Result<(), SearchSyncError> {
    indexer.drop_index().await?;
    sqlx::query("DELETE FROM sync_state WHERE consumer = $1")
        .bind(indexer.consumer())
        .execute(pool)
        .await?;
    Ok(())
}

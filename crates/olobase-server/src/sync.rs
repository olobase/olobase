//! Outbox worker: applies `change_log` to QLever (rule 1, 2, 7).
//!
//! Every pass takes the `sync_state` row of the `qlever` consumer with
//! `FOR UPDATE SKIP LOCKED`, so any number of server replicas can run the
//! worker and exactly one of them works at a time. A pass reads the next
//! change rows, rebuilds the named graph of every changed entity from its
//! *current* document, sends the graphs as SPARQL Update requests
//! (one `DELETE` of the old graphs + one `INSERT DATA`, atomic per request) and only then
//! advances `last_seq` in the same transaction. Replaying a row is harmless,
//! so a crash anywhere in between costs only repeated work.

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::time::Duration;

use olobase_core::rdf::{RdfContext, entity_triples, to_nquads, to_ntriples};
use olobase_core::{Entity, EntityId, PropertyId};
use sqlx::postgres::PgListener;
use sqlx::{PgConnection, PgPool};

use crate::qlever::{Qlever, QleverError};

/// Notified (payload: entity id) by every write, on commit.
pub const CHANNEL: &str = "olobase_change";
/// `sync_state.consumer` of the QLever worker.
pub const CONSUMER: &str = "qlever";

/// `change_log` rows per pass.
const BATCH_ROWS: i64 = 1000;
/// Entities per SPARQL Update request.
const GRAPHS_PER_REQUEST: usize = 1000;
/// Poll interval when no notification arrives (safety net).
const IDLE_POLL: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Qlever(#[from] QleverError),
    #[error("stored document of {0} is invalid: {1}")]
    Doc(String, serde_json::Error),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pass {
    /// Applied rows up to this seq; there may be more.
    Applied { rows: usize, last_seq: i64 },
    /// Nothing new.
    Idle,
    /// Another worker holds the consumer row.
    Busy,
}

/// Runs forever: a pass whenever something changed, with backoff on errors.
pub async fn run(pool: PgPool, qlever: Qlever, base_iri: String) {
    if let Err(e) = ensure_consumer(&pool).await {
        tracing::error!(error = %e, "sync: cannot create the sync_state row");
    }
    let mut listener = connect_listener(&pool).await;
    let mut backoff = Duration::from_secs(1);
    loop {
        match pass(&pool, &qlever, &base_iri).await {
            Ok(Pass::Applied { rows, last_seq }) => {
                tracing::info!(rows, last_seq, "sync: applied changes to QLever");
                backoff = Duration::from_secs(1);
                continue;
            }
            Ok(Pass::Idle | Pass::Busy) => backoff = Duration::from_secs(1),
            Err(e) => {
                tracing::warn!(error = %e, retry_in = ?backoff, "sync: pass failed");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        }
        wait_for_change(&pool, &mut listener).await;
    }
}

pub(crate) async fn connect_listener(pool: &PgPool) -> Option<PgListener> {
    let mut l = PgListener::connect_with(pool).await.ok()?;
    l.listen(CHANNEL).await.ok()?;
    Some(l)
}

/// Waits for a notification, at most [`IDLE_POLL`]. Without a working
/// listener it simply polls.
pub(crate) async fn wait_for_change(pool: &PgPool, listener: &mut Option<PgListener>) {
    let Some(l) = listener else {
        tokio::time::sleep(IDLE_POLL).await;
        *listener = connect_listener(pool).await;
        return;
    };
    match tokio::time::timeout(IDLE_POLL, l.recv()).await {
        Ok(Ok(_)) | Err(_) => {}
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "sync: listener failed, polling");
            *listener = None;
        }
    }
}

pub async fn ensure_consumer(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO sync_state (consumer, last_seq) VALUES ($1, 0) ON CONFLICT DO NOTHING",
    )
    .bind(CONSUMER)
    .execute(pool)
    .await?;
    Ok(())
}

/// One pass: up to [`BATCH_ROWS`] change rows.
pub async fn pass(pool: &PgPool, qlever: &Qlever, base_iri: &str) -> Result<Pass, SyncError> {
    let mut tx = pool.begin().await?;
    let Some((last_seq,)): Option<(i64,)> = sqlx::query_as(
        "SELECT last_seq FROM sync_state WHERE consumer = $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(CONSUMER)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Pass::Busy);
    };

    let rows: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT seq, entity_id, rev FROM change_log WHERE seq > $1 ORDER BY seq LIMIT $2",
    )
    .bind(last_seq)
    .bind(BATCH_ROWS)
    .fetch_all(&mut *tx)
    .await?;
    let Some(&(new_last, ..)) = rows.last() else {
        return Ok(Pass::Idle);
    };

    let mut ids: BTreeSet<String> = rows.iter().map(|(_, id, _)| id.clone()).collect();
    // A property's `equivalent_iri` shapes the `owl:sameAs` triples of every
    // entity that has a value for it, so those graphs change too. Not for a
    // new property: whatever uses it was written with it or later, and has a
    // change row of its own (after an import that can be every entity).
    let props: Vec<String> = rows
        .iter()
        .filter(|(_, id, rev)| id.starts_with('P') && *rev > 1)
        .map(|(_, id, _)| id.clone())
        .collect();
    if !props.is_empty() {
        let users: Vec<(String,)> =
            sqlx::query_as("SELECT DISTINCT entity_id FROM external_id WHERE property = ANY($1)")
                .bind(&props)
                .fetch_all(&mut *tx)
                .await?;
        ids.extend(users.into_iter().map(|(id,)| id));
    }

    let ctx = rdf_context(&mut tx, base_iri).await?;
    let ids: Vec<String> = ids.into_iter().collect();
    for chunk in ids.chunks(GRAPHS_PER_REQUEST) {
        let entities = load_entities(&mut tx, chunk).await?;
        let update = build_update(chunk, &entities, &ctx);
        qlever.update(&update).await?;
    }

    sqlx::query("UPDATE sync_state SET last_seq = $2 WHERE consumer = $1")
        .bind(CONSUMER)
        .bind(new_last)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Pass::Applied {
        rows: rows.len(),
        last_seq: new_last,
    })
}

/// `equivalent_iri` templates straight from the database (not the cache), so
/// the worker never renders with a stale template.
async fn rdf_context(conn: &mut PgConnection, base_iri: &str) -> Result<RdfContext, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, doc->>'equivalent_iri' FROM entity
         WHERE kind = 'property' AND NOT deleted AND doc->>'equivalent_iri' IS NOT NULL",
    )
    .fetch_all(conn)
    .await?;
    let mut ctx = RdfContext::new(base_iri);
    ctx.equivalent_iris = rows
        .into_iter()
        .filter_map(|(id, t)| id.parse::<PropertyId>().ok().map(|p| (p, t)))
        .collect();
    Ok(ctx)
}

pub(crate) async fn load_entities(
    conn: &mut PgConnection,
    ids: &[String],
) -> Result<HashMap<String, Entity>, SyncError> {
    let rows: Vec<(String, i64, serde_json::Value)> =
        sqlx::query_as("SELECT id, rev, doc FROM entity WHERE id = ANY($1) AND NOT deleted")
            .bind(ids)
            .fetch_all(conn)
            .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for (id, rev, doc) in rows {
        let Ok(eid) = id.parse::<EntityId>() else {
            continue;
        };
        let doc = serde_json::from_value(doc).map_err(|e| SyncError::Doc(id.clone(), e))?;
        out.insert(
            id,
            Entity {
                id: eid,
                rev: rev as u64,
                doc,
            },
        );
    }
    Ok(out)
}

/// One SPARQL Update request replacing the graph of every id. An id without
/// a stored entity (deleted) only has its graph emptied. Two operations for
/// the whole batch, not a pair per entity: QLever's cost is per operation,
/// so that would be many times slower.
pub fn build_update(
    ids: &[String],
    entities: &HashMap<String, Entity>,
    ctx: &RdfContext,
) -> String {
    let mut graphs = String::new();
    let mut inserts = String::new();
    for id in ids {
        let Ok(eid) = id.parse::<EntityId>() else {
            tracing::warn!(id, "sync: skipping malformed entity id in change_log");
            continue;
        };
        let graph = ctx.ns.entity_iri(eid);
        graphs.push_str(&format!(" <{graph}>"));
        if let Some(entity) = entities.get(id) {
            let triples = to_ntriples(&entity_triples(entity, ctx));
            inserts.push_str(&format!("GRAPH <{graph}> {{\n{triples}}}\n"));
        }
    }
    let mut update = format!(
        "DELETE {{ GRAPH ?g {{ ?s ?p ?o }} }} \
         WHERE {{ VALUES ?g {{{graphs} }} GRAPH ?g {{ ?s ?p ?o }} }}"
    );
    if !inserts.is_empty() {
        update.push_str(&format!(" ;\nINSERT DATA {{\n{inserts}}}"));
    }
    update
}

/// Sets the consumer's position, e.g. `0` to replay everything into an empty
/// QLever, or the `last_seq` printed by [`dump`] after indexing a dump.
pub async fn reset(pool: &PgPool, last_seq: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO sync_state (consumer, last_seq) VALUES ($1, $2)
         ON CONFLICT (consumer) DO UPDATE SET last_seq = EXCLUDED.last_seq",
    )
    .bind(CONSUMER)
    .bind(last_seq)
    .execute(pool)
    .await?;
    Ok(())
}

/// Writes every entity as N-Quads (one named graph each) from one consistent
/// snapshot and returns the `change_log` position the dump corresponds to.
/// For a full rebuild: index the dump with `qlever-index`, start QLever on
/// it, then `olobase sync-reset <returned seq>`.
pub async fn dump(pool: &PgPool, base_iri: &str, out: &mut impl Write) -> Result<i64, SyncError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let (seq,): (i64,) = sqlx::query_as("SELECT COALESCE(MAX(seq), 0) FROM change_log")
        .fetch_one(&mut *tx)
        .await?;
    let ctx = rdf_context(&mut tx, base_iri).await?;

    let mut after = String::new();
    loop {
        // Keyset pagination in (kind, number) order would be nicer; text
        // order is fine for a dump.
        let ids: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM entity WHERE id > $1 AND NOT deleted ORDER BY id LIMIT 1000",
        )
        .bind(&after)
        .fetch_all(&mut *tx)
        .await?;
        let Some((last,)) = ids.last().cloned() else {
            break;
        };
        let ids: Vec<String> = ids.into_iter().map(|(id,)| id).collect();
        let entities = load_entities(&mut tx, &ids).await?;
        for id in &ids {
            if let Some(e) = entities.get(id) {
                let graph = ctx.ns.entity_iri(e.id);
                let _ = out.write_all(to_nquads(&entity_triples(e, &ctx), &graph).as_bytes());
            }
        }
        after = last;
    }
    tx.commit().await?;
    Ok(seq)
}

/// `change_log` rows not yet applied to QLever (`None` before the worker
/// ever ran).
pub async fn lag(pool: &PgPool) -> Result<Option<i64>, sqlx::Error> {
    lag_of(pool, CONSUMER).await
}

/// `change_log` rows a consumer has not applied yet (`None` if it never ran).
pub async fn lag_of(pool: &PgPool, consumer: &str) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT (SELECT COALESCE(MAX(seq), 0) FROM change_log) - last_seq
         FROM sync_state WHERE consumer = $1",
    )
    .bind(consumer)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(n,)| n.max(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_delete_and_one_insert_per_batch() {
        let doc = serde_json::from_value(serde_json::json!({"kind":"item","labels":{"en":"a"}}));
        let id: EntityId = "E1".parse().unwrap();
        let entities = HashMap::from([(
            "E1".to_owned(),
            Entity {
                id,
                rev: 1,
                doc: doc.unwrap(),
            },
        )]);
        let ctx = RdfContext::new("https://x.example");
        let ids = ["E1".to_owned(), "E2".to_owned()];
        let u = build_update(&ids, &entities, &ctx);
        assert!(
            u.contains("VALUES ?g { <https://x.example/entity/E1> <https://x.example/entity/E2> }")
        );
        assert_eq!(
            (
                u.matches("DELETE").count(),
                u.matches("INSERT DATA").count()
            ),
            (1, 1)
        );
        // E2 is gone: emptied, nothing inserted.
        assert_eq!(u.matches("GRAPH <").count(), 1);
        assert!(!build_update(&ids[1..], &entities, &ctx).contains("INSERT"));
    }
}

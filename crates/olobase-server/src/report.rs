//! Schema reports: every item a schema applies to, checked at once.
//!
//! Writes warn about the item being written; a report also finds what was
//! imported, and what was fine before the schema changed. It is a job that
//! somebody starts. The answer of the last one is kept (PostgreSQL) until the
//! next one is done. One runs at a time, across all copies of the server: the
//! job holds an advisory lock, which goes away with the server's connection.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use olobase_core::{
    Datatype, Entity, EntityDoc, EntityId, EntityKind, ItemId, PropertyId, ValidationError,
};
use serde::Deserialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::AppState;
use crate::api;
use crate::error::ApiError;
use crate::store;

/// Items checked with one round of queries.
const CHUNK: usize = 500;
/// Items kept per finding; the count is always complete.
const MAX_ITEMS: usize = 10_000;
/// Other items named for an external ID that is not unique.
const MAX_SAME: i64 = 5;
/// How often a running check writes how far it is.
const PROGRESS: Duration = Duration::from_secs(1);
/// A running check that says nothing for this long has stopped.
const STALE_SECS: i32 = 60;
/// Advisory lock key of the job ("olobaser" in ASCII).
const LOCK: i64 = 0x6f6c_6f62_6173_6572;

const ITEMS_LIMIT: i64 = 50;
const ITEMS_MAX: i64 = 500;

/// What is wrong and where: one line of the report.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Kind {
    code: &'static str,
    property: Option<PropertyId>,
    qualifier: Option<PropertyId>,
    lang: Option<String>,
}

impl Kind {
    /// From a warning's path: `labels.tr`, `statements.P3[1].qualifiers.P5[0]`.
    fn of(w: &ValidationError) -> Self {
        let mut parts = w.path.split('.').map(|p| p.split('[').next().unwrap_or(p));
        let mut kind = Kind {
            code: w.code,
            property: None,
            qualifier: None,
            lang: None,
        };
        match parts.next() {
            Some("labels") => kind.lang = parts.next().map(str::to_owned),
            Some("statements") => {
                kind.property = parts.next().and_then(|p| p.parse().ok());
                if parts.next() == Some("qualifiers") {
                    kind.qualifier = parts.next().and_then(|p| p.parse().ok());
                }
            }
            _ => {}
        }
        kind
    }

    /// Where the schema names it, for the order of the report.
    fn place(&self, schema: &EntityDoc) -> (usize, usize) {
        let Some(p) = self.property else {
            let lang = |l: &olobase_core::LangTag| Some(l.as_str()) == self.lang.as_deref();
            return (0, schema.languages.iter().position(lang).unwrap_or(0));
        };
        let Some(n) = schema.fields.iter().position(|f| f.property == p) else {
            return (usize::MAX, 0);
        };
        let q = self.qualifier.map_or(0, |q| {
            let all = &schema.fields[n].qualifiers;
            1 + all.iter().position(|f| f.property == q).unwrap_or(0)
        });
        (n + 1, q)
    }
}

#[derive(Default)]
struct Finding {
    count: u64,
    items: Vec<(ItemId, Option<Same>)>,
}

/// An external ID that other items have too.
struct Same {
    value: String,
    items: Vec<String>,
}

#[derive(Default)]
struct Findings {
    kinds: HashMap<Kind, Finding>,
    seen: u64,
    checked: u64,
    with_findings: u64,
}

impl Findings {
    fn add(&mut self, kind: Kind, item: ItemId, same: Option<Same>) {
        let f = self.kinds.entry(kind).or_default();
        f.count += 1;
        if f.items.len() < MAX_ITEMS {
            f.items.push((item, same));
        }
    }
}

/// Starts a check in the background, unless one is running.
async fn start(state: Arc<AppState>, schema: Entity) -> Result<(), ApiError> {
    let pool = state.pool.clone();
    // The job reads the items in this transaction; the lock lasts as long.
    let mut tx = pool.begin().await?;
    let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(LOCK)
        .fetch_one(&mut *tx)
        .await?;
    if !free {
        return Err(ApiError::ReportRunning);
    }
    let id = schema.id.to_string();
    // What an earlier job left behind, and reports of schemas that are gone.
    sqlx::query(
        "UPDATE schema_report SET status = 'failed', updated_at = now() WHERE status = 'running'",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "DELETE FROM schema_report r WHERE NOT EXISTS
           (SELECT 1 FROM entity e WHERE e.id = r.schema_id AND NOT e.deleted)",
    )
    .execute(&pool)
    .await?;
    let types = types(&state, &schema).await?;
    let total: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT from_id) FROM entity_link WHERE to_id = ANY($1)")
            .bind(&types)
            .fetch_one(&mut *tx)
            .await?;
    let run: i64 = sqlx::query_scalar(
        "INSERT INTO schema_report (schema_id, schema_rev, status, total)
         VALUES ($1, $2, 'running', $3) RETURNING id",
    )
    .bind(&id)
    .bind(schema.rev as i64)
    .bind(total)
    .fetch_one(&pool)
    .await?;
    tokio::spawn(async move {
        let done = async {
            let found = check(&state, &mut tx, &schema, &types, run).await?;
            save(&pool, &schema, run, found).await
        }
        .await;
        if let Err(e) = done {
            tracing::error!("the check of {id} failed: {e:?}");
            let failed = sqlx::query(
                "UPDATE schema_report SET status = 'failed', updated_at = now() WHERE id = $1",
            )
            .bind(run)
            .execute(&pool)
            .await;
            if let Err(e) = failed {
                tracing::error!("the failed check of {id} could not be noted: {e}");
            }
        }
        // Frees the lock, after the result is stored.
        drop(tx);
    });
    Ok(())
}

/// The types whose items the schema applies to.
async fn types(state: &AppState, schema: &Entity) -> Result<Vec<String>, ApiError> {
    let types: Vec<String> = schema
        .doc
        .applies_to
        .iter()
        .flat_map(|f| f.values().flatten())
        .map(ToString::to_string)
        .collect();
    match state.catalog.subtype_property() {
        Some(p) if schema.doc.include_subtypes => {
            store::with_subtypes(&state.pool, p, &types).await
        }
        _ => Ok(types),
    }
}

/// Reads the items one after the other and checks them in chunks. Memory use
/// does not depend on how many there are.
async fn check(
    state: &AppState,
    tx: &mut Transaction<'static, Postgres>,
    schema: &Entity,
    types: &[String],
    run: i64,
) -> Result<Findings, ApiError> {
    let mut found = Findings::default();
    let Some(type_property) = state.catalog.type_property() else {
        return Ok(found);
    };
    let schemas = std::slice::from_ref(schema);
    let mut known = store::Types::new(type_property, schemas);
    known.subtype_property = state.catalog.subtype_property();
    let external: Vec<String> = schema
        .doc
        .fields
        .iter()
        .filter(|f| f.datatype == Datatype::ExternalId)
        .map(|f| f.property.to_string())
        .collect();
    // Everything that links to one of the types; whether an item *is* of the
    // type (and not, say, about it) is seen from its document.
    let mut rows = sqlx::query_as::<_, (String, serde_json::Value)>(
        "SELECT e.id, e.doc FROM entity e
          WHERE e.kind = 'item' AND NOT e.deleted
            AND e.id IN (SELECT from_id FROM entity_link WHERE to_id = ANY($1))",
    )
    .bind(types)
    .fetch(&mut **tx);
    let mut conn = state.pool.acquire().await?;
    let mut told = Instant::now();
    loop {
        let mut chunk: Vec<(ItemId, EntityDoc)> = Vec::with_capacity(CHUNK);
        while chunk.len() < CHUNK {
            let Some((id, doc)) = rows.try_next().await? else {
                break;
            };
            if let Ok(id) = id.parse() {
                chunk.push((id, serde_json::from_value(doc)?));
            }
        }
        let last = chunk.len() < CHUNK;
        found.seen += chunk.len() as u64;
        check_chunk(
            &mut conn, schemas, &mut known, &external, &chunk, &mut found,
        )
        .await?;
        if last {
            return Ok(found);
        }
        if told.elapsed() >= PROGRESS {
            told = Instant::now();
            sqlx::query("UPDATE schema_report SET seen = $2, updated_at = now() WHERE id = $1")
                .bind(run)
                .bind(found.seen as i64)
                .execute(&mut *conn)
                .await?;
        }
    }
}

async fn check_chunk(
    conn: &mut PgConnection,
    schemas: &[Entity],
    known: &mut store::Types,
    external: &[String],
    chunk: &[(ItemId, EntityDoc)],
    found: &mut Findings,
) -> Result<(), ApiError> {
    let docs: Vec<(Option<EntityId>, &EntityDoc)> = chunk
        .iter()
        .map(|(id, doc)| (Some(EntityId::Item(*id)), doc))
        .collect();
    let warnings = store::all_schema_warnings(conn, schemas, known, &docs).await?;
    let checked: BTreeSet<ItemId> = chunk
        .iter()
        .filter(|(_, doc)| known.applies(doc, schemas))
        .map(|(id, _)| *id)
        .collect();
    // An item counts once per kind of problem, however many values have it.
    let mut kinds: HashSet<(ItemId, Kind)> = HashSet::new();
    let mut items: HashSet<ItemId> = HashSet::new();
    for (n, w) in &warnings {
        let (id, kind) = (chunk[*n].0, Kind::of(w));
        items.insert(id);
        if kinds.insert((id, kind.clone())) {
            found.add(kind, id, None);
        }
    }
    if !external.is_empty() {
        let ids: Vec<String> = checked.iter().map(ToString::to_string).collect();
        type Row = (String, String, String, Vec<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT a.entity_id, a.property, a.value, o.ids
               FROM external_id a
              CROSS JOIN LATERAL (
                SELECT array_agg(s.entity_id) AS ids FROM (
                  SELECT b.entity_id FROM external_id b
                   WHERE b.property = a.property AND b.value = a.value AND b.entity_id <> a.entity_id
                   LIMIT $3) s) o
              WHERE a.entity_id = ANY($1) AND a.property = ANY($2) AND o.ids IS NOT NULL
              ORDER BY a.entity_id, a.property, a.value",
        )
        .bind(&ids)
        .bind(external)
        .bind(MAX_SAME)
        .fetch_all(&mut *conn)
        .await?;
        for (id, property, value, same) in rows {
            let (Ok(id), Ok(property)) = (id.parse::<ItemId>(), property.parse()) else {
                continue;
            };
            let kind = Kind {
                code: "duplicate_external_id",
                property: Some(property),
                qualifier: None,
                lang: None,
            };
            items.insert(id);
            if kinds.insert((id, kind.clone())) {
                found.add(kind, id, Some(Same { value, items: same }));
            }
        }
    }
    found.checked += checked.len() as u64;
    found.with_findings += items.len() as u64;
    Ok(())
}

/// Stores the result; it replaces the schema's earlier ones.
async fn save(pool: &PgPool, schema: &Entity, run: i64, found: Findings) -> Result<(), ApiError> {
    let mut kinds: Vec<(Kind, Finding)> = found.kinds.into_iter().collect();
    kinds.sort_by_cached_key(|(k, _)| (k.place(&schema.doc), k.code));
    let mut tx = pool.begin().await?;
    for (kind, finding) in kinds {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO schema_report_finding (report, code, property, qualifier, lang, items)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(run)
        .bind(kind.code)
        .bind(kind.property.map(|p| p.to_string()))
        .bind(kind.qualifier.map(|p| p.to_string()))
        .bind(kind.lang)
        .bind(finding.count as i64)
        .fetch_one(&mut *tx)
        .await?;
        let numbers: Vec<i64> = finding
            .items
            .iter()
            .map(|(i, _)| i.number() as i64)
            .collect();
        let (values, same): (Vec<_>, Vec<_>) = finding
            .items
            .into_iter()
            .map(|(_, s)| s.map(|s| (s.value, s.items.join(","))).unzip())
            .unzip();
        sqlx::query(
            "INSERT INTO schema_report_item (finding, item, value, same_as)
             SELECT $1, x.item, x.value, string_to_array(x.same, ',')
               FROM UNNEST($2::bigint[], $3::text[], $4::text[]) AS x(item, value, same)",
        )
        .bind(id)
        .bind(&numbers)
        .bind(&values as &Vec<Option<String>>)
        .bind(&same as &Vec<Option<String>>)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE schema_report SET status = 'done', finished_at = now(), updated_at = now(),
                seen = $2, checked = $3, with_findings = $4 WHERE id = $1",
    )
    .bind(run)
    .bind(found.seen as i64)
    .bind(found.checked as i64)
    .bind(found.with_findings as i64)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM schema_report WHERE schema_id = $1 AND id < $2")
        .bind(schema.id.to_string())
        .bind(run)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// The schema of `/entities/{id}/report`.
async fn schema_of(state: &AppState, id: &str) -> Result<Entity, ApiError> {
    let id = api::parse_id(id)?;
    if id.kind() != EntityKind::Schema {
        return Err(ApiError::BadRequest(format!(
            "{id} is not a schema; only schemas have a report"
        )));
    }
    store::get_entity(&state.pool, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(id.to_string()))
}

/// `POST /entities/{id}/report`: checks all items now. Answers at once, with
/// what `GET` answers.
pub async fn run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    api::require_actor(&state, &headers)?;
    let schema = schema_of(&state, &id).await?;
    start(state.clone(), schema.clone()).await?;
    let body = body(&state, &schema).await?;
    Ok((StatusCode::ACCEPTED, Json(body)).into_response())
}

/// `GET /entities/{id}/report`: the last finished check and the running one.
pub async fn read(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let schema = schema_of(&state, &id).await?;
    Ok(Json(body(&state, &schema).await?).into_response())
}

#[derive(sqlx::FromRow)]
struct Run {
    id: i64,
    schema_rev: i64,
    status: String,
    started_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    total: i64,
    seen: i64,
    checked: i64,
    with_findings: i64,
    stale: bool,
}

async fn body(state: &AppState, schema: &Entity) -> Result<serde_json::Value, ApiError> {
    let runs: Vec<Run> = sqlx::query_as(
        "SELECT id, schema_rev, status, started_at, finished_at, total, seen, checked, with_findings,
                updated_at < now() - make_interval(secs => $2) AS stale
           FROM schema_report WHERE schema_id = $1 ORDER BY id DESC",
    )
    .bind(schema.id.to_string())
    .bind(f64::from(STALE_SECS))
    .fetch_all(&state.pool)
    .await?;
    let mut body = json!({ "id": schema.id });
    if let Some(last) = runs.first() {
        if last.status == "running" && !last.stale {
            body["running"] = json!({
                "started_at": last.started_at, "seen": last.seen, "total": last.total,
            });
        } else if last.status != "done" {
            body["failed_at"] = json!(last.started_at);
        }
    }
    let Some(done) = runs.iter().find(|r| r.status == "done") else {
        return Ok(body);
    };
    type Row = (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, code, property, qualifier, lang, items
           FROM schema_report_finding WHERE report = $1 ORDER BY id",
    )
    .bind(done.id)
    .fetch_all(&state.pool)
    .await?;
    let findings: Vec<_> = rows
        .into_iter()
        .map(|(id, code, property, qualifier, lang, items)| {
            let mut v = json!({ "id": id, "code": code, "items": items });
            for (name, x) in [
                ("property", property),
                ("qualifier", qualifier),
                ("lang", lang),
            ] {
                if let Some(x) = x {
                    v[name] = json!(x);
                }
            }
            v
        })
        .collect();
    body["result"] = json!({
        "finished_at": done.finished_at,
        "schema_rev": done.schema_rev,
        "outdated": done.schema_rev as u64 != schema.rev,
        "checked": done.checked,
        "with_findings": done.with_findings,
        "findings": findings,
    });
    Ok(body)
}

#[derive(Deserialize)]
pub struct ItemsParams {
    finding: Option<i64>,
    /// Cursor: the `next` of the previous page.
    after: Option<String>,
    limit: Option<i64>,
    lang: Option<String>,
}

/// `GET /entities/{id}/report/items?finding=…`: the items of one finding.
pub async fn items(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<ItemsParams>,
) -> Result<Response, ApiError> {
    let schema = schema_of(&state, &id).await?;
    let finding = params.finding.ok_or_else(|| {
        ApiError::BadRequest("expected `?finding=` with the `id` of a finding".into())
    })?;
    let limit = params.limit.unwrap_or(ITEMS_LIMIT);
    if !(1..=ITEMS_MAX).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "`limit` must be 1 to {ITEMS_MAX}"
        )));
    }
    let after = match &params.after {
        None => 0,
        Some(a) => a
            .parse::<ItemId>()
            .map_err(|e| ApiError::BadRequest(format!("`after`: {e}")))?
            .number() as i64,
    };
    let chain = api::lang_chain(&state, &params.lang)?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM schema_report_finding f JOIN schema_report r ON r.id = f.report
                         WHERE f.id = $1 AND r.schema_id = $2)",
    )
    .bind(finding)
    .bind(schema.id.to_string())
    .fetch_one(&state.pool)
    .await?;
    if !exists {
        // Also when a newer check has replaced it.
        return Err(ApiError::NotFound(format!("finding {finding} of {id}")));
    }
    type Row = (i64, Option<String>, Option<Vec<String>>);
    let mut rows: Vec<Row> = sqlx::query_as(
        "SELECT i.item, i.value, i.same_as
           FROM schema_report_item i JOIN entity e ON e.id = 'E' || i.item AND NOT e.deleted
          WHERE i.finding = $1 AND i.item > $2 ORDER BY i.item LIMIT $3",
    )
    .bind(finding)
    .bind(after)
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let mut ids: Vec<String> = rows.iter().map(|(n, ..)| format!("E{n}")).collect();
    let next = more.then(|| ids.last().cloned()).flatten();
    ids.extend(rows.iter().flat_map(|(.., s)| s.iter().flatten().cloned()));
    let labels = api::labels_in(&state, &ids, &chain).await?;
    let entry = |id: &str| {
        let mut v = BTreeMap::from([("id", json!(id))]);
        if let Some(l) = labels.get(id) {
            v.insert("label", l.clone());
        }
        v
    };
    let items: Vec<_> = rows
        .iter()
        .map(|(n, value, same)| {
            let mut v = entry(&format!("E{n}"));
            if let Some(value) = value {
                v.insert("value", json!(value));
            }
            if let Some(same) = same {
                let same: Vec<_> = same.iter().map(|id| entry(id)).collect();
                v.insert("same_as", json!(same));
            }
            v
        })
        .collect();
    Ok(Json(json!({ "items": items, "next": next })).into_response())
}

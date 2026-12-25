//! Search (API reference: search).
//!
//! The API only knows two traits, so the engine can be swapped:
//! [`SearchIndex`] answers queries, [`SearchIndexer`] keeps an external
//! engine up to date from `change_log` with the engine-independent
//! [`SearchDoc`]. [`PgSearch`] searches PostgreSQL (`term.norm` with
//! `pg_trgm`) and needs no indexer: terms are written with the entity.
//!
//! [`search`] is what the API calls. An entity ID (`E12`) or a property /
//! schema key (`instance_of`) is matched exactly in PostgreSQL, whatever the
//! engine, and always comes first; the engine adds text matches in labels
//! and aliases (not descriptions). Text is compared in its normalized form
//! (`core::lang::normalize`: NFC, language-aware lower case), never with a
//! bare `lower()`.

use std::future::Future;
use std::pin::Pin;

use olobase_core::lang::normalize;
use olobase_core::{EntityId, EntityKind, LangTag, SearchDoc};
use serde::Serialize;
use sqlx::PgPool;

use crate::error::ApiError;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub struct SearchQuery {
    pub text: String,
    pub kind: Option<EntityKind>,
    /// Languages to normalize the text for (the fallback chain). Matches in
    /// other languages are found too; these only decide case folding.
    pub langs: Vec<LangTag>,
    pub limit: i64,
    pub offset: i64,
    /// Only items with one of these types (not deprecated): the type
    /// property and the type IDs.
    pub types: Option<(String, Vec<String>)>,
    /// Entities not to return (already found as exact ID / key matches).
    pub exclude: Vec<EntityId>,
}

/// What matched: `label`, `alias`, `id` or `key`.
#[derive(Debug, Clone, Serialize)]
pub struct Match {
    #[serde(rename = "type")]
    pub field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    pub text: String,
}

pub struct SearchHit {
    pub id: EntityId,
    pub matched: Match,
}

pub struct SearchResults {
    /// Best matches first.
    pub hits: Vec<SearchHit>,
    /// All matches, if the engine counts them.
    pub total: Option<u64>,
}

/// Text search in labels and aliases. Implemented by every engine.
pub trait SearchIndex: Send + Sync {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<SearchResults, ApiError>>;
}

/// Keeps an external engine's index up to date. Fed from `change_log` by a
/// worker with its own `sync_state` row; the index can always be rebuilt
/// from PostgreSQL with [`reset`](SearchIndexer::reset) and a replay.
pub trait SearchIndexer: Send + Sync {
    /// The `sync_state` consumer name, e.g. `search:meilisearch`.
    fn consumer(&self) -> &str;
    /// Creates the index and its settings if needed. Idempotent; the
    /// worker calls it before its first pass.
    fn prepare(&self) -> BoxFuture<'_, Result<(), ApiError>>;
    /// Adds or replaces documents.
    fn upsert<'a>(&'a self, docs: &'a [SearchDoc]) -> BoxFuture<'a, Result<(), ApiError>>;
    /// Removes documents (deleted entities).
    fn delete<'a>(&'a self, ids: &'a [EntityId]) -> BoxFuture<'a, Result<(), ApiError>>;
    /// Empties the index and (re)creates its settings.
    fn reset(&self) -> BoxFuture<'_, Result<(), ApiError>>;
}

/// Items with one of the types: `$3` the type property, `$4` the type IDs
/// (`''` / empty: no filter). Expects the entity as `e`.
macro_rules! type_filter_3_4 {
    () => {
        "($3 = '' OR (e.kind = 'item' AND EXISTS (
            SELECT 1 FROM jsonb_array_elements(coalesce(e.doc->'statements'->$3, '[]')) s
             WHERE s->'value'->>'value' = ANY($4)
               AND coalesce(s->>'rank', 'normal') <> 'deprecated')))"
    };
}

/// Exact ID / key matches first (from PostgreSQL), then the engine's text
/// matches, without duplicates. `limit` and `offset` apply to the whole list.
pub async fn search(
    pool: &PgPool,
    index: &dyn SearchIndex,
    q: SearchQuery,
) -> Result<Vec<SearchHit>, ApiError> {
    let exact = exact_matches(pool, &q).await?;
    let skip = usize::try_from(q.offset).unwrap_or(0);
    let take = usize::try_from(q.limit).unwrap_or(0);
    let exclude: Vec<EntityId> = exact.iter().map(|h| h.id).collect();
    let count = exact.len() as i64;
    let mut hits: Vec<SearchHit> = exact.into_iter().skip(skip).take(take).collect();
    let rest = q.limit - hits.len() as i64;
    if rest > 0 {
        let q = SearchQuery {
            limit: rest,
            offset: (q.offset - count).max(0),
            exclude,
            ..q
        };
        hits.extend(index.search(&q).await?.hits);
    }
    Ok(hits)
}

/// The entity with this ID, the property and the schema with this key, if
/// they exist, are not deleted and pass the filters.
async fn exact_matches(pool: &PgPool, q: &SearchQuery) -> Result<Vec<SearchHit>, ApiError> {
    let text = q.text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, String)> = sqlx::query_as(concat!(
        "WITH hits AS (
           SELECT e.id, 'id' AS field, e.id AS text FROM entity e WHERE e.id = $1
           UNION ALL
           SELECT k.property_id, 'key', k.key FROM property_key k WHERE k.key = $1
           UNION ALL
           SELECT k.schema_id, 'key', k.key FROM schema_key k WHERE k.key = $1
         )
         SELECT DISTINCT ON (h.id) h.id, h.field, h.text
           FROM hits h JOIN entity e ON e.id = h.id
          WHERE NOT e.deleted AND ($2 = '' OR e.kind = $2) AND ",
        type_filter_3_4!(),
        "
          ORDER BY h.id, h.field"
    ))
    .bind(text)
    .bind(q.kind.map(kind_str).unwrap_or_default())
    .bind(type_property(q))
    .bind(type_ids(q))
    .fetch_all(pool)
    .await?;
    let mut hits: Vec<SearchHit> = rows
        .into_iter()
        .filter_map(|(id, field, text)| {
            Some(SearchHit {
                id: id.parse().ok()?,
                matched: Match {
                    field,
                    lang: None,
                    text,
                },
            })
        })
        .collect();
    // An ID before a key, then by ID.
    hits.sort_by_key(|h| (h.matched.field != "id", h.id.to_string()));
    Ok(hits)
}

fn type_property(q: &SearchQuery) -> &str {
    q.types
        .as_ref()
        .map(|(p, _)| p.as_str())
        .unwrap_or_default()
}

fn type_ids(q: &SearchQuery) -> Vec<String> {
    q.types.as_ref().map(|(_, t)| t.clone()).unwrap_or_default()
}

/// Search in PostgreSQL.
pub struct PgSearch {
    pub pool: PgPool,
}

impl SearchIndex for PgSearch {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<SearchResults, ApiError>> {
        Box::pin(async move {
            Ok(SearchResults {
                hits: pg_search(&self.pool, q).await?,
                total: None,
            })
        })
    }
}

/// Ranking, best first: an exact label or alias (1), a label or alias that
/// starts with the text (2), one that contains it (3).
/// Labels come before aliases, then shorter texts, then the entity ID. Each
/// entity appears once, with its best match.
async fn pg_search(pool: &PgPool, q: &SearchQuery) -> Result<Vec<SearchHit>, ApiError> {
    let text = q.text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    // One normalized form per distinct case folding (Turkish differs).
    let mut norms: Vec<String> = q.langs.iter().map(|l| normalize(text, l)).collect();
    let en: LangTag = "en".parse().expect("valid language tag");
    norms.push(normalize(text, &en));
    norms.sort();
    norms.dedup();
    let patterns: Vec<String> = norms.iter().map(|n| like_escape(n)).collect();

    type Row = (String, String, Option<String>, String);
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "WITH hits AS (
           SELECT t.entity_id AS id,
                  CASE WHEN t.norm = ANY($5) THEN 1
                       WHEN t.norm LIKE ANY(SELECT p || '%' FROM unnest($6::text[]) p) THEN 2
                       ELSE 3 END AS rank,
                  CASE t.kind WHEN 'label' THEN 0 ELSE 1 END AS field_rank,
                  t.kind AS field, t.lang, t.value AS text
             FROM term t
            WHERE t.kind IN ('label', 'alias')
              AND t.norm LIKE ANY(SELECT '%' || p || '%' FROM unnest($6::text[]) p)
              AND t.entity_id <> ALL($1)
         ),
         best AS (
           SELECT DISTINCT ON (h.id) h.id, h.rank, h.field_rank, h.field, h.lang, h.text
             FROM hits h
             JOIN entity e ON e.id = h.id
            WHERE NOT e.deleted AND ($2 = '' OR e.kind = $2) AND ",
        type_filter_3_4!(),
        "
            ORDER BY h.id, h.rank, h.field_rank, length(h.text)
         )
         SELECT id, field, lang, text FROM best
         ORDER BY rank, field_rank, length(text), id
         LIMIT $7 OFFSET $8"
    ))
    .bind(
        q.exclude
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>(),
    )
    .bind(q.kind.map(kind_str).unwrap_or_default())
    .bind(type_property(q))
    .bind(type_ids(q))
    .bind(&norms)
    .bind(&patterns)
    .bind(q.limit)
    .bind(q.offset)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .filter_map(|(id, field, lang, text)| {
            Some(SearchHit {
                id: id.parse().ok()?,
                matched: Match { field, lang, text },
            })
        })
        .collect())
}

/// Escapes `%`, `_` and `\` for a `LIKE` pattern.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn kind_str(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Item => "item",
        EntityKind::Property => "property",
        EntityKind::Schema => "schema",
    }
}

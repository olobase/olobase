//! Search (API reference: search).
//!
//! The API only knows the [`SearchIndex`] trait. v0.1–v0.2 search PostgreSQL
//! ([`PgSearch`]: `term.norm` with `pg_trgm`); v0.3 adds OpenSearch behind the
//! same trait.
//!
//! A search matches labels and aliases (not descriptions), plus entity IDs
//! (`E12`) and property / schema keys (`instance_of`). Text is compared in
//! its normalized form (`core::lang::normalize`: NFC, language-aware lower
//! case), never with a bare `lower()`.

use std::future::Future;
use std::pin::Pin;

use olobase_core::lang::normalize;
use olobase_core::{EntityId, EntityKind, LangTag};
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

pub trait SearchIndex: Send + Sync {
    /// Best matches first.
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<Vec<SearchHit>, ApiError>>;
}

/// Search in PostgreSQL.
pub struct PgSearch {
    pub pool: PgPool,
}

impl SearchIndex for PgSearch {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<Vec<SearchHit>, ApiError>> {
        Box::pin(pg_search(&self.pool, q))
    }
}

/// Ranking, best first: an ID or key (0), an exact label or alias (1), a
/// label or alias that starts with the text (2), one that contains it (3).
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
    let rows: Vec<Row> = sqlx::query_as(
        "WITH hits AS (
           SELECT e.id, 0 AS rank, 0 AS field_rank, 'id' AS field, NULL::text AS lang, e.id AS text
             FROM entity e
            WHERE e.id = $1 AND NOT e.deleted
           UNION ALL
           SELECT k.property_id, 0, 0, 'key', NULL, k.key
             FROM property_key k JOIN entity e ON e.id = k.property_id
            WHERE k.key = $1 AND NOT e.deleted
           UNION ALL
           SELECT k.schema_id, 0, 0, 'key', NULL, k.key
             FROM schema_key k JOIN entity e ON e.id = k.schema_id
            WHERE k.key = $1 AND NOT e.deleted
           UNION ALL
           SELECT t.entity_id,
                  CASE WHEN t.norm = ANY($2) THEN 1
                       WHEN t.norm LIKE ANY(SELECT p || '%' FROM unnest($3::text[]) p) THEN 2
                       ELSE 3 END,
                  CASE t.kind WHEN 'label' THEN 0 ELSE 1 END,
                  t.kind, t.lang, t.value
             FROM term t
            WHERE t.kind IN ('label', 'alias')
              AND t.norm LIKE ANY(SELECT '%' || p || '%' FROM unnest($3::text[]) p)
         ),
         best AS (
           SELECT DISTINCT ON (h.id) h.id, h.rank, h.field_rank, h.field, h.lang, h.text
             FROM hits h
             JOIN entity e ON e.id = h.id
            WHERE ($4 = '' OR e.kind = $4)
              AND ($7 = '' OR (e.kind = 'item' AND EXISTS (
                    SELECT 1 FROM jsonb_array_elements(coalesce(e.doc->'statements'->$7, '[]')) s
                     WHERE s->'value'->>'value' = ANY($8)
                       AND coalesce(s->>'rank', 'normal') <> 'deprecated')))
            ORDER BY h.id, h.rank, h.field_rank, length(h.text)
         )
         SELECT id, field, lang, text FROM best
         ORDER BY rank, field_rank, length(text), id
         LIMIT $5 OFFSET $6",
    )
    .bind(text)
    .bind(&norms)
    .bind(&patterns)
    .bind(q.kind.map(kind_str).unwrap_or_default())
    .bind(q.limit)
    .bind(q.offset)
    .bind(
        q.types
            .as_ref()
            .map(|(p, _)| p.as_str())
            .unwrap_or_default(),
    )
    .bind(q.types.as_ref().map(|(_, t)| t.clone()).unwrap_or_default())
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

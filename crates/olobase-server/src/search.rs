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
use std::time::{Duration, Instant};

use olobase_core::lang::{fold_accents, normalize};
use olobase_core::{EntityId, EntityKind, LangTag, SearchDoc};
use serde::Serialize;
use sqlx::{PgConnection, PgPool};

use crate::error::ApiError;

/// The version of the indexed document's shape. Raising it makes every
/// external index refill: the consumer name carries it (a new `sync_state`
/// row starts from the beginning) and an index with an older mapping is
/// recreated.
pub const DOC_VERSION: u32 = 2;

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
    /// The installation's type property (ID), for the `type` facet.
    pub type_property: Option<String>,
    /// Counts to return besides the hits.
    pub facets: Vec<Facet>,
}

/// A count of all matches by one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facet {
    /// By entity kind: item, property, schema.
    Kind,
    /// By type (the type property's values that are not deprecated).
    Type,
}

/// Most values per facet.
pub const FACET_SIZE: usize = 20;

/// How many entities match in all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Total {
    pub value: u64,
    /// `false` if the engine estimated it.
    pub exact: bool,
}

/// Facet counts, most frequent first: `(value, count)`. `None` if not asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FacetCounts {
    pub kind: Option<Vec<(String, u64)>>,
    pub types: Option<Vec<(String, u64)>>,
}

/// Sorts by count (most first), then value, and keeps [`FACET_SIZE`].
pub fn top(mut counts: Vec<(String, u64)>) -> Vec<(String, u64)> {
    counts.retain(|(_, n)| *n > 0);
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts.truncate(FACET_SIZE);
    counts
}

/// Adds counts to a facet list (summing equal values).
fn add_counts(list: &mut Option<Vec<(String, u64)>>, more: impl IntoIterator<Item = String>) {
    let Some(list) = list else { return };
    for v in more {
        match list.iter_mut().find(|(x, _)| *x == v) {
            Some(e) => e.1 += 1,
            None => list.push((v, 1)),
        }
    }
    *list = top(std::mem::take(list));
}

/// What matched: `label`, `alias`, `value` (a statement value), `id` or
/// `key`.
#[derive(Debug, Clone, Serialize)]
pub struct Match {
    #[serde(rename = "type")]
    pub field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    pub text: String,
    /// The statement's property, for `value`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub property: Option<String>,
}

impl Match {
    pub fn new(field: impl Into<String>, lang: Option<String>, text: impl Into<String>) -> Self {
        Match {
            field: field.into(),
            lang,
            text: text.into(),
            property: None,
        }
    }
}

pub struct SearchHit {
    pub id: EntityId,
    pub matched: Match,
}

pub struct SearchResults {
    /// Best matches first.
    pub hits: Vec<SearchHit>,
    /// All matches, if the engine counts them.
    pub total: Option<Total>,
    /// The facets the query asked for.
    pub facets: FacetCounts,
}

/// A word that completes the last, unfinished word of a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// Normalized (lower case), with its accents.
    pub word: String,
    /// Entities that have it, together with the words before it.
    pub count: u64,
}

/// Text search in labels and aliases. Implemented by every engine.
pub trait SearchIndex: Send + Sync {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<SearchResults, ApiError>>;

    /// Words of labels and aliases that complete the last word of the text,
    /// the most used first; `offset` and `facets` are ignored. Optional: an
    /// engine without it has no completions.
    fn complete<'a>(
        &'a self,
        _: &'a SearchQuery,
    ) -> BoxFuture<'a, Result<Vec<Completion>, ApiError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Keeps an external engine's index up to date. Fed from `change_log` by a
/// worker with its own `sync_state` row; the index can always be rebuilt
/// from PostgreSQL with [`reset`](SearchIndexer::reset) and a replay.
pub trait SearchIndexer: Send + Sync {
    /// The `sync_state` consumer name, e.g. `search:opensearch:olobase:v2`
    /// (engine, index, [`DOC_VERSION`]).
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
    /// Deletes the index; nothing if it does not exist.
    fn drop_index(&self) -> BoxFuture<'_, Result<(), ApiError>>;
    /// The documents as text for the engine's own bulk loader, if it has one
    /// that is much faster than [`upsert`](SearchIndexer::upsert).
    fn bulk_text(&self, _: &[SearchDoc]) -> Option<Result<String, ApiError>> {
        None
    }
    /// Documents in the index; `None` if it does not exist.
    fn count(&self) -> BoxFuture<'_, Result<Option<u64>, ApiError>>;
    /// The engine and index, for messages: `opensearch index olobase`.
    fn describe(&self) -> String;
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

/// The distinct item values of `$5` (the type property; `''`: none) in
/// statements of `e` that are not deprecated, as `text[]`.
macro_rules! types_of_e_5 {
    () => {
        "coalesce((SELECT array_agg(DISTINCT s->'value'->>'value')
            FROM jsonb_array_elements(coalesce(e.doc->'statements'->$5, '[]')) s
           WHERE s->'value'->>'type' = 'item'
             AND coalesce(s->>'rank', 'normal') <> 'deprecated'), '{}')"
    };
}

/// [`types_of_e_5`] with the type property in `$9`.
macro_rules! types_of_e_9 {
    () => {
        "coalesce((SELECT array_agg(DISTINCT s->'value'->>'value')
            FROM jsonb_array_elements(coalesce(e.doc->'statements'->$9, '[]')) s
           WHERE s->'value'->>'type' = 'item'
             AND coalesce(s->>'rank', 'normal') <> 'deprecated'), '{}')"
    };
}

/// Exact ID / key matches first (from PostgreSQL), then the engine's text
/// matches, without duplicates. `limit` and `offset` apply to the whole
/// list; the total and the facets count both.
pub async fn search(
    pool: &PgPool,
    index: &dyn SearchIndex,
    q: SearchQuery,
) -> Result<SearchResults, ApiError> {
    let exact = exact_matches(pool, &q).await?;
    let skip = usize::try_from(q.offset).unwrap_or(0);
    let take = usize::try_from(q.limit).unwrap_or(0);
    let exclude: Vec<EntityId> = exact.iter().map(|e| e.hit.id).collect();
    let count = exact.len() as i64;
    let kinds: Vec<String> = exact.iter().map(|e| e.kind.clone()).collect();
    let types: Vec<String> = exact.iter().flat_map(|e| e.types.clone()).collect();
    let mut hits: Vec<SearchHit> = exact
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|e| e.hit)
        .collect();
    // Always asked, also for an empty rest: the total and facets come from it.
    let rest = q.limit - hits.len() as i64;
    let q = SearchQuery {
        limit: rest,
        offset: (q.offset - count).max(0),
        exclude,
        ..q
    };
    let mut res = index.search(&q).await?;
    hits.append(&mut res.hits);
    let total = res.total.map(|t| Total {
        value: t.value + count as u64,
        exact: t.exact,
    });
    add_counts(&mut res.facets.kind, kinds);
    add_counts(&mut res.facets.types, types);
    Ok(SearchResults {
        hits,
        total,
        facets: res.facets,
    })
}

/// An exact ID / key match, with what the facets need.
struct Exact {
    hit: SearchHit,
    kind: String,
    types: Vec<String>,
}

/// The entity with this ID, the property and the schema with this key, if
/// they exist, are not deleted and pass the filters.
async fn exact_matches(pool: &PgPool, q: &SearchQuery) -> Result<Vec<Exact>, ApiError> {
    let text = q.text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    type Row = (String, String, String, String, Vec<String>);
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "WITH hits AS (
           SELECT e.id, 'id' AS field, e.id AS text FROM entity e WHERE e.id = $1
           UNION ALL
           SELECT k.property_id, 'key', k.key FROM property_key k WHERE k.key = $1
           UNION ALL
           SELECT k.schema_id, 'key', k.key FROM schema_key k WHERE k.key = $1
         )
         SELECT DISTINCT ON (h.id) h.id, h.field, h.text, e.kind, ",
        types_of_e_5!(),
        "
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
    .bind(q.type_property.as_deref().unwrap_or_default())
    .fetch_all(pool)
    .await?;
    let mut hits: Vec<Exact> = rows
        .into_iter()
        .filter_map(|(id, field, text, kind, types)| {
            Some(Exact {
                hit: SearchHit {
                    id: id.parse().ok()?,
                    matched: Match::new(field, None, text),
                },
                kind,
                types,
            })
        })
        .collect();
    // An ID before a key, then by ID.
    hits.sort_by_key(|e| (e.hit.matched.field != "id", e.hit.id.to_string()));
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
    /// How long one search may take.
    pub timeout: Duration,
}

impl SearchIndex for PgSearch {
    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<SearchResults, ApiError>> {
        Box::pin(pg_search(&self.pool, self.timeout, q))
    }
}

/// Ranking, best first: an exact label or alias (1), a label or alias that
/// starts with the text (2), one that contains it (3), then the same for
/// statement values (4, 5, 6).
/// Accents do not matter, but within a group texts that match as spelled come
/// first. Then labels before aliases, shorter texts, the entity ID. Each
/// entity appears once, with its best match (the same order as [`crate::rank`]).
///
/// All queries together may take `timeout`; then PostgreSQL stops the running
/// one. Without a limit it would go on after the client has given up.
async fn pg_search(
    pool: &PgPool,
    timeout: Duration,
    q: &SearchQuery,
) -> Result<SearchResults, ApiError> {
    let text = q.text.trim();
    if text.is_empty() {
        return Ok(SearchResults {
            hits: Vec::new(),
            total: Some(Total {
                value: 0,
                exact: true,
            }),
            facets: FacetCounts::default(),
        });
    }
    // One normalized form per distinct case folding (Turkish differs).
    let mut norms: Vec<String> = q.langs.iter().map(|l| normalize(text, l)).collect();
    let en: LangTag = "en".parse().expect("valid language tag");
    norms.push(normalize(text, &en));
    norms.sort();
    norms.dedup();
    let patterns: Vec<String> = norms.iter().map(|n| contains_pattern(n)).collect();
    let mut folds: Vec<String> = norms.iter().map(|n| fold_accents(n)).collect();
    folds.sort();
    folds.dedup();
    let fold_patterns: Vec<String> = folds.iter().map(|n| contains_pattern(n)).collect();
    let exclude: Vec<String> = q.exclude.iter().map(|id| id.to_string()).collect();
    let kind = q.kind.map(kind_str).unwrap_or_default();
    let (type_prop, type_list) = (type_property(q), type_ids(q));

    // $1 exclude, $2 kind, $3/$4 type filter, $5 norms, $6 their patterns,
    // $7 the norms without accents, $8 their patterns. `fold` finds, `norm`
    // tells whether it matches as spelled. The patterns are bound ready-made:
    // built in SQL (`'%' || p || '%'`), PostgreSQL would not use the index.
    macro_rules! best {
        () => {
            concat!(
                "WITH hits AS (
                   SELECT t.entity_id AS id,
                          CASE WHEN t.norm = ANY($5) THEN 1
                               WHEN t.norm LIKE ANY(SELECT substr(p, 2) FROM unnest($6::text[]) p) THEN 2
                               WHEN t.norm LIKE ANY($6::text[]) THEN 3
                               WHEN t.fold = ANY($7) THEN 1
                               WHEN t.fold LIKE ANY(SELECT substr(p, 2) FROM unnest($8::text[]) p) THEN 2
                               ELSE 3 END AS rank,
                          CASE t.kind WHEN 'label' THEN 0 ELSE 1 END
                            + CASE WHEN t.norm LIKE ANY($6::text[]) THEN 0 ELSE 3 END AS field_rank,
                          t.kind AS field, t.lang, t.value AS text, NULL AS property
                     FROM term t
                    WHERE t.kind IN ('label', 'alias')
                      AND t.fold LIKE ANY($8::text[])
                      AND t.entity_id <> ALL($1)
                   UNION ALL
                   SELECT v.entity_id,
                          CASE WHEN v.norm = ANY($5) THEN 4
                               WHEN v.norm LIKE ANY(SELECT substr(p, 2) FROM unnest($6::text[]) p) THEN 5
                               WHEN v.norm LIKE ANY($6::text[]) THEN 6
                               WHEN v.fold = ANY($7) THEN 4
                               WHEN v.fold LIKE ANY(SELECT substr(p, 2) FROM unnest($8::text[]) p) THEN 5
                               ELSE 6 END,
                          2 + CASE WHEN v.norm LIKE ANY($6::text[]) THEN 0 ELSE 3 END,
                          'value', v.lang, v.value, v.property
                     FROM search_value v
                    WHERE v.fold LIKE ANY($8::text[])
                      AND v.entity_id <> ALL($1)
                 ),
                 best AS (
                   SELECT DISTINCT ON (h.id) h.id, h.rank, h.field_rank, h.field, h.lang, h.text, h.property
                     FROM hits h
                     JOIN entity e ON e.id = h.id
                    WHERE NOT e.deleted AND ($2 = '' OR e.kind = $2) AND ",
                type_filter_3_4!(),
                "
                    ORDER BY h.id, h.rank, h.field_rank, length(h.text)
                 ) "
            )
        };
    }
    type Row = (String, String, Option<String>, String, Option<String>);
    let mut tx = pool.begin().await?;
    let deadline = Instant::now() + timeout;
    limit_statement(&mut tx, deadline).await?;
    let rows: Vec<Row> = sqlx::query_as(concat!(
        best!(),
        "SELECT id, field, lang, text, property FROM best
         ORDER BY rank, field_rank, length(text), id
         LIMIT $9 OFFSET $10"
    ))
    .bind(&exclude)
    .bind(kind)
    .bind(type_prop)
    .bind(&type_list)
    .bind(&norms)
    .bind(&patterns)
    .bind(&folds)
    .bind(&fold_patterns)
    .bind(q.limit)
    .bind(q.offset)
    .fetch_all(&mut *tx)
    .await
    .map_err(timed_out)?;
    let hits = rows
        .into_iter()
        .filter_map(|(id, field, lang, text, property)| {
            Some(SearchHit {
                id: id.parse().ok()?,
                matched: Match {
                    property,
                    ..Match::new(field, lang, text)
                },
            })
        })
        .collect();

    limit_statement(&mut tx, deadline).await?;
    let (total,): (i64,) = sqlx::query_as(concat!(best!(), "SELECT count(*) FROM best"))
        .bind(&exclude)
        .bind(kind)
        .bind(type_prop)
        .bind(&type_list)
        .bind(&norms)
        .bind(&patterns)
        .bind(&folds)
        .bind(&fold_patterns)
        .fetch_one(&mut *tx)
        .await
        .map_err(timed_out)?;

    let mut facets = FacetCounts::default();
    if q.facets.contains(&Facet::Kind) {
        limit_statement(&mut tx, deadline).await?;
        let rows: Vec<(String, i64)> = sqlx::query_as(concat!(
            best!(),
            "SELECT e.kind, count(*) FROM best b JOIN entity e ON e.id = b.id GROUP BY e.kind"
        ))
        .bind(&exclude)
        .bind(kind)
        .bind(type_prop)
        .bind(&type_list)
        .bind(&norms)
        .bind(&patterns)
        .bind(&folds)
        .bind(&fold_patterns)
        .fetch_all(&mut *tx)
        .await
        .map_err(timed_out)?;
        facets.kind = Some(top(rows.into_iter().map(|(k, n)| (k, n as u64)).collect()));
    }
    if q.facets.contains(&Facet::Type) {
        let rows: Vec<(String, i64)> = match q.type_property.as_deref() {
            None => Vec::new(),
            Some(tp) => {
                limit_statement(&mut tx, deadline).await?;
                sqlx::query_as(concat!(
                    best!(),
                    "SELECT t, count(*) FROM best b JOIN entity e ON e.id = b.id,
                            unnest(",
                    types_of_e_9!(),
                    ") t
                     GROUP BY t ORDER BY count(*) DESC, t LIMIT $10"
                ))
                .bind(&exclude)
                .bind(kind)
                .bind(type_prop)
                .bind(&type_list)
                .bind(&norms)
                .bind(&patterns)
                .bind(&folds)
                .bind(&fold_patterns)
                .bind(tp)
                .bind(FACET_SIZE as i64)
                .fetch_all(&mut *tx)
                .await
                .map_err(timed_out)?
            }
        };
        facets.types = Some(top(rows.into_iter().map(|(t, n)| (t, n as u64)).collect()));
    }
    tx.commit().await?;
    Ok(SearchResults {
        hits,
        total: Some(Total {
            value: total as u64,
            exact: true,
        }),
        facets,
    })
}

/// Lets the transaction's next statement run until `deadline`.
async fn limit_statement(tx: &mut PgConnection, deadline: Instant) -> Result<(), ApiError> {
    // 0 would mean no limit.
    let ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if ms == 0 {
        return Err(ApiError::SearchTimeout);
    }
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(ms.to_string())
        .execute(tx)
        .await?;
    Ok(())
}

/// PostgreSQL reports a statement stopped by `statement_timeout` as
/// `query_canceled`.
fn timed_out(e: sqlx::Error) -> ApiError {
    match e.as_database_error().and_then(|e| e.code()) {
        Some(code) if code == "57014" => ApiError::SearchTimeout,
        _ => e.into(),
    }
}

/// The `LIKE` pattern for texts that contain `s`, with `%`, `_` and `\` in it
/// taken literally. Without its first character: texts that start with `s`.
fn contains_pattern(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('%');
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

fn kind_str(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Item => "item",
        EntityKind::Property => "property",
        EntityKind::Schema => "schema",
    }
}

//! PostgreSQL store.
//!
//! A write is one transaction: fetch what validation needs ("collect, fetch,
//! validate"), then update `entity`, add a `revision`, rebuild `term`,
//! `entity_link` and `external_id`, and append to `change_log` (outbox).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use olobase_core::lang::{fold_accents, normalize};
use olobase_core::{
    Datatype, Entity, EntityDoc, EntityId, EntityKind, ItemId, LangTag, PropertyId, Rank, Resolved,
    Statement, StatementId, ValidationConfig, ValidationError, Value, referenced_ids, schema,
    validate,
};
use serde::Serialize;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use crate::auth::Actor;
use crate::catalog::{CHANNEL, Catalog};
use crate::error::ApiError;
use crate::keys::NewProperty;

/// Maximum length of a change comment.
pub const MAX_COMMENT_LEN: usize = 500;

pub struct WriteInput<'a> {
    pub doc: EntityDoc,
    pub comment: Option<String>,
    pub actor: &'a Actor,
    pub new_properties: NewProperties<'a>,
}

/// Properties to create together with a write, because it uses their keys.
#[derive(Clone, Copy)]
pub struct NewProperties<'a> {
    pub list: &'a [NewProperty],
    /// Language of the label made from the key.
    pub lang: &'a LangTag,
}

impl NewProperties<'_> {
    /// `part_of` → a property labelled "part of".
    pub(crate) fn doc(&self, p: &NewProperty) -> EntityDoc {
        EntityDoc {
            kind: EntityKind::Property,
            datatype: Some(p.datatype),
            key: Some(p.key.clone()),
            formatter_url: None,
            equivalent_iri: None,
            applies_to: None,
            include_subtypes: false,
            languages: Vec::new(),
            fields: Vec::new(),
            labels: [(self.lang.clone(), key_label(&p.key))].into(),
            descriptions: Default::default(),
            aliases: Default::default(),
            statements: Default::default(),
        }
    }
}

pub(crate) fn key_label(key: &str) -> String {
    let words: Vec<&str> = key.split('_').filter(|w| !w.is_empty()).collect();
    words.join(" ")
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// Advisory lock key that orders `change_log` inserts ("olobase" in ASCII).
const OUTBOX_LOCK: i64 = 0x006f_6c6f_6261_7365;

/// The current entity; `None` if it never existed, [`ApiError::Gone`] if it
/// was deleted.
pub async fn get_entity(pool: &PgPool, id: EntityId) -> Result<Option<Entity>, ApiError> {
    let row: Option<(i64, serde_json::Value, bool)> =
        sqlx::query_as("SELECT rev, doc, deleted FROM entity WHERE id = $1")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await?;
    match row {
        None => Ok(None),
        Some((rev, _, true)) => Err(gone(pool, id, rev).await),
        Some((rev, doc, false)) => to_entity(id, rev, doc).map(Some),
    }
}

/// The 410 error of a deleted entity, with who deleted it and when.
async fn gone<'e, E: sqlx::PgExecutor<'e>>(executor: E, id: EntityId, rev: i64) -> ApiError {
    type Row = (String, Option<String>, DateTime<Utc>);
    let row: Result<Option<Row>, _> = sqlx::query_as(
        "SELECT author, author_name, created_at FROM revision WHERE entity_id = $1 AND rev = $2",
    )
    .bind(id.to_string())
    .bind(rev)
    .fetch_optional(executor)
    .await;
    let row = match row {
        Ok(r) => r,
        Err(e) => return e.into(),
    };
    ApiError::Gone {
        id: id.to_string(),
        rev: rev as u64,
        deleted_by: row
            .as_ref()
            .map(|(a, n, _)| n.clone().unwrap_or_else(|| a.clone())),
        deleted_at: row.map(|(_, _, t)| t),
    }
}

pub(crate) fn to_entity(
    id: EntityId,
    rev: i64,
    doc: serde_json::Value,
) -> Result<Entity, ApiError> {
    Ok(Entity {
        id,
        rev: rev as u64,
        doc: serde_json::from_value(doc)?,
    })
}

#[derive(Debug, Serialize)]
pub struct RevisionInfo {
    pub rev: u64,
    pub author: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub created_at: DateTime<Utc>,
    /// This revision deleted the entity (its document is the one before).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

/// `revision` row: `(rev | doc, author, author_name, comment, created_at, deleted)`.
type RevRow<T> = (
    T,
    String,
    Option<String>,
    Option<String>,
    DateTime<Utc>,
    bool,
);

pub async fn history(pool: &PgPool, id: EntityId) -> Result<Vec<RevisionInfo>, ApiError> {
    let rows: Vec<RevRow<i64>> = sqlx::query_as(
        "SELECT rev, author, author_name, comment, created_at, deleted FROM revision
         WHERE entity_id = $1 ORDER BY rev DESC",
    )
    .bind(id.to_string())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(rev, author, author_name, comment, created_at, deleted)| RevisionInfo {
                rev: rev as u64,
                author,
                author_name,
                comment,
                created_at,
                deleted,
            },
        )
        .collect())
}

pub async fn revision(
    pool: &PgPool,
    id: EntityId,
    rev: u64,
) -> Result<Option<(Entity, RevisionInfo)>, ApiError> {
    let row: Option<RevRow<serde_json::Value>> = sqlx::query_as(
        "SELECT doc, author, author_name, comment, created_at, deleted FROM revision
             WHERE entity_id = $1 AND rev = $2",
    )
    .bind(id.to_string())
    .bind(rev as i64)
    .fetch_optional(pool)
    .await?;
    row.map(|(doc, author, author_name, comment, created_at, deleted)| {
        Ok((
            to_entity(id, rev as i64, doc)?,
            RevisionInfo {
                rev,
                author,
                author_name,
                comment,
                created_at,
                deleted,
            },
        ))
    })
    .transpose()
}

/// Entities that link to `id` (`entity_link`).
pub async fn incoming_links(pool: &PgPool, id: EntityId) -> Result<Vec<String>, ApiError> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT from_id FROM entity_link WHERE to_id = $1 ORDER BY from_id")
            .bind(id.to_string())
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// One row of a listing: what a list shows, without the statements.
pub struct ListRow {
    pub id: EntityId,
    pub kind: EntityKind,
    pub rev: u64,
    pub datatype: Option<Datatype>,
    pub key: Option<String>,
    pub labels: BTreeMap<LangTag, String>,
    pub descriptions: BTreeMap<LangTag, String>,
}

/// What to list (`GET /entities`).
pub struct ListQuery {
    pub kind: Option<EntityKind>,
    /// Items whose type property has this value (non-deprecated).
    pub type_filter: Option<(PropertyId, ItemId)>,
    /// Keyset cursor: entities after this one.
    pub after: Option<EntityId>,
    pub limit: i64,
}

/// What a list can be sorted by. Entities without the value come last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortBy {
    /// Kind, then ID number: the order of the list without sorting.
    Id,
    Label,
    Description,
    Key,
    Datatype,
}

/// The order of a list (`sort` and `order` of `GET /entities`).
pub struct Sort {
    pub by: SortBy,
    pub descending: bool,
    /// Languages of the label or description to sort by, as it is shown.
    pub chain: Vec<LangTag>,
}

/// How long sorting a list may take. Labels depend on the language chain of
/// the request, so no index helps: every entity of the list is read.
const SORT_TIMEOUT_MS: u32 = 10_000;

/// The rows a [`ListQuery`] selects, in kind and ID number order
/// (`P2 < P10`), with keyset pagination. `columns` is fixed SQL.
async fn list_rows<T>(pool: &PgPool, columns: &str, q: &ListQuery) -> Result<Vec<T>, sqlx::Error>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
{
    // (kind, number) of the cursor; kinds sort as text: item < property < schema.
    let (after_kind, after_num) = match q.after {
        Some(id) => (kind_str(id.kind()), entity_number(id) as i64),
        None => ("", 0),
    };
    // One fixed statement: empty strings switch the filters off.
    sqlx::query_as(&format!(
        "SELECT {columns}
         FROM entity
         WHERE NOT deleted
           AND (kind, substring(id FROM 2)::bigint) > ($1, $2)
           AND ($4 = '' OR kind = $4)
           AND ($5 = '' OR (kind = 'item' AND jsonb_path_exists(
                 coalesce(doc->'statements'->$6, '[]'),
                 '$[*] ? (@.value.value == $v && @.rank != \"deprecated\")',
                 jsonb_build_object('v', $5))))
         ORDER BY kind, substring(id FROM 2)::bigint
         LIMIT $3"
    ))
    .bind(after_kind)
    .bind(after_num)
    .bind(q.limit)
    .bind(q.kind.map(kind_str).unwrap_or_default())
    .bind(
        q.type_filter
            .map(|(_, t)| t.to_string())
            .unwrap_or_default(),
    )
    .bind(
        q.type_filter
            .map(|(p, _)| p.to_string())
            .unwrap_or_default(),
    )
    .fetch_all(pool)
    .await
}

/// Whole entities, selected like [`list_entities`].
pub async fn entity_page(pool: &PgPool, q: &ListQuery) -> Result<Vec<Entity>, ApiError> {
    let rows: Vec<(String, i64, serde_json::Value)> = list_rows(pool, "id, rev, doc", q).await?;
    rows.into_iter()
        .map(|(id, rev, doc)| {
            let parsed = id.parse().map_err(|_| ApiError::NotFound(id.clone()))?;
            to_entity(parsed, rev, doc)
        })
        .collect()
}

/// The columns of a [`ListRow`].
const LIST_COLUMNS: &str = "id, rev, datatype, doc->>'key', doc->'labels', doc->'descriptions'";
type ListColumns = (
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<serde_json::Value>,
    Option<serde_json::Value>,
);

/// The rows of a sorted list. The cursor is still an entity: the page goes on
/// after its place in the order.
async fn sorted_rows(
    pool: &PgPool,
    q: &ListQuery,
    sort: &Sort,
) -> Result<Vec<ListColumns>, ApiError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(SORT_TIMEOUT_MS.to_string())
        .execute(&mut *tx)
        .await?;
    let collation = match sort.by {
        SortBy::Label | SortBy::Description => sort_collation(&mut tx, &sort.chain).await?,
        _ => "\"C\"".to_owned(),
    };
    let value = |b: &mut QueryBuilder<'_, Postgres>| match sort.by {
        // Every entity has the same value: the ID number decides.
        SortBy::Id => {
            b.push("''::text");
        }
        SortBy::Key => {
            b.push("doc->>'key'");
        }
        SortBy::Datatype => {
            b.push("datatype");
        }
        SortBy::Label => push_term(b, "labels", &sort.chain),
        SortBy::Description => push_term(b, "descriptions", &sort.chain),
    };

    // Where the cursor stands: the value it is sorted by.
    let after = match q.after {
        None => None,
        Some(id) => {
            let mut b = QueryBuilder::new("SELECT ");
            value(&mut b);
            b.push(" FROM entity WHERE id = ").push_bind(id.to_string());
            let row: Option<(Option<String>,)> =
                b.build_query_as().fetch_optional(&mut *tx).await?;
            let Some((v,)) = row else {
                return Err(ApiError::BadRequest(format!("after: no entity {id}")));
            };
            Some((id, v))
        }
    };

    let (cmp, dir) = if sort.descending {
        ("<", "DESC")
    } else {
        (">", "ASC")
    };
    // Equal values are in ID order; the order by ID itself can be turned.
    let (id_cmp, id_dir) = match sort.by {
        SortBy::Id => (cmp, dir),
        _ => (">", "ASC"),
    };
    let mut b = QueryBuilder::new(format!("SELECT {LIST_COLUMNS} FROM (SELECT *, ("));
    value(&mut b);
    b.push(format!(
        ") COLLATE {collation} AS sort_value, substring(id FROM 2)::bigint AS num
         FROM entity WHERE NOT deleted"
    ));
    if let Some(kind) = q.kind {
        b.push(" AND kind = ").push_bind(kind_str(kind));
    }
    if let Some((property, item)) = q.type_filter {
        b.push(" AND kind = 'item' AND jsonb_path_exists(coalesce(doc->'statements'->")
            .push_bind(property.to_string())
            .push(", '[]'), '$[*] ? (@.value.value == $v && @.rank != \"deprecated\")', jsonb_build_object('v', ")
            .push_bind(item.to_string())
            .push("::text))");
    }
    b.push(") e");
    if let Some((id, v)) = after {
        b.push(" WHERE (");
        match v {
            Some(v) => {
                b.push(format!("sort_value {cmp} "))
                    .push_bind(v.clone())
                    .push(" OR sort_value IS NULL OR (sort_value = ")
                    .push_bind(v);
            }
            None => {
                b.push("(sort_value IS NULL");
            }
        }
        b.push(format!(" AND (kind, num) {id_cmp} ("))
            .push_bind(kind_str(id.kind()))
            .push(", ")
            .push_bind(entity_number(id) as i64)
            .push(")))");
    }
    b.push(format!(
        " ORDER BY sort_value {dir} NULLS LAST, kind {id_dir}, num {id_dir} LIMIT "
    ))
    .push_bind(q.limit);
    let rows = b.build_query_as().fetch_all(&mut *tx).await.map_err(|e| {
        match e.as_database_error().and_then(|e| e.code()).as_deref() {
            // query_canceled
            Some("57014") => ApiError::SortTimeout,
            _ => e.into(),
        }
    })?;
    tx.commit().await?;
    Ok(rows)
}

/// The label or description in the first language of the chain that has one,
/// otherwise in any: what `lang::pick` finds.
fn push_term(b: &mut QueryBuilder<'_, Postgres>, field: &'static str, chain: &[LangTag]) {
    b.push("coalesce(");
    for tag in chain {
        b.push(format!("doc->'{field}'->>"))
            .push_bind(tag.to_string())
            .push(", ");
    }
    b.push(format!(
        "(SELECT t.value FROM jsonb_each_text(doc->'{field}') t ORDER BY t.key COLLATE \"C\" LIMIT 1))"
    ));
}

/// The alphabet of the first language (`ç` after `c` in Turkish), a general
/// one if PostgreSQL does not know it.
async fn sort_collation(conn: &mut PgConnection, chain: &[LangTag]) -> Result<String, ApiError> {
    let lang = chain
        .first()
        .and_then(|t| t.as_str().split('-').next())
        .unwrap_or("und");
    let known: Option<(String,)> = sqlx::query_as(
        "SELECT quote_ident(collname) FROM pg_collation
         WHERE collnamespace = 'pg_catalog'::regnamespace
           AND collname IN ($1 || '-x-icu', 'und-x-icu')
         ORDER BY collname = 'und-x-icu' LIMIT 1",
    )
    .bind(lang)
    .fetch_optional(conn)
    .await?;
    // PostgreSQL built without ICU: the order of the database.
    Ok(known.map_or_else(|| "\"default\"".to_owned(), |(name,)| name))
}

/// Lists entities that are not deleted, with keyset pagination: in kind and
/// ID number order (`P2 < P10`), or sorted.
pub async fn list_entities(
    pool: &PgPool,
    q: &ListQuery,
    sort: Option<&Sort>,
) -> Result<Vec<ListRow>, ApiError> {
    let rows: Vec<ListColumns> = match sort {
        None => list_rows(pool, LIST_COLUMNS, q).await?,
        Some(sort) => sorted_rows(pool, q, sort).await?,
    };
    let mut out = Vec::with_capacity(rows.len());
    for (id, rev, datatype, key, labels, descriptions) in rows {
        let Ok(id) = id.parse::<EntityId>() else {
            continue;
        };
        let terms = |v: Option<serde_json::Value>| -> BTreeMap<LangTag, String> {
            v.and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default()
        };
        out.push(ListRow {
            id,
            kind: id.kind(),
            rev: rev as u64,
            datatype: datatype
                .and_then(|d| serde_json::from_value(serde_json::Value::String(d)).ok()),
            key,
            labels: terms(labels),
            descriptions: terms(descriptions),
        });
    }
    Ok(out)
}

fn entity_number(id: EntityId) -> u64 {
    match id {
        EntityId::Item(i) => i.number(),
        EntityId::Property(p) => p.number(),
        EntityId::Schema(s) => s.number(),
    }
}

/// One entry of the recent changes.
pub struct Change {
    /// Position in `change_log`; the cursor of the next page.
    pub seq: i64,
    pub id: EntityId,
    pub rev: u64,
    /// `create`, `edit`, `delete` or `restore`.
    pub action: &'static str,
    pub info: RevisionInfo,
    /// Labels as of this revision.
    pub labels: BTreeMap<LangTag, String>,
}

/// The newest writes first, from `change_log` (every revision has a row,
/// in commit order). `before` is the `seq` of the last entry of the previous
/// page.
pub async fn recent_changes(
    pool: &PgPool,
    kind: Option<EntityKind>,
    before: Option<i64>,
    limit: i64,
) -> Result<Vec<Change>, ApiError> {
    type Row = (
        i64,
        String,
        i64,
        String,
        Option<String>,
        Option<String>,
        DateTime<Utc>,
        bool,
        bool,
        Option<serde_json::Value>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT c.seq, r.entity_id, r.rev, r.author, r.author_name, r.comment, r.created_at,
                r.deleted,
                EXISTS (SELECT 1 FROM revision p
                        WHERE p.entity_id = r.entity_id AND p.rev = r.rev - 1 AND p.deleted),
                r.doc->'labels'
         FROM change_log c
         JOIN revision r ON r.entity_id = c.entity_id AND r.rev = c.rev
         JOIN entity e ON e.id = c.entity_id
         WHERE c.seq < $1 AND ($2 = '' OR e.kind = $2)
         ORDER BY c.seq DESC
         LIMIT $3",
    )
    .bind(before.unwrap_or(i64::MAX))
    .bind(kind.map(kind_str).unwrap_or_default())
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (seq, id, rev, author, author_name, comment, created_at, deleted, restored, labels) in rows
    {
        let Ok(id) = id.parse::<EntityId>() else {
            continue;
        };
        let action = if deleted {
            "delete"
        } else if restored {
            "restore"
        } else if rev == 1 {
            "create"
        } else {
            "edit"
        };
        out.push(Change {
            seq,
            id,
            rev: rev as u64,
            action,
            info: RevisionInfo {
                rev: rev as u64,
                author,
                author_name,
                comment,
                created_at,
                deleted,
            },
            labels: labels
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
        });
    }
    Ok(out)
}

/// Entities with the given external id value.
pub async fn find_by_external_id(
    pool: &PgPool,
    property: PropertyId,
    value: &str,
) -> Result<Vec<String>, ApiError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT entity_id FROM external_id WHERE property = $1 AND value = $2 ORDER BY entity_id",
    )
    .bind(property.to_string())
    .bind(value)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Labels of the given entities, per language (one query).
pub async fn labels(
    pool: &PgPool,
    ids: &[String],
) -> Result<HashMap<String, BTreeMap<olobase_core::LangTag, String>>, ApiError> {
    terms(pool, ids, "label").await
}

/// Labels (`kind = "label"`) or descriptions of the given entities, per
/// language (one query).
pub async fn terms(
    pool: &PgPool,
    ids: &[String],
    kind: &str,
) -> Result<HashMap<String, BTreeMap<olobase_core::LangTag, String>>, ApiError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT entity_id, lang, value FROM term WHERE kind = $2 AND entity_id = ANY($1)",
    )
    .bind(ids)
    .bind(kind)
    .fetch_all(pool)
    .await?;
    let mut out: HashMap<String, BTreeMap<_, _>> = HashMap::new();
    for (id, lang, value) in rows {
        if let Ok(lang) = lang.parse() {
            out.entry(id).or_default().insert(lang, value);
        }
    }
    Ok(out)
}

/// Schema warnings for a stored entity (`GET /entities/{id}?check=true`).
pub async fn stored_warnings(
    pool: &PgPool,
    catalog: &Catalog,
    entity: &Entity,
) -> Result<Vec<ValidationError>, ApiError> {
    let mut tx = pool.begin().await?;
    let lang: LangTag = "en".parse().expect("valid language tag");
    let none = NewProperties {
        list: &[],
        lang: &lang,
    };
    let warnings = schema_warnings(&mut tx, catalog, &entity.doc, Some(entity.id), none).await?;
    tx.rollback().await?;
    Ok(warnings)
}

// ---------------------------------------------------------------------------
// Validation without writing (POST /validate)
// ---------------------------------------------------------------------------

pub async fn check(
    pool: &PgPool,
    catalog: &Catalog,
    vconfig: &ValidationConfig,
    doc: &EntityDoc,
    existing: Option<EntityId>,
    new: NewProperties<'_>,
) -> Result<Vec<ValidationError>, ApiError> {
    let mut tx = pool.begin().await?;
    let stored = match existing {
        Some(id) => Some(
            lock_entity(&mut tx, id)
                .await?
                .ok_or_else(|| ApiError::NotFound(id.to_string()))?,
        ),
        None => None,
    };
    let stored_statements = stored
        .as_ref()
        .map(|s| statement_index(&s.doc))
        .unwrap_or_default();
    let mut doc = doc.clone();
    fill_key(&mut tx, &mut doc, stored.as_ref().map(|s| &s.doc)).await?;
    let doc = &doc;
    let mut errors =
        validation_errors(&mut tx, catalog, vconfig, doc, stored_statements, new).await?;
    errors.extend(term_uniqueness(&mut tx, doc, existing).await?);
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }
    let warnings = schema_warnings(&mut tx, catalog, doc, existing, new).await?;
    tx.rollback().await?;
    Ok(warnings)
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

/// The table that keeps every key ever given to an entity of this kind, and
/// its id column. Property and schema keys are separate namespaces.
pub(crate) fn key_table(kind: EntityKind) -> Option<(&'static str, &'static str)> {
    match kind {
        EntityKind::Item => None,
        EntityKind::Property => Some(("property_key", "property_id")),
        EntityKind::Schema => Some(("schema_key", "schema_id")),
    }
}

/// Every property and schema has a key. If the document has none, the stored
/// key is kept (a key is never removed); a new one is suggested from the
/// labels (`instance of` → `instance_of`), made unique with `_2`, `_3`, ….
async fn fill_key(
    tx: &mut Transaction<'_, Postgres>,
    doc: &mut EntityDoc,
    stored: Option<&EntityDoc>,
) -> Result<(), ApiError> {
    let Some((table, _)) = key_table(doc.kind) else {
        return Ok(());
    };
    if doc.key.is_some() {
        return Ok(());
    }
    if let Some(key) = stored.and_then(|s| s.key.clone()) {
        doc.key = Some(key);
        return Ok(());
    }
    let fallback = if doc.kind == EntityKind::Schema {
        "schema"
    } else {
        "property"
    };
    let base = olobase_core::validate::suggest_key(&doc.labels).unwrap_or_else(|| fallback.into());
    let taken: Vec<(String,)> = sqlx::query_as(&format!(
        "SELECT key FROM {table} WHERE key = $1 OR left(key, length($1) + 1) = $1 || '_'"
    ))
    .bind(&base)
    .fetch_all(&mut **tx)
    .await?;
    let taken: HashSet<String> = taken.into_iter().map(|(k,)| k).collect();
    let key = std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base}_{n}")))
        .find(|k| !taken.contains(k))
        .expect("an unbounded sequence has a free key");
    doc.key = Some(key);
    Ok(())
}

pub async fn create_entity(
    pool: &PgPool,
    catalog: &Catalog,
    vconfig: &ValidationConfig,
    input: WriteInput<'_>,
) -> Result<(Entity, Vec<ValidationError>), ApiError> {
    check_comment(&input.comment)?;
    let mut tx = pool.begin().await?;

    let mut doc = input.doc;
    fill_key(&mut tx, &mut doc, None).await?;
    let mut errors = validation_errors(
        &mut tx,
        catalog,
        vconfig,
        &doc,
        HashMap::new(),
        input.new_properties,
    )
    .await?;
    errors.extend(term_uniqueness(&mut tx, &doc, None).await?);
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }
    let warnings = schema_warnings(&mut tx, catalog, &doc, None, input.new_properties).await?;

    let (seq, prefix) = id_sequence(doc.kind);
    let (n,): (i64,) = sqlx::query_as(&format!("SELECT nextval('{seq}')"))
        .fetch_one(&mut *tx)
        .await?;
    let id: EntityId = format!("{prefix}{n}")
        .parse()
        .expect("sequence values are positive");

    assign_statement_ids(&mut doc);
    let mut written = create_properties(&mut tx, input.new_properties, input.actor, id).await?;
    insert_entity(&mut tx, id, &doc).await?;
    write_derived(
        &mut tx,
        id,
        1,
        &doc,
        input.actor,
        input.comment.as_deref(),
        false,
    )
    .await?;
    written.push((id, 1));
    append_outbox(&mut tx, &written).await?;
    tx.commit().await.map_err(map_constraint)?;
    Ok((Entity { id, rev: 1, doc }, warnings))
}

pub async fn update_entity(
    pool: &PgPool,
    catalog: &Catalog,
    vconfig: &ValidationConfig,
    id: EntityId,
    base_rev: Option<u64>,
    input: WriteInput<'_>,
) -> Result<(Entity, Vec<ValidationError>), ApiError> {
    check_comment(&input.comment)?;
    let base_rev = base_rev.ok_or_else(|| {
        ApiError::violation(
            "base_rev",
            "missing_field",
            "`base_rev` is required for updates",
        )
    })?;
    let mut tx = pool.begin().await?;
    let stored = lock_entity(&mut tx, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(id.to_string()))?;

    let mut ours = input.doc;
    if stored.rev != base_rev {
        // Based on an older revision: merge with what changed since.
        let base = revision_doc(&mut tx, id, base_rev).await?.ok_or_else(|| {
            ApiError::violation(
                "base_rev",
                "unknown_revision",
                format!("{id} has no revision {base_rev}"),
            )
        })?;
        ours = olobase_core::merge(&base, &stored.doc, &ours).map_err(|c| {
            ApiError::MergeConflict {
                current_rev: stored.rev,
                conflicts: c.conflicts,
                merged: c.merged,
            }
        })?;
    }
    let input = WriteInput { doc: ours, ..input };
    let mut immutable = Vec::new();
    if input.doc.kind != stored.doc.kind {
        immutable.push(immutable_error(
            "kind",
            "the kind of an entity cannot change",
        ));
    }
    if input.doc.datatype != stored.doc.datatype {
        immutable.push(immutable_error(
            "datatype",
            "the datatype of a property cannot change",
        ));
    }
    if !immutable.is_empty() {
        return Err(ApiError::Validation(immutable));
    }

    let mut doc = input.doc;
    fill_key(&mut tx, &mut doc, Some(&stored.doc)).await?;
    let mut errors = validation_errors(
        &mut tx,
        catalog,
        vconfig,
        &doc,
        statement_index(&stored.doc),
        input.new_properties,
    )
    .await?;
    errors.extend(term_uniqueness(&mut tx, &doc, Some(id)).await?);
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }

    assign_statement_ids(&mut doc);
    let warnings = schema_warnings(&mut tx, catalog, &doc, Some(id), input.new_properties).await?;
    if doc == stored.doc {
        // Null edit: nothing changed, no new revision.
        tx.rollback().await?;
        return Ok((stored, warnings));
    }
    let mut written = create_properties(&mut tx, input.new_properties, input.actor, id).await?;
    let rev = stored.rev + 1;
    let doc_json = serde_json::to_value(&doc)?;
    sqlx::query("UPDATE entity SET rev = $2, doc = $3, updated_at = now() WHERE id = $1")
        .bind(id.to_string())
        .bind(rev as i64)
        .bind(&doc_json)
        .execute(&mut *tx)
        .await?;
    write_derived(
        &mut tx,
        id,
        rev,
        &doc,
        input.actor,
        input.comment.as_deref(),
        true,
    )
    .await?;
    written.push((id, rev));
    append_outbox(&mut tx, &written).await?;
    tx.commit().await.map_err(map_constraint)?;
    Ok((Entity { id, rev, doc }, warnings))
}

/// Deletes an entity: a deletion revision, no physical delete (API reference:
/// entities/delete). Refused while other entities link to
/// it. The document stays in the row for [`restore_entity`]; terms, external
/// ids and the entity's own links are removed, so its labels can be reused.
/// IDs and keys are never reused.
pub async fn delete_entity(
    pool: &PgPool,
    id: EntityId,
    base_rev: Option<u64>,
    comment: Option<String>,
    actor: &Actor,
) -> Result<u64, ApiError> {
    check_comment(&comment)?;
    let base_rev = require_base_rev(base_rev)?;
    let mut tx = pool.begin().await?;
    // `FOR UPDATE` waits for writes that are about to link to this entity
    // (they hold `FOR KEY SHARE`), so their links are seen below.
    let (stored, deleted) = lock_row(&mut tx, id, "FOR UPDATE")
        .await?
        .ok_or_else(|| ApiError::NotFound(id.to_string()))?;
    if deleted {
        return Err(gone(&mut *tx, id, stored.rev as i64).await);
    }
    if stored.rev != base_rev {
        return Err(ApiError::EditConflict {
            base_rev,
            current_rev: stored.rev,
        });
    }
    let linked: Vec<(String,)> = sqlx::query_as(
        "SELECT from_id FROM entity_link WHERE to_id = $1 AND from_id <> $1 ORDER BY from_id",
    )
    .bind(id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    if !linked.is_empty() {
        return Err(ApiError::EntityInUse {
            id: id.to_string(),
            linked_from: linked.into_iter().map(|(i,)| i).collect(),
        });
    }

    let id_str = id.to_string();
    let rev = stored.rev + 1;
    sqlx::query("UPDATE entity SET rev = $2, deleted = true, updated_at = now() WHERE id = $1")
        .bind(&id_str)
        .bind(rev as i64)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO revision (entity_id, rev, doc, author, author_name, comment, deleted)
         SELECT id, rev, doc, $2, $3, $4, true FROM entity WHERE id = $1",
    )
    .bind(&id_str)
    .bind(&actor.id)
    .bind(&actor.name)
    .bind(comment.as_deref())
    .execute(&mut *tx)
    .await?;
    for (table, column) in [
        ("term", "entity_id"),
        ("external_id", "entity_id"),
        ("search_value", "entity_id"),
        ("entity_link", "from_id"),
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE {column} = $1"))
            .bind(&id_str)
            .execute(&mut *tx)
            .await?;
    }
    append_outbox(&mut tx, &[(id, rev)]).await?;
    tx.commit().await?;
    Ok(rev)
}

/// Brings a deleted entity back with its document from before the deletion,
/// as a new revision. Validated like any write: what it links to must still
/// exist, its labels and key must still be free.
pub async fn restore_entity(
    pool: &PgPool,
    catalog: &Catalog,
    vconfig: &ValidationConfig,
    id: EntityId,
    base_rev: Option<u64>,
    comment: Option<String>,
    actor: &Actor,
) -> Result<(Entity, Vec<ValidationError>), ApiError> {
    check_comment(&comment)?;
    let base_rev = require_base_rev(base_rev)?;
    let mut tx = pool.begin().await?;
    let (stored, deleted) = lock_row(&mut tx, id, "FOR UPDATE")
        .await?
        .ok_or_else(|| ApiError::NotFound(id.to_string()))?;
    if !deleted {
        return Err(ApiError::NotDeleted(id.to_string()));
    }
    if stored.rev != base_rev {
        return Err(ApiError::EditConflict {
            base_rev,
            current_rev: stored.rev,
        });
    }
    let doc = stored.doc;
    let lang: LangTag = "en".parse().expect("valid language tag");
    let none = NewProperties {
        list: &[],
        lang: &lang,
    };
    // The content was valid when it was written and comes back as it was:
    // rules on the document's own shape (perhaps added since) do not block a
    // restore. What must still hold is the world around it: link targets
    // exist, labels and keys are still unique.
    let structural = olobase_core::validate::check_structure(&doc, vconfig);
    let mut errors =
        validation_errors(&mut tx, catalog, vconfig, &doc, statement_index(&doc), none).await?;
    errors.retain(|e| !structural.contains(e));
    errors.extend(term_uniqueness(&mut tx, &doc, Some(id)).await?);
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }
    let warnings = schema_warnings(&mut tx, catalog, &doc, Some(id), none).await?;

    let rev = stored.rev + 1;
    sqlx::query("UPDATE entity SET rev = $2, deleted = false, updated_at = now() WHERE id = $1")
        .bind(id.to_string())
        .bind(rev as i64)
        .execute(&mut *tx)
        .await?;
    write_derived(&mut tx, id, rev, &doc, actor, comment.as_deref(), true).await?;
    append_outbox(&mut tx, &[(id, rev)]).await?;
    tx.commit().await.map_err(map_constraint)?;
    Ok((Entity { id, rev, doc }, warnings))
}

/// Brings an entity back to the content it had at `to_rev`, as a new
/// revision; the history stays as it is. Like a restore, rules on the
/// document's own shape do not block it (that content was valid when it was
/// written), but link targets must exist and labels and keys must be unique.
/// Reverting to the current content writes nothing.
#[allow(clippy::too_many_arguments)]
pub async fn revert_entity(
    pool: &PgPool,
    catalog: &Catalog,
    vconfig: &ValidationConfig,
    id: EntityId,
    to_rev: u64,
    base_rev: Option<u64>,
    comment: Option<String>,
    actor: &Actor,
) -> Result<(Entity, Vec<ValidationError>), ApiError> {
    check_comment(&comment)?;
    let base_rev = require_base_rev(base_rev)?;
    let mut tx = pool.begin().await?;
    let stored = lock_entity(&mut tx, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(id.to_string()))?;
    if stored.rev != base_rev {
        return Err(ApiError::EditConflict {
            base_rev,
            current_rev: stored.rev,
        });
    }
    let doc = revision_doc(&mut tx, id, to_rev)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("{id} revision {to_rev}")))?;

    let lang: LangTag = "en".parse().expect("valid language tag");
    let none = NewProperties {
        list: &[],
        lang: &lang,
    };
    // Statements of the old revision keep their IDs: they belong to this
    // entity's history even if they were removed since.
    let mut known = statement_index(&stored.doc);
    known.extend(statement_index(&doc));
    let structural = olobase_core::validate::check_structure(&doc, vconfig);
    let mut errors = validation_errors(&mut tx, catalog, vconfig, &doc, known, none).await?;
    errors.retain(|e| !structural.contains(e));
    errors.extend(term_uniqueness(&mut tx, &doc, Some(id)).await?);
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }
    let warnings = schema_warnings(&mut tx, catalog, &doc, Some(id), none).await?;
    if doc == stored.doc {
        tx.rollback().await?;
        return Ok((stored, warnings));
    }

    let rev = stored.rev + 1;
    let comment = comment.unwrap_or_else(|| format!("Revert to revision {to_rev}"));
    let doc_json = serde_json::to_value(&doc)?;
    sqlx::query("UPDATE entity SET rev = $2, doc = $3, updated_at = now() WHERE id = $1")
        .bind(id.to_string())
        .bind(rev as i64)
        .bind(&doc_json)
        .execute(&mut *tx)
        .await?;
    write_derived(&mut tx, id, rev, &doc, actor, Some(&comment), true).await?;
    append_outbox(&mut tx, &[(id, rev)]).await?;
    tx.commit().await.map_err(map_constraint)?;
    Ok((Entity { id, rev, doc }, warnings))
}

/// The document of an earlier revision.
async fn revision_doc(
    tx: &mut Transaction<'_, Postgres>,
    id: EntityId,
    rev: u64,
) -> Result<Option<EntityDoc>, ApiError> {
    let row: Option<(serde_json::Value,)> =
        sqlx::query_as("SELECT doc FROM revision WHERE entity_id = $1 AND rev = $2")
            .bind(id.to_string())
            .bind(rev as i64)
            .fetch_optional(&mut **tx)
            .await?;
    row.map(|(doc,)| Ok(to_entity(id, rev as i64, doc)?.doc))
        .transpose()
}

fn require_base_rev(base_rev: Option<u64>) -> Result<u64, ApiError> {
    base_rev
        .ok_or_else(|| ApiError::violation("base_rev", "missing_field", "`base_rev` is required"))
}

/// Locks an entity for an update; [`ApiError::Gone`] if it is deleted.
///
/// `FOR NO KEY UPDATE` does not conflict with the `FOR KEY SHARE` locks that
/// writes take on the entities they link to (see [`validation_errors`]), so
/// two entities that link to each other can be updated at the same time.
/// Deletion takes `FOR UPDATE`, which does conflict.
async fn lock_entity(
    tx: &mut Transaction<'_, Postgres>,
    id: EntityId,
) -> Result<Option<Entity>, ApiError> {
    match lock_row(tx, id, "FOR NO KEY UPDATE").await? {
        None => Ok(None),
        Some((entity, false)) => Ok(Some(entity)),
        Some((entity, true)) => Err(gone(&mut **tx, id, entity.rev as i64).await),
    }
}

/// The entity row, locked, and whether it is deleted.
async fn lock_row(
    tx: &mut Transaction<'_, Postgres>,
    id: EntityId,
    lock: &str,
) -> Result<Option<(Entity, bool)>, ApiError> {
    let row: Option<(i64, serde_json::Value, bool)> = sqlx::query_as(&format!(
        "SELECT rev, doc, deleted FROM entity WHERE id = $1 {lock}"
    ))
    .bind(id.to_string())
    .fetch_optional(&mut **tx)
    .await?;
    row.map(|(rev, doc, deleted)| Ok((to_entity(id, rev, doc)?, deleted)))
        .transpose()
}

/// "Collect, fetch, validate": one query for every referenced id, property
/// datatypes from the cache (falling back to the query result, in case this
/// copy has not seen a just-created property yet).
///
/// Deleted entities do not count as existing. The referenced rows are locked
/// `FOR KEY SHARE` until commit, so that they cannot be deleted between this
/// check and the commit of the new links (deletion waits, then sees them).
async fn validation_errors(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    vconfig: &ValidationConfig,
    doc: &EntityDoc,
    stored_statements: HashMap<StatementId, PropertyId>,
    new: NewProperties<'_>,
) -> Result<Vec<ValidationError>, ApiError> {
    let refs = referenced_ids(doc);
    let ids: Vec<String> = refs.all().iter().map(ToString::to_string).collect();
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, datatype FROM entity WHERE id = ANY($1) AND NOT deleted FOR KEY SHARE",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut resolved = Resolved {
        stored_statements,
        type_property: type_property(tx, catalog, new).await?,
        ..Default::default()
    };
    let cache = catalog.snapshot();
    for (id, datatype) in rows {
        let Ok(id) = id.parse::<EntityId>() else {
            continue;
        };
        if let EntityId::Property(p) = id {
            let dt = cache.get(&p).map(|i| i.datatype).or_else(|| {
                datatype.and_then(|d| serde_json::from_value(serde_json::Value::String(d)).ok())
            });
            if let Some(dt) = dt {
                resolved.properties.insert(p, dt);
            }
        }
        resolved.entities.insert(id);
    }
    // Properties this write creates count as existing.
    for p in new.list {
        resolved.properties.insert(p.id, p.datatype);
        resolved.entities.insert(p.id.into());
    }
    let mut errors = validate(doc, vconfig, &resolved).err().unwrap_or_default();
    errors.extend(new_property_errors(tx, doc, new).await?);
    Ok(errors)
}

/// The type property (`OLOBASE_TYPE_PROPERTY`): from the cache, from the
/// properties this write creates, or from the database (a property created
/// on another server may not be in this cache yet).
pub(crate) async fn type_property(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    new: NewProperties<'_>,
) -> Result<Option<PropertyId>, ApiError> {
    property_named(tx, catalog, catalog.type_key(), new).await
}

/// The subtype property (`OLOBASE_SUBTYPE_PROPERTY`), found the same way.
pub(crate) async fn subtype_property(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    new: NewProperties<'_>,
) -> Result<Option<PropertyId>, ApiError> {
    property_named(tx, catalog, catalog.subtype_key(), new).await
}

async fn property_named(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    key: &str,
    new: NewProperties<'_>,
) -> Result<Option<PropertyId>, ApiError> {
    if let Some(id) = catalog.resolve_key(key) {
        return Ok(Some(id));
    }
    if let Some(p) = new.list.iter().find(|p| p.key == key) {
        return Ok(Some(p.id));
    }
    let row: Option<(String,)> =
        sqlx::query_as("SELECT property_id FROM property_key WHERE key = $1")
            .bind(key)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(row.and_then(|(id,)| id.parse().ok()))
}

/// Schema warnings for an item (never block the write).
async fn schema_warnings(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    doc: &EntityDoc,
    self_id: Option<EntityId>,
    new: NewProperties<'_>,
) -> Result<Vec<ValidationError>, ApiError> {
    if doc.kind != EntityKind::Item {
        return Ok(Vec::new());
    }
    let Some(type_property) = type_property(tx, catalog, new).await? else {
        return Ok(Vec::new());
    };
    let docs = [(self_id, doc)];
    let schemas = catalog.schemas();
    let mut types = Types::new(type_property, &schemas);
    if types.with_subtypes {
        types.subtype_property = subtype_property(tx, catalog, new).await?;
        types.written(&docs);
    }
    let warnings = all_schema_warnings(tx, &schemas, &mut types, &docs).await?;
    Ok(warnings.into_iter().map(|(_, w)| w).collect())
}

/// What schema checks need to know about types.
pub(crate) struct Types {
    pub type_property: PropertyId,
    pub subtype_property: Option<PropertyId>,
    /// Whether a schema looks at subtypes at all.
    pub with_subtypes: bool,
    supertypes: schema::Supertypes,
}

impl Types {
    pub fn new(type_property: PropertyId, schemas: &[Entity]) -> Self {
        Self {
            type_property,
            subtype_property: None,
            with_subtypes: schemas.iter().any(|s| s.doc.include_subtypes),
            supertypes: Default::default(),
        }
    }

    /// Types among documents that are being written count as they are now.
    pub fn written(&mut self, docs: &[(Option<EntityId>, &EntityDoc)]) {
        let Some(p) = self.subtype_property else {
            return;
        };
        for (id, doc) in docs {
            if let Some(EntityId::Item(id)) = id {
                self.supertypes.set(*id, schema::types_of(doc, p));
            }
        }
    }

    /// Whether one of `schemas` applies, once [`all_schema_warnings`] has
    /// looked up what it needs.
    pub fn applies(&self, doc: &EntityDoc, schemas: &[Entity]) -> bool {
        !schema::applicable(doc, self.type_property, schemas, &self.supertypes).is_empty()
    }

    /// Fetches the supertypes of `types`, all the way up, where not known.
    async fn load(
        &mut self,
        conn: &mut PgConnection,
        types: BTreeSet<ItemId>,
    ) -> Result<(), ApiError> {
        if let (true, Some(p)) = (self.with_subtypes, self.subtype_property) {
            load_supertypes(conn, p, &mut self.supertypes, types).await?;
        }
        Ok(())
    }
}

/// A list of statements as stored (`doc->'statements'->'P1'`): the items it
/// names, like [`schema::types_of`].
fn items_of(property: PropertyId, statements: Option<serde_json::Value>) -> BTreeSet<ItemId> {
    let mut doc = EntityDoc::empty(EntityKind::Item);
    if let Some(list) = statements.and_then(|s| serde_json::from_value::<Vec<Statement>>(s).ok()) {
        doc.statements.insert(property, list);
    }
    schema::types_of(&doc, property)
}

/// What each of `types` is a subtype of, directly or not. Types without any
/// are left out.
pub(crate) async fn supertypes_of(
    pool: &PgPool,
    subtype_property: PropertyId,
    types: BTreeSet<ItemId>,
) -> Result<BTreeMap<ItemId, BTreeSet<ItemId>>, ApiError> {
    let mut known = schema::Supertypes::default();
    let mut conn = pool.acquire().await?;
    load_supertypes(&mut conn, subtype_property, &mut known, types.clone()).await?;
    Ok(types
        .into_iter()
        .filter_map(|t| {
            let mut up = known.with_supertypes(&[t].into());
            up.remove(&t);
            (!up.is_empty()).then_some((t, up))
        })
        .collect())
}

/// Adds the supertypes of `types` to `known`, and theirs, up to the top.
pub(crate) async fn load_supertypes(
    conn: &mut PgConnection,
    subtype_property: PropertyId,
    known: &mut schema::Supertypes,
    types: BTreeSet<ItemId>,
) -> Result<(), ApiError> {
    // More than one round only if a type that is being written leads on.
    let mut start = types;
    loop {
        let missing: Vec<String> = known
            .with_supertypes(&start)
            .into_iter()
            .filter(|t| !known.knows(*t))
            .map(|t| t.to_string())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let rows: Vec<(String, Option<serde_json::Value>)> = sqlx::query_as(
            "WITH RECURSIVE up(id) AS (
               SELECT unnest($1::text[])
               UNION
               SELECT s->'value'->>'value'
                 FROM up
                 JOIN entity e ON e.id = up.id AND NOT e.deleted
                CROSS JOIN LATERAL jsonb_array_elements(coalesce(e.doc->'statements'->$2, '[]')) s
                WHERE s->>'rank' IS DISTINCT FROM 'deprecated' AND s->'value'->>'type' = 'item'
             )
             SELECT up.id, e.doc->'statements'->$2
               FROM up LEFT JOIN entity e ON e.id = up.id AND NOT e.deleted",
        )
        .bind(&missing)
        .bind(subtype_property.to_string())
        .fetch_all(&mut *conn)
        .await?;
        for (id, statements) in rows {
            if let Ok(id) = id.parse::<ItemId>()
                && !known.knows(id)
            {
                known.set(id, items_of(subtype_property, statements));
            }
        }
        start.extend(missing.iter().filter_map(|t| t.parse::<ItemId>().ok()));
    }
}

/// `types` and all their subtypes, however far down.
pub async fn with_subtypes(
    pool: &PgPool,
    subtype_property: PropertyId,
    types: &[String],
) -> Result<Vec<String>, ApiError> {
    // The index `entity_item_property` finds the types that have supertypes.
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE edge AS MATERIALIZED (
           SELECT e.id, s->'value'->>'value' AS up
             FROM entity e
            CROSS JOIN LATERAL jsonb_array_elements(e.doc->'statements'->$2) s
            WHERE e.kind = 'item' AND NOT e.deleted
              AND jsonb_path_query_array(e.doc, '$.statements.keyvalue().key') ? $2
              AND s->>'rank' IS DISTINCT FROM 'deprecated' AND s->'value'->>'type' = 'item'
         ),
         down(id) AS (
           SELECT unnest($1::text[])
           UNION
           SELECT edge.id FROM down JOIN edge ON edge.up = down.id
         )
         SELECT id FROM down",
    )
    .bind(types)
    .bind(subtype_property.to_string())
    .fetch_all(pool)
    .await?)
}

/// Schema warnings for the items among `docs`, each with the index of its
/// document: the schemas whose types an item has, checked with the types of
/// the items its `target` fields link to (one query; items in `docs` count
/// as they are written now).
pub(crate) async fn all_schema_warnings(
    conn: &mut PgConnection,
    schemas: &[Entity],
    types: &mut Types,
    docs: &[(Option<EntityId>, &EntityDoc)],
) -> Result<Vec<(usize, ValidationError)>, ApiError> {
    let type_property = types.type_property;
    if types.with_subtypes {
        let all = docs
            .iter()
            .filter(|(_, d)| d.kind == EntityKind::Item)
            .flat_map(|(_, d)| schema::types_of(d, type_property))
            .collect();
        types.load(conn, all).await?;
    }
    let applicable: Vec<(usize, &EntityDoc, Vec<&Entity>)> = docs
        .iter()
        .enumerate()
        .filter(|(_, (_, d))| d.kind == EntityKind::Item)
        .map(|(n, (_, d))| {
            let found = schema::applicable(d, type_property, schemas, &types.supertypes);
            (n, *d, found)
        })
        .filter(|(.., s)| !s.is_empty())
        .collect();
    let targets: BTreeSet<ItemId> = applicable
        .iter()
        .flat_map(|(_, d, s)| schema::target_items(d, s))
        .collect();
    let mut target_types: HashMap<ItemId, BTreeSet<ItemId>> = HashMap::new();
    if !targets.is_empty() {
        let ids: Vec<String> = targets.iter().map(ToString::to_string).collect();
        let rows: Vec<(String, Option<serde_json::Value>)> = sqlx::query_as(
            "SELECT id, doc->'statements'->$2 FROM entity WHERE id = ANY($1) AND NOT deleted",
        )
        .bind(&ids)
        .bind(type_property.to_string())
        .fetch_all(&mut *conn)
        .await?;
        for (id, statements) in rows {
            if let Ok(id) = id.parse::<ItemId>() {
                target_types.insert(id, items_of(type_property, statements));
            }
        }
        for (id, doc) in docs {
            if let Some(EntityId::Item(me)) = id
                && targets.contains(me)
            {
                target_types.insert(*me, schema::types_of(doc, type_property));
            }
        }
        let all = target_types.values().flatten().copied().collect();
        types.load(conn, all).await?;
    }
    let types = &*types;
    Ok(applicable
        .into_iter()
        .flat_map(|(n, doc, schemas)| {
            schema::warnings(doc, &schemas, &target_types, &types.supertypes)
                .into_iter()
                .map(move |w| (n, w))
        })
        .collect())
}

/// The label made from a new key must be free, like any property label: in the
/// database, among the other new properties, and in `doc` itself.
async fn new_property_errors(
    tx: &mut Transaction<'_, Postgres>,
    doc: &EntityDoc,
    new: NewProperties<'_>,
) -> Result<Vec<ValidationError>, ApiError> {
    if new.list.is_empty() {
        return Ok(Vec::new());
    }
    let norms: Vec<String> = new
        .list
        .iter()
        .map(|p| normalize(&key_label(&p.key), new.lang))
        .collect();
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT t.norm, t.entity_id, e.doc->>'key' FROM term t
         JOIN entity e ON e.id = t.entity_id
         WHERE t.kind = 'label' AND t.entity_kind = 'property' AND t.lang = $1 AND t.norm = ANY($2)",
    )
    .bind(new.lang.to_string())
    .bind(&norms)
    .fetch_all(&mut **tx)
    .await?;
    // A concurrent write created one of these keys after this one planned:
    // start over, so the key resolves to the property that now exists.
    if let Some((_, _, Some(key))) = rows.iter().find(|(_, _, k)| {
        k.as_deref()
            .is_some_and(|k| new.list.iter().any(|p| p.key == k))
    }) {
        return Err(ApiError::KeyConflict(key.clone()));
    }
    let owners: HashMap<String, String> = rows.into_iter().map(|(n, id, _)| (n, id)).collect();
    let own_label = (doc.kind == EntityKind::Property)
        .then(|| doc.labels.get(new.lang).map(|l| normalize(l, new.lang)))
        .flatten();

    let mut errors = Vec::new();
    let mut seen: HashMap<&str, &str> = HashMap::new();
    for (p, norm) in new.list.iter().zip(&norms) {
        let label = key_label(&p.key);
        if let Some(other) = owners.get(norm) {
            errors.push(uniqueness_error(
                p.path.clone(),
                "property_label_not_unique",
                format!(
                    "cannot create property `{}`: {other} already has the label \"{label}\"",
                    p.key
                ),
                other.clone(),
            ));
        } else if doc.key.as_deref() == Some(&p.key) || own_label.as_ref() == Some(norm) {
            errors.push(ValidationError {
                path: p.path.clone(),
                statement_id: None,
                code: "property_not_found",
                message: format!(
                    "`{}` is the property being written; it can be used once it exists",
                    p.key
                ),
                params: Default::default(),
            });
        } else if let Some(first) = seen.insert(norm, &p.key) {
            errors.push(ValidationError {
                path: p.path.clone(),
                statement_id: None,
                code: "property_label_not_unique",
                message: format!("the new keys `{first}` and `{}` are too similar", p.key),
                params: Default::default(),
            });
        }
    }
    Ok(errors)
}

/// Creates the planned properties, each with its own first revision. Returns
/// their outbox entries.
async fn create_properties(
    tx: &mut Transaction<'_, Postgres>,
    new: NewProperties<'_>,
    actor: &Actor,
    used_by: EntityId,
) -> Result<Vec<(EntityId, u64)>, ApiError> {
    let comment = format!("created automatically for {used_by}");
    let mut written = Vec::with_capacity(new.list.len());
    for p in new.list {
        let id = EntityId::from(p.id);
        let doc = new.doc(p);
        insert_entity(tx, id, &doc).await?;
        write_derived(tx, id, 1, &doc, actor, Some(&comment), false)
            .await
            .map_err(|e| match e {
                // Another write created the key after this one looked it up.
                ApiError::Validation(v) if v.iter().any(|v| v.code == "key_not_unique") => {
                    ApiError::KeyConflict(p.key.clone())
                }
                other => other,
            })?;
        written.push((id, 1));
    }
    Ok(written)
}

/// Inserts the `entity` row of a new entity.
async fn insert_entity(
    tx: &mut Transaction<'_, Postgres>,
    id: EntityId,
    doc: &EntityDoc,
) -> Result<(), ApiError> {
    insert_entities(tx, &[(id, doc)]).await
}

/// Inserts the `entity` rows of new entities.
pub(crate) async fn insert_entities(
    tx: &mut Transaction<'_, Postgres>,
    entities: &[(EntityId, &EntityDoc)],
) -> Result<(), ApiError> {
    let ids: Vec<String> = entities.iter().map(|(id, _)| id.to_string()).collect();
    let kinds: Vec<&str> = entities.iter().map(|(_, d)| kind_str(d.kind)).collect();
    let datatypes: Vec<Option<String>> = entities
        .iter()
        .map(|(_, d)| d.datatype.map(datatype_str))
        .collect();
    let docs = entities
        .iter()
        .map(|(_, d)| serde_json::to_value(d))
        .collect::<Result<Vec<_>, _>>()?;
    sqlx::query(
        "INSERT INTO entity (id, kind, datatype, rev, doc)
         SELECT id, kind, datatype, 1, doc
         FROM UNNEST($1::text[], $2::text[], $3::text[], $4::jsonb[]) AS x(id, kind, datatype, doc)",
    )
    .bind(&ids)
    .bind(&kinds)
    .bind(&datatypes)
    .bind(&docs)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// [`all_term_uniqueness`] for one document.
async fn term_uniqueness(
    tx: &mut Transaction<'_, Postgres>,
    doc: &EntityDoc,
    self_id: Option<EntityId>,
) -> Result<Vec<ValidationError>, ApiError> {
    let errors = all_term_uniqueness(tx, &[(self_id, doc)], |_| "this entity".into()).await?;
    Ok(errors.into_iter().map(|(_, e)| e).collect())
}

/// Term rules that need the database: property labels are unique per
/// language; an item's label + description pair is unique per language; a
/// key names one property (or schema) for good. Several documents of one
/// write are checked against the database and against each other: what the
/// database holds for them is replaced by the write, so it does not count.
/// Each error comes with the index of its document; `place` says where in
/// the write a document is.
pub(crate) async fn all_term_uniqueness(
    tx: &mut Transaction<'_, Postgres>,
    docs: &[(Option<EntityId>, &EntityDoc)],
    place: impl Fn(usize) -> String,
) -> Result<Vec<(usize, ValidationError)>, ApiError> {
    let ids: Vec<String> = docs
        .iter()
        .map(|(id, _)| id.map(|i| i.to_string()).unwrap_or_default())
        .collect();
    let own: HashSet<&str> = ids.iter().map(String::as_str).collect();
    // Another document of the same write, for messages and `params`.
    let name = |n: usize| match docs[n].0 {
        Some(id) => format!("{id} ({})", place(n)),
        None => place(n),
    };
    let entity = |n: usize| match docs[n].0 {
        Some(id) => id.to_string(),
        None => place(n),
    };
    let mut errors = Vec::new();

    // Property labels.
    let (mut at, mut langs, mut norms) = (Vec::new(), Vec::new(), Vec::new());
    for (n, (_, doc)) in docs.iter().enumerate() {
        if doc.kind == EntityKind::Property {
            for (l, v) in &doc.labels {
                at.push(n);
                langs.push(l.to_string());
                norms.push(normalize(v, l));
            }
        }
    }
    if !at.is_empty() {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT x.n, t.entity_id
             FROM UNNEST($1::text[], $2::text[]) WITH ORDINALITY AS x(lang, norm, n)
             JOIN term t ON t.lang = x.lang AND t.norm = x.norm
             WHERE t.kind = 'label' AND t.entity_kind = 'property' ORDER BY x.n",
        )
        .bind(&langs)
        .bind(&norms)
        .fetch_all(&mut **tx)
        .await?;
        for (x, other) in rows {
            let x = x as usize - 1;
            if own.contains(other.as_str()) {
                continue;
            }
            errors.push((
                at[x],
                uniqueness_error(
                    format!("labels.{}", langs[x]),
                    "property_label_not_unique",
                    format!("property {other} already has this label"),
                    other,
                ),
            ));
        }
        let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
        for (x, n) in at.iter().enumerate() {
            if let Some(first) = seen.insert((&langs[x], &norms[x]), *n) {
                errors.push((
                    *n,
                    uniqueness_error(
                        format!("labels.{}", langs[x]),
                        "property_label_not_unique",
                        format!("{} has the same label", name(first)),
                        entity(first),
                    ),
                ));
            }
        }
    }

    // Label and description of items.
    let (mut at, mut langs, mut labels, mut descriptions) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (n, (_, doc)) in docs.iter().enumerate() {
        for (lang, label, description) in label_description_pairs(doc) {
            at.push(n);
            langs.push(lang.to_string());
            labels.push(label);
            descriptions.push(description);
        }
    }
    if !at.is_empty() {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT x.n, l.entity_id
             FROM UNNEST($1::text[], $2::text[], $3::text[]) WITH ORDINALITY AS x(lang, label, description, n)
             JOIN term l ON l.lang = x.lang AND l.norm = x.label
             JOIN term d ON d.entity_id = l.entity_id AND d.lang = l.lang AND d.kind = 'description'
               AND d.norm = x.description
             WHERE l.kind = 'label' AND l.entity_kind = 'item' ORDER BY x.n",
        )
        .bind(&langs)
        .bind(&labels)
        .bind(&descriptions)
        .fetch_all(&mut **tx)
        .await?;
        for (x, other) in rows {
            let x = x as usize - 1;
            if own.contains(other.as_str()) {
                continue;
            }
            errors.push((
                at[x],
                uniqueness_error(
                    format!("labels.{}", langs[x]),
                    "label_description_not_unique",
                    format!("item {other} already has this label and description"),
                    other,
                ),
            ));
        }
        let mut seen: HashMap<(&str, &str, &str), usize> = HashMap::new();
        for (x, n) in at.iter().enumerate() {
            let pair = (&*langs[x], &*labels[x], &*descriptions[x]);
            if let Some(first) = seen.insert(pair, *n) {
                errors.push((
                    *n,
                    uniqueness_error(
                        format!("labels.{}", langs[x]),
                        "label_description_not_unique",
                        format!("{} has the same label and description", name(first)),
                        entity(first),
                    ),
                ));
            }
        }
    }

    // A key, once given to a property or schema, names it for good (also
    // after a rename), so it is checked against every key ever used.
    for kind in [EntityKind::Property, EntityKind::Schema] {
        let Some((table, column)) = key_table(kind) else {
            continue;
        };
        let keys: Vec<(usize, &str)> = docs
            .iter()
            .enumerate()
            .filter(|(_, (_, d))| d.kind == kind)
            .filter_map(|(n, (_, d))| Some((n, d.key.as_deref()?)))
            .collect();
        if keys.is_empty() {
            continue;
        }
        let list: Vec<&str> = keys.iter().map(|(_, k)| *k).collect();
        let rows: Vec<(String, String)> = sqlx::query_as(&format!(
            "SELECT key, {column} FROM {table} WHERE key = ANY($1)"
        ))
        .bind(&list)
        .fetch_all(&mut **tx)
        .await?;
        let owners: HashMap<String, String> = rows.into_iter().collect();
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for (n, key) in keys {
            if let Some(other) = owners.get(key).filter(|o| **o != ids[n]) {
                errors.push((
                    n,
                    uniqueness_error(
                        "key".into(),
                        "key_not_unique",
                        format!("the key `{key}` belongs to {other}"),
                        other.clone(),
                    ),
                ));
            } else if let Some(first) = seen.insert(key, n) {
                errors.push((
                    n,
                    uniqueness_error(
                        "key".into(),
                        "key_not_unique",
                        format!("{} has the same key `{key}`", name(first)),
                        entity(first),
                    ),
                ));
            }
        }
    }
    Ok(errors)
}

/// An item's label and description in each language that has both,
/// normalized: a pair no other item may have.
pub(crate) fn label_description_pairs(
    doc: &EntityDoc,
) -> impl Iterator<Item = (&LangTag, String, String)> {
    let labels = (doc.kind == EntityKind::Item).then_some(&doc.labels);
    labels.into_iter().flatten().filter_map(|(lang, label)| {
        let description = doc.descriptions.get(lang)?;
        Some((lang, normalize(label, lang), normalize(description, lang)))
    })
}

/// A row of `term`, without the entity.
pub(crate) struct TermRow<'a> {
    pub lang: &'a LangTag,
    pub kind: &'static str,
    pub value: &'a str,
    pub norm: String,
    pub fold: String,
}

/// The `term` rows of a document.
pub(crate) fn term_rows(doc: &EntityDoc) -> impl Iterator<Item = TermRow<'_>> {
    let labels = doc.labels.iter().map(|(l, v)| (l, "label", v));
    let descriptions = doc.descriptions.iter().map(|(l, v)| (l, "description", v));
    let aliases = doc
        .aliases
        .iter()
        .flat_map(|(l, vs)| vs.iter().map(move |v| (l, "alias", v)));
    labels
        .chain(descriptions)
        .chain(aliases)
        .map(|(lang, kind, value)| {
            let norm = normalize(value, lang);
            TermRow {
                lang,
                kind,
                value,
                fold: fold_accents(&norm),
                norm,
            }
        })
}

/// The `external_id` rows of a document: the main values of its statements
/// that are not deprecated, each once.
pub(crate) fn external_ids(doc: &EntityDoc) -> BTreeSet<(PropertyId, &str)> {
    let mut rows = BTreeSet::new();
    for (property, statements) in &doc.statements {
        for s in statements.iter().filter(|s| s.rank != Rank::Deprecated) {
            if let Some(Value::ExternalId { value }) = s.value.value() {
                rows.insert((*property, value.as_str()));
            }
        }
    }
    rows
}

/// An entity whose row the transaction has just written.
pub(crate) struct WrittenEntity<'a> {
    pub id: EntityId,
    pub rev: u64,
    pub doc: &'a EntityDoc,
    pub comment: Option<&'a str>,
    /// Put before error paths (`entities[3].` in a batch).
    pub prefix: String,
}

/// [`write_all_derived`] for one entity.
async fn write_derived(
    tx: &mut Transaction<'_, Postgres>,
    id: EntityId,
    rev: u64,
    doc: &EntityDoc,
    actor: &Actor,
    comment: Option<&str>,
    replace: bool,
) -> Result<(), ApiError> {
    let written = WrittenEntity {
        id,
        rev,
        doc,
        comment,
        prefix: String::new(),
    };
    write_all_derived(tx, &[written], actor, replace).await
}

/// Adds the revisions and rebuilds the derived rows of entities whose rows
/// are already written; the number of queries does not depend on how many
/// there are. The caller finishes with [`append_outbox`].
pub(crate) async fn write_all_derived(
    tx: &mut Transaction<'_, Postgres>,
    entities: &[WrittenEntity<'_>],
    actor: &Actor,
    replace: bool,
) -> Result<(), ApiError> {
    let ids: Vec<String> = entities.iter().map(|e| e.id.to_string()).collect();
    let comments: Vec<Option<&str>> = entities.iter().map(|e| e.comment).collect();
    let revs: Vec<i64> = entities.iter().map(|e| e.rev as i64).collect();
    sqlx::query(
        "INSERT INTO revision (entity_id, rev, doc, author, author_name, comment)
         SELECT e.id, x.rev, e.doc, $4, $5, x.comment
         FROM UNNEST($1::text[], $2::bigint[], $3::text[]) AS x(id, rev, comment)
         JOIN entity e ON e.id = x.id",
    )
    .bind(&ids)
    .bind(&revs)
    .bind(&comments)
    .bind(&actor.id)
    .bind(&actor.name)
    .execute(&mut **tx)
    .await?;

    // Keys: added to the keys of the property or schema; former keys stay.
    // The check before validation covers the normal case; this one covers a
    // concurrent write that took the key in the meantime.
    for kind in [EntityKind::Property, EntityKind::Schema] {
        let Some((table, column)) = key_table(kind) else {
            continue;
        };
        let (mut keys, mut owners) = (Vec::new(), Vec::new());
        for (e, id) in entities
            .iter()
            .zip(&ids)
            .filter(|(e, _)| e.doc.kind == kind)
        {
            if let Some(key) = &e.doc.key {
                keys.push(key.as_str());
                owners.push(id.as_str());
            }
        }
        if keys.is_empty() {
            continue;
        }
        // In key order, so that concurrent writes cannot deadlock.
        sqlx::query(&format!(
            "INSERT INTO {table} (key, {column})
             SELECT * FROM UNNEST($1::text[], $2::text[]) AS x(key, id) ORDER BY key
             ON CONFLICT (key) DO NOTHING"
        ))
        .bind(&keys)
        .bind(&owners)
        .execute(&mut **tx)
        .await?;
        let rows: Vec<(String, String)> = sqlx::query_as(&format!(
            "SELECT key, {column} FROM {table} WHERE key = ANY($1)"
        ))
        .bind(&keys)
        .fetch_all(&mut **tx)
        .await?;
        let stored: HashMap<String, String> = rows.into_iter().collect();
        for (e, id) in entities
            .iter()
            .zip(&ids)
            .filter(|(e, _)| e.doc.kind == kind)
        {
            if let Some(key) = &e.doc.key
                && let Some(owner) = stored.get(key).filter(|o| *o != id)
            {
                return Err(ApiError::violation(
                    &format!("{}key", e.prefix),
                    "key_not_unique",
                    format!("the key `{key}` belongs to {owner}"),
                ));
            }
        }
    }

    if replace {
        for (table, column) in [
            ("term", "entity_id"),
            ("external_id", "entity_id"),
            ("search_value", "entity_id"),
            ("entity_link", "from_id"),
        ] {
            sqlx::query(&format!("DELETE FROM {table} WHERE {column} = ANY($1)"))
                .bind(&ids)
                .execute(&mut **tx)
                .await?;
        }
    }

    // term
    let (mut owners, mut owner_kinds) = (Vec::new(), Vec::new());
    let (mut langs, mut kinds, mut values) = (Vec::new(), Vec::new(), Vec::new());
    let (mut norms, mut folds) = (Vec::new(), Vec::new());
    for (e, id) in entities.iter().zip(&ids) {
        for t in term_rows(e.doc) {
            owners.push(id.as_str());
            owner_kinds.push(kind_str(e.doc.kind));
            langs.push(t.lang.to_string());
            kinds.push(t.kind);
            values.push(t.value);
            norms.push(t.norm);
            folds.push(t.fold);
        }
    }
    sqlx::query(
        "INSERT INTO term (entity_id, entity_kind, lang, kind, value, norm, fold)
         SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[])",
    )
    .bind(&owners)
    .bind(&owner_kinds)
    .bind(&langs)
    .bind(&kinds)
    .bind(&values)
    .bind(&norms)
    .bind(&folds)
    .execute(&mut **tx)
    .await
    .map_err(map_constraint)?;

    // entity_link: every referenced entity, property keys included.
    let (mut from, mut to) = (Vec::new(), Vec::new());
    for (e, id) in entities.iter().zip(&ids) {
        for target in referenced_ids(e.doc).all() {
            from.push(id.as_str());
            to.push(target.to_string());
        }
    }
    sqlx::query(
        "INSERT INTO entity_link (from_id, to_id) SELECT * FROM UNNEST($1::text[], $2::text[])",
    )
    .bind(&from)
    .bind(&to)
    .execute(&mut **tx)
    .await
    .map_err(map_constraint)?;

    let (mut owners, mut props, mut ext_values) = (Vec::new(), Vec::new(), Vec::new());
    for (e, id) in entities.iter().zip(&ids) {
        for (property, value) in external_ids(e.doc) {
            owners.push(id.as_str());
            props.push(property.to_string());
            ext_values.push(value);
        }
    }
    sqlx::query(
        "INSERT INTO external_id (entity_id, property, value)
         SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[])",
    )
    .bind(&owners)
    .bind(&props)
    .bind(&ext_values)
    .execute(&mut **tx)
    .await?;

    let docs = entities
        .iter()
        .zip(&ids)
        .map(|(e, id)| (id.as_str(), e.doc));
    insert_search_values(&mut **tx, docs).await?;
    Ok(())
}

/// `search_value` rows of entities (none deleted first).
async fn insert_search_values<'e, 'd>(
    db: impl sqlx::PgExecutor<'e>,
    docs: impl Iterator<Item = (&'d str, &'d EntityDoc)>,
) -> Result<(), sqlx::Error> {
    let (mut ids, mut props, mut langs) = (Vec::new(), Vec::new(), Vec::new());
    let (mut texts, mut norms, mut folds) = (Vec::new(), Vec::new(), Vec::new());
    for (id, doc) in docs {
        for v in olobase_core::search_values(doc) {
            ids.push(id);
            props.push(v.property.to_string());
            langs.push(v.lang.as_ref().map(ToString::to_string));
            texts.push(v.text.to_string());
            folds.push(fold_accents(&v.norm));
            norms.push(v.norm.to_string());
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO search_value (entity_id, property, lang, value, norm, fold)
         SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[])",
    )
    .bind(&ids)
    .bind(&props)
    .bind(&langs)
    .bind(&texts)
    .bind(&norms)
    .bind(&folds)
    .execute(db)
    .await?;
    Ok(())
}

/// Runs the one-off jobs migrations left in `pending_job`. Safe with several
/// servers starting at once (a job's row is locked until it is done).
pub async fn run_pending_jobs(pool: &PgPool) -> Result<(), sqlx::Error> {
    fill_search_values(pool).await?;
    fold_search_texts(pool).await
}

/// Job `search_fold`: `fold` of the texts written before the column existed.
/// The migration copied `norm`, which is right for ASCII texts.
async fn fold_search_texts(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let job: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM pending_job WHERE name = 'search_fold' FOR UPDATE SKIP LOCKED",
    )
    .fetch_optional(&mut *tx)
    .await?;
    if job.is_none() {
        return Ok(());
    }
    let mut changed = 0;
    for table in ["term", "search_value"] {
        // In table order (the text column must not be called `ctid`, or it
        // would be sorted as text and rows skipped). An updated row moves, but no longer has
        // `fold = norm`, so it is not read again.
        let mut after = "(0,0)".to_owned();
        loop {
            let rows: Vec<(String, String)> = sqlx::query_as(&format!(
                "SELECT ctid::text AS at, norm FROM {table}
                  WHERE ctid > $1::tid AND fold = norm AND octet_length(norm) > char_length(norm)
                  ORDER BY ctid LIMIT 10000"
            ))
            .bind(&after)
            .fetch_all(&mut *tx)
            .await?;
            let Some((last, _)) = rows.last() else {
                break;
            };
            after = last.clone();
            let (at, folds): (Vec<&str>, Vec<String>) = rows
                .iter()
                .map(|(at, norm)| (at.as_str(), norm, fold_accents(norm)))
                .filter(|(_, norm, fold)| *norm != fold)
                .map(|(at, _, fold)| (at, fold))
                .unzip();
            sqlx::query(&format!(
                "UPDATE {table} t SET fold = x.fold
                   FROM UNNEST($1::text[], $2::text[]) AS x(at, fold) WHERE t.ctid = x.at::tid"
            ))
            .bind(&at)
            .bind(&folds)
            .execute(&mut *tx)
            .await?;
            changed += at.len();
        }
    }
    sqlx::query("DELETE FROM pending_job WHERE name = 'search_fold'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(texts = changed, "accent-free search texts filled");
    Ok(())
}

/// Job `search_value`: fills the table for entities written before it
/// existed.
async fn fill_search_values(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let job: Option<(String,)> = sqlx::query_as(
        "SELECT name FROM pending_job WHERE name = 'search_value' FOR UPDATE SKIP LOCKED",
    )
    .fetch_optional(&mut *tx)
    .await?;
    if job.is_none() {
        return Ok(());
    }
    sqlx::query("DELETE FROM search_value")
        .execute(&mut *tx)
        .await?;
    let rows: Vec<(String, sqlx::types::Json<EntityDoc>)> =
        sqlx::query_as("SELECT id, doc FROM entity WHERE NOT deleted")
            .fetch_all(&mut *tx)
            .await?;
    for chunk in rows.chunks(1000) {
        let docs = chunk.iter().map(|(id, doc)| (id.as_str(), &doc.0));
        insert_search_values(&mut *tx, docs).await?;
    }
    sqlx::query("DELETE FROM pending_job WHERE name = 'search_value'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(entities = rows.len(), "search values filled");
    Ok(())
}

/// Outbox (rule 2) and notifications (delivered on commit) for every entity
/// the transaction wrote.
///
/// Must come last. The lock makes `seq` order equal commit order: it is held
/// from here to commit, so a smaller seq can never become visible after a
/// larger one (the sync worker would otherwise skip it for good). Waiting for
/// another row lock while holding it could deadlock with a writer that has
/// that row and waits here.
pub(crate) async fn append_outbox(
    tx: &mut Transaction<'_, Postgres>,
    written: &[(EntityId, u64)],
) -> Result<(), ApiError> {
    let ids: Vec<String> = written.iter().map(|(id, _)| id.to_string()).collect();
    let revs: Vec<i64> = written.iter().map(|(_, rev)| *rev as i64).collect();
    let cached = written.iter().any(|(id, _)| id.kind() != EntityKind::Item);
    lock_outbox(tx).await?;
    sqlx::query(
        "INSERT INTO change_log (entity_id, rev)
         SELECT id, rev FROM UNNEST($1::text[], $2::bigint[]) WITH ORDINALITY AS x(id, rev, n) ORDER BY n",
    )
    .bind(&ids)
    .bind(&revs)
    .execute(&mut **tx)
    .await?;
    announce(tx, cached).await?;
    Ok(())
}

/// The lock described at [`append_outbox`].
pub(crate) async fn lock_outbox(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(OUTBOX_LOCK)
        .execute(conn)
        .await?;
    Ok(())
}

/// Tells the workers, and the property caches if properties or schemas were
/// written (`cached`), when the transaction commits. One notification per
/// channel, however many entities: it only says that there is something new.
pub(crate) async fn announce(conn: &mut PgConnection, cached: bool) -> Result<(), sqlx::Error> {
    for channel in std::iter::once(crate::sync::CHANNEL).chain(cached.then_some(CHANNEL)) {
        sqlx::query("SELECT pg_notify($1, '')")
            .bind(channel)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn assign_statement_ids(doc: &mut EntityDoc) {
    for statements in doc.statements.values_mut() {
        for s in statements.iter_mut().filter(|s| s.id.is_none()) {
            s.id = Some(StatementId(Uuid::new_v4()));
        }
    }
}

pub(crate) fn statement_index(doc: &EntityDoc) -> HashMap<StatementId, PropertyId> {
    doc.statements
        .iter()
        .flat_map(|(p, ss)| ss.iter().filter_map(move |s| s.id.map(|id| (id, *p))))
        .collect()
}

pub(crate) fn check_comment(comment: &Option<String>) -> Result<(), ApiError> {
    match comment {
        Some(c) if c.chars().count() > MAX_COMMENT_LEN => Err(ApiError::violation(
            "comment",
            "text_too_long",
            format!("comment is longer than {MAX_COMMENT_LEN} characters"),
        )),
        Some(c) if c.contains('\0') => Err(ApiError::violation(
            "comment",
            "control_character",
            "comment must not contain the NUL character",
        )),
        _ => Ok(()),
    }
}

pub(crate) fn immutable_error(path: &str, message: &str) -> ValidationError {
    ValidationError {
        path: path.into(),
        statement_id: None,
        code: "immutable_field",
        message: message.into(),
        params: Default::default(),
    }
}

fn uniqueness_error(
    path: String,
    code: &'static str,
    message: String,
    other: String,
) -> ValidationError {
    ValidationError {
        path,
        statement_id: None,
        code,
        message,
        params: [("conflicting_entity", serde_json::Value::String(other))].into(),
    }
}

/// Constraint violations that can only happen in a race between validation and
/// commit (a target deleted, a label taken) become 422, not 500.
pub(crate) fn map_constraint(e: sqlx::Error) -> ApiError {
    if let sqlx::Error::Database(db) = &e {
        match db.constraint() {
            Some("entity_link_to_id_fkey") => {
                return ApiError::violation(
                    "statements",
                    "entity_not_found",
                    "a referenced entity no longer exists",
                );
            }
            Some("term_property_label_unique") => {
                return ApiError::violation(
                    "labels",
                    "property_label_not_unique",
                    "another property already has this label",
                );
            }
            _ => {}
        }
    }
    e.into()
}

/// The sequence that numbers entities of this kind, and their ID prefix.
pub(crate) fn id_sequence(kind: EntityKind) -> (&'static str, &'static str) {
    match kind {
        EntityKind::Item => ("item_id_seq", "E"),
        EntityKind::Property => ("property_id_seq", "P"),
        EntityKind::Schema => ("schema_id_seq", "S"),
    }
}

pub(crate) fn kind_str(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Item => "item",
        EntityKind::Property => "property",
        EntityKind::Schema => "schema",
    }
}

pub(crate) fn datatype_str(dt: Datatype) -> String {
    serde_json::to_value(dt)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Deletes every live entity of one kind in one transaction, each with its
/// own deletion revision and outbox row, so every one can be restored.
/// Refused with `entity_in_use` when entities of another kind still link to
/// them (delete or edit those first). Returns the number deleted.
pub async fn delete_all(
    pool: &PgPool,
    kind: EntityKind,
    comment: Option<String>,
    actor: &Actor,
) -> Result<u64, ApiError> {
    check_comment(&comment)?;
    let kind_str = match kind {
        EntityKind::Item => "item",
        EntityKind::Property => "property",
        EntityKind::Schema => "schema",
    };
    let mut tx = pool.begin().await?;
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT id, rev FROM entity WHERE kind = $1 AND NOT deleted ORDER BY id FOR UPDATE",
    )
    .bind(kind_str)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
    let linked: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT from_id FROM entity_link
         WHERE to_id = ANY($1) AND NOT from_id = ANY($1) ORDER BY from_id LIMIT 50",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    if !linked.is_empty() {
        return Err(ApiError::EntityInUse {
            id: format!("every {kind_str}"),
            linked_from: linked.into_iter().map(|(i,)| i).collect(),
        });
    }
    sqlx::query(
        "UPDATE entity SET rev = rev + 1, deleted = true, updated_at = now() WHERE id = ANY($1)",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO revision (entity_id, rev, doc, author, author_name, comment, deleted)
         SELECT id, rev, doc, $2, $3, $4, true FROM entity WHERE id = ANY($1)",
    )
    .bind(&ids)
    .bind(&actor.id)
    .bind(&actor.name)
    .bind(comment.as_deref())
    .execute(&mut *tx)
    .await?;
    for (table, column) in [
        ("term", "entity_id"),
        ("external_id", "entity_id"),
        ("search_value", "entity_id"),
        ("entity_link", "from_id"),
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE {column} = ANY($1)"))
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
    }
    let written: Vec<(EntityId, u64)> = rows
        .iter()
        .map(|(id, rev)| {
            Ok((
                id.parse::<EntityId>()
                    .map_err(|_| ApiError::NotFound(id.clone()))?,
                *rev as u64 + 1,
            ))
        })
        .collect::<Result<_, ApiError>>()?;
    append_outbox(&mut tx, &written).await?;
    tx.commit().await?;
    Ok(written.len() as u64)
}

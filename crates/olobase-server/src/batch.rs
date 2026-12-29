//! `POST /entities/batch`: many creates and updates in one transaction.
//!
//! The same rules as for single writes (validation, revisions, outbox), but
//! every database step handles the whole batch at once, so the number of
//! queries does not grow with it. All entities are written or none; every
//! problem is reported with its place in the request (`entities[3].labels.en`).
//!
//! Entities of a batch can link to each other: a new one may carry a local ID
//! (`"id": "_:ada"`), which stands for its real ID wherever an entity ID is
//! expected in the same request.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::body::Bytes;
use olobase_core::validate::suggest_key;
use olobase_core::{
    Datatype, Entity, EntityDoc, EntityId, EntityKind, LangTag, PropertyId, Resolved,
    ValidationError, referenced_ids, validate,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::{PgPool, Postgres, Transaction};

use crate::AppState;
use crate::api::{self, Envelope};
use crate::auth::Actor;
use crate::error::{ApiError, EntryConflict, InternalError};
use crate::keys::{self, OnUnknown, WrittenKeys};
use crate::store::{self, NewProperties, WrittenEntity};

/// Most entities in one request.
pub const MAX_ENTITIES: usize = 10_000;
/// Largest request body, in bytes.
pub const MAX_BODY: usize = 64 * 1024 * 1024;

/// Starts a local ID.
pub(crate) const LOCAL: &str = "_:";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchBody {
    /// Change comment of every entity that has none of its own.
    #[serde(default)]
    comment: Option<String>,
    entities: Vec<Map<String, Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Created,
    Updated,
    /// The document is the same as the stored one; no new revision.
    Unchanged,
}

#[derive(Debug, Serialize)]
pub struct EntryResult {
    /// Not in a dry run for new entities: they get their ID when written.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<u64>,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreatedProperty {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<PropertyId>,
    key: String,
    datatype: Datatype,
}

#[derive(Debug, Serialize)]
pub struct BatchResult {
    dry_run: bool,
    created: usize,
    updated: usize,
    unchanged: usize,
    /// In the order of the request.
    entities: Vec<EntryResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    created_properties: Vec<CreatedProperty>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ValidationError>,
}

/// One entity of the request.
struct Entry {
    id: EntityId,
    local_id: Option<String>,
    /// `Some` for an update.
    base_rev: Option<u64>,
    comment: Option<String>,
}

/// Writes the batch; starts over if a concurrent write got in the way.
pub async fn write(
    state: &AppState,
    actor: &Actor,
    body: &Bytes,
    dry_run: bool,
) -> Result<BatchResult, ApiError> {
    let mut attempt = 1;
    let (result, catalog_changed) = loop {
        match try_write(state, actor, body, dry_run).await {
            Err(e) if attempt < api::KEY_CONFLICT_ATTEMPTS && retryable(&e) => attempt += 1,
            result => break result?,
        }
    };
    if catalog_changed {
        state.catalog.reload(&state.pool).await?;
    }
    Ok(result)
}

/// A new property key taken by a concurrent write, or a deadlock with one.
fn retryable(e: &ApiError) -> bool {
    match e {
        ApiError::KeyConflict(_) => true,
        ApiError::Internal(InternalError::Db(sqlx::Error::Database(e))) => {
            e.code().as_deref() == Some("40P01")
        }
        _ => false,
    }
}

async fn try_write(
    state: &AppState,
    actor: &Actor,
    body: &Bytes,
    dry_run: bool,
) -> Result<(BatchResult, bool), ApiError> {
    let BatchBody { comment, entities } = api::parse_json(body)?;
    let mut docs = entities;
    if docs.len() > MAX_ENTITIES {
        return Err(ApiError::TooLarge(format!(
            "{} entities in one batch; at most {MAX_ENTITIES} are allowed",
            docs.len()
        )));
    }
    store::check_comment(&comment)?;

    // 1. Names: IDs, local IDs, property keys.
    let (entries, locals) = read_entries(state, &mut docs, dry_run).await?;
    let updates: HashSet<EntityId> = entries
        .iter()
        .filter(|e| e.base_rev.is_some())
        .map(|e| e.id)
        .collect();
    let mut errors = Vec::new();
    for (n, doc) in docs.iter_mut().enumerate() {
        let find = |name: &str| locals.get(name).copied();
        replace_local_ids(doc, "batch", find, &mut |path, message| {
            errors.push(violation(n, &path, "unknown_local_id", message));
        });
    }
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }
    // Keys the batch itself gives to properties, new or renamed.
    let declared: HashMap<String, PropertyId> = entries
        .iter()
        .zip(&docs)
        .filter_map(|(e, doc)| match (e.id, doc.get("key")) {
            (EntityId::Property(p), Some(Value::String(key))) => Some((key.clone(), p)),
            _ => None,
        })
        .collect();
    let on_unknown = if dry_run {
        OnUnknown::Preview
    } else {
        OnUnknown::Create
    };
    let (written_keys, new) = keys::resolve_all(
        &state.pool,
        &state.catalog,
        &mut docs,
        &declared,
        api::allowed(state, on_unknown),
        |n| format!("entities[{n}]."),
    )
    .await?;
    let mut parsed: Vec<EntityDoc> = Vec::with_capacity(docs.len());
    for (n, doc) in docs.into_iter().enumerate() {
        parsed.push(serde_json::from_value(Value::Object(doc)).map_err(|e| {
            ApiError::BadRequest(format!("invalid request body: entities[{n}]: {e}"))
        })?);
    }
    let mut docs = parsed;

    // 2. What is stored: lock, merge, check what cannot change.
    let mut tx = state.pool.begin().await?;
    let stored = lock_updates(&mut tx, &entries).await?;
    merge_stale(&mut tx, &entries, &stored, &mut docs).await?;
    for (n, (entry, doc)) in entries.iter().zip(&mut docs).enumerate() {
        let Some(stored) = stored.get(&entry.id) else {
            continue;
        };
        for (field, same) in [
            ("kind", doc.kind == stored.doc.kind),
            ("datatype", doc.datatype == stored.doc.datatype),
        ] {
            if !same {
                let message = format!("the {field} of an entity cannot change");
                errors.push(violation(n, field, "immutable_field", message));
            }
        }
        if doc.key.is_none() {
            doc.key = stored.doc.key.clone(); // a key is never removed
        }
    }
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }

    // 3. Validate. The properties the batch creates because it uses their
    //    keys are documents like the others, after them.
    let lang = api::key_label_lang(&state.validation, &state.fallback);
    let new_properties = NewProperties {
        list: &new,
        lang: &lang,
    };
    let auto_docs: Vec<EntityDoc> = new.iter().map(|p| new_properties.doc(p)).collect();
    let type_property = match declared.get(state.catalog.type_key()) {
        Some(id) => Some(*id),
        None => store::type_property(&mut tx, &state.catalog, new_properties).await?,
    };
    let mut resolved = existing(&mut tx, state, &docs).await?;
    resolved.type_property = type_property;
    let own_ids = entries.iter().map(|e| e.id);
    let auto_ids = new.iter().map(|p| EntityId::from(p.id));
    for (id, doc) in own_ids.chain(auto_ids).zip(docs.iter().chain(&auto_docs)) {
        resolved.entities.insert(id);
        if let (EntityId::Property(p), Some(datatype)) = (id, doc.datatype) {
            resolved.properties.insert(p, datatype);
        }
    }
    for (n, doc) in docs.iter().enumerate() {
        resolved.stored_statements = stored
            .get(&entries[n].id)
            .map(|s| store::statement_index(&s.doc))
            .unwrap_or_default();
        for e in validate(doc, &state.validation, &resolved)
            .err()
            .unwrap_or_default()
        {
            errors.push(at_entry(n, e, &written_keys[n]));
        }
    }
    // New entities without their ID: it is not known to the client.
    let mut unique: Vec<(Option<EntityId>, &EntityDoc)> = entries
        .iter()
        .zip(&docs)
        .map(|(e, d)| (e.base_rev.map(|_| e.id), d))
        .collect();
    unique.extend(auto_docs.iter().map(|d| (None, d)));
    for (n, mut e) in store::all_term_uniqueness(&mut tx, &unique, entry_name).await? {
        if n < docs.len() {
            errors.push(at_entry(n, e, &written_keys[n]));
            continue;
        }
        let p = &new[n - docs.len()];
        if e.code == "key_not_unique" {
            // A concurrent write created it after the lookup.
            return Err(ApiError::KeyConflict(p.key.clone()));
        }
        e.path = p.path.clone();
        e.message = format!("cannot create property `{}`: {}", p.key, e.message);
        errors.push(e);
    }
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }
    let mut warnings = Vec::new();
    if let Some(type_property) = type_property {
        let schemas = schemas_after(state, &entries, &docs);
        let all: Vec<(Option<EntityId>, &EntityDoc)> = entries
            .iter()
            .zip(&docs)
            .map(|(e, d)| (Some(e.id), d))
            .collect();
        let mut types = store::Types::new(type_property, &schemas);
        if types.with_subtypes {
            types.subtype_property = match declared.get(state.catalog.subtype_key()) {
                Some(id) => Some(*id),
                None => store::subtype_property(&mut tx, &state.catalog, new_properties).await?,
            };
            types.written(&all);
        }
        for (n, w) in store::all_schema_warnings(&mut tx, &schemas, &mut types, &all).await? {
            warnings.push(at_entry(n, w, &WrittenKeys::default()));
        }
    }

    // 4. Write what changed.
    for doc in &mut docs {
        store::assign_statement_ids(doc);
    }
    let status: Vec<Status> = entries
        .iter()
        .zip(&docs)
        .map(|(e, doc)| match stored.get(&e.id) {
            None => Status::Created,
            Some(s) if s.doc == *doc => Status::Unchanged,
            Some(_) => Status::Updated,
        })
        .collect();
    let rev = |n: usize| match (stored.get(&entries[n].id), status[n]) {
        (None, _) => 1,
        (Some(s), Status::Unchanged) => s.rev,
        (Some(s), _) => s.rev + 1,
    };
    let count = |s: Status| status.iter().filter(|x| **x == s).count();
    let result = BatchResult {
        dry_run,
        created: count(Status::Created),
        updated: count(Status::Updated),
        unchanged: count(Status::Unchanged),
        entities: entries
            .iter()
            .enumerate()
            .map(|(n, e)| EntryResult {
                id: (!dry_run || updates.contains(&e.id)).then_some(e.id),
                rev: (!dry_run).then(|| rev(n)),
                status: status[n],
                local_id: e.local_id.clone(),
            })
            .collect(),
        created_properties: new
            .iter()
            .map(|p| CreatedProperty {
                id: (!dry_run).then_some(p.id),
                key: p.key.clone(),
                datatype: p.datatype,
            })
            .collect(),
        warnings,
    };
    if dry_run || status.iter().all(|s| *s == Status::Unchanged) {
        tx.rollback().await?;
        return Ok((result, false));
    }

    let auto_comments: Vec<String> = new
        .iter()
        .map(|p| format!("created automatically for {}", entries[p.used_by].id))
        .collect();
    let mut created: Vec<WrittenEntity<'_>> = new
        .iter()
        .zip(&auto_docs)
        .zip(&auto_comments)
        .map(|((p, doc), comment)| WrittenEntity {
            id: p.id.into(),
            rev: 1,
            doc,
            comment: Some(comment),
            prefix: String::new(),
        })
        .collect();
    let mut updated = Vec::new();
    for (n, (entry, doc)) in entries.iter().zip(&docs).enumerate() {
        let list = match status[n] {
            Status::Created => &mut created,
            Status::Updated => &mut updated,
            Status::Unchanged => continue,
        };
        list.push(WrittenEntity {
            id: entry.id,
            rev: rev(n),
            doc,
            comment: entry.comment.as_deref().or(comment.as_deref()),
            prefix: format!("entities[{n}]."),
        });
    }
    // Every row first: links may point anywhere in the batch.
    let rows: Vec<(EntityId, &EntityDoc)> = created.iter().map(|e| (e.id, e.doc)).collect();
    store::insert_entities(&mut tx, &rows).await?;
    update_entities(&mut tx, &updated).await?;
    // Updates first: they may give up a label that a new entity takes.
    store::write_all_derived(&mut tx, &updated, actor, true).await?;
    store::write_all_derived(&mut tx, &created, actor, false)
        .await
        .map_err(|e| match e {
            // Taken by a concurrent write since the check: look again.
            ApiError::Validation(v) if v.iter().any(|v| v.code == "key_not_unique") => {
                ApiError::KeyConflict(v[0].message.clone())
            }
            other => other,
        })?;
    let outbox: Vec<(EntityId, u64)> = created
        .iter()
        .chain(&updated)
        .map(|e| (e.id, e.rev))
        .collect();
    store::append_outbox(&mut tx, &outbox).await?;
    tx.commit().await.map_err(store::map_constraint)?;
    let catalog_changed = outbox.iter().any(|(id, _)| id.kind() != EntityKind::Item);
    Ok((result, catalog_changed))
}

/// Takes `id`, `rev` and `comment` out of each document and gives new
/// entities their IDs (and properties and schemas without a key a suggested
/// one). Returns also the entities behind the local IDs.
async fn read_entries(
    state: &AppState,
    docs: &mut [Map<String, Value>],
    dry_run: bool,
) -> Result<(Vec<Entry>, HashMap<String, EntityId>), ApiError> {
    let mut errors = Vec::new();
    let mut envelopes = Vec::with_capacity(docs.len());
    let mut kinds = Vec::with_capacity(docs.len());
    for (n, doc) in docs.iter_mut().enumerate() {
        let at = |e: ApiError| match e {
            ApiError::Validation(v) => ApiError::Validation(
                v.into_iter()
                    .map(|e| at_entry(n, e, &WrittenKeys::default()))
                    .collect(),
            ),
            ApiError::BadRequest(m) => ApiError::BadRequest(format!("entities[{n}]: {m}")),
            other => other,
        };
        let envelope = api::take_envelope(doc).map_err(at)?;
        if let Err(ApiError::Validation(v)) = store::check_comment(&envelope.comment) {
            errors.extend(
                v.into_iter()
                    .map(|e| at_entry(n, e, &WrittenKeys::default())),
            );
        }
        let kind = doc.get("kind").cloned().unwrap_or(Value::Null);
        let kind: EntityKind = serde_json::from_value(kind).map_err(|_| {
            ApiError::BadRequest(format!(
                "invalid request body: entities[{n}]: `kind` must be item, property or schema"
            ))
        })?;
        envelopes.push(envelope);
        kinds.push(kind);
    }

    // `None`: a new entity.
    let mut ids: Vec<Option<EntityId>> = Vec::with_capacity(docs.len());
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (n, Envelope { id, base_rev, .. }) in envelopes.iter().enumerate() {
        let mut fail = |path: &str, code, message| errors.push(violation(n, path, code, message));
        if let Some(id) = id
            && let Some(first) = seen.insert(id, n)
        {
            let message = format!("entities[{first}] has the same id `{id}`");
            fail("id", "duplicate_id", message);
        }
        let new = match id {
            None => true,
            Some(id) => id.starts_with(LOCAL),
        };
        if new {
            ids.push(None);
            if base_rev.is_some() {
                let message = "rev and base_rev are assigned by the server on create".into();
                fail("base_rev", "unexpected_field", message);
            }
            if id.as_deref() == Some(LOCAL) {
                let message = "a local id needs a name after `_:`".into();
                fail("id", "invalid_id", message);
            }
            continue;
        }
        let id = id.as_deref().unwrap_or_default();
        let parsed = id.parse::<EntityId>().ok();
        ids.push(parsed);
        if parsed.is_none() {
            let message = format!("`{id}` is neither an entity ID nor a local id (`_:name`)");
            fail("id", "invalid_id", message);
        } else if base_rev.is_none() {
            let message = "`base_rev` is required for updates".into();
            fail("base_rev", "missing_field", message);
        }
    }
    if !errors.is_empty() {
        return Err(ApiError::Validation(errors));
    }

    for kind in [EntityKind::Property, EntityKind::Schema] {
        let of_kind = docs
            .iter_mut()
            .zip(&kinds)
            .zip(&ids)
            .filter(|((_, k), _)| **k == kind)
            .map(|((doc, _), id)| (doc, id.is_none()))
            .collect();
        suggest_keys(&state.pool, kind, of_kind).await?;
    }

    let mut entries = Vec::with_capacity(docs.len());
    let mut locals = HashMap::new();
    let mut fresh: HashMap<EntityKind, std::vec::IntoIter<EntityId>> = HashMap::new();
    for kind in [EntityKind::Item, EntityKind::Property, EntityKind::Schema] {
        let n = ids
            .iter()
            .zip(&kinds)
            .filter(|(id, k)| id.is_none() && **k == kind)
            .count();
        fresh.insert(kind, new_ids(state, kind, n, dry_run).await?.into_iter());
    }
    for ((envelope, id), kind) in envelopes.into_iter().zip(ids).zip(kinds) {
        let id = match id {
            Some(id) => id,
            None => fresh
                .get_mut(&kind)
                .and_then(Iterator::next)
                .expect("one ID per new entity"),
        };
        let local_id = envelope.id.filter(|i| i.starts_with(LOCAL));
        if let Some(local) = &local_id {
            locals.insert(local.clone(), id);
        }
        entries.push(Entry {
            id,
            local_id,
            base_rev: envelope.base_rev,
            comment: envelope.comment,
        });
    }
    Ok((entries, locals))
}

/// IDs for `n` new entities, in order. A dry run gets placeholders far above
/// anything the sequences reach, so that it does not use up IDs.
async fn new_ids(
    state: &AppState,
    kind: EntityKind,
    n: usize,
    dry_run: bool,
) -> Result<Vec<EntityId>, ApiError> {
    let (seq, prefix) = store::id_sequence(kind);
    let numbers: Vec<i64> = if n == 0 {
        Vec::new()
    } else if dry_run {
        // Below the placeholders of properties created for their keys.
        let top = i64::MAX - 1_000_000_000;
        (0..n as i64).map(|i| top + i).collect()
    } else {
        let mut numbers: Vec<i64> = sqlx::query_scalar(&format!(
            "SELECT nextval('{seq}') FROM generate_series(1, $1)"
        ))
        .bind(n as i64)
        .fetch_all(&state.pool)
        .await?;
        numbers.sort_unstable();
        numbers
    };
    Ok(numbers
        .into_iter()
        .map(|n| {
            format!("{prefix}{n}")
                .parse()
                .expect("sequence values are positive")
        })
        .collect())
}

/// Gives the new properties (or schemas) without a key one made from their
/// labels, free in the database and in the batch: `part_of`, `part_of_2`, ….
/// Done before keys are resolved, so that the batch can use these keys.
pub(crate) async fn suggest_keys(
    pool: &PgPool,
    kind: EntityKind,
    docs: Vec<(&mut Map<String, Value>, bool)>,
) -> Result<(), ApiError> {
    let Some((table, _)) = store::key_table(kind) else {
        return Ok(());
    };
    let mut taken: HashSet<String> = HashSet::new();
    // (document, base, suffix to try next)
    let mut open = Vec::new();
    for (doc, new) in docs {
        match doc.get("key") {
            Some(Value::String(key)) => {
                taken.insert(key.clone());
            }
            None | Some(Value::Null) if new => {
                let labels: BTreeMap<LangTag, String> = doc
                    .get("labels")
                    .and_then(|l| serde_json::from_value(l.clone()).ok())
                    .unwrap_or_default();
                let base = suggest_key(&labels).unwrap_or_else(|| store::kind_str(kind).into());
                open.push((doc, base, 1));
            }
            _ => {}
        }
    }
    let candidate = |base: &str, n: usize| match n {
        1 => base.to_owned(),
        n => format!("{base}_{n}"),
    };
    // Each round asks the database about one candidate per document.
    while !open.is_empty() {
        let wanted: Vec<String> = open.iter().map(|(_, b, n)| candidate(b, *n)).collect();
        let rows: Vec<String> =
            sqlx::query_scalar(&format!("SELECT key FROM {table} WHERE key = ANY($1)"))
                .bind(&wanted)
                .fetch_all(pool)
                .await?;
        taken.extend(rows);
        let mut rest = Vec::new();
        for (doc, base, mut n) in open {
            let first = candidate(&base, n);
            if taken.insert(first.clone()) {
                doc.insert("key".into(), first.into());
                continue;
            }
            while taken.contains(&candidate(&base, n)) {
                n += 1;
            }
            rest.push((doc, base, n));
        }
        open = rest;
    }
    Ok(())
}

/// Replaces local IDs by real ones wherever a document holds an entity ID.
/// `whole` is what the local IDs belong to, for messages.
pub(crate) fn replace_local_ids(
    doc: &mut Map<String, Value>,
    whole: &str,
    find: impl Fn(&str) -> Option<EntityId>,
    fail: &mut impl FnMut(String, String),
) {
    visit_entity_ids(doc, &mut |name, kind, path| {
        if !name.starts_with(LOCAL) {
            return;
        }
        match find(name) {
            None => fail(
                path(),
                format!("no new entity of this {whole} has the id `{name}`"),
            ),
            Some(id) if id.kind() != kind => {
                let (found, wanted) = (store::kind_str(id.kind()), store::kind_str(kind));
                fail(path(), format!("`{name}` is a {found}, not a {wanted}"));
            }
            Some(id) => *name = id.to_string(),
        }
    });
}

/// Calls `f(id, kind, path)` for every entity ID a document holds: item and
/// property values, units, globes and the types a schema lists. Property
/// names are not among them: a property is named by its key.
pub(crate) fn visit_entity_ids(
    doc: &mut Map<String, Value>,
    f: &mut impl FnMut(&mut String, EntityKind, &dyn Fn() -> String),
) {
    /// Values, wherever they are: statements, qualifiers and references.
    fn values(
        value: &mut Value,
        path: &str,
        f: &mut impl FnMut(&mut String, EntityKind, &dyn Fn() -> String),
    ) {
        match value {
            Value::Array(list) => {
                for (i, v) in list.iter_mut().enumerate() {
                    values(v, &format!("{path}[{i}]"), f);
                }
            }
            Value::Object(map) => {
                let field = match map.get("type").and_then(Value::as_str) {
                    Some("item") => Some(("value", EntityKind::Item)),
                    Some("property") => Some(("value", EntityKind::Property)),
                    Some("quantity") => Some(("unit", EntityKind::Item)),
                    Some("globe_coordinate") => Some(("globe", EntityKind::Item)),
                    Some(_) => None,
                    None => {
                        for (name, v) in map.iter_mut() {
                            values(v, &format!("{path}.{name}"), f);
                        }
                        None
                    }
                };
                if let Some((name, kind)) = field
                    && let Some(Value::String(id)) = map.get_mut(name)
                {
                    f(id, kind, &|| path.to_owned());
                }
            }
            _ => {}
        }
    }
    /// `{ "instance_of": ["_:event"] }`.
    fn filter(
        value: Option<&mut Value>,
        path: &str,
        f: &mut impl FnMut(&mut String, EntityKind, &dyn Fn() -> String),
    ) {
        let Some(Value::Object(map)) = value else {
            return;
        };
        for (name, list) in map.iter_mut() {
            let Value::Array(list) = list else { continue };
            for (i, v) in list.iter_mut().enumerate() {
                if let Value::String(id) = v {
                    f(id, EntityKind::Item, &|| format!("{path}.{name}[{i}]"));
                }
            }
        }
    }
    fn fields(
        value: Option<&mut Value>,
        path: &str,
        f: &mut impl FnMut(&mut String, EntityKind, &dyn Fn() -> String),
    ) {
        let Some(Value::Array(list)) = value else {
            return;
        };
        for (i, field) in list.iter_mut().enumerate() {
            let Value::Object(field) = field else {
                continue;
            };
            let path = format!("{path}[{i}]");
            filter(field.get_mut("target"), &format!("{path}.target"), f);
            let qualifiers = field.get_mut("qualifiers");
            fields(qualifiers, &format!("{path}.qualifiers"), f);
        }
    }
    if let Some(statements) = doc.get_mut("statements") {
        values(statements, "statements", f);
    }
    filter(doc.get_mut("applies_to"), "applies_to", f);
    fields(doc.get_mut("fields"), "fields", f);
}

/// Locks the entities to update and reads them. In ID order, so that two
/// batches cannot deadlock on them.
async fn lock_updates(
    tx: &mut Transaction<'_, Postgres>,
    entries: &[Entry],
) -> Result<HashMap<EntityId, Entity>, ApiError> {
    let ids: Vec<String> = entries
        .iter()
        .filter(|e| e.base_rev.is_some())
        .map(|e| e.id.to_string())
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, i64, Value, bool)> = sqlx::query_as(
        "SELECT id, rev, doc, deleted FROM entity WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    let mut stored = HashMap::with_capacity(rows.len());
    let mut deleted = HashSet::new();
    for (id, rev, doc, is_deleted) in rows {
        let id: EntityId = id.parse().map_err(|_| ApiError::NotFound(id.clone()))?;
        if is_deleted {
            deleted.insert(id);
        } else {
            stored.insert(id, store::to_entity(id, rev, doc)?);
        }
    }
    let mut errors = Vec::new();
    for (n, e) in entries.iter().enumerate() {
        if e.base_rev.is_none() || stored.contains_key(&e.id) {
            continue;
        }
        errors.push(if deleted.contains(&e.id) {
            violation(n, "id", "entity_deleted", format!("{} was deleted", e.id))
        } else {
            violation(n, "id", "entity_not_found", format!("{} not found", e.id))
        });
    }
    if errors.is_empty() {
        Ok(stored)
    } else {
        Err(ApiError::Validation(errors))
    }
}

/// Updates based on an older revision: merged with what changed since, like
/// single updates. Conflicts are reported together.
async fn merge_stale(
    tx: &mut Transaction<'_, Postgres>,
    entries: &[Entry],
    stored: &HashMap<EntityId, Entity>,
    docs: &mut [EntityDoc],
) -> Result<(), ApiError> {
    let stale: Vec<(usize, &Entity, u64)> = entries
        .iter()
        .enumerate()
        .filter_map(|(n, e)| Some((n, stored.get(&e.id)?, e.base_rev?)))
        .filter(|(_, s, base)| s.rev != *base)
        .collect();
    if stale.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = stale.iter().map(|(_, s, _)| s.id.to_string()).collect();
    let revs: Vec<i64> = stale
        .iter()
        .map(|(.., b)| i64::try_from(*b).unwrap_or(i64::MAX))
        .collect();
    let rows: Vec<(String, i64, Value)> = sqlx::query_as(
        "SELECT r.entity_id, r.rev, r.doc FROM revision r
         JOIN UNNEST($1::text[], $2::bigint[]) AS x(id, rev) ON r.entity_id = x.id AND r.rev = x.rev",
    )
    .bind(&ids)
    .bind(&revs)
    .fetch_all(&mut **tx)
    .await?;
    let mut bases = HashMap::with_capacity(rows.len());
    for (id, rev, doc) in rows {
        let id: EntityId = id.parse().map_err(|_| ApiError::NotFound(id.clone()))?;
        bases.insert(id, store::to_entity(id, rev, doc)?.doc);
    }
    let (mut errors, mut conflicts) = (Vec::new(), Vec::new());
    for (n, current, base_rev) in stale {
        let id = current.id;
        let Some(base) = bases.get(&id) else {
            let message = format!("{id} has no revision {base_rev}");
            errors.push(violation(n, "base_rev", "unknown_revision", message));
            continue;
        };
        match olobase_core::merge(base, &current.doc, &docs[n]) {
            Ok(merged) => docs[n] = merged,
            Err(c) => conflicts.push(EntryConflict {
                index: n,
                id,
                current_rev: current.rev,
                conflicts: c.conflicts,
            }),
        }
    }
    if !errors.is_empty() {
        Err(ApiError::Validation(errors))
    } else if !conflicts.is_empty() {
        Err(ApiError::BatchConflict(conflicts))
    } else {
        Ok(())
    }
}

/// What the documents refer to and the database has, in one query. Locked
/// `FOR KEY SHARE`, like for single writes: it cannot be deleted before the
/// commit.
async fn existing(
    tx: &mut Transaction<'_, Postgres>,
    state: &AppState,
    docs: &[EntityDoc],
) -> Result<Resolved, ApiError> {
    let refs: BTreeSet<EntityId> = docs.iter().flat_map(|d| referenced_ids(d).all()).collect();
    let refs: Vec<String> = refs.iter().map(ToString::to_string).collect();
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, datatype FROM entity WHERE id = ANY($1) AND NOT deleted ORDER BY id FOR KEY SHARE",
    )
    .bind(&refs)
    .fetch_all(&mut **tx)
    .await?;
    let cache = state.catalog.snapshot();
    let mut resolved = Resolved::default();
    for (id, datatype) in rows {
        let Ok(id) = id.parse::<EntityId>() else {
            continue;
        };
        if let EntityId::Property(p) = id {
            let datatype = cache
                .get(&p)
                .map(|i| i.datatype)
                .or_else(|| datatype.and_then(|d| serde_json::from_value(Value::String(d)).ok()));
            if let Some(datatype) = datatype {
                resolved.properties.insert(p, datatype);
            }
        }
        resolved.entities.insert(id);
    }
    Ok(resolved)
}

/// The schemas as they are after the batch.
fn schemas_after(state: &AppState, entries: &[Entry], docs: &[EntityDoc]) -> Vec<Entity> {
    let written: Vec<Entity> = entries
        .iter()
        .zip(docs)
        .filter(|(_, d)| d.kind == EntityKind::Schema)
        .map(|(e, d)| Entity {
            id: e.id,
            rev: 1,
            doc: d.clone(),
        })
        .collect();
    let ids: HashSet<EntityId> = written.iter().map(|s| s.id).collect();
    let stored = state.catalog.schemas();
    let mut all: Vec<Entity> = stored
        .iter()
        .filter(|s| !ids.contains(&s.id))
        .cloned()
        .collect();
    all.extend(written);
    all
}

async fn update_entities(
    tx: &mut Transaction<'_, Postgres>,
    entities: &[WrittenEntity<'_>],
) -> Result<(), ApiError> {
    if entities.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = entities.iter().map(|e| e.id.to_string()).collect();
    let revs: Vec<i64> = entities.iter().map(|e| e.rev as i64).collect();
    let docs = entities
        .iter()
        .map(|e| serde_json::to_value(e.doc))
        .collect::<Result<Vec<_>, _>>()?;
    sqlx::query(
        "UPDATE entity e SET rev = x.rev, doc = x.doc, updated_at = now()
         FROM UNNEST($1::text[], $2::bigint[], $3::jsonb[]) AS x(id, rev, doc) WHERE e.id = x.id",
    )
    .bind(&ids)
    .bind(&revs)
    .bind(&docs)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// How messages call an entity of the batch.
fn entry_name(n: usize) -> String {
    format!("entities[{n}]")
}

/// An error of one document, with the names the client wrote and its place
/// in the batch.
fn at_entry(n: usize, mut e: ValidationError, written: &WrittenKeys) -> ValidationError {
    e.path = format!("entities[{n}].{}", written.rewrite_path(&e.path));
    e
}

fn violation(n: usize, path: &str, code: &'static str, message: String) -> ValidationError {
    ValidationError {
        path: format!("entities[{n}].{path}"),
        statement_id: None,
        code,
        message,
        params: Default::default(),
    }
}

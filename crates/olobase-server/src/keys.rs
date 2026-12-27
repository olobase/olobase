//! Property keys in request and response bodies.
//!
//! Clients may name a property by its key (`instance_of`) instead of its ID
//! (`P1`) wherever properties are map keys: `statements`, `qualifiers` and
//! each reference; in schemas also `applies_to`, `target` and each field's
//! `property`. Keys are resolved to IDs before the document is parsed, so
//! the core and the database only ever see IDs; revisions stay valid when a
//! key is renamed. Validation errors are reported with the names the client
//! wrote. Responses do the opposite: IDs become current keys ([`apply`]).
//!
//! A key no property has yet can create the property ([`OnUnknown`]). Its
//! datatype is the `type` of the first value written under it; in a schema,
//! the field's `type` (and `item` for `applies_to` and `target` keys).

use std::collections::{BTreeMap, HashMap};

use olobase_core::validate::is_valid_key;
use olobase_core::{Datatype, PropertyId};
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::catalog::Catalog;
use crate::error::ApiError;
use olobase_core::ValidationError;

/// The properties a request named by key: ID → the key as written.
#[derive(Debug, Default)]
pub struct WrittenKeys(HashMap<PropertyId, String>);

/// What to do with a key that no property has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnUnknown {
    /// Report `property_not_found`.
    Reject,
    /// Plan a new property with an ID from the sequence.
    Create,
    /// Plan a new property with a placeholder ID (`/validate`, which must not
    /// use up IDs).
    Preview,
}

/// A property the write has to create, because its key is new.
#[derive(Debug, Clone, Serialize)]
pub struct NewProperty {
    pub id: PropertyId,
    pub key: String,
    pub datatype: Datatype,
    /// Where the request first used the key, for error messages.
    #[serde(skip)]
    pub path: String,
    /// The document that first used it (index in a batch).
    #[serde(skip)]
    pub used_by: usize,
}

/// Property names of a request, resolved.
#[derive(Debug, Default)]
pub struct ResolvedKeys {
    pub written: WrittenKeys,
    /// Sorted by key, so that concurrent writes create them in the same order.
    pub new: Vec<NewProperty>,
}

/// Where a name was first used, and the datatype of the first value under it.
struct Usage {
    path: String,
    doc: usize,
    datatype: Option<Datatype>,
}

/// The `type` of the first concrete value in the list of a property map.
/// Statements hold it in `value`; qualifiers and references are values.
fn first_datatype(prefix: &str, list: &Value) -> Option<Datatype> {
    list.as_array()?.iter().find_map(|entry| {
        let value = if prefix == "statements" {
            entry.get("value")?
        } else {
            entry
        };
        // `somevalue` and `novalue` are not datatypes and are skipped here.
        serde_json::from_value(value.get("type")?.clone()).ok()
    })
}

/// Calls `f(path prefix, map)` for every map whose keys are properties:
/// first the qualifiers and references of each statement, then `statements`
/// itself (so nested paths still use the names as written).
fn visit_property_maps(
    doc: &mut Map<String, Value>,
    f: &mut impl FnMut(&str, &mut Map<String, Value>),
) {
    let Some(Value::Object(statements)) = doc.get_mut("statements") else {
        return;
    };
    for (name, list) in statements.iter_mut() {
        let Value::Array(list) = list else { continue };
        for (i, st) in list.iter_mut().enumerate() {
            let Value::Object(st) = st else { continue };
            let base = format!("statements.{name}[{i}]");
            if let Some(Value::Object(q)) = st.get_mut("qualifiers") {
                f(&format!("{base}.qualifiers"), q);
            }
            if let Some(Value::Array(refs)) = st.get_mut("references") {
                for (j, r) in refs.iter_mut().enumerate() {
                    if let Value::Object(r) = r {
                        f(&format!("{base}.references[{j}]"), r);
                    }
                }
            }
        }
    }
    f("statements", statements);
}

/// Calls `f(path, name, datatype)` for every property a schema names:
/// `applies_to` and `target` keys (type properties, so `item`) and each
/// field's `property` (with the field's `type`). `f` may change the name.
fn visit_schema_names(
    doc: &mut Map<String, Value>,
    f: &mut impl FnMut(&str, &mut String, Option<Datatype>),
) {
    fn filter(
        path: &str,
        map: &mut Value,
        f: &mut impl FnMut(&str, &mut String, Option<Datatype>),
    ) {
        let Value::Object(map) = map else { return };
        let old = std::mem::take(map);
        for (name, value) in old {
            let mut renamed = name.clone();
            f(
                &format!("{path}.{name}"),
                &mut renamed,
                Some(Datatype::Item),
            );
            map.insert(renamed, value);
        }
    }
    fn fields(
        path: &str,
        list: &mut Value,
        f: &mut impl FnMut(&str, &mut String, Option<Datatype>),
    ) {
        let Value::Array(list) = list else { return };
        for (i, field) in list.iter_mut().enumerate() {
            let Value::Object(field) = field else {
                continue;
            };
            let base = format!("{path}[{i}]");
            let datatype = field
                .get("type")
                .and_then(|t| serde_json::from_value(t.clone()).ok());
            if let Some(Value::String(name)) = field.get_mut("property") {
                f(&format!("{base}.property"), name, datatype);
            }
            if let Some(target) = field.get_mut("target") {
                filter(&format!("{base}.target"), target, f);
            }
            if let Some(qualifiers) = field.get_mut("qualifiers") {
                fields(&format!("{base}.qualifiers"), qualifiers, f);
            }
        }
    }
    if let Some(applies_to) = doc.get_mut("applies_to") {
        filter("applies_to", applies_to, f);
    }
    if let Some(list) = doc.get_mut("fields") {
        fields("fields", list, f);
    }
}

fn is_id(name: &str) -> bool {
    name.parse::<PropertyId>().is_ok()
}

/// Replaces property keys by IDs in `doc` (the request body without the
/// envelope fields). Names that cannot be resolved and a property named twice
/// in one map are reported together as validation errors.
///
/// Nothing is written here: new properties are only planned, the store creates
/// them in the transaction of the write.
pub async fn resolve(
    pool: &PgPool,
    catalog: &Catalog,
    doc: &mut Map<String, Value>,
    on_unknown: OnUnknown,
) -> Result<ResolvedKeys, ApiError> {
    let docs = std::slice::from_mut(doc);
    let (mut written, new) = resolve_all(pool, catalog, docs, &HashMap::new(), on_unknown, |_| {
        String::new()
    })
    .await?;
    Ok(ResolvedKeys {
        written: written.pop().unwrap_or_default(),
        new,
    })
}

/// [`resolve`] for several documents of one write, with the same number of
/// queries. `declared` holds the keys the write itself gives to properties;
/// `prefix` is put before the paths of a document's errors.
pub async fn resolve_all(
    pool: &PgPool,
    catalog: &Catalog,
    docs: &mut [Map<String, Value>],
    declared: &HashMap<String, PropertyId>,
    on_unknown: OnUnknown,
    prefix: impl Fn(usize) -> String,
) -> Result<(Vec<WrittenKeys>, Vec<NewProperty>), ApiError> {
    let at = |n: usize, mut e: ValidationError| {
        e.path = format!("{}{}", prefix(n), e.path);
        e
    };
    let mut wanted = Wanted::default();
    for (n, doc) in docs.iter_mut().enumerate() {
        wanted.collect(n, doc);
    }
    let mut plan = plan(pool, catalog, wanted, declared, on_unknown).await?;
    let mut errors: Vec<ValidationError> = plan.errors.into_iter().map(|(n, e)| at(n, e)).collect();
    for p in &mut plan.new {
        p.path = format!("{}{}", prefix(p.used_by), p.path);
    }
    let mut all_written = Vec::with_capacity(docs.len());
    for (n, doc) in docs.iter_mut().enumerate() {
        let (written, duplicates) = rewrite(doc, &plan.resolved);
        errors.extend(duplicates.into_iter().map(|e| at(n, e)));
        all_written.push(written);
    }
    if errors.is_empty() {
        Ok((all_written, plan.new))
    } else {
        Err(ApiError::Validation(errors))
    }
}

/// Step 1: the property names of a write that are not IDs.
#[derive(Default)]
pub(crate) struct Wanted(BTreeMap<String, Usage>);

impl Wanted {
    /// Adds the names in a document; `n` tells the documents apart.
    pub(crate) fn collect(&mut self, n: usize, doc: &mut Map<String, Value>) {
        let mut want = |path: &dyn Fn() -> String, name: &str, datatype: Option<Datatype>| {
            if is_id(name) {
                return;
            }
            if let Some(usage) = self.0.get_mut(name) {
                usage.datatype = usage.datatype.or(datatype);
                return;
            }
            let usage = Usage {
                path: path(),
                doc: n,
                datatype,
            };
            self.0.insert(name.to_owned(), usage);
        };
        visit_property_maps(doc, &mut |at, map| {
            for (name, list) in map.iter() {
                want(&|| format!("{at}.{name}"), name, first_datatype(at, list));
            }
        });
        visit_schema_names(doc, &mut |path, name, datatype| {
            want(&|| path.to_owned(), name, datatype);
        });
    }

    /// Adds the names of later documents.
    pub(crate) fn merge(&mut self, later: Wanted) {
        for (name, usage) in later.0 {
            match self.0.get_mut(&name) {
                Some(first) => first.datatype = first.datatype.or(usage.datatype),
                None => {
                    self.0.insert(name, usage);
                }
            }
        }
    }
}

/// What [`plan`] found for the names of a write.
pub(crate) struct Plan {
    /// Every name that has (or gets) a property.
    pub resolved: HashMap<String, PropertyId>,
    /// Sorted by key.
    pub new: Vec<NewProperty>,
    /// Each with the document that first used the name.
    pub errors: Vec<(usize, ValidationError)>,
}

/// Step 2: finds the properties behind the names, and plans one for each key
/// nobody has yet.
pub(crate) async fn plan(
    pool: &PgPool,
    catalog: &Catalog,
    wanted: Wanted,
    declared: &HashMap<String, PropertyId>,
    on_unknown: OnUnknown,
) -> Result<Plan, ApiError> {
    // The cache first, then one query for the rest (a key created on another
    // server may not have reached this cache yet).
    let mut resolved: HashMap<String, PropertyId> = HashMap::new();
    let mut missing = Vec::new();
    for k in wanted.0.keys() {
        match declared.get(k).copied().or_else(|| catalog.resolve_key(k)) {
            Some(id) => {
                resolved.insert(k.clone(), id);
            }
            None => missing.push(k.clone()),
        }
    }
    if !missing.is_empty() {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key, property_id FROM property_key WHERE key = ANY($1)")
                .bind(&missing)
                .fetch_all(pool)
                .await?;
        for (k, id) in rows {
            if let Ok(id) = id.parse() {
                resolved.insert(k, id);
            }
        }
    }

    let mut errors = Vec::new();
    let mut planned: Vec<(String, Usage, Datatype)> = Vec::new();
    for (key, usage) in wanted.0 {
        if resolved.contains_key(&key) {
            continue;
        }
        let (code, message) = if on_unknown == OnUnknown::Reject {
            (
                "property_not_found",
                format!("no property has the key `{key}`"),
            )
        } else if !is_valid_key(&key) {
            (
                "invalid_key",
                format!("`{key}` is neither a property ID nor a valid key"),
            )
        } else if let Some(datatype) = usage.datatype {
            planned.push((key, usage, datatype));
            continue;
        } else {
            let message = format!(
                "no property has the key `{key}`, and it cannot be created without a value that shows its datatype"
            );
            ("unknown_datatype", message)
        };
        errors.push((usage.doc, violation(usage.path, code, message)));
    }
    // IDs are taken from the sequence only if the request can still succeed.
    let ids = if errors.is_empty() {
        allocate(pool, planned.len(), on_unknown).await?
    } else {
        placeholders(planned.len())
    };
    let new: Vec<NewProperty> = planned
        .into_iter()
        .zip(ids)
        .map(|((key, usage, datatype), id)| NewProperty {
            id,
            key,
            datatype,
            path: usage.path,
            used_by: usage.doc,
        })
        .collect();
    resolved.extend(new.iter().map(|p| (p.key.clone(), p.id)));
    Ok(Plan {
        resolved,
        new,
        errors,
    })
}

/// Step 3: puts the IDs into a document. Names that [`plan`] did not resolve
/// (and reported) are dropped; a property named twice in one map is an error.
pub(crate) fn rewrite(
    doc: &mut Map<String, Value>,
    resolved: &HashMap<String, PropertyId>,
) -> (WrittenKeys, Vec<ValidationError>) {
    let mut errors = Vec::new();
    let mut written = WrittenKeys::default();
    visit_property_maps(doc, &mut |at, map| {
        let old = std::mem::take(map);
        let mut seen: HashMap<String, String> = HashMap::new();
        for (name, value) in old {
            let id = if is_id(&name) {
                name.clone()
            } else if let Some(id) = resolved.get(&name) {
                written.0.insert(*id, name.clone());
                id.to_string()
            } else {
                continue;
            };
            if let Some(first) = seen.get(&id) {
                errors.push(violation(
                    format!("{at}.{name}"),
                    "duplicate_property",
                    format!("`{name}` and `{first}` name the same property ({id})"),
                ));
                continue;
            }
            seen.insert(id.clone(), name);
            map.insert(id, value);
        }
    });
    visit_schema_names(doc, &mut |_, name, _| {
        if let Some(id) = resolved.get(name.as_str()) {
            written.0.insert(*id, name.clone());
            *name = id.to_string();
        }
    });
    (written, errors)
}

async fn allocate(
    pool: &PgPool,
    n: usize,
    on_unknown: OnUnknown,
) -> Result<Vec<PropertyId>, ApiError> {
    if n == 0 || on_unknown != OnUnknown::Create {
        return Ok(placeholders(n));
    }
    let rows: Vec<(i64,)> =
        sqlx::query_as("SELECT nextval('property_id_seq') FROM generate_series(1, $1)")
            .bind(n as i64)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(n,)| property_id(n)).collect())
}

/// IDs far above anything the sequence reaches; never stored.
fn placeholders(n: usize) -> Vec<PropertyId> {
    (0..n as i64).map(|i| property_id(i64::MAX - i)).collect()
}

fn property_id(n: i64) -> PropertyId {
    format!("P{n}").parse().expect("positive number")
}

fn violation(path: String, code: &'static str, message: String) -> ValidationError {
    ValidationError {
        path,
        statement_id: None,
        code,
        message,
        params: Default::default(),
    }
}

impl WrittenKeys {
    /// Puts the client's names back into the paths of validation errors:
    /// `statements.P1[0].value` → `statements.instance_of[0].value`.
    pub fn rewrite(&self, err: ApiError) -> ApiError {
        if self.0.is_empty() {
            return err;
        }
        match err {
            ApiError::Validation(mut errors) => {
                for e in &mut errors {
                    e.path = self.rewrite_path(&e.path);
                }
                ApiError::Validation(errors)
            }
            other => other,
        }
    }

    pub fn rewrite_path(&self, path: &str) -> String {
        rename_path(path, |id| self.0.get(&id).cloned())
    }
}

/// Renames the property IDs in a path: `statements.P1[0].value` →
/// `statements.instance_of[0].value`.
fn rename_path(path: &str, name: impl Fn(PropertyId) -> Option<String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut in_property_map = false;
    for seg in path.split('.') {
        let (id, rest) = seg.split_at(seg.find('[').unwrap_or(seg.len()));
        let replaced = match id.parse::<PropertyId>() {
            Ok(p) if in_property_map => name(p).unwrap_or_else(|| id.to_owned()),
            _ => id.to_owned(),
        };
        parts.push(format!("{replaced}{rest}"));
        // The segment after these names a property; so does the segment
        // after `references[j]`.
        in_property_map = matches!(
            id,
            "statements" | "qualifiers" | "references" | "applies_to" | "target"
        );
    }
    parts.join(".")
}

/// Names the properties in warning paths by their current key.
pub fn apply_paths(warnings: &mut [ValidationError], catalog: &Catalog) {
    let snapshot = catalog.snapshot();
    for w in warnings {
        w.path = rename_path(&w.path, |id| snapshot.get(&id).and_then(|p| p.key.clone()));
    }
}

/// Names properties by their current key (the default; `?keys=false` skips
/// this), in property maps and in `referenced_labels`.
pub fn apply(body: &mut Value, catalog: &Catalog) {
    let Value::Object(doc) = body else { return };
    let snapshot = catalog.snapshot();
    let rename = |map: &mut Map<String, Value>| {
        let old = std::mem::take(map);
        for (name, value) in old {
            let key = name
                .parse::<PropertyId>()
                .ok()
                .and_then(|id| snapshot.get(&id))
                .and_then(|p| p.key.clone());
            map.insert(key.unwrap_or(name), value);
        }
    };
    visit_property_maps(doc, &mut |_, map| rename(map));
    visit_schema_names(doc, &mut |_, name, _| {
        if let Some(key) = name
            .parse::<PropertyId>()
            .ok()
            .and_then(|id| snapshot.get(&id))
            .and_then(|p| p.key.clone())
        {
            *name = key;
        }
    });
    if let Some(Value::Object(labels)) = doc.get_mut("referenced_labels") {
        rename(labels);
    }
}

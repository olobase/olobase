//! Property keys in request and response bodies.
//!
//! Clients may name a property by its key (`instance_of`) instead of its ID
//! (`P1`) wherever properties are map keys: `statements`, `qualifiers` and
//! each reference. Keys are resolved to IDs before the document is parsed, so
//! the core and the database only ever see IDs; revisions stay valid when a
//! key is renamed. Validation errors are reported with the names the client
//! wrote. `?keys=true` on reads does the opposite: IDs become current keys.

use std::collections::{BTreeSet, HashMap};

use olobase_core::PropertyId;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::catalog::Catalog;
use crate::error::ApiError;
use olobase_core::ValidationError;

/// The properties a request named by key: ID → the key as written.
#[derive(Debug, Default)]
pub struct WrittenKeys(HashMap<PropertyId, String>);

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

fn is_id(name: &str) -> bool {
    name.parse::<PropertyId>().is_ok()
}

/// Replaces property keys by IDs in `doc` (the request body without the
/// envelope fields). Unknown keys and a property named twice in one map are
/// reported together as validation errors.
pub async fn resolve(
    pool: &PgPool,
    catalog: &Catalog,
    doc: &mut Map<String, Value>,
) -> Result<WrittenKeys, ApiError> {
    // 1. Collect every name that is not an ID.
    let mut wanted = BTreeSet::new();
    visit_property_maps(doc, &mut |_, map| {
        wanted.extend(map.keys().filter(|k| !is_id(k)).cloned());
    });
    if wanted.is_empty() {
        return Ok(WrittenKeys::default());
    }

    // 2. Resolve them: the cache first, then one query for the rest (a key
    //    created on another server may not have reached this cache yet).
    let mut resolved: HashMap<String, PropertyId> = HashMap::new();
    let mut missing = Vec::new();
    for k in &wanted {
        match catalog.resolve_key(k) {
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

    // 3. Rewrite.
    let mut written = WrittenKeys::default();
    let mut errors = Vec::new();
    visit_property_maps(doc, &mut |prefix, map| {
        let old = std::mem::take(map);
        let mut seen: HashMap<String, String> = HashMap::new();
        for (name, value) in old {
            let id = if is_id(&name) {
                name.clone()
            } else if let Some(id) = resolved.get(&name) {
                written.0.insert(*id, name.clone());
                id.to_string()
            } else {
                errors.push(violation(
                    format!("{prefix}.{name}"),
                    "property_not_found",
                    format!("no property has the key `{name}`"),
                ));
                continue;
            };
            if let Some(first) = seen.get(&id) {
                errors.push(violation(
                    format!("{prefix}.{name}"),
                    "duplicate_property",
                    format!("`{name}` and `{first}` name the same property ({id})"),
                ));
                continue;
            }
            seen.insert(id.clone(), name);
            map.insert(id, value);
        }
    });
    if errors.is_empty() {
        Ok(written)
    } else {
        Err(ApiError::Validation(errors))
    }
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

    fn rewrite_path(&self, path: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut in_property_map = false;
        for seg in path.split('.') {
            let (name, rest) = seg.split_at(seg.find('[').unwrap_or(seg.len()));
            let replaced = match name.parse::<PropertyId>() {
                Ok(id) if in_property_map => self.0.get(&id).map(String::as_str).unwrap_or(name),
                _ => name,
            };
            parts.push(format!("{replaced}{rest}"));
            // The segment after these names a property; so does the segment
            // after `references[j]`.
            in_property_map = matches!(name, "statements" | "qualifiers" | "references");
        }
        parts.join(".")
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
    if let Some(Value::Object(labels)) = doc.get_mut("referenced_labels") {
        rename(labels);
    }
}

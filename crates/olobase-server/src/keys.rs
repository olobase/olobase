//! Property keys in request and response bodies.
//!
//! Clients may name a property by its key (`instance_of`) instead of its ID
//! (`P1`) wherever properties are map keys: `statements`, `qualifiers` and
//! each reference. Keys are resolved to IDs before the document is parsed, so
//! the core and the database only ever see IDs; revisions stay valid when a
//! key is renamed. Validation errors are reported with the names the client
//! wrote. Responses do the opposite: IDs become current keys ([`apply`]).
//!
//! A key no property has yet can create the property ([`OnUnknown`]). Its
//! datatype is the `type` of the first value written under it.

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
    // 1. Collect every name that is not an ID.
    let mut wanted: BTreeMap<String, Usage> = BTreeMap::new();
    visit_property_maps(doc, &mut |prefix, map| {
        for (name, list) in map.iter().filter(|(k, _)| !is_id(k)) {
            let usage = wanted.entry(name.clone()).or_insert_with(|| Usage {
                path: format!("{prefix}.{name}"),
                datatype: None,
            });
            usage.datatype = usage.datatype.or_else(|| first_datatype(prefix, list));
        }
    });
    if wanted.is_empty() {
        return Ok(ResolvedKeys::default());
    }

    // 2. Resolve them: the cache first, then one query for the rest (a key
    //    created on another server may not have reached this cache yet).
    let mut resolved: HashMap<String, PropertyId> = HashMap::new();
    let mut missing = Vec::new();
    for k in wanted.keys() {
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

    // 3. Plan a property for each remaining key, or report it.
    let mut errors = Vec::new();
    let mut planned: Vec<(String, Usage, Datatype)> = Vec::new();
    for (key, usage) in wanted {
        if resolved.contains_key(&key) {
            continue;
        }
        if on_unknown == OnUnknown::Reject {
            let message = format!("no property has the key `{key}`");
            errors.push(violation(usage.path, "property_not_found", message));
        } else if !is_valid_key(&key) {
            let message = format!("`{key}` is neither a property ID nor a valid key");
            errors.push(violation(usage.path, "invalid_key", message));
        } else if let Some(datatype) = usage.datatype {
            planned.push((key, usage, datatype));
        } else {
            let message = format!(
                "no property has the key `{key}`, and it cannot be created without a value that shows its datatype"
            );
            errors.push(violation(usage.path, "unknown_datatype", message));
        }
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
        })
        .collect();
    resolved.extend(new.iter().map(|p| (p.key.clone(), p.id)));

    // 4. Rewrite.
    let mut written = WrittenKeys::default();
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
                continue; // reported in step 3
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
        Ok(ResolvedKeys { written, new })
    } else {
        Err(ApiError::Validation(errors))
    }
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

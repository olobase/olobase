//! Schema checks (docs/ARCHITECTURE.md §6 "Şemalar").
//!
//! A schema says what items of some types are expected to have. Its rules
//! never block a write: they produce warnings, in the same shape as
//! validation errors. Like validation, the checks are pure; the server
//! collects what they need, fetches it, and passes it in:
//!
//! 1. [`applicable`]: the schemas whose `applies_to` types the item has;
//! 2. [`target_items`]: the linked items whose types the `target` rules need;
//!    the server looks up their types with one query;
//! 3. [`warnings`]: the checks themselves.
//!
//! Counting rules: deprecated statements are not counted; `somevalue` and
//! `novalue` count as filled; for `text` fields, `multiple: false` means one
//! value per language.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::lang::LangTag;
use crate::model::*;
use crate::validate::ValidationError;

/// The types of an item: the item values of its non-deprecated
/// type-property statements.
pub fn types_of(doc: &EntityDoc, type_property: PropertyId) -> BTreeSet<ItemId> {
    let mut types = BTreeSet::new();
    for statement in doc.statements.get(&type_property).into_iter().flatten() {
        if statement.rank == Rank::Deprecated {
            continue;
        }
        if let Some(Value::Item { value }) = statement.value.value() {
            types.insert(*value);
        }
    }
    types
}

/// The schemas that apply to an item: those listing one of its types.
/// Properties and schemas themselves are never checked.
pub fn applicable<'a>(
    doc: &EntityDoc,
    type_property: PropertyId,
    schemas: &'a [Entity],
) -> Vec<&'a Entity> {
    if doc.kind != EntityKind::Item {
        return Vec::new();
    }
    let types = types_of(doc, type_property);
    if types.is_empty() {
        return Vec::new();
    }
    schemas
        .iter()
        .filter(|s| {
            s.doc
                .applies_to
                .iter()
                .flat_map(|f| f.values().flatten())
                .any(|t| types.contains(t))
        })
        .collect()
}

/// The items linked from fields that have a `target`: the server fetches
/// their types for [`warnings`].
pub fn target_items(doc: &EntityDoc, schemas: &[&Entity]) -> BTreeSet<ItemId> {
    let mut out = BTreeSet::new();
    let mut add = |values: &mut dyn Iterator<Item = &SnakValue>| {
        for v in values {
            if let Some(Value::Item { value }) = v.value() {
                out.insert(*value);
            }
        }
    };
    for schema in schemas {
        for field in &schema.doc.fields {
            let statements = live(doc.statements.get(&field.property));
            if field.target.is_some() {
                add(&mut statements.clone().map(|(_, s)| &s.value));
            }
            for qualifier in field.qualifiers.iter().filter(|q| q.target.is_some()) {
                for (_, s) in statements.clone() {
                    add(&mut s.qualifiers.get(&qualifier.property).into_iter().flatten());
                }
            }
        }
    }
    out
}

/// Checks an item against the schemas that apply to it. `target_types` maps
/// each of [`target_items`] to its types (a missing or empty entry means the
/// type is not known).
pub fn warnings(
    doc: &EntityDoc,
    schemas: &[&Entity],
    target_types: &HashMap<ItemId, BTreeSet<ItemId>>,
) -> Vec<ValidationError> {
    let mut c = Check {
        target_types,
        out: Vec::new(),
        schema: None,
    };
    for schema in schemas {
        let EntityId::Schema(id) = schema.id else {
            continue;
        };
        c.schema = Some(id);
        for field in &schema.doc.fields {
            let base = format!("statements.{}", field.property);
            let statements: Vec<_> = live(doc.statements.get(&field.property)).collect();
            c.field(
                &base,
                None,
                field,
                &mut statements
                    .iter()
                    .map(|(i, s)| (format!("{base}[{i}].value"), &s.value)),
            );
            for (i, statement) in &statements {
                let base = format!("{base}[{i}].qualifiers");
                for qualifier in &field.qualifiers {
                    let base = format!("{base}.{}", qualifier.property);
                    let values = statement.qualifiers.get(&qualifier.property);
                    c.field(
                        &base,
                        statement.id,
                        qualifier,
                        &mut values
                            .into_iter()
                            .flatten()
                            .enumerate()
                            .map(|(q, v)| (format!("{base}[{q}]"), v)),
                    );
                }
            }
        }
    }
    c.out
}

/// The statements that count: everything but deprecated ones, with their
/// index in the document.
fn live(statements: Option<&Vec<Statement>>) -> impl Iterator<Item = (usize, &Statement)> + Clone {
    statements
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, s)| s.rank != Rank::Deprecated)
}

struct Check<'a> {
    target_types: &'a HashMap<ItemId, BTreeSet<ItemId>>,
    out: Vec<ValidationError>,
    schema: Option<SchemaId>,
}

impl Check<'_> {
    fn warn(
        &mut self,
        path: String,
        statement_id: Option<StatementId>,
        code: &'static str,
        message: String,
        mut params: BTreeMap<&'static str, serde_json::Value>,
    ) {
        if let Some(schema) = self.schema {
            params.insert("schema", serde_json::json!(schema.to_string()));
        }
        self.out.push(ValidationError {
            path,
            statement_id,
            code,
            message,
            params,
        });
    }

    /// One field at one place: the values given there, each with its path.
    fn field(
        &mut self,
        base: &str,
        statement_id: Option<StatementId>,
        field: &SchemaField,
        values: &mut dyn Iterator<Item = (String, &SnakValue)>,
    ) {
        let values: Vec<_> = values.collect();
        let property = field.property.to_string();
        if field.required && values.is_empty() {
            self.warn(
                base.to_owned(),
                statement_id,
                "required_missing",
                format!("{property} is expected"),
                BTreeMap::from([("property", serde_json::json!(property))]),
            );
        }
        if !field.multiple {
            // One value, or one per language for `text`.
            let mut counts: BTreeMap<Option<&LangTag>, usize> = BTreeMap::new();
            for (_, v) in &values {
                let lang = match v.value() {
                    Some(Value::Text { lang, .. }) => Some(lang),
                    _ => None,
                };
                *counts.entry(lang).or_default() += 1;
            }
            for (lang, count) in counts.into_iter().filter(|(_, n)| *n > 1) {
                let mut params = BTreeMap::from([
                    ("property", serde_json::json!(property)),
                    ("count", serde_json::json!(count)),
                ]);
                let message = match lang {
                    Some(lang) => {
                        params.insert("lang", serde_json::json!(lang.as_str()));
                        format!("{property} is expected once per language, got {count} in `{lang}`")
                    }
                    None => format!("{property} is expected once, got {count} values"),
                };
                self.warn(
                    base.to_owned(),
                    statement_id,
                    "too_many_values",
                    message,
                    params,
                );
            }
        }
        let Some(target) = &field.target else { return };
        let expected: BTreeSet<ItemId> = target.values().flatten().copied().collect();
        let expected_list: Vec<String> = expected.iter().map(ToString::to_string).collect();
        for (path, v) in values {
            let Some(Value::Item { value }) = v.value() else {
                continue;
            };
            match self.target_types.get(value) {
                Some(types) if !types.is_empty() => {
                    if types.is_disjoint(&expected) {
                        self.warn(
                            path,
                            statement_id,
                            "wrong_target_type",
                            format!(
                                "{value} is not of an expected type ({})",
                                expected_list.join(", ")
                            ),
                            BTreeMap::from([
                                ("id", serde_json::json!(value.to_string())),
                                ("expected", serde_json::json!(expected_list)),
                            ]),
                        );
                    }
                }
                _ => self.warn(
                    path,
                    statement_id,
                    "target_type_unknown",
                    format!("{value} has no type, so its type cannot be checked"),
                    BTreeMap::from([
                        ("id", serde_json::json!(value.to_string())),
                        ("expected", serde_json::json!(expected_list)),
                    ]),
                ),
            }
        }
    }
}

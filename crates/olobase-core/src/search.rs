//! The search document: what every search engine indexes for an entity.
//!
//! Engines differ in how they tokenize and rank, but they all index the same
//! content, built here. Normalized forms (`norm`) come from
//! [`lang::normalize`](crate::lang::normalize), so language-aware case
//! folding (Turkish `I → ı`) never depends on the engine.

use serde::Serialize;

use crate::lang::{LangTag, normalize};
use crate::model::{Datatype, Entity, EntityId, EntityKind, ItemId, PropertyId, Rank, Value};

/// One label, alias or description in one language.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchTerm {
    pub lang: LangTag,
    pub text: String,
    /// `text` normalized for `lang`.
    pub norm: String,
}

/// The searchable content of an entity.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchDoc {
    pub id: EntityId,
    pub kind: EntityKind,
    /// Properties and schemas.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Properties only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datatype: Option<Datatype>,
    pub labels: Vec<SearchTerm>,
    pub aliases: Vec<SearchTerm>,
    pub descriptions: Vec<SearchTerm>,
    /// Values of the type property in statements that are not deprecated.
    pub types: Vec<ItemId>,
    /// String and external-id values of statements that are not deprecated.
    pub values: Vec<String>,
}

fn term(lang: &LangTag, text: &str) -> SearchTerm {
    SearchTerm {
        lang: lang.clone(),
        text: text.to_owned(),
        norm: normalize(text, lang),
    }
}

/// Builds the search document of an entity. `type_property` is the
/// installation's type property (`instance_of`), if there is one.
pub fn search_doc(entity: &Entity, type_property: Option<PropertyId>) -> SearchDoc {
    let doc = &entity.doc;
    let labels = doc.labels.iter().map(|(l, t)| term(l, t)).collect();
    let descriptions = doc.descriptions.iter().map(|(l, t)| term(l, t)).collect();
    let aliases = doc
        .aliases
        .iter()
        .flat_map(|(l, list)| list.iter().map(move |t| term(l, t)))
        .collect();

    let mut types = Vec::new();
    let mut values = Vec::new();
    for (property, statements) in &doc.statements {
        for s in statements.iter().filter(|s| s.rank != Rank::Deprecated) {
            match s.value.value() {
                Some(Value::Item { value })
                    if Some(*property) == type_property && !types.contains(value) =>
                {
                    types.push(*value);
                }
                Some(Value::String { value } | Value::ExternalId { value })
                    if !values.contains(value) =>
                {
                    values.push(value.clone());
                }
                _ => {}
            }
        }
    }

    SearchDoc {
        id: entity.id,
        kind: doc.kind,
        key: doc.key.clone(),
        datatype: doc.datatype,
        labels,
        aliases,
        descriptions,
        types,
        values,
    }
}

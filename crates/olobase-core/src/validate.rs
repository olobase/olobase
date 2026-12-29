//! Validation (API reference: validate and errors).
//!
//! - **Layer 1, structure** ([`check_structure`]): everything that can be
//!   decided from the document alone: kind / datatype consistency, allowed
//!   languages, term rules and value formats (time, quantity bounds,
//!   coordinates, URLs).
//! - **Layer 2, references** ([`check_references`]): do the referenced
//!   properties and entities exist, does each value match its property's
//!   datatype, do the statement ids belong to the stored entity.
//!
//! Layer 2 needs data from outside. Core never asks for it; the server follows
//! "collect, fetch, validate":
//!
//! 1. **collect:** [`referenced_ids`] returns every property and entity id in
//!    the document;
//! 2. **fetch:** the server looks up properties in its cache and entities with
//!    a single query, and builds a [`Resolved`];
//! 3. **validate:** [`validate`] runs both layers, pure and synchronous.
//!
//! Validation does not stop at the first problem; it returns every violation
//! with its path in the document, e.g. `statements.P2[0].qualifiers.P3[0]`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::lang::{LangTag, normalize};
use crate::model::*;

/// Maximum length (in characters) of a label or description.
pub const MAX_TERM_LEN: usize = 250;
/// Maximum length (in characters) of a string-like value.
pub const MAX_STRING_LEN: usize = 1500;

/// Installation settings that structural validation depends on.
#[derive(Debug, Clone, Default)]
pub struct ValidationConfig {
    /// Accepted content languages. Empty means every well-formed tag is accepted.
    pub languages: BTreeSet<LangTag>,
}

impl ValidationConfig {
    fn accepts(&self, lang: &LangTag) -> bool {
        self.languages.is_empty() || self.languages.contains(lang)
    }
}

/// One violation, reported to the client as part of a 422 response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationError {
    /// Where in the document: `labels.tr`, `statements.P1[0].value`, …
    pub path: String,
    /// The id of the statement the violation is in, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement_id: Option<StatementId>,
    /// Machine-readable code, e.g. `invalid_time`.
    pub code: &'static str,
    /// Human-readable message (English; clients translate using `code` and `params`).
    pub message: String,
    /// Values a client needs to build its own message, e.g. `{ "max": 250 }`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<&'static str, serde_json::Value>,
}

/// Builds `params` from `(name, value)` pairs.
macro_rules! params {
    ($($k:literal => $v:expr),* $(,)?) => {
        BTreeMap::from([$(($k, serde_json::json!($v))),*])
    };
}

/// Runs the structural checks and returns every violation found.
pub fn check_structure(doc: &EntityDoc, config: &ValidationConfig) -> Vec<ValidationError> {
    let mut v = Checker {
        config,
        errors: Vec::new(),
        statement_id: None,
    };
    v.kind_and_datatype(doc);
    v.terms(doc);
    v.statements(doc);
    v.schema(doc);
    v.errors
}

struct Checker<'a> {
    config: &'a ValidationConfig,
    errors: Vec<ValidationError>,
    /// Id of the statement currently being checked.
    statement_id: Option<StatementId>,
}

impl Checker<'_> {
    fn error(&mut self, path: impl Into<String>, code: &'static str, message: impl Into<String>) {
        self.error_with(path, code, message, BTreeMap::new());
    }

    fn error_with(
        &mut self,
        path: impl Into<String>,
        code: &'static str,
        message: impl Into<String>,
        params: BTreeMap<&'static str, serde_json::Value>,
    ) {
        self.errors.push(ValidationError {
            path: path.into(),
            statement_id: self.statement_id,
            code,
            message: message.into(),
            params,
        });
    }

    // -- entity level --------------------------------------------------------

    fn kind_and_datatype(&mut self, doc: &EntityDoc) {
        match (doc.kind, doc.datatype) {
            (EntityKind::Property, None) => {
                self.error(
                    "datatype",
                    "missing_datatype",
                    "a property must have a datatype",
                );
            }
            (EntityKind::Item | EntityKind::Schema, Some(_)) => {
                self.error(
                    "datatype",
                    "unexpected_field",
                    "only properties have a datatype",
                );
            }
            _ => {}
        }
        // Properties and schemas are vocabulary: people find and read them by
        // name. Items may have no label (as in Wikibase; imports need this).
        if doc.kind != EntityKind::Item && doc.labels.is_empty() {
            self.error(
                "labels",
                "missing_label",
                "a property or schema must have a label in at least one language",
            );
        }
        if doc.kind != EntityKind::Item && doc.key.is_none() {
            self.error("key", "missing_key", "a property or schema must have a key");
        }
        if let Some(key) = &doc.key {
            if doc.kind == EntityKind::Item {
                self.error(
                    "key",
                    "unexpected_field",
                    "only properties and schemas have a key",
                );
            } else if !is_valid_key(key) {
                self.error(
                    "key",
                    "invalid_key",
                    "a key is 1-64 characters `a-z`, `0-9` and `_`, starts with a letter \
                     and does not look like an ID (`p12`, `e7`, `s3`)",
                );
            }
        }
        let is_external_id = doc.datatype == Some(Datatype::ExternalId);
        for (field, value) in [
            ("formatter_url", &doc.formatter_url),
            ("equivalent_iri", &doc.equivalent_iri),
        ] {
            let Some(value) = value else { continue };
            if !is_external_id {
                self.error(
                    field,
                    "unexpected_field",
                    format!("`{field}` is only allowed on external_id properties"),
                );
            } else if !value.contains("$1") || !is_http_url(&value.replace("$1", "x")) {
                self.error(
                    field,
                    "invalid_url_template",
                    format!("`{field}` must be an http(s) URL containing `$1`"),
                );
            }
        }
    }

    // -- terms ---------------------------------------------------------------

    fn terms(&mut self, doc: &EntityDoc) {
        for (field, map) in [("labels", &doc.labels), ("descriptions", &doc.descriptions)] {
            for (lang, text) in map {
                let path = format!("{field}.{lang}");
                self.language(&path, lang);
                self.term_text(&path, text);
            }
        }
        for (lang, aliases) in &doc.aliases {
            self.language(&format!("aliases.{lang}"), lang);
            let label = doc.labels.get(lang).map(|l| normalize(l, lang));
            let mut seen = HashSet::new();
            for (i, alias) in aliases.iter().enumerate() {
                let path = format!("aliases.{lang}[{i}]");
                self.term_text(&path, alias);
                let norm = normalize(alias, lang);
                if !seen.insert(norm.clone()) {
                    self.error(
                        &path,
                        "duplicate_alias",
                        format!("duplicate alias `{alias}`"),
                    );
                } else if label.as_deref() == Some(norm.as_str()) {
                    self.error(
                        &path,
                        "alias_equals_label",
                        "an alias must differ from the label",
                    );
                }
            }
        }
    }

    fn language(&mut self, path: &str, lang: &LangTag) {
        if !self.config.accepts(lang) {
            self.error_with(
                path,
                "language_not_allowed",
                format!("language `{lang}` is not enabled on this installation"),
                params! { "lang" => lang.as_str() },
            );
        }
    }

    fn term_text(&mut self, path: &str, text: &str) {
        if text.trim().is_empty() {
            self.error(path, "empty_text", "text must not be empty");
        } else if text.trim() != text {
            self.error(
                path,
                "surrounding_whitespace",
                "text must not start or end with whitespace",
            );
        }
        if text.chars().any(char::is_control) {
            self.error(
                path,
                "control_character",
                "text must not contain control characters",
            );
        }
        let len = text.chars().count();
        if len > MAX_TERM_LEN {
            self.error_with(
                path,
                "text_too_long",
                format!("text is {len} characters long, the maximum is {MAX_TERM_LEN}"),
                params! { "length" => len, "max" => MAX_TERM_LEN },
            );
        }
    }

    // -- statements ----------------------------------------------------------

    fn statements(&mut self, doc: &EntityDoc) {
        let mut ids = HashSet::new();
        for (property, statements) in &doc.statements {
            for (i, statement) in statements.iter().enumerate() {
                let base = format!("statements.{property}[{i}]");
                self.statement_id = statement.id;
                if let Some(id) = statement.id
                    && !ids.insert(id)
                {
                    self.error(
                        format!("{base}.id"),
                        "duplicate_statement_id",
                        "statement id is used more than once",
                    );
                }
                self.snak(&format!("{base}.value"), &statement.value);
                self.snak_map(&format!("{base}.qualifiers"), &statement.qualifiers);
                for (r, reference) in statement.references.iter().enumerate() {
                    let path = format!("{base}.references[{r}]");
                    if reference.is_empty() {
                        self.error(
                            &path,
                            "empty_reference",
                            "a reference must have at least one value",
                        );
                    }
                    self.snak_map(&path, reference);
                }
            }
        }
        self.statement_id = None;
    }

    fn snak_map(&mut self, base: &str, map: &BTreeMap<PropertyId, Vec<SnakValue>>) {
        for (property, values) in map {
            if values.is_empty() {
                self.error(
                    format!("{base}.{property}"),
                    "empty_list",
                    "list must not be empty",
                );
            }
            for (i, value) in values.iter().enumerate() {
                self.snak(&format!("{base}.{property}[{i}]"), value);
            }
        }
    }

    fn snak(&mut self, path: &str, snak: &SnakValue) {
        if let SnakValue::Value(value) = snak {
            self.value(path, value);
        }
    }

    // -- values --------------------------------------------------------------

    fn value(&mut self, path: &str, value: &Value) {
        match value {
            Value::Item { .. } | Value::Property { .. } => {}
            Value::String { value } | Value::ExternalId { value } => self.string_value(path, value),
            Value::Text { text, lang } => {
                self.language(path, lang);
                self.string_value(path, text);
            }
            Value::Url { value } => {
                self.string_value(path, value);
                if !is_http_url(value) {
                    self.error(
                        path,
                        "invalid_url",
                        "URL must start with http:// or https:// and contain no spaces",
                    );
                }
            }
            Value::Quantity { amount, bounds, .. } => {
                if let Some(b) = bounds
                    && !(b.lower <= *amount && *amount <= b.upper)
                {
                    self.error(
                        path,
                        "invalid_bounds",
                        format!(
                            "bounds must satisfy lower ≤ amount ≤ upper ({} ≤ {amount} ≤ {})",
                            b.lower, b.upper
                        ),
                    );
                }
            }
            Value::Time {
                value,
                precision,
                calendar,
            } => {
                if let Err(reason) = check_time(value, *precision, *calendar) {
                    self.error(
                        path,
                        "invalid_time",
                        format!("invalid time `{value}`: {reason}"),
                    );
                }
            }
            Value::GlobeCoordinate {
                lat,
                lon,
                precision,
                ..
            } => {
                if !(lat.is_finite() && (-90.0..=90.0).contains(lat)) {
                    self.error(
                        path,
                        "invalid_coordinate",
                        format!("latitude {lat} is outside −90…90"),
                    );
                }
                if !(lon.is_finite() && (-180.0..=180.0).contains(lon)) {
                    self.error(
                        path,
                        "invalid_coordinate",
                        format!("longitude {lon} is outside −180…180"),
                    );
                }
                if !(precision.is_finite() && *precision > 0.0) {
                    self.error(
                        path,
                        "invalid_coordinate",
                        "precision must be a positive number",
                    );
                }
            }
        }
    }

    fn string_value(&mut self, path: &str, value: &str) {
        if value.trim().is_empty() {
            self.error(path, "empty_text", "value must not be empty");
        } else if value.trim() != value {
            self.error(
                path,
                "surrounding_whitespace",
                "value must not start or end with whitespace",
            );
        }
        // PostgreSQL cannot store it.
        if value.contains('\0') {
            self.error(
                path,
                "control_character",
                "value must not contain the NUL character",
            );
        }
        let len = value.chars().count();
        if len > MAX_STRING_LEN {
            self.error_with(
                path,
                "text_too_long",
                format!("value is {len} characters long, the maximum is {MAX_STRING_LEN}"),
                params! { "length" => len, "max" => MAX_STRING_LEN },
            );
        }
    }
}

impl Checker<'_> {
    // -- schemas -------------------------------------------------------------

    fn schema(&mut self, doc: &EntityDoc) {
        if doc.kind != EntityKind::Schema {
            if doc.applies_to.is_some() {
                self.error(
                    "applies_to",
                    "unexpected_field",
                    "only schemas have `applies_to`",
                );
            }
            if !doc.fields.is_empty() {
                self.error("fields", "unexpected_field", "only schemas have `fields`");
            }
            if doc.include_subtypes {
                self.error(
                    "include_subtypes",
                    "unexpected_field",
                    "only schemas have `include_subtypes`",
                );
            }
            if !doc.languages.is_empty() {
                self.error(
                    "languages",
                    "unexpected_field",
                    "only schemas have `languages`",
                );
            }
            return;
        }
        if !doc.statements.is_empty() {
            self.error(
                "statements",
                "unexpected_field",
                "a schema has no statements",
            );
        }
        match &doc.applies_to {
            None => self.error(
                "applies_to",
                "missing_field",
                "a schema must say which items it applies to",
            ),
            Some(filter) => self.type_filter("applies_to", filter),
        }
        let mut seen = HashSet::new();
        for (i, lang) in doc.languages.iter().enumerate() {
            let path = format!("languages[{i}]");
            self.language(&path, lang);
            if !seen.insert(lang) {
                self.error(
                    path,
                    "duplicate_value",
                    format!("`{lang}` is listed more than once"),
                );
            }
        }
        self.schema_fields("fields", &doc.fields, true);
    }

    fn type_filter(&mut self, path: &str, filter: &TypeFilter) {
        if filter.len() != 1 {
            self.error(
                path,
                "invalid_type_filter",
                "give exactly one property: the type property, e.g. `instance_of`",
            );
        }
        for (property, items) in filter {
            let path = format!("{path}.{property}");
            if items.is_empty() {
                self.error(&path, "empty_list", "list must not be empty");
            }
            let mut seen = HashSet::new();
            for (i, item) in items.iter().enumerate() {
                if !seen.insert(item) {
                    self.error(
                        format!("{path}[{i}]"),
                        "duplicate_value",
                        format!("{item} is listed more than once"),
                    );
                }
            }
        }
    }

    fn schema_fields(&mut self, base: &str, fields: &[SchemaField], top: bool) {
        let mut seen = HashSet::new();
        for (i, field) in fields.iter().enumerate() {
            let path = format!("{base}[{i}]");
            if !seen.insert(field.property) {
                self.error_with(
                    format!("{path}.property"),
                    "duplicate_field",
                    format!("{} is listed more than once", field.property),
                    params! { "property" => field.property.to_string() },
                );
            }
            if let Some(target) = &field.target {
                if field.datatype == Datatype::Item {
                    self.type_filter(&format!("{path}.target"), target);
                } else {
                    self.error(
                        format!("{path}.target"),
                        "unexpected_field",
                        "`target` is only allowed on `item` fields",
                    );
                }
            }
            if field.reference && !top {
                self.error(
                    format!("{path}.reference"),
                    "unexpected_field",
                    "qualifiers have no references",
                );
            }
            if !field.qualifiers.is_empty() {
                if top {
                    self.schema_fields(&format!("{path}.qualifiers"), &field.qualifiers, false);
                } else {
                    self.error(
                        format!("{path}.qualifiers"),
                        "unexpected_field",
                        "qualifiers cannot have qualifiers",
                    );
                }
            }
        }
    }
}

/// Every field of a schema, qualifier fields included, with its path.
pub fn schema_fields(doc: &EntityDoc) -> Vec<(String, &SchemaField)> {
    let mut out = Vec::new();
    for (i, field) in doc.fields.iter().enumerate() {
        out.push((format!("fields[{i}]"), field));
        for (q, qualifier) in field.qualifiers.iter().enumerate() {
            out.push((format!("fields[{i}].qualifiers[{q}]"), qualifier));
        }
    }
    out
}

fn is_http_url(s: &str) -> bool {
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"));
    matches!(rest, Some(r) if !r.is_empty() && !r.starts_with('/'))
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

// ---------------------------------------------------------------------------
// Layer 2: references
// ---------------------------------------------------------------------------

/// Every id a document refers to ("collect").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefSet {
    /// Properties used as statement, qualifier or reference keys, and the
    /// properties a schema names.
    pub properties: BTreeSet<PropertyId>,
    /// Entities used as values: item and property values, quantity units,
    /// globes, and the types a schema names.
    pub entities: BTreeSet<EntityId>,
}

impl RefSet {
    /// Every referenced entity, keys included: the rows of `entity_link`.
    pub fn all(&self) -> BTreeSet<EntityId> {
        let mut all = self.entities.clone();
        all.extend(self.properties.iter().copied().map(EntityId::Property));
        all
    }
}

/// Collects every property and entity id in a document.
pub fn referenced_ids(doc: &EntityDoc) -> RefSet {
    fn snak(refs: &mut RefSet, s: &SnakValue) {
        match s.value() {
            Some(Value::Item { value }) => {
                refs.entities.insert((*value).into());
            }
            Some(Value::Property { value }) => {
                refs.entities.insert((*value).into());
            }
            Some(Value::Quantity { unit: Some(u), .. }) => {
                refs.entities.insert((*u).into());
            }
            Some(Value::GlobeCoordinate { globe: Some(g), .. }) => {
                refs.entities.insert((*g).into());
            }
            _ => {}
        }
    }
    fn snak_map(refs: &mut RefSet, map: &SnakMap) {
        for (property, values) in map {
            refs.properties.insert(*property);
            values.iter().for_each(|v| snak(refs, v));
        }
    }

    let mut refs = RefSet::default();
    let filters = doc.applies_to.iter().chain(
        schema_fields(doc)
            .into_iter()
            .filter_map(|(_, f)| f.target.as_ref()),
    );
    for filter in filters {
        for (property, items) in filter {
            refs.properties.insert(*property);
            refs.entities
                .extend(items.iter().map(|i| EntityId::Item(*i)));
        }
    }
    for (_, field) in schema_fields(doc) {
        refs.properties.insert(field.property);
    }
    for (property, statements) in &doc.statements {
        refs.properties.insert(*property);
        for statement in statements {
            snak(&mut refs, &statement.value);
            snak_map(&mut refs, &statement.qualifiers);
            statement
                .references
                .iter()
                .for_each(|r| snak_map(&mut refs, r));
        }
    }
    refs
}

/// What the server found for a [`RefSet`] ("fetch").
#[derive(Debug, Clone, Default)]
pub struct Resolved {
    /// Datatypes of the referenced properties that exist (from the property cache).
    pub properties: HashMap<PropertyId, Datatype>,
    /// Referenced entities that exist (one `WHERE id = ANY($1)` query).
    /// Properties found in `properties` count as existing even if absent here.
    pub entities: HashSet<EntityId>,
    /// For an update: the statements of the stored entity and their property.
    /// Empty when creating an entity.
    pub stored_statements: HashMap<StatementId, PropertyId>,
    /// The type property of the installation (`OLOBASE_TYPE_PROPERTY`), if it
    /// exists. Schemas select items by it.
    pub type_property: Option<PropertyId>,
}

impl Resolved {
    fn exists(&self, id: EntityId) -> bool {
        self.entities.contains(&id)
            || matches!(id, EntityId::Property(p) if self.properties.contains_key(&p))
    }
}

/// Runs both validation layers ("validate").
pub fn validate(
    doc: &EntityDoc,
    config: &ValidationConfig,
    resolved: &Resolved,
) -> Result<(), Vec<ValidationError>> {
    let mut errors = check_structure(doc, config);
    errors.extend(check_references(doc, resolved));
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Layer 2: checks a document against what the server found.
pub fn check_references(doc: &EntityDoc, resolved: &Resolved) -> Vec<ValidationError> {
    let config = ValidationConfig::default();
    let mut c = RefChecker {
        inner: Checker {
            config: &config,
            errors: Vec::new(),
            statement_id: None,
        },
        resolved,
    };
    for (property, statements) in &doc.statements {
        let base = format!("statements.{property}");
        let datatype = c.property(&base, *property);
        for (i, statement) in statements.iter().enumerate() {
            let base = format!("{base}[{i}]");
            c.inner.statement_id = statement.id;
            c.statement_id(&base, statement.id, *property);
            c.snak(&format!("{base}.value"), &statement.value, datatype);
            c.snak_map(&format!("{base}.qualifiers"), &statement.qualifiers);
            for (r, reference) in statement.references.iter().enumerate() {
                c.snak_map(&format!("{base}.references[{r}]"), reference);
            }
        }
        c.inner.statement_id = None;
    }
    if let Some(filter) = &doc.applies_to {
        c.type_filter("applies_to", filter);
    }
    for (path, field) in schema_fields(doc) {
        c.schema_field(&path, field);
    }
    c.inner.errors
}

struct RefChecker<'a> {
    inner: Checker<'a>,
    resolved: &'a Resolved,
}

impl RefChecker<'_> {
    /// Checks that a property used as a key exists; returns its datatype.
    fn property(&mut self, path: &str, property: PropertyId) -> Option<Datatype> {
        let datatype = self.resolved.properties.get(&property).copied();
        if datatype.is_none() {
            self.inner.error_with(
                path,
                "property_not_found",
                format!("property {property} does not exist"),
                params! { "id" => property.to_string() },
            );
        }
        datatype
    }

    fn type_filter(&mut self, path: &str, filter: &TypeFilter) {
        for (property, items) in filter {
            let path = format!("{path}.{property}");
            match self.resolved.type_property {
                Some(tp) if tp == *property => {}
                Some(tp) => self.inner.error_with(
                    &path,
                    "not_type_property",
                    format!("schemas select items by the type property {tp}"),
                    params! { "type_property" => tp.to_string() },
                ),
                None => self.inner.error(
                    &path,
                    "type_property_not_found",
                    "the type property of this installation does not exist yet",
                ),
            }
            for (i, item) in items.iter().enumerate() {
                let id = EntityId::Item(*item);
                if !self.resolved.exists(id) {
                    self.inner.error_with(
                        format!("{path}[{i}]"),
                        "entity_not_found",
                        format!("{id} does not exist"),
                        params! { "id" => id.to_string() },
                    );
                }
            }
        }
    }

    fn schema_field(&mut self, path: &str, field: &SchemaField) {
        let Some(actual) = self.property(&format!("{path}.property"), field.property) else {
            return;
        };
        if actual != field.datatype {
            self.inner.error_with(
                format!("{path}.type"),
                "datatype_mismatch",
                format!(
                    "{} is a `{}` property, not `{}`",
                    field.property,
                    snake(actual),
                    snake(field.datatype)
                ),
                params! { "expected" => snake(actual), "actual" => snake(field.datatype) },
            );
        }
        if let Some(target) = &field.target {
            self.type_filter(&format!("{path}.target"), target);
        }
    }

    fn statement_id(&mut self, base: &str, id: Option<StatementId>, property: PropertyId) {
        let Some(id) = id else { return };
        match self.resolved.stored_statements.get(&id) {
            None => self.inner.error(
                format!("{base}.id"),
                "unknown_statement_id",
                "statement id does not belong to this entity; omit `id` for new statements",
            ),
            Some(stored) if *stored != property => self.inner.error_with(
                format!("{base}.id"),
                "statement_property_changed",
                format!(
                    "statement belongs to {stored}; a statement cannot move to another property"
                ),
                params! { "stored_property" => stored.to_string() },
            ),
            Some(_) => {}
        }
    }

    fn snak_map(&mut self, base: &str, map: &SnakMap) {
        for (property, values) in map {
            let path = format!("{base}.{property}");
            let datatype = self.property(&path, *property);
            for (i, value) in values.iter().enumerate() {
                self.snak(&format!("{path}[{i}]"), value, datatype);
            }
        }
    }

    fn snak(&mut self, path: &str, snak: &SnakValue, datatype: Option<Datatype>) {
        // `somevalue` / `novalue` are valid for every datatype.
        let Some(value) = snak.value() else { return };
        if let Some(expected) = datatype {
            let actual = value.datatype();
            if actual != expected {
                self.inner.error_with(
                    path,
                    "datatype_mismatch",
                    format!(
                        "the property expects a `{}` value, got `{}`",
                        snake(expected),
                        snake(actual)
                    ),
                    params! { "expected" => snake(expected), "actual" => snake(actual) },
                );
            }
        }
        let targets: Vec<EntityId> = match value {
            Value::Item { value } => vec![(*value).into()],
            Value::Property { value } => vec![(*value).into()],
            Value::Quantity { unit: Some(u), .. } => vec![(*u).into()],
            Value::GlobeCoordinate { globe: Some(g), .. } => vec![(*g).into()],
            _ => vec![],
        };
        for target in targets {
            if !self.resolved.exists(target) {
                self.inner.error_with(
                    path,
                    "entity_not_found",
                    format!("{target} does not exist"),
                    params! { "id" => target.to_string() },
                );
            }
        }
    }
}

/// The JSON (snake_case) name of a serde enum variant.
fn snake<T: Serialize>(v: T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

/// Checks a time string against its precision.
///
/// The string has exactly the components the precision implies (ISO 8601,
/// at least four year digits, optional leading `-` for years before 1 CE in
/// astronomical numbering, where year `0000` is 1 BCE):
///
/// | precision            | form                       |
/// |----------------------|----------------------------|
/// | `year` and coarser   | `1843`, `-0500`, `-13800000000` |
/// | `month`              | `1815-12`                  |
/// | `day`                | `1815-12-10`               |
/// | `hour`               | `1815-12-10T14Z`           |
/// | `minute`             | `1815-12-10T14:30Z`        |
/// | `second`             | `1815-12-10T14:30:05Z`     |
pub fn check_time(value: &str, precision: TimePrecision, calendar: Calendar) -> Result<(), String> {
    let (negative, rest) = match value.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, value),
    };
    let (date, time) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };
    let mut parts = date.split('-');
    let year_str = parts.next().unwrap_or_default();
    let month_str = parts.next();
    let day_str = parts.next();
    if parts.next().is_some() {
        return Err("too many date components".into());
    }

    if year_str.len() < 4 || year_str.len() > 16 || !year_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("year must have 4 to 16 digits".into());
    }
    let year: i64 = year_str.parse().map_err(|_| "year is out of range")?;
    let year = if negative { -year } else { year };

    let expected = match precision {
        TimePrecision::Month => 2,
        TimePrecision::Day => 3,
        TimePrecision::Hour | TimePrecision::Minute | TimePrecision::Second => 4,
        _ => 1, // year or coarser
    };
    let given = 1
        + usize::from(month_str.is_some())
        + usize::from(day_str.is_some())
        + usize::from(time.is_some());
    if given != expected {
        return Err(format!(
            "precision `{}` needs the form {}",
            precision_name(precision),
            form(precision)
        ));
    }

    if let Some(m) = month_str {
        let month = two_digits(m)
            .filter(|m| (1..=12).contains(m))
            .ok_or("month must be 01–12")?;
        if let Some(d) = day_str {
            let max = days_in_month(year, month, calendar);
            two_digits(d)
                .filter(|d| (1..=max).contains(d))
                .ok_or_else(|| format!("day must be 01–{max:02} for this month"))?;
        }
    }

    if let Some(t) = time {
        let t = t.strip_suffix('Z').ok_or("time must end with `Z` (UTC)")?;
        let fields: Vec<&str> = t.split(':').collect();
        let wanted = match precision {
            TimePrecision::Hour => 1,
            TimePrecision::Minute => 2,
            _ => 3,
        };
        if fields.len() != wanted {
            return Err(format!(
                "precision `{}` needs the form {}",
                precision_name(precision),
                form(precision)
            ));
        }
        let limits = [23, 59, 59];
        for (f, max) in fields.iter().zip(limits) {
            two_digits(f)
                .filter(|n| *n <= max)
                .ok_or("time of day is out of range")?;
        }
    }
    Ok(())
}

fn two_digits(s: &str) -> Option<u32> {
    (s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn days_in_month(year: i64, month: u32, calendar: Calendar) -> u32 {
    let leap = match calendar {
        Calendar::Gregorian => {
            year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0)
        }
        Calendar::Julian => year.rem_euclid(4) == 0,
    };
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn precision_name(p: TimePrecision) -> String {
    snake(p)
}

fn form(p: TimePrecision) -> &'static str {
    match p {
        TimePrecision::Month => "YYYY-MM",
        TimePrecision::Day => "YYYY-MM-DD",
        TimePrecision::Hour => "YYYY-MM-DDThhZ",
        TimePrecision::Minute => "YYYY-MM-DDThh:mmZ",
        TimePrecision::Second => "YYYY-MM-DDThh:mm:ssZ",
        _ => "YYYY",
    }
}

/// A property or schema key: 1–64 characters `a-z`, `0-9`, `_`, starting with
/// a letter, and not shaped like an entity ID in lower case (`p12`, `e7`,
/// `s3`), so that keys and IDs can never be confused.
pub fn is_valid_key(key: &str) -> bool {
    let b = key.as_bytes();
    if b.is_empty() {
        return false;
    }
    let well_formed = b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_');
    let id_like =
        matches!(b[0], b'p' | b'e' | b's') && b.len() > 1 && b[1..].iter().all(u8::is_ascii_digit);
    well_formed && !id_like
}

/// Suggests a key from a property's labels: the English label if there is
/// one, otherwise the first, transliterated to `a-z0-9_`
/// (`"instance of"` → `instance_of`, `"doğum tarihi"` → `dogum_tarihi`).
/// `None` if no label gives a valid key (e.g. only non-Latin scripts). The
/// caller makes it unique.
pub fn suggest_key(labels: &BTreeMap<LangTag, String>) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    use unicode_normalization::char::is_combining_mark;

    let en: LangTag = "en".parse().ok()?;
    let label = labels.get(&en).or_else(|| labels.values().next())?;
    let mut out = String::new();
    for c in label.nfd().filter(|c| !is_combining_mark(*c)) {
        let mapped: &str = match c {
            'ı' | 'I' => "i",
            'ß' => "ss",
            'æ' | 'Æ' => "ae",
            'œ' | 'Œ' => "oe",
            'ø' | 'Ø' => "o",
            'đ' | 'Đ' => "d",
            'ł' | 'Ł' => "l",
            'þ' | 'Þ' => "th",
            _ => "",
        };
        if !mapped.is_empty() {
            out.push_str(mapped);
        } else if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let mut key = out.trim_matches('_').to_owned();
    if key.starts_with(|c: char| c.is_ascii_digit()) {
        key.insert_str(0, "p_");
    }
    key.truncate(56); // room for a `_123` suffix
    let key = key.trim_end_matches('_').to_owned();
    is_valid_key(&key).then_some(key)
}

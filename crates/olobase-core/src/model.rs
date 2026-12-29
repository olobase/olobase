//! Olobase data model and its JSON form.
//!
//! The JSON form (user guide: concepts/data-model and the API's value format):
//! statements and qualifiers are grouped by property, every value describes
//! itself with a `type` field, and `somevalue` / `novalue` are valid in every
//! value position.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::error::ParseError;
use crate::lang::LangTag;

// ---------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------

/// Parses `<prefix><n>` where `n` is a positive number without leading zeros.
fn parse_numbered(s: &str, prefix: char) -> Option<u64> {
    let digits = s.strip_prefix(prefix)?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

macro_rules! numbered_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal, $err:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u64);

        impl $name {
            /// Creates an id from its number. Returns `None` for 0.
            pub fn new(n: u64) -> Option<Self> {
                (n > 0).then_some(Self(n))
            }

            pub fn number(self) -> u64 {
                self.0
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                parse_numbered(s, $prefix)
                    .map(Self)
                    .ok_or_else(|| ParseError::$err(s.to_owned()))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

numbered_id!(
    /// Item id: `E42`. Sorted by number (`E2 < E10`).
    ItemId,
    'E',
    ItemId
);
numbered_id!(
    /// Property id: `P1`. Sorted by number (`P2 < P10`).
    PropertyId,
    'P',
    PropertyId
);
numbered_id!(
    /// Schema id: `S1`. Sorted by number (`S2 < S10`).
    SchemaId,
    'S',
    SchemaId
);

/// Any entity id: an item, a property or a schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntityId {
    Item(ItemId),
    Property(PropertyId),
    Schema(SchemaId),
}

impl EntityId {
    pub fn kind(self) -> EntityKind {
        match self {
            EntityId::Item(_) => EntityKind::Item,
            EntityId::Property(_) => EntityKind::Property,
            EntityId::Schema(_) => EntityKind::Schema,
        }
    }
}

impl From<ItemId> for EntityId {
    fn from(id: ItemId) -> Self {
        EntityId::Item(id)
    }
}

impl From<PropertyId> for EntityId {
    fn from(id: PropertyId) -> Self {
        EntityId::Property(id)
    }
}

impl From<SchemaId> for EntityId {
    fn from(id: SchemaId) -> Self {
        EntityId::Schema(id)
    }
}

impl FromStr for EntityId {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(id) = s.parse() {
            Ok(EntityId::Item(id))
        } else if let Ok(id) = s.parse() {
            Ok(EntityId::Property(id))
        } else if let Ok(id) = s.parse() {
            Ok(EntityId::Schema(id))
        } else {
            Err(ParseError::EntityId(s.to_owned()))
        }
    }
}

impl fmt::Display for EntityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EntityId::Item(id) => id.fmt(f),
            EntityId::Property(id) => id.fmt(f),
            EntityId::Schema(id) => id.fmt(f),
        }
    }
}

impl Serialize for EntityId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for EntityId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Statement id, assigned by the server (UUID).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StatementId(pub Uuid);

// ---------------------------------------------------------------------------
// Kinds and datatypes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Item,
    Property,
    /// What items of some types are expected to have (user guide: concepts/schemas).
    Schema,
}

/// Property datatype. Only Wikibase datatypes are allowed, so that the data
/// stays mappable to Wikibase without loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Datatype {
    Item,
    Property,
    String,
    /// Monolingual text.
    Text,
    ExternalId,
    Url,
    Quantity,
    Time,
    GlobeCoordinate,
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// Precision of a time value. Matches the 15 Wikibase precisions so that
/// time values map to Wikibase without loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimePrecision {
    BillionYears,
    HundredMillionYears,
    TenMillionYears,
    MillionYears,
    HundredThousandYears,
    TenThousandYears,
    Millennium,
    Century,
    Decade,
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Calendar {
    Gregorian,
    Julian,
}

/// Uncertainty interval of a quantity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub lower: Decimal,
    pub upper: Decimal,
}

/// A concrete value. Each variant is written in JSON with a `type` field, e.g.
/// `{ "type": "item", "value": "E5" }`.
///
/// Format checks (URL syntax, time string, coordinate ranges, bounds order)
/// belong to validation, not to parsing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Value {
    Item {
        value: ItemId,
    },
    Property {
        value: PropertyId,
    },
    String {
        value: String,
    },
    /// Monolingual text.
    Text {
        text: String,
        lang: LangTag,
    },
    ExternalId {
        value: String,
    },
    Url {
        value: String,
    },
    Quantity {
        /// Decimal, written as a JSON string to keep full precision.
        amount: Decimal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<ItemId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bounds: Option<Bounds>,
    },
    Time {
        /// ISO 8601-like time string, e.g. `1815-12-10` or `1843`; negative
        /// years are allowed (`-0500`).
        value: String,
        precision: TimePrecision,
        calendar: Calendar,
    },
    GlobeCoordinate {
        lat: f64,
        lon: f64,
        precision: f64,
        /// `None` means Earth; other celestial bodies are items.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        globe: Option<ItemId>,
    },
}

impl Value {
    /// The datatype a property must have to hold this value.
    pub fn datatype(&self) -> Datatype {
        match self {
            Value::Item { .. } => Datatype::Item,
            Value::Property { .. } => Datatype::Property,
            Value::String { .. } => Datatype::String,
            Value::Text { .. } => Datatype::Text,
            Value::ExternalId { .. } => Datatype::ExternalId,
            Value::Url { .. } => Datatype::Url,
            Value::Quantity { .. } => Datatype::Quantity,
            Value::Time { .. } => Datatype::Time,
            Value::GlobeCoordinate { .. } => Datatype::GlobeCoordinate,
        }
    }
}

/// The state of a value position (main value, qualifier, reference part).
///
/// In JSON, `SomeValue` is `{ "type": "somevalue" }`, `NoValue` is
/// `{ "type": "novalue" }`, and `Value(v)` is the value object itself.
#[derive(Debug, Clone, PartialEq)]
pub enum SnakValue {
    /// A normal value.
    Value(Value),
    /// A value exists but is unknown.
    SomeValue,
    /// There is no value.
    NoValue,
}

impl SnakValue {
    pub fn value(&self) -> Option<&Value> {
        match self {
            SnakValue::Value(v) => Some(v),
            SnakValue::SomeValue | SnakValue::NoValue => None,
        }
    }
}

impl From<Value> for SnakValue {
    fn from(v: Value) -> Self {
        SnakValue::Value(v)
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum SpecialSnak {
    SomeValue,
    NoValue,
}

impl Serialize for SnakValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            SnakValue::Value(v) => v.serialize(serializer),
            SnakValue::SomeValue => SpecialSnak::SomeValue.serialize(serializer),
            SnakValue::NoValue => SpecialSnak::NoValue.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SnakValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        // Look at `type` first so that errors name the actual problem
        // instead of "data did not match any variant".
        let raw = serde_json::Value::deserialize(deserializer)?;
        let ty = raw
            .get("type")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| D::Error::missing_field("type"))?;
        let special = match ty {
            "somevalue" => SnakValue::SomeValue,
            "novalue" => SnakValue::NoValue,
            _ => {
                return serde_json::from_value(raw)
                    .map(SnakValue::Value)
                    .map_err(D::Error::custom);
            }
        };
        // `somevalue` / `novalue` carry nothing but `type`.
        if let Some(extra) = raw
            .as_object()
            .and_then(|o| o.keys().find(|k| *k != "type"))
        {
            return Err(D::Error::custom(format_args!(
                "unknown field `{extra}` for `{ty}`"
            )));
        }
        Ok(special)
    }
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rank {
    Preferred,
    #[default]
    Normal,
    Deprecated,
}

/// Qualifiers, or one reference: values grouped by property.
pub type SnakMap = BTreeMap<PropertyId, Vec<SnakValue>>;

/// A statement. Its property is the key of the `statements` map it is in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Statement {
    /// `None` for a new statement: the client does not send an id, the
    /// server assigns one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<StatementId>,
    #[serde(default)]
    pub rank: Rank,
    pub value: SnakValue,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub qualifiers: SnakMap,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<SnakMap>,
}

// ---------------------------------------------------------------------------
// Entities
// ---------------------------------------------------------------------------

/// The editable content of an entity: what a client sends to create or
/// update it. Id and revision are managed by the server (see [`Entity`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityDoc {
    pub kind: EntityKind,
    /// Properties only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datatype: Option<Datatype>,
    /// Properties and schemas: a stable, language-independent name for
    /// programs, e.g. `instance_of` or `event`. Clients may write a property
    /// key instead of its ID wherever a property is named; the server stores
    /// IDs. Property keys and schema keys are separate namespaces.
    /// See [`is_valid_key`](crate::validate::is_valid_key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// External-id properties only, e.g. `https://www.wikidata.org/wiki/$1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formatter_url: Option<String>,
    /// External-id properties only, e.g. `http://www.wikidata.org/entity/$1`
    /// (produces `owl:sameAs` in RDF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equivalent_iri: Option<String>,
    /// Schemas only: the items the schema applies to, by type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<TypeFilter>,
    /// Schemas only: `applies_to` and the fields' `target` also match the
    /// subtypes of the types they list (by the subtype property, one per
    /// installation).
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_subtypes: bool,
    /// Schemas only: the languages a label is expected in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<LangTag>,
    /// Schemas only: the expected fields, in form order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<SchemaField>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<LangTag, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub descriptions: BTreeMap<LangTag, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<LangTag, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub statements: BTreeMap<PropertyId, Vec<Statement>>,
}

impl EntityDoc {
    /// A document of this kind with nothing in it.
    pub fn empty(kind: EntityKind) -> Self {
        Self {
            kind,
            datatype: None,
            key: None,
            formatter_url: None,
            equivalent_iri: None,
            applies_to: None,
            include_subtypes: false,
            languages: Vec::new(),
            fields: Vec::new(),
            labels: BTreeMap::new(),
            descriptions: BTreeMap::new(),
            aliases: BTreeMap::new(),
            statements: BTreeMap::new(),
        }
    }
}

/// Items by type: `{ "instance_of": ["E1", "E12"] }` matches items whose type
/// property (one per installation) has one of these values.
pub type TypeFilter = BTreeMap<PropertyId, Vec<ItemId>>;

/// One expected field of a schema. The rules never block a write; they
/// produce warnings (user guide: concepts/schemas).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaField {
    pub property: PropertyId,
    /// The datatype of the property (the same everywhere). Used to create
    /// the property when it does not exist yet.
    #[serde(rename = "type")]
    pub datatype: Datatype,
    /// At least one value is expected.
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    /// `false`: at most one value is expected (one per language for `text`).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub multiple: bool,
    /// Every value is expected to name its source (a reference). Not for
    /// qualifiers: they have no references of their own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reference: bool,
    /// `item` fields only: the expected types of the linked items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TypeFilter>,
    /// Expected qualifiers of each statement of this field (one level only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualifiers: Vec<SchemaField>,
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A stored entity: id, revision and content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub id: EntityId,
    pub rev: u64,
    #[serde(flatten)]
    pub doc: EntityDoc,
}

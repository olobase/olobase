//! RDF generation (user guide: sparql/rdf-vocabulary).
//!
//! An entity becomes the triples of its own named graph (`obe:E42`). The sync
//! worker sends them to QLever with a Graph Store `PUT` (N-Triples), the API
//! serves them as Turtle, and a full rebuild writes them as N-Quads.
//!
//! RDF is always generated from the stored entity (rule 1); generation is pure
//! and deterministic, so the same entity always gives the same triples.

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::lang::LangTag;
use crate::model::*;
use crate::validate::check_time;

// ---------------------------------------------------------------------------
// Vocabulary
// ---------------------------------------------------------------------------

/// The shared Olobase ontology (fixed for every installation).
pub const OB: &str = "https://olobase.org/ns#";
pub const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
pub const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
pub const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
pub const SKOS: &str = "http://www.w3.org/2004/02/skos/core#";
pub const SCHEMA: &str = "http://schema.org/";
pub const OWL: &str = "http://www.w3.org/2002/07/owl#";
pub const GEO: &str = "http://www.opengis.net/ont/geosparql#";

/// Installation-specific namespaces, all below `{BASE}`.
#[derive(Debug, Clone)]
pub struct Namespaces {
    /// `obe:` `{BASE}/entity/`
    pub entity: String,
    /// `obd:` `{BASE}/prop/direct/`
    pub direct: String,
    /// `obp:` `{BASE}/prop/`
    pub prop: String,
    /// `obv:` `{BASE}/prop/value/`
    pub value: String,
    /// `obq:` `{BASE}/prop/qualifier/`
    pub qualifier: String,
    /// `obr:` `{BASE}/prop/reference/`
    pub reference: String,
    /// `obs:` `{BASE}/statement/`
    pub statement: String,
    /// `obno:` `{BASE}/prop/novalue/`
    pub novalue: String,
    /// `obvn:` `{BASE}/prop/value-node/`: statement → value node (quantities)
    pub value_node: String,
    /// `obqn:` `{BASE}/prop/qualifier-node/`
    pub qualifier_node: String,
    /// `obrn:` `{BASE}/prop/reference-node/`
    pub reference_node: String,
}

impl Namespaces {
    /// `base` is the installation's base IRI, e.g. `https://data.example.org`.
    pub fn new(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            entity: format!("{base}/entity/"),
            direct: format!("{base}/prop/direct/"),
            prop: format!("{base}/prop/"),
            value: format!("{base}/prop/value/"),
            qualifier: format!("{base}/prop/qualifier/"),
            reference: format!("{base}/prop/reference/"),
            statement: format!("{base}/statement/"),
            novalue: format!("{base}/prop/novalue/"),
            value_node: format!("{base}/prop/value-node/"),
            qualifier_node: format!("{base}/prop/qualifier-node/"),
            reference_node: format!("{base}/prop/reference-node/"),
        }
    }

    /// `(prefix, namespace)` pairs for Turtle output, longest namespace first
    /// so that `obd:` wins over `obp:` when shortening IRIs.
    pub fn prefixes(&self) -> Vec<(&'static str, &str)> {
        let mut p = vec![
            ("ob", OB),
            ("obe", self.entity.as_str()),
            ("obd", self.direct.as_str()),
            ("obp", self.prop.as_str()),
            ("obv", self.value.as_str()),
            ("obq", self.qualifier.as_str()),
            ("obr", self.reference.as_str()),
            ("obs", self.statement.as_str()),
            ("obno", self.novalue.as_str()),
            ("obvn", self.value_node.as_str()),
            ("obqn", self.qualifier_node.as_str()),
            ("obrn", self.reference_node.as_str()),
            ("rdf", RDF),
            ("rdfs", RDFS),
            ("xsd", XSD),
            ("skos", SKOS),
            ("schema", SCHEMA),
            ("owl", OWL),
            ("geo", GEO),
        ];
        p.sort_by_key(|(_, ns)| std::cmp::Reverse(ns.len()));
        p
    }

    /// The IRI of an entity, which is also the name of its graph.
    pub fn entity_iri(&self, id: impl Into<EntityId>) -> String {
        format!("{}{}", self.entity, id.into())
    }
}

/// What RDF generation needs besides the entity itself.
#[derive(Debug, Clone)]
pub struct RdfContext {
    pub ns: Namespaces,
    /// `equivalent_iri` templates of external-id properties, from the
    /// property cache (`$1` is replaced by the value).
    pub equivalent_iris: HashMap<PropertyId, String>,
}

impl RdfContext {
    pub fn new(base: &str) -> Self {
        Self {
            ns: Namespaces::new(base),
            equivalent_iris: HashMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Terms and triples
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Term {
    Iri(String),
    /// Blank node label (without `_:`). Labels are unique across the whole
    /// installation (derived from statement ids), so N-Quads dumps of many
    /// graphs never merge blank nodes by accident.
    Blank(String),
    Literal {
        lexical: String,
        datatype: Option<String>,
        lang: Option<LangTag>,
    },
}

impl Term {
    fn iri(s: impl Into<String>) -> Self {
        Term::Iri(s.into())
    }

    fn string(s: &str) -> Self {
        Term::Literal {
            lexical: s.to_owned(),
            datatype: None,
            lang: None,
        }
    }

    fn typed(s: impl Into<String>, datatype: &str) -> Self {
        Term::Literal {
            lexical: s.into(),
            datatype: Some(format!("{XSD}{datatype}")),
            lang: None,
        }
    }

    fn lang(s: &str, lang: &LangTag) -> Self {
        Term::Literal {
            lexical: s.to_owned(),
            datatype: None,
            lang: Some(lang.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Triple {
    pub subject: Term,
    pub predicate: String,
    pub object: Term,
}

// ---------------------------------------------------------------------------
// Entity → triples
// ---------------------------------------------------------------------------

/// Generates the triples of an entity's named graph.
pub fn entity_triples(entity: &Entity, ctx: &RdfContext) -> Vec<Triple> {
    let mut g = Gen {
        ctx,
        out: Vec::new(),
    };
    let subject = Term::iri(ctx.ns.entity_iri(entity.id));
    let doc = &entity.doc;

    let class = match doc.kind {
        EntityKind::Item => "Item",
        EntityKind::Property => "Property",
        EntityKind::Schema => "Schema",
    };
    g.add(
        &subject,
        &format!("{RDF}type"),
        Term::iri(format!("{OB}{class}")),
    );
    if let Some(dt) = doc.datatype {
        g.add(
            &subject,
            &format!("{OB}datatype"),
            Term::iri(format!("{OB}{}", datatype_class(dt))),
        );
    }
    if let Some(key) = &doc.key {
        g.add(&subject, &format!("{OB}key"), Term::string(key));
    }

    for (lang, text) in &doc.labels {
        g.add(&subject, &format!("{RDFS}label"), Term::lang(text, lang));
    }
    for (lang, text) in &doc.descriptions {
        g.add(
            &subject,
            &format!("{SCHEMA}description"),
            Term::lang(text, lang),
        );
    }
    for (lang, aliases) in &doc.aliases {
        for alias in aliases {
            g.add(
                &subject,
                &format!("{SKOS}altLabel"),
                Term::lang(alias, lang),
            );
        }
    }

    g.schema(&subject, entity.id, doc);

    for (property, statements) in &doc.statements {
        // Direct edges: preferred statements if any, otherwise normal ones.
        let best = if statements.iter().any(|s| s.rank == Rank::Preferred) {
            Rank::Preferred
        } else {
            Rank::Normal
        };
        for (i, statement) in statements.iter().enumerate() {
            let node = g.statement_node(entity.id, *property, i, statement);
            g.add(
                &subject,
                &format!("{}{property}", ctx.ns.prop),
                node.clone(),
            );
            g.statement(&node, *property, statement);
            if statement.rank == best {
                g.direct(&subject, &node, *property, &statement.value);
            }
            if statement.rank != Rank::Deprecated {
                g.same_as(&subject, *property, &statement.value);
            }
        }
    }
    g.out
}

struct Gen<'a> {
    ctx: &'a RdfContext,
    out: Vec<Triple>,
}

impl Gen<'_> {
    fn add(&mut self, subject: &Term, predicate: &str, object: Term) {
        self.out.push(Triple {
            subject: subject.clone(),
            predicate: predicate.to_owned(),
            object,
        });
    }

    /// A schema: `ob:appliesTo` types and one blank node per field
    /// (`ob:field`, ordered by `ob:order`; qualifier fields by `ob:qualifier`).
    fn schema(&mut self, subject: &Term, id: EntityId, doc: &EntityDoc) {
        if let Some(filter) = &doc.applies_to {
            self.type_filter(subject, &format!("{OB}appliesTo"), filter);
        }
        if doc.include_subtypes {
            self.add(
                subject,
                &format!("{OB}includeSubtypes"),
                Term::typed("true", "boolean"),
            );
        }
        for lang in &doc.languages {
            self.add(
                subject,
                &format!("{OB}language"),
                Term::typed(lang.as_str(), "language"),
            );
        }
        for (i, field) in doc.fields.iter().enumerate() {
            let node = Term::Blank(format!("{id}-f{i}"));
            self.add(subject, &format!("{OB}field"), node.clone());
            self.schema_field(&node, field, i);
            for (q, qualifier) in field.qualifiers.iter().enumerate() {
                let qnode = Term::Blank(format!("{id}-f{i}q{q}"));
                self.add(&node, &format!("{OB}qualifier"), qnode.clone());
                self.schema_field(&qnode, qualifier, q);
            }
        }
    }

    fn schema_field(&mut self, node: &Term, field: &SchemaField, order: usize) {
        self.add(
            node,
            &format!("{OB}property"),
            Term::iri(self.ctx.ns.entity_iri(field.property)),
        );
        self.add(
            node,
            &format!("{OB}datatype"),
            Term::iri(format!("{OB}{}", datatype_class(field.datatype))),
        );
        self.add(
            node,
            &format!("{OB}order"),
            Term::typed(order.to_string(), "integer"),
        );
        self.add(
            node,
            &format!("{OB}required"),
            Term::typed(field.required.to_string(), "boolean"),
        );
        self.add(
            node,
            &format!("{OB}multiple"),
            Term::typed(field.multiple.to_string(), "boolean"),
        );
        if field.reference {
            self.add(
                node,
                &format!("{OB}referenceExpected"),
                Term::typed("true", "boolean"),
            );
        }
        if let Some(target) = &field.target {
            self.type_filter(node, &format!("{OB}target"), target);
        }
    }

    /// Types are listed as items; the type property is fixed per installation.
    fn type_filter(&mut self, subject: &Term, predicate: &str, filter: &TypeFilter) {
        for item in filter.values().flatten() {
            self.add(subject, predicate, Term::iri(self.ctx.ns.entity_iri(*item)));
        }
    }

    /// `obs:<uuid>`; a statement without an id (not yet stored) gets a blank node.
    fn statement_node(
        &self,
        entity: EntityId,
        property: PropertyId,
        i: usize,
        s: &Statement,
    ) -> Term {
        match s.id {
            Some(id) => Term::iri(format!("{}{}", self.ctx.ns.statement, id.0)),
            None => Term::Blank(format!("{entity}-{property}-{i}")),
        }
    }

    /// A stable blank-node label scoped to a statement node.
    fn blank(&self, node: &Term, suffix: &str) -> Term {
        let scope = match node {
            Term::Iri(iri) => iri.rsplit('/').next().unwrap_or_default().replace('-', ""),
            Term::Blank(b) => b.clone(),
            Term::Literal { .. } => unreachable!("statement nodes are never literals"),
        };
        Term::Blank(format!("s{scope}{suffix}"))
    }

    fn statement(&mut self, node: &Term, property: PropertyId, s: &Statement) {
        let ns = &self.ctx.ns;
        self.add(
            node,
            &format!("{RDF}type"),
            Term::iri(format!("{OB}Statement")),
        );
        let rank = match s.rank {
            Rank::Preferred => "PreferredRank",
            Rank::Normal => "NormalRank",
            Rank::Deprecated => "DeprecatedRank",
        };
        self.add(node, &format!("{OB}rank"), Term::iri(format!("{OB}{rank}")));

        let value_pred = format!("{}{property}", ns.value);
        let node_pred = format!("{}{property}", ns.value_node);
        self.snak(node, (&value_pred, &node_pred), property, &s.value, "v");

        for (q, values) in &s.qualifiers {
            let pred = format!("{}{q}", ns.qualifier);
            let node_pred = format!("{}{q}", ns.qualifier_node);
            for (i, v) in values.iter().enumerate() {
                self.snak(node, (&pred, &node_pred), *q, v, &format!("q{q}x{i}"));
            }
        }
        for (r, reference) in s.references.iter().enumerate() {
            let ref_node = self.blank(node, &format!("r{r}"));
            self.add(node, &format!("{OB}reference"), ref_node.clone());
            for (p, values) in reference {
                let pred = format!("{}{p}", ns.reference);
                let node_pred = format!("{}{p}", ns.reference_node);
                for (i, v) in values.iter().enumerate() {
                    self.snak(
                        &ref_node,
                        (&pred, &node_pred),
                        *p,
                        v,
                        &format!("r{r}p{p}x{i}"),
                    );
                }
            }
        }
    }

    /// One value position: a value, an unknown value (blank node) or "no
    /// value" (`subject a obno:P`). `predicates` are the simple-value
    /// predicate (`obv:P5`) and the value-node predicate (`obvn:P5`).
    fn snak(
        &mut self,
        subject: &Term,
        (predicate, node_predicate): (&str, &str),
        property: PropertyId,
        snak: &SnakValue,
        tag: &str,
    ) {
        match snak {
            SnakValue::Value(v) => {
                let object = self.value(v);
                self.add(subject, predicate, object);
                if let Value::Quantity { .. } = v {
                    let node = match subject {
                        Term::Blank(b) => Term::Blank(format!("{b}{tag}n")),
                        _ => self.blank(subject, &format!("{tag}n")),
                    };
                    self.add(subject, node_predicate, node.clone());
                    self.value_node(&node, v);
                }
            }
            SnakValue::SomeValue => {
                let blank = match subject {
                    Term::Blank(b) => Term::Blank(format!("{b}{tag}")),
                    _ => self.blank(subject, tag),
                };
                self.add(subject, predicate, blank);
            }
            SnakValue::NoValue => {
                let class = format!("{}{property}", self.ctx.ns.novalue);
                self.add(subject, &format!("{RDF}type"), Term::iri(class));
            }
        }
    }

    /// The full value of a quantity: amount, unit and bounds, which the
    /// simple value (a plain decimal) leaves out.
    fn value_node(&mut self, node: &Term, v: &Value) {
        let Value::Quantity {
            amount,
            unit,
            bounds,
        } = v
        else {
            return;
        };
        let ns_entity = |id: ItemId| Term::iri(self.ctx.ns.entity_iri(id));
        let unit = unit.map(ns_entity);
        self.add(
            node,
            &format!("{RDF}type"),
            Term::iri(format!("{OB}QuantityValue")),
        );
        let dec = |d: &rust_decimal::Decimal| Term::typed(d.normalize().to_string(), "decimal");
        self.add(node, &format!("{OB}amount"), dec(amount));
        if let Some(u) = unit {
            self.add(node, &format!("{OB}unit"), u);
        }
        if let Some(b) = bounds {
            self.add(node, &format!("{OB}lowerBound"), dec(&b.lower));
            self.add(node, &format!("{OB}upperBound"), dec(&b.upper));
        }
    }

    fn direct(&mut self, subject: &Term, node: &Term, property: PropertyId, value: &SnakValue) {
        let pred = format!("{}{property}", self.ctx.ns.direct);
        match value {
            SnakValue::Value(v) => {
                let object = self.value(v);
                self.add(subject, &pred, object);
            }
            SnakValue::SomeValue => {
                let blank = self.blank(node, "d");
                self.add(subject, &pred, blank);
            }
            SnakValue::NoValue => {
                let class = format!("{}{property}", self.ctx.ns.novalue);
                self.add(subject, &format!("{RDF}type"), Term::iri(class));
            }
        }
    }

    fn same_as(&mut self, subject: &Term, property: PropertyId, value: &SnakValue) {
        if let (Some(Value::ExternalId { value }), Some(template)) =
            (value.value(), self.ctx.equivalent_iris.get(&property))
        {
            let iri = template.replace("$1", &percent_encode_iri_component(value));
            self.add(subject, &format!("{OWL}sameAs"), Term::iri(iri));
        }
    }

    fn value(&self, v: &Value) -> Term {
        let ns = &self.ctx.ns;
        match v {
            Value::Item { value } => Term::iri(ns.entity_iri(*value)),
            Value::Property { value } => Term::iri(ns.entity_iri(*value)),
            Value::String { value } | Value::ExternalId { value } => Term::string(value),
            Value::Text { text, lang } => Term::lang(text, lang),
            Value::Url { value } => Term::iri(value.clone()),
            Value::Quantity { amount, .. } => {
                Term::typed(amount.normalize().to_string(), "decimal")
            }
            Value::Time {
                value,
                precision,
                calendar,
            } => time_literal(value, *precision, *calendar),
            Value::GlobeCoordinate {
                lat, lon, globe, ..
            } => {
                let point = format!("Point({lon} {lat})");
                let wkt = match globe {
                    Some(g) => format!("<{}> {point}", ns.entity_iri(*g)),
                    None => point,
                };
                Term::Literal {
                    lexical: wkt,
                    datatype: Some(format!("{GEO}wktLiteral")),
                    lang: None,
                }
            }
        }
    }
}

fn datatype_class(dt: Datatype) -> &'static str {
    match dt {
        Datatype::Item => "Item",
        Datatype::Property => "Property",
        Datatype::String => "String",
        Datatype::Text => "Text",
        Datatype::ExternalId => "ExternalId",
        Datatype::Url => "Url",
        Datatype::Quantity => "Quantity",
        Datatype::Time => "Time",
        Datatype::GlobeCoordinate => "GlobeCoordinate",
    }
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

/// Maps a time value to an XSD literal by precision:
/// year and coarser → `xsd:gYear`, month → `xsd:gYearMonth`, day → `xsd:date`,
/// hour / minute / second → `xsd:dateTime`.
///
/// XSD dates are proleptic Gregorian, so Julian dates with day precision or
/// finer are converted to the Gregorian calendar (as Wikidata does for simple
/// values). Year and month values are kept as written. Years use
/// astronomical numbering (XSD 1.1: `0000` = 1 BCE).
fn time_literal(value: &str, precision: TimePrecision, calendar: Calendar) -> Term {
    // Stored entities are validated; fall back to a plain string otherwise.
    if check_time(value, precision, calendar).is_err() {
        return Term::string(value);
    }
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
    let month = parts.next().and_then(|m| m.parse::<u32>().ok());
    let day = parts.next().and_then(|d| d.parse::<u32>().ok());

    let sign = if negative { "-" } else { "" };
    match (month, day) {
        (None, _) => Term::typed(format!("{sign}{year_str}"), "gYear"),
        (Some(m), None) => Term::typed(format!("{sign}{year_str}-{m:02}"), "gYearMonth"),
        (Some(m), Some(d)) => {
            let year: i64 = year_str.parse().unwrap_or(0) * if negative { -1 } else { 1 };
            let (y, m, d) = match calendar {
                Calendar::Gregorian => (year, m, d),
                Calendar::Julian => julian_to_gregorian(year, m, d),
            };
            let date = format!("{}-{m:02}-{d:02}", format_year(y));
            match time {
                None => Term::typed(date, "date"),
                Some(t) => {
                    let t = t.trim_end_matches('Z');
                    let mut fields = t.split(':');
                    let h = fields.next().unwrap_or("00");
                    let min = fields.next().unwrap_or("00");
                    let s = fields.next().unwrap_or("00");
                    Term::typed(format!("{date}T{h}:{min}:{s}Z"), "dateTime")
                }
            }
        }
    }
}

fn format_year(y: i64) -> String {
    if y < 0 {
        format!("-{:04}", -y)
    } else {
        format!("{y:04}")
    }
}

/// Converts a Julian calendar date to the proleptic Gregorian calendar via the
/// Julian Day Number (astronomical year numbering).
fn julian_to_gregorian(year: i64, month: u32, day: u32) -> (i64, u32, u32) {
    let (m, d) = (i64::from(month), i64::from(day));
    // Julian calendar date → JDN.
    let a = (14 - m).div_euclid(12);
    let y = year + 4800 - a;
    let mm = m + 12 * a - 3;
    let jdn = d + (153 * mm + 2).div_euclid(5) + 365 * y + y.div_euclid(4) - 32083;
    // JDN → Gregorian calendar date.
    let a = jdn + 32044;
    let b = (4 * a + 3).div_euclid(146_097);
    let c = a - 146_097 * b / 4;
    let d2 = (4 * c + 3).div_euclid(1461);
    let e = c - 1461 * d2 / 4;
    let m2 = (5 * e + 2).div_euclid(153);
    let day = e - (153 * m2 + 2).div_euclid(5) + 1;
    let month = m2 + 3 - 12 * (m2 / 10);
    let year = 100 * b + d2 - 4800 + m2 / 10;
    (year, month as u32, day as u32)
}

// ---------------------------------------------------------------------------
// Serialisation
// ---------------------------------------------------------------------------

/// Characters not allowed in an N-Triples / Turtle IRI are percent-encoded.
fn escape_iri(iri: &str) -> String {
    let mut out = String::with_capacity(iri.len());
    for c in iri.chars() {
        match c {
            '<' | '>' | '"' | '{' | '}' | '|' | '^' | '`' | '\\' | ' ' | '\0'..='\x1f' => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    let _ = write!(out, "%{b:02X}");
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Encodes a value for use inside an IRI path segment (external ids in
/// `equivalent_iri` templates).
fn percent_encode_iri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn escape_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn write_term(out: &mut String, t: &Term, short: &dyn Fn(&str) -> Option<String>) {
    match t {
        Term::Iri(iri) => match short(iri) {
            Some(s) => out.push_str(&s),
            None => {
                let _ = write!(out, "<{}>", escape_iri(iri));
            }
        },
        Term::Blank(b) => {
            let _ = write!(out, "_:{b}");
        }
        Term::Literal {
            lexical,
            datatype,
            lang,
        } => {
            let _ = write!(out, "\"{}\"", escape_literal(lexical));
            if let Some(lang) = lang {
                let _ = write!(out, "@{lang}");
            } else if let Some(dt) = datatype {
                out.push_str("^^");
                write_term(out, &Term::Iri(dt.clone()), short);
            }
        }
    }
}

/// N-Triples (also valid Turtle): one triple per line. Used for Graph Store
/// `PUT` requests to QLever.
pub fn to_ntriples(triples: &[Triple]) -> String {
    let mut out = String::new();
    for t in triples {
        write_term(&mut out, &t.subject, &|_| None);
        let _ = write!(out, " <{}> ", escape_iri(&t.predicate));
        write_term(&mut out, &t.object, &|_| None);
        out.push_str(" .\n");
    }
    out
}

/// N-Quads with every triple in `graph`. Used for full rebuild dumps.
pub fn to_nquads(triples: &[Triple], graph: &str) -> String {
    let mut out = String::new();
    let graph = escape_iri(graph);
    for t in triples {
        write_term(&mut out, &t.subject, &|_| None);
        let _ = write!(out, " <{}> ", escape_iri(&t.predicate));
        write_term(&mut out, &t.object, &|_| None);
        let _ = writeln!(out, " <{graph}> .");
    }
    out
}

/// Readable Turtle with prefixes, triples grouped by subject. Used by
/// `GET /entities/{id}.ttl`.
pub fn to_turtle(triples: &[Triple], ns: &Namespaces) -> String {
    let prefixes = ns.prefixes();
    let short = |iri: &str| -> Option<String> {
        prefixes.iter().find_map(|(p, base)| {
            let local = iri.strip_prefix(base)?;
            is_pn_local(local).then(|| format!("{p}:{local}"))
        })
    };

    let mut out = String::new();
    let mut used: Vec<(&str, &str)> = prefixes
        .iter()
        .filter(|(_, base)| {
            triples.iter().any(|t| {
                [&t.subject, &t.object]
                    .iter()
                    .any(|term| term_uses(term, base))
                    || t.predicate.starts_with(base)
            })
        })
        .copied()
        .collect();
    used.sort();
    for (p, base) in used {
        let _ = writeln!(out, "@prefix {p}: <{base}> .");
    }

    // Group by subject, keeping subjects in order of first appearance (the
    // entity first, then its statements).
    let mut order: Vec<&Term> = Vec::new();
    let mut groups: HashMap<&Term, Vec<&Triple>> = HashMap::new();
    for t in triples {
        groups
            .entry(&t.subject)
            .or_insert_with(|| {
                order.push(&t.subject);
                Vec::new()
            })
            .push(t);
    }

    let mut current: Option<&Term> = None;
    for t in order.iter().flat_map(|s| &groups[s]) {
        if current == Some(&t.subject) {
            out.push_str(" ;\n    ");
        } else {
            if current.is_some() {
                out.push_str(" .\n");
            }
            out.push('\n');
            write_term(&mut out, &t.subject, &short);
            out.push(' ');
            current = Some(&t.subject);
        }
        if t.predicate == format!("{RDF}type") {
            out.push('a');
        } else {
            write_term(&mut out, &Term::Iri(t.predicate.clone()), &short);
        }
        out.push(' ');
        write_term(&mut out, &t.object, &short);
    }
    if current.is_some() {
        out.push_str(" .\n");
    }
    out
}

fn term_uses(t: &Term, base: &str) -> bool {
    match t {
        Term::Iri(i) => i.starts_with(base),
        Term::Literal {
            datatype: Some(dt), ..
        } => dt.starts_with(base),
        _ => false,
    }
}

/// Conservative check for a Turtle local name (letters, digits, `_`, `-`; not
/// ending with `.`), so that shortened names always parse.
fn is_pn_local(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Subjects in order of first appearance (the entity first), each with its
/// triples.
fn group_by_subject(triples: &[Triple]) -> Vec<(&Term, Vec<&Triple>)> {
    let mut order: Vec<&Term> = Vec::new();
    let mut groups: HashMap<&Term, Vec<&Triple>> = HashMap::new();
    for t in triples {
        groups
            .entry(&t.subject)
            .or_insert_with(|| {
                order.push(&t.subject);
                Vec::new()
            })
            .push(t);
    }
    order
        .into_iter()
        .map(|s| (s, groups.remove(s).unwrap_or_default()))
        .collect()
}

// ---------------------------------------------------------------------------
// RDF/XML
// ---------------------------------------------------------------------------

/// RDF/XML: one `rdf:Description` per subject. Predicates are written with
/// the installation's prefixes; a predicate no prefix covers gets its own
/// `nsN` namespace (split after the last `#` or `/`).
pub fn to_rdfxml(triples: &[Triple], ns: &Namespaces) -> String {
    let prefixes = ns.prefixes();
    let mut extra: Vec<String> = Vec::new();
    // (prefix, namespace) of every predicate, in order.
    let mut qname = |iri: &str| -> (String, String) {
        if let Some((p, base)) = prefixes
            .iter()
            .find(|(_, base)| iri.strip_prefix(*base).is_some_and(is_xml_local))
        {
            return (p.to_string(), iri[base.len()..].to_owned());
        }
        let cut = iri.rfind(['#', '/']).map_or(0, |i| i + 1);
        let (base, local) = iri.split_at(cut);
        let n = match extra.iter().position(|b| b == base) {
            Some(n) => n,
            None => {
                extra.push(base.to_owned());
                extra.len() - 1
            }
        };
        (format!("ns{n}"), local.to_owned())
    };

    let mut body = String::new();
    let mut used: Vec<&str> = vec!["rdf"];
    for (subject, group) in group_by_subject(triples) {
        match subject {
            Term::Iri(i) => {
                let _ = writeln!(body, "  <rdf:Description rdf:about=\"{}\">", xml_escape(i));
            }
            Term::Blank(b) => {
                let _ = writeln!(body, "  <rdf:Description rdf:nodeID=\"{}\">", xml_escape(b));
            }
            Term::Literal { .. } => continue,
        }
        for t in group {
            let (p, local) = qname(&t.predicate);
            if let Some((name, _)) = prefixes.iter().find(|(n, _)| *n == p)
                && !used.contains(name)
            {
                used.push(name);
            }
            let tag = format!("{p}:{local}");
            match &t.object {
                Term::Iri(i) => {
                    let _ = writeln!(body, "    <{tag} rdf:resource=\"{}\"/>", xml_escape(i));
                }
                Term::Blank(b) => {
                    let _ = writeln!(body, "    <{tag} rdf:nodeID=\"{}\"/>", xml_escape(b));
                }
                Term::Literal {
                    lexical,
                    datatype,
                    lang,
                } => {
                    let attr = match (datatype, lang) {
                        (_, Some(l)) => format!(" xml:lang=\"{}\"", xml_escape(l.as_str())),
                        (Some(dt), None) => format!(" rdf:datatype=\"{}\"", xml_escape(dt)),
                        (None, None) => String::new(),
                    };
                    let _ = writeln!(body, "    <{tag}{attr}>{}</{tag}>", xml_escape(lexical));
                }
            }
        }
        body.push_str("  </rdf:Description>\n");
    }

    let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<rdf:RDF");
    let mut decl: Vec<(String, String)> = prefixes
        .iter()
        .filter(|(p, _)| used.contains(p))
        .map(|(p, b)| (p.to_string(), b.to_string()))
        .collect();
    decl.sort();
    decl.extend(
        extra
            .iter()
            .enumerate()
            .map(|(n, b)| (format!("ns{n}"), b.clone())),
    );
    for (p, base) in decl {
        let _ = write!(out, "\n    xmlns:{p}=\"{}\"", xml_escape(&base));
    }
    out.push_str(">\n");
    out.push_str(&body);
    out.push_str("</rdf:RDF>\n");
    out
}

/// A safe XML local name: starts with a letter or `_`, then letters,
/// digits, `_`, `-`, `.`.
fn is_xml_local(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// JSON-LD
// ---------------------------------------------------------------------------

/// JSON-LD with a `@context` of the installation's prefixes and one node per
/// subject in `@graph`. Every value is an array of value objects (`@id`,
/// or `@value` with `@type` / `@language`), so the shape does not depend on
/// the number of values; `rdf:type` becomes `@type`.
pub fn to_jsonld(triples: &[Triple], ns: &Namespaces) -> serde_json::Value {
    use serde_json::{Map, Value as J, json};
    let prefixes = ns.prefixes();
    let short = |iri: &str| -> String {
        prefixes
            .iter()
            .find_map(|(p, base)| {
                let local = iri.strip_prefix(base)?;
                is_pn_local(local).then(|| format!("{p}:{local}"))
            })
            .unwrap_or_else(|| iri.to_owned())
    };
    let node_id = |t: &Term| -> String {
        match t {
            Term::Iri(i) => short(i),
            Term::Blank(b) => format!("_:{b}"),
            Term::Literal { .. } => String::new(),
        }
    };

    let rdf_type = format!("{RDF}type");
    let mut graph = Vec::new();
    for (subject, group) in group_by_subject(triples) {
        let mut node = Map::new();
        node.insert("@id".into(), J::String(node_id(subject)));
        for t in group {
            if t.predicate == rdf_type
                && let Term::Iri(class) = &t.object
            {
                let types = node.entry("@type").or_insert_with(|| json!([]));
                if let J::Array(a) = types {
                    a.push(J::String(short(class)));
                }
                continue;
            }
            let value = match &t.object {
                Term::Literal {
                    lexical,
                    datatype,
                    lang,
                } => {
                    let mut v = Map::new();
                    v.insert("@value".into(), J::String(lexical.clone()));
                    if let Some(l) = lang {
                        v.insert("@language".into(), J::String(l.as_str().to_owned()));
                    } else if let Some(dt) = datatype {
                        v.insert("@type".into(), J::String(short(dt)));
                    }
                    J::Object(v)
                }
                other => json!({ "@id": node_id(other) }),
            };
            let values = node.entry(short(&t.predicate)).or_insert_with(|| json!([]));
            if let J::Array(a) = values {
                a.push(value);
            }
        }
        graph.push(J::Object(node));
    }

    let mut context = Map::new();
    let mut used: Vec<(&str, &str)> = prefixes
        .iter()
        .filter(|(_, base)| {
            triples.iter().any(|t| {
                [&t.subject, &t.object]
                    .iter()
                    .any(|term| term_uses(term, base))
                    || t.predicate.starts_with(base)
            })
        })
        .copied()
        .collect();
    used.sort();
    for (p, base) in used {
        context.insert(p.to_owned(), J::String(base.to_owned()));
    }
    json!({ "@context": context, "@graph": graph })
}

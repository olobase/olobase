//! The differences between two versions of an entity.
//!
//! Pure and deterministic: the same two documents always give the same list,
//! in the same order, so every client shows the same diff. Statements are
//! matched by their ID; qualifier values and references, which have no ID,
//! are matched by content (a changed qualifier value shows as one removed
//! and one added value).

use serde::Serialize;
use serde_json::Value as Json;

use crate::model::{EntityDoc, PropertyId, SnakMap, SnakValue, Statement, StatementId};

/// What happened to a part of the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Added,
    Removed,
    Changed,
}

/// One difference.
///
/// `path` names the part in the document's own JSON shape, using the index
/// in `after` (in `before` for removals), e.g. `labels.de`,
/// `statements.P2[0].qualifiers.P3[1]` or `statements.P2[0].references[0]`.
/// `old` is absent for additions, `new` for removals.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub op: Op,
    pub path: String,
    /// Set for statement changes: the statement's property.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub property: Option<PropertyId>,
    /// Set for statement changes: the statement's ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<StatementId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<Json>,
}

/// The differences from `before` to `after`; `before` is `None` for a new
/// entity, which makes everything in `after` an addition.
pub fn diff(before: Option<&EntityDoc>, after: &EntityDoc) -> Vec<Change> {
    let empty = EntityDoc::empty(after.kind);
    let before = before.unwrap_or(&empty);
    let mut out = Vec::new();

    for (lang, change) in pairs(&before.labels, &after.labels) {
        out.push(plain(change, format!("labels.{lang}")));
    }
    for (lang, change) in pairs(&before.descriptions, &after.descriptions) {
        out.push(plain(change, format!("descriptions.{lang}")));
    }
    // Aliases: each name on its own, so a long list shows what moved.
    for (lang, change) in pairs(&before.aliases, &after.aliases) {
        let (old, new) = change.sides();
        let old = old.map(Vec::as_slice).unwrap_or_default();
        let new = new.map(Vec::as_slice).unwrap_or_default();
        for (i, name) in old.iter().enumerate() {
            if !new.contains(name) {
                out.push(removed(format!("aliases.{lang}[{i}]"), json(name)));
            }
        }
        for (i, name) in new.iter().enumerate() {
            if !old.contains(name) {
                out.push(added(format!("aliases.{lang}[{i}]"), json(name)));
            }
        }
    }

    field(&mut out, "datatype", &before.datatype, &after.datatype);
    field(&mut out, "key", &before.key, &after.key);
    field(
        &mut out,
        "formatter_url",
        &before.formatter_url,
        &after.formatter_url,
    );
    field(
        &mut out,
        "equivalent_iri",
        &before.equivalent_iri,
        &after.equivalent_iri,
    );
    field(
        &mut out,
        "applies_to",
        &before.applies_to,
        &after.applies_to,
    );
    let yes = |b: bool| b.then_some(true);
    field(
        &mut out,
        "include_subtypes",
        &yes(before.include_subtypes),
        &yes(after.include_subtypes),
    );
    let some = |l: &Vec<_>| (!l.is_empty()).then(|| l.clone());
    field(
        &mut out,
        "languages",
        &some(&before.languages),
        &some(&after.languages),
    );
    if before.fields != after.fields {
        let wrap = |f: &Vec<_>| (!f.is_empty()).then(|| json(f));
        out.push(Change {
            op: op_of(!before.fields.is_empty(), !after.fields.is_empty()),
            path: "fields".into(),
            property: None,
            statement: None,
            old: wrap(&before.fields),
            new: wrap(&after.fields),
        });
    }

    let none = Vec::new();
    let props: std::collections::BTreeSet<_> = before
        .statements
        .keys()
        .chain(after.statements.keys())
        .collect();
    for p in props {
        let old = before.statements.get(p).unwrap_or(&none);
        let new = after.statements.get(p).unwrap_or(&none);
        statements(&mut out, *p, old, new);
    }
    out
}

/// Statements of one property, matched by ID. A statement without an ID
/// (never stored, but possible in a draft) counts as new.
fn statements(out: &mut Vec<Change>, p: PropertyId, old: &[Statement], new: &[Statement]) {
    let find = |list: &[Statement], id: Option<StatementId>| {
        id.and_then(|id| list.iter().position(|s| s.id == Some(id)))
    };
    for (i, s) in old.iter().enumerate() {
        if find(new, s.id).is_none() {
            out.push(Change {
                property: Some(p),
                statement: s.id,
                ..removed(format!("statements.{p}[{i}]"), json(s))
            });
        }
    }
    for (i, s) in new.iter().enumerate() {
        let base = format!("statements.{p}[{i}]");
        let tag = |c: Change| Change {
            property: Some(p),
            statement: s.id,
            ..c
        };
        let Some(j) = find(old, s.id) else {
            out.push(tag(added(base, json(s))));
            continue;
        };
        let o = &old[j];
        if o == s {
            continue;
        }
        if o.rank != s.rank {
            out.push(tag(changed(
                format!("{base}.rank"),
                json(&o.rank),
                json(&s.rank),
            )));
        }
        if o.value != s.value {
            out.push(tag(changed(
                format!("{base}.value"),
                json(&o.value),
                json(&s.value),
            )));
        }
        snaks(
            out,
            &tag,
            &format!("{base}.qualifiers"),
            &o.qualifiers,
            &s.qualifiers,
        );
        // References have no ID: a reference is the same if its content is.
        for (k, r) in o.references.iter().enumerate() {
            if !s.references.contains(r) {
                out.push(tag(removed(format!("{base}.references[{k}]"), json(r))));
            }
        }
        for (k, r) in s.references.iter().enumerate() {
            if !o.references.contains(r) {
                out.push(tag(added(format!("{base}.references[{k}]"), json(r))));
            }
        }
    }
}

/// Qualifier values by property, matched by content.
fn snaks(
    out: &mut Vec<Change>,
    tag: &dyn Fn(Change) -> Change,
    base: &str,
    old: &SnakMap,
    new: &SnakMap,
) {
    let none: Vec<SnakValue> = Vec::new();
    let props: std::collections::BTreeSet<_> = old.keys().chain(new.keys()).collect();
    for p in props {
        let a = old.get(p).unwrap_or(&none);
        let b = new.get(p).unwrap_or(&none);
        for (i, v) in a.iter().enumerate() {
            if !b.contains(v) {
                out.push(tag(removed(format!("{base}.{p}[{i}]"), json(v))));
            }
        }
        for (i, v) in b.iter().enumerate() {
            if !a.contains(v) {
                out.push(tag(added(format!("{base}.{p}[{i}]"), json(v))));
            }
        }
    }
}

/// A field compared as a whole.
fn field<T: Serialize + PartialEq>(
    out: &mut Vec<Change>,
    name: &str,
    old: &Option<T>,
    new: &Option<T>,
) {
    if old != new {
        out.push(Change {
            op: op_of(old.is_some(), new.is_some()),
            path: name.into(),
            property: None,
            statement: None,
            old: old.as_ref().map(json),
            new: new.as_ref().map(json),
        });
    }
}

/// One side or both of a map entry that differs.
enum Pair<'a, T> {
    Old(&'a T),
    New(&'a T),
    Both(&'a T, &'a T),
}

impl<'a, T> Pair<'a, T> {
    fn sides(&self) -> (Option<&'a T>, Option<&'a T>) {
        match *self {
            Pair::Old(a) => (Some(a), None),
            Pair::New(b) => (None, Some(b)),
            Pair::Both(a, b) => (Some(a), Some(b)),
        }
    }
}

/// The entries of two maps that differ, in key order.
fn pairs<'a, K: Ord + Clone, T: PartialEq>(
    old: &'a std::collections::BTreeMap<K, T>,
    new: &'a std::collections::BTreeMap<K, T>,
) -> Vec<(K, Pair<'a, T>)> {
    let keys: std::collections::BTreeSet<_> = old.keys().chain(new.keys()).collect();
    keys.into_iter()
        .filter_map(|k| match (old.get(k), new.get(k)) {
            (Some(a), Some(b)) if a == b => None,
            (Some(a), Some(b)) => Some((k.clone(), Pair::Both(a, b))),
            (Some(a), None) => Some((k.clone(), Pair::Old(a))),
            (None, Some(b)) => Some((k.clone(), Pair::New(b))),
            (None, None) => None,
        })
        .collect()
}

fn plain<T: Serialize>(pair: Pair<'_, T>, path: String) -> Change {
    let (old, new) = pair.sides();
    Change {
        op: op_of(old.is_some(), new.is_some()),
        path,
        property: None,
        statement: None,
        old: old.map(json),
        new: new.map(json),
    }
}

fn op_of(had: bool, has: bool) -> Op {
    match (had, has) {
        (false, _) => Op::Added,
        (_, false) => Op::Removed,
        _ => Op::Changed,
    }
}

fn added(path: String, new: Json) -> Change {
    Change {
        op: Op::Added,
        path,
        property: None,
        statement: None,
        old: None,
        new: Some(new),
    }
}

fn removed(path: String, old: Json) -> Change {
    Change {
        op: Op::Removed,
        path,
        property: None,
        statement: None,
        old: Some(old),
        new: None,
    }
}

fn changed(path: String, old: Json, new: Json) -> Change {
    Change {
        op: Op::Changed,
        path,
        property: None,
        statement: None,
        old: Some(old),
        new: Some(new),
    }
}

fn json<T: Serialize + ?Sized>(v: &T) -> Json {
    // Model types always serialize: no maps with non-string keys, no floats.
    serde_json::to_value(v).expect("model types serialize to JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json as j;

    fn doc(v: Json) -> EntityDoc {
        serde_json::from_value(v).unwrap()
    }

    fn summary(changes: &[Change]) -> Vec<String> {
        changes
            .iter()
            .map(|c| format!("{} {}", format!("{:?}", c.op).to_lowercase(), c.path))
            .collect()
    }

    const S1: &str = "8f0c2a4e-1b3d-4c5e-9f60-718293a4b5c6";
    const S2: &str = "1a2b3c4d-5e6f-4a1b-8c2d-3e4f5a6b7c8d";

    #[test]
    fn identical_documents_have_no_changes() {
        let d = doc(j!({ "kind": "item", "labels": { "en": "Ankara" } }));
        assert!(diff(Some(&d), &d).is_empty());
    }

    #[test]
    fn new_entity_is_all_additions() {
        let d = doc(j!({
            "kind": "item",
            "labels": { "en": "Ankara" },
            "aliases": { "en": ["Angora"] },
            "statements": { "P1": [{ "id": S1, "value": { "type": "string", "value": "x" } }] }
        }));
        assert_eq!(
            summary(&diff(None, &d)),
            [
                "added labels.en",
                "added aliases.en[0]",
                "added statements.P1[0]"
            ]
        );
    }

    #[test]
    fn terms_and_fields() {
        let a = doc(j!({
            "kind": "property", "datatype": "string", "key": "old_key",
            "labels": { "en": "Name", "de": "Name" },
            "descriptions": { "en": "A name" },
            "aliases": { "en": ["one", "two"] }
        }));
        let b = doc(j!({
            "kind": "property", "datatype": "string",
            "labels": { "en": "Full name", "tr": "Ad" },
            "descriptions": { "en": "A name" },
            "aliases": { "en": ["two", "three"] }
        }));
        let d = diff(Some(&a), &b);
        assert_eq!(
            summary(&d),
            [
                "removed labels.de",
                "changed labels.en",
                "added labels.tr",
                "removed aliases.en[0]",
                "added aliases.en[1]",
                "removed key",
            ]
        );
        assert_eq!(d[1].old, Some(j!("Name")));
        assert_eq!(d[1].new, Some(j!("Full name")));
        assert_eq!(d[5].old, Some(j!("old_key")));
        assert_eq!(d[5].new, None);
    }

    #[test]
    fn statements_are_matched_by_id() {
        let a = doc(j!({ "kind": "item", "statements": { "P1": [
            { "id": S1, "value": { "type": "string", "value": "a" } },
            { "id": S2, "value": { "type": "string", "value": "b" } }
        ] } }));
        // S1 removed; S2 moved to index 0, its value and rank changed; one new.
        let b = doc(j!({ "kind": "item", "statements": { "P1": [
            { "id": S2, "rank": "preferred", "value": { "type": "string", "value": "c" } },
            { "value": { "type": "novalue" } }
        ] } }));
        let d = diff(Some(&a), &b);
        assert_eq!(
            summary(&d),
            [
                "removed statements.P1[0]",
                "changed statements.P1[0].rank",
                "changed statements.P1[0].value",
                "added statements.P1[1]",
            ]
        );
        assert!(
            d.iter()
                .all(|c| c.property == Some(PropertyId::new(1).unwrap()))
        );
        assert_eq!(d[0].statement.map(|s| s.0.to_string()).as_deref(), Some(S1));
        assert_eq!(d[2].old, Some(j!({ "type": "string", "value": "b" })));
        assert_eq!(d[2].new, Some(j!({ "type": "string", "value": "c" })));
        assert_eq!(
            d[3].new,
            Some(j!({ "rank": "normal", "value": { "type": "novalue" } }))
        );
    }

    #[test]
    fn qualifiers_and_references_by_content() {
        let a = doc(j!({ "kind": "item", "statements": { "P1": [{
            "id": S1,
            "value": { "type": "string", "value": "a" },
            "qualifiers": { "P2": [{ "type": "string", "value": "q1" }, { "type": "somevalue" }] },
            "references": [{ "P3": [{ "type": "url", "value": "https://a.example" }] }]
        }] } }));
        let b = doc(j!({ "kind": "item", "statements": { "P1": [{
            "id": S1,
            "value": { "type": "string", "value": "a" },
            "qualifiers": {
                "P2": [{ "type": "somevalue" }, { "type": "string", "value": "q2" }],
                "P4": [{ "type": "novalue" }]
            },
            "references": [
                { "P3": [{ "type": "url", "value": "https://a.example" }] },
                { "P3": [{ "type": "url", "value": "https://b.example" }] }
            ]
        }] } }));
        assert_eq!(
            summary(&diff(Some(&a), &b)),
            [
                "removed statements.P1[0].qualifiers.P2[0]",
                "added statements.P1[0].qualifiers.P2[1]",
                "added statements.P1[0].qualifiers.P4[0]",
                "added statements.P1[0].references[1]",
            ]
        );
    }

    #[test]
    fn change_serializes_without_empty_sides() {
        let a = doc(j!({ "kind": "item" }));
        let b = doc(j!({ "kind": "item", "labels": { "en": "X" } }));
        let v = serde_json::to_value(diff(Some(&a), &b)).unwrap();
        assert_eq!(v, j!([{ "op": "added", "path": "labels.en", "new": "X" }]));
    }
}

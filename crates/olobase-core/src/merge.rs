//! Three-way merge of entity documents.
//!
//! When an update is based on an older revision, the server merges instead of
//! refusing: `base` is the revision the client started from, `theirs` the
//! current revision, `ours` the document sent. A part changed on one side
//! only takes that side; both sides arriving at the same result is fine; both
//! changing the same part differently is a conflict.
//!
//! Units: each language's label and description; each property or schema
//! setting; each statement (matched by ID) and within it the value, the rank,
//! the qualifiers and the references. Aliases merge as sets per language, so
//! two people adding different aliases never conflict.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value as Json;

use crate::model::{EntityDoc, PropertyId, Statement, StatementId};

/// A part both sides changed differently. `path` uses the index in `ours`
/// (in `theirs` when `ours` removed the statement). A side that does not
/// have the part is absent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Conflict {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement_id: Option<StatementId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theirs: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ours: Option<Json>,
}

/// A merge with conflicts: every conflict, and the document merged so far,
/// which holds our side in each conflicting part. A client resolves by
/// choosing a side per conflict in `merged` and sending it again.
#[derive(Debug, Clone, PartialEq)]
pub struct Conflicts {
    pub conflicts: Vec<Conflict>,
    pub merged: Box<EntityDoc>,
}

/// Merges `ours` and `theirs`, both edited from `base`. Returns the merged
/// document, or the conflicts.
pub fn merge(
    base: &EntityDoc,
    theirs: &EntityDoc,
    ours: &EntityDoc,
) -> Result<EntityDoc, Conflicts> {
    let mut m = Merger {
        conflicts: Vec::new(),
    };
    let mut out = ours.clone();

    out.labels = m.map("labels", &base.labels, &theirs.labels, &ours.labels);
    out.descriptions = m.map(
        "descriptions",
        &base.descriptions,
        &theirs.descriptions,
        &ours.descriptions,
    );
    out.aliases = aliases(&base.aliases, &theirs.aliases, &ours.aliases);

    out.datatype = m.one(
        "datatype",
        None,
        &base.datatype,
        &theirs.datatype,
        &ours.datatype,
    );
    out.key = m.one("key", None, &base.key, &theirs.key, &ours.key);
    out.formatter_url = m.one(
        "formatter_url",
        None,
        &base.formatter_url,
        &theirs.formatter_url,
        &ours.formatter_url,
    );
    out.equivalent_iri = m.one(
        "equivalent_iri",
        None,
        &base.equivalent_iri,
        &theirs.equivalent_iri,
        &ours.equivalent_iri,
    );
    out.applies_to = m.one(
        "applies_to",
        None,
        &base.applies_to,
        &theirs.applies_to,
        &ours.applies_to,
    );
    let yes = |b: bool| b.then_some(true);
    out.include_subtypes = m
        .one(
            "include_subtypes",
            None,
            &yes(base.include_subtypes),
            &yes(theirs.include_subtypes),
            &yes(ours.include_subtypes),
        )
        .unwrap_or_default();
    let some = |l: &Vec<crate::LangTag>| (!l.is_empty()).then(|| l.clone());
    out.languages = m
        .one(
            "languages",
            None,
            &some(&base.languages),
            &some(&theirs.languages),
            &some(&ours.languages),
        )
        .unwrap_or_default();
    let some = |f: &Vec<_>| (!f.is_empty()).then(|| f.clone());
    out.fields = m
        .one(
            "fields",
            None,
            &some(&base.fields),
            &some(&theirs.fields),
            &some(&ours.fields),
        )
        .unwrap_or_default();

    let none = Vec::new();
    let props: BTreeSet<PropertyId> = base
        .statements
        .keys()
        .chain(theirs.statements.keys())
        .chain(ours.statements.keys())
        .copied()
        .collect();
    out.statements = BTreeMap::new();
    for p in props {
        let merged = m.statements(
            p,
            base.statements.get(&p).unwrap_or(&none),
            theirs.statements.get(&p).unwrap_or(&none),
            ours.statements.get(&p).unwrap_or(&none),
        );
        if !merged.is_empty() {
            out.statements.insert(p, merged);
        }
    }

    if m.conflicts.is_empty() {
        Ok(out)
    } else {
        Err(Conflicts {
            conflicts: m.conflicts,
            merged: Box::new(out),
        })
    }
}

struct Merger {
    conflicts: Vec<Conflict>,
}

impl Merger {
    /// One unit: the side that changed it, or a conflict (which keeps ours).
    fn one<T: Clone + PartialEq + Serialize>(
        &mut self,
        path: &str,
        statement_id: Option<StatementId>,
        base: &Option<T>,
        theirs: &Option<T>,
        ours: &Option<T>,
    ) -> Option<T> {
        if theirs == ours || theirs == base {
            return ours.clone();
        }
        if ours == base {
            return theirs.clone();
        }
        self.conflicts.push(Conflict {
            path: path.into(),
            statement_id,
            base: base.as_ref().map(json),
            theirs: theirs.as_ref().map(json),
            ours: ours.as_ref().map(json),
        });
        ours.clone()
    }

    /// A map of units by key (labels or descriptions by language).
    fn map<K: Ord + Clone + std::fmt::Display, T: Clone + PartialEq + Serialize>(
        &mut self,
        name: &str,
        base: &BTreeMap<K, T>,
        theirs: &BTreeMap<K, T>,
        ours: &BTreeMap<K, T>,
    ) -> BTreeMap<K, T> {
        let keys: BTreeSet<&K> = base
            .keys()
            .chain(theirs.keys())
            .chain(ours.keys())
            .collect();
        keys.into_iter()
            .filter_map(|k| {
                let get = |m: &BTreeMap<K, T>| m.get(k).cloned();
                self.one(
                    &format!("{name}.{k}"),
                    None,
                    &get(base),
                    &get(theirs),
                    &get(ours),
                )
                .map(|v| (k.clone(), v))
            })
            .collect()
    }

    /// Statements of one property. Order: theirs, then what only ours has.
    fn statements(
        &mut self,
        p: PropertyId,
        base: &[Statement],
        theirs: &[Statement],
        ours: &[Statement],
    ) -> Vec<Statement> {
        let by_id = |list: &[Statement]| -> BTreeMap<StatementId, (usize, Statement)> {
            list.iter()
                .enumerate()
                .filter_map(|(i, s)| s.id.map(|id| (id, (i, s.clone()))))
                .collect()
        };
        let (b, t, o) = (by_id(base), by_id(theirs), by_id(ours));
        let mut out = Vec::new();

        for s in theirs {
            let Some(id) = s.id else { continue };
            let in_base = b.get(&id).map(|(_, s)| s);
            match (in_base, o.get(&id)) {
                (_, Some((i, mine))) => out.push(self.statement(p, *i, in_base, s, mine)),
                // New on their side: keep.
                (None, None) => out.push(s.clone()),
                // We removed it: fine unless they changed it meanwhile.
                (Some(old), None) => {
                    if old != s {
                        let i = t[&id].0;
                        self.conflicts.push(Conflict {
                            path: format!("statements.{p}[{i}]"),
                            statement_id: Some(id),
                            base: Some(json(old)),
                            theirs: Some(json(s)),
                            ours: None,
                        });
                    }
                }
            }
        }
        for (i, s) in ours.iter().enumerate() {
            match s.id {
                // New statement from us.
                None => out.push(s.clone()),
                Some(id) if t.contains_key(&id) => {}
                Some(id) => match b.get(&id) {
                    // They removed it: fine unless we changed it.
                    Some((_, old)) => {
                        if old != s {
                            self.conflicts.push(Conflict {
                                path: format!("statements.{p}[{i}]"),
                                statement_id: Some(id),
                                base: Some(json(old)),
                                theirs: None,
                                ours: Some(json(s)),
                            });
                            out.push(s.clone());
                        }
                    }
                    // An ID neither side knows: validation will refuse it.
                    None => out.push(s.clone()),
                },
            }
        }
        out
    }

    /// One statement both sides still have, part by part.
    fn statement(
        &mut self,
        p: PropertyId,
        i: usize,
        base: Option<&Statement>,
        theirs: &Statement,
        ours: &Statement,
    ) -> Statement {
        let id = ours.id;
        let at = |part: &str| format!("statements.{p}[{i}].{part}");
        let part = |f: fn(&Statement) -> Json| (base.map(f), Some(f(theirs)), Some(f(ours)));
        let mut out = ours.clone();

        let (b, t, o) = part(|s| json(&s.value));
        let v = self.one(&at("value"), id, &b, &t, &o);
        let (b, t, o) = part(|s| json(&s.rank));
        let r = self.one(&at("rank"), id, &b, &t, &o);
        let (b, t, o) = part(|s| json(&s.qualifiers));
        let q = self.one(&at("qualifiers"), id, &b, &t, &o);
        let (b, t, o) = part(|s| json(&s.references));
        let refs = self.one(&at("references"), id, &b, &t, &o);

        // Values came from valid documents, so they parse back.
        let back = |v: Option<Json>| v.expect("merged part");
        out.value = serde_json::from_value(back(v)).expect("value round-trips");
        out.rank = serde_json::from_value(back(r)).expect("rank round-trips");
        out.qualifiers = serde_json::from_value(back(q)).expect("qualifiers round-trip");
        out.references = serde_json::from_value(back(refs)).expect("references round-trip");
        out
    }
}

/// Aliases per language as sets: base, minus what either side removed, plus
/// what either side added. Their order first, then our additions.
fn aliases(
    base: &BTreeMap<crate::LangTag, Vec<String>>,
    theirs: &BTreeMap<crate::LangTag, Vec<String>>,
    ours: &BTreeMap<crate::LangTag, Vec<String>>,
) -> BTreeMap<crate::LangTag, Vec<String>> {
    let none = Vec::new();
    let langs: BTreeSet<_> = base
        .keys()
        .chain(theirs.keys())
        .chain(ours.keys())
        .collect();
    langs
        .into_iter()
        .filter_map(|lang| {
            let b = base.get(lang).unwrap_or(&none);
            let t = theirs.get(lang).unwrap_or(&none);
            let o = ours.get(lang).unwrap_or(&none);
            let removed =
                |side: &Vec<String>, name: &String| b.contains(name) && !side.contains(name);
            let mut list: Vec<String> = t.iter().filter(|n| !removed(o, n)).cloned().collect();
            for n in o {
                if !list.contains(n) && !removed(t, n) {
                    list.push(n.clone());
                }
            }
            (!list.is_empty()).then(|| (lang.clone(), list))
        })
        .collect()
}

fn json<T: Serialize + ?Sized>(v: &T) -> Json {
    serde_json::to_value(v).expect("model types serialize to JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json as j;

    fn doc(v: Json) -> EntityDoc {
        serde_json::from_value(v).unwrap()
    }

    const S1: &str = "8f0c2a4e-1b3d-4c5e-9f60-718293a4b5c6";
    const S2: &str = "1a2b3c4d-5e6f-4a1b-8c2d-3e4f5a6b7c8d";

    fn string(v: &str) -> Json {
        j!({ "type": "string", "value": v })
    }

    #[test]
    fn different_parts_merge() {
        let base = doc(j!({ "kind": "item", "labels": { "en": "Ada" },
            "statements": { "P1": [{ "id": S1, "value": string("a") }] } }));
        let theirs = doc(j!({ "kind": "item", "labels": { "en": "Ada Lovelace" },
            "statements": { "P1": [{ "id": S1, "value": string("a") }] } }));
        let ours = doc(j!({ "kind": "item", "labels": { "en": "Ada", "tr": "Ada" },
            "statements": { "P1": [{ "id": S1, "rank": "preferred", "value": string("a") }],
                            "P2": [{ "value": string("new") }] } }));
        let m = merge(&base, &theirs, &ours).unwrap();
        assert_eq!(
            serde_json::to_value(&m).unwrap(),
            j!({
                "kind": "item",
                "labels": { "en": "Ada Lovelace", "tr": "Ada" },
                "statements": {
                    "P1": [{ "id": S1, "rank": "preferred", "value": string("a") }],
                    "P2": [{ "rank": "normal", "value": string("new") }]
                }
            })
        );
    }

    #[test]
    fn same_part_changed_differently_conflicts() {
        let base = doc(j!({ "kind": "item", "labels": { "en": "Ada" },
            "statements": { "P1": [{ "id": S1, "value": string("a") }] } }));
        let theirs = doc(j!({ "kind": "item", "labels": { "en": "Ada L." },
            "statements": { "P1": [{ "id": S1, "value": string("b") }] } }));
        let ours = doc(j!({ "kind": "item", "labels": { "en": "Ada Lovelace" },
            "statements": { "P1": [{ "id": S1, "value": string("c") }] } }));
        let c = merge(&base, &theirs, &ours).unwrap_err().conflicts;
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].path, "labels.en");
        assert_eq!(c[0].theirs, Some(j!("Ada L.")));
        assert_eq!(c[0].ours, Some(j!("Ada Lovelace")));
        assert_eq!(c[1].path, "statements.P1[0].value");
        assert_eq!(
            c[1].statement_id.map(|s| s.0.to_string()).as_deref(),
            Some(S1)
        );
        assert_eq!(c[1].base, Some(string("a")));
    }

    #[test]
    fn same_result_on_both_sides_is_fine() {
        let base = doc(j!({ "kind": "item", "labels": { "en": "Ada" } }));
        let both = doc(j!({ "kind": "item", "labels": { "en": "Ada Lovelace" } }));
        assert_eq!(merge(&base, &both, &both).unwrap(), both);
    }

    #[test]
    fn removals() {
        let base = doc(j!({ "kind": "item", "statements": { "P1": [
            { "id": S1, "value": string("a") }, { "id": S2, "value": string("b") }] } }));
        // They removed S1; we removed S2.
        let theirs = doc(
            j!({ "kind": "item", "statements": { "P1": [{ "id": S2, "value": string("b") }] } }),
        );
        let ours = doc(
            j!({ "kind": "item", "statements": { "P1": [{ "id": S1, "value": string("a") }] } }),
        );
        let m = merge(&base, &theirs, &ours).unwrap();
        assert!(m.statements.is_empty());

        // They changed S1; we removed it.
        let theirs = doc(j!({ "kind": "item", "statements": { "P1": [
            { "id": S1, "value": string("x") }, { "id": S2, "value": string("b") }] } }));
        let ours = doc(
            j!({ "kind": "item", "statements": { "P1": [{ "id": S2, "value": string("b") }] } }),
        );
        let c = merge(&base, &theirs, &ours).unwrap_err().conflicts;
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].path, "statements.P1[0]");
        assert_eq!(c[0].ours, None);

        // They removed S1; we changed it.
        let theirs = doc(
            j!({ "kind": "item", "statements": { "P1": [{ "id": S2, "value": string("b") }] } }),
        );
        let ours = doc(j!({ "kind": "item", "statements": { "P1": [
            { "id": S1, "value": string("y") }, { "id": S2, "value": string("b") }] } }));
        let c = merge(&base, &theirs, &ours).unwrap_err().conflicts;
        assert_eq!(c[0].path, "statements.P1[0]");
        assert_eq!(c[0].theirs, None);
    }

    #[test]
    fn aliases_merge_as_sets() {
        let base = doc(j!({ "kind": "item", "aliases": { "en": ["a", "b"] } }));
        let theirs = doc(j!({ "kind": "item", "aliases": { "en": ["a", "b", "c"] } }));
        let ours = doc(j!({ "kind": "item", "aliases": { "en": ["b", "d"] } }));
        let m = merge(&base, &theirs, &ours).unwrap();
        assert_eq!(m.aliases.values().next().unwrap(), &["b", "c", "d"]);
    }
}

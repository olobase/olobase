//! Schemas: their own validation (rejects) and the checks of items against
//! them (warnings only).

use std::collections::{BTreeSet, HashMap};

use olobase_core::schema::{Supertypes, applicable, target_items, warnings};
use olobase_core::*;
use serde_json::json;

fn doc(v: serde_json::Value) -> EntityDoc {
    serde_json::from_value(v).unwrap()
}

fn p(n: u64) -> PropertyId {
    PropertyId::new(n).unwrap()
}

fn i(n: u64) -> ItemId {
    ItemId::new(n).unwrap()
}

fn codes(errs: &[ValidationError]) -> Vec<(&str, &str)> {
    errs.iter().map(|e| (e.path.as_str(), e.code)).collect()
}

// P1 instance_of (item), P2 start_time (time), P3 location (item),
// P4 name (text), P5 role (string). E1 event, E2 venue, E3 person.
fn resolved(entities: &[&str]) -> Resolved {
    Resolved {
        properties: HashMap::from([
            (p(1), Datatype::Item),
            (p(2), Datatype::Time),
            (p(3), Datatype::Item),
            (p(4), Datatype::Text),
            (p(5), Datatype::String),
        ]),
        entities: entities.iter().map(|s| s.parse().unwrap()).collect(),
        stored_statements: HashMap::new(),
        type_property: Some(p(1)),
    }
}

fn event_schema() -> EntityDoc {
    doc(json!({
        "kind": "schema",
        "key": "event",
        "labels": { "en": "Event" },
        "applies_to": { "P1": ["E1"] },
        "fields": [
            { "property": "P2", "type": "time", "required": true, "multiple": false },
            { "property": "P3", "type": "item", "target": { "P1": ["E2"] },
              "qualifiers": [{ "property": "P5", "type": "string", "required": true }] },
            { "property": "P4", "type": "text", "multiple": false }
        ]
    }))
}

#[test]
fn schema_json_round_trip_keeps_defaults_out() {
    let s = event_schema();
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["fields"][1]["property"], "P3");
    assert!(v["fields"][1].get("required").is_none());
    assert!(v["fields"][1].get("multiple").is_none());
    assert_eq!(v["fields"][0]["multiple"], false);
    assert_eq!(serde_json::from_value::<EntityDoc>(v).unwrap(), s);
    assert!(
        serde_json::from_value::<EntityDoc>(json!({
            "kind": "schema", "key": "x", "applies_to": { "P1": ["E1"] },
            "fields": [{ "property": "P2", "type": "time", "recommended": true }]
        }))
        .is_err()
    );
}

#[test]
fn valid_schema() {
    let s = event_schema();
    assert_eq!(
        validate(&s, &ValidationConfig::default(), &resolved(&["E1", "E2"])),
        Ok(())
    );
    let refs = referenced_ids(&s);
    assert_eq!(
        refs.properties,
        [p(1), p(2), p(3), p(4), p(5)].into_iter().collect()
    );
    assert!(refs.entities.contains(&EntityId::Item(i(2))));
}

#[test]
fn schema_structure_errors() {
    let s = doc(json!({
        "kind": "schema",
        "labels": { "en": "Test" },
        "key": "s12",
        "datatype": "item",
        "statements": { "P1": [{ "value": { "type": "item", "value": "E1" } }] },
        "fields": [
            { "property": "P2", "type": "time", "target": { "P1": ["E2"] } },
            { "property": "P2", "type": "time" },
            { "property": "P3", "type": "item", "target": { "P1": [] },
              "qualifiers": [{ "property": "P5", "type": "string",
                               "qualifiers": [{ "property": "P4", "type": "text" }] }] }
        ]
    }));
    let errs = check_structure(&s, &ValidationConfig::default());
    assert_eq!(
        codes(&errs),
        [
            ("datatype", "unexpected_field"),
            ("key", "invalid_key"),
            ("statements", "unexpected_field"),
            ("applies_to", "missing_field"),
            ("fields[0].target", "unexpected_field"),
            ("fields[1].property", "duplicate_field"),
            ("fields[2].target.P1", "empty_list"),
            ("fields[2].qualifiers[0].qualifiers", "unexpected_field"),
        ]
    );
    let item = doc(json!({ "kind": "item", "applies_to": { "P1": ["E1"] } }));
    assert_eq!(
        codes(&check_structure(&item, &ValidationConfig::default())),
        [("applies_to", "unexpected_field")]
    );
}

#[test]
fn schema_reference_errors() {
    let s = doc(json!({
        "kind": "schema",
        "labels": { "en": "Test" },
        "key": "event",
        "applies_to": { "P3": ["E1", "E99"] },
        "fields": [
            { "property": "P2", "type": "string" },
            { "property": "P77", "type": "item" },
            { "property": "P3", "type": "item", "target": { "P1": ["E98"] } }
        ]
    }));
    let errs = validate(&s, &ValidationConfig::default(), &resolved(&["E1"])).unwrap_err();
    assert_eq!(
        codes(&errs),
        [
            ("applies_to.P3", "not_type_property"),
            ("applies_to.P3[1]", "entity_not_found"),
            ("fields[0].type", "datatype_mismatch"),
            ("fields[1].property", "property_not_found"),
            ("fields[2].target.P1[0]", "entity_not_found"),
        ]
    );
}

fn schema_entity() -> Entity {
    Entity {
        id: "S1".parse().unwrap(),
        rev: 1,
        doc: event_schema(),
    }
}

#[test]
fn item_warnings() {
    let schemas = vec![schema_entity()];
    let other = doc(json!({ "kind": "item", "statements": {
        "P1": [{ "value": { "type": "item", "value": "E3" } }] } }));
    assert!(applicable(&other, p(1), &schemas, &Supertypes::default()).is_empty());

    let item = doc(json!({ "kind": "item", "statements": {
        "P1": [{ "value": { "type": "item", "value": "E1" } }],
        "P3": [
            { "value": { "type": "item", "value": "E10" }, "qualifiers": { "P5": [{ "type": "somevalue" }] } },
            { "value": { "type": "item", "value": "E11" } },
            { "value": { "type": "item", "value": "E12" }, "rank": "deprecated" },
            { "value": { "type": "item", "value": "E13" }, "qualifiers": { "P5": [{ "type": "string", "value": "host" }] } }
        ],
        "P4": [
            { "value": { "type": "text", "text": "A", "lang": "en" } },
            { "value": { "type": "text", "text": "B", "lang": "tr" } },
            { "value": { "type": "text", "text": "C", "lang": "en" } }
        ]
    } }));
    let apply = applicable(&item, p(1), &schemas, &Supertypes::default());
    assert_eq!(apply.len(), 1);
    assert_eq!(
        target_items(&item, &apply),
        [i(10), i(11), i(13)].into_iter().collect()
    );
    let types = HashMap::from([
        (i(10), BTreeSet::from([i(2)])),
        (i(11), BTreeSet::from([i(3)])),
        (i(13), BTreeSet::new()),
    ]);
    let w = warnings(&item, &apply, &types, &Supertypes::default());
    assert_eq!(
        codes(&w),
        [
            ("statements.P2", "required_missing"),
            ("statements.P3[1].value", "wrong_target_type"),
            ("statements.P3[3].value", "target_type_unknown"),
            ("statements.P3[1].qualifiers.P5", "required_missing"),
            ("statements.P4", "too_many_values"),
        ]
    );
    assert_eq!(w[0].params["schema"], "S1");
    assert_eq!(w[4].params["lang"], "en");

    // Two start times: one too many.
    let two = doc(json!({ "kind": "item", "statements": {
        "P1": [{ "value": { "type": "item", "value": "E1" } }],
        "P2": [
            { "value": { "type": "time", "value": "2026", "precision": "year", "calendar": "gregorian" } },
            { "value": { "type": "somevalue" } }
        ]
    } }));
    let w = warnings(
        &two,
        &applicable(&two, p(1), &schemas, &Supertypes::default()),
        &HashMap::new(),
        &Supertypes::default(),
    );
    assert_eq!(codes(&w), [("statements.P2", "too_many_values")]);
}

#[test]
fn sources_and_languages() {
    let mut schema = schema_entity();
    schema.doc = doc(json!({
        "kind": "schema", "key": "event", "labels": { "en": "Event" },
        "applies_to": { "P1": ["E1"] },
        "languages": ["en", "tr"],
        "fields": [{ "property": "P2", "type": "time", "reference": true }]
    }));
    let mut second = schema.clone();
    second.id = "S2".parse().unwrap();
    second.doc.fields.clear();
    let schemas = vec![schema, second];
    let time =
        json!({ "type": "time", "value": "2026", "precision": "year", "calendar": "gregorian" });
    let item = doc(
        json!({ "kind": "item", "labels": { "en": "Concert" }, "statements": {
        "P1": [{ "value": { "type": "item", "value": "E1" } }],
        "P2": [
            { "value": time },
            { "value": time, "references": [{ "P5": [{ "type": "string", "value": "Programme" }] }] },
            { "value": time, "rank": "deprecated" }
        ]
    } }),
    );
    let none = Supertypes::default();
    let apply = applicable(&item, p(1), &schemas, &none);
    assert_eq!(apply.len(), 2);
    let w = warnings(&item, &apply, &HashMap::new(), &none);
    // Said once, although both schemas expect a Turkish label.
    assert_eq!(
        codes(&w),
        [
            ("labels.tr", "label_missing"),
            ("statements.P2[0].references", "reference_missing"),
        ]
    );
    assert_eq!(w[0].params["lang"], "tr");
    assert_eq!(w[1].params["property"], "P2");
}

#[test]
fn subtypes() {
    // E4 concert → E5 performance → E1 event → E4 (a circle); E6 opera
    // house → E2 venue.
    let mut up = Supertypes::default();
    up.set(i(4), [i(5)].into());
    up.set(i(5), [i(1)].into());
    up.set(i(1), [i(4)].into());
    up.set(i(6), [i(2)].into());
    assert_eq!(
        up.with_supertypes(&[i(4)].into()),
        [i(1), i(4), i(5)].into()
    );
    let item = doc(json!({ "kind": "item", "statements": {
        "P1": [{ "value": { "type": "item", "value": "E4" } }],
        "P2": [{ "value": { "type": "somevalue" } }],
        "P3": [{ "value": { "type": "item", "value": "E10" }, "qualifiers": { "P5": [{ "type": "somevalue" }] } }]
    } }));
    let types = HashMap::from([(i(10), BTreeSet::from([i(6)]))]);

    // Only schemas that ask for it see subtypes.
    let mut schemas = vec![schema_entity()];
    assert!(applicable(&item, p(1), &schemas, &up).is_empty());
    schemas[0].doc.include_subtypes = true;
    let apply = applicable(&item, p(1), &schemas, &up);
    assert_eq!(apply.len(), 1);
    assert_eq!(codes(&warnings(&item, &apply, &types, &up)), []);
    assert_eq!(
        codes(&warnings(&item, &apply, &types, &Supertypes::default())),
        [("statements.P3[0].value", "wrong_target_type")]
    );
}

#[test]
fn new_settings_are_checked_and_kept() {
    let mut s = event_schema();
    let v = serde_json::to_value(&s).unwrap();
    for left_out in ["languages", "include_subtypes"] {
        assert!(v.get(left_out).is_none());
    }
    assert!(v["fields"][0].get("reference").is_none());
    s = doc(json!({
        "kind": "schema", "key": "event", "labels": { "en": "Event" },
        "applies_to": { "P1": ["E1"] },
        "include_subtypes": true,
        "languages": ["en", "tr", "en"],
        "fields": [{ "property": "P3", "type": "item", "reference": true,
                     "qualifiers": [{ "property": "P5", "type": "string", "reference": true }] }]
    }));
    let only = |langs: &[&str]| ValidationConfig {
        languages: langs.iter().map(|l| l.parse().unwrap()).collect(),
    };
    let errs = check_structure(&s, &only(&["en"]));
    assert_eq!(
        codes(&errs),
        [
            ("languages[1]", "language_not_allowed"),
            ("languages[2]", "duplicate_value"),
            ("fields[0].qualifiers[0].reference", "unexpected_field"),
        ]
    );
    let item = doc(json!({ "kind": "item", "include_subtypes": true, "languages": ["en"] }));
    assert_eq!(
        codes(&check_structure(&item, &ValidationConfig::default())),
        [
            ("include_subtypes", "unexpected_field"),
            ("languages", "unexpected_field"),
        ]
    );

    // History and merging know them.
    let before = event_schema();
    let mut ours = before.clone();
    ours.include_subtypes = true;
    let mut theirs = before.clone();
    theirs.languages = vec!["tr".parse().unwrap()];
    let paths: Vec<String> = diff(Some(&before), &ours)
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(paths, ["include_subtypes"]);
    let paths: Vec<String> = diff(Some(&before), &theirs)
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(paths, ["languages"]);
    let merged = merge(&before, &theirs, &ours).unwrap();
    assert!(merged.include_subtypes);
    assert_eq!(merged.languages, theirs.languages);
}

#[test]
fn schema_rdf() {
    use olobase_core::rdf::{RdfContext, entity_triples, to_ntriples};
    let ctx = RdfContext::new("https://data.example.org");
    let nt = to_ntriples(&entity_triples(&schema_entity(), &ctx));
    let e = "https://data.example.org/entity/";
    for line in [
        format!("<{e}S1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://olobase.org/ns#Schema> ."),
        format!("<{e}S1> <https://olobase.org/ns#appliesTo> <{e}E1> ."),
        format!("<{e}S1> <https://olobase.org/ns#field> _:S1-f0 ."),
        format!("_:S1-f0 <https://olobase.org/ns#property> <{e}P2> ."),
        "_:S1-f0 <https://olobase.org/ns#required> \"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> .".into(),
        format!("_:S1-f1 <https://olobase.org/ns#target> <{e}E2> ."),
        "_:S1-f1 <https://olobase.org/ns#qualifier> _:S1-f1q0 .".into(),
    ] {
        assert!(nt.contains(&line), "missing {line}\n{nt}");
    }
}

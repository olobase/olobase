//! Reference validation (layer 2) and "collect, fetch, validate".

use std::collections::{HashMap, HashSet};

use olobase_core::*;
use serde_json::json;

fn doc(v: serde_json::Value) -> EntityDoc {
    serde_json::from_value(v).unwrap()
}

fn p(n: u64) -> PropertyId {
    PropertyId::new(n).unwrap()
}

fn e(s: &str) -> EntityId {
    s.parse().unwrap()
}

/// The example property set from the architecture doc.
fn properties() -> HashMap<PropertyId, Datatype> {
    HashMap::from([
        (p(1), Datatype::Item),       // örneği
        (p(2), Datatype::Time),       // doğum tarihi
        (p(3), Datatype::Time),       // başlangıç zamanı
        (p(4), Datatype::Item),       // belirtildiği kaynak
        (p(5), Datatype::ExternalId), // Wikidata ID
        (p(6), Datatype::Item),       // çocuğu
        (p(7), Datatype::Property),   // alt property'si
        (p(8), Datatype::Quantity),   // yükseklik
    ])
}

fn resolved(entities: &[&str]) -> Resolved {
    Resolved {
        properties: properties(),
        entities: entities.iter().map(|s| e(s)).collect(),
        stored_statements: HashMap::new(),
        type_property: Some(p(1)),
    }
}

fn codes(errs: &[ValidationError]) -> Vec<(&str, &str)> {
    errs.iter().map(|e| (e.path.as_str(), e.code)).collect()
}

const ID1: &str = "6f1c2a3e-0000-4000-8000-000000000001";

#[test]
fn collects_every_referenced_id() {
    let d = doc(json!({
        "kind": "item",
        "statements": {
            "P1": [{
                "value": { "type": "item", "value": "E5" },
                "qualifiers": { "P3": [{ "type": "somevalue" }] },
                "references": [{ "P4": [{ "type": "item", "value": "E100" }] }]
            }],
            "P7": [{ "value": { "type": "property", "value": "P2" } }],
            "P8": [{ "value": { "type": "quantity", "amount": "1", "unit": "E9" } }],
            "P13": [{ "value": { "type": "globe_coordinate", "lat": 0.0, "lon": 0.0, "precision": 1.0, "globe": "E405" } }]
        }
    }));
    let refs = referenced_ids(&d);
    assert_eq!(refs.properties, [1, 3, 4, 7, 8, 13].map(p).into());
    assert_eq!(
        refs.entities,
        ["E5", "E100", "P2", "E9", "E405"].map(e).into()
    );
    // entity_link rows: values and property keys together.
    assert_eq!(refs.all().len(), 11);
}

#[test]
fn valid_document_passes() {
    let d = doc(json!({
        "kind": "item",
        "statements": {
            "P1": [{
                "value": { "type": "item", "value": "E5" },
                "qualifiers": { "P3": [{ "type": "time", "value": "1843", "precision": "year", "calendar": "gregorian" }] },
                "references": [{ "P4": [{ "type": "item", "value": "E100" }] }]
            }],
            "P2": [{ "value": { "type": "somevalue" } }],
            "P6": [{ "value": { "type": "novalue" } }],
            "P7": [{ "value": { "type": "property", "value": "P2" } }]
        }
    }));
    let r = resolved(&["E5", "E100"]);
    assert_eq!(validate(&d, &ValidationConfig::default(), &r), Ok(()));
}

#[test]
fn unknown_properties_and_missing_entities() {
    let d = doc(json!({
        "kind": "item",
        "statements": {
            "P1": [{
                "value": { "type": "item", "value": "E999" },
                "qualifiers": { "P99": [{ "type": "somevalue" }] },
                "references": [{ "P4": [{ "type": "item", "value": "E100" }] }]
            }],
            "P7": [{ "value": { "type": "property", "value": "P42" } }],
            "P8": [{ "value": { "type": "quantity", "amount": "1", "unit": "E77" } }],
            "P98": [{ "value": { "type": "string", "value": "x" } }]
        }
    }));
    let errs = check_references(&d, &resolved(&[]));
    assert_eq!(
        codes(&errs),
        [
            ("statements.P1[0].value", "entity_not_found"),
            ("statements.P1[0].qualifiers.P99", "property_not_found"),
            ("statements.P1[0].references[0].P4[0]", "entity_not_found"),
            ("statements.P7[0].value", "entity_not_found"),
            ("statements.P8[0].value", "entity_not_found"),
            ("statements.P98", "property_not_found"),
        ]
    );
    let json = serde_json::to_value(&errs[0]).unwrap();
    assert_eq!(json["params"], json!({ "id": "E999" }));
    assert_eq!(json["message"], "E999 does not exist");
}

#[test]
fn datatype_must_match() {
    let d = doc(json!({
        "kind": "item",
        "statements": {
            "P1": [{ "value": { "type": "string", "value": "insan" } }],
            "P2": [{ "value": { "type": "time", "value": "1815", "precision": "year", "calendar": "gregorian" },
                     "qualifiers": { "P3": [{ "type": "item", "value": "E5" }] } }],
            "P7": [{ "value": { "type": "item", "value": "E5" } }]
        }
    }));
    let errs = check_references(&d, &resolved(&["E5"]));
    assert_eq!(
        codes(&errs),
        [
            ("statements.P1[0].value", "datatype_mismatch"),
            ("statements.P2[0].qualifiers.P3[0]", "datatype_mismatch"),
            ("statements.P7[0].value", "datatype_mismatch"),
        ]
    );
    let json = serde_json::to_value(&errs[0]).unwrap();
    assert_eq!(
        json["params"],
        json!({ "expected": "item", "actual": "string" })
    );
}

#[test]
fn somevalue_and_novalue_fit_every_datatype() {
    let d = doc(json!({
        "kind": "item",
        "statements": {
            "P2": [{ "value": { "type": "somevalue" } }],
            "P5": [{ "value": { "type": "novalue" } }],
            "P8": [{ "value": { "type": "somevalue" }, "qualifiers": { "P3": [{ "type": "novalue" }] } }]
        }
    }));
    assert!(check_references(&d, &resolved(&[])).is_empty());
}

#[test]
fn property_values_resolve_from_the_property_cache() {
    // P2 is in the property cache but not in `entities`: it still exists.
    let d = doc(
        json!({ "kind": "item", "statements": { "P7": [{ "value": { "type": "property", "value": "P2" } }] } }),
    );
    assert!(check_references(&d, &resolved(&[])).is_empty());
}

#[test]
fn statement_ids_on_create_and_update() {
    let d = doc(json!({
        "kind": "item",
        "statements": { "P1": [{ "id": ID1, "value": { "type": "item", "value": "E5" } }] }
    }));

    // Create: no stored statements, so any id is unknown.
    let errs = check_references(&d, &resolved(&["E5"]));
    assert_eq!(
        codes(&errs),
        [("statements.P1[0].id", "unknown_statement_id")]
    );
    assert!(errs[0].statement_id.is_some());

    // Update: the id belongs to the stored entity under P1.
    let mut r = resolved(&["E5"]);
    let id = StatementId(ID1.parse().unwrap());
    r.stored_statements.insert(id, p(1));
    assert!(check_references(&d, &r).is_empty());

    // Update: the same id was stored under P6.
    r.stored_statements.insert(id, p(6));
    let errs = check_references(&d, &r);
    assert_eq!(
        codes(&errs),
        [("statements.P1[0].id", "statement_property_changed")]
    );
}

#[test]
fn validate_combines_both_layers() {
    let d = doc(json!({
        "kind": "item",
        "labels": { "tr": "" },
        "statements": { "P1": [{ "value": { "type": "item", "value": "E999" } }] }
    }));
    let errs = validate(&d, &ValidationConfig::default(), &resolved(&[])).unwrap_err();
    assert_eq!(
        codes(&errs),
        [
            ("labels.tr", "empty_text"),
            ("statements.P1[0].value", "entity_not_found")
        ]
    );
}

#[test]
fn collect_fetch_validate_flow() {
    // What the server does on every write.
    let d = doc(json!({
        "kind": "item",
        "statements": { "P1": [{ "value": { "type": "item", "value": "E5" } }] }
    }));
    // 1. collect
    let refs = referenced_ids(&d);
    // 2. fetch: properties from the cache, entities with one query (simulated).
    let cache = properties();
    let in_db: HashSet<EntityId> = [e("E5")].into();
    let resolved = Resolved {
        properties: refs
            .properties
            .iter()
            .filter_map(|p| cache.get(p).map(|d| (*p, *d)))
            .collect(),
        entities: refs
            .entities
            .iter()
            .copied()
            .filter(|id| in_db.contains(id))
            .collect(),
        stored_statements: HashMap::new(),
        type_property: Some(p(1)),
    };
    // 3. validate
    assert_eq!(
        validate(&d, &ValidationConfig::default(), &resolved),
        Ok(())
    );
}

//! JSON form of the data model (docs/ARCHITECTURE.md §6).

use olobase_core::*;
use serde_json::json;

fn p(n: u64) -> PropertyId {
    PropertyId::new(n).unwrap()
}

/// The example document from the architecture doc, extended with every value type.
fn example() -> serde_json::Value {
    json!({
        "kind": "item",
        "labels": { "en": "Ada Lovelace", "tr": "Ada Lovelace" },
        "descriptions": { "tr": "matematikçi" },
        "aliases": { "en": ["Augusta Ada King"] },
        "statements": {
            "P1": [{
                "id": "6f1c2a3e-0000-4000-8000-000000000001",
                "rank": "normal",
                "value": { "type": "item", "value": "E5" },
                "qualifiers": {
                    "P3": [{ "type": "time", "value": "1843", "precision": "year", "calendar": "gregorian" }]
                },
                "references": [{ "P4": [{ "type": "item", "value": "E100" }] }]
            }],
            "P2": [{
                "id": "a91e0000-0000-4000-8000-000000000002",
                "rank": "preferred",
                "value": { "type": "somevalue" }
            }],
            "P6": [{ "rank": "normal", "value": { "type": "novalue" } }],
            "P7": [{ "rank": "normal", "value": { "type": "property", "value": "P1" } }],
            "P8": [{ "rank": "normal", "value": { "type": "string", "value": "abc" } }],
            "P9": [{ "rank": "normal", "value": { "type": "text", "text": "İstanbul", "lang": "tr" } }],
            "P10": [{ "rank": "deprecated", "value": { "type": "external_id", "value": "Q7259" } }],
            "P11": [{ "rank": "normal", "value": { "type": "url", "value": "https://example.org" } }],
            "P12": [{ "rank": "normal", "value": {
                "type": "quantity", "amount": "1.50", "unit": "E9",
                "bounds": { "lower": "1.45", "upper": "1.55" }
            } }],
            "P13": [{ "rank": "normal", "value": {
                "type": "globe_coordinate", "lat": 41.0082, "lon": 28.9784, "precision": 0.0001
            } }]
        }
    })
}

#[test]
fn round_trip_is_lossless() {
    let input = example();
    let doc: EntityDoc = serde_json::from_value(input.clone()).unwrap();
    assert_eq!(serde_json::to_value(&doc).unwrap(), input);
}

#[test]
fn parsed_structure() {
    let doc: EntityDoc = serde_json::from_value(example()).unwrap();
    assert_eq!(doc.kind, EntityKind::Item);

    let s = &doc.statements[&p(1)][0];
    assert!(s.id.is_some());
    assert_eq!(
        s.value,
        SnakValue::Value(Value::Item {
            value: "E5".parse().unwrap()
        })
    );
    assert_eq!(s.value.value().unwrap().datatype(), Datatype::Item);
    assert_eq!(s.references[0][&p(4)].len(), 1);

    assert_eq!(doc.statements[&p(2)][0].value, SnakValue::SomeValue);
    assert_eq!(doc.statements[&p(2)][0].rank, Rank::Preferred);
    assert_eq!(doc.statements[&p(6)][0].value, SnakValue::NoValue);
    assert_eq!(
        doc.statements[&p(6)][0].id,
        None,
        "new statements have no id"
    );

    match doc.statements[&p(12)][0].value.value().unwrap() {
        Value::Quantity { amount, bounds, .. } => {
            assert_eq!(amount.to_string(), "1.50", "decimal precision is kept");
            assert!(bounds.is_some());
        }
        other => panic!("expected quantity, got {other:?}"),
    }
}

#[test]
fn defaults_for_omitted_fields() {
    let doc: EntityDoc = serde_json::from_value(json!({
        "kind": "item",
        "statements": { "P1": [{ "value": { "type": "item", "value": "E5" } }] }
    }))
    .unwrap();
    let s = &doc.statements[&p(1)][0];
    assert_eq!(s.rank, Rank::Normal);
    assert!(s.qualifiers.is_empty() && s.references.is_empty());
    assert!(doc.labels.is_empty());
}

#[test]
fn statements_are_ordered_by_property_number() {
    let doc: EntityDoc = serde_json::from_value(example()).unwrap();
    let keys: Vec<String> = doc.statements.keys().map(|k| k.to_string()).collect();
    assert_eq!(keys[..4], ["P1", "P2", "P6", "P7"]);
    assert_eq!(
        keys.last().unwrap(),
        "P13",
        "P13 sorts after P2, not before"
    );
}

#[test]
fn property_entity() {
    let input = json!({
        "id": "P5",
        "rev": 3,
        "kind": "property",
        "datatype": "external_id",
        "formatter_url": "https://www.wikidata.org/wiki/$1",
        "equivalent_iri": "http://www.wikidata.org/entity/$1",
        "labels": { "en": "Wikidata ID", "tr": "Wikidata kimliği" }
    });
    let entity: Entity = serde_json::from_value(input.clone()).unwrap();
    assert_eq!(entity.id, EntityId::Property(p(5)));
    assert_eq!(entity.id.kind(), EntityKind::Property);
    assert_eq!(entity.doc.datatype, Some(Datatype::ExternalId));
    assert_eq!(serde_json::to_value(&entity).unwrap(), input);
}

#[test]
fn language_tags_are_canonicalised() {
    let doc: EntityDoc =
        serde_json::from_value(json!({ "kind": "item", "labels": { "DE-at": "Wien" } })).unwrap();
    assert_eq!(
        serde_json::to_value(&doc).unwrap()["labels"],
        json!({ "de-AT": "Wien" })
    );
}

#[test]
fn ids() {
    assert_eq!("E42".parse::<ItemId>().unwrap().number(), 42);
    assert_eq!("P1".parse::<EntityId>().unwrap().to_string(), "P1");
    assert_eq!("E7".parse::<EntityId>().unwrap().kind(), EntityKind::Item);
    for bad in [
        "E0",
        "E042",
        "E",
        "e42",
        "Q42",
        "E-1",
        "E4a",
        " E4",
        "E18446744073709551616",
    ] {
        assert!(bad.parse::<ItemId>().is_err(), "`{bad}` should be rejected");
    }
    assert!("P1".parse::<ItemId>().is_err());
    assert!(ItemId::new(0).is_none());
}

fn parse_err(v: serde_json::Value) -> String {
    serde_json::from_value::<EntityDoc>(v)
        .unwrap_err()
        .to_string()
}

#[test]
fn rejects_bad_input() {
    // Unknown value type.
    let e = parse_err(
        json!({ "kind": "item", "statements": { "P1": [{ "value": { "type": "colour", "value": "red" } }] } }),
    );
    assert!(e.contains("colour"), "{e}");

    // Missing `type`.
    let e = parse_err(
        json!({ "kind": "item", "statements": { "P1": [{ "value": { "value": "E5" } }] } }),
    );
    assert!(e.contains("type"), "{e}");

    // Item value pointing at a property id.
    let e = parse_err(
        json!({ "kind": "item", "statements": { "P1": [{ "value": { "type": "item", "value": "P5" } }] } }),
    );
    assert!(e.contains("P5"), "{e}");

    // Bad statement key.
    let e = parse_err(json!({ "kind": "item", "statements": { "E1": [] } }));
    assert!(e.contains("E1"), "{e}");

    // Unknown field (typo) is rejected, not silently dropped.
    let e = parse_err(json!({ "kind": "item", "lables": { "en": "x" } }));
    assert!(e.contains("lables"), "{e}");

    // Extra field on somevalue.
    let e = parse_err(
        json!({ "kind": "item", "statements": { "P1": [{ "value": { "type": "novalue", "value": "E5" } }] } }),
    );
    assert!(e.contains("value"), "{e}");

    // Bad language tag.
    let e = parse_err(json!({ "kind": "item", "labels": { "tr_TR": "x" } }));
    assert!(e.contains("tr_TR"), "{e}");

    // Decimal given as a JSON number is rejected (must be a string, to keep precision).
    assert!(serde_json::from_value::<Value>(json!({ "type": "quantity", "amount": 1.5 })).is_err());
}

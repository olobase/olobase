//! The search document every engine indexes.

use olobase_core::*;
use serde_json::json;

fn entity(v: serde_json::Value) -> Entity {
    serde_json::from_value(v).expect("valid entity")
}

#[test]
fn search_doc_holds_terms_types_and_values() {
    let e = entity(json!({
        "id": "E7", "rev": 3, "kind": "item",
        "labels": { "tr": "IRMAK", "en": "River Kızılırmak" },
        "aliases": { "tr": ["Halys", "Kızıl Irmak"] },
        "descriptions": { "en": "longest river in Turkey" },
        "statements": {
            "P1": [
                { "value": { "type": "item", "value": "E2" } },
                { "value": { "type": "item", "value": "E3" }, "rank": "deprecated" },
                { "value": { "type": "item", "value": "E2" } }
            ],
            "P4": [{ "value": { "type": "external_id", "value": "Q45472" } }],
            "P5": [
                { "value": { "type": "string", "value": "ABC-1" } },
                { "value": { "type": "string", "value": "old" }, "rank": "deprecated" },
                { "value": { "type": "somevalue" } }
            ],
            "P6": [{ "value": { "type": "item", "value": "E9" } }]
        }
    }));
    let d = search_doc(&e, Some("P1".parse().unwrap()));
    assert_eq!(d.id.to_string(), "E7");
    assert_eq!(d.kind, EntityKind::Item);
    // Normalized for each term's own language: Turkish dotless ı.
    let tr = d
        .labels
        .iter()
        .find(|t| t.lang.to_string() == "tr")
        .unwrap();
    assert_eq!((tr.text.as_str(), tr.norm.as_str()), ("IRMAK", "ırmak"));
    let en = d
        .labels
        .iter()
        .find(|t| t.lang.to_string() == "en")
        .unwrap();
    assert_eq!(en.norm, "river kızılırmak");
    assert_eq!(d.aliases.len(), 2);
    assert_eq!(d.descriptions.len(), 1);
    // Type values without deprecated ones and duplicates; other item values are not types.
    assert_eq!(
        d.types.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
        ["E2"]
    );
    assert_eq!(d.values, ["Q45472", "ABC-1"]);
}

#[test]
fn search_doc_of_property_and_without_type_property() {
    let e = entity(json!({
        "id": "P3", "rev": 1, "kind": "property", "datatype": "external_id",
        "key": "wikidata_id", "labels": { "en": "Wikidata ID" }
    }));
    let d = search_doc(&e, None);
    assert_eq!(d.key.as_deref(), Some("wikidata_id"));
    assert_eq!(d.datatype, Some(Datatype::ExternalId));
    assert!(d.types.is_empty() && d.values.is_empty());
    let j = serde_json::to_value(&d).unwrap();
    assert_eq!(j["kind"], "property");
    assert_eq!(j["labels"][0]["norm"], "wikidata id");
}

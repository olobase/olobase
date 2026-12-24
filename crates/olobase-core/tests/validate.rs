//! Structural validation (layer 1).

use olobase_core::validate::check_time;
use olobase_core::*;
use serde_json::json;

fn doc(v: serde_json::Value) -> EntityDoc {
    serde_json::from_value(v).unwrap()
}

fn errors(v: serde_json::Value) -> Vec<(String, &'static str)> {
    check_structure(&doc(v), &ValidationConfig::default())
        .into_iter()
        .map(|e| (e.path, e.code))
        .collect()
}

fn item_with(property: &str, value: serde_json::Value) -> serde_json::Value {
    json!({ "kind": "item", "statements": { property: [{ "value": value }] } })
}

#[test]
fn valid_document_has_no_errors() {
    let errs = errors(json!({
        "kind": "item",
        "labels": { "tr": "Ada Lovelace", "en": "Ada Lovelace" },
        "descriptions": { "tr": "matematikçi" },
        "aliases": { "en": ["Augusta Ada King", "Ada King"] },
        "statements": {
            "P1": [{
                "id": "6f1c2a3e-0000-4000-8000-000000000001",
                "value": { "type": "item", "value": "E5" },
                "qualifiers": { "P3": [{ "type": "time", "value": "1843", "precision": "year", "calendar": "gregorian" }] },
                "references": [{ "P4": [{ "type": "item", "value": "E100" }] }]
            }],
            "P2": [{ "value": { "type": "time", "value": "1815-12-10", "precision": "day", "calendar": "gregorian" } }],
            "P6": [{ "value": { "type": "novalue" } }],
            "P11": [{ "value": { "type": "url", "value": "https://example.org/a?b=c" } }],
            "P12": [{ "value": { "type": "quantity", "amount": "1.50", "bounds": { "lower": "1.45", "upper": "1.55" } } }],
            "P13": [{ "value": { "type": "globe_coordinate", "lat": 41.0, "lon": 28.9, "precision": 0.001 } }]
        }
    }));
    assert!(errs.is_empty(), "{errs:?}");
}

#[test]
fn reports_all_errors_with_paths() {
    let errs = errors(json!({
        "kind": "item",
        "labels": { "tr": " Ada" },
        "statements": {
            "P1": [{ "value": { "type": "item", "value": "E5" } },
                   { "value": { "type": "url", "value": "ftp://example.org" } }],
            "P2": [{ "value": { "type": "somevalue" },
                     "qualifiers": { "P3": [{ "type": "time", "value": "1843-02-30", "precision": "day", "calendar": "gregorian" }] } }]
        }
    }));
    assert_eq!(
        errs,
        [
            ("labels.tr".to_owned(), "surrounding_whitespace"),
            ("statements.P1[1].value".to_owned(), "invalid_url"),
            (
                "statements.P2[0].qualifiers.P3[0]".to_owned(),
                "invalid_time"
            ),
        ],
        "validation does not stop at the first error"
    );
}

#[test]
fn statement_id_is_reported() {
    let d = doc(item_with("P1", json!({ "type": "url", "value": "nope" })));
    let errs = check_structure(&d, &ValidationConfig::default());
    assert_eq!(errs[0].statement_id, None, "new statement has no id");

    let d = doc(json!({ "kind": "item", "statements": { "P1": [{
        "id": "6f1c2a3e-0000-4000-8000-000000000001",
        "value": { "type": "url", "value": "nope" } }] } }));
    let errs = check_structure(&d, &ValidationConfig::default());
    assert!(errs[0].statement_id.is_some());
    let json = serde_json::to_value(&errs[0]).unwrap();
    assert_eq!(json["path"], "statements.P1[0].value");
    assert_eq!(json["statement_id"], "6f1c2a3e-0000-4000-8000-000000000001");
}

#[test]
fn properties_and_schemas_need_a_label() {
    assert_eq!(
        errors(json!({ "kind": "property", "key": "p_x", "datatype": "string" })),
        [("labels".into(), "missing_label")]
    );
    assert_eq!(
        errors(
            json!({ "kind": "property", "key": "p_x", "datatype": "string", "descriptions": { "en": "only a description" } })
        ),
        [("labels".into(), "missing_label")]
    );
    // Items may have no label.
    assert_eq!(errors(json!({ "kind": "item" })), []);
}

#[test]
fn kind_and_datatype() {
    assert_eq!(
        errors(json!({ "kind": "property", "labels": { "en": "x" }, "key": "p_x" })),
        [("datatype".into(), "missing_datatype")]
    );
    assert_eq!(
        errors(json!({ "kind": "item", "datatype": "string" })),
        [("datatype".into(), "unexpected_field")]
    );
    assert_eq!(
        errors(
            json!({ "kind": "property", "labels": { "en": "x" }, "key": "p_x", "datatype": "string", "formatter_url": "https://x.org/$1" })
        ),
        [("formatter_url".into(), "unexpected_field")]
    );
    assert_eq!(
        errors(
            json!({ "kind": "property", "labels": { "en": "x" }, "key": "p_x", "datatype": "external_id", "equivalent_iri": "http://www.wikidata.org/entity/" })
        ),
        [("equivalent_iri".into(), "invalid_url_template")]
    );
    assert!(
        errors(json!({
            "kind": "property", "labels": { "en": "x" }, "key": "p_x", "datatype": "external_id",
            "formatter_url": "https://www.wikidata.org/wiki/$1",
            "equivalent_iri": "http://www.wikidata.org/entity/$1"
        }))
        .is_empty()
    );
}

#[test]
fn languages() {
    let config = ValidationConfig {
        languages: ["tr", "en"].iter().map(|l| l.parse().unwrap()).collect(),
    };
    let d = doc(json!({
        "kind": "item",
        "labels": { "tr": "İstanbul", "de": "Istanbul" },
        "statements": { "P9": [{ "value": { "type": "text", "text": "Konstantinopel", "lang": "de" } }] }
    }));
    let codes: Vec<_> = check_structure(&d, &config)
        .into_iter()
        .map(|e| (e.path, e.code))
        .collect();
    assert_eq!(
        codes,
        [
            ("labels.de".to_owned(), "language_not_allowed"),
            ("statements.P9[0].value".to_owned(), "language_not_allowed"),
        ]
    );
}

#[test]
fn terms() {
    let long = "a".repeat(251);
    let errs = errors(json!({
        "kind": "item",
        "labels": { "en": "", "tr": long, "de": "a\u{0007}b" }
    }));
    assert_eq!(
        errs,
        [
            ("labels.de".to_owned(), "control_character"),
            ("labels.en".to_owned(), "empty_text"),
            ("labels.tr".to_owned(), "text_too_long"),
        ]
    );
}

#[test]
fn aliases_compare_normalised() {
    // Turkish-aware: "İSTANBUL" and "istanbul" are the same alias in Turkish.
    let errs = errors(json!({
        "kind": "item",
        "labels": { "tr": "İstanbul" },
        "aliases": { "tr": ["Konstantiniyye", "KONSTANTİNİYYE", "istanbul"] }
    }));
    assert_eq!(
        errs,
        [
            ("aliases.tr[1]".to_owned(), "duplicate_alias"),
            ("aliases.tr[2]".to_owned(), "alias_equals_label"),
        ]
    );
}

#[test]
fn values() {
    let cases = [
        (json!({ "type": "string", "value": "" }), "empty_text"),
        (
            json!({ "type": "external_id", "value": "Q42 " }),
            "surrounding_whitespace",
        ),
        (
            json!({ "type": "url", "value": "https://exa mple.org" }),
            "invalid_url",
        ),
        (json!({ "type": "url", "value": "https://" }), "invalid_url"),
        (
            json!({ "type": "quantity", "amount": "2", "bounds": { "lower": "3", "upper": "4" } }),
            "invalid_bounds",
        ),
        (
            json!({ "type": "globe_coordinate", "lat": 91.0, "lon": 0.0, "precision": 1.0 }),
            "invalid_coordinate",
        ),
        (
            json!({ "type": "globe_coordinate", "lat": 0.0, "lon": 0.0, "precision": 0.0 }),
            "invalid_coordinate",
        ),
    ];
    for (value, code) in cases {
        let errs = errors(item_with("P1", value.clone()));
        assert_eq!(
            errs,
            [("statements.P1[0].value".to_owned(), code)],
            "{value}"
        );
    }
}

#[test]
fn structure_errors() {
    let errs = errors(json!({ "kind": "item", "statements": { "P1": [
        { "id": "6f1c2a3e-0000-4000-8000-000000000001", "value": { "type": "novalue" },
          "qualifiers": { "P3": [] }, "references": [{}] },
        { "id": "6f1c2a3e-0000-4000-8000-000000000001", "value": { "type": "novalue" } }
    ] } }));
    assert_eq!(
        errs,
        [
            ("statements.P1[0].qualifiers.P3".to_owned(), "empty_list"),
            (
                "statements.P1[0].references[0]".to_owned(),
                "empty_reference"
            ),
            ("statements.P1[1].id".to_owned(), "duplicate_statement_id"),
        ]
    );
}

#[test]
fn time_formats() {
    use Calendar::*;
    use TimePrecision::*;
    let ok = [
        ("1843", Year, Gregorian),
        ("0500", Century, Gregorian),
        ("-0500", Year, Julian),
        ("-13800000000", BillionYears, Gregorian),
        ("1815-12", Month, Gregorian),
        ("1815-12-10", Day, Gregorian),
        ("2000-02-29", Day, Gregorian),
        ("1900-02-29", Day, Julian),
        ("1815-12-10T14Z", Hour, Gregorian),
        ("1815-12-10T14:30Z", Minute, Gregorian),
        ("1815-12-10T23:59:59Z", Second, Gregorian),
    ];
    for (value, p, c) in ok {
        assert_eq!(check_time(value, p, c), Ok(()), "{value} {p:?} {c:?}");
    }
    let bad = [
        ("843", Year, Gregorian),                // fewer than 4 digits
        ("1843-01", Year, Gregorian),            // more detail than the precision
        ("1843", Day, Gregorian),                // less detail than the precision
        ("1843-13", Month, Gregorian),           // month 13
        ("1900-02-29", Day, Gregorian),          // 1900 is not a Gregorian leap year
        ("1815-04-31", Day, Gregorian),          // April has 30 days
        ("1815-12-10T14:30", Minute, Gregorian), // missing Z
        ("1815-12-10T24Z", Hour, Gregorian),     // hour 24
        ("1815-12-10T14Z", Minute, Gregorian),
        ("18a5", Year, Gregorian),
        ("+1843", Year, Gregorian),
        ("1815-1-10", Day, Gregorian),
    ];
    for (value, p, c) in bad {
        assert!(
            check_time(value, p, c).is_err(),
            "`{value}` {p:?} should be rejected"
        );
    }
}

#[test]
fn property_keys() {
    use olobase_core::validate::is_valid_key;
    for ok in [
        "instance_of",
        "p",
        "date_of_birth",
        "wikidata_id",
        "p1x",
        "e_7",
        "x2",
    ] {
        assert!(is_valid_key(ok), "{ok}");
    }
    for bad in [
        "",
        "Instance_of",
        "1abc",
        "_x",
        "instance-of",
        "instance of",
        "p12",
        "e7",
        "ö",
    ] {
        assert!(!is_valid_key(bad), "{bad}");
    }
    assert!(!is_valid_key(&"a".repeat(65)));
}

#[test]
fn suggested_keys() {
    use olobase_core::validate::suggest_key;
    use std::collections::BTreeMap;
    let labels = |pairs: &[(&str, &str)]| -> BTreeMap<olobase_core::LangTag, String> {
        pairs
            .iter()
            .map(|(l, v)| (l.parse().unwrap(), v.to_string()))
            .collect()
    };
    assert_eq!(
        suggest_key(&labels(&[("en", "instance of"), ("tr", "örneği")])).as_deref(),
        Some("instance_of")
    );
    assert_eq!(
        suggest_key(&labels(&[("tr", "doğum tarihi")])).as_deref(),
        Some("dogum_tarihi")
    );
    assert_eq!(
        suggest_key(&labels(&[("tr", "İl / ilçe")])).as_deref(),
        Some("il_ilce")
    );
    assert_eq!(
        suggest_key(&labels(&[("de", "Straße (Name)")])).as_deref(),
        Some("strasse_name")
    );
    assert_eq!(
        suggest_key(&labels(&[("en", "ISBN-13")])).as_deref(),
        Some("isbn_13")
    );
    assert_eq!(
        suggest_key(&labels(&[("en", "2nd author")])).as_deref(),
        Some("p_2nd_author")
    );
    assert_eq!(
        suggest_key(&labels(&[("en", "P12")])),
        None,
        "looks like an ID"
    );
    assert_eq!(suggest_key(&labels(&[("ja", "著者")])), None);
    assert_eq!(suggest_key(&labels(&[])), None);
}

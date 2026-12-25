//! RDF generation.

use olobase_core::rdf::*;
use olobase_core::*;
use serde_json::json;

const BASE: &str = "https://data.example.org";
const S1: &str = "6f1c2a3e-0000-4000-8000-000000000001";

fn entity(v: serde_json::Value) -> Entity {
    serde_json::from_value(v).unwrap()
}

fn ctx() -> RdfContext {
    let mut c = RdfContext::new(BASE);
    c.equivalent_iris.insert(
        PropertyId::new(5).unwrap(),
        "http://www.wikidata.org/entity/$1".into(),
    );
    c
}

fn nt(e: &Entity) -> String {
    to_ntriples(&entity_triples(e, &ctx()))
}

/// Asserts that every expected N-Triples line is present.
fn assert_has(nt: &str, lines: &[&str]) {
    for line in lines {
        assert!(
            nt.lines().any(|l| l == *line),
            "missing:\n  {line}\nin:\n{nt}"
        );
    }
}

fn assert_lacks(nt: &str, fragment: &str) {
    assert!(!nt.contains(fragment), "unexpected `{fragment}` in:\n{nt}");
}

fn ada() -> Entity {
    entity(json!({
        "id": "E42", "rev": 3, "kind": "item",
        "labels": { "en": "Ada Lovelace", "tr": "Ada Lovelace" },
        "descriptions": { "tr": "matematikçi" },
        "aliases": { "en": ["Augusta Ada King"] },
        "statements": {
            "P1": [{
                "id": S1, "rank": "normal",
                "value": { "type": "item", "value": "E5" },
                "qualifiers": { "P3": [{ "type": "time", "value": "1843", "precision": "year", "calendar": "gregorian" }] },
                "references": [{ "P4": [{ "type": "item", "value": "E100" }] }]
            }]
        }
    }))
}

#[test]
fn architecture_doc_example() {
    let out = nt(&ada());
    let e = "<https://data.example.org/entity/E42>";
    let s = format!("<https://data.example.org/statement/{S1}>");
    assert_has(
        &out,
        &[
            &format!(
                "{e} <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://olobase.org/ns#Item> ."
            ),
            &format!("{e} <http://www.w3.org/2000/01/rdf-schema#label> \"Ada Lovelace\"@en ."),
            &format!("{e} <http://schema.org/description> \"matematikçi\"@tr ."),
            &format!(
                "{e} <http://www.w3.org/2004/02/skos/core#altLabel> \"Augusta Ada King\"@en ."
            ),
            &format!(
                "{e} <https://data.example.org/prop/direct/P1> <https://data.example.org/entity/E5> ."
            ),
            &format!("{e} <https://data.example.org/prop/P1> {s} ."),
            &format!(
                "{s} <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://olobase.org/ns#Statement> ."
            ),
            &format!(
                "{s} <https://data.example.org/prop/value/P1> <https://data.example.org/entity/E5> ."
            ),
            &format!("{s} <https://olobase.org/ns#rank> <https://olobase.org/ns#NormalRank> ."),
            &format!(
                "{s} <https://data.example.org/prop/qualifier/P3> \"1843\"^^<http://www.w3.org/2001/XMLSchema#gYear> ."
            ),
            &format!(
                "{s} <https://olobase.org/ns#reference> _:s6f1c2a3e000040008000000000000001r0 ."
            ),
            "_:s6f1c2a3e000040008000000000000001r0 <https://data.example.org/prop/reference/P4> <https://data.example.org/entity/E100> .",
        ],
    );
}

#[test]
fn deterministic() {
    assert_eq!(nt(&ada()), nt(&ada()));
}

#[test]
fn property_entity() {
    let out = nt(&entity(json!({
        "id": "P1", "rev": 1, "kind": "property", "datatype": "item",
        "labels": { "tr": "örneği" }
    })));
    let p = "<https://data.example.org/entity/P1>";
    assert_has(
        &out,
        &[
            &format!(
                "{p} <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://olobase.org/ns#Property> ."
            ),
            &format!("{p} <https://olobase.org/ns#datatype> <https://olobase.org/ns#Item> ."),
            &format!("{p} <http://www.w3.org/2000/01/rdf-schema#label> \"örneği\"@tr ."),
        ],
    );
}

#[test]
fn direct_edges_follow_rank() {
    let out = nt(&entity(json!({
        "id": "E1", "rev": 1, "kind": "item",
        "statements": {
            "P1": [
                { "id": "00000000-0000-4000-8000-000000000001", "rank": "preferred", "value": { "type": "item", "value": "E10" } },
                { "id": "00000000-0000-4000-8000-000000000002", "rank": "normal",    "value": { "type": "item", "value": "E11" } },
                { "id": "00000000-0000-4000-8000-000000000003", "rank": "deprecated","value": { "type": "item", "value": "E12" } }
            ],
            "P6": [
                { "id": "00000000-0000-4000-8000-000000000004", "rank": "normal",     "value": { "type": "item", "value": "E20" } },
                { "id": "00000000-0000-4000-8000-000000000005", "rank": "deprecated", "value": { "type": "item", "value": "E21" } }
            ]
        }
    })));
    let d = "<https://data.example.org/entity/E1> <https://data.example.org/prop/direct/";
    assert_has(
        &out,
        &[
            &format!("{d}P1> <https://data.example.org/entity/E10> ."),
            &format!("{d}P6> <https://data.example.org/entity/E20> ."),
        ],
    );
    // Preferred exists → normal is not a direct edge; deprecated never is.
    assert_lacks(
        &out,
        &format!("{d}P1> <https://data.example.org/entity/E11>"),
    );
    assert_lacks(
        &out,
        &format!("{d}P1> <https://data.example.org/entity/E12>"),
    );
    assert_lacks(
        &out,
        &format!("{d}P6> <https://data.example.org/entity/E21>"),
    );
    // But every statement keeps its full statement node.
    assert!(out.contains("prop/value/P1> <https://data.example.org/entity/E12>"));
    assert!(out.contains("ns#DeprecatedRank"));
}

#[test]
fn somevalue_and_novalue() {
    let out = nt(&entity(json!({
        "id": "E42", "rev": 1, "kind": "item",
        "statements": {
            "P2": [{ "id": S1, "value": { "type": "somevalue" } }],
            "P6": [{ "id": "00000000-0000-4000-8000-000000000009", "value": { "type": "novalue" },
                     "qualifiers": { "P3": [{ "type": "somevalue" }] } }]
        }
    })));
    let s = format!("<https://data.example.org/statement/{S1}>");
    let s9 = "<https://data.example.org/statement/00000000-0000-4000-8000-000000000009>";
    assert_has(
        &out,
        &[
            // Unknown value: blank node, in the statement and as a direct edge.
            &format!(
                "{s} <https://data.example.org/prop/value/P2> _:s6f1c2a3e000040008000000000000001v ."
            ),
            "<https://data.example.org/entity/E42> <https://data.example.org/prop/direct/P2> _:s6f1c2a3e000040008000000000000001d .",
            // No value: a class on the statement node and on the entity.
            &format!(
                "{s9} <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://data.example.org/prop/novalue/P6> ."
            ),
            "<https://data.example.org/entity/E42> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://data.example.org/prop/novalue/P6> .",
            &format!(
                "{s9} <https://data.example.org/prop/qualifier/P3> _:s00000000000040008000000000000009qP3x0 ."
            ),
        ],
    );
}

fn value_object(value: serde_json::Value) -> String {
    let e = entity(json!({
        "id": "E1", "rev": 1, "kind": "item",
        "statements": { "P9": [{ "id": S1, "value": value }] }
    }));
    let out = nt(&e);
    let prefix = format!(
        "<https://data.example.org/statement/{S1}> <https://data.example.org/prop/value/P9> "
    );
    out.lines()
        .find_map(|l| {
            l.strip_prefix(&prefix)
                .map(|o| o.trim_end_matches(" .").to_owned())
        })
        .unwrap_or_else(|| panic!("no value line in:\n{out}"))
}

#[test]
fn value_mapping() {
    let xsd = "http://www.w3.org/2001/XMLSchema#";
    let cases = [
        (json!({ "type": "item", "value": "E5" }), "<https://data.example.org/entity/E5>".to_owned()),
        (json!({ "type": "property", "value": "P2" }), "<https://data.example.org/entity/P2>".to_owned()),
        (json!({ "type": "string", "value": "a \"q\" \\ b\nc" }), r#""a \"q\" \\ b\nc""#.to_owned()),
        (json!({ "type": "external_id", "value": "Q42" }), "\"Q42\"".to_owned()),
        (json!({ "type": "text", "text": "İstanbul", "lang": "tr" }), "\"İstanbul\"@tr".to_owned()),
        (json!({ "type": "url", "value": "https://example.org/a b|c" }), "<https://example.org/a%20b%7Cc>".to_owned()),
        (json!({ "type": "quantity", "amount": "1.50", "unit": "E9" }), format!("\"1.5\"^^<{xsd}decimal>")),
        (json!({ "type": "time", "value": "1843", "precision": "year", "calendar": "gregorian" }), format!("\"1843\"^^<{xsd}gYear>")),
        (json!({ "type": "time", "value": "-0500", "precision": "century", "calendar": "julian" }), format!("\"-0500\"^^<{xsd}gYear>")),
        (json!({ "type": "time", "value": "1815-12", "precision": "month", "calendar": "gregorian" }), format!("\"1815-12\"^^<{xsd}gYearMonth>")),
        (json!({ "type": "time", "value": "1815-12-10", "precision": "day", "calendar": "gregorian" }), format!("\"1815-12-10\"^^<{xsd}date>")),
        (json!({ "type": "time", "value": "1815-12-10T14:30Z", "precision": "minute", "calendar": "gregorian" }), format!("\"1815-12-10T14:30:00Z\"^^<{xsd}dateTime>")),
        (json!({ "type": "globe_coordinate", "lat": 41.0082, "lon": 28.9784, "precision": 0.0001 }),
            "\"Point(28.9784 41.0082)\"^^<http://www.opengis.net/ont/geosparql#wktLiteral>".to_owned()),
        (json!({ "type": "globe_coordinate", "lat": 1.5, "lon": 2.5, "precision": 0.1, "globe": "E405" }),
            "\"<https://data.example.org/entity/E405> Point(2.5 1.5)\"^^<http://www.opengis.net/ont/geosparql#wktLiteral>".to_owned()),
    ];
    for (value, expected) in cases {
        assert_eq!(value_object(value.clone()), expected, "{value}");
    }
}

#[test]
fn julian_dates_are_converted_to_gregorian() {
    let xsd = "http://www.w3.org/2001/XMLSchema#";
    let julian = |v: &str, p: &str| {
        value_object(json!({ "type": "time", "value": v, "precision": p, "calendar": "julian" }))
    };
    // Isaac Newton: born 25 December 1642 (Julian) = 4 January 1643 (Gregorian).
    assert_eq!(
        julian("1642-12-25", "day"),
        format!("\"1643-01-04\"^^<{xsd}date>")
    );
    // The day before the Gregorian reform: 4 October 1582 (Julian) = 14 October 1582.
    assert_eq!(
        julian("1582-10-04", "day"),
        format!("\"1582-10-14\"^^<{xsd}date>")
    );
    // Julian leap day that does not exist in the Gregorian calendar.
    assert_eq!(
        julian("1700-02-29", "day"),
        format!("\"1700-03-11\"^^<{xsd}date>")
    );
    // Year / month precision is kept as written.
    assert_eq!(julian("1642", "year"), format!("\"1642\"^^<{xsd}gYear>"));
}

#[test]
fn external_id_same_as() {
    let out = nt(&entity(json!({
        "id": "E42", "rev": 1, "kind": "item",
        "statements": {
            "P5": [
                { "id": "00000000-0000-4000-8000-000000000001", "rank": "normal", "value": { "type": "external_id", "value": "Q7259" } },
                { "id": "00000000-0000-4000-8000-000000000002", "rank": "deprecated", "value": { "type": "external_id", "value": "Q1" } }
            ],
            "P10": [{ "id": "00000000-0000-4000-8000-000000000003", "value": { "type": "external_id", "value": "0000-0001" } }]
        }
    })));
    assert_has(
        &out,
        &[
            "<https://data.example.org/entity/E42> <http://www.w3.org/2002/07/owl#sameAs> <http://www.wikidata.org/entity/Q7259> .",
        ],
    );
    assert_lacks(&out, "entity/Q1>"); // deprecated
    assert_eq!(
        out.matches("owl#sameAs").count(),
        1,
        "P10 has no equivalent_iri"
    );
}

#[test]
fn nquads_put_every_triple_in_the_entity_graph() {
    let c = ctx();
    let e = ada();
    let triples = entity_triples(&e, &c);
    let graph = c.ns.entity_iri(e.id);
    let nq = to_nquads(&triples, &graph);
    assert_eq!(nq.lines().count(), triples.len());
    assert!(
        nq.lines()
            .all(|l| l.ends_with(" <https://data.example.org/entity/E42> ."))
    );
}

#[test]
fn turtle_is_readable() {
    let c = ctx();
    let ttl = to_turtle(&entity_triples(&ada(), &c), &c.ns);
    for fragment in [
        "@prefix obe: <https://data.example.org/entity/> .",
        "@prefix ob: <https://olobase.org/ns#> .",
        "obe:E42 a ob:Item ;",
        "obd:P1 obe:E5",
        "obq:P3 \"1843\"^^xsd:gYear",
        "rdfs:label \"Ada Lovelace\"@en",
        &format!("obs:{S1} a ob:Statement"),
    ] {
        assert!(ttl.contains(fragment), "missing `{fragment}` in:\n{ttl}");
    }
    // `obp:` must not swallow `obd:` IRIs.
    assert!(!ttl.contains("obp:direct"));
}

#[test]
fn statement_without_id_gets_blank_node() {
    let out = nt(&entity(json!({
        "id": "E1", "rev": 1, "kind": "item",
        "statements": { "P1": [{ "value": { "type": "item", "value": "E5" } }] }
    })));
    assert!(out.contains("<https://data.example.org/prop/P1> _:E1-P1-0 ."));
}

#[test]
fn rdfxml_has_every_triple() {
    let c = ctx();
    let triples = entity_triples(&ada(), &c);
    let xml = to_rdfxml(&triples, &c.ns);
    assert!(
        xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<rdf:RDF"),
        "{xml}"
    );
    for fragment in [
        "xmlns:obd=\"https://data.example.org/prop/direct/\"",
        "xmlns:rdfs=\"http://www.w3.org/2000/01/rdf-schema#\"",
        "<rdf:Description rdf:about=\"https://data.example.org/entity/E42\">",
        "<rdf:type rdf:resource=\"https://olobase.org/ns#Item\"/>",
        "<rdfs:label xml:lang=\"tr\">Ada Lovelace</rdfs:label>",
        "<obd:P1 rdf:resource=\"https://data.example.org/entity/E5\"/>",
        "<obq:P3 rdf:datatype=\"http://www.w3.org/2001/XMLSchema#gYear\">1843</obq:P3>",
        "<ob:reference rdf:nodeID=",
    ] {
        assert!(xml.contains(fragment), "missing `{fragment}` in:\n{xml}");
    }
    // One property element per triple.
    let elements = xml.lines().filter(|l| l.starts_with("    <")).count();
    assert_eq!(elements, triples.len());
    assert!(xml.ends_with("</rdf:RDF>\n"));
}

#[test]
fn rdfxml_escapes_text() {
    let e = entity(json!({ "id": "E1", "rev": 1, "kind": "item",
        "labels": { "en": "Tom & \"Jerry\" <3" } }));
    let c = ctx();
    let xml = to_rdfxml(&entity_triples(&e, &c), &c.ns);
    assert!(
        xml.contains(">Tom &amp; &quot;Jerry&quot; &lt;3</rdfs:label>"),
        "{xml}"
    );
}

#[test]
fn jsonld_is_compact_and_complete() {
    let c = ctx();
    let triples = entity_triples(&ada(), &c);
    let doc = to_jsonld(&triples, &c.ns);
    assert_eq!(doc["@context"]["obe"], "https://data.example.org/entity/");
    assert_eq!(
        doc["@context"]["rdfs"],
        "http://www.w3.org/2000/01/rdf-schema#"
    );
    let node = &doc["@graph"][0];
    assert_eq!(node["@id"], "obe:E42");
    assert_eq!(node["@type"], json!(["ob:Item"]));
    assert!(
        node["rdfs:label"]
            .as_array()
            .unwrap()
            .contains(&json!({ "@value": "Ada Lovelace", "@language": "tr" }))
    );
    assert_eq!(node["obd:P1"], json!([{ "@id": "obe:E5" }]));
    let statement = doc["@graph"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["@id"] == format!("obs:{S1}"))
        .unwrap();
    assert_eq!(
        statement["obq:P3"],
        json!([{ "@value": "1843", "@type": "xsd:gYear" }])
    );
    // Every triple is in the output once.
    let count: usize = doc["@graph"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|n| n.as_object().unwrap())
        .filter(|(k, _)| *k != "@id")
        .map(|(_, v)| v.as_array().unwrap().len())
        .sum();
    assert_eq!(count, triples.len());
}

#[test]
fn quantity_value_nodes() {
    let e = entity(json!({
        "id": "E7", "rev": 1, "kind": "item",
        "statements": {
            "P9": [{
                "id": S1, "rank": "normal",
                "value": { "type": "quantity", "amount": "1.50", "unit": "E9",
                           "bounds": { "lower": "1.45", "upper": "1.55" } },
                "qualifiers": { "P8": [{ "type": "quantity", "amount": "3" }] },
                "references": [{ "P7": [{ "type": "quantity", "amount": "-2.0", "unit": "E10" }] }]
            }]
        }
    }));
    let out = nt(&e);
    let st = format!("<{BASE}/statement/{S1}>");
    let node = format!("_:s{}vn", S1.replace('-', ""));
    let xsd = "http://www.w3.org/2001/XMLSchema#";
    let ob = "https://olobase.org/ns#";
    assert_has(
        &out,
        &[
            // The simple value stays a plain decimal; obd: too.
            &format!("{st} <{BASE}/prop/value/P9> \"1.5\"^^<{xsd}decimal> ."),
            &format!("<{BASE}/entity/E7> <{BASE}/prop/direct/P9> \"1.5\"^^<{xsd}decimal> ."),
            &format!("{st} <{BASE}/prop/value-node/P9> {node} ."),
            &format!(
                "{node} <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <{ob}QuantityValue> ."
            ),
            &format!("{node} <{ob}amount> \"1.5\"^^<{xsd}decimal> ."),
            &format!("{node} <{ob}unit> <{BASE}/entity/E9> ."),
            &format!("{node} <{ob}lowerBound> \"1.45\"^^<{xsd}decimal> ."),
            &format!("{node} <{ob}upperBound> \"1.55\"^^<{xsd}decimal> ."),
        ],
    );
    // Qualifier and reference quantities get nodes of their own.
    assert!(
        out.contains(&format!("{st} <{BASE}/prop/qualifier-node/P8> _:")),
        "{out}"
    );
    assert!(
        out.contains(&format!("<{BASE}/prop/reference-node/P7> _:")),
        "{out}"
    );
    assert!(
        out.contains(&format!("<{ob}unit> <{BASE}/entity/E10> .")),
        "{out}"
    );
    // A quantity without unit or bounds: amount only.
    assert_eq!(out.matches(&format!("<{ob}unit>")).count(), 2, "{out}");
    assert_eq!(
        out.matches(&format!("<{ob}lowerBound>")).count(),
        1,
        "{out}"
    );
    // Non-quantity values get no node.
    let plain = nt(&ada());
    assert_lacks(&plain, "value-node");
}

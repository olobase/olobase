//! `POST /entities/batch`.

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

/// `(path, code)` of each violation.
fn violations(body: &Value) -> Vec<(String, String)> {
    body["error"]["violations"]
        .as_array()
        .unwrap_or_else(|| panic!("no violations: {body}"))
        .iter()
        .map(|v| {
            let s = |k: &str| v[k].as_str().unwrap().to_owned();
            (s("path"), s("code"))
        })
        .collect()
}

fn has(body: &Value, path: &str, code: &str) {
    let found = violations(body);
    assert!(
        found.contains(&(path.into(), code.into())),
        "{path} {code} not in {found:?}"
    );
}

fn item(value: &str) -> Value {
    json!([{ "value": { "type": "item", "value": value } }])
}

#[tokio::test]
async fn creates_entities_that_link_to_each_other() {
    let Some(app) = app().await else { return };
    let body = json!({
        "comment": "import",
        "entities": [
            // Uses a property and items that come later in the batch.
            { "id": "_:ada", "kind": "item", "labels": { "en": "Ada" }, "statements": {
                "instance_of": item("_:human"),
                "born": [{ "value": { "type": "time", "value": "1815", "precision": "year", "calendar": "gregorian" },
                           "qualifiers": { "place": [{ "type": "item", "value": "_:london" }] } }],
                "height": [{ "value": { "type": "quantity", "amount": "1.6", "unit": "_:metre" } }],
                "motto": [{ "value": { "type": "string", "value": "_:human" } }] } },
            { "id": "_:human", "kind": "item", "labels": { "en": "human" }, "comment": "its own" },
            { "id": "_:london", "kind": "item", "labels": { "en": "London" } },
            { "id": "_:metre", "kind": "item", "labels": { "en": "metre" } },
            { "kind": "property", "datatype": "time", "labels": { "en": "Born" } },
            { "kind": "schema", "key": "person", "labels": { "en": "Person" },
              "applies_to": { "instance_of": ["_:human"] },
              "fields": [{ "property": "email", "type": "string", "required": true }] },
        ]
    });

    // A dry run says the same, writes nothing and uses up no IDs.
    let (s, dry) = app.post("/entities/batch?dry_run=true", body.clone()).await;
    assert_eq!(s, StatusCode::OK, "{dry}");
    assert_eq!(
        (&dry["dry_run"], &dry["created"]),
        (&json!(true), &json!(6))
    );
    assert_eq!(
        dry["entities"][0],
        json!({ "status": "created", "local_id": "_:ada" })
    );
    assert_eq!(app.get("/entities").await.1["entities"], json!([]));

    let (s, r) = app.post("/entities/batch", body).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!((&r["created"], &r["updated"]), (&json!(6), &json!(0)));
    assert_eq!(
        r["entities"][0],
        json!({ "id": "E1", "rev": 1, "status": "created", "local_id": "_:ada" })
    );
    assert_eq!(r["entities"][4]["id"], "P1");
    let created: Vec<&str> = r["created_properties"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap())
        .collect();
    // `born` is the property of the batch, made from its label.
    assert_eq!(
        created,
        ["email", "height", "instance_of", "motto", "place"]
    );
    // The schema of the batch already applies.
    assert_eq!(r["warnings"][0]["path"], "entities[0].statements.email");

    let (_, ada) = app.get("/entities/E1").await;
    let st = &ada["statements"];
    assert_eq!(st["instance_of"][0]["value"]["value"], "E2");
    assert_eq!(st["born"][0]["qualifiers"]["place"][0]["value"], "E3");
    assert_eq!(st["height"][0]["value"]["unit"], "E4");
    assert_eq!(
        st["motto"][0]["value"]["value"], "_:human",
        "a plain string stays"
    );
    assert!(st["born"][0]["id"].is_string());

    // One revision each, with the batch's comment or its own.
    let (_, h) = app.get("/entities/E1/history").await;
    assert_eq!(h["revisions"][0]["comment"], "import");
    let (_, h) = app.get("/entities/E2/history").await;
    assert_eq!(h["revisions"][0]["comment"], "its own");
    // The derived rows: links, search, changes.
    let (_, links) = app.get("/entities/E2/links").await;
    assert!(links.to_string().contains("E1"), "{links}");
    let (_, found) = app.get("/search?q=london").await;
    assert_eq!(found["results"][0]["id"], "E3");
    let (_, changes) = app.get("/recent-changes?limit=50").await;
    assert_eq!(changes["changes"].as_array().unwrap().len(), 11);
}

#[tokio::test]
async fn updates_and_creates_together() {
    let Some(app) = app().await else { return };
    app.seed().await;
    let (_, p2) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"en":"alpha"}}),
        )
        .await;
    let (_, p3) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"en":"beta"}}),
        )
        .await;
    let (_, e1) = app.get("/entities/E1").await;
    // Two properties swap their labels, one entity stays as it is.
    let mut swap = (p2.clone(), p3.clone());
    swap.0["labels"]["en"] = json!("beta");
    swap.1["labels"]["en"] = json!("alpha");
    let batch = json!({ "entities": [swap.0, swap.1, e1,
        { "kind": "item", "labels": { "en": "Ada" }, "statements": { "instance_of": item("E1") } }] });
    let (s, r) = app.post("/entities/batch", batch).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let status: Vec<&Value> = r["entities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["status"])
        .collect();
    assert_eq!(status, ["updated", "updated", "unchanged", "created"]);
    assert_eq!(
        (&r["entities"][0]["rev"], &r["entities"][2]["rev"]),
        (&json!(2), &json!(1))
    );
    assert_eq!(app.get("/entities/P2").await.1["labels"]["en"], "beta");

    // An older base revision is merged; where that is not possible, nothing
    // is written and every conflict is named.
    let mut merged = p2.clone();
    merged["descriptions"] = json!({ "en": "from rev 1" });
    let mut conflict = p3.clone();
    conflict["labels"]["en"] = json!("gamma");
    let (s, r) = app
        .post("/entities/batch", json!({ "entities": [merged, conflict] }))
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert_eq!(r["error"]["code"], "edit_conflict");
    let entries = r["error"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (
            &entries[0]["index"],
            &entries[0]["id"],
            &entries[0]["current_rev"]
        ),
        (&json!(1), &json!("P3"), &json!(2))
    );
    assert_eq!(entries[0]["conflicts"][0]["theirs"], "alpha");
    let (s, r) = app
        .post("/entities/batch", json!({ "entities": [merged] }))
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (_, p2) = app.get("/entities/P2").await;
    assert_eq!(
        (&p2["labels"]["en"], &p2["descriptions"]["en"]),
        (&json!("beta"), &json!("from rev 1"))
    );

    // Nothing changed: no revision, no change row.
    let (_, r) = app
        .post("/entities/batch", json!({ "entities": [p2] }))
        .await;
    assert_eq!(
        (&r["unchanged"], &r["entities"][0]["rev"]),
        (&json!(1), &json!(3))
    );
    let (s, r) = app.post("/entities/batch", json!({ "entities": [] })).await;
    assert_eq!((s, &r["created"]), (StatusCode::OK, &json!(0)));
}

#[tokio::test]
async fn reports_every_problem_and_writes_nothing() {
    let Some(app) = app().await else { return };
    app.seed().await;
    let post = |entities: Value| app.post("/entities/batch", json!({ "entities": entities }));

    // IDs.
    let (s, r) = post(json!([
        { "id": "_:a", "kind": "item" },
        { "id": "_:a", "kind": "item" },
        { "id": "E1", "kind": "item" },
        { "id": "nope", "kind": "item" },
        { "kind": "item", "base_rev": 1 },
    ]))
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    has(&r, "entities[1].id", "duplicate_id");
    has(&r, "entities[2].base_rev", "missing_field");
    has(&r, "entities[3].id", "invalid_id");
    has(&r, "entities[4].base_rev", "unexpected_field");

    // Local IDs that name nothing, or something of the wrong kind.
    let (_, r) = post(json!([
        { "id": "_:p", "kind": "property", "datatype": "string", "labels": { "en": "p" } },
        { "kind": "item", "statements": { "instance_of": item("_:p"), "part_of": item("_:gone") } },
    ]))
    .await;
    has(
        &r,
        "entities[1].statements.instance_of[0].value",
        "unknown_local_id",
    );
    has(
        &r,
        "entities[1].statements.part_of[0].value",
        "unknown_local_id",
    );

    // Stored entities.
    let (_, e2) = app.post("/entities", json!({ "kind": "item" })).await;
    app.http
        .delete(format!(
            "{}/entities/{}?base_rev=1",
            app.url,
            e2["id"].as_str().unwrap()
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    let (_, r) = post(json!([e2, { "id": "E99", "rev": 1, "kind": "item" }])).await;
    has(&r, "entities[0].id", "entity_deleted");
    has(&r, "entities[1].id", "entity_not_found");

    // Values and uniqueness, with the names the client wrote; also within
    // the batch.
    let twin =
        json!({ "kind": "item", "labels": { "en": "Paris" }, "descriptions": { "en": "city" } });
    let (_, r) = post(json!([
        twin,
        twin,
        { "kind": "item", "statements": { "instance_of": [{ "value": { "type": "string", "value": "x" } }] } },
        { "kind": "item", "statements": { "instance_of": item("E77") } },
        { "kind": "property", "key": "k", "datatype": "string", "labels": { "en": "instance of" } },
        { "kind": "property", "key": "k", "datatype": "string", "labels": { "en": "K" } },
    ]))
    .await;
    has(&r, "entities[1].labels.en", "label_description_not_unique");
    has(
        &r,
        "entities[3].statements.instance_of[0].value",
        "entity_not_found",
    );
    has(&r, "entities[4].labels.en", "property_label_not_unique");
    has(&r, "entities[5].key", "key_not_unique");
    assert!(
        violations(&r)
            .iter()
            .any(|(p, _)| p.starts_with("entities[2].statements.instance_of[0]")),
        "{r}"
    );
    for v in r["error"]["violations"].as_array().unwrap() {
        if v["path"] == "entities[1].labels.en" {
            assert_eq!(v["params"]["conflicting_entity"], "entities[0]");
        }
    }

    // A property that would be created for its key, but its label is taken.
    let (_, _) = app
        .post(
            "/entities",
            json!({"kind":"property","key":"x1","datatype":"string","labels":{"en":"nick name"}}),
        )
        .await;
    let (_, r) = post(json!([
        { "kind": "item", "statements": { "nick_name": [{ "value": { "type": "string", "value": "x" } }] } },
    ]))
    .await;
    has(
        &r,
        "entities[0].statements.nick_name",
        "property_label_not_unique",
    );

    // Malformed entries, unknown fields, too many, no token.
    let (s, r) = post(json!([{ "kind": "item" }, { "kind": "item", "lables": {} }])).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("entities[1]"),
        "{r}"
    );
    let many: Vec<Value> = vec![json!({ "kind": "item" }); 10_001];
    let (s, r) = post(json!(many)).await;
    assert_eq!(
        (s, &r["error"]["code"]),
        (StatusCode::PAYLOAD_TOO_LARGE, &json!("too_large"))
    );
    let anonymous = app
        .http
        .post(format!("{}/entities/batch", app.url))
        .json(&json!({ "entities": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    // Nothing of all this was written.
    let (_, l) = app.get("/entities?kind=item").await;
    assert_eq!(l["entities"].as_array().unwrap().len(), 1, "{l}");
}

#[tokio::test]
async fn unknown_keys_need_permission() {
    let Some(app) = app_with(false).await else {
        return;
    };
    let born = json!([{ "value": { "type": "string", "value": "x" } }]);
    let (s, r) = app
        .post(
            "/entities/batch",
            json!({ "entities": [{ "kind": "item", "statements": { "nick": born } }] }),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    has(&r, "entities[0].statements.nick", "property_not_found");
    // A property the batch creates itself is fine.
    let (s, r) = app
        .post("/entities/batch", json!({ "entities": [
            { "kind": "item", "statements": { "nick": born } },
            { "kind": "property", "datatype": "string", "key": "nick", "labels": { "en": "nickname" } } ] }))
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
}

#[tokio::test]
async fn concurrent_batches_share_new_properties() {
    let Some(app) = app().await else { return };
    let batch = |n: usize| {
        let entities: Vec<Value> = (0..20)
            .map(|i| {
                let key = format!("prop_{}", if n.is_multiple_of(2) { i } else { 19 - i });
                json!({ "kind": "item", "labels": { "en": format!("b{n} i{i}") },
                        "statements": { key: [{ "value": { "type": "string", "value": "x" } }] } })
            })
            .collect();
        app.post("/entities/batch", json!({ "entities": entities }))
    };
    let (a, b, c, d) = tokio::join!(batch(0), batch(1), batch(2), batch(3));
    for (s, r) in [a, b, c, d] {
        assert_eq!(s, StatusCode::OK, "{r}");
    }
    let (_, p) = app.get("/entities?kind=property&limit=100").await;
    assert_eq!(p["entities"].as_array().unwrap().len(), 20);
}

/// The size the endpoint is made for: 10,000 linked entities at once.
#[tokio::test]
async fn ten_thousand_entities() {
    let Some(app) = app().await else { return };
    let mut entities = vec![json!({ "id": "_:type", "kind": "item", "labels": { "en": "thing" } })];
    entities.extend((1..10_000).map(|i| {
        json!({ "id": format!("_:{i}"), "kind": "item",
            "labels": { "en": format!("Thing {i}"), "tr": format!("Şey {i}") },
            "descriptions": { "en": format!("number {i}") },
            "statements": {
                "instance_of": item("_:type"),
                "next": item(&format!("_:{}", i % 9_999 + 1)),
                "code": [{ "value": { "type": "external_id", "value": format!("X{i}") } }] } })
    }));
    let start = std::time::Instant::now();
    let (s, r) = app
        .post("/entities/batch", json!({ "entities": entities }))
        .await;
    println!("10,000 entities: {:?}", start.elapsed());
    assert_eq!(s, StatusCode::OK, "{}", r["error"]);
    assert_eq!(r["created"], 10_000);
    let (_, e) = app.get("/entities/E10000").await;
    assert_eq!(e["statements"]["next"][0]["value"]["value"], "E2");
}

//! Schemas over all items: subtypes and the report.

mod common;

use std::time::Duration;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

fn is(id: &str) -> Value {
    json!([{ "value": { "type": "item", "value": id } }])
}

/// `[path, code]` of the warnings in an answer.
fn warned(b: &Value) -> Vec<(&str, &str)> {
    b["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| (w["path"].as_str().unwrap(), w["code"].as_str().unwrap()))
        .collect()
}

async fn batch(app: &App, entities: Value) -> Value {
    let (s, b) = app
        .post("/entities/batch", json!({ "entities": entities }))
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}

/// E1 event, E2 concert (of E1), E3 opera (of E2), E4 venue, E5 opera house
/// (of E4); S1 for events, subtypes included.
async fn types(app: &App) {
    batch(
        app,
        json!([
            { "id": "_:event", "kind": "item", "labels": { "en": "event" } },
            { "id": "_:concert", "kind": "item", "labels": { "en": "concert" },
              "statements": { "subclass_of": is("_:event") } },
            { "id": "_:opera", "kind": "item", "labels": { "en": "opera" },
              "statements": { "subclass_of": is("_:concert") } },
            { "id": "_:venue", "kind": "item", "labels": { "en": "venue" } },
            { "id": "_:house", "kind": "item", "labels": { "en": "opera house" },
              "statements": { "subclass_of": is("_:venue") } }
        ]),
    )
    .await;
    let (s, b) = app
        .post(
            "/entities",
            json!({
                "kind": "schema", "key": "event", "labels": { "en": "Event" },
                "applies_to": { "instance_of": ["E1"] },
                "include_subtypes": true,
                "languages": ["en", "tr"],
                "fields": [
                    { "property": "start", "type": "time", "required": true, "reference": true },
                    { "property": "location", "type": "item", "target": { "instance_of": ["E4"] },
                      "qualifiers": [{ "property": "role", "type": "string", "required": true }] },
                    { "property": "event_id", "type": "external_id" }
                ]
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["include_subtypes"], true);
    assert_eq!(b["languages"], json!(["en", "tr"]));
    assert_eq!(b["fields"][0]["reference"], true);
}

fn day() -> Value {
    json!({ "type": "time", "value": "2026-12-31", "precision": "day", "calendar": "gregorian" })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schemas_with_subtypes() {
    let Some(app) = app().await else { return };
    types(&app).await;
    let hall = json!({ "kind": "item", "labels": { "en": "Hall" }, "statements": { "instance_of": is("E5") } });
    let (_, b) = app.post("/entities", hall).await;
    let hall = b["id"].as_str().unwrap().to_owned();

    // An opera is a concert is an event; an opera house is a venue.
    let opera = json!({ "kind": "item", "labels": { "en": "Tosca", "tr": "Tosca" }, "statements": {
        "instance_of": is("E3"),
        "start": [{ "value": day() }],
        "location": [{ "value": { "type": "item", "value": hall },
                       "qualifiers": { "role": [{ "type": "string", "value": "stage" }] } }]
    } });
    let (s, b) = app.post("/entities", opera.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(
        warned(&b),
        [("statements.start[0].references", "reference_missing")]
    );
    let id = b["id"].as_str().unwrap();
    let (_, b) = app.get(&format!("/entities/{id}?check=true")).await;
    assert_eq!(warned(&b).len(), 1, "{b}");

    // In one batch: a new kind of concert, and one of it.
    let b = batch(
        &app,
        json!([
            { "id": "_:recital", "kind": "item", "labels": { "en": "recital" },
              "statements": { "subclass_of": is("E2") } },
            { "id": "_:one", "kind": "item", "labels": { "en": "Recital 1" },
              "statements": { "instance_of": is("_:recital") } }
        ]),
    )
    .await;
    assert_eq!(
        warned(&b),
        [
            ("entities[1].labels.tr", "label_missing"),
            ("entities[1].statements.start", "required_missing"),
        ],
        "{b}"
    );

    let (s, b) = app.get("/supertypes?ids=E3,E1,E5").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        b,
        json!({ "property": "subclass_of", "type_property": "instance_of", "supertypes": { "E3": ["E1", "E2"], "E5": ["E4"] } })
    );
    assert_eq!(
        app.get("/supertypes?ids=P1").await.0,
        StatusCode::BAD_REQUEST
    );

    // Search by type, with and without subtypes.
    let (_, b) = app.get("/search?q=hall&type=E4").await;
    assert_eq!(b["results"], json!([]));
    let (_, b) = app.get("/search?q=hall&type=E4&subtypes=true").await;
    assert_eq!(b["results"][0]["id"], hall.as_str(), "{b}");

    // A circle does not hang; a deprecated statement no longer counts.
    let (_, event) = app.get("/entities/E1").await;
    let mut event = event;
    event["base_rev"] = event["rev"].clone();
    event["statements"] = json!({ "subclass_of": is("E3") });
    let (s, b) = app.put("/entities/E1", event).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (_, b) = app.get("/supertypes?ids=E1").await;
    assert_eq!(b["supertypes"]["E1"], json!(["E2", "E3"]));
    let (_, mut concert) = app.get("/entities/E2").await;
    concert["base_rev"] = concert["rev"].clone();
    concert["statements"]["subclass_of"][0]["rank"] = json!("deprecated");
    let (s, b) = app.put("/entities/E2", concert).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (_, b) = app.post("/validate", opera).await;
    assert_eq!(warned(&b), [], "{b}");
}

/// The report once no check is running.
async fn finished(app: &App) -> Value {
    for _ in 0..200 {
        let (s, b) = app.get("/entities/S1/report").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        if b.get("running").is_none() {
            return b;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the check did not finish");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn report() {
    let Some(app) = app().await else { return };
    types(&app).await;
    let (s, b) = app.get("/entities/S1/report").await;
    assert_eq!((s, b), (StatusCode::OK, json!({ "id": "S1" })));
    let sourced = json!([{ "role": [{ "type": "string", "value": "Programme" }] }]);

    // 1200 fine ones (more than one chunk), then some with problems.
    let fine: Vec<Value> = (0..1200)
        .map(|n| {
            json!({ "kind": "item", "labels": { "en": format!("Event {n}"), "tr": "Etkinlik" },
                    "statements": {
                      "instance_of": is(if n % 2 == 0 { "E1" } else { "E3" }),
                      "start": [{ "value": day(), "references": sourced }] } })
        })
        .collect();
    batch(&app, json!(fine)).await;
    let id = |v: &str| json!([{ "value": { "type": "external_id", "value": v } }]);
    let b = batch(
        &app,
        json!([
            // No Turkish label, two values without a source, the ID of the next.
            { "kind": "item", "labels": { "en": "A" }, "statements": {
                "instance_of": is("E1"), "event_id": id("x-1"),
                "start": [{ "value": day() }, { "value": { "type": "somevalue" } }] } },
            // Neither an event nor checked, but it has the same ID.
            { "kind": "item", "labels": { "en": "B" }, "statements": {
                "instance_of": is("E4"), "event_id": id("x-1") } },
            // No start; at an event; no role.
            { "kind": "item", "labels": { "en": "C", "tr": "C" }, "statements": {
                "instance_of": is("E2"), "location": is("E1"), "event_id": id("x-2") } },
            // Links to the type without being of it.
            { "kind": "item", "labels": { "en": "D" }, "statements": { "location": is("E1") } }
        ]),
    )
    .await;
    let ids: Vec<&str> = b["entities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    let (a, dup, c) = (ids[0], ids[1], ids[2]);

    // Starting needs a sign-in; only schemas have a report.
    let r = app
        .http
        .post(format!("{}/entities/S1/report", app.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let (s, _) = app.post("/entities/E1/report", json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = app.post("/entities/S9/report", json!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, b) = app.post("/entities/S1/report", json!({})).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let b = finished(&app).await;
    let result = &b["result"];
    assert_eq!(result["checked"], 1202, "{b}");
    assert_eq!(result["with_findings"], 2);
    assert_eq!(result["outdated"], false);
    let (_, schema) = app.get("/entities/S1?keys=false").await;
    let p = |n: usize| schema["fields"][n]["property"].clone();
    let role = schema["fields"][1]["qualifiers"][0]["property"].clone();
    let mut findings = result["findings"].as_array().unwrap().clone();
    let numbers: Vec<i64> = findings
        .iter_mut()
        .map(|f| {
            f.as_object_mut()
                .unwrap()
                .remove("id")
                .unwrap()
                .as_i64()
                .unwrap()
        })
        .collect();
    assert_eq!(
        json!(findings),
        json!([
            { "code": "label_missing", "lang": "tr", "items": 1 },
            { "code": "reference_missing", "property": p(0), "items": 1 },
            { "code": "required_missing", "property": p(0), "items": 1 },
            { "code": "target_type_unknown", "property": p(1), "items": 1 },
            { "code": "required_missing", "property": p(1), "qualifier": role, "items": 1 },
            { "code": "duplicate_external_id", "property": p(2), "items": 1 },
        ])
    );

    let of = |n: usize| format!("/entities/S1/report/items?finding={}", numbers[n]);
    let (s, b) = app.get(&of(2)).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b["items"],
        json!([{ "id": c, "label": { "lang": "en", "value": "C" } }])
    );
    assert_eq!(b["next"], Value::Null);
    let (_, b) = app.get(&of(5)).await;
    assert_eq!(
        b["items"],
        json!([{ "id": a, "label": { "lang": "en", "value": "A" }, "value": "x-1",
                 "same_as": [{ "id": dup, "label": { "lang": "en", "value": "B" } }] }])
    );

    // The schema changes: the report says so, and pages through the items of
    // the next one.
    let (_, mut schema) = app.get("/entities/S1").await;
    schema["base_rev"] = schema["rev"].clone();
    schema["languages"] = json!(["de"]);
    let (s, b) = app.put("/entities/S1", schema).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(finished(&app).await["result"]["outdated"], true);
    app.post("/entities/S1/report", json!({})).await;
    let b = finished(&app).await;
    assert_eq!(b["result"]["outdated"], false);
    assert_eq!(b["result"]["with_findings"], 1202);
    assert_eq!(b["result"]["findings"][0]["items"], 1202, "{b}");
    let finding = &b["result"]["findings"][0]["id"];
    let (mut seen, mut after) = (0, String::new());
    loop {
        let (s, b) = app
            .get(&format!(
                "/entities/S1/report/items?finding={finding}&limit=500{after}"
            ))
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        seen += b["items"].as_array().unwrap().len();
        match b["next"].as_str() {
            Some(n) => after = format!("&after={n}"),
            None => break,
        }
    }
    assert_eq!(seen, 1202);
    // The findings of the earlier report are gone with it.
    assert_eq!(app.get(&of(2)).await.0, StatusCode::NOT_FOUND);

    // One check at a time, also on another copy of the server.
    use sqlx::Connection;
    let mut other = sqlx::PgConnection::connect(&app.db_url).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(0x6f6c_6f62_6173_6572_i64)
        .execute(&mut other)
        .await
        .unwrap();
    let (s, b) = app.post("/entities/S1/report", json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(b["error"]["code"], "report_running");
    // A check whose server went away counts as failed, not as running.
    sqlx::query(
        "INSERT INTO schema_report (schema_id, schema_rev, status, total, updated_at)
         VALUES ('S1', 1, 'running', 5, now() - interval '2 minutes')",
    )
    .execute(&mut other)
    .await
    .unwrap();
    let (_, b) = app.get("/entities/S1/report").await;
    assert!(
        b.get("running").is_none() && b["failed_at"].is_string(),
        "{b}"
    );
    assert_eq!(b["result"]["checked"], 1202);
    other.close().await.unwrap();
    app.post("/entities/S1/report", json!({})).await;
    assert!(finished(&app).await.get("failed_at").is_none());
}

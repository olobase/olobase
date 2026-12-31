//! Real responses checked against the OpenAPI document's schemas, so the
//! document and the server cannot drift apart.

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::Connection;

/// Checks `v` against a schema of the document (the subset it uses: `$ref`,
/// `type`, `properties`, `required`, `additionalProperties`, `items`,
/// `allOf`, `oneOf`, `enum`, `const`). Returns the problems found.
fn check(spec: &Value, schema: &Value, v: &Value, path: &str, out: &mut Vec<String>) {
    if let Some(r) = schema["$ref"].as_str() {
        let target = r
            .trim_start_matches("#/")
            .split('/')
            .fold(spec, |s, k| &s[k]);
        return check(spec, target, v, path, out);
    }
    if let Some(all) = schema["allOf"].as_array() {
        // Each part may close itself with `additionalProperties: false`;
        // checked together, only the union of their properties is allowed.
        let mut names = Vec::new();
        collect_properties(spec, schema, &mut names);
        for s in all {
            let mut part = Vec::new();
            check(spec, s, v, path, &mut part);
            out.extend(part.into_iter().filter(|p| {
                !names
                    .iter()
                    .any(|n| p == &format!("{path}.{n}: not in the document"))
            }));
        }
        return;
    }
    if let Some(one) = schema["oneOf"].as_array() {
        let fits = one.iter().filter(|s| {
            let mut e = Vec::new();
            check(spec, s, v, path, &mut e);
            e.is_empty()
        });
        if fits.count() == 0 {
            out.push(format!("{path}: matches none of oneOf: {v}"));
        }
        return;
    }
    if let Some(c) = schema.get("const")
        && c != v
    {
        out.push(format!("{path}: expected {c}, got {v}"));
    }
    if let Some(e) = schema["enum"].as_array()
        && !e.contains(v)
    {
        out.push(format!("{path}: {v} not in {e:?}"));
    }
    let ok = match schema["type"].as_str() {
        Some("object") => v.is_object(),
        Some("array") => v.is_array(),
        Some("string") => v.is_string(),
        Some("integer") => v.is_i64() || v.is_u64(),
        Some("number") => v.is_number(),
        Some("boolean") => v.is_boolean(),
        Some("null") => v.is_null(),
        _ => true,
    };
    if !ok {
        out.push(format!("{path}: expected {}, got {v}", schema["type"]));
        return;
    }
    if let Some(o) = v.as_object() {
        let props = schema["properties"].as_object();
        for r in schema["required"].as_array().into_iter().flatten() {
            let r = r.as_str().unwrap();
            if !o.contains_key(r) {
                out.push(format!("{path}.{r}: required but missing"));
            }
        }
        for (k, x) in o {
            match props.and_then(|p| p.get(k)) {
                Some(s) => check(spec, s, x, &format!("{path}.{k}"), out),
                None => match &schema["additionalProperties"] {
                    Value::Bool(false) => out.push(format!("{path}.{k}: not in the document")),
                    s @ Value::Object(_) => check(spec, s, x, &format!("{path}.{k}"), out),
                    _ => {}
                },
            }
        }
    }
    if let (Some(a), Some(items)) = (v.as_array(), schema.get("items")) {
        for (i, x) in a.iter().enumerate() {
            check(spec, items, x, &format!("{path}[{i}]"), out);
        }
    }
}

fn collect_properties(spec: &Value, schema: &Value, out: &mut Vec<String>) {
    if let Some(r) = schema["$ref"].as_str() {
        let target = r
            .trim_start_matches("#/")
            .split('/')
            .fold(spec, |s, k| &s[k]);
        return collect_properties(spec, target, out);
    }
    for s in schema["allOf"].as_array().into_iter().flatten() {
        collect_properties(spec, s, out);
    }
    if let Some(p) = schema["properties"].as_object() {
        out.extend(p.keys().cloned());
    }
}

/// Asserts that a response fits the documented schema of
/// `method path` for `status`.
fn fits(spec: &Value, method: &str, path: &str, status: StatusCode, body: &Value) {
    let op = &spec["paths"][path][method];
    assert!(op.is_object(), "{method} {path} not documented");
    let schema = &op["responses"][status.as_str()]["content"]["application/json"]["schema"];
    assert!(
        schema.is_object(),
        "{method} {path}: status {status} not documented"
    );
    let mut problems = Vec::new();
    check(spec, schema, body, "$", &mut problems);
    assert!(
        problems.is_empty(),
        "{method} {path} {status} does not fit the document:\n{}\n{body}",
        problems.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_fit_the_document() {
    let Some(app) = app().await else { return };
    let (s, spec) = app.get("/openapi.json").await;
    assert_eq!(s, StatusCode::OK);
    app.seed().await; // P1 instance_of, E1 human

    let (s, b) = app.get("/health").await;
    fits(&spec, "get", "/health", s, &b);

    let (s, e) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada"},"descriptions":{"en":"mathematician"},
                   "aliases":{"en":["Countess"]},
                   "statements":{
                       "instance_of":[{"value":{"type":"item","value":"E1"}}],
                       "born":[{"value":{"type":"time","value":"1815-12-10","precision":"day","calendar":"gregorian"},
                                "qualifiers":{"place":[{"type":"string","value":"London"}]},
                                "references":[{"source":[{"type":"url","value":"https://example.org"}]}]}],
                       "height":[{"value":{"type":"quantity","amount":"1.65","bounds":{"lower":"1.6","upper":"1.7"}}}],
                       "wikidata":[{"value":{"type":"external_id","value":"Q7259"}}],
                       "motto":[{"value":{"type":"text","text":"Poetical science","lang":"en"}}],
                       "home":[{"value":{"type":"globe_coordinate","lat":51.5,"lon":-0.12,"precision":0.01}}],
                       "spouse":[{"value":{"type":"item","value":"E1"}},{"value":{"type":"somevalue"}},{"value":{"type":"novalue"},"rank":"deprecated"}]
                   }}),
        )
        .await;
    fits(&spec, "post", "/entities", s, &e);
    assert_eq!(s, StatusCode::CREATED, "{e}");
    let id = e["id"].as_str().unwrap().to_owned();
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"schema","key":"person","labels":{"en":"Person"},
                   "applies_to":{"instance_of":["E1"]},
                   "fields":[{"property":"born","type":"time","required":true,"multiple":false,
                              "qualifiers":[{"property":"place","type":"string"}]}]}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    fits(&spec, "post", "/entities", s, &b);

    for (path, doc_path) in [
        (
            format!("/entities/{id}?resolve_labels=true&check=true"),
            "/entities/{id}",
        ),
        (format!("/entities/{id}/history"), "/entities/{id}/history"),
        (
            format!("/entities/{id}/revisions/1"),
            "/entities/{id}/revisions/{rev}",
        ),
        (format!("/entities/{id}/links"), "/entities/{id}/links"),
        ("/entities?kind=property&lang=en".into(), "/entities"),
        ("/entities?sort=label&order=desc".into(), "/entities"),
        ("/entities?external=wikidata:Q7259".into(), "/entities"),
        ("/recent-changes?limit=3".into(), "/recent-changes"),
        ("/search?q=ada&facets=kind,type".into(), "/search"),
        ("/search?q=q7259".into(), "/search"),
        ("/labels?ids=E1,P1".into(), "/labels"),
        ("/sparql/prefixes".into(), "/sparql/prefixes"),
        ("/sparql/model?lang=en".into(), "/sparql/model"),
        ("/auth/config".into(), "/auth/config"),
        ("/entities/E999".into(), "/entities/{id}"),
        ("/search".into(), "/search"),
    ] {
        let (s, b) = app.get(&path).await;
        fits(&spec, "get", doc_path, s, &b);
    }

    // The export: each line is an `Entity`.
    let (s, text) = app.get_text("/entities/export").await;
    assert_eq!(s, StatusCode::OK);
    let content = &spec["paths"]["/entities/export"]["get"]["responses"]["200"]["content"];
    assert!(text.lines().count() > 3);
    for line in text.lines() {
        let entity: Value = serde_json::from_str(line).unwrap();
        let mut problems = Vec::new();
        let schema = &content["application/x-ndjson"]["schema"];
        check(&spec, schema, &entity, "$", &mut problems);
        assert!(problems.is_empty(), "{problems:?}\n{line}");
    }
    let (s, b) = app.get("/entities/export?after=x").await;
    fits(&spec, "get", "/entities/export", s, &b);

    // Update, then a diff, a revert and the errors.
    let mut doc = e.clone();
    doc["labels"]["en"] = json!("Ada Lovelace");
    let (s, b) = app.put(&format!("/entities/{id}"), doc).await;
    fits(&spec, "put", "/entities/{id}", s, &b);
    let (s, b) = app.get(&format!("/entities/{id}/diff?to=2")).await;
    fits(&spec, "get", "/entities/{id}/diff", s, &b);
    let (s, b) = app
        .post(
            &format!("/entities/{id}/revert"),
            json!({"to_rev":1,"base_rev":2}),
        )
        .await;
    fits(&spec, "post", "/entities/{id}/revert", s, &b);
    let (s, b) = app
        .put(
            &format!("/entities/{id}"),
            json!({"base_rev":1,"kind":"item","labels":{"en":"Other"}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "merged: {b}");
    let (s, b) = app
        .put(
            &format!("/entities/{id}"),
            json!({"base_rev":1,"kind":"item","labels":{"en":"Third"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert!(b["error"]["merged"].is_object(), "{b}");
    fits(&spec, "put", "/entities/{id}", s, &b);
    let (s, b) = app
        .post("/entities", json!({"kind":"item","labels":{"en":" x"}}))
        .await;
    fits(&spec, "post", "/entities", s, &b);
    let (s, b) = app
        .post("/validate", json!({"kind":"item","labels":{"en":"Ada"}}))
        .await;
    fits(&spec, "post", "/validate", s, &b);

    let (s, b) = app.get("/ai/providers").await;
    fits(&spec, "get", "/ai/providers", s, &b);
    let key = json!({ "base_url": "http://x", "api_key": "k" });
    let (s, b) = app.put("/ai/keys", key).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    fits(&spec, "put", "/ai/keys", s, &b);

    // A batch: dry run, written, refused, in conflict.
    let batch = json!({"comment":"import","entities":[
        {"id":"_:babbage","kind":"item","labels":{"en":"Babbage"},
         "statements":{"instance_of":[{"value":{"type":"item","value":"E1"}}],
                       "machine":[{"value":{"type":"string","value":"engine"}}]}},
        {"kind":"item","statements":{"spouse":[{"value":{"type":"item","value":"_:babbage"}}]}}]});
    for path in ["/entities/batch?dry_run=true", "/entities/batch"] {
        let (s, b) = app.post(path, batch.clone()).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert_ne!(b["warnings"], Value::Null, "{b}");
        assert_ne!(b["created_properties"], Value::Null, "{b}");
        fits(&spec, "post", "/entities/batch", s, &b);
    }
    for (entry, status) in [
        (
            json!({"kind":"item","labels":{"en":" x"}}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"id":id,"base_rev":1,"kind":"item","labels":{"en":"Third"}}),
            StatusCode::CONFLICT,
        ),
    ] {
        let (s, b) = app
            .post("/entities/batch", json!({ "entities": [entry] }))
            .await;
        assert_eq!(s, status, "{b}");
        fits(&spec, "post", "/entities/batch", s, &b);
    }

    // Admin endpoints with the admin's session.
    let (s, b) = app
        .post(
            "/auth/login",
            json!({"username":"admin","password":ADMIN_PASSWORD}),
        )
        .await;
    fits(&spec, "post", "/auth/login", s, &b);
    let mut token = b["token"].as_str().unwrap().to_owned();
    for (current, status) in [
        ("wrong", StatusCode::FORBIDDEN),
        (ADMIN_PASSWORD, StatusCode::OK),
    ] {
        let r = app
            .http
            .put(format!("{}/auth/password", app.url))
            .bearer_auth(&token)
            .json(&json!({"current_password":current,"new_password":"a much better password"}))
            .send()
            .await
            .unwrap();
        let s = r.status();
        let b: Value = r.json().await.unwrap();
        assert_eq!(s, status, "{b}");
        fits(&spec, "put", "/auth/password", s, &b);
        if let Some(t) = b["token"].as_str() {
            token = t.to_owned();
        }
    }
    // Stands in for a language model.
    let answer = || async {
        axum::Json(json!({ "choices": [{ "message": {
            "content": "```sparql\nSELECT ?s WHERE { ?s obd:P1 obe:E99 }\n```\nFinds things." } }] }))
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}", l.local_addr().unwrap());
    let models = axum::Router::new().fallback(answer);
    tokio::spawn(async move { axum::serve(l, models).await.unwrap() });
    // So that the lists are not empty. Disabled: the issuer is not fetched.
    for (path, body) in [
        ("/admin/api-tokens", json!({"name":"bot"})),
        (
            "/admin/oidc-providers",
            json!({"name":"Company account","issuer":"https://id.example.org","audience":"olobase",
                   "client_id":"olobase","enabled":false}),
        ),
        (
            "/admin/ai-providers",
            json!({"name":"Local","api":"openai","base_url":model_url.clone(),"model":"m"}),
        ),
    ] {
        let r = app
            .http
            .post(format!("{}{path}", app.url))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let s = r.status();
        let b: Value = r.json().await.unwrap();
        assert_eq!(s, StatusCode::CREATED, "{b}");
        fits(&spec, "post", path, s, &b);
    }
    let mut db = sqlx::PgConnection::connect(&app.db_url).await.unwrap();
    sqlx::query(
        "INSERT INTO member (id, identity, display_name, status)
         VALUES (gen_random_uuid(), 'oidc:id.example.org:1', 'Ada', 'pending')",
    )
    .execute(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    for (path, doc_path) in [
        ("/auth/whoami", "/auth/whoami"),
        ("/auth/preferences", "/auth/preferences"),
        ("/admin/members", "/admin/members"),
        ("/admin/ai-providers", "/admin/ai-providers"),
        ("/ai/providers", "/ai/providers"),
        ("/ai/keys", "/ai/keys"),
        ("/admin/api-tokens", "/admin/api-tokens"),
        ("/admin/oidc-providers", "/admin/oidc-providers"),
    ] {
        let r = app
            .http
            .get(format!("{}{path}", app.url))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        let s = r.status();
        let b: Value = r.json().await.unwrap();
        fits(&spec, "get", doc_path, s, &b);
        for list in ["members", "tokens", "providers", "models", "keys"] {
            assert_ne!(b[list], json!([]), "{path}: nothing to check");
        }
    }

    for path in ["/admin/ai-providers/test", "/admin/ai-providers/available"] {
        let r = app
            .http
            .post(format!("{}{path}", app.url))
            .bearer_auth(&token)
            .json(&json!({"name":"x","api":"openai","base_url":model_url,"model":"m"}))
            .send()
            .await
            .unwrap();
        let s = r.status();
        let b: Value = r.json().await.unwrap();
        fits(&spec, "post", path, s, &b);
    }
    let ask = json!({"task":"write","question":"things"});
    let (s, b) = app.post("/ai/sparql", ask).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    fits(&spec, "post", "/ai/sparql", s, &b);
    let key = json!({ "base_url": model_url, "api_key": "sk-test-0123456789" });
    let (s, b) = app.put("/ai/keys", key).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let (_, b) = app.get("/ai/providers").await;
    let (s, b) = app
        .post(
            "/ai/keys/test",
            json!({ "provider": b["providers"][0]["id"] }),
        )
        .await;
    assert_eq!(b["ok"], true, "{b}");
    fits(&spec, "post", "/ai/keys/test", s, &b);
    let path = format!(
        "/ai/providers/{}/models",
        app.get("/ai/providers").await.1["providers"][0]["id"]
            .as_str()
            .unwrap()
    );
    let r = app
        .http
        .get(format!("{}{path}", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    let s = r.status();
    let b: Value = r.json().await.unwrap();
    fits(&spec, "get", "/ai/providers/{id}/models", s, &b);
    for (body, status) in [
        (json!({"task":"write","question":"things"}), StatusCode::OK),
        (json!({"task":"explain","query":"ASK {}"}), StatusCode::OK),
        (json!({"task":"write"}), StatusCode::BAD_REQUEST),
    ] {
        let (s, b) = app.post("/ai/sparql", body).await;
        assert_eq!(s, status, "{b}");
        fits(&spec, "post", "/ai/sparql", s, &b);
    }
    let question = json!([{ "role": "user", "text": "What is this?" }]);
    for (body, status) in [
        (json!({ "messages": question }), StatusCode::OK),
        (json!({ "messages": [] }), StatusCode::BAD_REQUEST),
    ] {
        let (s, b) = app.post("/ai/chat", body).await;
        assert_eq!(s, status, "{b}");
        fits(&spec, "post", "/ai/chat", s, &b);
    }

    // Schema report.
    let (s, schema) = app
        .post(
            "/entities",
            json!({"kind":"schema","key":"checked","labels":{"en":"Checked"},
                   "applies_to":{"instance_of":["E1"]},"include_subtypes":true,"languages":["en","tr"],
                   "fields":[{"property":"checked_on","type":"time","required":true,"reference":true}]}),
        )
        .await;
    fits(&spec, "post", "/entities", s, &schema);
    let path = format!("/entities/{}/report", schema["id"].as_str().unwrap());
    let (s, b) = app.post(&path, json!({})).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    fits(&spec, "post", "/entities/{id}/report", s, &b);
    let report = loop {
        let (s, b) = app.get(&path).await;
        fits(&spec, "get", "/entities/{id}/report", s, &b);
        if b.get("running").is_none() {
            break b;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let finding = &report["result"]["findings"][0]["id"];
    let (s, b) = app.get(&format!("{path}/items?finding={finding}")).await;
    assert!(!b["items"].as_array().unwrap().is_empty(), "{b}");
    fits(&spec, "get", "/entities/{id}/report/items", s, &b);
    let (s, b) = app.get("/supertypes?ids=E1").await;
    fits(&spec, "get", "/supertypes", s, &b);

    // Refused: another entity links to it.
    let r = app
        .http
        .delete(format!("{}/entities/E1?base_rev=1", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    let s = r.status();
    let b: Value = r.json().await.unwrap();
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    fits(&spec, "delete", "/entities/{id}", s, &b);

    // Delete, then read the deleted entity.
    let (_, cur) = app.get(&format!("/entities/{id}")).await;
    let r = app
        .http
        .delete(format!("{}/entities/{id}?base_rev={}", app.url, cur["rev"]))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    let s = r.status();
    let b: Value = r.json().await.unwrap();
    fits(&spec, "delete", "/entities/{id}", s, &b);
    let (s, b) = app.get(&format!("/entities/{id}")).await;
    fits(&spec, "get", "/entities/{id}", s, &b);
}

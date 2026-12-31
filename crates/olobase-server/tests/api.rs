//! HTTP integration tests against a real PostgreSQL.
//!
//! Set `TEST_DATABASE_URL` to a server where the user may `CREATE DATABASE`
//! (e.g. `postgres://olobase:olobase@127.0.0.1:55432/olobase`). Each test
//! creates its own throwaway database; without the variable the tests are
//! skipped so CI without PostgreSQL still passes.

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_login_issues_a_session_token() {
    let Some(app) = app().await else { return };
    let login = |user: &'static str, password: &'static str| {
        app.http
            .post(format!("{}/auth/login", app.url))
            .json(&json!({ "username": user, "password": password }))
            .send()
    };

    let (_, health) = app.get("/health").await;
    assert_eq!(health["login"], true);

    let r = login("admin", "wrong password").await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = login("admin", ADMIN_PASSWORD).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body: Value = r.json().await.unwrap();
    let token = body["token"].as_str().unwrap().to_owned();
    assert!(body["expires_at"].is_string());

    // The session token writes; the revision names the admin.
    let r = app
        .http
        .post(format!("{}/entities", app.url))
        .bearer_auth(&token)
        .json(&json!({"kind":"item","labels":{"en":"written by the admin"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let (_, history) = app.get("/entities/E1/history").await;
    assert_eq!(history["revisions"][0]["author"], "admin");
    assert_eq!(history["revisions"][0]["author_name"], "Site admin");

    let who = |t: String| {
        app.http
            .get(format!("{}/auth/whoami", app.url))
            .bearer_auth(t)
            .send()
    };
    let r = who(token.clone()).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["id"], "admin");
    let r = who(TOKEN.into()).await.unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["id"], "static:ayse");
    let r = who(format!("{token}0")).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // Too many failures lock the address out, even for the right password.
    for _ in 0..10 {
        login("admin", "wrong password").await.unwrap();
    }
    let r = login("admin", ADMIN_PASSWORD).await.unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        r.json::<Value>().await.unwrap()["error"]["code"],
        "too_many_attempts"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_admin_changes_the_password() {
    let Some(app) = app().await else { return };
    const NEW: &str = "a much better password";
    let send = |method: reqwest::Method, path: &str, token: &str, body: Value| {
        let r = app
            .http
            .request(method, format!("{}{path}", app.url))
            .bearer_auth(token)
            .json(&body);
        async move {
            let r = r.send().await.unwrap();
            (r.status(), r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let login = |password: &str| {
        let body = json!({ "username": "admin", "password": password });
        send(reqwest::Method::POST, "/auth/login", "", body)
    };
    let change = |token: &str, current: &str, new: &str| {
        let body = json!({ "current_password": current, "new_password": new });
        send(reqwest::Method::PUT, "/auth/password", token, body)
    };
    let whoami = |token: &str| send(reqwest::Method::GET, "/auth/whoami", token, json!({}));
    let (_, b) = login(ADMIN_PASSWORD).await;
    let old = b["token"].as_str().unwrap().to_owned();

    // Only the built-in admin, only with the current password.
    let (s, b) = change(TOKEN, ADMIN_PASSWORD, NEW).await;
    assert_eq!(
        (s, &b["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("admin_only"))
    );
    let (s, b) = change(&old, "not the password", NEW).await;
    assert_eq!(
        (s, &b["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("wrong_password"))
    );
    let (s, b) = change(&old, ADMIN_PASSWORD, "too short").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["violations"][0]["path"], "new_password");
    assert_eq!(whoami(&old).await.0, StatusCode::OK);

    // A second copy of the server learns of the change by NOTIFY.
    let mut config = app.config.clone();
    let copy = |config: olobase_server::config::Config| async move {
        let router = olobase_server::build(&config).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    };
    let status = |url: String, password: &'static str| {
        let r = app
            .http
            .post(format!("{url}/auth/login"))
            .json(&json!({ "username": "admin", "password": password }));
        async move { r.send().await.unwrap().status() }
    };
    let second = copy(config.clone()).await;
    assert_eq!(status(second.clone(), ADMIN_PASSWORD).await, StatusCode::OK);

    let (s, b) = change(&old, ADMIN_PASSWORD, NEW).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let new = b["token"].as_str().unwrap().to_owned();
    assert_eq!(whoami(&new).await.0, StatusCode::OK);
    assert_eq!(whoami(&old).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(login(ADMIN_PASSWORD).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(login(NEW).await.0, StatusCode::OK);
    let mut learned = false;
    for _ in 0..4 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        learned = status(second.clone(), NEW).await == StatusCode::OK;
        if learned {
            break;
        }
    }
    assert!(learned, "the other copy still has the old password");

    // It survives a restart; a new hash in the configuration wins over it.
    let restarted = copy(config.clone()).await;
    assert_eq!(status(restarted, NEW).await, StatusCode::OK);
    config.admin.as_mut().unwrap().password_hash =
        olobase_server::auth::hash_password("set again by setup.sh").unwrap();
    let recovered = copy(config).await;
    assert_eq!(
        status(recovered.clone(), "set again by setup.sh").await,
        StatusCode::OK
    );
    assert_eq!(status(recovered, NEW).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_get_and_update_with_revisions() {
    let Some(app) = app().await else { return };
    app.seed().await;

    let (s, e2) = app
        .post(
            "/entities?keys=false",
            json!({"kind":"item","labels":{"en":"Ada Lovelace"},
                   "statements":{"P1":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(e2["id"], "E2");
    assert_eq!(e2["rev"], 1);
    let sid = e2["statements"]["P1"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(sid.len(), 36, "server assigns a UUID statement id");

    // Update with the right base_rev.
    let (s, body) = app
        .put(
            "/entities/E2?keys=false",
            json!({"base_rev":1,"comment":"add description","kind":"item",
                   "labels":{"en":"Ada Lovelace"},"descriptions":{"en":"mathematician"},
                   "statements":{"P1":[{"id":sid,"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["rev"], 2);

    // A stale base_rev that changes what revision 2 changed is an edit
    // conflict, with the conflicting parts.
    let (s, body) = app
        .put(
            "/entities/E2?keys=false",
            json!({"base_rev":1,"kind":"item","labels":{"en":"Ada Lovelace"},
                   "descriptions":{"en":"poet"},
                   "statements":{"P1":[{"id":sid,"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "edit_conflict");
    assert_eq!(body["error"]["current_rev"], 2);
    assert_eq!(body["error"]["conflicts"][0]["path"], "descriptions.en");
    assert_eq!(body["error"]["conflicts"][0]["theirs"], "mathematician");
    assert_eq!(body["error"]["conflicts"][0]["ours"], "poet");

    // A null edit creates no revision.
    let (s, body) = app
        .put(
            "/entities/E2?keys=false",
            json!({"base_rev":2,"kind":"item",
                   "labels":{"en":"Ada Lovelace"},"descriptions":{"en":"mathematician"},
                   "statements":{"P1":[{"id":sid,"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["rev"], 2);

    let (_, h) = app.get("/entities/E2/history").await;
    let revs = h["revisions"].as_array().unwrap();
    assert_eq!(revs.len(), 2);
    assert_eq!(revs[0]["comment"], "add description");
    assert_eq!(revs[0]["author"], "static:ayse");

    let (s, r1) = app.get("/entities/E2/revisions/1?keys=false").await;
    assert_eq!(s, StatusCode::OK);
    assert!(r1.get("descriptions").is_none());

    let (_, links) = app.get("/entities/E1/links").await;
    assert_eq!(links["linked_from"], json!(["E2"]));

    let (_, resolved) = app
        .get("/entities/E2?resolve_labels=true&lang=tr&keys=false")
        .await;
    assert_eq!(resolved["referenced_labels"]["E1"]["value"], "insan");
    assert_eq!(resolved["referenced_labels"]["P1"]["value"], "örneği");

    let (s, ttl) = app.get_text("/entities/E2.ttl").await;
    assert_eq!(s, StatusCode::OK);
    assert!(ttl.contains("obd:P1 obe:E1"), "{ttl}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validation_collects_all_violations() {
    let Some(app) = app().await else { return };
    app.seed().await;

    let (s, body) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":" padded"},
                   "statements":{
                       "P1":[{"value":{"type":"item","value":"E999"}},
                             {"value":{"type":"string","value":"human"}}],
                       "P77":[{"value":{"type":"somevalue"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation_failed");
    let codes: Vec<(&str, &str)> = body["error"]["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| (v["path"].as_str().unwrap(), v["code"].as_str().unwrap()))
        .collect();
    assert!(
        codes.contains(&("labels.en", "surrounding_whitespace")),
        "{codes:?}"
    );
    assert!(
        codes.contains(&("statements.P1[0].value", "entity_not_found")),
        "{codes:?}"
    );
    assert!(
        codes.contains(&("statements.P1[1].value", "datatype_mismatch")),
        "{codes:?}"
    );
    assert!(
        codes.contains(&("statements.P77", "property_not_found")),
        "{codes:?}"
    );

    // Nothing was written.
    let (s, _) = app.get("/entities/E3").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn property_labels_are_unique_per_language() {
    let Some(app) = app().await else { return };
    app.seed().await;
    // Differs only by case; the Turkish normalization folds İ→i.
    let (s, body) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"tr":"ÖRNEĞİ"}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["error"]["violations"][0]["code"],
        "property_label_not_unique"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_requests_and_auth() {
    let Some(app) = app().await else { return };

    // Typos in field names are rejected, not ignored.
    let (s, body) = app
        .post("/entities", json!({"kind":"item","lables":{}}))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("lables")
    );

    // ids are assigned by the server.
    let (s, _) = app
        .post("/entities", json!({"id":"E5","kind":"item"}))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // No token / wrong token.
    let r = app
        .http
        .post(format!("{}/entities", app.url))
        .json(&json!({"kind":"item"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = app
        .http
        .post(format!("{}/entities", app.url))
        .bearer_auth("wrong-token-000000000")
        .json(&json!({"kind":"item"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    let (s, body) = app.get("/entities/E404").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn property_keys() {
    let Some(app) = app_with(false).await else {
        return;
    };
    let (s, p1) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"item","key":"instance_of","labels":{"en":"instance of"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{p1}");
    assert_eq!(p1["key"], "instance_of");
    let (s, _) = app
        .post("/entities", json!({"kind":"property","datatype":"time","key":"start_time","labels":{"en":"start time"}}))
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, _) = app
        .post("/entities", json!({"kind":"item","labels":{"en":"human"}}))
        .await;

    // Keys instead of IDs, in statements and qualifiers; stored as IDs.
    let (s, e2) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada Lovelace"},
                   "statements":{"instance_of":[{"value":{"type":"item","value":"E1"},
                       "qualifiers":{"start_time":[{"type":"time","value":"1815","precision":"year","calendar":"gregorian"}]}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{e2}");
    assert!(
        e2["statements"]["instance_of"][0]["qualifiers"]["start_time"].is_array(),
        "responses name properties by key: {e2}"
    );
    let (_, ids) = app.get("/entities/E2?keys=false").await;
    assert!(
        ids["statements"]["P1"][0]["qualifiers"]["P2"].is_array(),
        "stored as IDs: {ids}"
    );

    let (_, read) = app.get("/entities/E2").await;
    assert!(
        read["statements"]["instance_of"][0]["qualifiers"]["start_time"].is_array(),
        "{read}"
    );

    // Errors use the names the client wrote.
    let (s, body) = app
        .post(
            "/entities",
            json!({"kind":"item","statements":{"instance_of":[{"value":{"type":"string","value":"x"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["error"]["violations"][0]["path"], "statements.instance_of[0].value",
        "{body}"
    );

    // Unknown key; the same property twice.
    let (s, body) = app
        .post(
            "/entities",
            json!({"kind":"item","statements":{
                "instance_off":[{"value":{"type":"novalue"}}],
                "P1":[{"value":{"type":"novalue"}}],
                "instance_of":[{"value":{"type":"novalue"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let codes: Vec<&str> = body["error"]["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"property_not_found"), "{body}");
    assert!(codes.contains(&"duplicate_property"), "{body}");

    // Keys are unique, and a renamed key keeps working as an alias.
    let (s, body) = app
        .post("/entities", json!({"kind":"property","datatype":"item","key":"instance_of","labels":{"en":"other"}}))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["violations"][0]["code"], "key_not_unique");
    let (s, _) = app
        .put(
            "/entities/P1",
            json!({"base_rev":1,"kind":"property","datatype":"item","key":"is_a","labels":{"en":"instance of"}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = app
        .post("/entities", json!({"kind":"item","statements":{"instance_of":[{"value":{"type":"item","value":"E1"}}]}}))
        .await;
    assert_eq!(s, StatusCode::CREATED, "old key still resolves");
    let (_, read) = app.get("/entities/E2").await;
    assert!(
        read["statements"]["is_a"].is_array(),
        "current key is used on reads: {read}"
    );
    let (s, body) = app
        .post("/entities", json!({"kind":"property","datatype":"item","key":"instance_of","labels":{"en":"another"}}))
        .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a former key is not reusable: {body}"
    );

    // A property without a key gets one suggested from its label, made
    // unique; an update that omits the key keeps it.
    let (s, p) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"en":"Start-time"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{p}");
    assert_eq!(p["key"], "start_time_2");
    let (s, p) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"tr":"Doğum yeri"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{p}");
    assert_eq!(p["key"], "dogum_yeri");
    let id = p["id"].as_str().unwrap().to_owned();
    let (s, p) = app
        .put(
            &format!("/entities/{id}"),
            json!({"base_rev":1,"kind":"property","datatype":"string","labels":{"tr":"Doğum yeri","en":"place of birth"}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert_eq!(p["key"], "dogum_yeri");

    // Items have no key; keys have a format.
    let (s, _) = app
        .post("/entities", json!({"kind":"item","key":"ada"}))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"item","key":"P7","labels":{"en":"x"}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_keys_create_properties() {
    let Some(app) = app().await else { return };
    let codes = |body: &Value| -> Vec<(String, String)> {
        body["error"]["violations"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"))
            .iter()
            .map(|v| {
                (
                    v["path"].as_str().unwrap().to_owned(),
                    v["code"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    app.post("/entities", json!({"kind":"item","labels":{"en":"human"}}))
        .await;

    // /validate announces the properties but creates nothing.
    let ada = json!({"kind":"item","labels":{"en":"Ada"},"statements":{
        "instance_of":[{"value":{"type":"item","value":"E1"},
            "qualifiers":{"start_time":[{"type":"time","value":"1815","precision":"year","calendar":"gregorian"}]},
            "references":[{"reference_url":[{"type":"url","value":"https://example.org/"}]}]}]}});
    let (s, v) = app.post("/validate", ada.clone()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["new_properties"].as_array().unwrap().len(), 3, "{v}");
    let (s, _) = app.get("/entities/P1").await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Statement, qualifier and reference keys, all in one write.
    let (s, e2) = app.post("/entities", ada.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{e2}");
    assert_eq!(
        e2["created_properties"],
        json!([
            {"id":"P1","key":"instance_of","datatype":"item"},
            {"id":"P2","key":"reference_url","datatype":"url"},
            {"id":"P3","key":"start_time","datatype":"time"},
        ])
    );
    assert!(e2["statements"]["instance_of"][0]["qualifiers"]["start_time"].is_array());
    let (_, p1) = app.get("/entities/P1").await;
    assert_eq!(p1["labels"], json!({"en":"instance of"}));
    let (_, h) = app.get("/entities/P1/history").await;
    assert_eq!(h["revisions"][0]["comment"], "created automatically for E2");

    // Existing keys are reused; an update can create properties too.
    let mut doc = ada.clone();
    doc["base_rev"] = json!(1);
    doc["statements"]["part_of"] = json!([{"value":{"type":"item","value":"E1"}}]);
    let (s, body) = app.put("/entities/E2", doc).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["created_properties"].as_array().unwrap().len(), 1);
    assert_eq!(body["created_properties"][0]["key"], "part_of");

    // An invalid document creates neither the item nor the property. The first
    // value sets the datatype; a different one is a mismatch.
    let (s, body) = app
        .post(
            "/entities",
            json!({"kind":"item","statements":{"born":[
                {"value":{"type":"string","value":"1815"}},
                {"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        codes(&body),
        [(
            "statements.born[1].value".into(),
            "datatype_mismatch".into()
        )]
    );
    let (_, v) = app
        .post(
            "/validate",
            json!({"kind":"item","statements":{"born":[{"value":{"type":"string","value":"x"}}]}}),
        )
        .await;
    assert_eq!(v["new_properties"][0]["key"], "born", "not created: {v}");

    // No datatype to go by; not a valid key; an unknown ID.
    let (s, body) = app
        .post(
            "/entities",
            json!({"kind":"item","statements":{
                "died":[{"value":{"type":"somevalue"}}],
                "Part Of":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let c = codes(&body);
    assert!(
        c.contains(&("statements.died".into(), "unknown_datatype".into())),
        "{c:?}"
    );
    assert!(
        c.contains(&("statements.Part Of".into(), "invalid_key".into())),
        "{c:?}"
    );
    let (_, body) = app
        .post(
            "/entities",
            json!({"kind":"item","statements":{"P99":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert!(codes(&body).contains(&("statements.P99".into(), "property_not_found".into())));

    // The label is taken by a property with another key; a property cannot
    // use itself while it is being created.
    let (s, _) = app
        .post("/entities", json!({"kind":"property","datatype":"item","key":"spouse","labels":{"en":"married to"}}))
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, body) = app
        .post("/entities", json!({"kind":"item","statements":{"married_to":[{"value":{"type":"item","value":"E1"}}]}}))
        .await;
    assert_eq!(
        codes(&body),
        [(
            "statements.married_to".into(),
            "property_label_not_unique".into()
        )]
    );
    let (s, body) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"item","labels":{"en":"child of"},
            "statements":{"child_of":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

/// Writes that introduce the same keys at the same time all succeed and share
/// one property per key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_writes_share_new_properties() {
    let Some(app) = app().await else { return };
    let writes = (0..16).map(|i| {
        let mut st = serde_json::Map::new();
        for k in ["alpha", "beta", "gamma"] {
            st.insert(
                k.into(),
                json!([{"value":{"type":"string","value":i.to_string()}}]),
            );
        }
        let body = json!({"kind":"item","statements":st});
        let (http, url) = (app.http.clone(), format!("{}/entities?keys=false", app.url));
        tokio::spawn(async move {
            let r = http
                .post(url)
                .bearer_auth(TOKEN)
                .json(&body)
                .send()
                .await
                .unwrap();
            (r.status(), r.json::<Value>().await.unwrap())
        })
    });
    let mut used = std::collections::BTreeSet::new();
    let mut created = 0;
    for w in writes.collect::<Vec<_>>() {
        let (s, body) = w.await.unwrap();
        assert_eq!(s, StatusCode::CREATED, "{body}");
        used.extend(body["statements"].as_object().unwrap().keys().cloned());
        created += body["created_properties"].as_array().map_or(0, Vec::len);
    }
    assert_eq!(used.len(), 3, "{used:?}");
    assert_eq!(created, 3);
}

/// A document as read, or as returned by a write, can be sent back unchanged:
/// `rev` counts as `base_rev`, response-only fields are ignored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn documents_round_trip() {
    let Some(app) = app().await else { return };
    app.seed().await;
    let (s, mut e) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada"},
                   "statements":{"instance_of":[{"value":{"type":"item","value":"E1"}}],
                                 "nickname":[{"value":{"type":"string","value":"Enchantress"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{e}");
    assert!(e["created_properties"].is_array());

    // The write response itself, with a change.
    e["descriptions"] = json!({"en":"mathematician"});
    let (s, e) = app.put("/entities/E2", e).await;
    assert_eq!(s, StatusCode::OK, "{e}");
    assert_eq!(e["rev"], 2);

    // A read with resolved labels.
    let (_, mut read) = app.get("/entities/E2?resolve_labels=true").await;
    assert!(read["referenced_labels"].is_object());
    read["aliases"] = json!({"en":["Augusta Ada King"]});
    let (s, body) = app.put("/entities/E2", read.clone()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["rev"], 3);

    // The same change sent again from the stale copy merges to the current
    // content: no new revision.
    let (s, body) = app.put("/entities/E2", read.clone()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["rev"], 3);

    // rev and base_rev must agree; neither is allowed on create.
    read["rev"] = json!(3);
    read["base_rev"] = json!(2);
    let (s, body) = app.put("/entities/E2", read).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["violations"][0]["code"], "rev_mismatch");
    let (s, _) = app.post("/entities", json!({"kind":"item","rev":1})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schemas_warn_but_never_block() {
    let Some(app) = app().await else { return };
    // Types (E1 event, E2 venue); `instance_of` is created on the fly.
    for label in ["event", "venue", "person"] {
        let (s, b) = app
            .post("/entities", json!({"kind":"item","labels":{"en":label}}))
            .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
    }
    let schema = json!({
        "kind": "schema",
        "labels": { "en": "Event" },
        "applies_to": { "instance_of": ["E1"] },
        "fields": [
            { "property": "start_time", "type": "time", "required": true, "multiple": false },
            { "property": "location", "type": "item", "target": { "instance_of": ["E2"] },
              "qualifiers": [{ "property": "role", "type": "string" }] }
        ]
    });
    // /validate previews the properties it would create.
    let (s, b) = app.post("/validate", schema.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["new_properties"].as_array().unwrap().len(), 4, "{b}");

    let (s, b) = app.post("/entities", schema.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["id"], "S1");
    assert_eq!(b["key"], "event");
    assert_eq!(b["applies_to"], json!({ "instance_of": ["E1"] }));
    assert_eq!(b["fields"][0]["property"], "start_time");
    assert_eq!(b["fields"][1]["qualifiers"][0]["property"], "role");
    assert_eq!(b["created_properties"].as_array().unwrap().len(), 4);
    let (_, ids) = app.get("/entities/S1?keys=false").await;
    assert_eq!(ids["fields"][0]["property"], "P4", "{ids}");
    let (s, ttl) = app.get_text("/entities/S1.ttl").await;
    assert_eq!(s, StatusCode::OK);
    assert!(ttl.contains("ob:Schema"), "{ttl}");

    // The schema key is taken; a missing type is rejected.
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"schema","key":"event","labels":{"en":"Another event"},"applies_to":{"instance_of":["E99"]},
                   "fields":[{"property":"start_time","type":"string"}]}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let paths: Vec<&str> = b["error"]["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        ["applies_to.instance_of[0]", "fields[0].type", "key"],
        "{b}"
    );

    // An event without a start time, at a person: written, with warnings.
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Concert"},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E1"}}],
                "location":[{"value":{"type":"item","value":"E3"}}]
            }}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_owned();
    let warnings: Vec<(&str, &str)> = b["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| (w["path"].as_str().unwrap(), w["code"].as_str().unwrap()))
        .collect();
    assert_eq!(
        warnings,
        [
            ("statements.start_time", "required_missing"),
            ("statements.location[0].value", "target_type_unknown"),
        ]
    );
    assert_eq!(b["warnings"][0]["params"]["schema"], "S1");

    // Fixed: no warnings. The response can be sent back with its warnings.
    let (s, hall) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Big Hall"},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E2"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{hall}");
    let mut doc = b.clone();
    doc["statements"]["start_time"] = json!([
        {"value":{"type":"time","value":"2026-12-24","precision":"day","calendar":"gregorian"}}
    ]);
    doc["statements"]["location"] = json!([{"value":{"type":"item","value":hall["id"]}}]);
    let (s, b) = app.put(&format!("/entities/{id}"), doc).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.get("warnings").is_none(), "{b}");

    // ?check=true reports on a stored item; a type change brings warnings back.
    let (_, b) = app.get(&format!("/entities/{id}?check=true")).await;
    assert!(b.get("warnings").is_none(), "{b}");
    let (s, _) = app
        .put(
            "/entities/E3",
            json!({"kind":"item","base_rev":1,"labels":{"en":"person"},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (_, b) = app.get("/entities/E3?check=true&keys=false").await;
    assert_eq!(b["warnings"][0]["path"], "statements.P4", "{b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rdf_formats() {
    let Some(app) = app().await else { return };
    app.seed().await;
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada & \"Lovelace\""},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E1"},
                    "qualifiers":{"P1":[{"type":"somevalue"}]}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let get = |path: String, accept: Option<&'static str>| {
        let mut r = app.http.get(format!("{}{path}", app.url));
        if let Some(a) = accept {
            r = r.header("Accept", a);
        }
        async move {
            let r = r.send().await.unwrap();
            let status = r.status();
            let ct = r
                .headers()
                .get("content-type")
                .map(|v| v.to_str().unwrap().to_owned())
                .unwrap_or_default();
            (status, ct, r.text().await.unwrap())
        }
    };
    let dump = std::env::var("RDF_DUMP_DIR").ok();
    for (ext, media) in [
        ("ttl", "text/turtle"),
        ("nt", "application/n-triples"),
        ("rdf", "application/rdf+xml"),
        ("jsonld", "application/ld+json"),
    ] {
        let (s, ct, by_ext) = get(format!("/entities/E2.{ext}"), None).await;
        assert_eq!(s, StatusCode::OK, "{ext}");
        assert_eq!(ct, format!("{media}; charset=utf-8"));
        let (s, ct, by_accept) = get("/entities/E2".into(), Some(media)).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(ct, format!("{media}; charset=utf-8"));
        assert_eq!(by_ext, by_accept);
        if let Some(dir) = &dump {
            std::fs::write(format!("{dir}/E2.{ext}"), &by_ext).unwrap();
        }
    }
    // JSON stays the default; JSON wins when preferred.
    for accept in [
        None,
        Some("*/*"),
        Some("application/json, text/turtle;q=0.5"),
    ] {
        let (_, ct, _) = get("/entities/E2".into(), accept).await;
        assert!(ct.starts_with("application/json"), "{accept:?}: {ct}");
    }
    let (_, ct, _) = get(
        "/entities/E2".into(),
        Some("application/json;q=0.5, text/turtle"),
    )
    .await;
    assert!(ct.starts_with("text/turtle"), "{ct}");
    let (s, _, _) = get("/entities/E99.nt".into(), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_is_not_blocked_by_newer_document_rules() {
    let Some(app) = app().await else { return };
    let (s, p) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"en":"old note"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let id = p["id"].as_str().unwrap().to_owned();
    // A document written before properties needed a label.
    let mut conn = PgConnection::connect(&app.db_url).await.unwrap();
    sqlx::query("UPDATE entity SET doc = doc - 'labels' WHERE id = $1")
        .bind(&id)
        .execute(&mut conn)
        .await
        .unwrap();
    let r = app
        .http
        .delete(format!("{}/entities/{id}?base_rev=1", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = app
        .http
        .post(format!("{}/entities/{id}/restore?base_rev=2", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    let status = r.status();
    let body: Value = r.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rev"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_and_restore() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada"},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E1"}}],
                "wikidata_id":[{"value":{"type":"external_id","value":"Q7259"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let del = |path: &str| {
        app.http
            .delete(format!("{}{path}", app.url))
            .bearer_auth(TOKEN)
            .send()
    };
    let json = |r: reqwest::Response| async move { (r.status(), r.json::<Value>().await.unwrap()) };

    // E1 is linked from E2: refused, with the list.
    let (s, b) = json(del("/entities/E1?base_rev=1").await.unwrap()).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(b["error"]["code"], "entity_in_use");
    assert_eq!(b["error"]["linked_from"], json!(["E2"]));
    // base_rev is required and checked.
    let (s, _) = json(del("/entities/E2").await.unwrap()).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = json(del("/entities/E2?base_rev=7").await.unwrap()).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, b) = json(
        del("/entities/E2?base_rev=1&comment=duplicate")
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, json!({ "id": "E2", "rev": 2, "deleted": true }));

    // Reading gives 410; the history stays.
    let (s, b) = app.get("/entities/E2").await;
    assert_eq!(s, StatusCode::GONE);
    assert_eq!(b["error"]["code"], "entity_deleted");
    assert_eq!(b["error"]["rev"], 2);
    assert_eq!(b["error"]["deleted_by"], "ayse");
    let (s, _) = app.get_text("/entities/E2.ttl").await;
    assert_eq!(s, StatusCode::GONE);
    let (_, h) = app.get("/entities/E2/history").await;
    assert_eq!(h["revisions"][0]["deleted"], true);
    assert_eq!(h["revisions"][0]["comment"], "duplicate");
    assert!(h["revisions"][1].get("deleted").is_none());
    let (s, r) = app.get("/entities/E2/revisions/2").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["labels"]["en"], "Ada");
    let (s, _) = app
        .put("/entities/E2", json!({"kind":"item","base_rev":2}))
        .await;
    assert_eq!(s, StatusCode::GONE);
    let (s, _) = json(del("/entities/E2?base_rev=2").await.unwrap()).await;
    assert_eq!(s, StatusCode::GONE);
    // Its external id and links are gone.
    let (_, f) = app.get("/entities?external=P2:Q7259").await;
    assert_eq!(f["entities"], json!([]));
    let (_, l) = app.get("/entities/E1/links").await;
    assert_eq!(l["linked_from"], json!([]));

    // Now E1 can go; a deleted entity cannot be linked to.
    let (s, _) = json(del("/entities/E1?base_rev=1").await.unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","statements":{"instance_of":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["violations"][0]["code"], "entity_not_found");

    // Restore: E2 needs E1 back first.
    let restore = |path: String| {
        app.http
            .post(format!("{}{path}", app.url))
            .bearer_auth(TOKEN)
            .send()
    };
    let (s, b) = json(
        restore("/entities/E2/restore?base_rev=2".into())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["violations"][0]["code"], "entity_not_found");
    let (s, _) = json(
        restore("/entities/E1/restore?base_rev=2".into())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, b) = json(
        restore("/entities/E2/restore?base_rev=2".into())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["rev"], 3);
    assert_eq!(b["statements"]["instance_of"][0]["value"]["value"], "E1");
    let (s, b) = json(
        restore("/entities/E2/restore?base_rev=3".into())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(b["error"]["code"], "not_deleted");
    let (_, f) = app.get("/entities?external=P2:Q7259").await;
    assert_eq!(f["entities"], json!(["E2"]));

    // A deleted property: its label is free again, its key is not.
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"en":"colour"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let pid = b["id"].as_str().unwrap().to_owned();
    let (s, _) = json(del(&format!("/entities/{pid}?base_rev=1")).await.unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"string","labels":{"en":"colour"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["key"], "colour_2");
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","statements":{"colour":[{"value":{"type":"string","value":"red"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["violations"][0]["code"], "property_not_found");
}

/// Two items updated at the same time, each linking to the other: the
/// `FOR KEY SHARE` locks on link targets must not deadlock with the update
/// locks (`FOR NO KEY UPDATE`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutual_links_update_concurrently() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1
    for label in ["a", "b"] {
        let (s, _) = app
            .post("/entities", json!({"kind":"item","labels":{"en":label}}))
            .await;
        assert_eq!(s, StatusCode::CREATED);
    }
    for rev in 1..=10u64 {
        let doc = |target: &str| {
            json!({"kind":"item","base_rev":rev,"labels":{"en":format!("{target}-{rev}")},
                   "statements":{"instance_of":[{"value":{"type":"item","value":target}}]}})
        };
        let (a, b) = tokio::join!(
            app.put("/entities/E2", doc("E3")),
            app.put("/entities/E3", doc("E2"))
        );
        assert_eq!(a.0, StatusCode::OK, "{}", a.1);
        assert_eq!(b.0, StatusCode::OK, "{}", b.1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_entities() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    // E2..E12: humans; E13: deprecated human; E14: no type.
    for n in 2..=12 {
        let (s, _) = app
            .post(
                "/entities",
                json!({"kind":"item","labels":{"en":format!("person {n}"),"tr":format!("kişi {n}")},
                       "descriptions":{"en":"a person"},
                       "statements":{"instance_of":[{"value":{"type":"item","value":"E1"}}]}}),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
    }
    app.post(
        "/entities",
        json!({"kind":"item","labels":{"en":"not a human"},"statements":{
            "instance_of":[{"rank":"deprecated","value":{"type":"item","value":"E1"}}]}}),
    )
    .await;
    app.post("/entities", json!({"kind":"item","labels":{"en":"loose"}}))
        .await;

    // Numeric order (E2 < E10), kinds item < property, pages of 5.
    let mut ids = Vec::new();
    let mut after = String::new();
    loop {
        let (s, b) = app.get(&format!("/entities?limit=5{after}")).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        ids.extend(
            b["entities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["id"].as_str().unwrap().to_owned()),
        );
        match b["next"].as_str() {
            Some(n) => after = format!("&after={n}"),
            None => break,
        }
    }
    let expected: Vec<String> = (1..=14)
        .map(|n| format!("E{n}"))
        .chain(["P1".to_owned()])
        .collect();
    assert_eq!(ids, expected);

    let (_, b) = app.get("/entities?kind=property").await;
    assert_eq!(
        b["entities"],
        json!([{ "id": "P1", "kind": "property", "rev": 1, "key": "instance_of",
                 "datatype": "item", "label": { "lang": "en", "value": "instance of" } }])
    );
    assert_eq!(b["next"], Value::Null);

    // By type: deprecated statements do not count; one label per language chain.
    let (_, b) = app.get("/entities?type=E1&lang=tr&limit=500").await;
    let typed: Vec<&str> = b["entities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(typed.len(), 11);
    assert!(!typed.contains(&"E13"));
    assert_eq!(
        b["entities"][0]["label"],
        json!({ "lang": "tr", "value": "kişi 2" })
    );
    assert_eq!(
        b["entities"][0]["description"],
        json!({ "lang": "en", "value": "a person" })
    );

    // Deleted entities are not listed.
    let r = app
        .http
        .delete(format!("{}/entities/E14?base_rev=1", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let (_, b) = app.get("/entities?kind=item&after=E13").await;
    assert_eq!(b["entities"], json!([]));

    for bad in ["kind=thing", "limit=0", "limit=501", "after=X1", "type=P1"] {
        let (s, _) = app.get(&format!("/entities?{bad}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
    // External ids also by key.
    let (s, b) = app.get("/entities?external=instance_of:E1").await;
    assert_eq!(s, StatusCode::OK, "{b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_entities_sorted() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    // E2..E8. E5 has only a German label, E6 none at all, E7 repeats E2's.
    for labels in [
        json!({"en":"dog","tr":"köpek"}),
        json!({"en":"Cat","tr":"çakal"}),
        json!({"en":"apple","tr":"cam"}),
        json!({"de":"Birne"}),
        json!({}),
        json!({"en":"dog","tr":"ırmak"}),
        json!({"en":"éclair","tr":"inek"}),
    ] {
        let (s, b) = app
            .post(
                "/entities",
                json!({"kind":"item","labels":labels,"statements":{
                    "instance_of":[{"value":{"type":"item","value":"E1"}}]}}),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
    }
    for (key, datatype) in [
        ("weight", "quantity"),
        ("born", "time"),
        ("area", "quantity"),
    ] {
        let (s, b) = app
            .post(
                "/entities",
                json!({"kind":"property","datatype":datatype,"key":key,"labels":{"en":key}}),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
    }

    // Every page size gives the same order, without gaps or repeats.
    for (query, expected) in [
        // Case and accents do not matter; no label last, equal ones by ID.
        ("type=E1&sort=label&lang=en", "E4 E5 E3 E2 E7 E8 E6"),
        (
            "type=E1&sort=label&order=desc&lang=en",
            "E8 E2 E7 E3 E5 E4 E6",
        ),
        // The Turkish alphabet: c ç, ı i.
        ("type=E1&sort=label&lang=tr", "E5 E4 E3 E7 E8 E2 E6"),
        // No description anywhere: by ID.
        ("kind=item&sort=description", "E1 E2 E3 E4 E5 E6 E7 E8"),
        ("kind=item&order=desc", "E8 E7 E6 E5 E4 E3 E2 E1"),
        ("kind=item&sort=id", "E1 E2 E3 E4 E5 E6 E7 E8"),
        ("kind=property&sort=key", "P4 P3 P1 P2"),
        ("kind=property&sort=datatype", "P1 P2 P4 P3"),
        ("kind=property&sort=datatype&order=desc", "P3 P2 P4 P1"),
        // All kinds: those without a key last.
        ("sort=key", "P4 P3 P1 P2 E1 E2 E3 E4 E5 E6 E7 E8"),
    ] {
        for limit in [1, 2, 3, 100] {
            let mut ids = Vec::new();
            let mut after = String::new();
            loop {
                let (s, b) = app
                    .get(&format!("/entities?{query}&limit={limit}{after}"))
                    .await;
                assert_eq!(s, StatusCode::OK, "{query}: {b}");
                for e in b["entities"].as_array().unwrap() {
                    ids.push(e["id"].as_str().unwrap().to_owned());
                }
                match b["next"].as_str() {
                    Some(n) => after = format!("&after={n}"),
                    None => break,
                }
            }
            assert_eq!(ids.join(" "), expected, "{query}, pages of {limit}");
        }
    }

    for bad in [
        "sort=age",
        "order=up",
        "sort=label&after=E99",
        "sort=label&after=X",
    ] {
        let (s, _) = app.get(&format!("/entities?{bad}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recent_changes() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 (rev 1), E1 (rev 1)
    let (s, b) = app
        .put(
            "/entities/E1",
            json!({"kind":"item","base_rev":1,"comment":"add tr","labels":{"en":"human","tr":"insan türü"}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let send = |m: reqwest::Method, path: &str| {
        app.http
            .request(m, format!("{}{path}", app.url))
            .bearer_auth(TOKEN)
            .send()
    };
    let r = send(reqwest::Method::DELETE, "/entities/E1?base_rev=2")
        .await
        .unwrap();
    assert!(r.status().is_success(), "{:?}", r.text().await);
    let r = send(reqwest::Method::POST, "/entities/E1/restore?base_rev=3")
        .await
        .unwrap();
    assert!(r.status().is_success(), "{:?}", r.text().await);

    let (s, b) = app.get("/recent-changes?lang=tr").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let rows: Vec<(String, u64, String)> = b["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["id"].as_str().unwrap().to_owned(),
                c["rev"].as_u64().unwrap(),
                c["action"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let expected: Vec<(String, u64, String)> = [
        ("E1", 4, "restore"),
        ("E1", 3, "delete"),
        ("E1", 2, "edit"),
        ("E1", 1, "create"),
        ("P1", 1, "create"),
    ]
    .iter()
    .map(|(i, r, a)| (i.to_string(), *r, a.to_string()))
    .collect();
    assert_eq!(rows, expected);
    assert_eq!(b["changes"][2]["comment"], "add tr");
    assert_eq!(
        b["changes"][2]["label"],
        json!({ "lang": "tr", "value": "insan türü" })
    );
    assert_eq!(b["changes"][2]["author_name"], "ayse");
    assert_eq!(b["next"], Value::Null);

    // Pages and kind filter.
    let (_, p1) = app.get("/recent-changes?limit=2").await;
    assert_eq!(p1["changes"].as_array().unwrap().len(), 2);
    let next = p1["next"].as_i64().unwrap();
    let (_, p2) = app
        .get(&format!("/recent-changes?limit=2&before={next}"))
        .await;
    assert_eq!(p2["changes"][0]["rev"], 2);
    let (_, props) = app.get("/recent-changes?kind=property").await;
    assert_eq!(props["changes"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cors_for_allowed_origins() {
    let Some(app) = app().await else { return };
    let preflight = |origin: &'static str| {
        app.http
            .request(reqwest::Method::OPTIONS, format!("{}/entities", app.url))
            .header("Origin", origin)
            .header("Access-Control-Request-Method", "POST")
            .header(
                "Access-Control-Request-Headers",
                "authorization, content-type",
            )
            .send()
    };
    let r = preflight("http://localhost:4200").await.unwrap();
    assert!(r.status().is_success());
    let h = r.headers();
    assert_eq!(h["access-control-allow-origin"], "http://localhost:4200");
    assert!(
        h["access-control-allow-methods"]
            .to_str()
            .unwrap()
            .contains("DELETE")
    );
    let r = preflight("https://evil.example").await.unwrap();
    assert!(r.headers().get("access-control-allow-origin").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_all_needs_confirmation_and_respects_links() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    let (s, _) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada"},"statements":{
                "P1":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);

    let (s, b) = app
        .post(
            "/entities/delete-all",
            json!({"kind":"item","confirm":"yes"}),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(b["error"]["code"], "confirmation_required");

    // Items still use P1.
    let (s, b) = app
        .post(
            "/entities/delete-all",
            json!({"kind":"property","confirm":"delete all properties"}),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], "entity_in_use");

    let (s, b) = app
        .post(
            "/entities/delete-all",
            json!({"kind":"item","confirm":"delete all items"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["deleted"], 2);
    let r = app
        .http
        .get(format!("{}/entities/E1", app.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::GONE);

    let (s, b) = app
        .post(
            "/entities/delete-all",
            json!({"kind":"property","confirm":"delete all properties"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["deleted"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_lockout_counts_the_client_behind_the_proxy() {
    let Some(app) = app().await else { return };
    let login = |from: &'static str, password: &'static str| {
        let app = &app;
        async move {
            app.http
                .post(format!("{}/auth/login", app.url))
                .header("X-Forwarded-For", from)
                .json(&json!({ "username": "admin", "password": password }))
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    for _ in 0..5 {
        assert_eq!(
            login("203.0.113.1", "wrong").await,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        login("203.0.113.1", ADMIN_PASSWORD).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another client behind the same proxy is not locked out.
    assert_eq!(login("203.0.113.2", ADMIN_PASSWORD).await, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_between_revisions() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada"},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_owned();
    let sid = b["statements"]["instance_of"][0]["id"].clone();
    let (s, b) = app
        .put(
            &format!("/entities/{id}"),
            json!({"kind":"item","base_rev":1,"labels":{"en":"Ada Lovelace","tr":"Ada"},
                "statements":{"instance_of":[{"id":sid,"rank":"preferred",
                    "value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // Default `from`: the revision before `to`.
    let (s, d) = app.get(&format!("/entities/{id}/diff?to=2&lang=en")).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert_eq!(d["from"]["rev"], 1);
    assert_eq!(d["to"]["rev"], 2);
    let paths: Vec<&str> = d["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["labels.en", "labels.tr", "statements.P1[0].rank"]);
    assert_eq!(d["changes"][0]["old"], "Ada");
    assert_eq!(d["changes"][0]["new"], "Ada Lovelace");
    assert_eq!(d["changes"][2]["statement"], sid);
    assert_eq!(d["referenced_labels"]["P1"]["value"], "instance of");
    assert_eq!(d["referenced_labels"]["E1"]["value"], "human");

    // `from=0`: the first revision as all additions.
    let (s, d) = app.get(&format!("/entities/{id}/diff?from=0&to=1")).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert!(d["from"].is_null());
    assert_eq!(d["changes"].as_array().unwrap().len(), 2);

    // Backwards: what a revert to revision 1 would change.
    let (s, d) = app.get(&format!("/entities/{id}/diff?from=2&to=1")).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert_eq!(d["changes"][0]["old"], "Ada Lovelace");
    assert_eq!(d["changes"][0]["new"], "Ada");
    let (s, _) = app.get(&format!("/entities/{id}/diff?to=9")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_brings_back_an_earlier_revision() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada"},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_owned();
    let sid = b["statements"]["instance_of"][0]["id"].clone();
    let (s, b) = app
        .put(
            &format!("/entities/{id}"),
            json!({"kind":"item","base_rev":1,"labels":{"en":"Vandalised"}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let path = format!("/entities/{id}/revert");
    let (s, b) = app.post(&path, json!({"to_rev":1,"base_rev":1})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");

    let (s, b) = app.post(&path, json!({"to_rev":1,"base_rev":2})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["rev"], 3);
    assert_eq!(b["labels"]["en"], "Ada");
    // The removed statement comes back with its old ID.
    assert_eq!(b["statements"]["instance_of"][0]["id"], sid);
    let (_, h) = app.get(&format!("/entities/{id}/history")).await;
    assert_eq!(h["revisions"][0]["comment"], "Revert to revision 1");
    assert_eq!(h["revisions"].as_array().unwrap().len(), 3);

    // Back to the content it already has: no new revision.
    let (s, b) = app.post(&path, json!({"to_rev":1,"base_rev":3})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["rev"], 3);

    let (s, _) = app.post(&path, json!({"to_rev":9,"base_rev":3})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = app.post(&path, json!({"to":1,"base_rev":3})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_updates_merge() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"item","labels":{"en":"Ada"},"statements":{
                "instance_of":[{"value":{"type":"item","value":"E1"}}]}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_owned();
    let path = format!("/entities/{id}");
    let start = b.clone();

    // Alice adds a description.
    let mut alice = start.clone();
    alice["descriptions"] = json!({"en":"mathematician"});
    let (s, b) = app.put(&path, alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // Bob, still on revision 1, renames and adds a statement: merged.
    let mut bob = start.clone();
    bob["labels"] = json!({"en":"Ada Lovelace"});
    bob["statements"]["nickname"] = json!([{"value":{"type":"string","value":"Enchantress"}}]);
    let (s, b) = app.put(&path, bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["rev"], 3);
    assert_eq!(b["labels"]["en"], "Ada Lovelace");
    assert_eq!(b["descriptions"]["en"], "mathematician");
    assert_eq!(
        b["statements"]["nickname"][0]["value"]["value"],
        "Enchantress"
    );

    // Carol, also on revision 1, renames differently: a conflict.
    let mut carol = start.clone();
    carol["labels"] = json!({"en":"Countess of Lovelace"});
    let (s, b) = app.put(&path, carol).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    let c = &b["error"]["conflicts"];
    assert_eq!(c.as_array().unwrap().len(), 1, "{b}");
    assert_eq!(c[0]["path"], "labels.en");
    assert_eq!(c[0]["base"], "Ada");
    assert_eq!(c[0]["theirs"], "Ada Lovelace");
    assert_eq!(c[0]["ours"], "Countess of Lovelace");
    // Resolve: the merged document, with our side chosen, at the current revision.
    let mut merged = b["error"]["merged"].clone();
    assert_eq!(merged["labels"]["en"], "Countess of Lovelace");
    assert_eq!(merged["descriptions"]["en"], "mathematician");
    merged["base_rev"] = b["error"]["current_rev"].clone();
    let (s, b) = app.put(&path, merged).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["rev"], 4);
    assert_eq!(
        b["statements"]["nickname"][0]["value"]["value"],
        "Enchantress"
    );

    // An unknown base revision.
    let mut dave = start.clone();
    dave["rev"] = json!(9);
    let (s, b) = app.put(&path, dave).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
}

// ---------------------------------------------------------------------------
// OpenID Connect
// ---------------------------------------------------------------------------

/// The fake provider's signing key (P-256) and its public coordinates.
const OIDC_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgKRAq/IE3TeBjG0tW
R9EBuKnnWONz3RI87d3zl2hymRuhRANCAAQhE/BXua0M5VH1tBq5kzugXu+/IZe6
+q/uoWElgFFE6pCHSRpSJLLQa8YP/BIZSz9MmMIQSDqfXR9dw9mEGdbP
-----END PRIVATE KEY-----";
const OIDC_X: &str = "IRPwV7mtDOVR9bQauZM7oF7vvyGXuvqv7qFhJYBRROo";
const OIDC_Y: &str = "kIdJGlIkstBrxg_8EhlLP0yYwhBIOp9dH13D2YQZ1s8";
/// Another key, unknown to the provider.
const OTHER_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgggy3GgXRQq8Gf+HL
szC7X5ZGLtdQpVe8RYO5e6VYkk+hRANCAAQzXzNbLWJzVgCridDdVqIBTGP3Rfi9
xxD4JZRJGlFyNk8QcETxk/I4J9Dr8JPQ5aNdXtewwxz7ZwigEFXTFQaK
-----END PRIVATE KEY-----";

/// The nonce the fake provider puts into its next ID token.
type Nonce = std::sync::Arc<std::sync::Mutex<String>>;

/// Serves a discovery document, keys, and a token endpoint that trades the
/// code `the-code` (with the client secret `s3cret`) for an ID token;
/// returns the issuer.
async fn fake_provider() -> (String, Nonce) {
    use axum::{
        Form, Json, Router,
        http::StatusCode,
        routing::{get, post},
    };
    use std::collections::HashMap;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let nonce = Nonce::default();
    let doc = json!({ "issuer": issuer, "jwks_uri": format!("{issuer}/keys"),
                      "authorization_endpoint": format!("{issuer}/authorize"),
                      "token_endpoint": format!("{issuer}/token") });
    let (iss, n) = (issuer.clone(), nonce.clone());
    let token = move |Form(f): Form<HashMap<String, String>>| async move {
        let ok = f.get("grant_type").map(String::as_str) == Some("authorization_code")
            && f.get("code").map(String::as_str) == Some("the-code")
            && f.get("client_secret").map(String::as_str) == Some("s3cret")
            && f.get("code_verifier").is_some_and(|v| v.len() >= 43)
            && f.get("redirect_uri")
                .is_some_and(|u| u.ends_with("/auth/oidc/callback"));
        if !ok {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid_grant" })),
            );
        }
        let claims = json!({ "iss": iss, "aud": "olobase-panel", "sub": "u-42",
                             "given_name": "Ayşe", "family_name": "Yılmaz",
                             "nonce": *n.lock().unwrap(), "exp": now() + 300 });
        let id_token = jwt(OIDC_KEY, "k1", claims);
        (
            StatusCode::OK,
            Json(json!({ "access_token": "opaque", "id_token": id_token })),
        )
    };
    let keys = json!({ "keys": [{ "kty": "EC", "crv": "P-256", "kid": "k1", "use": "sig",
                                   "alg": "ES256", "x": OIDC_X, "y": OIDC_Y }] });
    let router = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || async move { Json(doc) }),
        )
        .route("/keys", get(move || async move { Json(keys) }))
        .route("/token", post(token));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (issuer, nonce)
}

fn jwt(key: &str, kid: &str, claims: Value) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some(kid.into());
    let key = jsonwebtoken::EncodingKey::from_ec_pem(key.as_bytes()).unwrap();
    jsonwebtoken::encode(&header, &claims, &key).unwrap()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oidc_providers_and_tokens() {
    let Some(app) = app().await else { return };
    let (issuer, _) = fake_provider().await;
    let r = app
        .http
        .post(format!("{}/auth/login", app.url))
        .json(&json!({ "username": "admin", "password": ADMIN_PASSWORD }))
        .send()
        .await
        .unwrap();
    let admin = r.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let send = |method: reqwest::Method, path: &str, token: &str, body: Option<Value>| {
        let mut req = app
            .http
            .request(method, format!("{}{path}", app.url))
            .bearer_auth(token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        async move {
            let r = req.send().await.unwrap();
            let status = r.status();
            (status, r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let provider = json!({ "name": "Test IdP", "issuer": issuer, "audience": "olobase",
                           "client_id": "olobase-panel" });
    let post = reqwest::Method::POST;

    // Only the built-in admin manages providers.
    let (s, b) = send(
        post.clone(),
        "/admin/oidc-providers",
        TOKEN,
        Some(provider.clone()),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["error"]["code"], "admin_only");

    // An unreachable provider is refused with the reason.
    let mut bad = provider.clone();
    bad["issuer"] = json!("http://127.0.0.1:1");
    let (s, b) = send(post.clone(), "/admin/oidc-providers", &admin, Some(bad)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["violations"][0]["code"], "provider_unreachable");

    let (s, b) = send(
        post.clone(),
        "/admin/oidc-providers",
        &admin,
        Some(provider.clone()),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_owned();
    assert_eq!(b["scopes"], "openid profile email");
    let (s, b) = send(
        post.clone(),
        "/admin/oidc-providers",
        &admin,
        Some(provider.clone()),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["violations"][0]["code"], "duplicate_issuer");

    let (s, b) = send(reqwest::Method::GET, "/admin/oidc-providers", &admin, None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["providers"][0]["keys"]["keys"], 1, "{b}");
    let (_, cfg) = app.get("/auth/config").await;
    assert_eq!(cfg["password_login"], true);
    assert_eq!(cfg["oidc"][0]["client_id"], "olobase-panel");
    assert!(cfg["oidc"][0].get("audience").is_none());

    let (s, b) = send(
        post.clone(),
        "/admin/oidc-providers/test",
        &admin,
        Some(json!({ "issuer": issuer })),
    )
    .await;
    assert_eq!(
        (s, b["ok"].clone(), b["keys"].clone()),
        (StatusCode::OK, json!(true), json!(1))
    );

    // A valid token writes; the revision names the person.
    let claims = |aud: &str, exp: u64| {
        json!({ "iss": issuer, "aud": aud, "exp": exp, "sub": "u42",
                "name": "Ayşe Yılmaz", "preferred_username": "ayse" })
    };
    let good = jwt(OIDC_KEY, "k1", claims("olobase", now() + 300));
    // First sign-in under `approval` (the default): a pending member.
    let (s, b) = send(reqwest::Method::GET, "/auth/whoami", &good, None).await;
    assert_eq!(
        (s, b["error"]["code"].clone()),
        (StatusCode::FORBIDDEN, json!("membership_pending")),
        "{b}"
    );
    let mut pending = Value::Null;
    for _ in 0..50 {
        let (_, b) = send(
            reqwest::Method::GET,
            "/admin/members?status=pending",
            &admin,
            None,
        )
        .await;
        if let Some(m) = b["members"].as_array().and_then(|m| m.first()) {
            pending = m.clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(pending["display_name"], "Ayşe Yılmaz", "{pending}");
    let member = pending["id"].as_str().unwrap().to_owned();
    let (s, b) = send(
        reqwest::Method::PUT,
        &format!("/admin/members/{member}"),
        &admin,
        Some(json!({ "status": "active" })),
    )
    .await;
    assert_eq!(
        (s, b["status"].clone()),
        (StatusCode::OK, json!("active")),
        "{b}"
    );
    let (s, b) = send(reqwest::Method::GET, "/auth/whoami", &good, None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let host = issuer.trim_start_matches("http://");
    assert_eq!(b["id"], format!("oidc:{host}:u42"));
    assert_eq!(b["name"], "Ayşe Yılmaz");
    assert_eq!(b["admin"], false);
    let (s, b) = send(
        post.clone(),
        "/entities",
        &good,
        Some(json!({"kind":"item","labels":{"en":"Ada"}})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let item = b["id"].as_str().unwrap().to_owned();
    let (_, h) = app.get(&format!("/entities/{item}/history")).await;
    assert_eq!(h["revisions"][0]["author"], format!("oidc:{host}:u42"));
    assert_eq!(h["revisions"][0]["author_name"], "Ayşe Yılmaz");

    // An editor is not an admin; a member with the admin role is.
    let (s, _) = send(reqwest::Method::GET, "/admin/oidc-providers", &good, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let member_url = format!("/admin/members/{member}");
    send(
        reqwest::Method::PUT,
        &member_url,
        &admin,
        Some(json!({ "role": "admin" })),
    )
    .await;
    let (s, _) = send(reqwest::Method::GET, "/admin/oidc-providers", &good, None).await;
    assert_eq!(s, StatusCode::OK);
    let (_, b) = send(reqwest::Method::GET, "/auth/whoami", &good, None).await;
    assert_eq!(b["admin"], true);
    // Suspended: refused at once, with a reason.
    send(
        reqwest::Method::PUT,
        &member_url,
        &admin,
        Some(json!({ "status": "disabled", "role": "editor" })),
    )
    .await;
    let (s, b) = send(reqwest::Method::GET, "/auth/whoami", &good, None).await;
    assert_eq!(
        (s, b["error"]["code"].clone()),
        (StatusCode::FORBIDDEN, json!("member_suspended"))
    );
    let (s, _) = send(
        reqwest::Method::PUT,
        &member_url,
        &admin,
        Some(json!({ "status": "nope" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    send(
        reqwest::Method::PUT,
        &member_url,
        &admin,
        Some(json!({ "status": "active" })),
    )
    .await;

    // Refused: expired, wrong audience, wrong key, unknown key, unknown issuer.
    let refused = [
        jwt(OIDC_KEY, "k1", claims("olobase", now() - 3600)),
        jwt(OIDC_KEY, "k1", claims("someone-else", now() + 300)),
        jwt(OTHER_KEY, "k1", claims("olobase", now() + 300)),
        jwt(OIDC_KEY, "k9", claims("olobase", now() + 300)),
        jwt(
            OIDC_KEY,
            "k1",
            json!({ "iss": "https://elsewhere.example.org", "aud": "olobase",
                                    "exp": now() + 300, "sub": "u42" }),
        ),
    ];
    for t in &refused {
        let (s, b) = send(reqwest::Method::GET, "/auth/whoami", t, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}");
    }

    // Disabled: its tokens stop working, and it leaves the public list.
    let mut off = provider.clone();
    off["enabled"] = json!(false);
    let (s, b) = send(
        reqwest::Method::PUT,
        &format!("/admin/oidc-providers/{id}"),
        &admin,
        Some(off),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, _) = send(reqwest::Method::GET, "/auth/whoami", &good, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (_, cfg) = app.get("/auth/config").await;
    assert_eq!(cfg["oidc"].as_array().unwrap().len(), 0);

    let (s, _) = send(
        reqwest::Method::DELETE,
        &format!("/admin/oidc-providers/{id}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = send(
        reqwest::Method::DELETE,
        &format!("/admin/oidc-providers/{id}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// The value of `name` in a URL's fragment or query (`a=1&b=2`).
fn param(part: &str, name: &str) -> Option<String> {
    part.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == name).then(|| {
            let bytes = v.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' && i + 2 < bytes.len() + 1 {
                    out.push(u8::from_str_radix(&v[i + 1..i + 3], 16).unwrap());
                    i += 3;
                } else {
                    out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap()
        })
    })
}

/// A provider like Microsoft: one address for the accounts of every
/// organisation, whose tokens name the organisation as issuer. Returns its
/// address, without `/common/v2.0`.
async fn fake_tenants() -> String {
    use axum::{Json, Router, routing::get};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let template = format!("{base}/{{tenantid}}/v2.0");
    let doc = json!({ "issuer": template, "jwks_uri": format!("{base}/keys"),
                      "authorization_endpoint": format!("{base}/authorize"),
                      "token_endpoint": format!("{base}/token") });
    let key = |kid: &str, issuer: String| {
        json!({ "kty": "EC", "crv": "P-256", "kid": kid, "use": "sig", "alg": "ES256",
                "x": OIDC_X, "y": OIDC_Y, "issuer": issuer })
    };
    let personal = template.replace("{tenantid}", PERSONAL);
    let keys = json!({ "keys": [key("any", template), key("personal", personal)] });
    let router = Router::new()
        .route(
            "/{alias}/v2.0/.well-known/openid-configuration",
            get(move || async move { Json(doc) }),
        )
        .route("/keys", get(move || async move { Json(keys) }));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    base
}

const PERSONAL: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accounts_of_many_organisations() {
    let Some(app) = app().await else { return };
    let base = fake_tenants().await;
    let (_, s) = app
        .post(
            "/auth/login",
            json!({ "username": "admin", "password": ADMIN_PASSWORD }),
        )
        .await;
    let admin = s["token"].as_str().unwrap().to_owned();
    let provider = |alias: &str, id_claim: &str| {
        json!({ "name": "Microsoft", "issuer": format!("{base}/{alias}/v2.0"),
                "client_id": "panel", "audience": "panel", "signup": "open",
                "id_claim": id_claim })
    };
    let create = |body: Value| {
        app.http
            .post(format!("{}/admin/oidc-providers", app.url))
            .bearer_auth(&admin)
            .json(&body)
            .send()
    };
    // Another claim than `sub` could be set by any organisation.
    let r = create(provider("common", "email")).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let e: Value = r.json().await.unwrap();
    assert_eq!(e["error"]["violations"][0]["path"], "id_claim", "{e}");
    // The template belongs to the shared addresses only.
    let r = create(provider("elsewhere", "sub")).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let r = create(provider("common", "sub")).await.unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let id = r.json::<Value>().await.unwrap()["id"].clone();

    const UNI: &str = "72017495-09a5-4ccf-98e0-2760843e00fd";
    let token = |kid: &str, tid: &str, iss: &str, sub: &str| {
        jwt(
            OIDC_KEY,
            kid,
            json!({ "iss": format!("{base}/{iss}/v2.0"), "tid": tid, "aud": "panel",
                    "sub": sub, "name": "Ada", "email": "ada@example.org", "exp": now() + 300 }),
        )
    };
    let write = |token: String| async {
        app.http
            .post(format!("{}/entities", app.url))
            .bearer_auth(token)
            .json(&json!({ "kind": "item", "labels": { "en": "x" } }))
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(
        write(token("any", UNI, UNI, "uni")).await,
        StatusCode::CREATED
    );
    assert_eq!(
        write(token("personal", PERSONAL, PERSONAL, "home")).await,
        StatusCode::CREATED
    );
    for (why, t) in [
        ("another issuer", token("any", UNI, PERSONAL, "a")),
        ("not a tenant", token("any", "common", "common", "b")),
        (
            "a key for personal accounts",
            token("personal", UNI, UNI, "c"),
        ),
    ] {
        assert_eq!(write(t).await, StatusCode::UNAUTHORIZED, "{why}");
    }

    // An address that nobody has checked is not shown to admins.
    let mut db = PgConnection::connect(&app.db_url).await.unwrap();
    let mut members: Vec<(String, Option<String>)> = Vec::new();
    for _ in 0..50 {
        members = sqlx::query_as("SELECT identity, email FROM member ORDER BY identity DESC")
            .fetch_all(&mut db)
            .await
            .unwrap();
        if members.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let host = base.strip_prefix("http://").unwrap();
    assert_eq!(
        members,
        [
            (format!("oidc:{host}:uni"), None),
            (format!("oidc:{host}:home"), Some("ada@example.org".into())),
        ]
    );

    // Only organisations.
    let r = app
        .http
        .put(format!(
            "{}/admin/oidc-providers/{}",
            app.url,
            id.as_str().unwrap()
        ))
        .bearer_auth(&admin)
        .json(&provider("organizations", "sub"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        write(token("any", UNI, UNI, "uni")).await,
        StatusCode::CREATED
    );
    assert_eq!(
        write(token("personal", PERSONAL, PERSONAL, "home")).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_sign_in() {
    let Some(app) = app().await else { return };
    let (issuer, nonce) = fake_provider().await;
    let (_, s) = app
        .post(
            "/auth/login",
            json!({ "username": "admin", "password": ADMIN_PASSWORD }),
        )
        .await;
    let admin = s["token"].as_str().unwrap().to_owned();
    let as_admin = |r: reqwest::RequestBuilder| r.bearer_auth(&admin);

    // A provider that signs in through the server, with a client secret.
    let r = as_admin(app.http.post(format!("{}/admin/oidc-providers", app.url)))
        .json(
            &json!({ "name": "Uni", "issuer": issuer, "client_id": "olobase-panel",
                       "flow": "server", "client_secret": "s3cret", "signup": "open" }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let p: Value = r.json().await.unwrap();
    assert_eq!(p["has_secret"], true);
    assert_eq!(p["audience"], "olobase-panel");
    assert!(p.get("client_secret").is_none(), "{p}");
    let id = p["id"].as_str().unwrap().to_owned();
    let list: Value = as_admin(app.http.get(format!("{}/admin/oidc-providers", app.url)))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        list["callback_url"]
            .as_str()
            .unwrap()
            .ends_with("/auth/oidc/callback")
    );
    let (_, config) = app.get("/auth/config").await;
    assert_eq!(config["oidc"][0]["flow"], "server");

    // The stored secret is encrypted.
    let mut db = PgConnection::connect(&app.db_url).await.unwrap();
    let sealed: Vec<u8> =
        sqlx::query_scalar("SELECT client_secret FROM oidc_provider WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&mut db)
            .await
            .unwrap();
    assert!(!sealed.windows(6).any(|w| w == b"s3cret"));

    // With a secret that cannot be read (another OLOBASE_SECRET_KEY) the
    // provider is not offered, and the admin sees that the secret is missing.
    let store = "UPDATE oidc_provider SET client_secret = $2 WHERE id = $1::uuid";
    for (secret, readable) in [(b"unreadable".to_vec(), false), (sealed, true)] {
        sqlx::query(store)
            .bind(&id)
            .bind(secret)
            .execute(&mut db)
            .await
            .unwrap();
        let (_, config) = app.get("/auth/config").await;
        assert_eq!(config["oidc"].as_array().unwrap().len(), readable as usize);
        let r = as_admin(app.http.get(format!("{}/admin/oidc-providers", app.url)))
            .send()
            .await
            .unwrap();
        let list: Value = r.json().await.unwrap();
        assert_eq!(list["providers"][0]["has_secret"], readable);
    }

    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let start = |return_to: &str| {
        browser
            .get(format!("{}/auth/oidc/{id}/start", app.url))
            .query(&[("return_to", return_to)])
            .send()
    };
    // Only back to the panel's origin: elsewhere the token would leak.
    assert_eq!(
        start("https://evil.example/x").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );

    let back = "http://localhost:4200/auth/callback?back=%2Fitems";
    let r = start(back).await.unwrap();
    assert_eq!(r.status(), StatusCode::FOUND);
    let location = r.headers()["location"].to_str().unwrap().to_owned();
    assert!(
        location.starts_with(&format!("{issuer}/authorize?")),
        "{location}"
    );
    let query = location.split_once('?').unwrap().1;
    let state = param(query, "state").unwrap();
    assert_eq!(
        param(query, "code_challenge_method").as_deref(),
        Some("S256")
    );
    *nonce.lock().unwrap() = param(query, "nonce").unwrap();
    let cookie = r.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    let cookie = cookie.split(';').next().unwrap().to_owned();

    // At the root of its address the cookie is for `/auth/oidc`. Behind a
    // proxy that serves the API under a path, browsers see that path first.
    assert!(
        r.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("; Path=/auth/oidc;")
    );
    let mut config = app.config.clone();
    config.public_url = Some("https://example.org/olobase-api".into());
    let router = olobase_server::build(&config).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let prefixed = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let r = browser
        .get(format!("{prefixed}/auth/oidc/{id}/start"))
        .query(&[("return_to", back)])
        .send()
        .await
        .unwrap();
    let set = r.headers()["set-cookie"].to_str().unwrap();
    assert!(set.contains("; Path=/olobase-api/auth/oidc;"), "{set}");
    let query = r.headers()["location"].to_str().unwrap();
    assert_eq!(
        param(query.split_once('?').unwrap().1, "redirect_uri").as_deref(),
        Some("https://example.org/olobase-api/auth/oidc/callback")
    );
    let r = as_admin(app.http.post(format!("{prefixed}/entities")))
        .json(&json!({ "kind": "item", "labels": { "en": "Under a path" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let to = r.headers()["location"].to_str().unwrap();
    assert!(to.starts_with("/olobase-api/entities/E"), "{to}");

    let callback = |query: String, cookie: Option<String>| {
        let mut r = browser.get(format!("{}/auth/oidc/callback?{query}", app.url));
        if let Some(c) = cookie {
            r = r.header("cookie", c);
        }
        r.send()
    };
    // A wrong state ends at the panel with an error.
    let r = callback("code=the-code&state=nope".to_string(), Some(cookie.clone()))
        .await
        .unwrap();
    let to = r.headers()["location"].to_str().unwrap().to_owned();
    assert!(
        to.starts_with("http://localhost:4200/auth/callback?back=%2Fitems#error="),
        "{to}"
    );
    // Without the cookie: not started here.
    let r = callback(format!("code=the-code&state={state}"), None)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let r = callback(format!("code=the-code&state={state}"), Some(cookie.clone()))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FOUND);
    let to = r.headers()["location"].to_str().unwrap().to_owned();
    let (page, fragment) = to.split_once('#').unwrap();
    assert_eq!(page, back);
    let token = param(fragment, "token").unwrap_or_else(|| panic!("{to}"));
    assert!(param(fragment, "expires_at").is_some());

    let me: Value = app
        .http
        .get(format!("{}/auth/whoami", app.url))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let host = issuer.trim_start_matches("http://");
    assert_eq!(me["id"], format!("oidc:{host}:u-42"));
    assert_eq!(me["name"], "Ayşe Yılmaz");
    assert_eq!(me["admin"], false);

    // Writes are recorded under that person.
    let r = app
        .http
        .post(format!("{}/entities", app.url))
        .bearer_auth(&token)
        .json(&json!({ "kind": "item", "labels": { "en": "Signed in through the server" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let e: Value = r.json().await.unwrap();
    let (_, h) = app
        .get(&format!("/entities/{}/history", e["id"].as_str().unwrap()))
        .await;
    assert_eq!(h["revisions"][0]["author_name"], "Ayşe Yılmaz");

    // Disabling the provider ends its sessions at once; the secret is kept.
    let r = as_admin(
        app.http
            .put(format!("{}/admin/oidc-providers/{id}", app.url)),
    )
    .json(
        &json!({ "name": "Uni", "issuer": issuer, "client_id": "olobase-panel",
                       "flow": "server", "signup": "open", "enabled": false }),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.json::<Value>().await.unwrap()["has_secret"], true);
    let r = app
        .http
        .get(format!("{}/auth/whoami", app.url))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // GitHub needs a client secret.
    let r = as_admin(app.http.post(format!("{}/admin/oidc-providers", app.url)))
        .json(&json!({ "name": "GitHub", "kind": "github", "client_id": "Iv1.x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_tokens_managed_by_the_admin() {
    let Some(app) = app().await else { return };
    let (_, s) = app
        .post(
            "/auth/login",
            json!({ "username": "admin", "password": ADMIN_PASSWORD }),
        )
        .await;
    let admin = s["token"].as_str().unwrap().to_owned();
    let url = format!("{}/admin/api-tokens", app.url);

    // Only the admin: not even a static token.
    let r = app.http.get(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    let r = app
        .http
        .post(&url)
        .bearer_auth(&admin)
        .json(&json!({ "name": "import-bot" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let created: Value = r.json().await.unwrap();
    let key = created["token"].as_str().unwrap().to_owned();
    assert!(key.starts_with(created["prefix"].as_str().unwrap()));
    let id = created["id"].as_str().unwrap().to_owned();

    // Shown once: the list has no keys, and the database only a digest.
    let list: Value = app
        .http
        .get(&url)
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["tokens"][0]["name"], "import-bot");
    assert!(list["tokens"][0].get("token").is_none());
    assert!(!list.to_string().contains(&key));

    // The key writes, as `token:import-bot`.
    let r = app
        .http
        .post(format!("{}/entities", app.url))
        .bearer_auth(&key)
        .json(&json!({ "kind": "item", "labels": { "en": "Imported" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let e: Value = r.json().await.unwrap();
    let (_, h) = app
        .get(&format!("/entities/{}/history", e["id"].as_str().unwrap()))
        .await;
    assert_eq!(h["revisions"][0]["author"], "token:import-bot");

    // Names are unique and plain; expiries lie ahead.
    for (body, field) in [
        (json!({ "name": "import-bot" }), "name"),
        (json!({ "name": "two words" }), "name"),
        (
            json!({ "name": "old", "expires_at": "2020-01-01T00:00:00Z" }),
            "expires_at",
        ),
    ] {
        let r = app
            .http
            .post(&url)
            .bearer_auth(&admin)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"]["violations"][0]["path"], field, "{v}");
    }

    // An expired key is refused (expiry set in the past behind the API's back).
    let r = app
        .http
        .post(&url)
        .bearer_auth(&admin)
        .json(&json!({ "name": "short-lived", "expires_at": "2099-01-01T00:00:00Z" }))
        .send()
        .await
        .unwrap();
    let short: Value = r.json().await.unwrap();
    let mut db = PgConnection::connect(&app.db_url).await.unwrap();
    sqlx::query(
        "UPDATE api_token SET expires_at = now() - interval '1 minute' WHERE name = 'short-lived'",
    )
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::query("SELECT pg_notify('olobase_api_tokens', '')")
        .execute(&mut db)
        .await
        .unwrap();
    let whoami = |t: String| {
        app.http
            .get(format!("{}/auth/whoami", app.url))
            .bearer_auth(t)
            .send()
    };
    let mut status = StatusCode::OK;
    for _ in 0..50 {
        status = whoami(short["token"].as_str().unwrap().to_owned())
            .await
            .unwrap()
            .status();
        if status == StatusCode::UNAUTHORIZED {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Deleting a key ends it at once.
    let r = app
        .http
        .delete(format!("{url}/{id}"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        whoami(key).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let r = app
        .http
        .delete(format!("{url}/{id}"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn labels_and_prefixes() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of ("instance of" / "örneği"), E1 human / insan
    let (s, b) = app.get("/labels?ids=E1,P1,E999,E1&lang=tr").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["labels"]["E1"]["value"], "insan");
    assert_eq!(b["labels"]["P1"]["value"], "örneği");
    assert!(b["labels"].get("E999").is_none());
    let (s, _) = app.get("/labels?ids=nope").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (_, b) = app.get("/labels").await;
    assert_eq!(b["labels"], json!({}));

    let (s, b) = app.get("/sparql/prefixes").await;
    assert_eq!(s, StatusCode::OK);
    let p = b["prefixes"].as_array().unwrap();
    assert!(p.iter().any(|x| x["prefix"] == "obd"));
    assert!(p.iter().any(|x| x["prefix"] == "rdfs"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sparql_model() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of ("instance of" / "örneği"), E1 human / insan
    let (s, b) = app
        .post(
            "/entities",
            json!({"kind":"schema","key":"person","labels":{"en":"Person"},
                   "applies_to":{"instance_of":["E1"]},
                   "fields":[{"property":"instance_of","type":"item","required":true}]}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = app.get("/sparql/model?lang=tr").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let p1 = b["properties"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "P1")
        .unwrap();
    assert_eq!(p1["key"], "instance_of");
    assert_eq!(p1["datatype"], "item");
    assert_eq!(p1["label"]["value"], "örneği");
    let schema = &b["schemas"][0];
    assert_eq!(schema["label"]["value"], "Person");
    assert_eq!(schema["applies_to"], json!({"P1": ["E1"]}));
    assert_eq!(schema["fields"][0]["property"], "P1");

    // The subtype property, once there is one.
    assert!(b.get("subtype_property").is_none(), "{b}");
    let (s, p) = app
        .post(
            "/entities",
            json!({"kind":"property","datatype":"item","key":"subclass_of","labels":{"en":"subclass of"}}),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{p}");
    let (_, b) = app.get("/sparql/model").await;
    assert_eq!(b["subtype_property"], p["id"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preferences_belong_to_a_person() {
    let Some(app) = app().await else { return };
    let r = app.http.get(format!("{}/auth/preferences", app.url));
    assert_eq!(r.send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

    let (_, b) = app
        .post(
            "/auth/login",
            json!({ "username": "admin", "password": ADMIN_PASSWORD }),
        )
        .await;
    let admin = b["token"].as_str().unwrap().to_owned();
    let call = async |method: &str, path: &str, token: &str, body: Value| {
        let r = app
            .http
            .request(method.parse().unwrap(), format!("{}{path}", app.url))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status(), r.json::<Value>().await.unwrap_or_default())
    };
    let put = async |name: &str, token: &str, value: Value| {
        let path = format!("/auth/preferences/{name}");
        call("PUT", &path, token, json!({ "value": value })).await.0
    };
    let mine = async |token: &str| {
        let (s, b) = call("GET", "/auth/preferences", token, json!({})).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b["preferences"].clone()
    };
    assert_eq!(mine(TOKEN).await, json!({}));
    assert_eq!(put("theme", TOKEN, json!("light")).await, 204);
    assert_eq!(put("theme", TOKEN, json!("dark")).await, 204);
    assert_eq!(put("columns", TOKEN, json!(["a", 1])).await, 204);
    assert_eq!(put("theme", &admin, json!("auto")).await, 204);
    assert_eq!(
        mine(TOKEN).await,
        json!({ "theme": "dark", "columns": ["a", 1] })
    );
    assert_eq!(mine(&admin).await, json!({ "theme": "auto" }));
    assert_eq!(put("columns", TOKEN, Value::Null).await, 204);
    assert_eq!(mine(TOKEN).await, json!({ "theme": "dark" }));

    for (name, value) in [
        ("Theme", json!(1)),
        (&*"x".repeat(65), json!(1)),
        ("theme", json!("x".repeat(2000))),
        ("theme", json!("\0")),
    ] {
        assert_eq!(put(name, TOKEN, value).await, 400, "{name}");
    }
    // No endless store; what is there can still be changed.
    for i in 1..50 {
        assert_eq!(put(&format!("p{i}"), TOKEN, json!(i)).await, 204);
    }
    assert_eq!(put("one-more", TOKEN, json!(1)).await, 400);
    assert_eq!(put("theme", TOKEN, json!("light")).await, 204);

    // They go with the person.
    let (_, b) = call(
        "POST",
        "/admin/api-tokens",
        &admin,
        json!({ "name": "bot" }),
    )
    .await;
    let bot = b["token"].as_str().unwrap();
    assert_eq!(put("theme", bot, json!("dark")).await, 204);
    let path = format!("/admin/api-tokens/{}", b["id"].as_str().unwrap());
    assert_eq!(call("DELETE", &path, &admin, json!({})).await.0, 204);
    let pool = sqlx::PgPool::connect(&app.db_url).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM preference WHERE actor = 'token:bot'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

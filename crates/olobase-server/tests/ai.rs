//! Help with SPARQL from a language model, against stand-ins for the model
//! provider and the query engine.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::http::StatusCode as Status;
use axum::response::{IntoResponse, Response};
use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

/// A stand-in for a model provider: gives the scripted answers in turn and
/// keeps the requests (path, key headers, body).
#[derive(Clone, Default)]
struct Provider {
    url: String,
    answers: Arc<Mutex<VecDeque<(u16, Value)>>>,
    asked: Arc<Mutex<Vec<(String, String, Value)>>>,
}

impl Provider {
    async fn start() -> Provider {
        async fn answer(State(p): State<Provider>, r: Request) -> Response {
            let (parts, body) = r.into_parts();
            let header = |n: &str| {
                let v = parts.headers.get(n).and_then(|v| v.to_str().ok());
                v.unwrap_or_default().to_owned()
            };
            let key = format!("{}{}", header("x-api-key"), header("authorization"));
            let path = parts.uri.path().to_owned();
            let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
            // A GET has none.
            let body = serde_json::from_slice(&body).unwrap_or_default();
            p.asked.lock().unwrap().push((path, key, body));
            let next = p.answers.lock().unwrap().pop_front();
            let (status, v) = next.expect("a scripted answer");
            (Status::from_u16(status).unwrap(), axum::Json(v)).into_response()
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = Provider {
            url: format!("http://{}", l.local_addr().unwrap()),
            ..Provider::default()
        };
        let app = axum::Router::new().fallback(answer).with_state(p.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        p
    }

    fn will_say(&self, text: &str) {
        let v = json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }],
                        "usage": { "input_tokens": 100, "output_tokens": 10 } });
        self.answers.lock().unwrap().push_back((200, v));
    }

    fn requests(&self) -> Vec<(String, String, Value)> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

/// The last user message of a request.
fn last(body: &Value) -> &str {
    let m = body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(m["role"], "user");
    m["content"].as_str().unwrap()
}

/// A stand-in for QLever: refuses queries that contain `BROKEN`, and finds
/// nothing for those with `EMPTY`.
async fn engine() -> String {
    async fn answer(body: String) -> Response {
        if body.contains("BROKEN") {
            let e = json!({ "exception": "Invalid SPARQL query: BROKEN" });
            return (Status::BAD_REQUEST, axum::Json(e)).into_response();
        }
        if body.contains("EMPTY") {
            let none = json!({ "head": { "vars": [] }, "results": { "bindings": [] } });
            return axum::Json(none).into_response();
        }
        // Where an item is used as a value; the body is URL-encoded.
        if body.contains("DISTINCT") {
            let iri = |v: &str| json!({ "type": "uri", "value": format!("https://data.example.org/{v}") });
            let row = json!({ "a": iri("entity/E1"), "b": iri("prop/direct/P1") });
            let found = json!({ "head": { "vars": ["a", "b"] }, "results": { "bindings": [row] } });
            return axum::Json(found).into_response();
        }
        axum::Json(
            json!({ "head": { "vars": ["type"] }, "results": { "bindings": [
            { "type": { "type": "uri", "value": "https://data.example.org/entity/E1" } }] } }),
        )
        .into_response()
    }
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let app = axum::Router::new().fallback(answer);
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

async fn call(
    app: &App,
    method: &str,
    path: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let r = app
        .http
        .request(method.parse().unwrap(), format!("{}{path}", app.url))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    (r.status(), r.json().await.unwrap_or(Value::Null))
}

async fn admin(app: &App) -> String {
    let login = json!({ "username": "admin", "password": ADMIN_PASSWORD });
    let (s, b) = app.post("/auth/login", login).await;
    assert_eq!(s, StatusCode::OK);
    b["token"].as_str().unwrap().to_owned()
}

const KEY: &str = "sk-test-0123456789-wxyz";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admins_set_models_up() {
    let Some(app) = app().await else { return };
    let token = admin(&app).await;
    let provider = Provider::start().await;
    let input = json!({ "name": "Claude", "api": "anthropic", "base_url": provider.url,
                        "model": "claude-test", "is_default": true });

    // Members and API keys may not.
    for (method, path) in [
        ("GET", "/admin/ai-providers"),
        ("POST", "/admin/ai-providers"),
        ("POST", "/admin/ai-providers/test"),
    ] {
        let (s, b) = call(&app, method, path, TOKEN, input.clone()).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}: {b}");
    }

    let (s, created) = call(&app, "POST", "/admin/ai-providers", &token, input.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    assert_eq!(created["needs_key"], true);
    let id = created["id"].as_str().unwrap().to_owned();
    let path = format!("/admin/ai-providers/{id}");
    // There is no shared key to set.
    let mut shared = input.clone();
    shared["api_key"] = json!(KEY);
    let (s, b) = call(&app, "PUT", &path, &token, shared.clone()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, b) = call(&app, "POST", "/admin/ai-providers", &token, input.clone()).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["violations"][0]["code"], "duplicate_name");

    // Everything wrong is reported at once.
    let bad = json!({ "name": " ", "api": "x", "base_url": "ftp://x", "model": "",
                      "needs_key": false });
    let (s, b) = call(&app, "POST", "/admin/ai-providers", &token, bad).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["violations"].as_array().unwrap().len(), 3, "{b}");

    let mut change = input.clone();
    change["model"] = json!("claude-other");
    let (s, b) = call(&app, "PUT", &path, &token, change.clone()).await;
    assert_eq!((s, &b["model"]), (StatusCode::OK, &json!("claude-other")));

    // A typed key is for this one request …
    let mut test = change.clone();
    test["api_key"] = json!(KEY);
    provider.will_say("ready");
    let (s, b) = call(
        &app,
        "POST",
        "/admin/ai-providers/test",
        &token,
        test.clone(),
    )
    .await;
    assert_eq!((s, &b["ok"]), (StatusCode::OK, &json!(true)), "{b}");
    let (asked_path, key, body) = provider.requests().remove(0);
    assert_eq!((asked_path.as_str(), key.as_str()), ("/v1/messages", KEY));
    let log = b["log"].to_string();
    for part in ["/v1/messages", "200 OK", "answer: 'ready'", "100 tokens in"] {
        assert!(log.replace("\\\"", "'").contains(part), "{part}: {log}");
    }
    assert!(!log.contains(KEY));
    assert_eq!(body["model"], "claude-other");

    // The same as a stream: the log line by line, the result last.
    let busy = json!({ "error": { "message": "high demand" } });
    provider.answers.lock().unwrap().push_back((503, busy));
    provider.will_say("ready");
    let mut r = app
        .http
        .post(format!("{}/admin/ai-providers/test", app.url))
        .bearer_auth(&token)
        .header("accept", "application/x-ndjson")
        .header("accept-encoding", "gzip")
        .json(&test)
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "application/x-ndjson");
    assert!(!r.headers().contains_key("content-encoding"));
    let mut text = String::new();
    while !text.contains("trying again") {
        text += std::str::from_utf8(&r.chunk().await.unwrap().unwrap()).unwrap();
    }
    // Shown while the server still waits.
    assert!(!text.contains("200 OK"), "{text}");
    while let Some(c) = r.chunk().await.unwrap() {
        text += std::str::from_utf8(&c).unwrap();
    }
    assert!(!text.contains(KEY));
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let (result, log) = lines.split_last().unwrap();
    assert_eq!(result["ok"], true, "{text}");
    assert!(log.iter().all(|l| l["text"].is_string()), "{text}");
    assert_eq!(log.last().unwrap()["text"], "100 tokens in, 10 tokens out");
    provider.requests();

    // … and is not kept. Without one the admin's own is used, if there is
    // one for this address.
    provider.will_say("ready");
    call(
        &app,
        "POST",
        "/admin/ai-providers/test",
        &token,
        change.clone(),
    )
    .await;
    assert_eq!(provider.requests().remove(0).1, "", "no key");
    put_key(&app, &token, &provider.url, "own-key-of-the-admin").await;
    provider.will_say("ready");
    call(
        &app,
        "POST",
        "/admin/ai-providers/test",
        &token,
        change.clone(),
    )
    .await;
    assert_eq!(provider.requests().remove(0).1, "own-key-of-the-admin");
    let other = Provider::start().await;
    other.will_say("ready");
    change["base_url"] = json!(other.url);
    call(
        &app,
        "POST",
        "/admin/ai-providers/test",
        &token,
        change.clone(),
    )
    .await;
    assert_eq!(other.requests().remove(0).1, "", "another address");

    // The admin sees the provider's words, without the key.
    let refused = json!({ "error": { "message": format!("invalid key {KEY}") } });
    provider.answers.lock().unwrap().push_back((401, refused));
    let (_, b) = call(&app, "POST", "/admin/ai-providers/test", &token, shared).await;
    assert_eq!(b["ok"], false);
    let message = b["error"].as_str().unwrap();
    assert!(
        message.contains("invalid key") && !message.contains(KEY),
        "{message}"
    );

    // What the provider offers, asked for before a model is chosen. Gemini
    // has its own forms of names and errors.
    let list = json!({ "data": [{ "id": "models/b" }, { "id": "a" }] });
    provider.answers.lock().unwrap().push_back((200, list));
    let ask = json!({ "api": "anthropic", "base_url": provider.url, "api_key": KEY });
    let available = "/admin/ai-providers/available";
    let (s, b) = call(&app, "POST", available, &token, ask.clone()).await;
    assert_eq!(
        (s, &b["models"]),
        (StatusCode::OK, &json!(["a", "b"])),
        "{b}"
    );
    let asked = provider.requests();
    let (asked_path, key, _) = asked.last().unwrap();
    assert_eq!((asked_path.as_str(), key.as_str()), ("/v1/models", KEY));
    let refused = json!([{ "error": { "code": 400, "message": "Please pass a valid API key" } }]);
    provider.answers.lock().unwrap().push_back((400, refused));
    let (_, b) = call(&app, "POST", available, &token, ask.clone()).await;
    let expected = "the model provider answered 400: Please pass a valid API key";
    assert_eq!((&b["ok"], &b["error"]), (&json!(false), &json!(expected)));
    let (s, _) = call(&app, "POST", available, TOKEN, ask).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // One default at a time; the public list shows only names, default first.
    let second = json!({ "name": "Local", "api": "openai", "base_url": "http://localhost:11434/v1/",
                         "model": "qwen", "is_default": true, "needs_key": false });
    let (s, b) = call(&app, "POST", "/admin/ai-providers", &token, second).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["base_url"], "http://localhost:11434/v1");
    let (_, b) = app.get("/ai/providers").await;
    assert_eq!(b["providers"][0]["name"], "Local");
    assert_eq!(
        b["providers"][1],
        json!({ "id": id, "name": "Claude", "needs_key": true, "model": "claude-other" })
    );

    let (s, _) = call(&app, "DELETE", &path, &token, json!(null)).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = call(&app, "DELETE", &path, &token, json!(null)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

async fn put_key(app: &App, token: &str, url: &str, key: &str) {
    let body = json!({ "base_url": url, "api_key": key });
    let (s, b) = call(app, "PUT", "/ai/keys", token, body).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
}

/// Someone else than the user behind `TOKEN`: the ID and token of an API key.
async fn somebody_else(app: &App, admin: &str) -> (String, String) {
    let body = json!({ "name": "somebody" });
    let (s, b) = call(app, "POST", "/admin/api-tokens", admin, body).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let text = |k: &str| b[k].as_str().unwrap().to_owned();
    (text("id"), text("token"))
}

/// A server with an engine, `P1`, `E1`, one model, and the key of the user
/// behind `TOKEN` for it.
async fn ready() -> Option<(App, Provider)> {
    let app = app_qlever(engine().await).await?;
    app.seed().await;
    let provider = Provider::start().await;
    let input = json!({ "name": "Claude", "api": "anthropic", "base_url": provider.url,
                        "model": "claude-test" });
    let token = admin(&app).await;
    let (s, b) = call(&app, "POST", "/admin/ai-providers", &token, input).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    put_key(&app, TOKEN, &provider.url, KEY).await;
    Some((app, provider))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_a_query() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    let ask = json!({ "task": "write", "question": "all people", "lang": "tr" });

    // Reading is public, this is not.
    let url = format!("{}/ai/sparql", app.url);
    let r = app.http.post(&url).json(&ask).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(provider.requests().is_empty());

    // The model looks a name up, then writes a query the engine refuses,
    // then a good one.
    provider.will_say("LOOKUP: human\nLOOKUP: unicorn");
    provider.will_say("```sparql\nSELECT ?item WHERE { ?item obd:P1 obe:E1 BROKEN }\n```\nx");
    provider
        .will_say("```sparql\nSELECT ?item WHERE { ?item obd:P1 obe:E1 }\n```\nBütün insanlar.");
    let (s, b) = app.post("/ai/sparql", ask).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["query"], "SELECT ?item WHERE { ?item obd:P1 obe:E1 }\n");
    assert_eq!(b["explanation"], "Bütün insanlar.");
    assert_eq!(b["check"], json!({ "ok": true }));
    assert_eq!(
        b["usage"],
        json!({ "input_tokens": 300, "output_tokens": 30 })
    );

    let asked = provider.requests();
    assert_eq!(asked.len(), 3);
    let system = asked[0].2["system"][0]["text"].as_str().unwrap();
    assert!(
        system.contains("P1 instance_of \"örneği\" item"),
        "{system}"
    );
    assert!(
        system.contains("obe:E1 \"insan\""),
        "types in use: {system}"
    );
    assert!(last(&asked[0].2).contains("all people"));
    assert!(last(&asked[0].2).contains("language `tr`"));
    let found = last(&asked[1].2);
    assert!(found.contains("\"human\": obe:E1 \"insan\""), "{found}");
    assert!(found.contains("\"unicorn\": nothing"), "{found}");
    assert!(last(&asked[2].2).contains("Invalid SPARQL query: BROKEN"));
    assert_eq!(asked[2].2["system"], asked[0].2["system"], "cacheable");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tells_the_model_about_subtypes() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    // The stand-in engine always names E1 as the type in use.
    let ask = json!({ "task": "write", "question": "all living things", "lang": "en" });
    let system = async || {
        provider.will_say("```sparql\nSELECT ?item WHERE { ?item obd:P1 obe:E1 }\n```\nx");
        let (s, b) = app.post("/ai/sparql", ask.clone()).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let asked = provider.requests();
        let body = &asked.last().unwrap().2;
        body["system"][0]["text"].as_str().unwrap().to_owned()
    };
    // Nothing about subtypes where there are none.
    assert!(!system().await.contains("subtype"));

    let new = async |doc: Value| {
        let (s, b) = app.post("/entities", doc).await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        b["id"].as_str().unwrap().to_owned()
    };
    let sub = new(
        json!({ "kind": "property", "datatype": "item", "key": "subclass_of",
                          "labels": { "en": "subclass of" } }),
    )
    .await;
    let being = new(json!({ "kind": "item", "labels": { "en": "living thing" } })).await;
    let (_, mut human) = app.get("/entities/E1").await;
    human["statements"][&sub] = json!([{ "value": { "type": "item", "value": being } }]);
    human["base_rev"] = human["rev"].clone();
    let (s, b) = app.put("/entities/E1", human).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    new(json!({ "kind": "schema", "labels": { "en": "Being" }, "include_subtypes": true,
                "applies_to": { "P1": [being] }, "fields": [{ "property": "P1", "type": "item" }] }))
    .await;
    let text = system().await;
    for part in [
        format!("obe:E1 \"human\" (subtype of obe:{being} \"living thing\");"),
        format!("`?item obd:P1/obd:{sub}* obe:E…`"),
        format!("items with obd:P1/obd:{sub}* obe:{being} \"living thing\""),
    ] {
        assert!(text.contains(&part), "{part} in {text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn does_not_trust_the_model() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    let ask = json!({ "task": "write", "question": "x" });
    let bad = "```sparql\nSELECT ?i WHERE { ?i obd:P1 obe:E99 }\n```\n";

    // An ID that does not exist is reported, not hidden, if it stays.
    provider.will_say(bad);
    provider.will_say(bad);
    let (_, b) = app.post("/ai/sparql", ask.clone()).await;
    assert_eq!(
        b["check"],
        json!({ "ok": false, "error": "E99 does not exist" })
    );
    assert!(last(&provider.requests()[1].2).contains("E99 does not exist"));

    // A model that only ever looks things up is stopped.
    for _ in 0..3 {
        provider.will_say("LOOKUP: human");
    }
    let (s, b) = app.post("/ai/sparql", ask.clone()).await;
    assert_eq!((s, &b["query"]), (StatusCode::OK, &Value::Null), "{b}");
    assert_eq!(provider.requests().len(), 3);

    // The provider's words about the account are not for everyone.
    let e = json!({ "error": { "message": "organization 123 has no credit" } });
    provider.answers.lock().unwrap().push_back((402, e));
    let (s, b) = app.post("/ai/sparql", ask).await;
    assert_eq!(
        (s, &b["error"]["code"]),
        (StatusCode::BAD_GATEWAY, &json!("model_error"))
    );
    assert!(!b.to_string().contains("organization"), "{b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_again_when_nothing_is_found() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    let ask = json!({ "task": "write", "question": "x" });
    let says = |q: &str| provider.will_say(&format!("```sparql\n{q}\n```\nAbout {q}"));
    let empty = "SELECT ?EMPTY WHERE { ?EMPTY obp:P1 ?s . ?s obv:P2 obe:E1 }";
    let good = "SELECT ?i WHERE { ?i obd:P1 obe:E1 }";

    // A name that cannot exist, then nothing found, then right.
    says("SELECT ?i WHERE { ?i obd:P1 ob:E1 }");
    says("SELECT ?EMPTY WHERE { ?EMPTY obp:P1 ?s . ?s obv:P1 obe:E1 }");
    says(good);
    let (_, b) = app.post("/ai/sparql", ask.clone()).await;
    assert_eq!(b["query"], format!("{good}\n"));
    assert_eq!(b["check"], json!({ "ok": true }));
    let asked = provider.requests();
    assert!(last(&asked[1].2).contains("ob:E1 does not exist: write obe:E1"));
    let why = last(&asked[2].2);
    assert!(why.contains("finds nothing"), "{why}");
    assert!(
        why.contains("obe:E1 \"human\" is the value of obd:P1 \"instance of\""),
        "{why}"
    );

    // Missing is not "no value".
    says("SELECT ?EMPTY WHERE { ?EMPTY a obno:P1, ob:Item }");
    says("SELECT ?i WHERE { ?i a ob:Item FILTER NOT EXISTS { ?i obp:P1 ?s } }");
    app.post("/ai/sparql", ask.clone()).await;
    assert!(last(&provider.requests()[1].2).contains("use FILTER NOT EXISTS"));

    // Asked only once; the first query stays if the next is no better.
    for second in [empty, "SELECT ?i WHERE { BROKEN }"] {
        says("SELECT ?EMPTY WHERE { ?EMPTY obd:P1 obe:E1 }");
        says(second);
        let (_, b) = app.post("/ai/sparql", ask.clone()).await;
        assert_eq!(b["query"], "SELECT ?EMPTY WHERE { ?EMPTY obd:P1 obe:E1 }\n");
        assert_eq!(b["check"], json!({ "ok": true }));
        assert_eq!(provider.requests().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrects_explains_and_limits() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    let query = "SELECT * WHERE { ?i obd:P1 obe:E1";
    provider.will_say("```sparql\nSELECT * WHERE { ?i obd:P1 obe:E1 }\n```\nA brace was missing.");
    let fix = json!({ "task": "fix", "query": query, "error": "expected }" });
    let (s, b) = app.post("/ai/sparql", fix).await;
    assert_eq!(
        (s, &b["explanation"]),
        (StatusCode::OK, &json!("A brace was missing."))
    );
    let asked = provider.requests().remove(0).2;
    assert!(last(&asked).contains("expected }") && last(&asked).contains(query));

    // A provider that is busy for a moment is asked again.
    let busy = json!([{ "error": { "code": 503, "message": "high demand" } }]);
    provider.answers.lock().unwrap().push_back((503, busy));
    provider.will_say("Finds humans.");
    let explain = json!({ "task": "explain", "query": query });
    let (_, b) = app.post("/ai/sparql", explain.clone()).await;
    assert_eq!((&b["query"], &b["check"]), (&Value::Null, &Value::Null));
    assert_eq!(b["explanation"], "Finds humans.");
    assert_eq!(provider.asked.lock().unwrap().len(), 2);
    let asked = provider.requests().remove(0).2;
    assert!(last(&asked).contains("E1 \"human\""), "names of the IDs");

    // Mistakes in the request do not count and reach no model.
    for bad in [
        json!({ "task": "write" }),
        json!({ "task": "explain", "query": " " }),
        json!({ "task": "sing", "query": "x" }),
        json!({ "task": "write", "question": "x".repeat(2001) }),
    ] {
        let (s, _) = app.post("/ai/sparql", bad).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
    // Five an hour in the tests; two are used.
    for _ in 0..3 {
        provider.will_say("ok");
        assert_eq!(
            app.post("/ai/sparql", explain.clone()).await.0,
            StatusCode::OK
        );
    }
    let (s, b) = app.post("/ai/sparql", explain).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(b["error"]["retry_after"].as_u64().unwrap() > 3000, "{b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speaks_the_openai_format() {
    let Some(app) = app().await else { return };
    let explain = json!({ "task": "explain", "query": "ASK {}" });
    let (s, _) = app.post("/ai/sparql", explain.clone()).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "no model yet");

    let provider = Provider::start().await;
    let input = json!({ "name": "Local", "api": "openai", "model": "qwen",
                        "base_url": format!("{}/v1", provider.url) });
    let token = admin(&app).await;
    let (s, _) = call(&app, "POST", "/admin/ai-providers", &token, input).await;
    assert_eq!(s, StatusCode::CREATED);
    put_key(&app, TOKEN, &format!("{}/v1", provider.url), KEY).await;
    let v = json!({ "choices": [{ "finish_reason": "stop", "message": { "content": "Yes or no." } }],
                    "usage": { "prompt_tokens": 9, "completion_tokens": 4 } });
    provider.answers.lock().unwrap().push_back((200, v));
    let (s, b) = app.post("/ai/sparql", explain).await;
    assert_eq!(
        (s, &b["explanation"]),
        (StatusCode::OK, &json!("Yes or no.")),
        "{b}"
    );
    let (path, key, body) = provider.requests().remove(0);
    assert_eq!(path, "/v1/chat/completions");
    assert_eq!(key, format!("Bearer {KEY}"));
    assert_eq!(body["messages"][0]["role"], "system");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn everyone_uses_their_own_key() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    let admin = admin(&app).await;
    let (other_id, other) = somebody_else(&app, &admin).await;
    let ask = json!({ "task": "explain", "query": "ASK {}" });
    let (_, b) = app.get("/ai/providers").await;
    let id = b["providers"][0]["id"].clone();
    let test = json!({ "provider": id });

    // Somebody else's key is never used, not even the admin's or for the
    // admin; nothing is sent without one.
    for token in [&other, &admin] {
        let (s, b) = call(&app, "POST", "/ai/sparql", token, ask.clone()).await;
        assert_eq!(
            (s, &b["error"]["code"]),
            (StatusCode::FORBIDDEN, &json!("ai_key_required")),
            "{b}"
        );
        let (s, _) = call(&app, "POST", "/ai/keys/test", token, test.clone()).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (_, b) = call(&app, "GET", "/ai/keys", token, json!(null)).await;
        assert_eq!(b["keys"][0]["has_key"], false, "{b}");
        assert!(!b.to_string().contains("wxyz"), "{b}");
    }
    assert!(provider.requests().is_empty());

    // With keys of their own, each request carries that of its user.
    put_key(&app, &other, &provider.url, " somebody-elses-key ").await;
    for (token, key) in [(TOKEN, KEY), (&other, "somebody-elses-key")] {
        provider.will_say("ok");
        let (s, _) = call(&app, "POST", "/ai/sparql", token, ask.clone()).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(provider.requests().remove(0).1, key);
    }

    // Shown by the last characters only.
    let (_, b) = call(&app, "GET", "/ai/keys", TOKEN, json!(null)).await;
    let expected = json!({ "secrets": true, "keys": [{ "base_url": provider.url,
        "providers": [{ "id": id, "name": "Claude" }], "has_key": true, "key_hint": "wxyz" }] });
    assert_eq!(b, expected);
    let (s, _) = app.get("/ai/keys").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // The test passes on the provider's words, which are about the user's
    // own account, but not the key.
    let refused = json!({ "error": { "message": format!("no credit for {KEY}") } });
    provider.answers.lock().unwrap().push_back((402, refused));
    let (s, b) = app.post("/ai/keys/test", test.clone()).await;
    assert_eq!((s, &b["ok"]), (StatusCode::OK, &json!(false)));
    assert!(b["error"].as_str().unwrap().contains("no credit for …"));
    provider.will_say("ready");
    let (_, b) = app.post("/ai/keys/test", test.clone()).await;
    assert_eq!(b["ok"], true, "{b}");
    provider.requests();

    // Encrypted in the database, and useless in another user's row.
    let db = sqlx::PgPool::connect(&app.db_url).await.unwrap();
    let sealed: Vec<Vec<u8>> = sqlx::query_scalar("SELECT api_key FROM ai_key")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(sealed.len(), 2);
    for k in &sealed {
        assert!(!k.windows(8).any(|w| w == &KEY.as_bytes()[..8]));
    }
    sqlx::query(
        "UPDATE ai_key SET api_key = (SELECT api_key FROM ai_key WHERE actor <> 'token:somebody')
         WHERE actor = 'token:somebody'",
    )
    .execute(&db)
    .await
    .unwrap();
    let (s, b) = call(&app, "POST", "/ai/sparql", &other, ask.clone()).await;
    assert_eq!(
        (s, &b["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("ai_key_required"))
    );

    // Only addresses that an admin chose, and only what can be a key.
    for (url, key, status) in [
        ("http://127.0.0.1:1", KEY, StatusCode::NOT_FOUND),
        (&provider.url, " ", StatusCode::UNPROCESSABLE_ENTITY),
        (&provider.url, "a b", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (s, b) = app
            .put("/ai/keys", json!({ "base_url": url, "api_key": key }))
            .await;
        assert_eq!(s, status, "{b}");
    }

    // A model that moves to another address does not take the keys along.
    let moved = Provider::start().await;
    let path = format!("/admin/ai-providers/{}", id.as_str().unwrap());
    let mut input = json!({ "name": "Claude", "api": "anthropic", "base_url": moved.url,
                            "model": "claude-test" });
    let (s, _) = call(&app, "PUT", &path, &admin, input.clone()).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = app.post("/ai/sparql", ask.clone()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(moved.requests().is_empty());
    // The old key is still the user's to see and delete.
    let (_, b) = call(&app, "GET", "/ai/keys", TOKEN, json!(null)).await;
    assert_eq!(
        (&b["keys"][0]["base_url"], &b["keys"][0]["has_key"]),
        (&json!(moved.url), &json!(false))
    );
    assert_eq!(
        (&b["keys"][1]["providers"], &b["keys"][1]["has_key"]),
        (&json!([]), &json!(true))
    );
    let gone = format!("/ai/keys?base_url={}", provider.url);
    let (s, _) = call(&app, "DELETE", &gone, TOKEN, json!(null)).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = call(&app, "DELETE", &gone, TOKEN, json!(null)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // A model without a key is for everyone, and gets none.
    input["needs_key"] = json!(false);
    call(&app, "PUT", &path, &admin, input).await;
    moved.will_say("ok");
    let (s, b) = app.post("/ai/sparql", ask).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(moved.requests().remove(0).1, "");

    // Whoever is deleted leaves no key behind.
    let member = "7f0c1f0e-3a52-4c39-9a51-0d6f5a2f7e11";
    for sql in [
        format!(
            "INSERT INTO member (id, identity, display_name, status) VALUES ('{member}', 'oidc:x:1', 'X', 'active')"
        ),
        "INSERT INTO ai_key (actor, base_url, api_key) VALUES ('oidc:x:1', 'https://x', 'x')"
            .to_owned(),
    ] {
        sqlx::query(&sql).execute(&db).await.unwrap();
    }
    for path in [
        format!("/admin/members/{member}"),
        format!("/admin/api-tokens/{other_id}"),
    ] {
        let (s, _) = call(&app, "DELETE", &path, &admin, json!(null)).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM ai_key")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_choose_the_model() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    let admin = admin(&app).await;
    let (_, other) = somebody_else(&app, &admin).await;
    let (_, b) = app.get("/ai/providers").await;
    let id = b["providers"][0]["id"].as_str().unwrap().to_owned();
    let models = format!("/ai/providers/{id}/models");
    let ask = |model: &str| json!({ "task": "explain", "query": "ASK {}", "provider": id, "model": model });

    // What the provider offers for the user's own key.
    let list = json!({ "data": [{ "id": "claude-test" }, { "id": "claude-big" }] });
    provider.answers.lock().unwrap().push_back((200, list));
    let (s, b) = call(&app, "GET", &models, TOKEN, json!(null)).await;
    let expected = json!({ "models": ["claude-big", "claude-test"], "default": "claude-test" });
    assert_eq!((s, b), (StatusCode::OK, expected));
    let (path, key, _) = provider.requests().remove(0);
    assert_eq!((path.as_str(), key.as_str()), ("/v1/models", KEY));
    let (s, _) = app.get(&models).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, b) = call(&app, "GET", &models, &other, json!(null)).await;
    assert_eq!(
        (s, &b["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("ai_key_required"))
    );
    let refused = json!({ "error": { "message": "organization 123" } });
    provider.answers.lock().unwrap().push_back((401, refused));
    let (s, b) = call(&app, "GET", &models, TOKEN, json!(null)).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert!(!b.to_string().contains("organization"), "{b}");
    provider.requests();

    provider.will_say("ok");
    let (s, b) = app.post("/ai/sparql", ask("claude-big")).await;
    assert_eq!(
        (s, &b["model"]),
        (StatusCode::OK, &json!("claude-big")),
        "{b}"
    );
    assert_eq!(provider.requests().remove(0).2["model"], "claude-big");

    // An admin can narrow the choice; the default model always belongs to it.
    let mut input = json!({ "name": "Claude", "api": "anthropic", "base_url": provider.url,
                            "model": "claude-test", "models": ["claude-small ", "", "claude-test"] });
    let path = format!("/admin/ai-providers/{id}");
    let (s, b) = call(&app, "PUT", &path, &admin, input.clone()).await;
    let listed = json!(["claude-test", "claude-small"]);
    assert_eq!((s, &b["models"]), (StatusCode::OK, &listed), "{b}");
    let (_, b) = call(&app, "GET", &models, TOKEN, json!(null)).await;
    assert_eq!(b["models"], listed);
    let (s, _) = app.post("/ai/sparql", ask("claude-big")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(provider.requests().is_empty());
    provider.will_say("ok");
    let (s, _) = app.post("/ai/sparql", ask("claude-small")).await;
    assert_eq!(s, StatusCode::OK);
    input["models"] = json!(["x".repeat(201)]);
    let (s, b) = call(&app, "PUT", &path, &admin, input).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["violations"][0]["path"], "models");

    // Without a default model: enough to add a key and see the list.
    let mut input = json!({ "name": "Claude", "api": "anthropic", "base_url": provider.url });
    let (s, b) = call(&app, "PUT", &path, &admin, input.clone()).await;
    assert_eq!((s, &b["model"]), (StatusCode::OK, &json!("")), "{b}");
    provider.requests();
    let list = json!({ "data": [{ "id": "claude-big" }] });
    for _ in 0..2 {
        provider
            .answers
            .lock()
            .unwrap()
            .push_back((200, list.clone()));
    }
    let (_, b) = app.post("/ai/keys/test", json!({ "provider": id })).await;
    assert_eq!(b["ok"], true, "{b}");
    let (_, b) = call(&app, "GET", &models, TOKEN, json!(null)).await;
    assert_eq!(b, json!({ "models": ["claude-big"], "default": "" }));
    provider.requests();
    let (s, b) = app
        .post(
            "/ai/sparql",
            json!({ "task": "explain", "query": "ASK {}" }),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, _) = call(
        &app,
        "POST",
        "/admin/ai-providers/test",
        &admin,
        input.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(provider.requests().is_empty());
    // A server of one's own needs to name one.
    input["needs_key"] = json!(false);
    let (s, _) = call(&app, "PUT", &path, &admin, input).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explains_the_open_page() {
    let Some((app, provider)) = ready().await else {
        return;
    };
    let schema = json!({ "kind": "schema", "labels": { "en": "Person" },
        "applies_to": { "instance_of": ["E1"] }, "include_subtypes": true, "languages": ["en"],
        "fields": [{ "property": "born", "type": "time", "required": true, "reference": true }] });
    let (s, b) = app.post("/entities", schema).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let baby = json!({ "kind": "item", "labels": { "en": "baby" }, "statements": {
        "subclass_of": [{ "value": { "type": "item", "value": "E1" } }] } });
    let (s, b) = app.post("/entities", baby).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let baby = b["id"].as_str().unwrap().to_owned();

    let say = |text: &str| json!({ "role": "user", "text": text });
    let mut ask = json!({ "lang": "en", "messages": [say("Why is born red?")], "page": {
        "name": "Ada · editing",
        "document": { "kind": "item", "labels": { "en": "Ada" }, "statements": { "instance_of": [
            { "id": "f76666fc-01f0-4163-8fc2-cffeb03a1e9b", "value": { "type": "item", "value": "E1" } }] } },
        "notes": ["born (P2) is\nexpected"] } });

    // Not without a sign-in: it costs money.
    let url = format!("{}/ai/chat", app.url);
    let r = app.http.post(&url).json(&ask).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(provider.requests().is_empty());

    provider.will_say(" The schema **Person** expects it.\n");
    let (s, b) = app.post("/ai/chat", ask.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["text"], "The schema **Person** expects it.");
    assert_eq!(b["sources"], json!([]), "read nothing");
    assert_eq!(
        b["usage"],
        json!({ "input_tokens": 100, "output_tokens": 10 })
    );
    let first = provider.requests().remove(0);
    assert_eq!(first.1, KEY, "the user's own key");
    let system = first.2["system"][0]["text"].as_str().unwrap();
    assert!(
        system.contains("for items of type E1 \"human\", subtypes included; labels expected in en. Fields:\n- P2 \"born\", required, source expected"),
        "{system}"
    );
    assert!(
        system.contains(&format!("- E1 \"human\": {baby} \"baby\"\n")),
        "{system}"
    );
    let asked = last(&first.2);
    assert!(asked.contains("\"Ada · editing\""), "{asked}");
    assert!(
        asked.contains("P1 \"instance of\", datatype item, written as instance_of"),
        "{asked}"
    );
    assert!(asked.contains("E1 \"human\""), "{asked}");
    assert!(asked.contains("- born (P2) is expected\n"), "{asked}");
    assert!(!asked.contains("f76666fc"), "statement IDs: {asked}");
    assert!(asked.ends_with("# Question\nWhy is born red?"), "{asked}");

    // The next question brings the conversation along, and no page if the
    // user does not want it.
    ask["messages"] = json!([say("Why is born red?"), { "role": "assistant", "text": "Expected." }, say("And now?")]);
    ask.as_object_mut().unwrap().remove("page");
    provider.will_say("Fill it in.");
    let (s, b) = app.post("/ai/chat", ask.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let second = provider.requests().remove(0).2;
    assert_eq!(second["system"], first.2["system"], "cacheable");
    assert_eq!(second["messages"].as_array().unwrap().len(), 3);
    assert!(!second.to_string().contains("Ada"), "{second}");
    assert!(last(&second).contains("chose not to send"));

    // It may read the documentation first; the answer names what it read.
    let system = second["system"][0]["text"].as_str().unwrap();
    assert!(
        system.contains("\nguide/concepts/schemas (Schemas. "),
        "{system}"
    );
    provider.will_say("READ: guide/concepts/schemas#subtypes\nREAD: guide/nothing");
    provider.will_say("A concert is an event.");
    let (s, b) = app.post("/ai/chat", ask.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["text"], "A concert is an event.");
    assert_eq!(
        b["sources"],
        json!([{ "path": "guide/concepts/schemas#subtypes", "page": "Schemas", "title": "Subtypes" }])
    );
    assert_eq!(b["usage"]["input_tokens"], 200, "both requests");
    let read = provider.requests().remove(1).2;
    assert_eq!(read["system"], first.2["system"], "cacheable");
    assert!(last(&read).contains("subclass_of"), "{read}");
    assert!(last(&read).contains("There is no section \"guide/nothing\""));

    // Not for ever: after two rounds it has to answer.
    for _ in 0..3 {
        provider.will_say("READ: guide/wikidata");
    }
    let (s, b) = app.post("/ai/chat", ask.clone()).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{b}");
    let asked = provider.requests();
    assert_eq!(asked.len(), 3);
    assert!(last(&asked[2].2).contains("You cannot read more"));

    // A very long page is cut, not refused.
    ask["page"] = json!({ "name": "long", "document": { "labels": { "en": "ı".repeat(60_000) } } });
    provider.will_say("ok");
    let (s, b) = app.post("/ai/chat", ask.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let long = provider.requests().remove(0).2;
    assert!(last(&long).contains("the rest is cut off"));
    assert!(last(&long).chars().count() < 41_000);

    // Mistakes in the request reach no model.
    for (field, bad) in [
        ("messages", json!([])),
        ("messages", json!([say(" ")])),
        ("messages", json!([say(&"x".repeat(2001))])),
        ("messages", json!([{ "role": "system", "text": "x" }])),
        ("model", json!("a\nb")),
    ] {
        let mut body = json!({ "messages": [say("x")] });
        body[field] = bad;
        let (s, b) = app.post("/ai/chat", body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    }
    assert!(provider.requests().is_empty());
}

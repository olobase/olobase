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

/// A stand-in for QLever: refuses queries that contain `BROKEN`.
async fn engine() -> String {
    async fn answer(body: String) -> Response {
        if body.contains("BROKEN") {
            let e = json!({ "exception": "Invalid SPARQL query: BROKEN" });
            return (Status::BAD_REQUEST, axum::Json(e)).into_response();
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
                        "model": "claude-test", "api_key": KEY, "is_default": true });

    // Members and API keys may not.
    for (method, path) in [
        ("GET", "/admin/ai-models"),
        ("POST", "/admin/ai-models"),
        ("POST", "/admin/ai-models/test"),
    ] {
        let (s, b) = call(&app, method, path, TOKEN, input.clone()).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}: {b}");
    }

    let (s, created) = call(&app, "POST", "/admin/ai-models", &token, input.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    assert_eq!(created["key_hint"], "wxyz");
    assert_eq!(created["has_key"], true);
    let id = created["id"].as_str().unwrap().to_owned();
    let path = format!("/admin/ai-models/{id}");
    let (_, list) = call(&app, "GET", "/admin/ai-models", &token, json!(null)).await;
    for v in [&created, &list] {
        assert!(!v.to_string().contains(KEY), "the key is never given back");
    }
    let (s, b) = call(&app, "POST", "/admin/ai-models", &token, input.clone()).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["violations"][0]["code"], "duplicate_name");

    // Everything wrong is reported at once.
    let bad = json!({ "name": " ", "api": "x", "base_url": "ftp://x", "model": "" });
    let (s, b) = call(&app, "POST", "/admin/ai-models", &token, bad).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["violations"].as_array().unwrap().len(), 3, "{b}");

    // Without `api_key` the stored one stays …
    let mut change = input.clone();
    change.as_object_mut().unwrap().remove("api_key");
    change["model"] = json!("claude-other");
    let (s, b) = call(&app, "PUT", &path, &token, change.clone()).await;
    assert_eq!((s, &b["has_key"]), (StatusCode::OK, &json!(true)), "{b}");
    // … and the test uses it.
    provider.will_say("ready");
    let mut test = change.clone();
    test["id"] = json!(id);
    let (s, b) = call(&app, "POST", "/admin/ai-models/test", &token, test.clone()).await;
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
        .post(format!("{}/admin/ai-models/test", app.url))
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

    // But it never goes to another address, neither saved nor tested.
    let other = Provider::start().await;
    change["base_url"] = json!(other.url);
    test["base_url"] = json!(other.url);
    for (method, path, body) in [
        ("PUT", path.as_str(), &change),
        ("POST", "/admin/ai-models/test", &test),
    ] {
        let (s, b) = call(&app, method, path, &token, body.clone()).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
        assert_eq!(b["error"]["violations"][0]["path"], "api_key");
    }
    assert!(other.requests().is_empty());

    // The admin sees the provider's words, without the key.
    let refused = json!({ "error": { "message": format!("invalid key {KEY}") } });
    provider.answers.lock().unwrap().push_back((401, refused));
    let (_, b) = call(&app, "POST", "/admin/ai-models/test", &token, input.clone()).await;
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
    let ask = json!({ "id": id, "api": "anthropic", "base_url": provider.url });
    let available = "/admin/ai-models/available";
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
                         "model": "qwen", "is_default": true });
    let (s, b) = call(&app, "POST", "/admin/ai-models", &token, second).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["base_url"], "http://localhost:11434/v1");
    let (_, b) = app.get("/ai/models").await;
    assert_eq!(b["models"][0]["name"], "Local");
    assert_eq!(b["models"][1], json!({ "id": id, "name": "Claude" }));

    let (s, _) = call(&app, "DELETE", &path, &token, json!(null)).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = call(&app, "DELETE", &path, &token, json!(null)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// A server with an engine, `P1`, `E1` and one model.
async fn ready() -> Option<(App, Provider)> {
    let app = app_qlever(engine().await).await?;
    app.seed().await;
    let provider = Provider::start().await;
    let input = json!({ "name": "Claude", "api": "anthropic", "base_url": provider.url,
                        "model": "claude-test", "api_key": KEY });
    let token = admin(&app).await;
    let (s, b) = call(&app, "POST", "/admin/ai-models", &token, input).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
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
    assert!(system.contains("E1 \"insan\""), "types in use: {system}");
    assert!(last(&asked[0].2).contains("all people"));
    assert!(last(&asked[0].2).contains("language `tr`"));
    let found = last(&asked[1].2);
    assert!(found.contains("\"human\": E1 \"insan\""), "{found}");
    assert!(found.contains("\"unicorn\": nothing"), "{found}");
    assert!(last(&asked[2].2).contains("Invalid SPARQL query: BROKEN"));
    assert_eq!(asked[2].2["system"], asked[0].2["system"], "cacheable");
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
    let input = json!({ "name": "Local", "api": "openai", "model": "qwen", "api_key": KEY,
                        "base_url": format!("{}/v1", provider.url) });
    let token = admin(&app).await;
    let (s, _) = call(&app, "POST", "/admin/ai-models", &token, input).await;
    assert_eq!(s, StatusCode::CREATED);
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

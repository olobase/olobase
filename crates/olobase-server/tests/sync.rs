//! Sync worker + `/sparql` against real PostgreSQL and QLever.
//!
//! Needs `TEST_DATABASE_URL` (see `tests/api.rs`) and `TEST_QLEVER_URL` +
//! `TEST_QLEVER_TOKEN`, e.g. the QLever of `deploy/docker-compose.yml`:
//!
//!     TEST_QLEVER_URL=http://127.0.0.1:7019 TEST_QLEVER_TOKEN=dev-qlever-token-change-me
//!
//! Every test uses its own base IRI, so tests sharing one QLever never see
//! each other's graphs. Without the variables the tests are skipped.

use std::time::Duration;

use olobase_server::config::Config;
use olobase_server::qlever::Qlever;
use olobase_server::sync::{self, Pass};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection, PgPool};

const TOKEN: &str = "ayse-token-0123456789";

struct Env {
    url: String,
    http: reqwest::Client,
    pool: PgPool,
    qlever: Qlever,
    base: String,
    /// Cleanup at the end: the database (on this server) and the graphs the
    /// test wrote to QLever (all under `base`).
    admin_url: String,
    db_name: String,
    qlever_url: String,
    qlever_token: String,
}

impl Drop for Env {
    fn drop(&mut self) {
        let drop_db = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.db_name);
        let clear = format!(
            "DELETE {{ GRAPH ?g {{ ?s ?p ?o }} }} WHERE {{ GRAPH ?g {{ ?s ?p ?o }} FILTER(STRSTARTS(STR(?g), \"{}/\")) }}",
            self.base
        );
        let (url, qurl, qtoken) = (
            self.admin_url.clone(),
            self.qlever_url.clone(),
            self.qlever_token.clone(),
        );
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let _ = Qlever::new(&qurl, Some(qtoken), Duration::from_secs(30))
                    .update(&clear)
                    .await;
                if let Ok(mut conn) = PgConnection::connect(&url).await {
                    let _ = conn.execute(drop_db.as_str()).await;
                }
            });
        })
        .join();
    }
}

impl Env {
    async fn write(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let r = self
            .http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{path}: {}", r.status());
        r.json().await.unwrap()
    }

    /// Runs worker passes until nothing is left.
    async fn sync(&self) {
        loop {
            match sync::pass(&self.pool, &self.qlever, &self.base)
                .await
                .unwrap()
            {
                Pass::Applied { .. } => continue,
                Pass::Idle => break,
                Pass::Busy => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }

    /// TSV rows of a `/sparql` query, header dropped.
    async fn select(&self, query: &str) -> Vec<String> {
        let r = self
            .http
            .post(format!("{}/sparql", self.url))
            .header("Accept", "text/tab-separated-values")
            .form(&[("query", query)])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let text = r.text().await.unwrap();
        let mut rows: Vec<String> = text.lines().skip(1).map(str::to_owned).collect();
        rows.sort();
        rows
    }

    fn iri(&self, id: &str) -> String {
        format!("<{}/entity/{id}>", self.base)
    }
}

async fn env() -> Option<Env> {
    let (Ok(admin_url), Ok(qurl), Ok(qtoken)) = (
        std::env::var("TEST_DATABASE_URL"),
        std::env::var("TEST_QLEVER_URL"),
        std::env::var("TEST_QLEVER_TOKEN"),
    ) else {
        eprintln!("TEST_DATABASE_URL / TEST_QLEVER_URL / TEST_QLEVER_TOKEN not set; skipping");
        return None;
    };
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("olobase_test_{tag}");
    let mut conn = PgConnection::connect(&admin_url).await.unwrap();
    conn.execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .unwrap();
    let (prefix, _) = admin_url.rsplit_once('/').unwrap();

    let base = format!("https://test.example.org/{tag}");
    let config = Config {
        database_url: format!("{prefix}/{name}"),
        listen: "127.0.0.1:0".into(),
        base_iri: base.clone(),
        languages: Default::default(),
        fallback: vec!["en".parse().unwrap()],
        tokens: vec![("ayse".into(), TOKEN.into())],
        qlever_url: Some(qurl.clone()),
        // No worker in the app: the test drives `sync::pass` itself.
        qlever_token: None,
        sparql_timeout_secs: 30,
        search_timeout_secs: 30,
        ai_hourly: 60,
        create_properties: true,
        type_property: "instance_of".into(),
        subtype_property: "subclass_of".into(),
        cors_origins: vec!["http://localhost:4200".into()],
        trusted_proxies: vec![],
        admin: None,
        public_url: None,
        secret_key: None,
        search: Default::default(),
    };
    let pool = olobase_server::connect(&config).await.unwrap();
    sync::ensure_consumer(&pool).await.unwrap();
    let router = olobase_server::build_with_pool(pool.clone(), &config)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Some(Env {
        url: format!("http://{addr}"),
        http: reqwest::Client::new(),
        pool,
        qlever: Qlever::new(&qurl, Some(qtoken.clone()), Duration::from_secs(30)),
        base,
        admin_url,
        db_name: name,
        qlever_url: qurl,
        qlever_token: qtoken,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_reach_sparql() {
    let Some(env) = env().await else { return };
    use reqwest::Method;

    env.write(
        Method::POST,
        "/entities",
        json!({"kind":"property","datatype":"item","labels":{"en":"instance of"}}),
    )
    .await;
    env.write(
        Method::POST,
        "/entities",
        json!({"kind":"property","datatype":"external_id","labels":{"en":"Wikidata ID"},
               "equivalent_iri":"http://www.wikidata.org/entity/$1"}),
    )
    .await;
    env.write(
        Method::POST,
        "/entities",
        json!({"kind":"item","labels":{"en":"human"}}),
    )
    .await;
    let doc = json!({"kind":"item","labels":{"en":"Ada Lovelace"},
        "statements":{"P1":[{"value":{"type":"item","value":"E1"}}],
                      "P2":[{"value":{"type":"external_id","value":"Q7259"}}]}});
    env.write(Method::POST, "/entities", doc).await;
    env.sync().await;

    let e2 = env.iri("E2");
    let q = format!(
        "SELECT ?l WHERE {{ ?x obd:P1 {} ; rdfs:label ?l }}",
        env.iri("E1")
    );
    assert_eq!(env.select(&q).await, vec!["\"Ada Lovelace\"@en"]);
    let same = format!("SELECT ?w WHERE {{ {e2} owl:sameAs ?w }}");
    assert_eq!(
        env.select(&same).await,
        vec!["<http://www.wikidata.org/entity/Q7259>"]
    );

    // Update: the old label and statement nodes are gone.
    env.write(
        Method::PUT,
        "/entities/E2",
        json!({"base_rev":1,"kind":"item","labels":{"en":"Augusta Ada King"},
               "statements":{"P2":[{"value":{"type":"external_id","value":"Q7259"}}]}}),
    )
    .await;
    // Changing a property's template rewrites the graphs that use it.
    env.write(
        Method::PUT,
        "/entities/P2",
        json!({"base_rev":1,"kind":"property","datatype":"external_id","labels":{"en":"Wikidata ID"},
               "equivalent_iri":"https://www.wikidata.org/wiki/$1"}),
    )
    .await;
    env.sync().await;

    let labels = format!("SELECT ?l WHERE {{ {e2} rdfs:label ?l }}");
    assert_eq!(env.select(&labels).await, vec!["\"Augusta Ada King\"@en"]);
    let stmts = format!("SELECT ?s WHERE {{ GRAPH {e2} {{ ?s a ob:Statement }} }}");
    assert_eq!(env.select(&stmts).await.len(), 1);
    assert_eq!(
        env.select(&same).await,
        vec!["<https://www.wikidata.org/wiki/Q7259>"]
    );

    // Replaying everything is harmless.
    let count = format!(
        "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH ?g {{ ?s ?p ?o }} FILTER(STRSTARTS(STR(?g), \"{}/\")) }}",
        env.base
    );
    let before = env.select(&count).await;
    sync::reset(&env.pool, 0).await.unwrap();
    env.sync().await;
    assert_eq!(env.select(&count).await, before);
    assert_eq!(sync::lag(&env.pool).await.unwrap(), Some(0));

    // Delete: the graph is dropped; restore brings it back.
    env.write(Method::DELETE, "/entities/E2?base_rev=2", json!(null))
        .await;
    env.sync().await;
    assert!(env.select(&labels).await.is_empty());
    env.write(Method::POST, "/entities/E2/restore?base_rev=3", json!(null))
        .await;
    env.sync().await;
    assert_eq!(env.select(&labels).await, vec!["\"Augusta Ada King\"@en"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sparql_endpoint_is_read_only() {
    let Some(env) = env().await else { return };
    let r = env
        .http
        .post(format!("{}/sparql", env.url))
        .form(&[("update", "CLEAR ALL")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "update_not_allowed");

    let r = env
        .http
        .get(format!("{}/sparql", env.url))
        .query(&[(
            "query",
            "SELECT * { SERVICE <https://query.wikidata.org/sparql> { ?s ?p ?o } }",
        )])
        .send()
        .await
        .unwrap();
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "service_not_allowed");

    let r = env
        .http
        .post(format!("{}/sparql", env.url))
        .header("Content-Type", "application/sparql-update")
        .body("CLEAR ALL")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

//! Shared by the integration tests: a server on a throwaway database.
#![allow(dead_code)]

use olobase_server::config::{AdminConfig, Config, SearchConfig};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection};

pub const TOKEN: &str = "ayse-token-0123456789";
pub const ADMIN_PASSWORD: &str = "correct horse battery staple";

pub struct App {
    pub url: String,
    pub http: reqwest::Client,
    /// The test's own database, for setting up states the API cannot make.
    pub db_url: String,
    /// The server the database lives on, and its name: dropped at the end.
    pub admin_url: String,
    pub db_name: String,
    /// The search engine the server uses; an external index is deleted at the end.
    pub search: SearchConfig,
    /// To start another copy of the server.
    #[allow(dead_code)]
    pub config: Config,
}

impl Drop for App {
    fn drop(&mut self) {
        drop_database(&self.admin_url, &self.db_name);
        match &self.search {
            SearchConfig::Meilisearch { url, key, index } => {
                delete_index(format!("{url}/indexes/{index}"), key.clone(), None);
            }
            SearchConfig::OpenSearch { url, key, index } => {
                let basic = key.as_deref().and_then(|k| k.split_once(':'));
                let basic = basic.map(|(u, p)| (u.to_owned(), p.to_owned()));
                delete_index(format!("{url}/{index}"), None, basic);
            }
            SearchConfig::Qlever { url, key, index } => {
                drop_qlever_index(url.clone(), key.clone(), index.clone());
            }
            SearchConfig::Postgres => {}
        }
    }
}

/// Deletes a test's search index (own thread and runtime, like
/// [`drop_database`]): a bearer key (Meilisearch) or basic auth (OpenSearch).
pub fn delete_index(url: String, bearer: Option<String>, basic: Option<(String, String)>) {
    let _ = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut r = reqwest::Client::new().delete(url);
            if let Some(k) = bearer {
                r = r.bearer_auth(k);
            }
            if let Some((u, p)) = basic {
                r = r.basic_auth(u, Some(p));
            }
            let _ = r.send().await;
        });
    })
    .join();
}

/// [`delete_index`] for QLever, whose index is a set of triples.
pub fn drop_qlever_index(url: String, key: String, index: String) {
    use olobase_server::{qlever_search::QleverSearch, search::SearchIndexer};
    let _ = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _ = rt.block_on(QleverSearch::new(&url, &key, &index).drop_index());
    })
    .join();
}

/// Drops a test database. Runs on its own thread and runtime, because
/// `Drop` cannot await; `FORCE` closes the test server's connections.
pub fn drop_database(admin_url: &str, name: &str) {
    let (url, sql) = (
        admin_url.to_owned(),
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    );
    let _ = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            if let Ok(mut conn) = PgConnection::connect(&url).await {
                let _ = conn.execute(sql.as_str()).await;
            }
        });
    })
    .join();
}

impl App {
    pub async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.url))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status(), r.json().await.unwrap_or(Value::Null))
    }

    pub async fn put(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let r = self
            .http
            .put(format!("{}{path}", self.url))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status(), r.json().await.unwrap_or(Value::Null))
    }

    pub async fn get(&self, path: &str) -> (StatusCode, Value) {
        let r = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        (r.status(), r.json().await.unwrap_or(Value::Null))
    }

    pub async fn get_text(&self, path: &str) -> (StatusCode, String) {
        let r = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        (r.status(), r.text().await.unwrap())
    }

    /// Creates `P1` (item) "instance of" and `E1` "human".
    pub async fn seed(&self) {
        let (s, _) = self
            .post("/entities", json!({"kind":"property","datatype":"item","labels":{"en":"instance of","tr":"örneği"}}))
            .await;
        assert_eq!(s, StatusCode::CREATED);
        let (s, _) = self
            .post(
                "/entities",
                json!({"kind":"item","labels":{"en":"human","tr":"insan"}}),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
    }
}

pub async fn app() -> Option<App> {
    app_with(true).await
}

pub async fn app_with(create_properties: bool) -> Option<App> {
    app_config(create_properties, |_| SearchConfig::Postgres).await
}

/// Meilisearch from `TEST_MEILI_URL` (and `TEST_MEILI_KEY`), with an index
/// of the test's own; `None` (test skipped) without the variable.
pub async fn app_meili() -> Option<App> {
    let Ok(url) = std::env::var("TEST_MEILI_URL") else {
        eprintln!("TEST_MEILI_URL not set; skipping");
        return None;
    };
    let key = std::env::var("TEST_MEILI_KEY").ok();
    app_config(true, move |name| SearchConfig::Meilisearch {
        url,
        key,
        index: name.to_owned(),
    })
    .await
}

/// OpenSearch from `TEST_OPENSEARCH_URL` (and `TEST_OPENSEARCH_KEY`,
/// `user:password`), with an index of the test's own; `None` without it.
pub async fn app_opensearch() -> Option<App> {
    let Ok(url) = std::env::var("TEST_OPENSEARCH_URL") else {
        eprintln!("TEST_OPENSEARCH_URL not set; skipping");
        return None;
    };
    let key = std::env::var("TEST_OPENSEARCH_KEY").ok();
    app_config(true, move |name| SearchConfig::OpenSearch {
        url,
        key,
        index: name.to_owned(),
    })
    .await
}

/// QLever as the search engine, from `TEST_QLEVER_SEARCH_URL` and
/// `TEST_QLEVER_SEARCH_KEY` (access token), with an index of the test's own;
/// `None` without them. Use an instance made for tests.
pub async fn app_qlever_search() -> Option<App> {
    let (Ok(url), Ok(key)) = (
        std::env::var("TEST_QLEVER_SEARCH_URL"),
        std::env::var("TEST_QLEVER_SEARCH_KEY"),
    ) else {
        eprintln!("TEST_QLEVER_SEARCH_URL / _KEY not set; skipping");
        return None;
    };
    app_config(true, move |name| SearchConfig::Qlever {
        url,
        key,
        index: name.to_owned(),
    })
    .await
}

/// A server that sends SPARQL queries to `qlever_url`.
pub async fn app_qlever(qlever_url: String) -> Option<App> {
    start(true, Some(qlever_url), |_| SearchConfig::Postgres).await
}

/// A server on a new database; `search` gets the database name.
pub async fn app_config(
    create_properties: bool,
    search: impl FnOnce(&str) -> SearchConfig,
) -> Option<App> {
    start(create_properties, None, search).await
}

async fn start(
    create_properties: bool,
    qlever_url: Option<String>,
    search: impl FnOnce(&str) -> SearchConfig,
) -> Option<App> {
    let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return None;
    };
    let name = format!("olobase_test_{}", uuid::Uuid::new_v4().simple());
    let mut conn = PgConnection::connect(&admin_url).await.unwrap();
    conn.execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .unwrap();
    let db_url = match admin_url.rsplit_once('/') {
        Some((base, _)) => format!("{base}/{name}"),
        None => panic!("TEST_DATABASE_URL must end with /<database>"),
    };

    let config = Config {
        database_url: db_url,
        listen: "127.0.0.1:0".into(),
        base_iri: "https://data.example.org".into(),
        languages: Default::default(),
        fallback: vec!["en".parse().unwrap()],
        tokens: vec![("ayse".into(), TOKEN.into())],
        qlever_url,
        qlever_token: None,
        sparql_timeout_secs: 30,
        create_properties,
        type_property: "instance_of".into(),
        cors_origins: vec!["http://localhost:4200".into()],
        // Tests have no connection info (peer 0.0.0.0): act as the proxy.
        trusted_proxies: vec![olobase_server::proxy::Net::parse("0.0.0.0").unwrap()],
        admin: Some(AdminConfig {
            password_hash: olobase_server::auth::hash_password(ADMIN_PASSWORD).unwrap(),
            session_secret: "test-session-secret-0123456789abcdef".into(),
            session_ttl_secs: 3600,
            name: "Site admin".into(),
            login_limits: Default::default(),
        }),
        ai_hourly: 5,
        public_url: None,
        secret_key: Some("test-secret-key-0123456789abcdef0123".into()),
        search: search(&name),
    };
    let db_url = config.database_url.clone();
    let router = olobase_server::build(&config).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Some(App {
        url: format!("http://{addr}"),
        http: reqwest::Client::new(),
        db_url,
        admin_url,
        db_name: name,
        search: config.search.clone(),
        config,
    })
}
